use crate::ipc::{IpcRequest, IpcResponse, read_running_endpoint, send_request};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static STAGE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_GITHUB_REPO: &str = "itsALONE/OurWallpaper";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIN_RELEASE_EXE_BYTES: u64 = 64 * 1024;
const MAX_UPDATE_ARCHIVE_BYTES: u64 = 250 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// `true` for stable releases, `false` for prereleases (`-alpha`, `-beta`, `-rc`).
    /// Ordering `(major, minor, patch, is_stable)` ensures `1.0.0-rc.1 < 1.0.0 < 1.0.1-beta.1 < 1.0.1`.
    pub is_stable: bool,
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Strictly parse a SemVer tag such as `v0.1.0`, `1.2.3`, or `v1.2.3-rc.1+build`.
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return None;
    }

    // Strip optional `+build` metadata first, then inspect optional `-prerelease`.
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, is_stable) = match without_build.split_once('-') {
        Some((c, pre)) if !pre.trim().is_empty() => (c, false),
        Some(_) => return None, // Trailing empty `-` is invalid
        None => (without_build, true),
    };

    let mut parts = core.split('.');
    let major_s = parts.next()?;
    let minor_s = parts.next()?;
    let patch_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if major_s.is_empty()
        || minor_s.is_empty()
        || patch_s.is_empty()
        || !major_s.bytes().all(|b| b.is_ascii_digit())
        || !minor_s.bytes().all(|b| b.is_ascii_digit())
        || !patch_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    Some(SemVer {
        major: major_s.parse().ok()?,
        minor: minor_s.parse().ok()?,
        patch: patch_s.parse().ok()?,
        is_stable,
    })
}

/// Return `true` strictly when `candidate` parses as a valid SemVer newer than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Resolve the GitHub `owner/repo` slug used for release checks (`itsALONE/OurWallpaper` by default).
/// In release builds this ALWAYS resolves to the compiled-in `DEFAULT_GITHUB_REPO` (no env override).
pub fn github_repo_slug() -> String {
    #[cfg(test)]
    if let Ok(custom) = std::env::var("OURWALLPAPER_UPDATE_REPO") {
        let trimmed = custom.trim();
        if let Some((owner, repo)) = trimmed.split_once('/')
            && !owner.is_empty()
            && !repo.is_empty()
            && !repo.contains('/')
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return trimmed.to_string();
        }
    }
    DEFAULT_GITHUB_REPO.to_string()
}

/// Returns `true` when the current process holds an elevated (Administrator) Win32 access token.
pub(crate) fn is_process_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err()
        || token.is_invalid()
    {
        return false;
    }
    let mut elev = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elev).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(token);
    }
    ok && elev.TokenIsElevated != 0
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubRelease {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_notes: String,
    pub asset_name: String,
    pub download_url: String,
    pub asset_size: u64,
    pub digest: Option<String>,
    pub is_zip: bool,
    pub html_url: String,
}

impl ReleaseInfo {
    pub fn size_label(&self) -> String {
        if self.asset_size >= 1024 * 1024 {
            format!("{:.1} MB", self.asset_size as f64 / (1024.0 * 1024.0))
        } else if self.asset_size >= 1024 {
            format!("{:.0} KB", self.asset_size as f64 / 1024.0)
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate {
        current_version: String,
        message: String,
    },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub staged_exe: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DeferredUiRelaunch {
    exe: PathBuf,
    digest: String,
    previous_digest: String,
    first_launch: bool,
}

#[derive(Debug, Clone)]
pub enum UpdateInstallEvent {
    Progress { fraction: f32, message: String },
    Installing,
    Staged(StagedUpdate),
    ReadyToRelaunch(Option<DeferredUiRelaunch>),
    Failed(String),
}

/// Select the best Windows binary asset (`.exe` or `.zip` containing `ourwallpaper.exe`) from a GitHub Release.
pub fn select_windows_release_asset(release: &GitHubRelease) -> Option<GitHubAsset> {
    let mut best: Option<(u8, &GitHubAsset)> = None;
    for asset in &release.assets {
        let url = asset.browser_download_url.trim();
        if !url.starts_with("https://") {
            continue;
        }
        let lower = asset.name.trim().to_ascii_lowercase();
        let priority = if lower == "ourwallpaper.exe" {
            100u8
        } else if lower.ends_with(".exe") && lower.contains("ourwallpaper") {
            95
        } else if lower.ends_with(".exe")
            && !lower.contains("setup")
            && !lower.contains("unins")
        {
            85
        } else if lower.ends_with(".exe") {
            75
        } else if lower.ends_with(".zip")
            && (lower.contains("ourwallpaper") || lower.contains("win") || lower.contains("x64"))
        {
            65
        } else if lower.ends_with(".zip") {
            50
        } else {
            continue;
        };

        if best.is_none_or(|(best_p, _)| priority > best_p) {
            best = Some((priority, asset));
        }
    }
    best.map(|(_, a)| a.clone())
}

/// Parse a GitHub Release JSON payload and compare it against `current_version`.
pub fn evaluate_github_release_json(json_str: &str, current_version: &str) -> Result<UpdateCheckResult> {
    let release: GitHubRelease =
        serde_json::from_str(json_str).context("Could not parse GitHub release metadata")?;
    if release.draft || release.prerelease {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
            message: format!("You're on the latest build (v{current_version})"),
        });
    }

    let Some(parsed_latest) = parse_semver(&release.tag_name) else {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
            message: format!("You're on the latest build (v{current_version})"),
        });
    };
    if !parsed_latest.is_stable {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
            message: format!("You're on the latest build (v{current_version})"),
        });
    }

    if !is_newer_version(current_version, &release.tag_name) {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
            message: format!("Up to date · v{current_version}"),
        });
    }

    let Some(asset) = select_windows_release_asset(&release) else {
        return Ok(UpdateCheckResult::UpToDate {
            current_version: current_version.to_string(),
            message: format!("Release v{parsed_latest} has no Windows asset yet"),
        });
    };

    let notes = if release.body.trim().is_empty() {
        if release.name.trim().is_empty() {
            format!("OurWallpaper v{parsed_latest}")
        } else {
            release.name.trim().to_string()
        }
    } else {
        release.body.trim().to_string()
    };

    let asset_name = asset.name.trim().to_string();
    let download_url = asset.browser_download_url.trim().to_string();
    let is_zip = asset_name.to_ascii_lowercase().ends_with(".zip");
    Ok(UpdateCheckResult::UpdateAvailable(ReleaseInfo {
        version: parsed_latest.to_string(),
        tag_name: release.tag_name,
        release_notes: notes,
        asset_name,
        download_url,
        asset_size: asset.size,
        digest: asset.digest,
        is_zip,
        html_url: release.html_url,
    }))
}

fn expected_asset(url: &str, tag: &str, asset: &str) -> bool {
    crate::engine::local_files::valid_leaf(asset)
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && url == format!("https://github.com/{}/releases/download/{tag}/{asset}", github_repo_slug())
}

fn validate_download(release: &ReleaseInfo) -> Result<()> {
    if !expected_asset(&release.download_url, &release.tag_name, &release.asset_name)
        || !is_newer_version(CURRENT_VERSION, &release.version)
        || parse_semver(&release.tag_name).is_none_or(|v| !v.is_stable || v.to_string() != release.version)
        || !release.digest.as_deref().and_then(|d| d.strip_prefix("sha256:"))
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        bail!("Expected a newer release from the configured repository with a SHA-256 digest");
    }
    Ok(())
}

