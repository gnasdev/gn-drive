//! Self-update via GitHub Releases (port of `SelfUpdate.swift`).
//!
//! Pipeline: fetch latest release → pick the macOS CLI tarball + `.sha256`
//! sidecar → download → verify SHA256 → extract → atomic swap (keeps `<bin>.bak`).
//!
//! # Asset names (UC-156)
//! Swift only knew `gn-drive-darwin-<arm64|amd64>.tar.gz`, while
//! `.github/workflows/release.yml` publishes
//! `gn-drive-<VERSION>-macos-arm64.tar.gz(.sha256)` (tarball containing `gn-drive`
//! and `rclone`) and `GNDrive-<VERSION>-macos.zip(.sha256)` (the `.app`, NOT used
//! here: replacing a nested binary would break the bundle signature). This port
//! accepts both the legacy names and the release-workflow names for the CLI
//! tarball; see [`candidate_asset_names`]. CI only builds arm64, so on x86_64 the
//! updater reports `no matching asset` until an x86_64 asset is published.

use crate::release_sig;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_REPO_OWNER: &str = "gnasdev";
pub const DEFAULT_REPO_NAME: &str = "gn-drive";
pub const API_BASE: &str = "https://api.github.com";
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub const RESTART_HINT: &str = "Restart gn-drive to use the new binary. Foreground: Ctrl+C and re-run. Service: 'gn-drive service restart'.";
pub const APP_BUNDLE_ID: &str = "com.gndrive.app";
pub const APP_BUNDLE_NAME: &str = "GNDrive.app";
pub const APP_RESTART_HINT: &str = "Quit and reopen GN Drive to use the new version.";

#[derive(Debug, thiserror::Error)]
pub enum SelfUpdateError {
    #[error("selfupdate: no release found")]
    NoRelease,
    #[error("selfupdate: no asset matches current platform: {0}")]
    NoMatchingAsset(String),
    #[error("selfupdate: missing checksum asset {0}")]
    MissingChecksum(String),
    #[error("selfupdate: SHA256 mismatch")]
    ChecksumMismatch,
    #[error("selfupdate: the release has no signature {0}; not installed")]
    MissingSignature(String),
    #[error("selfupdate: the signature of {0} does not verify; not installed")]
    BadSignature(String),
    #[error("selfupdate: already on latest version")]
    AlreadyUpToDate,
    #[error("selfupdate: HTTP {0}: {1}")]
    Http(i32, String),
    #[error("selfupdate: extract: {0}")]
    ExtractFailed(String),
    /// Transport / filesystem failure (no Swift equivalent: Swift surfaced the raw Foundation error).
    #[error("selfupdate: {0}")]
    Io(String),
}

impl From<std::io::Error> for SelfUpdateError {
    fn from(e: std::io::Error) -> Self {
        SelfUpdateError::Io(e.to_string())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateResult {
    pub updated: bool,
    pub old_version: String,
    pub new_version: String,
    pub binary_path: String,
    pub restart_hint: String,
}

pub struct HttpResponse {
    pub status: i32,
    pub body: Vec<u8>,
}

/// HTTP GET seam. `headers` are `(name, value)` pairs.
pub trait HttpFetcher: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> Result<HttpResponse, String>;
}

/// Real fetcher backed by `ureq` (rustls). Follows redirects manually and drops
/// the `Authorization` header when the redirect crosses hosts (GitHub → S3/CDN).
pub struct UreqFetcher;

fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
}

impl HttpFetcher for UreqFetcher {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(timeout))
            .build()
            .into();
        let mut cur = url.to_string();
        let mut hdrs: Vec<(String, String)> = headers.to_vec();
        for _ in 0..10 {
            let mut req = agent.get(&cur);
            for (k, v) in &hdrs {
                req = req.header(k, v);
            }
            let mut resp = req.call().map_err(|e| e.to_string())?;
            let status = resp.status().as_u16() as i32;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| "redirect without Location".to_string())?
                    .to_string();
                let next = if loc.starts_with("http://") || loc.starts_with("https://") {
                    loc
                } else if loc.starts_with('/') {
                    format!(
                        "{}://{}{}",
                        cur.split("://").next().unwrap_or("https"),
                        host_of(&cur),
                        loc
                    )
                } else {
                    return Err(format!("unsupported redirect target {loc}"));
                };
                if host_of(&next) != host_of(&cur) {
                    hdrs.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
                }
                cur = next;
                continue;
            }
            let body = resp
                .body_mut()
                .with_config()
                .limit(1 << 30)
                .read_to_vec()
                .map_err(|e| e.to_string())?;
            return Ok(HttpResponse { status, body });
        }
        Err("too many redirects".into())
    }
}

#[derive(Clone)]
pub struct UpdateOptions {
    pub repo_owner: String,
    pub repo_name: String,
    pub current_version: String,
    pub force: bool,
    pub token: Option<String>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub fetcher: Arc<dyn HttpFetcher>,
    /// API base URL (tests / GitHub Enterprise).
    pub api_base: String,
    /// CPU arch in Go naming (`arm64` | `amd64`).
    pub arch: String,
    /// Binary to replace; `None` = the running executable.
    pub target_binary: Option<String>,
    /// Keys a release file may be signed with ([`release_sig::PUBLIC_KEYS`]).
    pub public_keys: Vec<String>,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        UpdateOptions {
            repo_owner: DEFAULT_REPO_OWNER.into(),
            repo_name: DEFAULT_REPO_NAME.into(),
            current_version: String::new(),
            force: false,
            token: std::env::var("GITHUB_TOKEN").ok(),
            log: Arc::new(|s| println!("{s}")),
            fetcher: Arc::new(UreqFetcher),
            api_base: API_BASE.into(),
            arch: host_arch().into(),
            target_binary: None,
            public_keys: release_sig::PUBLIC_KEYS
                .iter()
                .map(|k| k.to_string())
                .collect(),
        }
    }
}

fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    }
}

