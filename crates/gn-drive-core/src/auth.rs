//! Master password auth: Argon2id + AES-256-GCM — port of `AuthService.swift`
//! (and `internal/auth/auth.go`), with the key kept out of `auth.json`
//! (format 2, see [`crate::argon2id`]).
//!
//! A format 1 folder is migrated when it is next opened: with a password at
//! once to a new salt; with a key remembered by the OS to the same salt, and to
//! a new one when the password is next typed. `legacy_salt` (not secret) lets
//! the password still open files that a process of an older build, running
//! during the upgrade, encrypted with the format 1 key.

use crate::argon2id::{self, Argon2Error};
use crate::crypto::{self, CryptoError};
use crate::keychain::{SecureStore, SecureStoreError};
use crate::logger::Logger;
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Holds the random part of the keychain account.
const KEY_ID_FILE: &str = "keychain-item";

const MAX_ATTEMPTS_BEFORE_DELAY: i64 = 3;
const MAX_ATTEMPTS_BEFORE_LOCK: i64 = 10;
const LOCKOUT_DURATION_SECS: i64 = 5 * 60;

/// Plain config files that get encrypted to `<name>.enc` while locked.
const CONFIG_FILES: [&str; 2] = ["rclone.conf", "gn-drive.db"];
const ENC_FILES: [&str; 2] = ["rclone.conf.enc", "gn-drive.db.enc"];

