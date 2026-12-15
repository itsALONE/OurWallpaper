use crate::ipc::{IpcRequest, IpcResponse, send_request};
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
pub fn github_repo_slug() -> String {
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_notes: String,
    pub asset_name: String,
    pub download_url: String,
    pub asset_size: u64,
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
pub enum UpdateInstallEvent {
    Progress { fraction: f32, message: String },
    Installing,
    Staged(StagedUpdate),
    ReadyToRelaunch,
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

    let is_zip = asset.name.to_ascii_lowercase().ends_with(".zip");
    Ok(UpdateCheckResult::UpdateAvailable(ReleaseInfo {
        version: parsed_latest.to_string(),
        tag_name: release.tag_name,
        release_notes: notes,
        asset_name: asset.name,
        download_url: asset.browser_download_url,
        asset_size: asset.size,
        is_zip,
        html_url: release.html_url,
    }))
}

fn build_updater_agent(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .build()
        .into()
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
        .body_mut()
        .read_to_string()
        .context("Connection interrupted while checking for updates")?;
    evaluate_github_release_json(&body, CURRENT_VERSION)
}

/// Validate that `path` is a non-empty, genuine Windows PE executable (`MZ` DOS header + `PE\0\0` signature).
pub fn validate_windows_pe_binary(path: &Path, min_bytes: u64) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("Staged update binary missing: {}", path.display()))?;
    if !meta.is_file() || meta.len() < min_bytes.max(64) {
        bail!(
            "Downloaded update binary is incomplete ({} bytes)",
            meta.len()
        );
    }

    let mut f = std::fs::File::open(path)?;
    let mut dos_hdr = [0u8; 64];
    f.read_exact(&mut dos_hdr)
        .context("Failed to read DOS header from downloaded binary")?;
    if &dos_hdr[0..2] != b"MZ" {
        bail!("Downloaded file is not a valid Windows executable (missing MZ header)");
    }

    let pe_offset = u32::from_le_bytes([dos_hdr[60], dos_hdr[61], dos_hdr[62], dos_hdr[63]]) as u64;
    if pe_offset < 64 || pe_offset + 4 > meta.len() {
        bail!("Downloaded executable has an invalid PE header offset");
    }
    f.seek(SeekFrom::Start(pe_offset))?;
    let mut pe_sig = [0u8; 4];
    f.read_exact(&mut pe_sig)?;
    if &pe_sig != b"PE\0\0" {
        bail!("Downloaded file is not a valid Windows PE executable (missing PE signature)");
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
    let mut out = std::fs::File::create(out_exe)?;
    let written = std::io::copy(&mut entry.take(MAX_UPDATE_ARCHIVE_BYTES + 1), &mut out)?;
    if written > MAX_UPDATE_ARCHIVE_BYTES {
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
        // Fallback copy+remove in case staged file lives on another volume; roll back on error.
        let copy_ok = std::fs::copy(staged_new_exe, current_exe)
            .map(|_| {
                let _ = std::fs::remove_file(staged_new_exe);
            })
            .is_ok();
        if !copy_ok {
            let _ = std::fs::rename(&old_exe, current_exe);
            return Err(err).with_context(|| {
                format!(
                    "Failed to install new executable into {}",
                    current_exe.display()
                )
            });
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
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Directory where hands-free background updates are staged before applying on restart/exit.
pub fn staged_updates_dir() -> PathBuf {
    crate::config::app_data_dir().join("updates")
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

/// Inspect `dir` for a valid, PE-verified staged executable newer than `current_version`.
/// Cleans up stale, orphaned, or corrupt staged artifacts automatically.
pub fn find_pending_staged_update_in(
    dir: &Path,
    current_version: &str,
    min_bytes: u64,
) -> Option<StagedUpdate> {
    let (exe_path, ver_path) = staged_paths_in(dir);
    let Ok(raw_ver) = std::fs::read_to_string(&ver_path) else {
        if exe_path.is_file() {
            let _ = std::fs::remove_file(&exe_path);
        }
        return None;
    };
    let version = raw_ver.trim().to_string();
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
    Some(StagedUpdate {
        version,
        staged_exe: exe_path,
    })
}

/// Check `%APPDATA%\OurWallpaper\updates` for a valid, PE-verified staged update ready to apply.
pub fn find_pending_staged_update() -> Option<StagedUpdate> {
    find_pending_staged_update_in(&staged_updates_dir(), CURRENT_VERSION, MIN_RELEASE_EXE_BYTES)
}

/// Download and PE-verify `release` into `%APPDATA%\OurWallpaper\updates\ourwallpaper-staged.exe`
/// without disrupting the running app. Returns immediately if an equal or newer version is already staged.
pub fn download_and_stage_update<F>(release: &ReleaseInfo, mut on_event: F) -> Result<StagedUpdate>
where
    F: FnMut(UpdateInstallEvent),
{
    if !release.download_url.starts_with("https://") {
        bail!("Refusing non-HTTPS update URL");
    }

    let dir = staged_updates_dir();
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
    let mut file = std::fs::File::create(&part_path)
        .with_context(|| format!("Failed to create {}", part_path.display()))?;
    let mut buf = [0u8; 32 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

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
        if last_emit.elapsed() >= Duration::from_millis(80) {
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
            last_emit = Instant::now();
        }
    }
    file.flush()?;
    drop(file);

    if release.is_zip {
        extract_exe_from_zip(&part_path, &tmp_exe)?;
        let _ = std::fs::remove_file(&part_path);
    } else {
        std::fs::rename(&part_path, &tmp_exe)
            .context("Failed to stage downloaded update executable")?;
    }

    validate_windows_pe_binary(&tmp_exe, MIN_RELEASE_EXE_BYTES)?;

    // Atomically promote verified temp binary -> `ourwallpaper-staged.exe` only after full PE check
    // so an interrupted download or concurrent daemon/UI check never corrupts an already-staged update.
    if staged_exe.exists() {
        let _ = std::fs::remove_file(&staged_exe);
    }
    if std::fs::rename(&tmp_exe, &staged_exe).is_err() {
        std::fs::copy(&tmp_exe, &staged_exe)
            .context("Failed to finalize staged update executable")?;
        let _ = std::fs::remove_file(&tmp_exe);
    }

    std::fs::write(&ver_path, &release.version)?;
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

/// Apply an already-staged update binary cleanly (either immediately with relaunch or silently on exit).
pub fn apply_staged_update(staged: &StagedUpdate, relaunch: bool, reopen_ui: bool) -> Result<()> {
    let current_exe = std::env::current_exe().context("Could not locate running executable")?;
    if !staged.staged_exe.is_file() {
        bail!("Staged update binary is no longer present");
    }
    validate_windows_pe_binary(&staged.staged_exe, MIN_RELEASE_EXE_BYTES)?;

    let exe_dir = current_exe
        .parent()
        .context("Executable has no parent directory")?;
    let probe = exe_dir.join(format!(".ourwallpaper_upd_{}.tmp", std::process::id()));
    if std::fs::write(&probe, b"ok").is_err() {
        bail!(
            "Cannot write to {} — move OurWallpaper to a user-writable folder or run as Administrator to apply the update.",
            exe_dir.display()
        );
    }
    let _ = std::fs::remove_file(&probe);

    swap_executable_files(&current_exe, &staged.staged_exe)?;
    if let Some(dir) = staged.staged_exe.parent() {
        let _ = std::fs::remove_file(dir.join("staged_version.txt"));
    }

    if relaunch {
        let daemon_was_running = matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok));
        if daemon_was_running {
            let _ = send_request(IpcRequest::Shutdown);
            let deadline = Instant::now() + Duration::from_millis(1600);
            while Instant::now() < deadline {
                if send_request(IpcRequest::Ping).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            let _ = Command::new(&current_exe)
                .arg("--daemon")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            std::thread::sleep(Duration::from_millis(250));
        }
        if reopen_ui {
            Command::new(&current_exe)
                .arg("--ui")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Updated binary installed, but failed to relaunch Control Panel")?;
        }
    }
    log::info!(
        "Applied staged OurWallpaper update v{} (relaunch={relaunch})",
        staged.version
    );
    Ok(())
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
    if !release.download_url.starts_with("https://") {
        bail!("Refusing non-HTTPS update URL");
    }

    let current_exe = std::env::current_exe().context("Could not locate running executable")?;
    let exe_dir = current_exe
        .parent()
        .context("Executable has no parent directory")?;
    // Verify directory is writable before downloading (e.g. Program Files without elevation).
    let probe = exe_dir.join(format!(".ourwallpaper_upd_{}.tmp", std::process::id()));
    if std::fs::write(&probe, b"ok").is_err() {
        bail!(
            "Cannot write to {} — move OurWallpaper to a user-writable folder or run as Administrator to auto-update.",
            exe_dir.display()
        );
    }
    let _ = std::fs::remove_file(&probe);

    let part_path = exe_dir.join("ourwallpaper.update.part");
    let staged_exe = exe_dir.join("ourwallpaper.update.exe");
    let _ = std::fs::remove_file(&part_path);
    let _ = std::fs::remove_file(&staged_exe);

    let ua = format!("OurWallpaper/{CURRENT_VERSION}");
    let agent = build_updater_agent(120);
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
    let mut file = std::fs::File::create(&part_path)
        .with_context(|| format!("Failed to create {}", part_path.display()))?;
    let mut buf = [0u8; 32 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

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
        if last_emit.elapsed() >= Duration::from_millis(80) {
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
            last_emit = Instant::now();
        }
    }
    file.flush()?;
    drop(file);

    on_event(UpdateInstallEvent::Installing);

    if release.is_zip {
        if let Err(err) = extract_exe_from_zip(&part_path, &staged_exe) {
            let _ = std::fs::remove_file(&part_path);
            let _ = std::fs::remove_file(&staged_exe);
            return Err(err);
        }
        let _ = std::fs::remove_file(&part_path);
    } else {
        std::fs::rename(&part_path, &staged_exe).with_context(|| {
            let _ = std::fs::remove_file(&part_path);
            "Failed to stage downloaded update executable"
        })?;
    }

    if let Err(err) = validate_windows_pe_binary(&staged_exe, MIN_RELEASE_EXE_BYTES) {
        let _ = std::fs::remove_file(&staged_exe);
        return Err(err);
    }

    // Safely replace the running executable (`ourwallpaper.exe` -> `ourwallpaper.exe.old`).
    swap_executable_files(&current_exe, &staged_exe)?;

    // Gracefully shut down any running daemon so the newly launched binary starts cleanly.
    let daemon_was_running = matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok));
    if daemon_was_running {
        let _ = send_request(IpcRequest::Shutdown);
        let deadline = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < deadline {
            if send_request(IpcRequest::Ping).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }

    // Launch the updated daemon + Control Panel UI cleanly.
    if daemon_was_running {
        let _ = Command::new(&current_exe)
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        std::thread::sleep(Duration::from_millis(250));
    }
    if reopen_ui {
        Command::new(&current_exe)
            .arg("--ui")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("Updated binary installed, but failed to relaunch Control Panel")?;
    }

    on_event(UpdateInstallEvent::ReadyToRelaunch);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(CURRENT_VERSION, "1.0.6");
        assert_eq!(DEFAULT_GITHUB_REPO, "itsALONE/OurWallpaper");

        let json_exe = r#"{
            "tag_name": "v1.1.0",
            "name": "OurWallpaper v1.1.0",
            "body": "- Added Discover quality bar\n- Added built-in updater",
            "html_url": "https://github.com/itsALONE/OurWallpaper/releases/tag/v1.1.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.1.0/SHA256SUMS.txt", "size": 512},
                {"name": "OurWallpaper-v1.1.0-win-x64.zip", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.1.0/OurWallpaper-v1.1.0-win-x64.zip", "size": 14000000},
                {"name": "ourwallpaper.exe", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.1.0/ourwallpaper.exe", "size": 15950000}
            ]
        }"#;
        match evaluate_github_release_json(json_exe, "1.0.0").unwrap() {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.version, "1.1.0");
                assert_eq!(info.asset_name, "ourwallpaper.exe");
                assert!(!info.is_zip);
                assert_eq!(info.asset_size, 15_950_000);
            }
            other => panic!("Expected UpdateAvailable, got {other:?}"),
        }

        // Same version -> UpToDate
        assert!(matches!(
            evaluate_github_release_json(json_exe, "1.1.0").unwrap(),
            UpdateCheckResult::UpToDate { .. }
        ));

        // ZIP-only Windows release -> picks .zip cleanly
        let json_zip = r#"{
            "tag_name": "v1.2.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": "OurWallpaper-v1.2.0-win-x64.zip", "browser_download_url": "https://github.com/itsALONE/OurWallpaper/releases/download/v1.2.0/OurWallpaper-v1.2.0-win-x64.zip", "size": 12000000}
            ]
        }"#;
        match evaluate_github_release_json(json_zip, "1.0.0").unwrap() {
            UpdateCheckResult::UpdateAvailable(info) => {
                assert_eq!(info.version, "1.2.0");
                assert!(info.is_zip);
            }
            other => panic!("Expected ZIP UpdateAvailable, got {other:?}"),
        }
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
        std::fs::write(stage_dir.join("staged_version.txt"), "9.9.9").unwrap();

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
        assert!(staged_version_satisfies_release("1.1.0", "1.0.7"));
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