fn trim_v(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Check for a newer release without downloading. Returns `(current, latest)`.
pub fn check(opts: &UpdateOptions) -> Result<(String, String), SelfUpdateError> {
    let rel = fetch_release(opts)?;
    Ok((
        opts.current_version.clone(),
        trim_v(&rel.tag_name).to_string(),
    ))
}

/// Numeric dotted-version comparison (`1.10.0 > 1.9.2`; leading `v` and any
/// `-pre`/`+build` suffix ignored). Non-numeric segments compare as 0.
pub fn is_newer(latest: &str, current: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        let core = trim_v(v.trim()).split(['-', '+']).next().unwrap_or("");
        core.split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let (a, b) = (parts(latest), parts(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    false
}

/// Full pipeline. `Err(AlreadyUpToDate)` when the latest release is not newer
/// (unless `force`): a pre-release is newer than the latest one.
pub fn update(opts: &UpdateOptions) -> Result<UpdateResult, SelfUpdateError> {
    let rel = fetch_release(opts)?;
    let new_version = trim_v(&rel.tag_name).to_string();

    if !opts.force
        && !opts.current_version.is_empty()
        && !is_newer(&new_version, &opts.current_version)
    {
        return Err(SelfUpdateError::AlreadyUpToDate);
    }

    let (asset, sum_asset) = pick_assets(&rel, &new_version, &opts.arch)?;
    let sig_asset = signature_asset(&rel, &asset)?;
    let stage = StageDir::create("gn-drive-update-")?;

    let archive_path = stage.path.join(&asset.name);
    (opts.log)(&format!("↓ downloading {}", asset.name));
    let body = download(opts, &asset.browser_download_url, DOWNLOAD_TIMEOUT)?;
    fs::write(&archive_path, &body)?;

    let expected = fetch_checksum(opts, &sum_asset)?;
    verify_digest(&body, &expected)?;
    verify_signature(opts, &new_version, &asset.name, &body, &sig_asset)?;

    let binary = extract_binary(&archive_path, &stage.path)?;

    let current = match &opts.target_binary {
        Some(p) => p.clone(),
        None => std::env::current_exe()?.to_string_lossy().into_owned(),
    };
    let current = fs::canonicalize(&current).unwrap_or_else(|_| PathBuf::from(&current));

    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
    atomic_swap(&binary, &current)?;

    Ok(UpdateResult {
        updated: true,
        old_version: opts.current_version.clone(),
        new_version,
        binary_path: current.to_string_lossy().into_owned(),
        restart_hint: RESTART_HINT.into(),
    })
}

/// The `.app` bundle containing `exe`, when the executable runs from a bundle.
pub fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|a| a.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

/// The bundle of the running executable, if this process is inside a `.app`.
pub fn current_app_bundle() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| app_bundle_from_exe(&exe))
}

fn plist_string(raw: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let rest = &raw[raw.find(&marker)? + marker.len()..];
    let start = rest.find("<string>")?;
    let after = &rest[start + "<string>".len()..];
    let end = after.find("</string>")?;
    Some(after[..end].trim().to_string())
}

fn app_bundle_identity(bundle: &Path) -> Result<(String, String), SelfUpdateError> {
    let plist = bundle.join("Contents/Info.plist");
    let raw = fs::read_to_string(&plist).map_err(|e| {
        SelfUpdateError::ExtractFailed(format!("cannot read {}: {e}", plist.display()))
    })?;
    let id = plist_string(&raw, "CFBundleIdentifier").unwrap_or_default();
    let version = plist_string(&raw, "CFBundleShortVersionString").unwrap_or_default();
    Ok((id, version))
}

fn check_app_bundle(bundle: &Path, expected_version: &str) -> Result<(), SelfUpdateError> {
    let (id, version) = app_bundle_identity(bundle)?;
    if id != APP_BUNDLE_ID {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "{} is not the GN Drive app (bundle id {id})",
            bundle.display()
        )));
    }
    if version != expected_version {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "app bundle is version {version}, expected {expected_version}"
        )));
    }
    Ok(())
}

fn run_tool(tool: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(tool)
        .args(args)
        .output()
        .map_err(|e| format!("{tool}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let base = tool.rsplit('/').next().unwrap_or(tool);
    let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if detail.is_empty() {
        format!("{base} exit {}", out.status.code().unwrap_or(-1))
    } else {
        format!(
            "{base} exit {}: {}",
            out.status.code().unwrap_or(-1),
            detail
        )
    })
}

fn pick_app_assets(
    r: &GitHubRelease,
    version: &str,
) -> Result<(GitHubAsset, GitHubAsset), SelfUpdateError> {
    let name = format!("GNDrive-{version}-macos.zip");
    let Some(bin) = r.assets.iter().find(|a| a.name == name) else {
        return Err(SelfUpdateError::NoMatchingAsset(name));
    };
    let sum_name = format!("{name}.sha256");
    let Some(sum) = r.assets.iter().find(|a| a.name == sum_name) else {
        return Err(SelfUpdateError::MissingChecksum(sum_name));
    };
    Ok((bin.clone(), sum.clone()))
}

#[cfg(target_os = "macos")]
fn swap_app_bundle(fresh: &Path, bundle: &Path) -> Result<(), SelfUpdateError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let fresh_c = CString::new(fresh.as_os_str().as_bytes())
        .map_err(|_| SelfUpdateError::ExtractFailed("invalid fresh app path".into()))?;
    let bundle_c = CString::new(bundle.as_os_str().as_bytes())
        .map_err(|_| SelfUpdateError::ExtractFailed("invalid app path".into()))?;
    // SAFETY: both paths are valid NUL-terminated strings for the call.
    let rc = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            fresh_c.as_ptr(),
            libc::AT_FDCWD,
            bundle_c.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(SelfUpdateError::ExtractFailed(format!(
            "cannot install {}: {}",
            bundle.display(),
            std::io::Error::last_os_error()
        )))
    }
}

#[cfg(not(target_os = "macos"))]
fn swap_app_bundle(_fresh: &Path, bundle: &Path) -> Result<(), SelfUpdateError> {
    Err(SelfUpdateError::ExtractFailed(format!(
        "cannot install {}: app updates need macOS",
        bundle.display()
    )))
}