fn build_updater_agent(per_read_timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    crate::engine::egress::agent(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(per_read_timeout_secs.max(5))))
        .max_redirects(8)
        .proxy(None)
        .timeout_resolve(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(900)))
        .build(), true)
}

/// Query GitHub Releases for the latest stable OurWallpaper release.
/// HTTP 404 (no published release yet) is cleanly treated as up-to-date.
pub fn check_for_updates() -> Result<UpdateCheckResult> {
    let repo = github_repo_slug();
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let ua = format!("OurWallpaper/{CURRENT_VERSION}");
    let agent = build_updater_agent(10);

    let mut resp = match agent
        .get(&url)
        .header("User-Agent", &ua)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(404)) => {
            return Ok(UpdateCheckResult::UpToDate {
                current_version: CURRENT_VERSION.to_string(),
                message: format!("You're on the latest build (v{CURRENT_VERSION})"),
            });
        }
        Err(ureq::Error::StatusCode(403 | 429)) => {
            bail!("GitHub rate limit reached. Please try again in a few minutes.");
        }
        Err(ureq::Error::Timeout(_)) => {
            bail!("Update check timed out. Check your internet connection.");
        }
        Err(ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::Io(_)) => {
            bail!("Unable to reach GitHub — check your internet connection.");
        }
        Err(err) => {
            log::warn!("GitHub update check failed ({url}): {err}");
            bail!("Could not check for updates right now.");
        }
    };

    let body = resp
        .body_mut().with_config().limit(4 * 1024 * 1024)
        .read_to_string()
        .context("Connection interrupted while checking for updates")?;
    evaluate_github_release_json(&body, CURRENT_VERSION)
}

/// Validate that `path` is a non-empty, genuine Windows PE executable (`MZ` DOS header + `PE\0\0` signature).
pub fn validate_windows_pe_binary(path: &Path, min_bytes: u64) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(|err| {
        log::warn!("Update verification failed (missing '{}'): {err}", path.display());
        anyhow::anyhow!("Downloaded update file is missing or incomplete. Please try again.")
    })?;
    if !meta.is_file() || meta.len() < min_bytes.max(64) {
        log::warn!("Update verification failed: file too small ({} bytes)", meta.len());
        bail!("Downloaded update package was incomplete. Please try again.");
    }

    let mut f = std::fs::File::open(path).map_err(|err| {
        log::warn!("Update verification failed opening '{}': {err}", path.display());
        anyhow::anyhow!("Could not verify downloaded update package. Please try again.")
    })?;
    let mut dos_hdr = [0u8; 64];
    if f.read_exact(&mut dos_hdr).is_err() || &dos_hdr[0..2] != b"MZ" {
        log::warn!("Update verification rejected '{}': missing MZ header", path.display());
        bail!("Downloaded update package could not be verified as a valid Windows app.");
    }

    let pe_offset = u32::from_le_bytes([dos_hdr[60], dos_hdr[61], dos_hdr[62], dos_hdr[63]]) as u64;
    if pe_offset < 64 || pe_offset + 4 > meta.len() {
        log::warn!("Update verification rejected '{}': invalid PE offset {pe_offset}", path.display());
        bail!("Downloaded update package could not be verified as a valid Windows app.");
    }
    f.seek(SeekFrom::Start(pe_offset))?;
    let mut pe_sig = [0u8; 4];
    if f.read_exact(&mut pe_sig).is_err() || &pe_sig != b"PE\0\0" {
        log::warn!("Update verification rejected '{}': missing PE signature", path.display());
        bail!("Downloaded update package could not be verified as a valid Windows app.");
    }
    Ok(())
}

