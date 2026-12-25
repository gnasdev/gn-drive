//! Random password operations, kills and restarts on a real config folder,
//! against a plain model of what the two files should hold. The rule of
//! formal/ConfigLock.tla: nothing written while unlocked is ever lost, and a
//! locked folder that was closed cleanly holds no plaintext.
//!
//! `GN_DRIVE_PROPTEST_CASES` sets the number of cases.

use gn_drive_core::auth::AuthService;
use gn_drive_core::keychain::{MemorySecureStore, SecureStore};
use gn_drive_core::logger::Logger;
use proptest::prelude::*;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const PASSWORDS: [&str; 2] = ["first-pass", "second-pass"];
const FILES: [&str; 2] = ["rclone.conf", "gn-drive.db"];

#[derive(Debug, Clone)]
enum Op {
    /// The app writes a file, which it only does while unlocked.
    Write(usize, u8),
    Setup(usize),
    Unlock(usize),
    Lock,
    /// Quit, then start again.
    Quit,
    /// Killed, then started again.
    Kill,
    Change(usize, usize),
    Remove(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let p = 0..PASSWORDS.len();
    let f = 0..FILES.len();
    prop_oneof![
        4 => (f, any::<u8>()).prop_map(|(f, v)| Op::Write(f, v)),
        1 => p.clone().prop_map(Op::Setup),
        3 => p.clone().prop_map(Op::Unlock),
        2 => Just(Op::Lock),
        1 => Just(Op::Quit),
        2 => Just(Op::Kill),
        1 => (p.clone(), p.clone()).prop_map(|(a, b)| Op::Change(a, b)),
        1 => p.prop_map(Op::Remove),
    ]
}

#[derive(Default)]
struct Model {
    password: Option<usize>,
    unlocked: bool,
    files: [Option<Vec<u8>>; 2],
    wrong: u32,
}

fn open(dir: &Path, keys: &Arc<MemorySecureStore>) -> AuthService {
    let store: Arc<dyn SecureStore> = keys.clone();
    let auth = AuthService::new(dir.to_str().unwrap(), &Logger::quiet(), Some(store))
        .expect("the folder opens");
    auth.set_sleep(|_| {});
    auth
}

/// Not a database, so locking has no log to fold into it.
fn content(v: u8) -> Vec<u8> {
    format!("[remote-{v}]\n{}", "x".repeat(200)).into_bytes()
}

fn read(dir: &Path, name: &str) -> Option<Vec<u8>> {
    fs::read(dir.join(name)).ok()
}

fn cases() -> ProptestConfig {
    let cases = std::env::var("GN_DRIVE_PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    ProptestConfig {
        cases,
        max_shrink_iters: 200,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(cases())]

    #[test]
    fn no_order_of_password_steps_and_kills_loses_a_file(
        ops in proptest::collection::vec(op(), 1..16),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let keys = Arc::new(MemorySecureStore::new());
        let mut auth = open(dir, &keys);
        let mut m = Model { unlocked: true, ..Model::default() };

        for op in &ops {
            // A kill leaves plaintext behind a locked door until the next
            // unlock and lock; only locking an open app promises none.
            let was_open = m.unlocked;
            match *op {
                Op::Write(f, v) => {
                    if m.unlocked {
                        fs::write(dir.join(FILES[f]), content(v)).unwrap();
                        m.files[f] = Some(content(v));
                    }
                }
                Op::Setup(p) => {
                    let done = auth.setup_password(PASSWORDS[p]).is_ok();
                    prop_assert_eq!(done, m.password.is_none());
                    if done {
                        m.password = Some(p);
                        m.unlocked = true;
                    }
                }
                Op::Unlock(p) => {
                    // Stay below the five wrong tries that shut the door.
                    let right = m.password == Some(p);
                    if m.password.is_some() && !m.unlocked && (right || m.wrong < 4) {
                        prop_assert_eq!(auth.unlock(PASSWORDS[p]).is_ok(), right);
                        m.unlocked = right;
                        m.wrong = if right { 0 } else { m.wrong + 1 };
                    }
                }
                Op::Lock => {
                    if m.password.is_some() {
                        auth.lock().unwrap();
                        m.unlocked = false;
                    }
                }
                Op::Quit => {
                    auth.suspend();
                    drop(auth);
                    auth = open(dir, &keys);
                    // The remembered key opens it again, when there is
                    // something to decrypt.
                    m.unlocked = auth.is_unlocked();
                }
                Op::Kill => {
                    drop(auth);
                    auth = open(dir, &keys);
                    m.unlocked = auth.is_unlocked();
                }
                Op::Change(old, new) => {
                    let can = m.unlocked && m.password == Some(old);
                    prop_assert_eq!(
                        auth.change_password(PASSWORDS[old], PASSWORDS[new]).is_ok(),
                        can
                    );
                    if can {
                        m.password = Some(new);
                    }
                }
                Op::Remove(p) => {
                    let can = m.unlocked && m.password == Some(p);
                    prop_assert_eq!(auth.remove_password(PASSWORDS[p]).is_ok(), can);
                    if can {
                        m.password = None;
                    }
                }
            }
            if m.password.is_none() {
                m.unlocked = true;
            }
            prop_assert_eq!(auth.is_setup(), m.password.is_some(), "after {:?}", op);
            if m.unlocked {
                for (name, want) in FILES.iter().zip(&m.files) {
                    prop_assert_eq!(&read(dir, name), want, "{} after {:?}", name, op);
                }
            }
            if matches!(op, Op::Lock) && was_open && m.password.is_some() {
                for name in FILES {
                    prop_assert_eq!(read(dir, name), None, "{} left in plaintext", name);
                }
            }
        }

        // Whatever happened, the right password gives everything back.
        if let Some(p) = m.password {
            auth.lock().unwrap();
            drop(auth);
            auth = open(dir, &keys);
            auth.unlock(PASSWORDS[p]).unwrap();
        }
        for (name, want) in FILES.iter().zip(&m.files) {
            prop_assert_eq!(&read(dir, name), want, "{} at the end", name);
        }
    }
}