/// Update a macOS `.app` bundle from the release's `GNDrive-<version>-macos.zip`.
/// The bundle is swapped in one step, so a failed update leaves the old app.
pub fn update_app(opts: &UpdateOptions, bundle: &Path) -> Result<UpdateResult, SelfUpdateError> {
    let rel = fetch_release(opts)?;
    let new_version = trim_v(&rel.tag_name).to_string();
    if !opts.force
        && !opts.current_version.is_empty()
        && !is_newer(&new_version, &opts.current_version)
    {
        return Err(SelfUpdateError::AlreadyUpToDate);
    }
    if !bundle.is_dir() {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "app bundle not found at {}",
            bundle.display()
        )));
    }
    let (id, _) = app_bundle_identity(bundle)?;
    if id != APP_BUNDLE_ID {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "{} is not the GN Drive app",
            bundle.display()
        )));
    }
    let (asset, sum_asset) = pick_app_assets(&rel, &new_version)?;
    let sig_asset = signature_asset(&rel, &asset)?;
    let parent = bundle.parent().ok_or_else(|| {
        SelfUpdateError::ExtractFailed(format!("{} has no parent folder", bundle.display()))
    })?;
    let stage = StageDir::create_in(parent, ".GNDrive-update-")?;
    let archive_path = stage.path.join(&asset.name);
    (opts.log)(&format!("↓ downloading {}", asset.name));
    let body = download(opts, &asset.browser_download_url, DOWNLOAD_TIMEOUT)?;
    fs::write(&archive_path, &body)?;
    let expected = fetch_checksum(opts, &sum_asset)?;
    verify_digest(&body, &expected)?;
    verify_signature(opts, &new_version, &asset.name, &body, &sig_asset)?;
    let unpack = stage.path.join("unpacked");
    fs::create_dir_all(&unpack)?;
    let archive_s = archive_path.to_string_lossy().into_owned();
    let unpack_s = unpack.to_string_lossy().into_owned();
    run_tool("/usr/bin/ditto", &["-x", "-k", &archive_s, &unpack_s])
        .map_err(SelfUpdateError::ExtractFailed)?;
    let fresh = unpack.join(APP_BUNDLE_NAME);
    if !fresh.is_dir() {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "{} does not hold {APP_BUNDLE_NAME}",
            asset.name
        )));
    }
    check_app_bundle(&fresh, &new_version)?;
    let fresh_s = fresh.to_string_lossy().into_owned();
    run_tool(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", &fresh_s],
    )
    .map_err(|m| SelfUpdateError::ExtractFailed(format!("signature check failed: {m}")))?;
    swap_app_bundle(&fresh, bundle)?;
    Ok(UpdateResult {
        updated: true,
        old_version: opts.current_version.clone(),
        new_version,
        binary_path: bundle.to_string_lossy().into_owned(),
        restart_hint: APP_RESTART_HINT.into(),
    })
}

fn auth_headers(opts: &UpdateOptions, accept: Option<&str>) -> Vec<(String, String)> {
    let mut h = Vec::new();
    if let Some(a) = accept {
        h.push(("Accept".to_string(), a.to_string()));
    }
    if let Some(t) = opts.token.as_deref().filter(|t| !t.is_empty()) {
        h.push(("Authorization".to_string(), format!("Bearer {t}")));
    }
    h
}

fn fetch_release(opts: &UpdateOptions) -> Result<GitHubRelease, SelfUpdateError> {
    let url = format!(
        "{}/repos/{}/{}/releases/latest",
        opts.api_base, opts.repo_owner, opts.repo_name
    );
    let resp = opts
        .fetcher
        .get(
            &url,
            &auth_headers(opts, Some("application/vnd.github+json")),
            HTTP_TIMEOUT,
        )
        .map_err(SelfUpdateError::Io)?;
    if resp.status == 404 {
        return Err(SelfUpdateError::NoRelease);
    }
    if resp.status != 200 {
        let n = resp.body.len().min(1024);
        return Err(SelfUpdateError::Http(
            resp.status,
            String::from_utf8_lossy(&resp.body[..n]).into_owned(),
        ));
    }
    match serde_json::from_slice::<GitHubRelease>(&resp.body) {
        Ok(r) if !r.tag_name.is_empty() => Ok(r),
        _ => Err(SelfUpdateError::NoRelease),
    }
}

/// CLI tarball names for this platform, preferred first: legacy Swift/Go name,
/// then the names published by `release.yml`. `arch` is `arm64` or `amd64`.
pub fn candidate_asset_names(version: &str, arch: &str) -> Vec<String> {
    let mut v = vec![format!("gn-drive-darwin-{arch}.tar.gz")];
    v.push(format!("gn-drive-{version}-macos-{arch}.tar.gz"));
    if arch == "amd64" {
        v.push(format!("gn-drive-{version}-macos-x86_64.tar.gz"));
    }
    v
}

fn pick_assets(
    r: &GitHubRelease,
    version: &str,
    arch: &str,
) -> Result<(GitHubAsset, GitHubAsset), SelfUpdateError> {
    let names = candidate_asset_names(version, arch);
    let Some(bin) = names
        .iter()
        .find_map(|n| r.assets.iter().find(|a| &a.name == n))
    else {
        return Err(SelfUpdateError::NoMatchingAsset(names[0].clone()));
    };
    let sum_name = format!("{}.sha256", bin.name);
    let Some(sum) = r.assets.iter().find(|a| a.name == sum_name) else {
        return Err(SelfUpdateError::MissingChecksum(sum_name));
    };
    Ok((bin.clone(), sum.clone()))
}

fn download(
    opts: &UpdateOptions,
    url: &str,
    timeout: Duration,
) -> Result<Vec<u8>, SelfUpdateError> {
    let resp = opts
        .fetcher
        .get(url, &auth_headers(opts, None), timeout)
        .map_err(SelfUpdateError::Io)?;
    if resp.status != 200 {
        return Err(SelfUpdateError::Http(resp.status, String::new()));
    }
    Ok(resp.body)
}