/// Extract `ourwallpaper.exe` (or the largest `.exe`) from a downloaded release `.zip` archive.
pub fn extract_exe_from_zip(zip_path: &Path, out_exe: &Path) -> Result<()> {
    let file = std::fs::File::open(zip_path)
        .with_context(|| format!("Failed to open update archive {}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).context("Downloaded archive is not a valid ZIP")?;

    let mut chosen_idx: Option<usize> = None;
    let mut chosen_score: (u8, u64) = (0, 0);
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        if !entry.is_file() {
            continue;
        }
        let Ok(raw_name) = entry.name() else {
            continue;
        };
        let name = raw_name.replace('\\', "/").to_ascii_lowercase();
        if !name.ends_with(".exe") {
            continue;
        }
        let prio = if name == "ourwallpaper.exe" || name.ends_with("/ourwallpaper.exe") {
            2u8
        } else {
            1u8
        };
        let score = (prio, entry.size());
        if score > chosen_score {
            chosen_score = score;
            chosen_idx = Some(i);
        }
    }

    let idx = chosen_idx.context("Release ZIP archive does not contain ourwallpaper.exe")?;
    let entry = archive.by_index(idx)?;
    if entry.size() > MAX_UPDATE_ARCHIVE_BYTES {
        bail!("Release binary exceeds maximum allowed size");
    }
    let mut out = std::fs::File::create_new(out_exe)?;
    let written = std::io::copy(&mut entry.take(MAX_UPDATE_ARCHIVE_BYTES + 1), &mut out)?;
    if written > MAX_UPDATE_ARCHIVE_BYTES {
        drop(out);
        let _ = std::fs::remove_file(out_exe);
        bail!("Extracted release binary exceeds maximum allowed size");
    }
    out.flush()?;
    Ok(())
}

/// Compute the sibling `.old` backup path (`<exe>.old`) for a running Windows executable.
pub fn old_binary_path_for(exe_path: &Path) -> PathBuf {
    let mut os = exe_path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Safe Windows self-replacement:
/// 1. Delete any stale `<current_exe>.old`,
/// 2. Rename running `current_exe` -> `<current_exe>.old`,
/// 3. Move verified `staged_new_exe` -> `current_exe` (rolling back if step 3 fails).
pub fn swap_executable_files(current_exe: &Path, staged_new_exe: &Path) -> Result<PathBuf> {
    let old_exe = old_binary_path_for(current_exe);
    if old_exe.exists() {
        let _ = std::fs::remove_file(&old_exe);
    }

    std::fs::rename(current_exe, &old_exe).with_context(|| {
        format!(
            "Failed to stage running executable {} -> {}",
            current_exe.display(),
            old_exe.display()
        )
    })?;

    if let Err(err) = std::fs::rename(staged_new_exe, current_exe) {
        // Cross-volume fallback: copy into a sibling `.new` temp file on the destination volume
        // first, then atomically rename into `current_exe`, rolling back cleanly on any failure.
        let mut new_os = current_exe.as_os_str().to_os_string();
        new_os.push(".new");
        let sibling_tmp = PathBuf::from(new_os);
        let _ = std::fs::remove_file(&sibling_tmp);

        let moved_ok = std::fs::copy(staged_new_exe, &sibling_tmp)
            .and_then(|_| std::fs::rename(&sibling_tmp, current_exe))
            .is_ok();
        if moved_ok {
            let _ = std::fs::remove_file(staged_new_exe);
        } else {
            let _ = std::fs::remove_file(&sibling_tmp);
            let _ = std::fs::rename(&old_exe, current_exe);
            log::warn!(
                "Failed to install new executable into {}: {err}",
                current_exe.display()
            );
            bail!("Could not replace the application binary. Please close other instances and retry.");
        }
    }

    Ok(old_exe)
}

/// Clean up any leftover `ourwallpaper.exe.old`, `.bak`, and temporary update files next to `exe_path`.
/// Returns `true` if a stale `.old`/`.bak` binary was removed.
pub fn cleanup_old_binary_next_to(exe_path: &Path) -> bool {
    let mut removed_old = false;
    let mut bak_os = exe_path.as_os_str().to_os_string();
    bak_os.push(".bak");
    let bak_exe = PathBuf::from(bak_os);

    for stale in [old_binary_path_for(exe_path), bak_exe] {
        if stale.is_file() {
            // Retry briefly in case the previous process is still releasing its image mapping.
            for attempt in 0..4 {
                if std::fs::remove_file(&stale).is_ok() {
                    removed_old = true;
                    break;
                }
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }
    }

    if let Some(dir) = exe_path.parent() {
        for tmp_name in [
            "ourwallpaper.update.part",
            "ourwallpaper.update.zip",
            "ourwallpaper.update.exe",
        ] {
            let p = dir.join(tmp_name);
            if p.is_file() {
                let _ = std::fs::remove_file(p);
            }
        }
        // Clean up PID-scoped temporary update artifacts left behind by crashed/killed updaters,
        // leaving active-PID files and `.bak` rollback copies untouched.
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(rest) = name.strip_prefix("ourwallpaper.update.")
                    && (name.ends_with(".part") || name.ends_with(".exe"))
                    && let Some(pid_s) = rest.split('.').next()
                    && let Ok(pid) = pid_s.parse::<u32>()
                    && !crate::platform::win32_desktop::is_process_alive(pid)
                {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
    removed_old
}

/// Remove orphaned `.part` / `.tmp.exe` staging artifacts left by interrupted background downloads.
pub fn cleanup_staged_temp_artifacts_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_legacy_part = name == "ourwallpaper-staged.part";
        let is_temp_artifact = name.starts_with("ourwallpaper-staged.")
            && (name.ends_with(".part") || name.ends_with(".tmp.exe"));
        if is_legacy_part || is_temp_artifact {
            // Do not remove an in-flight download belonging to any currently alive process.
            if let Some(rest) = name.strip_prefix("ourwallpaper-staged.")
                && let Some(pid_s) = rest.split('.').next()
                && let Ok(pid) = pid_s.parse::<u32>()
                && crate::platform::win32_desktop::is_process_alive(pid)
            {
                continue;
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Directory where hands-free background updates are staged before applying on restart/exit.
pub fn staged_updates_dir() -> PathBuf {
    crate::config::app_data_dir().join("updates").join("public")
}

fn staged_paths_in(dir: &Path) -> (PathBuf, PathBuf) {
    (
        dir.join("ourwallpaper-staged.exe"),
        dir.join("staged_version.txt"),
    )
}

/// Return `true` when `staged_version` already satisfies or exceeds `target_release_version`,
/// preventing unnecessary re-downloads or infinite update loops.
pub fn staged_version_satisfies_release(staged_version: &str, target_release_version: &str) -> bool {
    match (
        parse_semver(staged_version),
        parse_semver(target_release_version),
    ) {
        (Some(staged), Some(target)) => staged >= target,
        _ => staged_version.trim() == target_release_version.trim(),
    }
}

// The daemon and panel may inspect, publish or apply the same pair of files.
// Hold the edition lock only during local file operations, never during a download.
fn lock_staging(dir: &Path) -> Result<std::fs::File> {
    let (exe, meta) = staged_paths_in(dir);
    if ![exe, meta, dir.join("staging.lock")].iter().all(|p| crate::engine::local_files::ordinary(p)) {
        bail!("Update staging requires a local directory without links or junctions");
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(dir.join("staging.lock"))?;
    lock.try_lock().context("Another updater is accessing the staged build")?;
    Ok(lock)
}

/// Inspect the staged executable and its version and digest.
/// Cleans up stale, orphaned, or corrupt staged artifacts automatically.
pub fn find_pending_staged_update_in(
    dir: &Path,
    current_version: &str,
    min_bytes: u64,
) -> Option<StagedUpdate> {
    let _lock = lock_staging(dir).ok()?;
    inspect_staged_pair(dir, current_version, min_bytes)
}

fn inspect_staged_pair(dir: &Path, current_version: &str, min_bytes: u64) -> Option<StagedUpdate> {
    let (exe_path, ver_path) = staged_paths_in(dir);
    let Ok(raw_ver) = crate::engine::local_files::read_small(&ver_path, 1024) else {
        if exe_path.is_file() {
            let _ = std::fs::remove_file(&exe_path);
        }
        return None;
    };
    let version_text = String::from_utf8(raw_ver).ok()?;
    let raw_ver = version_text.as_str();
    let version = raw_ver.lines().next()?.trim().to_string();
    if !is_newer_version(current_version, &version) {
        let _ = std::fs::remove_file(&exe_path);
        let _ = std::fs::remove_file(&ver_path);
        return None;
    }
    if validate_windows_pe_binary(&exe_path, min_bytes).is_err() {
        let _ = std::fs::remove_file(&exe_path);
        let _ = std::fs::remove_file(&ver_path);
        return None;
    }
    if raw_ver != format!("{version}\n{}", file_digest(&exe_path).ok()?) {
        return None;
    }
    Some(StagedUpdate {
        version,
        staged_exe: exe_path,
    })
}

/// Check `%APPDATA%\OurWallpaper\updates` for a valid, PE-verified staged update ready to apply.
pub fn find_pending_staged_update() -> Option<StagedUpdate> {
    find_pending_staged_update_in(&staged_updates_dir(), CURRENT_VERSION, MIN_RELEASE_EXE_BYTES)
}

fn verify_exe_dir_writable(current_exe: &Path) -> Result<()> {
    let exe_dir = current_exe
        .parent()
        .context("Executable has no parent directory")?;
    let probe = exe_dir.join(format!(
        ".ourwallpaper_upd_{}_{}.tmp",
        std::process::id(),
        STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::File::create_new(&probe).is_err() {
        bail!(
            "Cannot write to {} — move OurWallpaper to a user-writable folder or run as Administrator to auto-update.",
            exe_dir.display()
        );
    }
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Download and PE-verify `release` into `%APPDATA%\OurWallpaper\updates\<edition>\ourwallpaper-staged.exe`
/// without disrupting the running app. Returns immediately if an equal or newer version is already staged.
pub fn download_and_stage_update<F>(release: &ReleaseInfo, mut on_event: F) -> Result<StagedUpdate>
where
    F: FnMut(UpdateInstallEvent),
{
    validate_download(release)?;
    // Reject read-only install directories (e.g. Program Files without elevation) up front
    // so we never waste bandwidth staging an update that apply_staged_update() cannot swap in.
    let current_exe = std::env::current_exe().context("Could not locate running executable")?;
    verify_exe_dir_writable(&current_exe)?;

    let dir = staged_updates_dir();
    if !crate::engine::local_files::ordinary(&dir) {
        bail!("Invalid staging directory");
    }
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create staging directory {}", dir.display()))?;

    if let Some(existing) = find_pending_staged_update_in(&dir, CURRENT_VERSION, MIN_RELEASE_EXE_BYTES)
        && staged_version_satisfies_release(&existing.version, &release.version)
    {
        on_event(UpdateInstallEvent::Staged(existing.clone()));
        return Ok(existing);
    }

    let (staged_exe, ver_path) = staged_paths_in(&dir);
    let seq = STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let part_path = dir.join(format!("ourwallpaper-staged.{pid}.{seq}.part"));
    let tmp_exe = dir.join(format!("ourwallpaper-staged.{pid}.{seq}.tmp.exe"));

    struct TempCleanup(PathBuf, PathBuf);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let _tmp_guard = TempCleanup(part_path.clone(), tmp_exe.clone());

    let ua = format!("OurWallpaper/{CURRENT_VERSION}");
    let agent = build_updater_agent(120);
    on_event(UpdateInstallEvent::Progress {
        fraction: 0.0,
        message: "Downloading update in background...".to_string(),
    });

    let mut resp = agent
        .get(&release.download_url)
        .header("User-Agent", &ua)
        .call()
        .map_err(|err| {
            log::warn!("Background update download failed: {err}");
            anyhow::anyhow!("Failed to download update from GitHub.")
        })?;

    let total_bytes = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(release.asset_size);

    if total_bytes > MAX_UPDATE_ARCHIVE_BYTES {
        bail!("Update package exceeds safety size limit");
    }

    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create_new(&part_path)
        .with_context(|| format!("Failed to create {}", part_path.display()))?;
    let mut buf = [0u8; 32 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit: Option<Instant> = None;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        done = done.saturating_add(n as u64);
        if done > MAX_UPDATE_ARCHIVE_BYTES {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            bail!("Update download exceeded safety size limit");
        }
        file.write_all(&buf[..n])?;
        if last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(80)) {
            let speed_mb =
                (done as f64 / started.elapsed().as_secs_f64().max(0.05)) / (1024.0 * 1024.0);
            let frac = if total_bytes > 0 {
                (done as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let pct = (frac * 100.0).round() as u32;
            let msg = if total_bytes > 0 {
                format!("Downloading v{}... {pct}% · {speed_mb:.1} MB/s", release.version)
            } else {
                format!(
                    "Downloading v{}... {:.1} MB · {speed_mb:.1} MB/s",
                    release.version,
                    done as f64 / (1024.0 * 1024.0)
                )
            };
            on_event(UpdateInstallEvent::Progress {
                fraction: frac,
                message: msg,
            });
            last_emit = Some(Instant::now());
        }
    }
    file.flush()?;
    check_package(&part_path, done, total_bytes, release.asset_size, release.digest.as_deref())?;
    drop(file);

    if release.is_zip {
        extract_exe_from_zip(&part_path, &tmp_exe)?;
        let _ = std::fs::remove_file(&part_path);
    } else {
        std::fs::rename(&part_path, &tmp_exe)
            .context("Failed to prepare downloaded update executable")?;
    }

    validate_windows_pe_binary(&tmp_exe, MIN_RELEASE_EXE_BYTES)?;

    // Hash the verified executable before promotion, including ZIP installs.
    let digest = file_digest(&tmp_exe)?;
    let lock = lock_staging(&dir)?;
    if let Some(existing) = inspect_staged_pair(&dir, CURRENT_VERSION, MIN_RELEASE_EXE_BYTES)
        && staged_version_satisfies_release(&existing.version, &release.version)
    {
        drop(lock);
        on_event(UpdateInstallEvent::Staged(existing.clone()));
        return Ok(existing);
    }
    std::fs::rename(&tmp_exe, &staged_exe).context("Failed to promote staged update")?;
    crate::config::atomic_write_text(&ver_path, &format!("{}\n{digest}", release.version))?;
    drop(lock);
    let staged = StagedUpdate {
        version: release.version.clone(),
        staged_exe,
    };
    log::info!(
        "Staged PE-verified OurWallpaper update v{} at {}",
        staged.version,
        staged.staged_exe.display()
    );
    on_event(UpdateInstallEvent::Staged(staged.clone()));
    Ok(staged)
}

// Validate both GitHub's asset metadata and the transfer length before extraction.
fn check_package(path: &Path, received: u64, announced: u64, expected: u64, digest: Option<&str>) -> Result<()> {
    if received == 0 || [announced, expected].into_iter().any(|n| n != 0 && n != received) {
        bail!("Incomplete update or unexpected package size ({received} bytes)");
    }
    if !digest.context("Missing SHA-256 digest")?.eq_ignore_ascii_case(&file_digest(path)?)
    {
        bail!("Downloaded update does not match the published SHA-256 digest");
    }
    Ok(())
}

fn file_digest(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut reader = std::fs::File::open(path)?;
    if reader.metadata()?.len() > MAX_UPDATE_ARCHIVE_BYTES {
        bail!("Update exceeds the size limit");
    }
    let mut hash = Sha256::new();
    let mut block = [0; 32768];
    loop {
        let n = reader.read(&mut block)?;
        if n == 0 { break; }
        hash.update(&block[..n]);
    }
    use std::fmt::Write as _;
    let mut hex = String::from("sha256:");
    for byte in hash.finalize() {
        write!(&mut hex, "{byte:02x}")?;
    }
    Ok(hex)
}

// Only the first launch can roll back. A successful daemon may already own the new image.
fn launch_after_swap(
    current: &Path,
    first_launch: bool,
    digest: &str,
    previous_digest: &str,
    mut launch: impl FnMut() -> std::io::Result<()>,
) -> Result<()> {
    // Keep the matching image locked through each process creation.
    let mut start = |expected: &str| {
        let _guard = checked_image(current, expected)?;
        launch()
    };
    let Err(err) = start(digest) else { return Ok(()) };
    if !first_launch {
        bail!("Updated engine started, but the Control Panel could not open: {err}");
    }
    let backup = old_binary_path_for(current);
    std::fs::rename(&backup, current).with_context(|| {
        format!("Launch failed ({err}). Could not restore {}", backup.display())
    })?;
    start(previous_digest).context("Restored the previous executable, but could not restart it")?;
    bail!("The update could not start ({err}). Restored and restarted the previous version.")
}

// Keep the installed image read-only and non-replaceable through CreateProcess.
// Release this handle before the rollback branch needs to rename the backup.
fn checked_image(path: &Path, expected: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?;
    if !crate::engine::local_files::ordinary(path)
        || file_digest(path).map_err(std::io::Error::other)? != expected
    {
        return Err(std::io::Error::other("Installed image differs from the verified update"));
    }
    Ok(file)
}

fn start_updated_process(current: &Path, arg: &str, first_launch: bool,
                         digest: &str, previous_digest: &str) -> Result<()> {
    launch_after_swap(current, first_launch, digest, previous_digest, || {
        Command::new(current)
            .arg(arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
    })
}

/// Launch the verified updated Studio UI executable *after* the current Studio process has
/// closed its window and released `SingleInstanceGuard::acquire_ui()`.
pub fn launch_deferred_ui_relaunch(plan: &DeferredUiRelaunch) -> Result<()> {
    start_updated_process(
        &plan.exe,
        "--ui",
        plan.first_launch,
        &plan.digest,
        &plan.previous_digest,
    )
}

fn verify_release_json_matches_staged_digest(
    json_str: &str,
    expected_version: &str,
    staged_digest: &str,
) -> Result<()> {
    let release: GitHubRelease =
        serde_json::from_str(json_str).context("Could not parse live GitHub release metadata")?;
    if release.draft || release.prerelease {
        bail!("Refusing non-stable GitHub release while elevated");
    }
    let Some(parsed) = parse_semver(&release.tag_name) else {
        bail!("Live GitHub release tag is invalid");
    };
    if !parsed.is_stable || parsed.to_string() != expected_version {
        bail!(
            "Staged version v{expected_version} does not match live GitHub release {}",
            release.tag_name
        );
    }
    let expected_prefix = format!(
        "https://github.com/{DEFAULT_GITHUB_REPO}/releases/download/{}/",
        release.tag_name
    );
    let matched_exe = release.assets.iter().any(|asset| {
        let name = asset.name.trim();
        let lower = name.to_ascii_lowercase();
        let url = asset.browser_download_url.trim();
        crate::engine::local_files::valid_leaf(name)
            && lower.ends_with(".exe")
            && lower.contains("ourwallpaper")
            && url == format!("{expected_prefix}{name}")
            && asset
                .digest
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(staged_digest))
    });
    if !matched_exe {
        bail!(
            "Refusing elevated staged update from %APPDATA%: binary SHA-256 did not match live GitHub release digest for {DEFAULT_GITHUB_REPO}"
        );
    }
    Ok(())
}

fn verify_staged_digest_against_live_github(version: &str, staged_digest: &str) -> Result<()> {
    if !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        bail!("Invalid staged version string");
    }
    let ua = format!("OurWallpaper/{CURRENT_VERSION}");
    let agent = build_updater_agent(10);
    let urls = [
        format!("https://api.github.com/repos/{DEFAULT_GITHUB_REPO}/releases/tags/v{version}"),
        format!("https://api.github.com/repos/{DEFAULT_GITHUB_REPO}/releases/latest"),
    ];
    let mut last_err = anyhow::anyhow!(
        "Could not verify staged update against live GitHub release metadata while running elevated"
    );
    for url in urls {
        match agent
            .get(&url)
            .header("User-Agent", &ua)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .call()
        {
            Ok(mut resp) => {
                if let Ok(body) = resp
                    .body_mut()
                    .with_config()
                    .limit(4 * 1024 * 1024)
                    .read_to_string()
                {
                    match verify_release_json_matches_staged_digest(&body, version, staged_digest) {
                        Ok(()) => return Ok(()),
                        Err(err) => last_err = err,
                    }
                }
            }
            Err(err) => {
                last_err = anyhow::anyhow!(
                    "Refusing unverified elevated staged update (GitHub verification failed: {err})"
                );
            }
        }
    }
    Err(last_err)
}

/// Apply an already-staged update binary cleanly (either immediately with relaunch or silently on exit).
/// When `relaunch && reopen_ui`, returns a `DeferredUiRelaunch` plan so Studio spawns the new `--ui`
/// process ONLY after dropping its single-instance mutex (never racing itself!).
pub fn apply_staged_update(
    staged: &StagedUpdate,
    relaunch: bool,
    reopen_ui: bool,
) -> Result<Option<DeferredUiRelaunch>> {
    let current_exe = std::env::current_exe().context("Could not locate running executable")?;
    if !staged.staged_exe.is_file() {
        bail!("Staged update binary is no longer present");
    }
    // Another process may have staged a newer build since this panel opened.
    let dir = staged_updates_dir();
    let lock = lock_staging(&dir)?;
    let (exe, metadata) = staged_paths_in(&dir);
    let manifest = String::from_utf8(crate::engine::local_files::read_small(&metadata, 1024)?)?;
    let actual_digest = file_digest(&exe)?;
    if staged.staged_exe != exe || !is_newer_version(CURRENT_VERSION, &staged.version)
        || manifest != format!("{}\n{actual_digest}", staged.version)
    {
        bail!("Staged update changed. Please check for updates again.");
    }
    validate_windows_pe_binary(&staged.staged_exe, MIN_RELEASE_EXE_BYTES)?;

    // Hardening: when running elevated (Administrator), NEVER blindly swap an executable staged
    // in user-writable `%APPDATA%` without matching its SHA-256 directly against live GitHub API
    // release metadata for the hardcoded `DEFAULT_GITHUB_REPO`.
    if is_process_elevated() {
        verify_staged_digest_against_live_github(&staged.version, &actual_digest)?;
    }

    if let Err(err) = verify_exe_dir_writable(&current_exe) {
        // Clear unapplyable staged metadata & binary so the user is not trapped in a
        // recurring "Restart Now" banner loop in a read-only installation folder.
        let _ = std::fs::remove_file(&metadata);
        let _ = std::fs::remove_file(&exe);
        return Err(err);
    }

    let digest = actual_digest.as_str();
    let previous_digest = file_digest(&current_exe)?;
    swap_executable_files(&current_exe, &staged.staged_exe)?;
    if let Err(err) = checked_image(&current_exe, digest) {
        std::fs::rename(old_binary_path_for(&current_exe), &current_exe)?;
        checked_image(&current_exe, &previous_digest).context("Rollback verification failed")?;
        return Err(err.into());
    }
    let _ = std::fs::remove_file(dir.join("staged_version.txt"));
    drop(lock);

    let mut ui_relaunch = None;
    if relaunch {
        let old_daemon_pid = read_running_endpoint().map(|ep| ep.pid);
        let daemon_was_running = matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok));
        if daemon_was_running {
            let _ = send_request(IpcRequest::Shutdown);
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let ipc_gone = send_request(IpcRequest::Ping).is_err();
                let pid_gone = old_daemon_pid
                    .is_none_or(|pid| !crate::platform::win32_desktop::is_process_alive(pid));
                if ipc_gone && pid_gone {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            start_updated_process(&current_exe, "--daemon", true, digest, &previous_digest)?;
            std::thread::sleep(Duration::from_millis(250));
        }
        if reopen_ui {
            ui_relaunch = Some(DeferredUiRelaunch {
                exe: current_exe,
                digest: digest.to_string(),
                previous_digest,
                first_launch: !daemon_was_running,
            });
        }
    }
    log::info!(
        "Applied staged OurWallpaper update v{} (relaunch={relaunch})",
        staged.version
    );
    Ok(ui_relaunch)
}

/// Clean up any stale `ourwallpaper.exe.old`/`.bak` and orphaned staging artifacts left by a prior update.
/// Called early in `main()`.
pub fn cleanup_stale_old_binary() {
    if let Ok(exe) = std::env::current_exe()
        && cleanup_old_binary_next_to(&exe)
    {
        log::info!("Cleaned up previous executable backup after self-update");
    }
    // Also clean up any already-installed staged update files (`staged_version <= CURRENT_VERSION`)
    // and orphaned temporary `.part`/`.tmp.exe` staging files.
    let stage_dir = staged_updates_dir();
    cleanup_staged_temp_artifacts_in(&stage_dir);
    let _ = find_pending_staged_update();
}

/// Download, validate, atomically swap the Windows executable, gracefully stop any running daemon,
/// and relaunch the updated `ourwallpaper.exe` (reopening `--ui` when `reopen_ui` is true).
pub fn download_and_install_update<F>(
    release: &ReleaseInfo,
    reopen_ui: bool,
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(UpdateInstallEvent),
{
    validate_download(release)?;

    let current_exe = std::env::current_exe().context("Could not locate running executable")?;
    verify_exe_dir_writable(&current_exe)?;
    let exe_dir = current_exe
        .parent()
        .context("Executable has no parent directory")?;

    let seq = STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = format!("ourwallpaper.update.{}.{seq}", std::process::id());
    let part_path = exe_dir.join(format!("{base}.part"));
    let staged_exe = exe_dir.join(format!("{base}.exe"));

    struct InstallTempCleanup(PathBuf, PathBuf);
    impl Drop for InstallTempCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let _install_tmp_guard = InstallTempCleanup(part_path.clone(), staged_exe.clone());

    let ua = format!("OurWallpaper/{CURRENT_VERSION}");
    let agent = build_updater_agent(30);
    on_event(UpdateInstallEvent::Progress {
        fraction: 0.0,
        message: "Connecting to GitHub...".to_string(),
    });

    let mut resp = agent
        .get(&release.download_url)
        .header("User-Agent", &ua)
        .call()
        .map_err(|err| {
            log::warn!("Update download request failed: {err}");
            anyhow::anyhow!("Failed to download update from GitHub.")
        })?;

    let total_bytes = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(release.asset_size);

    if total_bytes > MAX_UPDATE_ARCHIVE_BYTES {
        bail!("Update package exceeds safety size limit");
    }

    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create_new(&part_path)
        .with_context(|| format!("Failed to create {}", part_path.display()))?;
    let mut buf = [0u8; 32 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit: Option<Instant> = None;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        done = done.saturating_add(n as u64);
        if done > MAX_UPDATE_ARCHIVE_BYTES {
            drop(file);
            bail!("Update download exceeded safety size limit");
        }
        file.write_all(&buf[..n])?;
        if last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(80)) {
            let speed_mb =
                (done as f64 / started.elapsed().as_secs_f64().max(0.05)) / (1024.0 * 1024.0);
            let frac = if total_bytes > 0 {
                (done as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let pct = (frac * 100.0).round() as u32;
            let msg = if total_bytes > 0 {
                format!("Updating... {pct}% · {speed_mb:.1} MB/s")
            } else {
                format!(
                    "Updating... {:.1} MB · {speed_mb:.1} MB/s",
                    done as f64 / (1024.0 * 1024.0)
                )
            };
            on_event(UpdateInstallEvent::Progress {
                fraction: frac,
                message: msg,
            });
            last_emit = Some(Instant::now());
        }
    }
    file.flush()?;
    check_package(&part_path, done, total_bytes, release.asset_size, release.digest.as_deref())?;
    drop(file);

    on_event(UpdateInstallEvent::Installing);

    if release.is_zip {
        extract_exe_from_zip(&part_path, &staged_exe)?;
        let _ = std::fs::remove_file(&part_path);
    } else {
        std::fs::rename(&part_path, &staged_exe)
            .context("Failed to prepare downloaded update executable")?;
    }

    validate_windows_pe_binary(&staged_exe, MIN_RELEASE_EXE_BYTES)?;

    // Safely replace the running executable (`ourwallpaper.exe` -> `ourwallpaper.exe.old`).
    let verified = file_digest(&staged_exe)?;
    let digest = verified.as_str();
    if !release.is_zip && !release.digest.as_deref().is_some_and(|d| d.eq_ignore_ascii_case(digest)) {
        bail!("Installer changed after download");
    }
    let previous_digest = file_digest(&current_exe)?;
    swap_executable_files(&current_exe, &staged_exe)?;
    if let Err(err) = checked_image(&current_exe, digest) {
        std::fs::rename(old_binary_path_for(&current_exe), &current_exe)?;
        checked_image(&current_exe, &previous_digest).context("Rollback verification failed")?;
        return Err(err.into());
    }

    // Gracefully shut down any running daemon and wait for its PID to exit before relaunching
    // so the updated daemon never races the old process's single-instance lock.
    let old_daemon_pid = read_running_endpoint().map(|ep| ep.pid);
    let daemon_was_running = matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok));
    if daemon_was_running {
        let _ = send_request(IpcRequest::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let ipc_gone = send_request(IpcRequest::Ping).is_err();
            let pid_gone = old_daemon_pid
                .is_none_or(|pid| !crate::platform::win32_desktop::is_process_alive(pid));
            if ipc_gone && pid_gone {
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    // Launch the updated daemon cleanly; defer `--ui` relaunch until Studio releases its mutex.
    if daemon_was_running {
        start_updated_process(&current_exe, "--daemon", true, digest, &previous_digest)?;
        std::thread::sleep(Duration::from_millis(250));
    }
    let ui_relaunch = reopen_ui.then(|| DeferredUiRelaunch {
        exe: current_exe,
        digest: digest.to_string(),
        previous_digest,
        first_launch: !daemon_was_running,
    });

    on_event(UpdateInstallEvent::ReadyToRelaunch(ui_relaunch));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_exe_dir_writable_rejects_unwritable_parent_and_allows_temp_dir() {
        let dir = std::env::temp_dir().join(format!("ow-upd-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(verify_exe_dir_writable(&dir.join("ourwallpaper.exe")).is_ok());

        // A file used as a parent directory cannot accept probe file creation.
        let file_as_dir = dir.join("not_a_dir");
        std::fs::write(&file_as_dir, b"x").unwrap();
        assert!(verify_exe_dir_writable(&file_as_dir.join("ourwallpaper.exe")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_source_and_launch_image_are_bound_to_the_verified_release() {
        let url = format!("https://github.com/{}/releases/download/v2.0.0/app.exe", github_repo_slug());
        assert!(expected_asset(&url, "v2.0.0", "app.exe"));
        assert!(!expected_asset(&url, "v2.0.1", "app.exe"));
        assert!(!expected_asset(&url.replace("github.com/", "example.com/"), "v2.0.0", "app.exe"));
        let path = std::env::temp_dir().join(format!("update-guard-{}.bin", std::process::id()));
        std::fs::write(&path, b"original").unwrap();
        assert!(check_package(&path, 8, 8, 8, None).is_err());
        let digest = file_digest(&path).unwrap();
        let lock = checked_image(&path, &digest).unwrap();
        assert!(std::fs::write(&path, b"changed").is_err());
        drop(lock);
        std::fs::write(&path, b"changed").unwrap();
        assert!(checked_image(&path, &digest).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn staging_is_edition_local_and_rejects_bad_lengths_and_digests() {
        assert!(staged_updates_dir().ends_with("updates/public"));
        let path = std::env::temp_dir().join(format!("ow-digest-{}-public", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let expected = Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(check_package(&path, 3, 3, 3, expected).is_ok());
        assert!(check_package(&path, 3, 4, 3, None).is_err());
        assert!(check_package(&path, 3, 3, 4, None).is_err());
        std::fs::write(&path, b"abd").unwrap();
        assert!(check_package(&path, 3, 3, 3, expected).is_err());
        std::fs::remove_file(path).unwrap();
    }

    fn minimal_valid_pe_bytes(total_len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; total_len.max(128)];
        buf[0] = b'M';
        buf[1] = b'Z';
        // Put PE header at offset 0x40 (64)
        buf[60..64].copy_from_slice(&64u32.to_le_bytes());
        buf[64..68].copy_from_slice(b"PE\0\0");
        buf
    }

    #[test]
    fn semver_comparison_handles_stable_prereleases_v_prefix_and_invalid_tags() {
        assert_eq!(
            parse_semver("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                is_stable: true,
            })
        );
        assert_eq!(
            parse_semver("1.2.3-rc.1+abc"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3,
                is_stable: false,
            })
        );

        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(is_newer_version("1.0.0", "v1.2.0"));
        assert!(is_newer_version("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.2.0", "1.1.9"));

        // Invalid tags must never parse or falsely claim an update
        for bad in ["", "nightly", "v1.2", "1.2.3.4", "v1.a.0", "1.0.0-"] {
            assert!(parse_semver(bad).is_none(), "Expected '{bad}' to be rejected");
            assert!(!is_newer_version("0.1.0", bad));
        }
    }

    #[test]
    fn github_release_json_selects_windows_exe_and_zip_assets_accurately() {
        assert_eq!(CURRENT_VERSION, "1.3.1");
        assert_eq!(DEFAULT_GITHUB_REPO, "itsALONE/OurWallpaper");

        let json_exe = r#"{
            "tag_name": "v1.2.7",
            "name": "OurWallpaper v1.2.7",
            "body": "- Added Discover quality bar\n- Added built-in updater",
            "html_url": "https://github.com/itsALONE/OurWallpaper/releases/tag/v1.2.7",
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.2.7/SHA256SUMS.txt", "size": 512},
                {"name": "OurWallpaper-v1.2.7-win-x64.zip", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.2.7/OurWallpaper-v1.2.7-win-x64.zip", "size": 14000000},
                {"name": "ourwallpaper.exe", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.2.7/ourwallpaper.exe", "size": 15950000}
            ]
        }"#;
        match evaluate_github_release_json(json_exe, "1.2.6").unwrap() {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.version, "1.2.7");
                assert_eq!(info.asset_name, "ourwallpaper.exe");
                assert!(!info.is_zip);
                assert_eq!(info.asset_size, 15_950_000);
            }
            other => panic!("Expected UpdateAvailable, got {other:?}"),
        }

        // Same version -> UpToDate
        assert!(matches!(
            evaluate_github_release_json(json_exe, "1.2.7").unwrap(),
            UpdateCheckResult::UpToDate { .. }
        ));

        // ZIP-only Windows release -> picks .zip cleanly
        let json_zip = r#"{
            "tag_name": "v1.2.7",
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": "OurWallpaper-v1.2.7-win-x64.zip", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.2.7/OurWallpaper-v1.2.7-win-x64.zip", "size": 12000000}
            ]
        }"#;
        match evaluate_github_release_json(json_zip, "1.0.0").unwrap() {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.version, "1.2.7");
                assert!(info.is_zip);
            }
            other => panic!("Expected ZIP UpdateAvailable, got {other:?}"),
        }
    }

    #[test]
    fn relaunch_restores_the_previous_binary_only_if_no_process_started() {
        let root = std::env::temp_dir().join(format!("ow_launch_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let current = root.join("test.bin");
        let old = old_binary_path_for(&current);
        std::fs::write(&old, b"previous").unwrap();
        std::fs::write(&current, b"new").unwrap();
        let failure = || Err(std::io::Error::other("simulated launch failure"));
        let previous = file_digest(&old).unwrap();
        let update = file_digest(&current).unwrap();
        assert_ne!(update, previous);
        assert!(launch_after_swap(&current, false, &update, &previous, failure).is_err());
        assert_eq!(std::fs::read(&current).unwrap(), b"new");
        let mut calls = 0;
        let result = launch_after_swap(&current, true, &update, &previous, || {
            calls += 1;
            if calls == 1 { return failure() }
            assert_eq!(std::fs::read(&current).unwrap(), b"previous");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
        assert!(checked_image(&current, &update).is_err());
        assert!(!old.exists());
        std::fs::remove_file(current).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn pe_validation_swap_and_startup_old_cleanup_work_strictly_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ourwallpaper_updater_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bad_html = dir.join("bad.exe");
        std::fs::write(&bad_html, b"<html>404 Not Found</html>").unwrap();
        assert!(validate_windows_pe_binary(&bad_html, 16).is_err());

        let cur_exe = dir.join("ourwallpaper.exe");
        let new_exe = dir.join("ourwallpaper.update.exe");
        let mut old_pe = minimal_valid_pe_bytes(256);
        old_pe[120] = 1;
        let mut new_pe = minimal_valid_pe_bytes(256);
        new_pe[120] = 2;
        std::fs::write(&cur_exe, &old_pe).unwrap();
        std::fs::write(&new_exe, &new_pe).unwrap();

        assert!(validate_windows_pe_binary(&new_exe, 128).is_ok());

        // Safe swap renames cur -> .old and installs new -> cur
        let old_backup = swap_executable_files(&cur_exe, &new_exe).unwrap();
        assert!(old_backup.is_file());
        assert_eq!(std::fs::read(&cur_exe).unwrap()[120], 2);
        assert_eq!(std::fs::read(&old_backup).unwrap()[120], 1);

        // Startup cleanup removes leftover .old and stray .part files cleanly
        std::fs::write(dir.join("ourwallpaper.update.part"), b"partial").unwrap();
        assert!(cleanup_old_binary_next_to(&cur_exe));
        assert!(!old_backup.exists());
        assert!(!dir.join("ourwallpaper.update.part").exists());
        assert!(cur_exe.is_file());

        // Verify background staging detection, stale-version pruning, and apply-on-exit swap
        let stage_dir = dir.join("updates");
        std::fs::create_dir_all(&stage_dir).unwrap();
        let mut staged_pe = minimal_valid_pe_bytes(256);
        staged_pe[120] = 3;
        std::fs::write(stage_dir.join("ourwallpaper-staged.exe"), &staged_pe).unwrap();
        let exe = stage_dir.join("ourwallpaper-staged.exe");
        let version = stage_dir.join("staged_version.txt");
        std::fs::write(&version, "9.9.9").unwrap();
        assert!(find_pending_staged_update_in(&stage_dir, "1.0.5", 128).is_none());
        let digest = file_digest(&exe).unwrap();
        std::fs::write(&version, format!("9.9.9\n{digest}")).unwrap();
        let held = lock_staging(&stage_dir).unwrap();
        assert!(lock_staging(&stage_dir).is_err());
        drop(held);
        std::fs::write(&exe, &old_pe).unwrap();
        assert!(find_pending_staged_update_in(&stage_dir, "1.0.5", 128).is_none());
        std::fs::write(&exe, &staged_pe).unwrap();

        let pending = find_pending_staged_update_in(&stage_dir, "1.0.5", 128)
            .expect("newer valid PE staged update must be discovered");
        assert_eq!(pending.version, "9.9.9");
        let _ = swap_executable_files(&cur_exe, &pending.staged_exe).unwrap();
        assert_eq!(std::fs::read(&cur_exe).unwrap()[120], 3);

        // Stale staged version (<= current) must be pruned cleanly
        std::fs::write(stage_dir.join("ourwallpaper-staged.exe"), &staged_pe).unwrap();
        std::fs::write(stage_dir.join("staged_version.txt"), "1.0.6").unwrap();
        assert!(find_pending_staged_update_in(&stage_dir, "1.0.6", 128).is_none());
        assert!(!stage_dir.join("ourwallpaper-staged.exe").exists());

        // Orphaned staged exe without staged_version.txt & leftover .part/.tmp.exe must be cleaned
        std::fs::write(stage_dir.join("ourwallpaper-staged.exe"), &staged_pe).unwrap();
        std::fs::write(stage_dir.join("ourwallpaper-staged.1234.0.part"), b"tmp").unwrap();
        std::fs::write(stage_dir.join("ourwallpaper-staged.1234.0.tmp.exe"), b"tmp").unwrap();
        cleanup_staged_temp_artifacts_in(&stage_dir);
        assert!(!stage_dir.join("ourwallpaper-staged.1234.0.part").exists());
        assert!(!stage_dir.join("ourwallpaper-staged.1234.0.tmp.exe").exists());
        assert!(find_pending_staged_update_in(&stage_dir, "1.0.6", 128).is_none());
        assert!(!stage_dir.join("ourwallpaper-staged.exe").exists());

        // Version guard prevents re-downloading or looping when staged >= release
        assert!(staged_version_satisfies_release("1.0.7", "1.0.7"));
        assert!(staged_version_satisfies_release("1.2.0", "1.0.7"));
        assert!(!staged_version_satisfies_release("1.0.6", "1.0.7"));

        // Atomic swap & .bak/.old cleanup work in Windows paths containing spaces & non-ASCII Unicode
        let unicode_dir = dir.join("My Apps خلفية 壁紙");
        std::fs::create_dir_all(&unicode_dir).unwrap();
        let uni_exe = unicode_dir.join("ourwallpaper.exe");
        let uni_new = unicode_dir.join("ourwallpaper-staged.exe");
        let uni_bak = unicode_dir.join("ourwallpaper.exe.bak");
        std::fs::write(&uni_exe, &old_pe).unwrap();
        std::fs::write(&uni_new, &staged_pe).unwrap();
        std::fs::write(&uni_bak, b"stale_bak").unwrap();
        let uni_old = swap_executable_files(&uni_exe, &uni_new).unwrap();
        assert!(uni_old.is_file());
        assert_eq!(std::fs::read(&uni_exe).unwrap()[120], 3);
        assert!(cleanup_old_binary_next_to(&uni_exe));
        assert!(!uni_old.exists());
        assert!(!uni_bak.exists());

        // Semver prerelease tags (e.g. `v2.0.0-beta.1`) are skipped even if `prerelease: false`
        let prerelease_tag_json = r#"{
            "tag_name": "v2.0.0-beta.1",
            "name": "Beta",
            "body": "beta",
            "html_url": "https://github.com/itsALONE/OurWallpaper/releases/tag/v2.0.0-beta.1",
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": "ourwallpaper.exe", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v2.0.0-beta.1/ourwallpaper.exe", "size": 15950000}
            ]
        }"#;
        assert!(matches!(
            evaluate_github_release_json(prerelease_tag_json, "1.0.8").unwrap(),
            UpdateCheckResult::UpToDate { .. }
        ));

        // Temp artifact cleanup keeps files owned by a currently-alive PID while removing dead PIDs
        let live_part = stage_dir.join(format!("ourwallpaper-staged.{}.0.part", std::process::id()));
        let dead_part = stage_dir.join("ourwallpaper-staged.999999.0.part");
        std::fs::write(&live_part, b"in_flight").unwrap();
        std::fs::write(&dead_part, b"orphan").unwrap();
        cleanup_staged_temp_artifacts_in(&stage_dir);
        assert!(live_part.is_file(), "Live PID staging file must not be deleted");
        assert!(!dead_part.exists(), "Dead PID staging file must be cleaned up");

        // Orphaned PID-scoped update files next to the exe are removed only for dead PIDs;
        // live PIDs and `.bak` rollback backups remain untouched.
        let exe_dir = dir.join("exe_cleanup_pid_test");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let test_exe = exe_dir.join("ourwallpaper.exe");
        std::fs::write(&test_exe, &staged_pe).unwrap();
        let dead_upd_part = exe_dir.join("ourwallpaper.update.999999.0.part");
        let dead_upd_exe = exe_dir.join("ourwallpaper.update.999999.1.exe");
        let live_upd_part = exe_dir.join(format!("ourwallpaper.update.{}.0.part", std::process::id()));
        let live_upd_exe = exe_dir.join(format!("ourwallpaper.update.{}.1.exe", std::process::id()));
        let rollback_bak = exe_dir.join("ourwallpaper.exe.v1.2.13.bak");
        let pid_bak = exe_dir.join("ourwallpaper.update.999999.2.bak");
        for p in [&dead_upd_part, &dead_upd_exe, &live_upd_part, &live_upd_exe, &rollback_bak, &pid_bak] {
            std::fs::write(p, b"data").unwrap();
        }
        cleanup_old_binary_next_to(&test_exe);
        assert!(!dead_upd_part.exists(), "Dead PID update .part must be removed");
        assert!(!dead_upd_exe.exists(), "Dead PID update .exe must be removed");
        assert!(live_upd_part.is_file(), "Live PID update .part must be preserved");
        assert!(live_upd_exe.is_file(), "Live PID update .exe must be preserved");
        assert!(rollback_bak.is_file(), "Named rollback .bak must be preserved");
        assert!(pid_bak.is_file(), "Update .bak must be preserved");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn elevated_staged_digest_verification_and_release_repo_gating_enforce_hardening() {
        let _ = is_process_elevated();
        let good_digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let live_json = format!(
            r#"{{
                "tag_name": "v1.3.2",
                "draft": false,
                "prerelease": false,
                "html_url": "https://github.com/itsALONE/OurWallpaper/releases/tag/v1.3.2",
                "assets": [
                    {{
                        "name": "ourwallpaper.exe",
                        "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.3.2/ourwallpaper.exe",
                        "digest": "{good_digest}",
                        "size": 18600000
                    }}
                ]
            }}"#
        );
        assert!(verify_release_json_matches_staged_digest(&live_json, "1.3.2", good_digest).is_ok());
        assert!(
            verify_release_json_matches_staged_digest(
                &live_json,
                "1.3.2",
                "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            )
            .is_err()
        );
        assert!(verify_release_json_matches_staged_digest(&live_json, "1.3.1", good_digest).is_err());

        // Foreign repo download URL must be rejected even if SHA-256 matches.
        let foreign_json = live_json.replace("itsALONE/OurWallpaper", "attacker/OurWallpaper");
        assert!(verify_release_json_matches_staged_digest(&foreign_json, "1.3.2", good_digest).is_err());

        // Verify non-test release builds gate OURWALLPAPER_UPDATE_REPO strictly behind #[cfg(test)].
        let src = include_str!("updater.rs");
        let slug_fn = src
            .split_once("pub fn github_repo_slug()")
            .expect("github_repo_slug present")
            .1
            .split_once("pub(crate) fn is_process_elevated()")
            .expect("is_process_elevated follows")
            .0;
        assert!(
            slug_fn.contains("#[cfg(test)]\n    if let Ok(custom) = std::env::var(\"OURWALLPAPER_UPDATE_REPO\")")
                || slug_fn.contains("#[cfg(test)]\r\n    if let Ok(custom) = std::env::var(\"OURWALLPAPER_UPDATE_REPO\")"),
            "OURWALLPAPER_UPDATE_REPO must be strictly gated behind #[cfg(test)]"
        );
    }
}