/// Display texts equal the RPC error messages (`rpcMapError` in Swift).
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("auth: no master password is configured")]
    NotSetup,
    #[error("auth: already unlocked")]
    AlreadyUnlocked,
    #[error("auth: app is locked")]
    NotUnlocked,
    #[error("auth: invalid password")]
    InvalidPassword,
    #[error("auth: too many attempts — retry in {retry_after_secs}s")]
    Locked { retry_after_secs: i64 },
    #[error("auth: a master password is already configured")]
    AlreadySetup,
    #[error("auth: password must be at least 4 characters")]
    PasswordTooShort,
    #[error("auth: another program has the GN Drive database open; close it and lock again")]
    DatabaseInUse,
    #[error("auth: {0}. Nothing was changed.")]
    Damaged(String),
    #[error("auth: could not remove the unencrypted {name}: {source}. Still unlocked.")]
    PlaintextNotRemoved {
        name: String,
        source: std::io::Error,
    },
    #[error("auth: database: {0}")]
    Database(rusqlite::Error),
    #[error("{0}")]
    Crypto(#[from] CryptoError),
    #[error("{0}")]
    Argon2(#[from] Argon2Error),
    #[error("{0}")]
    KeyStore(#[from] SecureStoreError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}

impl AuthError {
    /// Equivalent of Swift `error == AuthError.x` for the payload-free cases.
    pub fn is_invalid_password(&self) -> bool {
        matches!(self, AuthError::InvalidPassword)
    }
}

// Field order is alphabetical so serde_json output has sorted keys like
// Swift's `.sortedKeys`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub debug_mode: bool,
    pub minimize_to_tray: bool,
    pub notifications_enabled: bool,
    pub start_at_login: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthData {
    pub app_settings: AppSettings,
    pub enabled: bool,
    pub failed_attempts: i64,
    /// The salt of the format 1 password this one was migrated from.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub legacy_salt: String,
    pub lockout_until: String,
    pub password_hash: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockoutStatus {
    pub failed_attempts: i64,
    pub locked_until: String,
    pub is_locked: bool,
    pub retry_after_secs: i64,
}

#[derive(Debug, Clone, Default)]
pub struct AuthStatus {
    pub setup: bool,
    pub unlocked: bool,
    pub locked_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    pub lockout: LockoutStatus,
    /// Locked, but settings are on disk unencrypted.
    pub plaintext_left: bool,
}

struct State {
    unlocked: bool,
    enc_key: Option<Vec<u8>>,
    auth_data: AuthData,
    locked_at: Option<DateTime<Utc>>,
}

type SleepFn = Arc<dyn Fn(Duration) + Send + Sync>;

/// Manages password-based unlock, config encryption, and rate limiting.
pub struct AuthService {
    state: Mutex<State>,
    auth_file: PathBuf,
    config_dir: PathBuf,
    logger: Logger,
    key_store: Option<Arc<dyn SecureStore>>,
    key_prefix: String,
    sleep: Mutex<SleepFn>,
}

impl AuthService {
    pub fn new(
        config_dir: &str,
        logger: &Logger,
        key_store: Option<Arc<dyn SecureStore>>,
    ) -> Result<AuthService, AuthError> {
        if config_dir.is_empty() {
            return Err(AuthError::NotSetup);
        }
        let config_dir_p = PathBuf::from(config_dir);
        let auth_file = config_dir_p.join("auth.json");
        // Before anything on disk is touched.
        let auth_data = read_auth_data(&config_dir_p)?;

        let svc = AuthService {
            state: Mutex::new(State {
                unlocked: false,
                enc_key: None,
                auth_data,
                locked_at: None,
            }),
            auth_file,
            config_dir: config_dir_p,
            logger: logger.clone(),
            key_store,
            key_prefix: remembered_key_prefix(config_dir),
            sleep: Mutex::new(Arc::new(std::thread::sleep)),
        };

        {
            let mut st = svc.state.lock();
            svc.recover_from_crash(&st);
            if !st.auth_data.enabled {
                st.unlocked = true;
                svc.logger.info("auth: not configured, app is open", &[]);
            } else {
                st.unlocked = false;
                svc.resume_remembered_key(&mut st);
                svc.logger.info(
                    if st.unlocked {
                        "auth: resumed from OS keychain"
                    } else {
                        "auth: configured, app is locked"
                    },
                    &[],
                );
            }
        }
        Ok(svc)
    }

    /// Replace the delay sleeper (tests).
    pub fn set_sleep(&self, f: impl Fn(Duration) + Send + Sync + 'static) {
        *self.sleep.lock() = Arc::new(f);
    }

    /// Account name under which the remembered key is stored, if one is.
    pub fn key_account(&self) -> Option<String> {
        let id = fs::read_to_string(self.config_dir.join(KEY_ID_FILE)).ok()?;
        Some(format!("{}/{}", self.key_prefix, id.trim()))
    }

    /// The account Swift and earlier builds used. Never read: an item another
    /// program saved may refuse to be changed, and reading it asks the user.
    fn legacy_key_account(&self) -> String {
        self.key_prefix.replacen("/v2/", "/v1/", 1)
    }

    pub fn is_setup(&self) -> bool {
        self.state.lock().auth_data.enabled
    }

    pub fn is_unlocked(&self) -> bool {
        self.state.lock().unlocked
    }

    /// Any config files still encrypted on disk (.enc)?
    pub fn has_encrypted_config(&self) -> bool {
        ENC_FILES.iter().any(|n| self.config_dir.join(n).exists())
    }

    /// Marks the app unlocked without a decryption key. Only valid when no
    /// .enc files exist (config already plaintext — dev restart / crash path).
    pub fn open_plaintext_session(&self) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        if !st.auth_data.enabled || st.unlocked {
            st.unlocked = true;
            return Ok(());
        }
        if self.has_encrypted_config() {
            return Err(AuthError::NotUnlocked);
        }
        st.unlocked = true;
        self.logger
            .info("auth: opened plaintext session (no re-encrypt key)", &[]);
        Ok(())
    }

    pub fn status(&self) -> AuthStatus {
        let st = self.state.lock();
        AuthStatus {
            setup: st.auth_data.enabled,
            unlocked: st.unlocked,
            locked_at: st.locked_at,
            enabled: st.auth_data.enabled,
            lockout: lockout_status_locked(&st.auth_data),
            plaintext_left: st.auth_data.enabled
                && !st.unlocked
                && CONFIG_FILES
                    .iter()
                    .any(|n| self.config_dir.join(n).is_file()),
        }
    }

    pub fn lockout_status(&self) -> LockoutStatus {
        lockout_status_locked(&self.state.lock().auth_data)
    }

    pub fn setup_password(&self, password: &str) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        if st.auth_data.enabled {
            return Err(AuthError::AlreadySetup);
        }
        if password.chars().count() < 4 {
            return Err(AuthError::PasswordTooShort);
        }

        let (hash, key) = argon2id::create(password)?;

        st.auth_data = AuthData {
            enabled: true,
            password_hash: hash,
            failed_attempts: 0,
            legacy_salt: String::new(),
            lockout_until: String::new(),
            app_settings: st.auth_data.app_settings.clone(),
        };
        self.save_auth_data(&st.auth_data)?;
        self.remember_key(&key);
        st.enc_key = Some(key);
        st.unlocked = true;
        self.logger.info("auth: password set up", &[]);
        Ok(())
    }

    pub fn unlock(&self, password: &str) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        if !st.auth_data.enabled {
            return Err(AuthError::NotSetup);
        }
        if st.unlocked {
            return Ok(());
        }

        if let Some(remaining) = active_lockout_remaining(&st.auth_data) {
            return Err(AuthError::Locked {
                retry_after_secs: remaining,
            });
        }
        st.auth_data.lockout_until.clear();

        if st.auth_data.failed_attempts >= MAX_ATTEMPTS_BEFORE_DELAY
            && st.auth_data.failed_attempts < MAX_ATTEMPTS_BEFORE_LOCK
        {
            let delay = 2u64.pow((st.auth_data.failed_attempts - MAX_ATTEMPTS_BEFORE_DELAY) as u32);
            let sleep = self.sleep.lock().clone();
            drop(st);
            sleep(Duration::from_secs(delay));
            st = self.state.lock();
            if st.unlocked {
                return Ok(());
            }
        }

        let Some(mut key) = argon2id::open(password, &st.auth_data.password_hash) else {
            st.auth_data.failed_attempts += 1;
            if st.auth_data.failed_attempts >= MAX_ATTEMPTS_BEFORE_LOCK {
                st.auth_data.lockout_until =
                    rfc3339(Utc::now() + chrono::Duration::seconds(LOCKOUT_DURATION_SECS));
                st.auth_data.failed_attempts = 0;
                self.logger
                    .warn("auth: too many failed attempts, locked", &[]);
            }
            let _ = self.save_auth_data(&st.auth_data);
            return Err(AuthError::InvalidPassword);
        };

        self.decrypt_with_password(password, &key, &st.auth_data)?;

        st.auth_data.failed_attempts = 0;
        st.auth_data.lockout_until.clear();
        let _ = self.save_auth_data(&st.auth_data);
        if let Some(new_key) = self.rekey_on_unlock(&mut st, password) {
            crypto::zero_bytes(&mut key);
            key = new_key;
        }
        self.remember_key(&key);
        st.enc_key = Some(key);
        st.unlocked = true;
        st.locked_at = None;
        self.logger.info("auth: unlocked", &[]);
        Ok(())
    }

    /// Re-encrypt files, remove remembered key, zero the key. When the files
    /// cannot be encrypted the app stays unlocked and nothing on disk changes.
    pub fn lock(&self) -> Result<(), AuthError> {
        {
            let mut st = self.state.lock();
            if st.unlocked
                && let Some(key) = &st.enc_key
            {
                self.encrypt_config_files(key)?;
                Self::drop_key(&mut st);
            }
        }
        self.forget_remembered_key()
    }

    /// Re-encrypt files before shutdown but keep the remembered key so a later
    /// process owned by the same OS user can resume.
    pub fn suspend(&self) {
        let mut st = self.state.lock();
        if !st.unlocked {
            return;
        }
        let Some(key) = &st.enc_key else {
            return;
        };
        match self.encrypt_config_files(key) {
            Ok(()) => {}
            // The process that still has the database open encrypts it later.
            Err(AuthError::DatabaseInUse) => self
                .logger
                .info("auth: config left open for another process", &[]),
            Err(e) => self
                .logger
                .error_err("auth: encrypt on lock failed", &e, &[]),
        }
        Self::drop_key(&mut st);
    }

    fn drop_key(st: &mut State) {
        if let Some(mut key) = st.enc_key.take() {
            crypto::zero_bytes(&mut key);
        }
        st.unlocked = false;
        st.locked_at = Some(Utc::now());
    }

    /// The files are plaintext while unlocked, so only the hash changes: there
    /// is no moment at which a file needs a password `auth.json` does not hold.
    pub fn change_password(&self, old: &str, new: &str) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        self.check_password(&st, old)?;
        if new.chars().count() < 4 {
            return Err(AuthError::PasswordTooShort);
        }
        self.reclaim_config_files(old, &st.auth_data)?;
        self.forget_remembered_key()?;

        let (new_hash, new_key) = argon2id::create(new)?;
        let data = AuthData {
            legacy_salt: String::new(),
            password_hash: new_hash,
            ..st.auth_data.clone()
        };
        self.save_auth_data(&data)?;
        st.auth_data = data;
        if let Some(mut old_k) = st.enc_key.replace(new_key) {
            crypto::zero_bytes(&mut old_k);
        }
        self.logger.info("auth: password changed", &[]);
        Ok(())
    }

    pub fn remove_password(&self, password: &str) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        self.check_password(&st, password)?;
        self.reclaim_config_files(password, &st.auth_data)?;
        match fs::remove_file(&self.auth_file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        if let Some(mut k) = st.enc_key.take() {
            crypto::zero_bytes(&mut k);
        }
        st.auth_data = AuthData::default();
        st.unlocked = true;
        self.logger.info("auth: password removed", &[]);
        Ok(())
    }

    fn check_password(&self, st: &State, password: &str) -> Result<(), AuthError> {
        if !st.auth_data.enabled {
            return Err(AuthError::NotSetup);
        }
        if !st.unlocked {
            return Err(AuthError::NotUnlocked);
        }
        if !argon2id::verify(password, &st.auth_data.password_hash) {
            return Err(AuthError::InvalidPassword);
        }
        Ok(())
    }

    /// Read user-facing settings persisted in auth.json.
    pub fn app_settings(&self) -> AppSettings {
        self.state.lock().auth_data.app_settings.clone()
    }

    pub fn set_app_settings(&self, s: AppSettings) -> Result<(), AuthError> {
        let mut st = self.state.lock();
        st.auth_data.app_settings = s;
        self.save_auth_data(&st.auth_data)
    }

    // --- Internal ----------------------------------------------------------

    fn save_auth_data(&self, data: &AuthData) -> Result<(), AuthError> {
        let json = serde_json::to_vec_pretty(data)?;
        if let Some(dir) = self.auth_file.parent() {
            fs::create_dir_all(dir)?;
        }
        crypto::write_atomic_0600(&self.auth_file, &json)?;
        Ok(())
    }

    /// If both plaintext and .enc exist: auth enabled → keep .enc; disabled →
    /// keep plaintext.
    fn recover_from_crash(&self, st: &State) {
        let _files = self.lock_files();
        self.remove_leftover_temp_files();
        for name in CONFIG_FILES {
            let base = self.config_dir.join(name);
            let enc = with_suffix(&base, ".enc");
            if !(base.exists() && enc.exists()) {
                continue;
            }
            if st.auth_data.enabled {
                let _ = fs::remove_file(&base);
                let _ = fs::remove_file(with_suffix(&base, "-wal"));
                let _ = fs::remove_file(with_suffix(&base, "-shm"));
                self.logger.warn(
                    "auth: crash recovery - removed plaintext",
                    &[("file", name)],
                );
            } else {
                // Never delete encrypted data: keep it under another name.
                let mut aside = with_suffix(&enc, ".orphan");
                let mut n = 1;
                while aside.exists() {
                    n += 1;
                    aside = with_suffix(&enc, &format!(".orphan{n}"));
                }
                let _ = fs::rename(&enc, &aside);
                self.logger.warn(
                    "auth: no password is set; an encrypted file was set aside",
                    &[("file", name)],
                );
            }
        }
    }

    /// Keeps other processes away from the config files while they are moved
    /// between plaintext and `.enc`. Released on drop.
    fn lock_files(&self) -> Option<fs::File> {
        let dir = fs::File::open(&self.config_dir).ok()?;
        // SAFETY: valid open fd owned by `dir`.
        unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX) };
        Some(dir)
    }

    /// A kill during a write leaves `.<name>.<random>.tmp`, maybe in plaintext.
    /// Writers hold `lock_files`, so under it every such file is a leftover.
    fn remove_leftover_temp_files(&self) {
        for entry in fs::read_dir(&self.config_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tmp")
                && CONFIG_FILES
                    .iter()
                    .any(|c| name.starts_with(&format!(".{c}.")))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Write every `.enc`, then remove the plaintext. On error the plaintext is
    /// untouched and no `.enc` is left.
    fn encrypt_config_files(&self, key: &[u8]) -> Result<(), AuthError> {
        let files = self.lock_files();
        let sources: Vec<PathBuf> = CONFIG_FILES
            .iter()
            .map(|n| self.config_dir.join(n))
            .filter(|p| p.exists())
            .collect();
        let write_all = || -> Result<(), AuthError> {
            for src in &sources {
                if src.extension().is_some_and(|e| e == "db") {
                    fold_write_ahead_log(src)?;
                }
                let enc = with_suffix(src, ".enc");
                // rclone leaves an empty `rclone.conf` once the last remote
                // goes. Swift 0.6.0 cannot decrypt an empty `.enc`, so do not
                // write one.
                if fs::metadata(src)?.len() == 0 {
                    let _ = fs::remove_file(&enc);
                    continue;
                }
                crypto::encrypt_file(&path_str(src), &path_str(&enc), key)?;
            }
            Ok(())
        };
        if let Err(e) = write_all() {
            for src in &sources {
                let _ = fs::remove_file(with_suffix(src, ".enc"));
            }
            return Err(e);
        }
        if let Some(dir) = &files {
            let _ = dir.sync_all();
        }
        // Rename first: it either works for every file or is undone, so the
        // app never says "locked" with a plaintext file still in place.
        let aside = |src: &Path| {
            let name = src.file_name().unwrap_or_default().to_string_lossy();
            src.with_file_name(format!(".{name}.lock.tmp"))
        };
        for (i, src) in sources.iter().enumerate() {
            if let Err(source) = fs::rename(src, aside(src)) {
                let undone = sources[..i]
                    .iter()
                    .all(|done| fs::rename(aside(done), done).is_ok());
                // The next start removes files set aside, so an `.enc` may go
                // only when every plaintext file is back.
                for src in sources.iter().filter(|_| undone) {
                    let _ = fs::remove_file(with_suffix(src, ".enc"));
                }
                let name = src.file_name().unwrap_or_default();
                return Err(AuthError::PlaintextNotRemoved {
                    name: name.to_string_lossy().into_owned(),
                    source,
                });
            }
        }
        for src in &sources {
            if let Err(e) = fs::remove_file(aside(src)) {
                // The next start removes it.
                self.logger
                    .error_err("auth: plaintext not removed on lock", &e, &[]);
            }
            let _ = fs::remove_file(with_suffix(src, "-wal"));
            let _ = fs::remove_file(with_suffix(src, "-shm"));
        }
        Ok(())
    }

    /// Decrypt every `.enc` beside its target, then move them all into place.
    /// On a decryption error no plaintext is left.
    fn decrypt_config_files(&self, key: &[u8]) -> Result<(), AuthError> {
        let _files = self.lock_files();
        let bases: Vec<PathBuf> = CONFIG_FILES
            .iter()
            .map(|n| self.config_dir.join(n))
            .filter(|b| with_suffix(b, ".enc").exists())
            .collect();
        let temp = |base: &Path| {
            let name = base.file_name().unwrap_or_default().to_string_lossy();
            base.with_file_name(format!(".{name}.unlock.tmp"))
        };
        let run = || -> Result<(), AuthError> {
            for base in &bases {
                let enc = with_suffix(base, ".enc");
                crypto::decrypt_file(&path_str(&enc), &path_str(&temp(base)), key)?;
            }
            // Every file is in place before any `.enc` goes.
            for (i, base) in bases.iter().enumerate() {
                if let Err(e) = fs::rename(temp(base), base) {
                    for done in &bases[..i] {
                        let _ = fs::remove_file(done);
                    }
                    return Err(e.into());
                }
            }
            for base in &bases {
                let _ = fs::remove_file(with_suffix(base, ".enc"));
            }
            Ok(())
        };
        let res = run();
        if res.is_err() {
            for base in &bases {
                let _ = fs::remove_file(temp(base));
            }
        }
        res
    }

    /// While unlocked the plaintext is the live copy, so an `.enc` beside it is
    /// stale. An `.enc` on its own was written by another process (a
    /// one-shot of an earlier build encrypts on exit): decrypt it before its key goes away.
    fn reclaim_config_files(&self, password: &str, data: &AuthData) -> Result<(), AuthError> {
        for name in CONFIG_FILES {
            let base = self.config_dir.join(name);
            if base.exists() {
                match fs::remove_file(with_suffix(&base, ".enc")) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        if !self.has_encrypted_config() {
            return Ok(());
        }
        let mut key =
            argon2id::open(password, &data.password_hash).ok_or(AuthError::InvalidPassword)?;
        let res = self.decrypt_with_password(password, &key, data);
        crypto::zero_bytes(&mut key);
        res
    }

    /// [`Self::decrypt_config_files`], and when `key` does not fit a folder
    /// migrated from format 1, with the format 1 key of the same password.
    fn decrypt_with_password(
        &self,
        password: &str,
        key: &[u8],
        data: &AuthData,
    ) -> Result<(), AuthError> {
        match self.decrypt_config_files(key) {
            Err(AuthError::Crypto(CryptoError::DecryptionFailed))
                if !data.legacy_salt.is_empty() =>
            {
                let salt = STANDARD_NO_PAD
                    .decode(&data.legacy_salt)
                    .map_err(|_| CryptoError::DecryptionFailed)?;
                let mut old = argon2id::derive_key(password, &salt)?;
                let res = self.decrypt_config_files(&old);
                crypto::zero_bytes(&mut old);
                res
            }
            other => other,
        }
    }

    /// Move to a new salt when the stored password is format 1, or was migrated
    /// without one. Returns the new key, `None` when nothing changed: the old
    /// key then stays in use and the next unlock tries again.
    fn rekey_on_unlock(&self, st: &mut State, password: &str) -> Option<Vec<u8>> {
        let hash = &st.auth_data.password_hash;
        let salt = STANDARD_NO_PAD.encode(argon2id::extract_salt(hash).ok()?);
        // Format 2 with the format 1 salt: migrated without the password.
        if !argon2id::is_v1(hash) && st.auth_data.legacy_salt != salt {
            return None;
        }
        let legacy_salt = salt;
        let (password_hash, key) = argon2id::create(password).ok()?;
        let data = AuthData {
            legacy_salt,
            password_hash,
            ..st.auth_data.clone()
        };
        self.replace_password_hash(st, data).then_some(key)
    }

    /// A remembered format 1 key is the Argon2id output, so format 2 can be
    /// written from it without the password. Returns the new key.
    fn rekey_remembered(&self, st: &mut State, key: &[u8]) -> Option<Vec<u8>> {
        let hash = &st.auth_data.password_hash;
        if argon2id::v1_stored_key(hash)? != key {
            return None;
        }
        let salt = argon2id::extract_salt(hash).ok()?;
        let (password_hash, new_key) = argon2id::encode(&salt, key);
        let data = AuthData {
            legacy_salt: STANDARD_NO_PAD.encode(salt),
            password_hash,
            ..st.auth_data.clone()
        };
        self.replace_password_hash(st, data).then_some(new_key)
    }

    /// Write a password entry that needs another key. Only while every file is
    /// plaintext and no other process has the database open: anything encrypted
    /// with the old key, now or later, would not open with the new one.
    fn replace_password_hash(&self, st: &mut State, data: AuthData) -> bool {
        let files = self.lock_files();
        for name in CONFIG_FILES {
            let base = self.config_dir.join(name);
            let enc = with_suffix(&base, ".enc");
            if !enc.exists() {
                continue;
            }
            // Beside its plaintext an `.enc` is stale.
            if !base.exists() || fs::remove_file(&enc).is_err() {
                return false;
            }
        }
        let db = self.config_dir.join("gn-drive.db");
        if db.exists()
            && let Err(e) = fold_write_ahead_log(&db)
        {
            self.logger
                .warn_err("auth: password format not updated yet", &e, &[]);
            return false;
        }
        // The `.enc` files must be gone on disk before the key changes.
        if files.is_some_and(|dir| dir.sync_all().is_err()) {
            return false;
        }
        if let Err(e) = self.save_auth_data(&data) {
            self.logger
                .warn_err("auth: password format not updated yet", &e, &[]);
            return false;
        }
        st.auth_data = data;
        self.logger.info("auth: password format updated", &[]);
        true
    }

    fn resume_remembered_key(&self, st: &mut State) {
        let Some(ks) = &self.key_store else {
            return;
        };
        if !self.has_encrypted_config() {
            return;
        }
        let Some(account) = self.key_account() else {
            return;
        };
        let Ok(mut key) = ks.get(&account) else {
            return;
        };
        if key.len() != argon2id::KEY_LENGTH {
            self.logger
                .warn("auth: remembered key has invalid length", &[]);
            let _ = self.forget_remembered_key();
            return;
        }
        if let Err(e) = self.decrypt_config_files(&key) {
            crypto::zero_bytes(&mut key);
            self.logger
                .warn_err("auth: remembered key could not decrypt config", &e, &[]);
            let _ = self.forget_remembered_key();
            return;
        }
        if let Some(new_key) = self.rekey_remembered(st, &key) {
            crypto::zero_bytes(&mut key);
            key = new_key;
            self.remember_key(&key);
        }
        st.enc_key = Some(key);
        st.unlocked = true;
        st.locked_at = None;
    }

    fn remember_key(&self, key: &[u8]) {
        let Some(ks) = &self.key_store else {
            return;
        };
        let current = self.key_account();
        if let Some(account) = &current
            && ks.set(account, key).is_ok()
        {
            return;
        }
        // No item yet, or one this build may not change (another program or an
        // earlier signature saved it): take a new name.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let account = format!("{}/{id}", self.key_prefix);
        if let Err(e) = ks.set(&account, key) {
            self.logger.warn_err("auth: store remembered key", &e, &[]);
            return;
        }
        if let Err(e) = crypto::write_atomic_0600(&self.config_dir.join(KEY_ID_FILE), id.as_bytes())
        {
            self.logger.warn_err("auth: store remembered key", &e, &[]);
        }
    }

    /// After this the app no longer unlocks by itself, even when the keychain
    /// refuses to delete the item: its name is what gets forgotten.
    fn forget_remembered_key(&self) -> Result<(), AuthError> {
        let account = self.key_account();
        match fs::remove_file(self.config_dir.join(KEY_ID_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        if let Some(ks) = &self.key_store {
            for name in account.into_iter().chain([self.legacy_key_account()]) {
                if let Err(e) = ks.delete(&name) {
                    self.logger
                        .warn_err("auth: keychain item not deleted", &e, &[]);
                }
            }
        }
        Ok(())
    }
}

/// Whether a master password is set, read without opening or changing anything.
pub fn password_set(config_dir: &str) -> Result<bool, AuthError> {
    Ok(read_auth_data(Path::new(config_dir))?.enabled)
}

fn read_auth_data(config_dir: &Path) -> Result<AuthData, AuthError> {
    let file = config_dir.join("auth.json");
    let damaged = |what: &str| {
        AuthError::Damaged(format!(
            "{what}. Restore auth.json from a backup of {}",
            config_dir.display()
        ))
    };
    let data = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice::<AuthData>(&bytes)
            .map_err(|_| damaged("auth.json is damaged"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => AuthData::default(),
        Err(e) => return Err(damaged(&format!("auth.json cannot be read ({e})"))),
    };
    if data.enabled {
        if argon2id::extract_salt(&data.password_hash).is_err() {
            return Err(damaged("auth.json holds no usable password"));
        }
    } else if CONFIG_FILES.iter().any(|name| {
        config_dir.join(format!("{name}.enc")).exists() && !config_dir.join(name).exists()
    }) {
        return Err(damaged(
            "there are encrypted settings but auth.json holds no password",
        ));
    }
    Ok(data)
}

/// Put everything in the write-ahead log into the database file and prove that
/// no other connection is open: SQLite leaves WAL mode only for the last one.
/// Encrypting under another connection would drop what it wrote.
fn fold_write_ahead_log(db: &Path) -> Result<(), AuthError> {
    use rusqlite::{Connection, ErrorCode, OpenFlags};
    let left_wal =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|c| {
            c.busy_timeout(Duration::from_millis(500))?;
            c.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
        });
    match left_wal {
        Ok(mode) if mode == "wal" => Err(AuthError::DatabaseInUse),
        Ok(_) => Ok(()),
        Err(e) => match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                Err(AuthError::DatabaseInUse)
            }
            // Not SQLite, so there is no log to lose.
            Some(ErrorCode::NotADatabase) => Ok(()),
            _ => Err(AuthError::Database(e)),
        },
    }
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn lockout_status_locked(d: &AuthData) -> LockoutStatus {
    let mut status = LockoutStatus {
        failed_attempts: d.failed_attempts,
        locked_until: d.lockout_until.clone(),
        ..Default::default()
    };
    if let Some(remaining) = active_lockout_remaining(d) {
        status.is_locked = true;
        status.retry_after_secs = remaining;
    }
    if !status.is_locked && d.failed_attempts >= MAX_ATTEMPTS_BEFORE_DELAY {
        status.retry_after_secs = 2i64.pow((d.failed_attempts - MAX_ATTEMPTS_BEFORE_DELAY) as u32);
    }
    status
}

/// `Some(ceil seconds remaining)` if `lockout_until` parses and is in the future.
fn active_lockout_remaining(d: &AuthData) -> Option<i64> {
    if d.lockout_until.is_empty() {
        return None;
    }
    let t = parse_rfc3339(&d.lockout_until)?;
    let ms = (t - Utc::now()).num_milliseconds();
    if ms <= 0 {
        return None;
    }
    Some((ms + 999) / 1000)
}

/// RFC3339, second precision, `Z` suffix (ISO8601DateFormatter internet date-time).
pub fn rfc3339(d: DateTime<Utc>) -> String {
    d.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Port of `NSString.standardizingPath` for the cases that matter here:
/// expands a leading `~`, collapses `//` and `.`, resolves `..` in absolute
/// paths, strips the trailing slash, and on macOS strips a leading `/private`
/// when the remainder starts with `/var`, `/tmp` or `/etc` and exists.
pub fn standardizing_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let mut p = path.to_string();
    if p == "~" || p.starts_with("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        p = format!("{home}{}", &p[1..]);
    }
    let absolute = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." if absolute => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let mut s = if absolute {
        format!("/{}", out.join("/"))
    } else {
        out.join("/")
    };
    if cfg!(target_os = "macos")
        && let Some(rest) = s.strip_prefix("/private")
        && ["/var", "/tmp", "/etc"]
            .iter()
            .any(|p| rest == *p || rest.starts_with(&format!("{p}/")))
        && Path::new(rest).exists()
    {
        s = rest.to_string();
    }
    s
}

/// `remember-unlock/v1/` + sha256 hex of the standardized config dir.
pub fn remembered_key_prefix(config_dir: &str) -> String {
    let canonical = standardizing_path(config_dir);
    format!(
        "remember-unlock/v2/{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::MemorySecureStore;
    use std::sync::OnceLock;

    fn log() -> Logger {
        Logger::quiet()
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn d(t: &tempfile::TempDir) -> String {
        t.path().to_string_lossy().into_owned()
    }

    fn mem() -> Arc<MemorySecureStore> {
        Arc::new(MemorySecureStore::new())
    }

    fn new_svc(t: &tempfile::TempDir, ks: Option<Arc<MemorySecureStore>>) -> AuthService {
        let svc = AuthService::new(&d(t), &log(), ks.map(|k| k as Arc<dyn SecureStore>)).unwrap();
        svc.set_sleep(|_| {});
        svc
    }

    /// One shared real hash of "secret" (hashing is ~100ms each).
    fn shared_hash() -> &'static str {
        static H: OnceLock<String> = OnceLock::new();
        H.get_or_init(|| argon2id::create("secret").unwrap().0)
    }

    fn write_auth(t: &tempfile::TempDir, data: &AuthData) {
        fs::write(
            t.path().join("auth.json"),
            serde_json::to_vec_pretty(data).unwrap(),
        )
        .unwrap();
    }

    fn seeded(failed: i64, lockout_until: &str) -> AuthData {
        AuthData {
            enabled: true,
            password_hash: shared_hash().to_string(),
            failed_attempts: failed,
            lockout_until: lockout_until.to_string(),
            ..Default::default()
        }
    }

    fn read(t: &tempfile::TempDir, n: &str) -> String {
        fs::read_to_string(t.path().join(n)).unwrap()
    }

    fn exists(t: &tempfile::TempDir, n: &str) -> bool {
        t.path().join(n).exists()
    }

    /// A remembered key as a previous process would have left it.
    fn seed_key(t: &tempfile::TempDir, ks: &MemorySecureStore, key: &[u8]) -> String {
        fs::write(t.path().join(KEY_ID_FILE), "seeded").unwrap();
        let account = format!("{}/seeded", remembered_key_prefix(&d(t)));
        ks.set(&account, key).unwrap();
        account
    }

    const RC: &str = "[gdrive]\ntype = drive\n";

    #[test]
    fn requires_config_dir() {
        assert!(matches!(
            AuthService::new("", &log(), None),
            Err(AuthError::NotSetup)
        ));
    }

    #[test]
    fn first_run_is_open() {
        let t = dir();
        let s = new_svc(&t, None);
        assert!(!s.is_setup());
        assert!(s.is_unlocked());
        let st = s.status();
        assert!(!st.setup && st.unlocked && !st.enabled && st.locked_at.is_none());
        assert_eq!(s.lockout_status(), LockoutStatus::default());
    }

    #[test]
    fn error_messages_match_rpc_texts() {
        assert_eq!(
            AuthError::NotSetup.to_string(),
            "auth: no master password is configured"
        );
        assert_eq!(
            AuthError::AlreadySetup.to_string(),
            "auth: a master password is already configured"
        );
        assert_eq!(AuthError::NotUnlocked.to_string(), "auth: app is locked");
        assert_eq!(
            AuthError::InvalidPassword.to_string(),
            "auth: invalid password"
        );
        assert_eq!(
            AuthError::AlreadyUnlocked.to_string(),
            "auth: already unlocked"
        );
        assert_eq!(
            AuthError::PasswordTooShort.to_string(),
            "auth: password must be at least 4 characters"
        );
        assert_eq!(
            AuthError::Locked {
                retry_after_secs: 42
            }
            .to_string(),
            "auth: too many attempts — retry in 42s"
        );
    }

    #[test]
    fn setup_lock_unlock_change_remove_flow() {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        fs::write(t.path().join("gn-drive.db"), b"dbbytes").unwrap();
        fs::write(t.path().join("gn-drive.db-wal"), b"wal").unwrap();
        fs::write(t.path().join("gn-drive.db-shm"), b"shm").unwrap();
        let ks = mem();
        let s = new_svc(&t, Some(ks.clone()));

        assert!(matches!(
            s.setup_password("abc"),
            Err(AuthError::PasswordTooShort)
        ));
        s.setup_password("testpass").unwrap();
        assert!(s.is_setup() && s.is_unlocked());
        assert!(matches!(
            s.setup_password("another"),
            Err(AuthError::AlreadySetup)
        ));
        // key remembered, raw 32 bytes
        assert_eq!(ks.get(&s.key_account().unwrap()).unwrap().len(), 32);
        // auth.json 0600
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(t.path().join("auth.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }

        s.lock().unwrap();
        assert!(!s.is_unlocked());
        assert!(s.status().locked_at.is_some());
        assert!(exists(&t, "rclone.conf.enc") && exists(&t, "gn-drive.db.enc"));
        assert!(!exists(&t, "rclone.conf") && !exists(&t, "gn-drive.db"));
        assert!(!exists(&t, "gn-drive.db-wal") && !exists(&t, "gn-drive.db-shm"));
        assert!(s.has_encrypted_config());
        // lock() forgets remembered key
        assert_eq!(s.key_account(), None);

        assert!(matches!(s.unlock("nope"), Err(AuthError::InvalidPassword)));
        assert_eq!(s.lockout_status().failed_attempts, 1);
        s.unlock("testpass").unwrap();
        assert!(s.is_unlocked() && s.status().locked_at.is_none());
        assert_eq!(read(&t, "rclone.conf"), RC);
        assert_eq!(read(&t, "gn-drive.db"), "dbbytes");
        assert!(!s.has_encrypted_config());
        assert_eq!(s.lockout_status().failed_attempts, 0);
        s.unlock("whatever").unwrap(); // already unlocked → noop

        // change password
        assert!(matches!(
            s.change_password("bad", "newpass"),
            Err(AuthError::InvalidPassword)
        ));
        assert!(matches!(
            s.change_password("testpass", "ab"),
            Err(AuthError::PasswordTooShort)
        ));
        s.change_password("testpass", "newpass").unwrap();
        assert!(s.is_unlocked());
        s.lock().unwrap();
        assert!(matches!(
            s.unlock("testpass"),
            Err(AuthError::InvalidPassword)
        ));
        s.unlock("newpass").unwrap();
        assert_eq!(read(&t, "rclone.conf"), RC);

        // remove password
        assert!(matches!(
            s.remove_password("bad"),
            Err(AuthError::InvalidPassword)
        ));
        s.remove_password("newpass").unwrap();
        assert!(!s.is_setup() && s.is_unlocked());
        assert!(!exists(&t, "auth.json"));
        assert!(!s.has_encrypted_config());
        assert_eq!(read(&t, "rclone.conf"), RC);
    }

    #[test]
    fn state_guards_not_setup_and_locked() {
        let t = dir();
        let s = new_svc(&t, None);
        assert!(matches!(s.unlock("x"), Err(AuthError::NotSetup)));
        assert!(matches!(
            s.change_password("a", "bbbb"),
            Err(AuthError::NotSetup)
        ));
        assert!(matches!(s.remove_password("a"), Err(AuthError::NotSetup)));
        s.lock().unwrap(); // noop when not set up

        write_auth(&t, &seeded(0, ""));
        let s = new_svc(&t, None);
        assert!(!s.is_unlocked());
        assert!(matches!(
            s.change_password("secret", "bbbb"),
            Err(AuthError::NotUnlocked)
        ));
        assert!(matches!(
            s.remove_password("secret"),
            Err(AuthError::NotUnlocked)
        ));
        s.lock().unwrap(); // noop when locked
    }

    #[test]
    fn lockout_counting_with_fake_sleep() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        let s = AuthService::new(&d(&t), &log(), None).unwrap();
        let sleeps = Arc::new(Mutex::new(Vec::<u64>::new()));
        let sl = sleeps.clone();
        s.set_sleep(move |dur| sl.lock().push(dur.as_secs()));

        // Attempts 1..=3: no delay. Attempt n+1 (n>=3) sleeps 2^(n-3).
        for i in 1..=3 {
            assert!(matches!(s.unlock("wrong"), Err(AuthError::InvalidPassword)));
            assert_eq!(s.lockout_status().failed_attempts, i);
        }
        assert!(sleeps.lock().is_empty());
        assert_eq!(s.lockout_status().retry_after_secs, 1);
        for _ in 4..=10 {
            assert!(matches!(s.unlock("wrong"), Err(AuthError::InvalidPassword)));
        }
        assert_eq!(*sleeps.lock(), vec![1, 2, 4, 8, 16, 32, 64]);

        // 10th failure → lockout, counter reset.
        let ls = s.lockout_status();
        assert!(ls.is_locked);
        assert_eq!(ls.failed_attempts, 0);
        assert!(
            ls.retry_after_secs > 290 && ls.retry_after_secs <= 300,
            "{ls:?}"
        );
        assert!(!ls.locked_until.is_empty());
        assert!(s.status().lockout.is_locked);
        // Persisted
        let disk: AuthData = serde_json::from_str(&read(&t, "auth.json")).unwrap();
        assert_eq!(disk.failed_attempts, 0);
        assert_eq!(disk.lockout_until, ls.locked_until);

        // Even the right password is refused while locked, with no extra sleep.
        match s.unlock("secret") {
            Err(AuthError::Locked { retry_after_secs }) => assert!(retry_after_secs > 290),
            other => panic!("expected Locked, got {other:?}"),
        }
        assert_eq!(sleeps.lock().len(), 7);
    }

    #[test]
    fn expired_lockout_is_cleared_and_bad_format_ignored() {
        let t = dir();
        let past = rfc3339(Utc::now() - chrono::Duration::seconds(5));
        write_auth(&t, &seeded(0, &past));
        let s = new_svc(&t, None);
        assert!(!s.lockout_status().is_locked);
        s.unlock("secret").unwrap();
        assert!(s.is_unlocked());
        let disk: AuthData = serde_json::from_str(&read(&t, "auth.json")).unwrap();
        assert_eq!(disk.lockout_until, "");

        let t2 = dir();
        write_auth(&t2, &seeded(0, "not-a-date"));
        let s2 = new_svc(&t2, None);
        let ls = s2.lockout_status();
        assert!(!ls.is_locked);
        assert_eq!(ls.locked_until, "not-a-date");
        s2.unlock("secret").unwrap();
    }

    #[test]
    fn delay_status_and_abort_if_unlocked_during_sleep() {
        let t = dir();
        write_auth(&t, &seeded(5, ""));
        let s = Arc::new(AuthService::new(&d(&t), &log(), None).unwrap());
        assert_eq!(s.lockout_status().retry_after_secs, 4);
        // During the (fake) sleep, someone else unlocks.
        let s2 = s.clone();
        s.set_sleep(move |dur| {
            assert_eq!(dur.as_secs(), 4);
            s2.open_plaintext_session().unwrap();
        });
        s.unlock("wrong-but-never-checked").unwrap();
        assert!(s.is_unlocked());
        assert_eq!(s.lockout_status().failed_attempts, 5);
    }

    #[test]
    fn active_lockout_future_rfc3339_with_offset() {
        let t = dir();
        let fut = (Utc::now() + chrono::Duration::seconds(7200))
            .with_timezone(&chrono::FixedOffset::east_opt(7 * 3600).unwrap())
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        write_auth(&t, &seeded(0, &fut));
        let s = new_svc(&t, None);
        let ls = s.lockout_status();
        assert!(ls.is_locked && ls.retry_after_secs > 3600 && ls.retry_after_secs <= 7200);
    }

    #[test]
    fn swift_written_auth_json_decodes() {
        // Exact shape produced by Swift `saveAuthData` (.prettyPrinted + .sortedKeys).
        let json = r#"{
  "app_settings" : {
    "debug_mode" : true,
    "minimize_to_tray" : false,
    "notifications_enabled" : true,
    "start_at_login" : true
  },
  "enabled" : true,
  "failed_attempts" : 2,
  "lockout_until" : "2026-01-02T03:04:05Z",
  "password_hash" : "$argon2id$v=19$m=65536,t=3,p=4$MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY$8NzLqIEkiqq9xKPWRlUxhDrI+gvfaXSzhbPDZPwSu70"
}"#;
        let t = dir();
        fs::write(t.path().join("auth.json"), json).unwrap();
        let s = new_svc(&t, None);
        assert!(s.is_setup() && !s.is_unlocked());
        let a = s.app_settings();
        assert_eq!(
            a,
            AppSettings {
                notifications_enabled: true,
                debug_mode: true,
                minimize_to_tray: false,
                start_at_login: true
            }
        );
        let ls = s.lockout_status();
        assert_eq!(ls.failed_attempts, 2);
        assert_eq!(ls.locked_until, "2026-01-02T03:04:05Z");
        assert!(!ls.is_locked); // in the past
        // The vector hash is verifiable cross-implementation.
        s.unlock("correct horse battery").unwrap();
        assert!(s.is_unlocked());
    }

    #[test]
    fn auth_json_written_sorted_pretty_with_exact_keys() {
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("pw-1234").unwrap();
        s.set_app_settings(AppSettings {
            debug_mode: true,
            ..Default::default()
        })
        .unwrap();
        let text = read(&t, "auth.json");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "app_settings",
                "enabled",
                "failed_attempts",
                "lockout_until",
                "password_hash"
            ]
        );
        let akeys: Vec<&String> = v["app_settings"].as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            [
                "debug_mode",
                "minimize_to_tray",
                "notifications_enabled",
                "start_at_login"
            ]
        );
        assert!(text.contains("\n  \"enabled\": true"));
        assert_eq!(v["app_settings"]["debug_mode"], true);
        assert!(
            v["password_hash"]
                .as_str()
                .unwrap()
                .starts_with("$argon2id-hkdf-v2$v=19$")
        );
    }

    #[test]
    fn app_settings_preserved_on_setup() {
        let t = dir();
        let s = new_svc(&t, None);
        s.set_app_settings(AppSettings {
            start_at_login: true,
            ..Default::default()
        })
        .unwrap();
        s.setup_password("abcd").unwrap();
        assert!(s.app_settings().start_at_login);
        let s2 = new_svc(&t, None);
        assert!(s2.app_settings().start_at_login);
    }

    #[test]
    fn crash_recovery_enabled_keeps_enc() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        for (n, c) in [
            ("rclone.conf", "plain"),
            ("rclone.conf.enc", "enc"),
            ("gn-drive.db", "p"),
            ("gn-drive.db.enc", "e"),
            ("gn-drive.db-wal", "w"),
            ("gn-drive.db-shm", "s"),
        ] {
            fs::write(t.path().join(n), c).unwrap();
        }
        let s = new_svc(&t, None);
        assert!(!s.is_unlocked());
        assert!(!exists(&t, "rclone.conf") && !exists(&t, "gn-drive.db"));
        assert!(!exists(&t, "gn-drive.db-wal") && !exists(&t, "gn-drive.db-shm"));
        assert_eq!(read(&t, "rclone.conf.enc"), "enc");
        assert_eq!(read(&t, "gn-drive.db.enc"), "e");
    }

    #[test]
    fn crash_recovery_disabled_keeps_plaintext() {
        let t = dir();
        for (n, c) in [
            ("rclone.conf", "plain"),
            ("rclone.conf.enc", "enc"),
            ("gn-drive.db", "p"),
            ("gn-drive.db.enc", "e"),
        ] {
            fs::write(t.path().join(n), c).unwrap();
        }
        let s = new_svc(&t, None);
        assert!(s.is_unlocked());
        assert_eq!(read(&t, "rclone.conf"), "plain");
        assert_eq!(read(&t, "gn-drive.db"), "p");
        assert!(!exists(&t, "rclone.conf.enc") && !exists(&t, "gn-drive.db.enc"));
    }

    #[test]
    fn remembered_key_resumes_after_suspend() {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        let ks = mem();
        {
            let s = new_svc(&t, Some(ks.clone()));
            s.setup_password("testpass").unwrap();
            s.suspend();
            assert!(!s.is_unlocked());
            assert!(exists(&t, "rclone.conf.enc") && !exists(&t, "rclone.conf"));
            // key still remembered after suspend
            assert_eq!(ks.get(&s.key_account().unwrap()).unwrap().len(), 32);
        }
        let s2 = new_svc(&t, Some(ks.clone()));
        assert!(s2.is_unlocked());
        assert_eq!(read(&t, "rclone.conf"), RC);
        assert!(!exists(&t, "rclone.conf.enc"));
        // Resumed service can lock again with the resumed key.
        s2.lock().unwrap();
        assert!(exists(&t, "rclone.conf.enc"));
        assert_eq!(s2.key_account(), None);
        let s3 = new_svc(&t, Some(ks));
        assert!(!s3.is_unlocked());
    }

    #[test]
    fn remembered_key_not_used_without_encrypted_config() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        let ks = mem();
        let account = seed_key(&t, &ks, &[7u8; 32]);
        let s = new_svc(&t, Some(ks.clone()));
        assert!(!s.is_unlocked());
        // key untouched
        assert!(ks.get(&account).is_ok());
    }

    #[test]
    fn remembered_key_bad_length_is_deleted() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        fs::write(t.path().join("rclone.conf.enc"), vec![0u8; 64]).unwrap();
        let ks = mem();
        let account = seed_key(&t, &ks, &[1u8; 5]);
        let s = new_svc(&t, Some(ks.clone()));
        assert!(!s.is_unlocked());
        assert_eq!(ks.get(&account), Err(SecureStoreError::NotFound));
    }

    #[test]
    fn remembered_key_wrong_key_is_deleted() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        // Encrypt with a different key.
        let other = [9u8; 32];
        fs::write(t.path().join("tmp"), "x").unwrap();
        crypto::encrypt_file(
            &format!("{}/tmp", d(&t)),
            &format!("{}/rclone.conf.enc", d(&t)),
            &other,
        )
        .unwrap();
        let ks = mem();
        let account = seed_key(&t, &ks, &[1u8; 32]);
        let s = new_svc(&t, Some(ks.clone()));
        assert!(!s.is_unlocked());
        assert_eq!(ks.get(&account), Err(SecureStoreError::NotFound));
        assert!(exists(&t, "rclone.conf.enc"));
    }

    #[test]
    fn open_plaintext_session_rules() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        let s = new_svc(&t, None);
        assert!(!s.is_unlocked());
        s.open_plaintext_session().unwrap();
        assert!(s.is_unlocked());

        let t2 = dir();
        write_auth(&t2, &seeded(0, ""));
        fs::write(t2.path().join("gn-drive.db.enc"), b"x").unwrap();
        let s2 = new_svc(&t2, None);
        assert!(matches!(
            s2.open_plaintext_session(),
            Err(AuthError::NotUnlocked)
        ));
        assert!(!s2.is_unlocked());
    }

    #[test]
    fn unlock_with_corrupt_enc_fails_and_stays_locked() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        fs::write(t.path().join("rclone.conf.enc"), vec![1u8; 64]).unwrap();
        let s = new_svc(&t, None);
        assert!(matches!(
            s.unlock("secret"),
            Err(AuthError::Crypto(CryptoError::DecryptionFailed))
        ));
        assert!(!s.is_unlocked());
        assert!(exists(&t, "rclone.conf.enc"));
    }

    #[test]
    fn standardizing_path_cases() {
        assert_eq!(standardizing_path("/tmp/a/../b//c/"), "/tmp/b/c");
        assert_eq!(standardizing_path("/a/./b"), "/a/b");
        assert_eq!(standardizing_path("/../a"), "/a");
        assert_eq!(standardizing_path("/"), "/");
        assert_eq!(standardizing_path(""), "");
        assert_eq!(standardizing_path("a/./b"), "a/b");
        assert_eq!(standardizing_path("rel/../../x"), "rel/../../x");
        assert_eq!(standardizing_path("/private/foo"), "/private/foo");
        assert_eq!(standardizing_path("/private/varx"), "/private/varx");
        assert_eq!(
            standardizing_path("/private/nonexistent-zz"),
            "/private/nonexistent-zz"
        );
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(standardizing_path("~/x"), format!("{home}/x"));
            assert_eq!(standardizing_path("~"), home);
        }
        if cfg!(target_os = "macos") {
            // Verified against NSString.standardizingPath on macOS.
            assert_eq!(standardizing_path("/private/var/folders"), "/var/folders");
            assert_eq!(standardizing_path("/private/var"), "/var");
            assert_eq!(standardizing_path("/private/etc/hosts"), "/etc/hosts");
            assert_eq!(standardizing_path("/private/tmp"), "/tmp");
            assert_eq!(
                standardizing_path("/private/tmp/gnd-nonexistent-zz"),
                "/private/tmp/gnd-nonexistent-zz"
            );
        }
    }

    #[test]
    fn remembered_key_prefix_format() {
        let a = remembered_key_prefix("/tmp/x/../y/");
        let expect = format!(
            "remember-unlock/v2/{}",
            hex::encode(Sha256::digest(b"/tmp/y"))
        );
        assert_eq!(a, expect);
        assert_eq!(a.len(), "remember-unlock/v2/".len() + 64);
        assert_eq!(remembered_key_prefix("/tmp/y//"), a);
    }

    #[test]
    fn rfc3339_roundtrip_second_precision() {
        let now = Utc::now();
        let s = rfc3339(now);
        assert!(s.ends_with('Z') && s.len() == 20, "{s}");
        assert_eq!(parse_rfc3339(&s).unwrap().timestamp(), now.timestamp());
        assert!(parse_rfc3339("2026-01-02T03:04:05+07:00").is_some());
        assert!(parse_rfc3339("garbage").is_none());
    }

    /// A database with one row that is only in the write-ahead log.
    fn wal_db(t: &tempfile::TempDir) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(t.path().join("gn-drive.db")).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE t(x); INSERT INTO t VALUES (1);",
        )
        .unwrap();
        c
    }

    fn rows(t: &tempfile::TempDir) -> i64 {
        rusqlite::Connection::open(t.path().join("gn-drive.db"))
            .and_then(|c| c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)))
            .unwrap_or(-1)
    }

    fn mode(t: &tempfile::TempDir, writable: bool) {
        use std::os::unix::fs::PermissionsExt;
        let m = if writable { 0o700 } else { 0o500 };
        fs::set_permissions(t.path(), fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn changing_the_password_never_leaves_files_no_password_opens() {
        // The old hash is on disk until auth.json is replaced. A crash before
        // that must not find a file encrypted with the new key.
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("testpass").unwrap();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        // Make auth.json impossible to replace, so the change stops there.
        fs::remove_file(t.path().join("auth.json")).unwrap();
        fs::create_dir_all(t.path().join("auth.json/x")).unwrap();
        // Any file work done before that point shows as a changed inode.
        use std::os::unix::fs::MetadataExt;
        let ino = |n: &str| fs::metadata(t.path().join(n)).unwrap().ino();
        let before = ino("rclone.conf");
        assert!(s.change_password("testpass", "newpass").is_err());
        assert_eq!(ino("rclone.conf"), before);
        assert_eq!(read(&t, "rclone.conf"), RC);
        // Still the old password, in memory too.
        s.change_password("newpass", "other").unwrap_err();
        assert!(s.is_unlocked());
    }

    #[test]
    fn locking_refuses_while_another_connection_has_the_database_open() {
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("testpass").unwrap();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        let other = wal_db(&t);
        assert!(matches!(s.lock(), Err(AuthError::DatabaseInUse)));
        assert!(s.is_unlocked() && !s.has_encrypted_config());
        assert_eq!(read(&t, "rclone.conf"), RC);
        other.execute("INSERT INTO t VALUES (2)", []).unwrap();
        drop(other);
        s.lock().unwrap();
        s.unlock("testpass").unwrap();
        assert_eq!(rows(&t), 2);
    }

    #[test]
    fn locking_folds_in_a_write_ahead_log_left_by_a_crash() {
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("testpass").unwrap();
        // Copy a live database with its log: what a kill leaves behind.
        let live = dir();
        let c = wal_db(&live);
        for n in ["gn-drive.db", "gn-drive.db-wal"] {
            fs::copy(live.path().join(n), t.path().join(n)).unwrap();
        }
        drop(c);
        s.lock().unwrap();
        assert!(!exists(&t, "gn-drive.db-wal"));
        s.unlock("testpass").unwrap();
        assert_eq!(rows(&t), 1);
    }

    #[test]
    fn a_lock_that_cannot_write_keeps_everything_readable_and_says_so() {
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("testpass").unwrap();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        mode(&t, false);
        let res = s.lock();
        mode(&t, true);
        assert!(res.is_err());
        assert!(s.is_unlocked());
        assert_eq!(read(&t, "rclone.conf"), RC);
        s.lock().unwrap();
        assert!(!exists(&t, "rclone.conf"));
    }

    #[test]
    fn a_kill_at_any_step_of_lock_or_unlock_keeps_both_files() {
        let src = dir();
        let s = new_svc(&src, None);
        s.setup_password("testpass").unwrap();
        fs::write(src.path().join("rclone.conf"), RC).unwrap();
        fs::write(src.path().join("gn-drive.db"), "dbbytes").unwrap();
        let keep = dir();
        for n in CONFIG_FILES {
            fs::copy(src.path().join(n), keep.path().join(n)).unwrap();
        }
        s.lock().unwrap();
        for n in ["auth.json", ENC_FILES[0], ENC_FILES[1]] {
            fs::copy(src.path().join(n), keep.path().join(n)).unwrap();
        }
        let [conf, db] = CONFIG_FILES;
        let [conf_enc, db_enc] = ENC_FILES;
        for state in [
            // lock: each `.enc`, then each plaintext removed
            vec![conf, db],
            vec![conf, db, conf_enc],
            vec![conf, db, conf_enc, db_enc],
            vec![db, conf_enc, db_enc],
            vec![conf_enc, db_enc],
            // unlock: each file moved into place, then its `.enc` removed
            vec![conf, conf_enc, db_enc],
            vec![conf, db_enc],
            vec![conf, db, db_enc],
        ] {
            let t = dir();
            for n in state.iter().chain(&["auth.json"]) {
                fs::copy(keep.path().join(n), t.path().join(n)).unwrap();
            }
            let s = new_svc(&t, None);
            s.unlock("testpass").unwrap();
            assert_eq!(read(&t, conf), RC, "{state:?}");
            assert_eq!(read(&t, db), "dbbytes", "{state:?}");
            assert!(!s.has_encrypted_config(), "{state:?}");
        }
    }

    #[test]
    fn plaintext_left_by_a_kill_during_unlock_is_removed() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        for n in [".rclone.conf.unlock.tmp", ".gn-drive.db.0123.tmp"] {
            fs::write(t.path().join(n), RC).unwrap();
        }
        fs::write(t.path().join("notes.tmp"), "mine").unwrap();
        new_svc(&t, None);
        assert!(!exists(&t, ".rclone.conf.unlock.tmp"));
        assert!(!exists(&t, ".gn-drive.db.0123.tmp"));
        assert!(exists(&t, "notes.tmp"));
    }

    #[test]
    fn a_failed_unlock_leaves_no_plaintext() {
        let t = dir();
        let s = new_svc(&t, None);
        s.setup_password("testpass").unwrap();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        fs::write(t.path().join("gn-drive.db"), "dbbytes").unwrap();
        s.lock().unwrap();
        let db = fs::read(t.path().join("gn-drive.db.enc")).unwrap();
        fs::write(t.path().join("gn-drive.db.enc"), &db[..db.len() - 1]).unwrap();
        assert!(s.unlock("testpass").is_err());
        assert!(!exists(&t, "rclone.conf") && exists(&t, "rclone.conf.enc"));
        assert_eq!(fs::read_dir(t.path()).unwrap().count(), 3);
        fs::write(t.path().join("gn-drive.db.enc"), &db).unwrap();
        s.unlock("testpass").unwrap();
        assert_eq!(read(&t, "rclone.conf"), RC);
    }

    #[test]
    fn files_encrypted_by_another_process_survive_change_and_remove() {
        // One-shots of earlier builds encrypt on exit, under a running window.
        for remove in [false, true] {
            let t = dir();
            let s = new_svc(&t, None);
            s.setup_password("testpass").unwrap();
            fs::write(t.path().join("rclone.conf"), RC).unwrap();
            let other = new_svc(&t, None);
            other.unlock("testpass").unwrap();
            other.suspend();
            assert!(exists(&t, "rclone.conf.enc"));
            if remove {
                s.remove_password("testpass").unwrap();
            } else {
                s.change_password("testpass", "newpass").unwrap();
                s.lock().unwrap();
                s.unlock("newpass").unwrap();
            }
            assert_eq!(read(&t, "rclone.conf"), RC);
        }
    }
    // --- Review points: damaged auth.json, failed lock and unlock, keychain -

    /// A folder locked with "secret" (the shared hash).
    fn locked_dir() -> tempfile::TempDir {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        write_auth(&t, &seeded(0, ""));
        let s = new_svc(&t, None);
        s.unlock("secret").unwrap();
        s.lock().unwrap();
        assert!(exists(&t, "rclone.conf.enc") && !exists(&t, "rclone.conf"));
        t
    }

    fn snapshot(t: &tempfile::TempDir) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let name = e.file_name().to_string_lossy().into_owned();
                (name, fs::read(e.path()).unwrap_or_default())
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn a_damaged_auth_json_refuses_and_keeps_every_file() {
        for damage in [
            "",
            "not json",
            r#"{"enabled":true}"#,
            r#"{"enabled":true,"password_hash":"x"}"#,
        ] {
            // With and without a plaintext copy beside the encrypted one.
            for plain in [false, true] {
                let t = locked_dir();
                fs::write(t.path().join("auth.json"), damage).unwrap();
                if plain {
                    fs::write(t.path().join("rclone.conf"), "newer").unwrap();
                }
                let before = snapshot(&t);
                let opened = AuthService::new(&d(&t), &log(), None);
                assert!(opened.is_err(), "{damage:?} {plain}: opened");
                assert_eq!(snapshot(&t), before, "{damage:?} {plain}: files changed");
            }
        }
    }

    #[test]
    fn a_missing_auth_json_beside_encrypted_files_refuses() {
        let t = locked_dir();
        fs::remove_file(t.path().join("auth.json")).unwrap();
        let before = snapshot(&t);
        assert!(AuthService::new(&d(&t), &log(), None).is_err());
        assert_eq!(snapshot(&t), before);
    }

    #[test]
    fn a_stray_enc_without_a_password_is_set_aside_not_deleted() {
        let t = locked_dir();
        let enc = fs::read(t.path().join("rclone.conf.enc")).unwrap();
        fs::remove_file(t.path().join("auth.json")).unwrap();
        fs::write(t.path().join("rclone.conf"), "live").unwrap();
        let s = new_svc(&t, None);
        assert!(s.is_unlocked() && !s.is_setup());
        assert_eq!(read(&t, "rclone.conf"), "live");
        assert_eq!(
            fs::read(t.path().join("rclone.conf.enc.orphan")).unwrap(),
            enc
        );
    }

    fn chflags(flag: &str, path: &Path) {
        let ok = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(path)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }

    #[test]
    fn a_lock_that_cannot_remove_plaintext_fails_and_stays_unlocked() {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        let db = t.path().join("gn-drive.db");
        fs::write(&db, "not sqlite").unwrap();
        write_auth(&t, &seeded(0, ""));
        let s = new_svc(&t, None);
        s.unlock("secret").unwrap();
        chflags("uchg", &db);
        let locked = s.lock();
        chflags("nouchg", &db);
        assert!(locked.is_err(), "said locked with plaintext on disk");
        assert!(s.is_unlocked());
        assert_eq!(read(&t, "rclone.conf"), RC);
        assert_eq!(read(&t, "gn-drive.db"), "not sqlite");
        assert!(!exists(&t, "rclone.conf.enc") && !exists(&t, "gn-drive.db.enc"));
        s.lock().unwrap();
    }

    #[test]
    fn an_unlock_stopped_halfway_leaves_no_plaintext() {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        fs::write(t.path().join("gn-drive.db"), "not sqlite").unwrap();
        write_auth(&t, &seeded(0, ""));
        let s = new_svc(&t, None);
        s.unlock("secret").unwrap();
        s.lock().unwrap();
        // The second file cannot be put in place.
        fs::create_dir_all(t.path().join("gn-drive.db/in-the-way")).unwrap();
        assert!(s.unlock("secret").is_err());
        assert!(!s.is_unlocked());
        assert!(
            !exists(&t, "rclone.conf"),
            "plaintext left after a failed unlock"
        );
        assert!(exists(&t, "rclone.conf.enc") && exists(&t, "gn-drive.db.enc"));
    }

    #[test]
    fn a_locked_folder_with_plaintext_says_so() {
        let t = dir();
        write_auth(&t, &seeded(0, ""));
        assert!(!new_svc(&t, None).status().plaintext_left);
        // What a killed, unlocked app leaves behind.
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        let s = new_svc(&t, None);
        assert!(s.status().plaintext_left);
        s.unlock("secret").unwrap();
        assert!(!s.status().plaintext_left);
    }

    /// What macOS does with an item another program saved (`errSecInvalidOwnerEdit`):
    /// it can be neither replaced nor deleted.
    #[derive(Default)]
    struct OwnedElsewhere {
        items: Mutex<std::collections::HashMap<String, Vec<u8>>>,
        foreign: Mutex<std::collections::HashSet<String>>,
    }

    impl OwnedElsewhere {
        fn refuse_everything_stored(&self) {
            let names: Vec<String> = self.items.lock().keys().cloned().collect();
            self.foreign.lock().extend(names);
        }
    }

    impl SecureStore for OwnedElsewhere {
        fn get(&self, account: &str) -> Result<Vec<u8>, SecureStoreError> {
            self.items
                .lock()
                .get(account)
                .cloned()
                .ok_or(SecureStoreError::NotFound)
        }
        fn set(&self, account: &str, value: &[u8]) -> Result<(), SecureStoreError> {
            if self.foreign.lock().contains(account) {
                return Err(SecureStoreError::Os(-25244));
            }
            self.items.lock().insert(account.into(), value.to_vec());
            Ok(())
        }
        fn delete(&self, account: &str) -> Result<(), SecureStoreError> {
            if self.foreign.lock().contains(account) {
                return Err(SecureStoreError::Os(-25244));
            }
            self.items.lock().remove(account);
            Ok(())
        }
    }

    #[test]
    fn a_keychain_item_that_cannot_be_changed_does_not_block_anything() {
        let t = dir();
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        write_auth(&t, &seeded(0, ""));
        let ks = Arc::new(OwnedElsewhere::default());
        let open = || {
            let s =
                AuthService::new(&d(&t), &log(), Some(ks.clone() as Arc<dyn SecureStore>)).unwrap();
            s.set_sleep(|_| {});
            s
        };
        let s = open();
        s.unlock("secret").unwrap();
        ks.refuse_everything_stored();

        s.lock().expect("lock");
        assert!(!s.is_unlocked());
        assert!(
            !open().is_unlocked(),
            "the old key must not unlock a locked folder"
        );

        // Remembering still works afterwards, under a new name.
        s.unlock("secret").unwrap();
        s.suspend();
        let resumed = open();
        assert!(resumed.is_unlocked());
        resumed.suspend();

        ks.refuse_everything_stored();
        let s = open();
        s.change_password("secret", "other-pw")
            .expect("change password");
        s.lock().expect("lock after change");
        s.unlock("other-pw").unwrap();
        s.remove_password("other-pw").expect("remove password");
    }

    // --- Migration from format 1, whose stored hash is the AES key ---------

    const V1_SALT: &[u8] = b"0123456789abcdef0123456789abcdef";

    /// A locked folder as 0.7.4 and earlier left it, and its AES key.
    fn v1_folder(t: &tempfile::TempDir) -> Vec<u8> {
        let key = argon2id::derive_key("testpass", V1_SALT).unwrap();
        let hash = format!(
            "$argon2id$v=19$m=65536,t=3,p=4${}${}",
            STANDARD_NO_PAD.encode(V1_SALT),
            STANDARD_NO_PAD.encode(&key)
        );
        write_auth(
            t,
            &AuthData {
                enabled: true,
                password_hash: hash,
                ..Default::default()
            },
        );
        fs::write(t.path().join("rclone.conf"), RC).unwrap();
        fs::write(t.path().join("gn-drive.db"), b"dbbytes").unwrap();
        encrypt_with(t, &key);
        key
    }

    fn encrypt_with(t: &tempfile::TempDir, key: &[u8]) {
        for name in CONFIG_FILES {
            let base = t.path().join(name);
            let enc = with_suffix(&base, ".enc");
            crypto::encrypt_file(&path_str(&base), &path_str(&enc), key).unwrap();
            fs::remove_file(base).unwrap();
        }
    }

    fn disk_auth(t: &tempfile::TempDir) -> AuthData {
        serde_json::from_str(&read(t, "auth.json")).unwrap()
    }

    /// Nothing `auth.json` holds opens the `.enc` files any more.
    fn assert_auth_json_holds_no_key(t: &tempfile::TempDir) {
        let data = disk_auth(t);
        let parts: Vec<&str> = data.password_hash.split('$').collect();
        for part in parts.into_iter().chain([data.legacy_salt.as_str()]) {
            let Ok(candidate) = STANDARD_NO_PAD.decode(part) else {
                continue;
            };
            for name in ENC_FILES {
                let enc = t.path().join(name);
                let out = t.path().join("probe");
                assert!(
                    crypto::decrypt_file(&path_str(&enc), &path_str(&out), &candidate).is_err(),
                    "{name} opens with a value from auth.json"
                );
            }
        }
    }

    fn assert_files_back(t: &tempfile::TempDir) {
        assert_eq!(read(t, "rclone.conf"), RC);
        assert_eq!(read(t, "gn-drive.db"), "dbbytes");
    }

    #[test]
    fn unlocking_a_format_1_folder_moves_it_to_a_new_salt_and_key() {
        let t = dir();
        let old_key = v1_folder(&t);
        let ks = mem();
        let s = new_svc(&t, Some(ks.clone()));
        assert!(matches!(s.unlock("nope"), Err(AuthError::InvalidPassword)));
        assert!(argon2id::is_v1(&disk_auth(&t).password_hash));

        s.unlock("testpass").unwrap();
        assert_files_back(&t);
        let data = disk_auth(&t);
        assert!(!argon2id::is_v1(&data.password_hash));
        assert_ne!(
            argon2id::extract_salt(&data.password_hash).unwrap(),
            V1_SALT
        );
        assert_eq!(data.legacy_salt, STANDARD_NO_PAD.encode(V1_SALT));
        assert_ne!(ks.get(&s.key_account().unwrap()).unwrap(), old_key);

        s.lock().unwrap();
        assert_auth_json_holds_no_key(&t);
        let s = new_svc(&t, None);
        assert!(matches!(s.unlock("nope"), Err(AuthError::InvalidPassword)));
        s.unlock("testpass").unwrap();
        assert_files_back(&t);
        assert_eq!(disk_auth(&t).password_hash, data.password_hash);
    }

    #[test]
    fn a_remembered_format_1_key_migrates_without_a_password_then_gets_a_new_salt() {
        let t = dir();
        let old_key = v1_folder(&t);
        let ks = mem();
        seed_key(&t, &ks, &old_key);
        let s = new_svc(&t, Some(ks.clone()));
        assert!(s.is_unlocked(), "no prompt for a remembered key");
        assert_files_back(&t);
        let data = disk_auth(&t);
        assert!(!argon2id::is_v1(&data.password_hash));
        assert_eq!(
            argon2id::extract_salt(&data.password_hash).unwrap(),
            V1_SALT
        );
        let new_key = ks.get(&s.key_account().unwrap()).unwrap();
        assert_ne!(new_key, old_key);

        // The next process resumes with the new key.
        s.suspend();
        assert_auth_json_holds_no_key(&t);
        let s = new_svc(&t, Some(ks.clone()));
        assert!(s.is_unlocked());
        assert_files_back(&t);

        // Typing the password gives the new salt the migration could not.
        s.lock().unwrap();
        s.unlock("testpass").unwrap();
        let after = disk_auth(&t);
        assert_ne!(
            argon2id::extract_salt(&after.password_hash).unwrap(),
            V1_SALT
        );
        s.lock().unwrap();
        assert_auth_json_holds_no_key(&t);
        s.unlock("testpass").unwrap();
        assert_files_back(&t);
    }

    #[test]
    fn files_an_older_process_encrypted_after_the_migration_still_open() {
        let t = dir();
        let old_key = v1_folder(&t);
        let s = new_svc(&t, None);
        s.unlock("testpass").unwrap();
        // A 0.7.4 service that was running all along encrypts on exit.
        encrypt_with(&t, &old_key);

        let s = new_svc(&t, None);
        assert!(matches!(s.unlock("nope"), Err(AuthError::InvalidPassword)));
        s.unlock("testpass").unwrap();
        assert_files_back(&t);
        s.lock().unwrap();
        assert_auth_json_holds_no_key(&t);

        // The same files left for a password change that happens while open.
        s.unlock("testpass").unwrap();
        encrypt_with(&t, &old_key);
        s.change_password("testpass", "newpass").unwrap();
        assert_files_back(&t);
    }

    #[test]
    fn the_format_stays_while_another_process_has_the_database_open() {
        let t = dir();
        let key = argon2id::derive_key("testpass", V1_SALT).unwrap();
        v1_folder(&t);
        // An unlocked folder: the other process holds the database.
        for name in ENC_FILES {
            fs::remove_file(t.path().join(name)).unwrap();
        }
        let other = wal_db(&t);
        let before = read(&t, "auth.json");
        let s = new_svc(&t, None);
        s.unlock("testpass").unwrap();
        assert_eq!(read(&t, "auth.json"), before);
        assert_eq!(rows(&t), 1);

        drop(other);
        s.lock().unwrap();
        // Still the old key, so the older process and this one agree.
        let enc = t.path().join("gn-drive.db.enc");
        let out = t.path().join("probe");
        crypto::decrypt_file(&path_str(&enc), &path_str(&out), &key).unwrap();
        s.unlock("testpass").unwrap();
        assert!(!argon2id::is_v1(&disk_auth(&t).password_hash));
        assert_eq!(rows(&t), 1);
    }

    #[test]
    fn a_migration_that_cannot_save_keeps_the_old_password_working() {
        let t = dir();
        v1_folder(&t);
        let s = new_svc(&t, None);
        // Let the files decrypt, then make only the auth.json write fail.
        let auth = t.path().join("auth.json");
        let saved = fs::read(&auth).unwrap();
        fs::remove_file(&auth).unwrap();
        fs::create_dir(&auth).unwrap();
        s.unlock("testpass").unwrap();
        assert_files_back(&t);
        s.lock().unwrap();
        fs::remove_dir(&auth).unwrap();
        fs::write(&auth, saved).unwrap();

        let s = new_svc(&t, None);
        s.unlock("testpass").unwrap();
        assert_files_back(&t);
        assert!(!argon2id::is_v1(&disk_auth(&t).password_hash));
    }
}