/// Sidecar format: `<sha256hex>  <filename>`.
fn fetch_checksum(opts: &UpdateOptions, asset: &GitHubAsset) -> Result<String, SelfUpdateError> {
    let body = download(opts, &asset.browser_download_url, HTTP_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&body)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string())
}

fn verify_digest(data: &[u8], expected_hex: &str) -> Result<(), SelfUpdateError> {
    let digest = hex::encode(Sha256::digest(data));
    if digest.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(SelfUpdateError::ChecksumMismatch)
    }
}

fn signature_asset(r: &GitHubRelease, file: &GitHubAsset) -> Result<GitHubAsset, SelfUpdateError> {
    let name = format!("{}.sig", file.name);
    r.assets
        .iter()
        .find(|a| a.name == name)
        .cloned()
        .ok_or(SelfUpdateError::MissingSignature(name))
}

/// Nothing is unpacked or installed before this passes: the checksum comes from
/// the same release as the file, the signing key does not.
fn verify_signature(
    opts: &UpdateOptions,
    version: &str,
    file: &str,
    data: &[u8],
    signature: &GitHubAsset,
) -> Result<(), SelfUpdateError> {
    let body = download(opts, &signature.browser_download_url, HTTP_TIMEOUT)?;
    let text = String::from_utf8_lossy(&body);
    if release_sig::verify(&opts.public_keys, version, file, data, &text) {
        Ok(())
    } else {
        Err(SelfUpdateError::BadSignature(file.to_string()))
    }
}

/// Extract the `gn-drive` binary from a `.tar.gz`/`.tgz` (system `tar`) or `.zip` (system `unzip`).
fn extract_binary(archive: &Path, dest: &Path) -> Result<PathBuf, SelfUpdateError> {
    let name = archive.to_string_lossy().into_owned();
    let dest_s = dest.to_string_lossy().into_owned();
    let (tool, args): (&str, Vec<&str>) = if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        ("/usr/bin/tar", vec!["-xzf", &name, "-C", &dest_s])
    } else if name.ends_with(".zip") {
        ("/usr/bin/unzip", vec!["-o", &name, "-d", &dest_s])
    } else {
        return Err(SelfUpdateError::ExtractFailed(format!(
            "unsupported archive: {name}"
        )));
    };
    let status = Command::new(tool)
        .args(&args)
        .status()
        .map_err(|e| SelfUpdateError::ExtractFailed(e.to_string()))?;
    if !status.success() {
        let base = tool.rsplit('/').next().unwrap_or(tool);
        return Err(SelfUpdateError::ExtractFailed(format!(
            "{base} exit {}",
            status.code().unwrap_or(-1)
        )));
    }
    let direct = dest.join("gn-drive");
    if direct.is_file() {
        return Ok(direct);
    }
    // Fall back: any executable regular file that is not the archive itself.
    let mut entries: Vec<PathBuf> = fs::read_dir(dest)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        let n = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if p.is_file()
            && !n.ends_with(".tar.gz")
            && fs::metadata(&p)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        {
            return Ok(p);
        }
    }
    Err(SelfUpdateError::ExtractFailed(
        "no binary found in archive".into(),
    ))
}

/// Atomic binary replacement (POSIX rename; keeps `<bin>.bak`). The new binary is
/// first copied next to the target so the final rename never crosses filesystems,
/// and the old one stays at its path until that rename.
fn atomic_swap(new_bin: &Path, current: &Path) -> Result<(), SelfUpdateError> {
    let bak = with_suffix(current, ".bak");
    let staged = with_suffix(current, ".new");
    let _ = fs::remove_file(&staged);
    let swap = || -> std::io::Result<()> {
        fs::copy(new_bin, &staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
        let _ = fs::remove_file(&bak);
        // A second name for the old binary; a copy where the disk has none.
        fs::hard_link(current, &bak).or_else(|_| fs::copy(current, &bak).map(drop))?;
        fs::rename(&staged, current)
    };
    swap().map_err(|e| {
        let _ = fs::remove_file(&staged);
        e.into()
    })
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

struct StageDir {
    path: PathBuf,
}

impl StageDir {
    fn create(prefix: &str) -> std::io::Result<StageDir> {
        let path = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(StageDir { path })
    }

    fn create_in(parent: &Path, prefix: &str) -> std::io::Result<StageDir> {
        let path = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(StageDir { path })
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::HashMap;

    type Request = (String, Vec<(String, String)>);

    #[derive(Default)]
    struct FakeHttp {
        routes: Mutex<HashMap<String, (i32, Vec<u8>)>>,
        requests: Mutex<Vec<Request>>,
    }

    impl FakeHttp {
        fn route(&self, url: &str, status: i32, body: impl Into<Vec<u8>>) {
            self.routes.lock().insert(url.into(), (status, body.into()));
        }
    }

    impl HttpFetcher for FakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
            _t: Duration,
        ) -> Result<HttpResponse, String> {
            self.requests.lock().push((url.into(), headers.to_vec()));
            match self.routes.lock().get(url) {
                Some((s, b)) => Ok(HttpResponse {
                    status: *s,
                    body: b.clone(),
                }),
                None => Err(format!("no route {url}")),
            }
        }
    }

    const REL_URL: &str = "https://api.github.com/repos/gnasdev/gn-drive/releases/latest";

    fn release_json(tag: &str, names: &[&str]) -> String {
        let assets: Vec<_> = names
            .iter()
            .map(|n| serde_json::json!({"name": n, "browser_download_url": format!("https://dl.test/{n}")}))
            .collect();
        serde_json::json!({"tag_name": tag, "assets": assets}).to_string()
    }

    /// Build a tar.gz containing `gn-drive` (script) and `rclone`.
    fn make_tarball(dir: &Path, name: &str, payload: &str) -> Vec<u8> {
        let pkg = dir.join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("gn-drive"), payload).unwrap();
        fs::write(pkg.join("rclone"), "rclone").unwrap();
        let out = dir.join(name);
        let st = Command::new("/usr/bin/tar")
            .args([
                "czf",
                out.to_str().unwrap(),
                "-C",
                pkg.to_str().unwrap(),
                "gn-drive",
                "rclone",
            ])
            .status()
            .unwrap();
        assert!(st.success());
        fs::read(out).unwrap()
    }

    fn make_app_bundle(dir: &Path, version: &str, bundle_id: &str) -> PathBuf {
        let app = dir.join(APP_BUNDLE_NAME);
        let macos = app.join("Contents/MacOS");
        let resources = app.join("Contents/Resources");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        fs::copy("/usr/bin/true", macos.join("GNDrive")).unwrap();
        fs::write(resources.join("build"), version).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{bundle_id}</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>
"#
            ),
        )
        .unwrap();
        let out = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", app.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "codesign failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        app
    }

    fn zip_app(app: &Path, zip: &Path) -> Vec<u8> {
        let out = Command::new("/usr/bin/ditto")
            .args([
                "-c",
                "-k",
                "--sequesterRsrc",
                "--keepParent",
                app.to_str().unwrap(),
                zip.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ditto failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read(zip).unwrap()
    }

    const SEED: &str = "0707070707070707070707070707070707070707070707070707070707070707";

    fn test_keys() -> Vec<String> {
        vec![release_sig::public_key(SEED).unwrap()]
    }

    /// Publish `<file>.sig`, as `scripts/release-app.sh` does.
    fn sign_route(http: &FakeHttp, version: &str, file: &str, data: &[u8]) {
        let sig = release_sig::sign(SEED, version, file, data).unwrap();
        http.route(&format!("https://dl.test/{file}.sig"), 200, sig + "\n");
    }

    fn app_env(version: &str) -> (UpdateOptions, Arc<FakeHttp>) {
        let http = Arc::new(FakeHttp::default());
        let zip = format!("GNDrive-{version}-macos.zip");
        let sum = format!("{zip}.sha256");
        let sig = format!("{zip}.sig");
        let cli = format!("gn-drive-{version}-macos-arm64.tar.gz");
        http.route(
            REL_URL,
            200,
            release_json(&format!("v{version}"), &[&zip, &sum, &sig, &cli]),
        );
        let opts = UpdateOptions {
            current_version: "1.0.0".into(),
            token: None,
            log: Arc::new(|_| {}),
            fetcher: http.clone(),
            arch: "arm64".into(),
            public_keys: test_keys(),
            ..Default::default()
        };
        (opts, http)
    }

    #[test]
    fn app_bundle_from_exe_finds_the_bundle_root() {
        assert_eq!(
            app_bundle_from_exe(Path::new(
                "/Applications/GNDrive.app/Contents/MacOS/GNDrive"
            )),
            Some(PathBuf::from("/Applications/GNDrive.app"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new("/usr/local/bin/gn-drive")),
            None
        );
        assert_eq!(
            plist_string(
                "<key>CFBundleShortVersionString</key>\n<string>0.7.3</string>",
                "CFBundleShortVersionString"
            )
            .as_deref(),
            Some("0.7.3")
        );
    }

    #[test]
    fn update_app_swaps_the_whole_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        fs::create_dir_all(&apps).unwrap();
        let installed = make_app_bundle(&apps, "1.0.0", APP_BUNDLE_ID);
        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let fresh = make_app_bundle(&build, "2.0.0", APP_BUNDLE_ID);
        let zip = tmp.path().join("GNDrive-2.0.0-macos.zip");
        let bytes = zip_app(&fresh, &zip);
        let sum = hex::encode(Sha256::digest(&bytes));

        let (opts, http) = app_env("2.0.0");
        sign_route(&http, "2.0.0", "GNDrive-2.0.0-macos.zip", &bytes);
        http.route("https://dl.test/GNDrive-2.0.0-macos.zip", 200, bytes);
        http.route(
            "https://dl.test/GNDrive-2.0.0-macos.zip.sha256",
            200,
            format!("{sum}  GNDrive-2.0.0-macos.zip\n"),
        );

        let r = update_app(&opts, &installed).unwrap();
        assert!(r.updated);
        assert_eq!(
            (r.old_version.as_str(), r.new_version.as_str()),
            ("1.0.0", "2.0.0")
        );
        assert_eq!(r.binary_path, installed.to_string_lossy());
        assert_eq!(r.restart_hint, APP_RESTART_HINT);
        assert_eq!(
            fs::read_to_string(installed.join("Contents/Resources/build")).unwrap(),
            "2.0.0"
        );
        assert!(fs::read_dir(&apps).unwrap().all(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            !name.starts_with(".GNDrive-update-")
        }));
    }

    #[test]
    fn update_app_refuses_a_bad_checksum_or_another_app() {
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("Applications");
        fs::create_dir_all(&apps).unwrap();
        let installed = make_app_bundle(&apps, "1.0.0", APP_BUNDLE_ID);
        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let fresh = make_app_bundle(&build, "2.0.0", APP_BUNDLE_ID);
        let zip = tmp.path().join("GNDrive-2.0.0-macos.zip");
        let bytes = zip_app(&fresh, &zip);

        let (opts, http) = app_env("2.0.0");
        http.route("https://dl.test/GNDrive-2.0.0-macos.zip", 200, bytes);
        http.route(
            "https://dl.test/GNDrive-2.0.0-macos.zip.sha256",
            200,
            format!("{}  GNDrive-2.0.0-macos.zip\n", "0".repeat(64)),
        );
        assert!(matches!(
            update_app(&opts, &installed),
            Err(SelfUpdateError::ChecksumMismatch)
        ));
        assert_eq!(
            fs::read_to_string(installed.join("Contents/Resources/build")).unwrap(),
            "1.0.0"
        );

        let build2 = tmp.path().join("build2");
        fs::create_dir_all(&build2).unwrap();
        let other = make_app_bundle(&build2, "2.0.0", "com.example.other");
        let zip2 = tmp.path().join("other.zip");
        let bytes2 = zip_app(&other, &zip2);
        let sum2 = hex::encode(Sha256::digest(&bytes2));
        sign_route(&http, "2.0.0", "GNDrive-2.0.0-macos.zip", &bytes2);
        http.route("https://dl.test/GNDrive-2.0.0-macos.zip", 200, bytes2);
        http.route(
            "https://dl.test/GNDrive-2.0.0-macos.zip.sha256",
            200,
            format!("{sum2}  GNDrive-2.0.0-macos.zip\n"),
        );
        let e = update_app(&opts, &installed).unwrap_err();
        assert!(e.to_string().contains("not the GN Drive app"), "{e}");
        assert_eq!(
            fs::read_to_string(installed.join("Contents/Resources/build")).unwrap(),
            "1.0.0"
        );
        assert!(fs::read_dir(&apps).unwrap().all(|e| {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            !name.starts_with(".GNDrive-update-")
        }));
    }

    struct Env {
        _tmp: tempfile::TempDir,
        target: PathBuf,
        http: Arc<FakeHttp>,
        opts: UpdateOptions,
        logs: Arc<Mutex<Vec<String>>>,
    }

    fn env(asset_name: &str, tag: &str, payload: &str, sum_override: Option<&str>) -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("gn-drive-installed");
        fs::write(&target, "OLD").unwrap();
        let tgz = make_tarball(tmp.path(), "build.tar.gz", payload);
        let sum = sum_override
            .map(String::from)
            .unwrap_or_else(|| hex::encode(Sha256::digest(&tgz)));
        let http = Arc::new(FakeHttp::default());
        let sum_name = format!("{asset_name}.sha256");
        let sig_name = format!("{asset_name}.sig");
        http.route(
            REL_URL,
            200,
            release_json(
                tag,
                &[asset_name, &sum_name, &sig_name, "GNDrive-1.2.3-macos.zip"],
            ),
        );
        sign_route(&http, trim_v(tag), asset_name, &tgz);
        http.route(&format!("https://dl.test/{asset_name}"), 200, tgz);
        http.route(
            &format!("https://dl.test/{sum_name}"),
            200,
            format!("{sum}  {asset_name}\n"),
        );
        let logs = Arc::new(Mutex::new(Vec::new()));
        let l = logs.clone();
        let opts = UpdateOptions {
            current_version: "1.0.0".into(),
            token: None,
            log: Arc::new(move |s| l.lock().push(s.to_string())),
            fetcher: http.clone(),
            arch: "arm64".into(),
            target_binary: Some(target.to_string_lossy().into_owned()),
            public_keys: test_keys(),
            ..Default::default()
        };
        Env {
            _tmp: tmp,
            target,
            http,
            opts,
            logs,
        }
    }

    /// The signature of another version, of other bytes, by another key, or
    /// text that is none.
    fn bad_signatures(file: &str, data: &[u8]) -> [String; 4] {
        let other = "08".repeat(32);
        [
            release_sig::sign(SEED, "1.0.0", file, data).unwrap(),
            release_sig::sign(SEED, "2.0.0", file, b"other bytes").unwrap(),
            release_sig::sign(&other, "2.0.0", file, data).unwrap(),
            "not a signature".into(),
        ]
    }

    #[test]
    fn a_cli_update_needs_a_good_signature() {
        let name = "gn-drive-2.0.0-macos-arm64.tar.gz";
        let e = env(name, "v2.0.0", "NEW", None);
        let data = e
            .http
            .get(&format!("https://dl.test/{name}"), &[], HTTP_TIMEOUT)
            .unwrap()
            .body;
        for bad in bad_signatures(name, &data) {
            e.http
                .route(&format!("https://dl.test/{name}.sig"), 200, bad);
            assert!(matches!(
                update(&e.opts),
                Err(SelfUpdateError::BadSignature(_))
            ));
        }
        // The pinned keys of a real build do not accept a test key.
        sign_route(&e.http, "2.0.0", name, &data);
        let mut pinned = e.opts.clone();
        pinned.public_keys = UpdateOptions::default().public_keys;
        assert!(matches!(
            update(&pinned),
            Err(SelfUpdateError::BadSignature(_))
        ));
        e.http.route(
            REL_URL,
            200,
            release_json("v2.0.0", &[name, &format!("{name}.sha256")]),
        );
        assert!(matches!(
            update(&e.opts),
            Err(SelfUpdateError::MissingSignature(_))
        ));
        let mut forced = e.opts.clone();
        forced.force = true;
        assert!(update(&forced).is_err(), "--force does not skip it");
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "OLD");
    }

    #[test]
    fn an_app_update_needs_a_good_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = make_app_bundle(tmp.path(), "1.0.0", APP_BUNDLE_ID);
        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let fresh = make_app_bundle(&build, "2.0.0", APP_BUNDLE_ID);
        let name = "GNDrive-2.0.0-macos.zip";
        let bytes = zip_app(&fresh, &tmp.path().join(name));
        let (opts, http) = app_env("2.0.0");
        http.route(&format!("https://dl.test/{name}"), 200, bytes.clone());
        http.route(
            &format!("https://dl.test/{name}.sha256"),
            200,
            format!("{}  {name}\n", hex::encode(Sha256::digest(&bytes))),
        );
        for bad in bad_signatures(name, &bytes) {
            http.route(&format!("https://dl.test/{name}.sig"), 200, bad);
            assert!(matches!(
                update_app(&opts, &installed),
                Err(SelfUpdateError::BadSignature(_))
            ));
        }
        http.route(
            REL_URL,
            200,
            release_json("v2.0.0", &[name, &format!("{name}.sha256")]),
        );
        assert!(matches!(
            update_app(&opts, &installed),
            Err(SelfUpdateError::MissingSignature(_))
        ));
        assert_eq!(
            fs::read_to_string(installed.join("Contents/Resources/build")).unwrap(),
            "1.0.0"
        );
    }

    #[test]
    fn version_compare() {
        assert!(is_newer("1.10.0", "1.9.2"));
        assert!(is_newer("v0.5.0", "0.4.0"));
        assert!(!is_newer("0.4.0", "0.4.0"));
        assert!(!is_newer("0.4", "0.4.0"));
        assert!(!is_newer("0.3.9", "0.4.0"));
        assert!(is_newer("1.0.1-rc1", "1.0.0"));
    }

    #[test]
    fn check_strips_v_prefix() {
        let e = env("gn-drive-darwin-arm64.tar.gz", "v2.0.0", "x", None);
        assert_eq!(
            check(&e.opts).unwrap(),
            ("1.0.0".to_string(), "2.0.0".to_string())
        );
    }

    #[test]
    fn check_errors() {
        let http = Arc::new(FakeHttp::default());
        let opts = UpdateOptions {
            fetcher: http.clone(),
            token: None,
            ..Default::default()
        };
        http.route(REL_URL, 404, "");
        assert!(matches!(check(&opts), Err(SelfUpdateError::NoRelease)));
        http.route(REL_URL, 500, "kaboom");
        let e = check(&opts).unwrap_err();
        assert_eq!(e.to_string(), "selfupdate: HTTP 500: kaboom");
        http.route(REL_URL, 200, "not json");
        assert!(matches!(check(&opts), Err(SelfUpdateError::NoRelease)));
        http.route(REL_URL, 200, r#"{"tag_name":"","assets":[]}"#);
        assert!(matches!(check(&opts), Err(SelfUpdateError::NoRelease)));
    }

    #[test]
    fn token_sent_as_bearer_only_when_set() {
        let mut e = env("gn-drive-darwin-arm64.tar.gz", "v2.0.0", "x", None);
        e.opts.token = Some("tok".into());
        check(&e.opts).unwrap();
        let reqs = e.http.requests.lock();
        assert!(
            reqs[0]
                .1
                .contains(&("Authorization".into(), "Bearer tok".into()))
        );
        assert!(
            reqs[0]
                .1
                .contains(&("Accept".into(), "application/vnd.github+json".into()))
        );
        drop(reqs);
        e.http.requests.lock().clear();
        e.opts.token = Some(String::new());
        check(&e.opts).unwrap();
        assert!(
            e.http.requests.lock()[0]
                .1
                .iter()
                .all(|(k, _)| k != "Authorization")
        );
    }

    #[test]
    fn update_with_legacy_asset_name() {
        let e = env(
            "gn-drive-darwin-arm64.tar.gz",
            "v2.0.0",
            "#!/bin/sh\necho NEW\n",
            None,
        );
        let r = update(&e.opts).unwrap();
        assert!(r.updated);
        assert_eq!(
            (r.old_version.as_str(), r.new_version.as_str()),
            ("1.0.0", "2.0.0")
        );
        assert_eq!(r.restart_hint, RESTART_HINT);
        assert_eq!(
            fs::read_to_string(&e.target).unwrap(),
            "#!/bin/sh\necho NEW\n"
        );
        assert_eq!(
            fs::read_to_string(with_suffix(&e.target, ".bak")).unwrap(),
            "OLD"
        );
        assert_eq!(
            fs::metadata(&e.target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!with_suffix(&e.target, ".new").exists());
        assert_eq!(
            e.logs.lock().as_slice(),
            ["↓ downloading gn-drive-darwin-arm64.tar.gz"]
        );
    }

    #[test]
    fn update_with_release_workflow_asset_name() {
        let e = env(
            "gn-drive-2.0.0-macos-arm64.tar.gz",
            "v2.0.0",
            "NEWBIN",
            None,
        );
        let r = update(&e.opts).unwrap();
        assert_eq!(r.new_version, "2.0.0");
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "NEWBIN");
    }

    #[test]
    fn update_checksum_mismatch_leaves_binary_untouched() {
        let e = env(
            "gn-drive-darwin-arm64.tar.gz",
            "v2.0.0",
            "NEW",
            Some(&"0".repeat(64)),
        );
        assert!(matches!(
            update(&e.opts),
            Err(SelfUpdateError::ChecksumMismatch)
        ));
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "OLD");
        assert!(!with_suffix(&e.target, ".bak").exists());
    }

    /// Someone on a pre-release is not put back on the release before it.
    #[test]
    fn an_older_latest_release_is_not_installed() {
        let mut e = env("gn-drive-darwin-arm64.tar.gz", "v0.6.2", "OLDER", None);
        e.opts.current_version = "0.7.0".into();
        assert!(matches!(
            update(&e.opts),
            Err(SelfUpdateError::AlreadyUpToDate)
        ));
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "OLD");
    }

    #[test]
    fn already_up_to_date_unless_forced() {
        let mut e = env("gn-drive-darwin-arm64.tar.gz", "v1.0.0", "NEW", None);
        assert!(matches!(
            update(&e.opts),
            Err(SelfUpdateError::AlreadyUpToDate)
        ));
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "OLD");
        e.opts.force = true;
        assert!(update(&e.opts).unwrap().updated);
        // empty current version never short-circuits
        let mut e2 = env("gn-drive-darwin-arm64.tar.gz", "v1.0.0", "NEW", None);
        e2.opts.current_version = String::new();
        assert!(update(&e2.opts).unwrap().updated);
    }

    #[test]
    fn no_matching_asset_and_missing_checksum() {
        let http = Arc::new(FakeHttp::default());
        let opts = UpdateOptions {
            fetcher: http.clone(),
            token: None,
            arch: "arm64".into(),
            ..Default::default()
        };
        http.route(
            REL_URL,
            200,
            release_json(
                "v2.0.0",
                &[
                    "GNDrive-2.0.0-macos.zip",
                    "gn-drive-2.0.0-linux-amd64.tar.gz",
                ],
            ),
        );
        let e = update(&opts).unwrap_err();
        assert_eq!(
            e.to_string(),
            "selfupdate: no asset matches current platform: gn-drive-darwin-arm64.tar.gz"
        );
        http.route(
            REL_URL,
            200,
            release_json("v2.0.0", &["gn-drive-2.0.0-macos-arm64.tar.gz"]),
        );
        let e = update(&opts).unwrap_err();
        assert_eq!(
            e.to_string(),
            "selfupdate: missing checksum asset gn-drive-2.0.0-macos-arm64.tar.gz.sha256"
        );
    }

    #[test]
    fn candidate_names() {
        assert_eq!(
            candidate_asset_names("0.5.0", "arm64"),
            [
                "gn-drive-darwin-arm64.tar.gz",
                "gn-drive-0.5.0-macos-arm64.tar.gz"
            ]
        );
        assert!(
            candidate_asset_names("0.5.0", "amd64")
                .contains(&"gn-drive-0.5.0-macos-x86_64.tar.gz".to_string())
        );
    }

    #[test]
    fn download_http_error() {
        let e = env("gn-drive-darwin-arm64.tar.gz", "v2.0.0", "NEW", None);
        e.http
            .route("https://dl.test/gn-drive-darwin-arm64.tar.gz", 403, "");
        assert_eq!(
            update(&e.opts).unwrap_err().to_string(),
            "selfupdate: HTTP 403: "
        );
        assert_eq!(fs::read_to_string(&e.target).unwrap(), "OLD");
    }

    #[test]
    fn extract_rejects_unsupported_and_corrupt() {
        let d = tempfile::tempdir().unwrap();
        let rar = d.path().join("a.rar");
        fs::write(&rar, "x").unwrap();
        assert!(matches!(
            extract_binary(&rar, d.path()),
            Err(SelfUpdateError::ExtractFailed(_))
        ));
        let bad = d.path().join("bad.tar.gz");
        fs::write(&bad, "not gzip").unwrap();
        assert!(matches!(
            extract_binary(&bad, d.path()),
            Err(SelfUpdateError::ExtractFailed(_))
        ));
    }

    #[test]
    fn checksum_parsing_tolerates_whitespace_and_case() {
        assert!(verify_digest(b"abc", &hex::encode(Sha256::digest(b"abc")).to_uppercase()).is_ok());
        assert!(verify_digest(b"abc", "  ").is_err());
    }

    /// A web server on this machine: it answers each path with a canned reply
    /// and records the request heads.
    fn local_server() -> (u16, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heads = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                while reader.read_line(&mut head).unwrap() > 2 {}
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                heads.lock().push(head);
                let to = |loc: String| format!("302 Found\r\nLocation: {loc}");
                let status = match path.as_str() {
                    "/same" => to("/file".into()),
                    "/away" => to(format!("http://localhost:{port}/file")),
                    "/loop" => to("/loop".into()),
                    "/relative" => to("file".into()),
                    "/lost" => "302 Found".into(),
                    "/file" => "200 OK".into(),
                    _ => "500 Broken".into(),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
            }
        });
        (port, seen)
    }

    #[test]
    fn a_token_never_follows_a_redirect_to_another_host() {
        let (port, seen) = local_server();
        let auth = [("Authorization".to_string(), "Bearer secret".to_string())];
        let get = |path: &str| {
            let url = format!("http://127.0.0.1:{port}{path}");
            UreqFetcher.get(&url, &auth, Duration::from_secs(10))
        };
        let tokens = || {
            let heads = std::mem::take(&mut *seen.lock());
            heads
                .iter()
                .map(|h| {
                    h.to_ascii_lowercase()
                        .contains("authorization: bearer secret")
                })
                .collect::<Vec<_>>()
        };
        let ok = get("/same").unwrap();
        assert_eq!((ok.status, ok.body.as_slice()), (200, &b"ok"[..]));
        assert_eq!(tokens(), [true, true]);
        assert_eq!(get("/away").unwrap().status, 200);
        assert_eq!(tokens(), [true, false]);

        assert_eq!(get("/broken").unwrap().status, 500);
        let failed = |path: &str| get(path).err().expect(path);
        assert_eq!(failed("/loop"), "too many redirects");
        assert_eq!(tokens().len(), 11);
        assert!(failed("/relative").contains("unsupported redirect"));
        assert!(failed("/lost").contains("without Location"));
    }

    /// The service and a shell start the binary by its path at any moment, and
    /// an update can be killed at any moment: the path is never empty, and
    /// always holds a whole binary.
    #[test]
    fn the_binary_is_at_its_path_all_through_a_swap() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (new, current) = (dir.path().join("new"), dir.path().join("gn-drive"));
        fs::write(&new, "new binary").unwrap();
        fs::write(&current, "old binary").unwrap();
        let (done, path) = (Arc::new(AtomicBool::new(false)), current.clone());
        let stop = done.clone();
        let watcher = std::thread::spawn(move || {
            let mut bad = 0;
            while !stop.load(Ordering::Relaxed) {
                match fs::read_to_string(&path) {
                    Ok(text) if text == "old binary" || text == "new binary" => {}
                    _ => bad += 1,
                }
            }
            bad
        });
        for _ in 0..500 {
            atomic_swap(&new, &current).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(watcher.join().unwrap(), 0);
        assert_eq!(fs::read_to_string(&current).unwrap(), "new binary");
        let bak = with_suffix(&current, ".bak");
        assert_eq!(fs::read_to_string(bak).unwrap(), "new binary");
    }

    #[test]
    fn a_swap_that_fails_leaves_the_old_binary() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("gn-drive");
        fs::write(&current, "old binary").unwrap();
        assert!(atomic_swap(&dir.path().join("missing"), &current).is_err());
        assert_eq!(fs::read_to_string(&current).unwrap(), "old binary");
    }

    /// Versions are in one order, so an update never goes back and forth.
    #[test]
    fn newer_is_a_strict_order_over_versions() {
        use proptest::prelude::*;
        let version = || {
            (prop::collection::vec(0u64..12, 1..4), "(v)?", "(-rc[0-9])?").prop_map(
                |(n, v, pre)| {
                    let n: Vec<String> = n.iter().map(u64::to_string).collect();
                    format!("{v}{}{pre}", n.join("."))
                },
            )
        };
        let numbers = |v: &str| {
            let core = v.trim_start_matches('v').split('-').next().unwrap();
            let mut n: Vec<u64> = core.split('.').map(|p| p.parse().unwrap()).collect();
            n.resize(3, 0);
            n
        };
        proptest!(|(a in version(), b in version())| {
            prop_assert_eq!(is_newer(&a, &b), numbers(&a) > numbers(&b));
        });
    }
}
