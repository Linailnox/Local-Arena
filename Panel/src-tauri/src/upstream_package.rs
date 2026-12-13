//! Upstream `CS2BotImprover.zip` package management (plan §6.1–§6.4).
//!
//! The LA package only ships its own content; everything owned by the upstream
//! release is downloaded here, cached under `updates/upstream/<tag>/`, and
//! merged with the LA payload into `updates/merged/<tag>/` before any install.

use crate::{
    AppError, Result, app_storage, atomic_fs, installer, logging, online_update, update_core,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};

pub const RELEASES_LATEST: &str =
    "https://api.github.com/repos/ed0ard/CS2-Bot-Improver/releases/latest";
pub const LATEST_DOWNLOAD_FALLBACK: &str =
    "https://github.com/ed0ard/CS2-Bot-Improver/releases/latest/download/CS2BotImprover.zip";
pub const ASSET_NAME: &str = "CS2BotImprover.zip";
/// Upstream zip is ~73 MB today; 400 MB leaves headroom for growth (§6.1).
pub const MAX_ARCHIVE_BYTES: u64 = 400 * 1024 * 1024;

const RELEASE_INFO_CACHE_SECONDS: u64 = 6 * 60 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const RELEASE_BODY_LIMIT: u64 = 1024 * 1024;
const PROGRESS_EVENT: &str = "upstream://progress";
const MERGE_STATE_FILE: &str = "merge-state.json";
const SOURCE_FILE: &str = "source.json";
const INSTALLED_STATE_FILE: &str = "upstream-install.json";

/// Standalone upstream component staging lives under
/// `<updates>/upstream-only/<tag>/`, deliberately separate from `merged/`.
const UPSTREAM_ONLY_DIR: &str = "upstream-only";
const UPSTREAM_ONLY_STATE_FILE: &str = "upstream-only-state.json";
const UPSTREAM_UNAVAILABLE: &str =
    "The upstream component has not been downloaded yet. Open Settings → Installation, download the upstream component, then try again.";

/// Paths owned by the LA plugin bundle. `scripts/package.ps1` marks exactly
/// these three plugin directories plus these two cfg overlays as `plus`; every
/// other path in the upstream zip (including upstream `cfg/my_bot_*` such as
/// `cfg/my_bot_rush_config.cfg`) is upstream-owned and must be staged.
const LA_PLUGIN_PREFIXES: [&str; 3] = [
    "addons/counterstrikesharp/plugins/PlusMatchCoordinator/",
    "addons/counterstrikesharp/plugins/TeamLineupInjector/",
    "addons/counterstrikesharp/plugins/OfflineMatchTelemetry/",
];
const LA_CFG_OVERLAYS: [&str; 2] = [
    "cfg/my_bot_ffa_config.cfg",
    "cfg/my_bot_normal_config.cfg",
];
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
const DOWNLOAD_BUFFER: usize = 128 * 1024;

static MERGE_MUTEX: Mutex<()> = Mutex::new(());
static UPSTREAM_ONLY_MUTEX: Mutex<()> = Mutex::new(());
static RELEASE_INFO: OnceLock<Mutex<Option<CachedReleaseInfo>>> = OnceLock::new();
/// (path, length, mtime) → digest, so the polling path does not re-read the cached zip.
static ZIP_SHA_CACHE: OnceLock<Mutex<Option<((PathBuf, u64, Option<std::time::SystemTime>), String)>>> =
    OnceLock::new();

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamRelease {
    pub tag: String,
    pub asset_url: String,
    /// Size of the published archive in bytes; 0 when the release API did not
    /// report one (redirect fallback) or the archive is a local import.
    pub size: u64,
    /// `"sha256:…"` from the GitHub API; `None` on the redirect fallback and
    /// manual imports (decision #5).
    pub digest: Option<String>,
    pub from_api: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpstreamReleaseInfo {
    pub release: UpstreamRelease,
    pub cached: bool,
    pub checked_at: Option<u64>,
    /// `true` when the installed upstream tag is older than the resolved
    /// release; `false` when it is equal/newer or nothing is installed.
    pub update_available: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamCacheEntry {
    pub tag: String,
    pub size: u64,
    pub modified_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamCacheInfo {
    pub entries: Vec<UpstreamCacheEntry>,
    pub total_bytes: u64,
}

/// Mirrors `state/upstream-install.json` (§6.4), written after a successful
/// `installer::install` from a merged payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpstreamInstalledState {
    pub schema_version: u8,
    pub upstream_tag: String,
    pub upstream_source: String,
    pub upstream_installed_at: u64,
    pub la_version: String,
    pub la_installed_at: u64,
    pub target: String,
    pub upstream_panel_exe: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpstreamProgress {
    pub tag: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub stage: String,
}

pub struct MergeInput {
    pub upstream_zip: PathBuf,
    pub la_payload: PathBuf,
    pub staging_root: PathBuf,
}

/// Diagnostic record of merge decisions, used by the unit tests and logs.
#[derive(Debug)]
pub struct MergeOutcome {
    pub root: PathBuf,
    /// `(top-level entry, level)` skipped by the manifest whitelist walk.
    pub skipped: Vec<(String, String)>,
}

pub struct CachedUpstream {
    pub release: UpstreamRelease,
    pub zip: PathBuf,
}

#[derive(Clone)]
struct CachedReleaseInfo {
    release: UpstreamRelease,
    checked_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MergeMarker {
    schema_version: u8,
    la_manifest_mtime_unix: u64,
    la_manifest_sha256: String,
    upstream_zip_size: u64,
    upstream_zip_mtime_unix: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourceRecord {
    schema_version: u8,
    source: String,
    saved_at: u64,
}

/// Freshness of a standalone upstream staging tree, keyed by the cached zip's
/// sha256 (not by mtime/size, which can change without a content change).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UpstreamOnlyState {
    schema_version: u8,
    tag: String,
    upstream_zip_sha256: String,
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn modified_unix(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn merge_log(level: &str, event: &str, detail: &str) {
    #[cfg(not(test))]
    if let Ok(root) = app_storage::root() {
        logging::append(&root, level, event, detail);
    }
    #[cfg(test)]
    {
        let _ = (level, event, detail);
    }
}

pub fn upstream_root() -> Result<PathBuf> {
    // Create eagerly like update_root: on a machine that never downloaded, a
    // bare read_dir below would surface ENOENT as a fake E1401 install error
    // instead of the "download it first" gate.
    let root = online_update::update_root()?.join("upstream");
    fs::create_dir_all(&root).map_err(AppError::transaction_io)?;
    Ok(root)
}

fn validate_tag(tag: &str) -> Result<()> {
    let valid = !tag.is_empty()
        && tag.len() <= 64
        && tag != "."
        && tag != ".."
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(AppError::invalid(format!("Invalid upstream tag: {tag}")))
    }
}

pub fn cache_zip_path(tag: &str) -> Result<PathBuf> {
    validate_tag(tag)?;
    Ok(upstream_root()?.join(tag).join(ASSET_NAME))
}

pub fn merged_root(tag: &str) -> Result<PathBuf> {
    validate_tag(tag)?;
    Ok(online_update::update_root()?.join("merged").join(tag))
}

/// Canonical prefix of all merged staging roots, used to keep an active-payload
/// pointer from ever pointing a merge at its own output.
pub fn merged_root_prefix() -> Option<PathBuf> {
    fs::canonicalize(online_update::update_root().ok()?.join("merged")).ok()
}

fn write_source_record(directory: &Path, source: &str) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&SourceRecord {
        schema_version: 1,
        source: source.into(),
        saved_at: unix_time(),
    })
    .map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&directory.join(SOURCE_FILE), &bytes)
        .map_err(AppError::transaction_io)
}

fn read_source(tag: &str) -> Option<String> {
    let record: SourceRecord = serde_json::from_slice(
        &fs::read(upstream_root().ok()?.join(tag).join(SOURCE_FILE)).ok()?,
    )
    .ok()?;
    (record.schema_version == 1).then_some(record.source)
}

fn cache_entries() -> Result<Vec<UpstreamCacheEntry>> {
    let root = upstream_root()?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&root)
        .map_err(AppError::transaction_io)?
        .flatten()
    {
        let zip = entry.path().join(ASSET_NAME);
        let Ok(metadata) = fs::metadata(&zip) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        entries.push(UpstreamCacheEntry {
            tag: entry.file_name().to_string_lossy().into_owned(),
            size: metadata.len(),
            modified_at: modified_unix(&zip),
        });
    }
    entries.sort_by(|left, right| right.modified_at.cmp(&left.modified_at));
    Ok(entries)
}

pub fn cache_info() -> Result<UpstreamCacheInfo> {
    let entries = cache_entries()?;
    let total_bytes = entries.iter().map(|entry| entry.size).sum();
    Ok(UpstreamCacheInfo {
        entries,
        total_bytes,
    })
}

fn directory_size(path: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(metadata) = fs::metadata(&path) {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

/// Removes cached upstream zips (and their derived merged staging trees) and
/// returns the number of bytes freed.
pub fn cache_clear(tag: Option<String>) -> Result<usize> {
    let upstream = upstream_root()?;
    let merged = online_update::update_root()?.join("merged");
    let targets: Vec<PathBuf> = match &tag {
        Some(tag) => {
            validate_tag(tag)?;
            vec![upstream.join(tag), merged.join(tag)]
        }
        None => {
            let mut targets = Vec::new();
            for directory in [&upstream, &merged] {
                if let Ok(entries) = fs::read_dir(directory) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            targets.push(path);
                        }
                    }
                }
            }
            targets
        }
    };
    let mut freed = 0_u64;
    for target in targets {
        if !target.exists() {
            continue;
        }
        freed = freed.saturating_add(directory_size(&target));
        if fs::remove_dir_all(&target).is_err() {
            return Err(AppError::transaction_io(std::io::Error::other(format!(
                "Cannot remove the upstream cache directory ({})",
                target.display()
            ))));
        }
    }
    Ok(freed as usize)
}

/// Picks the cached upstream zip a merge should use: the installed tag recorded
/// in §6.4 state when it is still cached, otherwise the newest cache entry.
pub fn select_cached_upstream() -> Result<Option<(String, PathBuf)>> {
    let entries = cache_entries()?;
    if entries.is_empty() {
        return Ok(None);
    }
    if let Ok(Some(state)) = read_installed_state() {
        if validate_tag(&state.upstream_tag).is_ok()
            && entries.iter().any(|entry| entry.tag == state.upstream_tag)
        {
            let tag = state.upstream_tag.clone();
            return Ok(Some((tag.clone(), cache_zip_path(&tag)?)));
        }
    }
    let newest = entries[0].tag.clone();
    Ok(Some((newest.clone(), cache_zip_path(&newest)?)))
}

pub fn resolve_latest() -> Result<UpstreamRelease> {
    let client = online_update::client(REQUEST_TIMEOUT)?;
    let mut response = client
        .get(RELEASES_LATEST)
        .send()
        .map_err(|error| {
            AppError::update(format!("Cannot contact the GitHub release API: {error}"))
        })?;
    update_core::validate_https_github_url(response.url().as_str()).map_err(AppError::update)?;
    let mut body = Vec::new();
    response
        .by_ref()
        .take(RELEASE_BODY_LIMIT + 1)
        .read_to_end(&mut body)
        .map_err(|error| {
            AppError::update(format!("Cannot read the GitHub release response: {error}"))
        })?;
    if body.len() as u64 > RELEASE_BODY_LIMIT {
        return Err(AppError::update(
            "The GitHub release response exceeded the size limit",
        ));
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    release_from_status(response.status(), &body)
}

/// Maps an HTTP status + body onto a release; 403/429 (anonymous rate limit,
/// 60/h/IP) fall back to the `latest/download` redirect without a digest.
pub(crate) fn release_from_status(
    status: reqwest::StatusCode,
    body: &str,
) -> Result<UpstreamRelease> {
    if status.as_u16() == 403 || status.as_u16() == 429 {
        return Ok(fallback_release());
    }
    if !status.is_success() {
        return Err(AppError::update(format!(
            "GitHub release request failed with HTTP {status}"
        )));
    }
    parse_release_document(body)
}

fn fallback_release() -> UpstreamRelease {
    UpstreamRelease {
        tag: "latest".into(),
        asset_url: LATEST_DOWNLOAD_FALLBACK.into(),
        size: 0,
        digest: None,
        from_api: false,
    }
}

pub(crate) fn parse_release_document(body: &str) -> Result<UpstreamRelease> {
    #[derive(Deserialize)]
    struct ApiAsset {
        name: String,
        browser_download_url: String,
        #[serde(default)]
        size: u64,
        #[serde(default)]
        digest: Option<String>,
    }
    #[derive(Deserialize)]
    struct ApiRelease {
        tag_name: String,
        #[serde(default)]
        assets: Vec<ApiAsset>,
    }
    let document: ApiRelease = serde_json::from_str(body)
        .map_err(|error| AppError::update(format!("Invalid GitHub release document: {error}")))?;
    if document.tag_name.trim().is_empty() {
        return Err(AppError::update(
            "The GitHub release document has no tag name",
        ));
    }
    let asset = document
        .assets
        .iter()
        .find(|asset| asset.name == ASSET_NAME)
        .ok_or_else(|| {
            AppError::update(format!(
                "The upstream release {tag} has no {ASSET_NAME} asset",
                tag = document.tag_name
            ))
        })?;
    update_core::validate_https_github_url(&asset.browser_download_url)
        .map_err(AppError::update)?;
    let digest = asset
        .digest
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(digest) = &digest {
        digest_hex(digest)?;
    }
    Ok(UpstreamRelease {
        tag: document.tag_name,
        asset_url: asset.browser_download_url.clone(),
        size: asset.size,
        digest,
        from_api: true,
    })
}

pub fn release_info(force: bool) -> Result<UpstreamReleaseInfo> {
    let cell = RELEASE_INFO.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .map_err(|_| AppError::update("Upstream state lock is poisoned"))?;
    if !force {
        if let Some(cached) = guard.as_ref() {
            if unix_time().saturating_sub(cached.checked_at) < RELEASE_INFO_CACHE_SECONDS {
                let cached = cached.clone();
                drop(guard);
                return info_from(cached.release, Some(cached.checked_at));
            }
        }
    }
    let release = resolve_latest()?;
    let checked_at = unix_time();
    *guard = Some(CachedReleaseInfo {
        release: release.clone(),
        checked_at,
    });
    drop(guard);
    info_from(release, Some(checked_at))
}

fn info_from(release: UpstreamRelease, checked_at: Option<u64>) -> Result<UpstreamReleaseInfo> {
    let cached = cache_zip_path(&release.tag)
        .map(|path| zip_is_cached(&path))
        .unwrap_or(false);
    let update_available = read_installed_state()
        .ok()
        .flatten()
        .is_some_and(|state| match (
            update_core::DisplayVersion::parse(&state.upstream_tag),
            update_core::DisplayVersion::parse(&release.tag),
        ) {
            (Ok(installed), Ok(latest)) => latest > installed,
            _ => state.upstream_tag != release.tag,
        });
    Ok(UpstreamReleaseInfo {
        release,
        cached,
        checked_at,
        update_available,
    })
}

fn zip_is_cached(zip: &Path) -> bool {
    fs::metadata(zip)
        .map(|metadata| metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_ARCHIVE_BYTES)
        .unwrap_or(false)
}

fn emit_progress(
    app: Option<&AppHandle>,
    tag: &str,
    downloaded_bytes: u64,
    total_bytes: u64,
    speed_bps: u64,
    stage: &str,
) {
    let Some(app) = app else {
        return;
    };
    let _ = app.emit(
        PROGRESS_EVENT,
        UpstreamProgress {
            tag: tag.into(),
            downloaded_bytes,
            total_bytes,
            speed_bps,
            stage: stage.into(),
        },
    );
}

fn digest_hex(digest: &str) -> Result<&str> {
    let value = digest.trim();
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    update_core::validate_sha256(hex).map_err(AppError::update)?;
    Ok(hex)
}

pub(crate) fn verify_download_digest(path: &Path, digest: &str) -> Result<()> {
    let hex = digest_hex(digest)?;
    let actual = update_core::sha256_file(path).map_err(AppError::transaction_io)?;
    if !actual.eq_ignore_ascii_case(hex) {
        return Err(AppError::payload(
            "Upstream package digest mismatch: the downloaded file does not match the GitHub release digest",
        ));
    }
    Ok(())
}

/// Size check + optional digest verification, then the atomic move into place.
/// A digest mismatch deletes the temporary `.part` file so a retry can recover.
pub(crate) fn finalize_download(
    app: Option<&AppHandle>,
    part: &Path,
    destination: &Path,
    tag: &str,
    digest: Option<&str>,
) -> Result<()> {
    let size = fs::metadata(part)
        .map_err(|error| AppError::transaction_io(error))?
        .len();
    emit_progress(app, tag, size, size, 0, "verifying");
    if size == 0 || size > MAX_ARCHIVE_BYTES {
        let _ = fs::remove_file(part);
        return Err(AppError::payload(
            "The upstream package size is outside the allowed range",
        ));
    }
    if let Some(digest) = digest {
        if let Err(error) = verify_download_digest(part, digest) {
            let _ = fs::remove_file(part);
            return Err(error);
        }
    }
    atomic_fs::replace(part, destination).map_err(AppError::transaction_io)?;
    emit_progress(app, tag, size, size, 0, "done");
    Ok(())
}

fn release_digest_for(tag: &str) -> Option<String> {
    release_info(false)
        .ok()
        .filter(|info| info.release.tag == tag)
        .and_then(|info| info.release.digest)
}

/// Downloads the latest release into the cache (§6.1.2). `tag` must be the
/// latest tag (or `"latest"`); `url` is the asset or fallback URL.
/// Config `downloader` values; anything else (or missing) falls back to builtin.
pub const DOWNLOADER_BUILTIN: &str = "builtin";
pub const DOWNLOADER_ARIA2: &str = "aria2";

pub(crate) fn effective_downloader(configured: Option<&str>) -> &'static str {
    if configured == Some(DOWNLOADER_ARIA2) {
        DOWNLOADER_ARIA2
    } else {
        DOWNLOADER_BUILTIN
    }
}

fn find_aria2c() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        for name in ["aria2c", "aria2c.exe"] {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn aria2c_available() -> bool {
    find_aria2c().is_some()
}

/// Arguments for an aria2c fetch into `<dir>/<part_name>`. Performance knobs
/// (connections, splits, retries, allocation) deliberately stay unset so the
/// user's global aria2.conf ($XDG_CONFIG_HOME/aria2/aria2.conf) wins; only the
/// flags the download pipeline itself depends on are pinned here.
fn aria2c_arguments(url: &str, dir: &Path, part_name: &str) -> Vec<String> {
    vec![
        "--auto-file-renaming=false".into(),
        "--allow-overwrite=true".into(),
        "--summary-interval=1".into(),
        format!("--dir={}", dir.display()),
        format!("--out={part_name}"),
        url.into(),
    ]
}

fn parse_aria2_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let (value, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic())?);
    let value: f64 = value.parse().ok()?;
    let multiplier = match unit {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * multiplier) as u64)
}

/// Parse an aria2c summary line such as
/// `[#8c1fa0 10MiB/73MiB(14%) CN:8 DL:2.3MiB ETA:27s]` into
/// `(downloaded_bytes, total_bytes, speed_bps)`. Returns None for every other
/// line shape (banner, completion notice, garbage).
fn parse_aria2_summary(line: &str) -> Option<(u64, u64, u64)> {
    let line = line.trim();
    let body = line.strip_prefix('[')?.strip_suffix(']')?;
    let mut downloaded = None;
    let mut total = None;
    let mut speed = 0_u64;
    for token in body.split_whitespace() {
        if let Some((done_text, rest)) = token.split_once('/') {
            if let Some((total_text, _paren)) = rest.split_once('(') {
                downloaded = parse_aria2_size(done_text);
                total = parse_aria2_size(total_text);
            }
        } else if let Some(value) = token.strip_prefix("DL:") {
            speed = parse_aria2_size(value).unwrap_or(0);
        }
    }
    Some((downloaded?, total?, speed))
}

fn download_with_aria2(
    app: &AppHandle,
    tag: &str,
    url: &str,
    directory: &Path,
    part: &Path,
    destination: &Path,
    digest: Option<&str>,
) -> Result<()> {
    let Some(binary) = find_aria2c() else {
        return Err(AppError::update(
            "aria2c was selected as the downloader but is not on PATH",
        ));
    };
    // aria2c resume needs its .aria2 control file; without it a fresh
    // multi-connection fetch is the correct behavior.
    let _ = fs::remove_file(part);
    let part_name = part
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::update("Invalid download file name"))?;
    let mut child: Child = Command::new(&binary)
        .args(aria2c_arguments(url, directory, part_name))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| AppError::update(format!("Cannot start aria2c: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::update("aria2c stdout is unavailable"))?;
    use std::io::{BufRead, BufReader};
    for line in BufReader::new(stdout).lines() {
        if online_update::cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(part);
            return Err(AppError::update("Upstream download was cancelled"));
        }
        let Ok(line) = line else { break };
        if let Some((downloaded, total, speed)) = parse_aria2_summary(&line) {
            emit_progress(Some(app), tag, downloaded, total, speed, "downloading");
        }
    }
    let status = child.wait().map_err(AppError::transaction_io)?;
    if !status.success() {
        let _ = fs::remove_file(part);
        return Err(AppError::update(format!(
            "aria2c exited with {}",
            status.code().unwrap_or(-1)
        )));
    }
    finalize_download(Some(app), part, destination, tag, digest)
}

pub fn download_start(app: &AppHandle, tag: &str, url: &str, downloader: &str) -> Result<()> {
    validate_tag(tag)?;
    update_core::validate_https_github_url(url).map_err(AppError::update)?;
    let directory = upstream_root()?.join(tag);
    fs::create_dir_all(&directory).map_err(AppError::transaction_io)?;
    let destination = directory.join(ASSET_NAME);
    let part = directory.join(format!("{ASSET_NAME}.part"));
    let digest = release_digest_for(tag);

    if destination.is_file() {
        let size = fs::metadata(&destination)
            .map_err(AppError::transaction_io)?
            .len();
        let verified = size > 0
            && size <= MAX_ARCHIVE_BYTES
            && digest
                .as_deref()
                .map(|digest| verify_download_digest(&destination, digest).is_ok())
                .unwrap_or(true);
        if verified {
            emit_progress(Some(app), tag, size, size, 0, "done");
            return Ok(());
        }
        fs::remove_file(&destination).map_err(AppError::transaction_io)?;
    }

    if downloader == DOWNLOADER_ARIA2 {
        return download_with_aria2(
            app,
            tag,
            url,
            &directory,
            &part,
            &destination,
            digest.as_deref(),
        );
    }

    let mut offset = if part.is_file() {
        fs::metadata(&part)
            .map_err(AppError::transaction_io)?
            .len()
    } else {
        0
    };
    let client = online_update::client(DOWNLOAD_TIMEOUT)?;
    let mut request = client.get(url);
    if offset > 0 {
        let range = format!("bytes={offset}-");
        request = request.header(reqwest::header::RANGE, reqwest::header::HeaderValue::from_str(&range).map_err(|_| AppError::update("Invalid resume range header"))?);
    }
    let mut response = request.send().map_err(|error| {
        AppError::update(format!("Cannot download the upstream package from GitHub: {error}"))
    })?;
    let status = response.status();
    if !status.is_success() {
        // Keep the .part file: the bytes already on disk remain resumable.
        return Err(AppError::update(format!(
            "Upstream package download failed with HTTP {status}"
        )));
    }
    update_core::validate_https_github_url(response.url().as_str()).map_err(AppError::update)?;
    let resuming = status.as_u16() == 206 && offset > 0;
    if !resuming && offset > 0 {
        // The server ignored the Range header; restart from zero.
        fs::remove_file(&part).map_err(AppError::transaction_io)?;
        offset = 0;
    }
    let total_hint = if resuming {
        response.content_length().map(|remaining| offset + remaining)
    } else {
        response.content_length()
    };
    if let Some(total) = total_hint {
        if total == 0 || total > MAX_ARCHIVE_BYTES {
            let _ = fs::remove_file(&part);
            return Err(AppError::payload(
                "The upstream package size is outside the allowed range",
            ));
        }
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .append(resuming)
        .truncate(!resuming)
        .open(&part)
        .map_err(AppError::transaction_io)?;
    let mut downloaded = if resuming { offset } else { 0 };
    let mut window_start = Instant::now();
    let mut window_bytes = 0_u64;
    let mut last_emit = Instant::now();
    let mut buffer = vec![0_u8; DOWNLOAD_BUFFER];
    loop {
        if online_update::cancelled() {
            return Err(AppError::update("Upstream download was cancelled"));
        }
        let count = response
            .read(&mut buffer)
            .map_err(|error| AppError::update(format!("Upstream download failed: {error}")))?;
        if count == 0 {
            break;
        }
        downloaded = downloaded.saturating_add(count as u64);
        window_bytes = window_bytes.saturating_add(count as u64);
        if downloaded > MAX_ARCHIVE_BYTES {
            let _ = fs::remove_file(&part);
            return Err(AppError::payload(
                "The upstream package exceeded the size limit",
            ));
        }
        output
            .write_all(&buffer[..count])
            .map_err(AppError::transaction_io)?;
        if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
            let elapsed = window_start.elapsed().as_secs_f64();
            let speed_bps = if elapsed > 0.0 {
                (window_bytes as f64 / elapsed) as u64
            } else {
                0
            };
            emit_progress(
                Some(app),
                tag,
                downloaded,
                total_hint.unwrap_or(0),
                speed_bps,
                "downloading",
            );
            window_start = Instant::now();
            window_bytes = 0;
            last_emit = Instant::now();
        }
    }
    output.sync_all().map_err(AppError::transaction_io)?;
    finalize_download(Some(app), &part, &destination, tag, digest.as_deref())
}

/// Resolves the asset URL for `tag` and downloads it. Only the latest release
/// is downloadable; the returned release records the effective cache tag.
pub fn download_by_tag(app: &AppHandle, tag: &str, downloader: &str) -> Result<UpstreamRelease> {
    validate_tag(tag)?;
    let info = release_info(false)?;
    let release = if tag == "latest" || tag == info.release.tag {
        info.release
    } else {
        return Err(AppError::invalid(
            "Only the latest upstream release can be downloaded",
        ));
    };
    download_start(app, &release.tag, &release.asset_url, downloader)?;
    write_source_record(
        &upstream_root()?.join(&release.tag),
        if release.from_api { "api" } else { "fallback" },
    )?;
    Ok(release)
}

/// Returns a cached upstream zip, downloading the latest release when the
/// cache does not already hold it (§6.5). Falls back to the newest cache entry
/// when the release API is unreachable.
pub fn ensure_cached(app: &AppHandle) -> Result<CachedUpstream> {
    ensure_cached_with(app, DOWNLOADER_BUILTIN)
}

/// Same as [`ensure_cached`], but honours the caller's downloader choice.
pub fn ensure_cached_with(app: &AppHandle, downloader: &str) -> Result<CachedUpstream> {
    if let Ok(info) = release_info(false) {
        let zip = cache_zip_path(&info.release.tag)?;
        if zip_is_cached(&zip) {
            return Ok(CachedUpstream {
                release: info.release,
                zip,
            });
        }
        let release = download_by_tag(app, &info.release.tag, downloader)?;
        let zip = cache_zip_path(&release.tag)?;
        return Ok(CachedUpstream { release, zip });
    }
    if let Some((tag, zip)) = select_cached_upstream()? {
        return Ok(CachedUpstream {
            release: UpstreamRelease {
                tag,
                asset_url: LATEST_DOWNLOAD_FALLBACK.into(),
                size: 0,
                digest: None,
                from_api: false,
            },
            zip,
        });
    }
    Err(AppError::payload(UPSTREAM_UNAVAILABLE))
}

pub fn import_local(app: &AppHandle, source: &str) -> Result<UpstreamRelease> {
    let _ = app;
    import_local_at(Path::new(source), &upstream_root()?)
}

pub(crate) fn import_local_at(source: &Path, cache_root: &Path) -> Result<UpstreamRelease> {
    let metadata = fs::metadata(source)
        .map_err(|_| AppError::invalid("The selected upstream ZIP does not exist"))?;
    if !metadata.is_file() {
        return Err(AppError::invalid("The selected upstream ZIP is not a file"));
    }
    if metadata.len() == 0 || metadata.len() > MAX_ARCHIVE_BYTES {
        return Err(AppError::invalid(
            "The selected upstream ZIP must be between 1 byte and 400 MB",
        ));
    }
    if source
        .extension()
        .and_then(|value| value.to_str())
        .is_none_or(|value| !value.eq_ignore_ascii_case("zip"))
    {
        return Err(AppError::invalid("The selected upstream file must be a .zip"));
    }
    let names = zip_entry_names(source)?;
    if zip_payload_prefix(&names).is_none() {
        return Err(AppError::payload(
            "The selected ZIP is not a CS2BotImprover package: it has no addons/ and cfg/ payload",
        ));
    }
    let tag = names
        .iter()
        .filter(|name| !name.contains('/'))
        .find_map(|name| parse_panel_tag(name))
        .unwrap_or_else(|| "local".into());
    validate_tag(&tag)?;
    let directory = cache_root.join(&tag);
    fs::create_dir_all(&directory).map_err(AppError::transaction_io)?;
    let destination = directory.join(ASSET_NAME);
    let temporary = directory.join(format!("{ASSET_NAME}.import"));
    fs::copy(source, &temporary).map_err(AppError::transaction_io)?;
    if let Err(error) = atomic_fs::replace(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(AppError::transaction_io(error));
    }
    write_source_record(&directory, "manual")?;
    merge_log(
        "INFO",
        "upstream.imported",
        &format!("tag={tag}, source={}", source.display()),
    );
    Ok(UpstreamRelease {
        tag,
        asset_url: source.to_string_lossy().into_owned(),
        size: fs::metadata(source).map(|metadata| metadata.len()).unwrap_or(0),
        digest: None,
        from_api: false,
    })
}

fn zip_entry_names(path: &Path) -> Result<Vec<String>> {
    let file = File::open(path).map_err(AppError::transaction_io)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| AppError::payload(format!("Invalid upstream ZIP: {error}")))?;
    let mut names = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| AppError::payload(format!("Cannot read upstream ZIP entry: {error}")))?;
        names.push(entry.name().to_string());
    }
    Ok(names)
}

/// Mirrors the `package.ps1` payload probe: the zip must carry `addons/` and
/// `cfg/` either at the root or under a single top-level directory.
fn zip_payload_prefix(names: &[String]) -> Option<String> {
    let has = |prefix: String| names.iter().any(|name| name.starts_with(&prefix));
    if has("addons/".into()) && has("cfg/".into()) {
        return Some(String::new());
    }
    let mut tops = BTreeSet::new();
    for name in names {
        if let Some((top, _)) = name.split_once('/') {
            tops.insert(top.to_string());
        }
    }
    for top in tops {
        let prefix = format!("{top}/");
        if has(format!("{prefix}addons/")) && has(format!("{prefix}cfg/")) {
            return Some(prefix);
        }
    }
    None
}

/// `"Panel v1.4.5.exe"` → `Some("v1.4.5")`; anything else → `None` (import then
/// defaults to the `"local"` tag).
pub fn parse_panel_tag(name: &str) -> Option<String> {
    let rest = name.strip_prefix("Panel ")?.strip_suffix(".exe")?;
    let version = rest.strip_prefix('v')?;
    if version.is_empty()
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !version.bytes().any(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(rest.to_string())
}

fn is_panel_exe_name(name: &str) -> bool {
    name.starts_with("Panel ") && name.ends_with(".exe") && !name.contains('/')
}

pub fn merge(input: &MergeInput) -> Result<PathBuf> {
    let outcome = merge_with_options(input, &exe_parent_dir()?)?;
    merge_log(
        "INFO",
        "upstream.merge.skip_summary",
        &outcome
            .skipped
            .iter()
            .map(|(entry, level)| format!("{entry}:{level}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    Ok(outcome.root)
}

fn exe_parent_dir() -> Result<PathBuf> {
    let executable =
        std::env::current_exe().map_err(|error| AppError::payload(error.to_string()))?;
    executable
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| AppError::payload("Panel executable has no parent directory"))
}

pub(crate) fn merge_with_options(input: &MergeInput, exe_dir: &Path) -> Result<MergeOutcome> {
    let _merge_lock = MERGE_MUTEX
        .lock()
        .map_err(|_| AppError::payload("Upstream merge lock is poisoned"))?;
    if input.la_payload == input.staging_root {
        return Err(AppError::payload(
            "The merged payload root must not be used as the LA payload source",
        ));
    }
    let la_manifest_path = input.la_payload.join(installer::MANIFEST_FILE);
    let la_manifest: installer::PayloadManifest = serde_json::from_slice(
        &fs::read(&la_manifest_path).map_err(|_| {
            AppError::payload(format!(
                "The LA payload manifest is missing ({})",
                la_manifest_path.display()
            ))
        })?,
    )
    .map_err(|error| AppError::payload(format!("Invalid LA payload manifest: {error}")))?;
    if la_manifest.schema_version != 1 || la_manifest.entries.is_empty() {
        return Err(AppError::payload("Unsupported or empty LA payload manifest"));
    }

    // Step 1: start from an empty staging tree.
    online_update::clear_directory(&input.staging_root)?;

    // Step 2: extract + blocking payload probe (R5).
    let zip_file = File::open(&input.upstream_zip).map_err(|error| {
        AppError::payload(format!(
            "Cannot open the cached upstream package ({}): {error}",
            input.upstream_zip.display()
        ))
    })?;
    update_core::extract_zip_safely(zip_file, &input.staging_root).map_err(AppError::payload)?;
    let payload_dir = locate_payload_dir(&input.staging_root).ok_or_else(|| {
        AppError::payload("Could not locate the upstream game/csgo payload")
    })?;
    if payload_dir != input.staging_root {
        flatten_payload_dir(&input.staging_root, &payload_dir)?;
    }

    // Step 3: post-extract filters (decisions #4 and #8).
    let mut skipped = Vec::new();
    apply_staging_filters(&input.staging_root, exe_dir)?;

    // Step 4: LA overlay — LA files win same-name collisions.
    overlay_la_payload(&input.la_payload, &input.staging_root)?;

    // Step 5: merged manifest.
    let manifest =
        generate_merged_manifest(&la_manifest, &input.staging_root, &mut skipped)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&input.staging_root.join(installer::MANIFEST_FILE), &manifest_bytes)
        .map_err(AppError::transaction_io)?;
    for (entry, level) in &skipped {
        merge_log(level, "upstream.merge.skipped", &format!("entry={entry}"));
    }
    merge_log(
        "INFO",
        "upstream.merge.completed",
        &format!(
            "entries={}, skipped={}, staging={}",
            manifest.entries.len(),
            skipped.len(),
            input.staging_root.display()
        ),
    );

    // Step 6: cache marker keyed on the LA manifest + upstream zip (assumption 6).
    let marker = MergeMarker {
        schema_version: 1,
        la_manifest_mtime_unix: modified_unix(&la_manifest_path),
        la_manifest_sha256: update_core::sha256_file(&la_manifest_path)
            .map_err(AppError::transaction_io)?,
        upstream_zip_size: fs::metadata(&input.upstream_zip)
            .map_err(AppError::transaction_io)?
            .len(),
        upstream_zip_mtime_unix: modified_unix(&input.upstream_zip),
    };
    let marker_bytes =
        serde_json::to_vec_pretty(&marker).map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&input.staging_root.join(MERGE_STATE_FILE), &marker_bytes)
        .map_err(AppError::transaction_io)?;

    Ok(MergeOutcome {
        root: input.staging_root.clone(),
        skipped,
    })
}

/// A merge is reusable while the staging manifest, the LA manifest key, and the
/// upstream zip are all unchanged (§6.3 / assumption 6).
#[cfg(test)]
pub fn merged_is_current(la_payload: &Path, staging_root: &Path, upstream_zip: &Path) -> bool {
    if !staging_root.join(installer::MANIFEST_FILE).is_file() {
        return false;
    }
    let Ok(marker_bytes) = fs::read(staging_root.join(MERGE_STATE_FILE)) else {
        return false;
    };
    let Ok(marker) = serde_json::from_slice::<MergeMarker>(&marker_bytes) else {
        return false;
    };
    if marker.schema_version != 1 {
        return false;
    }
    let la_manifest = la_payload.join(installer::MANIFEST_FILE);
    if !la_manifest.is_file()
        || modified_unix(&la_manifest) != marker.la_manifest_mtime_unix
        || update_core::sha256_file(&la_manifest).ok()
            != Some(marker.la_manifest_sha256.clone())
    {
        return false;
    }
    let Ok(zip_metadata) = fs::metadata(upstream_zip) else {
        return false;
    };
    zip_metadata.len() == marker.upstream_zip_size
        && modified_unix(upstream_zip) == marker.upstream_zip_mtime_unix
}

fn has_payload_layout(dir: &Path) -> bool {
    dir.join("addons").is_dir() && dir.join("cfg").is_dir()
}

/// Staging root first, then breadth-first over sorted directories.
fn locate_payload_dir(staging_root: &Path) -> Option<PathBuf> {
    let mut queue = VecDeque::new();
    queue.push_back(staging_root.to_path_buf());
    while let Some(dir) = queue.pop_front() {
        if has_payload_layout(&dir) {
            return Some(dir);
        }
        let mut children = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    children.push(path);
                }
            }
        }
        children.sort();
        queue.extend(children);
    }
    None
}

/// Moves the wrapped payload contents up to the staging root; a same-name
/// collision aborts before anything moves (no silent merging).
fn flatten_payload_dir(staging_root: &Path, payload_dir: &Path) -> Result<()> {
    let mut names: Vec<String> = fs::read_dir(payload_dir)
        .map_err(AppError::transaction_io)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in &names {
        if staging_root.join(name).exists() {
            return Err(AppError::payload(format!(
                "Upstream payload directory contains a conflicting top-level entry: {name}"
            )));
        }
    }
    for name in &names {
        fs::rename(payload_dir.join(name), staging_root.join(name))
            .map_err(AppError::transaction_io)?;
    }
    if let Some(first) = payload_dir
        .strip_prefix(staging_root)
        .ok()
        .and_then(|relative| relative.components().next())
    {
        let wrapper = staging_root.join(first);
        let _ = fs::remove_dir_all(&wrapper);
    }
    Ok(())
}

/// Skips the root `gameinfo.gi` (decision #4) and relocates the upstream
/// `Panel v*.exe` next to the Panel executable (decision #8). `backup/` files
/// and `addons/metamod/RayTrace.vdf` stay in staging untouched (assumption 3).
fn apply_staging_filters(staging_root: &Path, exe_dir: &Path) -> Result<()> {
    let gameinfo = staging_root.join("gameinfo.gi");
    if gameinfo.is_file() {
        fs::remove_file(&gameinfo).map_err(AppError::transaction_io)?;
        merge_log("INFO", "upstream.merge.skip_root_gameinfo", &gameinfo.display().to_string());
    }
    let mut names: Vec<String> = fs::read_dir(staging_root)
        .map_err(AppError::transaction_io)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if !is_panel_exe_name(&name) {
            continue;
        }
        let source = staging_root.join(&name);
        let destination = exe_dir.join(&name);
        if destination.exists() {
            let _ = fs::remove_file(&destination);
        }
        if fs::rename(&source, &destination).is_err() {
            // Cross-volume rename fallback.
            fs::copy(&source, &destination).map_err(AppError::transaction_io)?;
            fs::remove_file(&source).map_err(AppError::transaction_io)?;
        }
        merge_log(
            "INFO",
            "upstream.merge.relocated_panel_exe",
            &format!("name={name}, destination={}", destination.display()),
        );
    }
    Ok(())
}

fn overlay_la_payload(la_payload: &Path, staging_root: &Path) -> Result<()> {
    for top in ["addons", "cfg", "overrides"] {
        let source_root = la_payload.join(top);
        if !source_root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk_files(&source_root, &mut files).map_err(AppError::transaction_io)?;
        for file in files {
            let relative = file
                .strip_prefix(&source_root)
                .map_err(|_| AppError::payload("Overlay path escaped the LA payload"))?;
            let destination = staging_root.join(top).join(relative);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(AppError::transaction_io)?;
            }
            fs::copy(&file, &destination).map_err(AppError::transaction_io)?;
        }
    }
    Ok(())
}

fn walk_files(root: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(root)?.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name().to_os_string());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, files)?;
        } else if path.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

/// Component mapping copied from `package.ps1` (minus the removed RayTrace
/// branch). Ownership is always `shared` for upstream entries; only
/// `overrides/botprofile.vpk` keeps user edits across repairs.
pub fn upstream_component_for(relative: &str) -> String {
    let segments: Vec<&str> = relative.split('/').collect();
    if segments.len() >= 3
        && segments[0] == "addons"
        && segments[1] == "counterstrikesharp"
        && segments[2] == "plugins"
    {
        if let Some(name) = segments.get(3) {
            return (*name).to_string();
        }
    }
    if segments.first() == Some(&"addons") && segments.get(1) == Some(&"BotHider") {
        return "BotHider".into();
    }
    if segments.first() == Some(&"cfg") {
        return "configuration".into();
    }
    if segments.first() == Some(&"overrides") {
        return "overrides".into();
    }
    "runtime".into()
}

pub fn upstream_restore_policy(relative: &str) -> String {
    if relative == "overrides/botprofile.vpk" {
        "preserve-config".into()
    } else {
        "restore".into()
    }
}

fn generate_merged_manifest(
    la_manifest: &installer::PayloadManifest,
    staging_root: &Path,
    skipped: &mut Vec<(String, String)>,
) -> Result<installer::PayloadManifest> {
    let mut la_paths = BTreeSet::new();
    for entry in &la_manifest.entries {
        la_paths.insert(entry.path.clone());
    }
    let mut upstream_entries = Vec::new();
    let mut top_names: Vec<String> = fs::read_dir(staging_root)
        .map_err(AppError::transaction_io)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    top_names.sort();
    for name in top_names {
        let path = staging_root.join(&name);
        if matches!(name.as_str(), "addons" | "cfg" | "overrides") && path.is_dir() {
            let mut files = Vec::new();
            walk_files(&path, &mut files).map_err(AppError::transaction_io)?;
            for file in files {
                let relative = format!(
                    "{}/{}",
                    name,
                    file.strip_prefix(&path)
                        .map_err(|_| AppError::payload("Manifest path escaped the staging root"))?
                        .to_string_lossy()
                        .replace('\\', "/")
                );
                if la_paths.contains(&relative) {
                    continue;
                }
                let metadata = fs::metadata(&file).map_err(AppError::transaction_io)?;
                upstream_entries.push(installer::PayloadEntry {
                    path: relative,
                    size: metadata.len(),
                    sha256: update_core::sha256_file(&file)
                        .map_err(AppError::transaction_io)?,
                    component: upstream_component_for(
                        &file
                            .strip_prefix(staging_root)
                            .map(|path| path.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default(),
                    ),
                    ownership: "shared".into(),
                    restore_policy: upstream_restore_policy(
                        &file
                            .strip_prefix(staging_root)
                            .map(|path| path.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default(),
                    ),
                });
            }
            continue;
        }
        if name == "backup" {
            // Known upstream top-level entry: kept in staging, excluded from
            // the manifest on purpose (decision #4 revision).
            skipped.push((name, "INFO".into()));
            continue;
        }
        if name == installer::MANIFEST_FILE || name == MERGE_STATE_FILE {
            continue;
        }
        skipped.push((name, "WARN".into()));
    }
    let mut entries = la_manifest.entries.clone();
    entries.extend(upstream_entries);
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(installer::PayloadManifest {
        schema_version: 1,
        package_version: la_manifest.package_version.clone(),
        entries,
    })
}

/// Stages the cached upstream release as a standalone component payload.
///
/// Unlike `merge`, this never reads the LA payload: only files extracted from
/// the upstream zip are staged, and the generated manifest describes exactly
/// those files. `active-payload.json` is never written here.
pub fn stage_upstream_only() -> Result<PathBuf> {
    stage_upstream_only_inner(true)
}

/// The read-only variant used by the two-second runtime snapshot.
///
/// The staging tree is verified once, when it is built; re-hashing every manifest
/// entry (500+ files, ~178 MB) on every poll bought nothing and kept the disk busy
/// for as long as the window was open. Every path that actually writes into the
/// game directory still goes through [`stage_upstream_only`].
pub fn stage_upstream_only_unchecked() -> Result<PathBuf> {
    stage_upstream_only_inner(false)
}

fn stage_upstream_only_inner(verify: bool) -> Result<PathBuf> {
    let selected = select_cached_upstream()?;
    stage_upstream_only_with_selection(
        selected,
        &online_update::update_root()?,
        &exe_parent_dir()?,
        verify,
    )
}

/// Stages a specific cached release. Install flows use this instead of
/// `stage_upstream_only` so a just-resolved latest tag is never replaced by the
/// cache selector's "installed tag first" preference.
pub fn stage_upstream_tag(tag: &str, zip: &Path) -> Result<PathBuf> {
    stage_upstream_only_with_selection(
        Some((tag.to_string(), zip.to_path_buf())),
        &online_update::update_root()?,
        &exe_parent_dir()?,
        true,
    )
}

/// Testable seam: the caller supplies the cache selection and the roots, so no
/// write escapes a fixture directory.
fn stage_upstream_only_with_selection(
    selected: Option<(String, PathBuf)>,
    updates_root: &Path,
    exe_dir: &Path,
    verify: bool,
) -> Result<PathBuf> {
    let (tag, zip) = selected.ok_or_else(|| AppError::payload(UPSTREAM_UNAVAILABLE))?;
    let _stage_lock = UPSTREAM_ONLY_MUTEX
        .lock()
        .map_err(|_| AppError::payload("Upstream-only staging lock is poisoned"))?;
    validate_tag(&tag)?;
    let zip_sha256 = cached_zip_sha256(&zip)?;
    let staging_root = updates_root.join(UPSTREAM_ONLY_DIR).join(&tag);
    if upstream_only_is_current(&staging_root, &tag, &zip_sha256, verify) {
        return Ok(staging_root);
    }
    if let Err(error) =
        build_upstream_only_staging(&staging_root, &tag, &zip, exe_dir, &zip_sha256)
    {
        // A failed extract/manifest must never leave a partial staging root.
        let _ = fs::remove_dir_all(&staging_root);
        return Err(error);
    }
    Ok(staging_root)
}

/// Hashing the cached zip is ~40 ms on a 74 MB release. The digest only changes
/// when the file does, so remember the last (path, length, mtime) and reuse it —
/// the polling path would otherwise re-read the whole archive every two seconds.
fn cached_zip_sha256(zip: &Path) -> Result<String> {
    let metadata = fs::metadata(zip).map_err(AppError::transaction_io)?;
    let key = (zip.to_path_buf(), metadata.len(), metadata.modified().ok());
    let cache = ZIP_SHA_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_key, digest)) = guard.as_ref() {
            if *cached_key == key {
                return Ok(digest.clone());
            }
        }
    }
    let digest = update_core::sha256_file(zip).map_err(AppError::transaction_io)?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((key, digest.clone()));
    }
    Ok(digest)
}

fn upstream_only_is_current(
    staging_root: &Path,
    tag: &str,
    zip_sha256: &str,
    verify: bool,
) -> bool {
    let Ok(bytes) = fs::read(staging_root.join(UPSTREAM_ONLY_STATE_FILE)) else {
        return false;
    };
    let Ok(state) = serde_json::from_slice::<UpstreamOnlyState>(&bytes) else {
        return false;
    };
    state.schema_version == 1
        && state.tag == tag
        && state.upstream_zip_sha256.eq_ignore_ascii_case(zip_sha256)
        && (!verify || installer::verify_payload(staging_root).is_ok())
}

fn build_upstream_only_staging(
    staging_root: &Path,
    tag: &str,
    zip: &Path,
    exe_dir: &Path,
    zip_sha256: &str,
) -> Result<()> {
    online_update::clear_directory(staging_root)?;
    let zip_file = File::open(zip).map_err(|error| {
        AppError::payload(format!(
            "Cannot open the cached upstream package ({}): {error}",
            zip.display()
        ))
    })?;
    update_core::extract_zip_safely(zip_file, staging_root).map_err(AppError::payload)?;
    let payload_dir = locate_payload_dir(staging_root)
        .ok_or_else(|| AppError::payload("Could not locate the upstream game/csgo payload"))?;
    if payload_dir != staging_root {
        flatten_payload_dir(staging_root, &payload_dir)?;
    }
    apply_staging_filters(staging_root, exe_dir)?;
    let relative_paths = upstream_only_relative_files(staging_root)?;
    if relative_paths.is_empty() {
        return Err(AppError::payload(
            "The upstream package has no addons, cfg, or overrides payload files",
        ));
    }
    write_upstream_only_manifest(staging_root, tag, &relative_paths)?;
    let state = UpstreamOnlyState {
        schema_version: 1,
        tag: tag.to_string(),
        upstream_zip_sha256: zip_sha256.to_string(),
    };
    let state_bytes =
        serde_json::to_vec_pretty(&state).map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&staging_root.join(UPSTREAM_ONLY_STATE_FILE), &state_bytes)
        .map_err(AppError::transaction_io)?;
    Ok(())
}

/// Mirrors `inventory_plugin::synthetic_manifest`: collect the whitelisted
/// staged files, drop LA-owned paths from both the staging tree and the
/// manifest, sort, and let the caller compute size/sha256 at staging time.
fn upstream_only_relative_files(staging_root: &Path) -> Result<Vec<String>> {
    let mut relative_paths = Vec::new();
    for top in ["addons", "cfg", "overrides"] {
        let root = staging_root.join(top);
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk_files(&root, &mut files).map_err(AppError::transaction_io)?;
        for file in files {
            let relative = format!(
                "{top}/{}",
                file.strip_prefix(&root)
                    .map_err(|_| AppError::payload("Upstream staging path escaped its root"))?
                    .to_string_lossy()
                    .replace('\\', "/")
            );
            if is_la_owned_upstream_path(&relative) {
                fs::remove_file(&file).map_err(AppError::transaction_io)?;
                continue;
            }
            relative_paths.push(relative);
        }
    }
    relative_paths.sort();
    Ok(relative_paths)
}

fn is_la_owned_upstream_path(relative: &str) -> bool {
    LA_PLUGIN_PREFIXES
        .iter()
        .any(|prefix| relative.starts_with(prefix))
        || LA_CFG_OVERLAYS.contains(&relative)
}

fn write_upstream_only_manifest(
    staging_root: &Path,
    tag: &str,
    relative_paths: &[String],
) -> Result<installer::PayloadManifest> {
    let mut entries = Vec::with_capacity(relative_paths.len());
    for relative in relative_paths {
        let file = staging_root.join(relative);
        entries.push(installer::PayloadEntry {
            path: relative.clone(),
            size: fs::metadata(&file).map_err(AppError::transaction_io)?.len(),
            sha256: update_core::sha256_file(&file).map_err(AppError::transaction_io)?,
            component: upstream_component_for(relative),
            ownership: "shared".into(),
            restore_policy: upstream_restore_policy(relative),
        });
    }
    let manifest = installer::PayloadManifest {
        schema_version: 1,
        package_version: tag.to_string(),
        entries,
    };
    let bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&staging_root.join(installer::MANIFEST_FILE), &bytes)
        .map_err(AppError::transaction_io)?;
    Ok(manifest)
}

pub fn read_installed_state() -> Result<Option<UpstreamInstalledState>> {
    let path = app_storage::root()?.join(INSTALLED_STATE_FILE);
    let Ok(bytes) = fs::read(&path) else {
        return Ok(None);
    };
    let state: UpstreamInstalledState = serde_json::from_slice(&bytes)
        .map_err(|error| AppError::io(format!("Invalid upstream install state: {error}")))?;
    if state.schema_version != 1 {
        return Err(AppError::io("Unsupported upstream install state schema"));
    }
    Ok(Some(state))
}

/// Called after an upstream component install succeeds from `payload_root`. The tag is the one
/// `select_cached_upstream()` selected for that payload — never derived from the payload
/// directory name, which encodes the staging layout rather than a release tag.
pub fn write_installed_state(
    csgo: &Path,
    payload_root: &Path,
    tag: &str,
) -> Result<UpstreamInstalledState> {
    validate_tag(tag)?;
    let source = read_source(tag).unwrap_or_else(|| "manual".into());
    let manifest_path = payload_root.join(installer::MANIFEST_FILE);
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        AppError::payload(format!(
            "Upstream payload manifest is missing or unreadable ({}): {error}",
            manifest_path.display()
        ))
    })?;
    let manifest: installer::PayloadManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| AppError::payload(format!("Invalid upstream payload manifest: {error}")))?;
    let now = unix_time();
    let state = UpstreamInstalledState {
        schema_version: 1,
        upstream_tag: tag.to_string(),
        upstream_source: source,
        upstream_installed_at: now,
        la_version: manifest.package_version,
        la_installed_at: now,
        target: csgo.to_string_lossy().into_owned(),
        upstream_panel_exe: locate_relocated_panel_exe()
            .map(|path| path.to_string_lossy().into_owned()),
    };
    let bytes = serde_json::to_vec_pretty(&state).map_err(|error| AppError::io(error.to_string()))?;
    atomic_fs::write_replace(&app_storage::root()?.join(INSTALLED_STATE_FILE), &bytes)
        .map_err(AppError::transaction_io)?;
    Ok(state)
}

/// The relocated `Panel v*.exe` beside the running Panel executable (R6).
pub fn locate_relocated_panel_exe() -> Option<PathBuf> {
    let exe_dir = exe_parent_dir().ok()?;
    let mut names: Vec<String> = fs::read_dir(&exe_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_panel_exe_name(name))
        .collect();
    names.sort();
    names.into_iter().map(|name| exe_dir.join(name)).next()
}

#[cfg(not(windows))]
pub fn launch_panel(_raw: &str) -> Result<()> {
    Err(AppError::launch(
        "The upstream Panel is a Windows executable and cannot be launched on Linux",
    ))
}

#[cfg(windows)]
pub fn launch_panel(raw: &str) -> Result<()> {
    let path = validate_upstream_panel_path(raw)?;
    let mut command = Command::new(&path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map_err(|error| AppError::launch(format!("Cannot start the upstream Panel: {error}")))?;
    Ok(())
}

#[cfg(windows)]
pub fn validate_upstream_panel_path(raw: &str) -> Result<PathBuf> {
    let current = std::env::current_exe().map_err(AppError::transaction_io)?;
    validate_upstream_panel_path_in(raw, &current)
}

#[cfg(any(windows, test))]
fn validate_upstream_panel_path_in(raw: &str, current_exe: &Path) -> Result<PathBuf> {
    let path = PathBuf::from(raw);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::invalid("The upstream Panel path has no file name"))?;
    if !is_panel_exe_name(name) {
        return Err(AppError::invalid(
            "Only an upstream \"Panel v*.exe\" can be launched",
        ));
    }
    if !path.is_file() {
        return Err(AppError::invalid(
            "The upstream Panel executable does not exist",
        ));
    }
    let canonical = fs::canonicalize(&path)
        .map_err(|error| AppError::invalid(format!("Cannot resolve the upstream Panel path: {error}")))?;
    let parent = current_exe
        .parent()
        .ok_or_else(|| AppError::payload("Panel executable has no parent directory"))?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        AppError::invalid(format!("Cannot resolve the Panel directory: {error}"))
    })?;
    if canonical.parent() != Some(canonical_parent.as_path()) {
        return Err(AppError::invalid(
            "The upstream Panel executable must stay beside LocalArena.exe",
        ));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn test_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "cs2bi-upstream-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, bytes) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    fn payload_entry(
        rel: &str,
        file: &Path,
        component: &str,
        ownership: &str,
        policy: &str,
    ) -> installer::PayloadEntry {
        installer::PayloadEntry {
            path: rel.into(),
            size: fs::metadata(file).unwrap().len(),
            sha256: update_core::sha256_file(file).unwrap(),
            component: component.into(),
            ownership: ownership.into(),
            restore_policy: policy.into(),
        }
    }

    fn build_la_payload(dir: &Path) -> installer::PayloadManifest {
        let knife = dir.join("addons/counterstrikesharp/plugins/InventorySimulator/InventorySimulator.dll");
        fs::create_dir_all(knife.parent().unwrap()).unwrap();
        fs::write(&knife, b"la-plugin").unwrap();
        let cfg = dir.join("cfg/my_bot_normal_config.cfg");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(&cfg, b"la-cfg").unwrap();
        let manifest = installer::PayloadManifest {
            schema_version: 1,
            package_version: "1.4.3.3".into(),
            entries: vec![
                payload_entry(
                    "addons/counterstrikesharp/plugins/InventorySimulator/InventorySimulator.dll",
                    &knife,
                    "InventorySimulator",
                    "plus",
                    "restore",
                ),
                payload_entry(
                    "cfg/my_bot_normal_config.cfg",
                    &cfg,
                    "configuration",
                    "plus",
                    "preserve-config",
                ),
            ],
        };
        fs::write(
            dir.join(installer::MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        manifest
    }

    fn standard_upstream_zip(path: &Path) {
        write_zip(
            path,
            &[
                ("Panel v1.4.5.exe", b"panel-exe"),
                ("gameinfo.gi", b"root-gameinfo"),
                (
                    "addons/metamod/RayTrace.vdf",
                    b"github.com/ed0ard/CS2-Bot-Improver",
                ),
                ("addons/counterstrikesharp/plugins/BotAI/BotAI.dll", b"botai"),
                ("addons/BotHider/readme.txt", b"bothider"),
                ("cfg/gamemode_deathmatch.cfg", b"gamemode"),
                ("overrides/botprofile.vpk", b"botprofile"),
                ("backup/Online/gameinfo.gi", b"backup-gameinfo"),
            ],
        );
    }

    struct MergeFixture {
        #[allow(dead_code)]
        base: PathBuf,
        zip: PathBuf,
        la: PathBuf,
        la_manifest: installer::PayloadManifest,
        staging: PathBuf,
        exe_dir: PathBuf,
    }

    fn merge_setup(label: &str) -> MergeFixture {
        let base = test_root(label);
        let zip = base.join("upstream.zip");
        standard_upstream_zip(&zip);
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        let la_manifest = build_la_payload(&la);
        let staging = base.join("merged").join("v1.4.5");
        let exe_dir = base.join("panel-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        MergeFixture {
            base,
            zip,
            la,
            la_manifest,
            staging,
            exe_dir,
        }
    }

    fn run_merge(fixture: &MergeFixture) -> MergeOutcome {
        merge_with_options(
            &MergeInput {
                upstream_zip: fixture.zip.clone(),
                la_payload: fixture.la.clone(),
                staging_root: fixture.staging.clone(),
            },
            &fixture.exe_dir,
        )
        .unwrap()
    }

    fn read_merged_manifest(staging: &Path) -> installer::PayloadManifest {
        serde_json::from_slice(&fs::read(staging.join(installer::MANIFEST_FILE)).unwrap())
            .unwrap()
    }

    fn find_entry<'a>(
        manifest: &'a installer::PayloadManifest,
        path: &str,
    ) -> &'a installer::PayloadEntry {
        manifest
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("manifest has no entry for {path}"))
    }

    #[test]
    fn downloader_selection_falls_back_to_builtin() {
        assert_eq!(effective_downloader(None), DOWNLOADER_BUILTIN);
        assert_eq!(effective_downloader(Some("builtin")), DOWNLOADER_BUILTIN);
        assert_eq!(effective_downloader(Some("aria2")), DOWNLOADER_ARIA2);
        assert_eq!(effective_downloader(Some("nonsense")), DOWNLOADER_BUILTIN);
        assert_eq!(effective_downloader(Some("")), DOWNLOADER_BUILTIN);
    }

    #[test]
    fn aria2c_arguments_defer_to_global_config() {
        let args = aria2c_arguments(
            "https://example.invalid/x.zip",
            Path::new("/tmp/d"),
            "CS2BotImprover.zip.part",
        );
        // Only pipeline-critical flags: the target must land at the exact .part
        // path and progress must stream once per second for the event bridge.
        assert_eq!(
            args,
            vec![
                "--auto-file-renaming=false".to_string(),
                "--allow-overwrite=true".to_string(),
                "--summary-interval=1".to_string(),
                "--dir=/tmp/d".to_string(),
                "--out=CS2BotImprover.zip.part".to_string(),
                "https://example.invalid/x.zip".to_string(),
            ]
        );
        // Performance/retry preferences must stay unset so aria2.conf wins.
        for absent in [
            "--max-connection-per-server",
            "--split",
            "--min-split-size",
            "--max-tries",
            "--retry-wait",
            "--file-allocation",
            "--console-log-level",
        ] {
            assert!(!args.iter().any(|arg| arg.starts_with(absent)), "{absent} leaked");
        }
    }

    #[test]
    fn parses_aria2_summary_progress_lines() {
        assert_eq!(
            parse_aria2_summary("[#8c1fa0 10MiB/73MiB(14%) CN:8 DL:2.3MiB ETA:27s]"),
            Some((10 * 1024 * 1024, 73 * 1024 * 1024, (2.3 * 1024.0 * 1024.0) as u64))
        );
        assert_eq!(
            parse_aria2_summary("[#abc123 512KiB/1GiB(0%) CN:2 DL:0B]"),
            Some((512 * 1024, 1024 * 1024 * 1024, 0))
        );
        assert_eq!(parse_aria2_summary("(OK): download completed."), None);
        assert_eq!(parse_aria2_summary(""), None);
        assert_eq!(parse_aria2_summary("garbage without brackets"), None);
    }

    #[test]
    fn fresh_upstream_cache_directory_is_empty_not_an_error() {
        // A machine that never downloaded the upstream package must read an
        // empty cache (E1301 gate) instead of failing with ENOENT (E1401).
        // Point the state root at an empty fixture: the real one on a developer
        // machine has cached releases, and the env var is process-global.
        let _guard = app_storage::TEST_STATE_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let empty = task2_root("fresh-cache");
        unsafe {
            std::env::set_var("CS2BI_STATE_ROOT", &empty);
        }
        let root = upstream_root().expect("upstream_root should create its directory");
        assert!(root.is_dir());
        assert!(cache_entries().expect("a missing cache dir must read as empty").is_empty());
        assert!(
            select_cached_upstream()
                .expect("select must not error on a fresh cache")
                .is_none()
        );
        unsafe {
            std::env::remove_var("CS2BI_STATE_ROOT");
        }
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn merge_manifest_inherits_la_entries_verbatim() {
        let fixture = merge_setup("inherit");
        let outcome = run_merge(&fixture);
        let merged = read_merged_manifest(&fixture.staging);

        assert_eq!(merged.schema_version, 1);
        assert_eq!(merged.package_version, fixture.la_manifest.package_version);
        for entry in &fixture.la_manifest.entries {
            let inherited = find_entry(&merged, &entry.path);
            assert_eq!(
                serde_json::to_value(inherited).unwrap(),
                serde_json::to_value(entry).unwrap(),
                "LA entry {} must be inherited verbatim",
                entry.path
            );
        }
        assert!(outcome
            .skipped
            .iter()
            .any(|(name, level)| name == "backup" && level == "INFO"));
        assert!(merged
            .entries
            .iter()
            .any(|entry| entry.path.starts_with("addons/")));
    }

    #[test]
    fn merge_manifest_derives_upstream_component_ownership_and_policy() {
        let fixture = merge_setup("derive");
        run_merge(&fixture);
        let merged = read_merged_manifest(&fixture.staging);

        let expectations = [
            (
                "addons/counterstrikesharp/plugins/BotAI/BotAI.dll",
                "BotAI",
                "restore",
            ),
            ("addons/BotHider/readme.txt", "BotHider", "restore"),
            ("cfg/gamemode_deathmatch.cfg", "configuration", "restore"),
            (
                "overrides/botprofile.vpk",
                "overrides",
                "preserve-config",
            ),
            ("addons/metamod/RayTrace.vdf", "runtime", "restore"),
        ];
        for (path, component, policy) in expectations {
            let entry = find_entry(&merged, path);
            assert_eq!(entry.component, component, "component for {path}");
            assert_eq!(entry.ownership, "shared", "ownership for {path}");
            assert_eq!(entry.restore_policy, policy, "policy for {path}");
        }
    }

    #[test]
    fn merge_manifest_computes_sha256_and_size_at_merge_time() {
        let fixture = merge_setup("hash");
        run_merge(&fixture);
        let merged = read_merged_manifest(&fixture.staging);

        let entry = find_entry(&merged, "addons/counterstrikesharp/plugins/BotAI/BotAI.dll");
        let file = fixture.staging.join(&entry.path);
        assert_eq!(entry.size, fs::metadata(&file).unwrap().len());
        assert_eq!(entry.sha256, update_core::sha256_file(&file).unwrap());
    }

    #[test]
    fn merge_filter_skips_root_gameinfo_and_keeps_backups_out_of_manifest() {
        let fixture = merge_setup("gameinfo");
        run_merge(&fixture);
        let merged = read_merged_manifest(&fixture.staging);

        assert!(!fixture.staging.join("gameinfo.gi").exists());
        assert!(merged.entries.iter().all(|entry| entry.path != "gameinfo.gi"));
        assert!(
            fixture.staging.join("backup/Online/gameinfo.gi").is_file(),
            "backup gameinfo must stay in staging"
        );
        assert!(
            merged
                .entries
                .iter()
                .all(|entry| !entry.path.starts_with("backup/")),
            "backup files must not enter the merged manifest"
        );
    }

    #[test]
    fn merge_filter_relocates_the_upstream_panel_exe() {
        let fixture = merge_setup("panel-exe");
        run_merge(&fixture);

        let relocated = fixture.exe_dir.join("Panel v1.4.5.exe");
        assert_eq!(fs::read(&relocated).unwrap(), b"panel-exe");
        assert!(!fixture.staging.join("Panel v1.4.5.exe").exists());
        assert!(
            read_merged_manifest(&fixture.staging)
                .entries
                .iter()
                .all(|entry| !entry.path.ends_with(".exe"))
        );
    }

    #[test]
    fn merge_filter_keeps_raytrace_vdf_installed() {
        let fixture = merge_setup("raytrace");
        run_merge(&fixture);
        let merged = read_merged_manifest(&fixture.staging);

        assert!(fixture.staging.join("addons/metamod/RayTrace.vdf").is_file());
        assert!(merged
            .entries
            .iter()
            .any(|entry| entry.path == "addons/metamod/RayTrace.vdf"));
    }

    #[test]
    fn merge_filter_warns_and_skips_unknown_top_level_entries() {
        let base = test_root("warn-skip");
        let zip = base.join("upstream.zip");
        write_zip(
            &zip,
            &[
                ("addons/x.dll", b"x"),
                ("cfg/y.cfg", b"y"),
                ("scripts/tool.exe", b"tool"),
            ],
        );
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/local");
        let exe_dir = base.join("panel");
        fs::create_dir_all(&exe_dir).unwrap();

        let outcome = merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging.clone(),
            },
            &exe_dir,
        )
        .unwrap();

        assert!(outcome
            .skipped
            .iter()
            .any(|(name, level)| name == "scripts" && level == "WARN"));
        assert!(staging.join("scripts/tool.exe").is_file());
        let merged = read_merged_manifest(&staging);
        assert!(merged
            .entries
            .iter()
            .all(|entry| !entry.path.starts_with("scripts/")));
    }

    #[test]
    fn payload_probe_flattens_a_wrapped_upstream_payload() {
        let base = test_root("wrapped");
        let zip = base.join("upstream.zip");
        write_zip(
            &zip,
            &[
                ("CS2BotImprover/addons/x.dll", b"x"),
                ("CS2BotImprover/cfg/y.cfg", b"y"),
                ("CS2BotImprover/gameinfo.gi", b"wrapped-gameinfo"),
            ],
        );
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/v1.4.5");
        let exe_dir = base.join("panel");
        fs::create_dir_all(&exe_dir).unwrap();

        merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging.clone(),
            },
            &exe_dir,
        )
        .unwrap();

        assert!(staging.join("addons/x.dll").is_file());
        assert!(staging.join("cfg/y.cfg").is_file());
        assert!(!staging.join("gameinfo.gi").exists());
        assert!(!staging.join("CS2BotImprover").exists());
        let merged = read_merged_manifest(&staging);
        assert!(merged.entries.iter().any(|entry| entry.path == "addons/x.dll"));
        assert!(merged.entries.iter().any(|entry| entry.path == "cfg/y.cfg"));
    }

    #[test]
    fn payload_probe_blocks_a_package_without_addons_and_cfg() {
        let base = test_root("no-payload");
        let zip = base.join("upstream.zip");
        write_zip(&zip, &[("addons/only.txt", b"x"), ("readme.txt", b"r")]);
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/local");

        let error = merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging,
            },
            &base,
        )
        .unwrap_err();
        assert_eq!(error.detail, "Could not locate the upstream game/csgo payload");
    }

    #[test]
    fn payload_probe_blocks_a_cfg_only_package() {
        let base = test_root("cfg-only");
        let zip = base.join("upstream.zip");
        write_zip(&zip, &[("cfg/only.cfg", b"x")]);
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/local");

        let error = merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging,
            },
            &base,
        )
        .unwrap_err();
        assert_eq!(error.detail, "Could not locate the upstream game/csgo payload");
    }

    #[test]
    fn zip_slip_rejects_parent_directory_entries() {
        let base = test_root("zip-slip-parent");
        let zip = base.join("upstream.zip");
        write_zip(&zip, &[("../evil.txt", b"evil"), ("addons/x.dll", b"x"), ("cfg/y.cfg", b"y")]);
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/local");

        assert!(merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging,
            },
            &base,
        )
        .is_err());
        assert!(!base.join("evil.txt").exists());
    }

    #[test]
    fn zip_slip_rejects_windows_drive_entries() {
        let base = test_root("zip-slip-drive");
        let zip = base.join("upstream.zip");
        write_zip(&zip, &[("C:\\evil.txt", b"evil"), ("addons/x.dll", b"x"), ("cfg/y.cfg", b"y")]);
        let la = base.join("la");
        fs::create_dir_all(&la).unwrap();
        build_la_payload(&la);
        let staging = base.join("merged/local");

        assert!(merge_with_options(
            &MergeInput {
                upstream_zip: zip,
                la_payload: la,
                staging_root: staging,
            },
            &base,
        )
        .is_err());
    }

    #[test]
    fn resolve_parses_the_github_release_document() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let body = serde_json::json!({
            "tag_name": "v1.4.5",
            "assets": [
                {
                    "name": "CS2BotImprover.zip",
                    "browser_download_url":
                        "https://github.com/ed0ard/CS2-Bot-Improver/releases/download/v1.4.5/CS2BotImprover.zip",
                    "digest": digest,
                },
                {
                    "name": "other.zip",
                    "browser_download_url":
                        "https://github.com/ed0ard/CS2-Bot-Improver/releases/download/v1.4.5/other.zip",
                },
            ],
        })
        .to_string();

        let release = parse_release_document(&body).unwrap();
        assert_eq!(release.tag, "v1.4.5");
        assert_eq!(
            release.asset_url,
            "https://github.com/ed0ard/CS2-Bot-Improver/releases/download/v1.4.5/CS2BotImprover.zip"
        );
        assert_eq!(release.digest.as_deref(), Some(digest.as_str()));
        assert!(release.from_api);
    }

    #[test]
    fn resolve_falls_back_on_rate_limit_statuses() {
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            let release = release_from_status(status, "").unwrap();
            assert_eq!(release.tag, "latest");
            assert_eq!(release.asset_url, LATEST_DOWNLOAD_FALLBACK);
            assert_eq!(release.digest, None);
            assert!(!release.from_api);
        }
    }

    #[test]
    fn resolve_errors_when_the_asset_is_missing() {
        let body = serde_json::json!({
            "tag_name": "v1.4.5",
            "assets": [{
                "name": "something-else.zip",
                "browser_download_url": "https://github.com/ed0ard/CS2-Bot-Improver/releases/download/v1.4.5/something-else.zip",
            }],
        })
        .to_string();
        assert!(parse_release_document(&body).is_err());
        assert!(parse_release_document("not json").is_err());
    }

    #[test]
    fn digest_match_passes_and_moves_the_part_file() {
        let base = test_root("digest-ok");
        let part = base.join("CS2BotImprover.zip.part");
        let destination = base.join("CS2BotImprover.zip");
        fs::write(&part, b"payload").unwrap();
        let digest = format!("sha256:{}", update_core::sha256_file(&part).unwrap());

        finalize_download(None, &part, &destination, "v1", Some(&digest)).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"payload");
        assert!(!part.exists());
    }

    #[test]
    fn digest_mismatch_errors_and_clears_the_part_file() {
        let base = test_root("digest-bad");
        let part = base.join("CS2BotImprover.zip.part");
        let destination = base.join("CS2BotImprover.zip");
        fs::write(&part, b"poisoned").unwrap();
        let digest = format!("sha256:{}", "0".repeat(64));

        let error =
            finalize_download(None, &part, &destination, "v1", Some(&digest)).unwrap_err();

        assert!(error.detail.contains("digest mismatch"));
        assert!(!part.exists(), "the .part file must be deleted on mismatch");
        assert!(!destination.exists());
    }

    #[test]
    fn digest_none_skips_verification() {
        let base = test_root("digest-none");
        let part = base.join("CS2BotImprover.zip.part");
        let destination = base.join("CS2BotImprover.zip");
        fs::write(&part, b"unchecked-but-https").unwrap();

        finalize_download(None, &part, &destination, "latest", None).unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"unchecked-but-https");
        assert!(!part.exists());
    }

    #[test]
    fn version_parse_reads_the_panel_exe_filename() {
        assert_eq!(parse_panel_tag("Panel v1.4.5.exe").as_deref(), Some("v1.4.5"));
        assert_eq!(parse_panel_tag("Panel v2.0.exe").as_deref(), Some("v2.0"));
        assert_eq!(parse_panel_tag("Panel.exe"), None);
        assert_eq!(parse_panel_tag("Panel v1.4.5.txt"), None);
        assert_eq!(parse_panel_tag("readme.txt"), None);
    }

    #[test]
    fn tags_are_restricted_to_path_safe_characters() {
        assert!(validate_tag("v1.4.5").is_ok());
        assert!(validate_tag("local").is_ok());
        assert!(validate_tag("latest").is_ok());
        assert!(validate_tag("..").is_err());
        assert!(validate_tag("a/b").is_err());
        assert!(validate_tag("").is_err());
    }

    #[test]
    fn import_local_copies_the_zip_and_detects_the_tag() {
        let base = test_root("import");
        let source = base.join("manual.zip");
        standard_upstream_zip(&source);
        let cache_root = base.join("cache");

        let release = import_local_at(&source, &cache_root).unwrap();

        assert_eq!(release.tag, "v1.4.5");
        assert!(!release.from_api);
        assert_eq!(release.digest, None);
        assert!(cache_root.join("v1.4.5/CS2BotImprover.zip").is_file());
        assert_eq!(
            fs::read(cache_root.join("v1.4.5/CS2BotImprover.zip")).unwrap(),
            fs::read(&source).unwrap()
        );
        assert!(cache_root.join("v1.4.5").join(SOURCE_FILE).is_file());

        // A zip without the addons+cfg payload layout is rejected.
        let bad = base.join("bad.zip");
        write_zip(&bad, &[("only/addons.txt", b"x")]);
        assert!(import_local_at(&bad, &cache_root).is_err());
    }

    #[test]
    fn import_local_defaults_to_the_local_tag_without_an_exe() {
        let base = test_root("import-local");
        let source = base.join("manual.zip");
        write_zip(
            &source,
            &[("addons/x.dll", b"x"), ("cfg/y.cfg", b"y"), ("Panel.exe", b"nope")],
        );
        let cache_root = base.join("cache");

        let release = import_local_at(&source, &cache_root).unwrap();

        assert_eq!(release.tag, "local");
        assert!(cache_root.join("local/CS2BotImprover.zip").is_file());
    }

    #[test]
    fn merge_state_marker_invalidates_on_la_or_zip_change() {
        let fixture = merge_setup("marker");
        run_merge(&fixture);

        assert!(merged_is_current(&fixture.la, &fixture.staging, &fixture.zip));

        // A changed LA manifest (different sha256) forces a re-merge.
        fs::write(
            fixture.la.join(installer::MANIFEST_FILE),
            serde_json::to_vec(&installer::PayloadManifest {
                schema_version: 1,
                package_version: "1.4.3.4".into(),
                entries: fixture.la_manifest.entries.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        assert!(!merged_is_current(&fixture.la, &fixture.staging, &fixture.zip));

        // A changed upstream zip forces a re-merge as well.
        let mut bytes = fs::read(&fixture.zip).unwrap();
        bytes.push(0);
        fs::write(&fixture.zip, bytes).unwrap();
        assert!(!merged_is_current(&fixture.la, &fixture.staging, &fixture.zip));
    }

    #[test]
    fn launch_validation_requires_a_sibling_panel_v_exe() {
        let base = test_root("launch");
        let exe_dir = base.join("panel");
        fs::create_dir_all(&exe_dir).unwrap();
        let exe = exe_dir.join("LocalArena.exe");
        fs::write(&exe, b"panel").unwrap();
        let upstream = exe_dir.join("Panel v9.9.9.exe");
        fs::write(&upstream, b"upstream").unwrap();
        let outside = base.join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let foreign = outside.join("Panel v9.9.9.exe");
        fs::write(&foreign, b"foreign").unwrap();

        let accepted = validate_upstream_panel_path_in(
            upstream.to_str().unwrap(),
            &exe,
        )
        .unwrap();
        assert!(accepted.ends_with("Panel v9.9.9.exe"));

        assert!(validate_upstream_panel_path_in(foreign.to_str().unwrap(), &exe).is_err());
        assert!(validate_upstream_panel_path_in(
            exe_dir.join("not-a-panel.txt").to_string_lossy().as_ref(),
            &exe,
        )
        .is_err());
    }

    #[test]
    fn zip_payload_prefix_requires_addons_and_cfg() {
        assert_eq!(
            zip_payload_prefix(&["addons/a".into(), "cfg/b".into()]),
            Some(String::new())
        );
        assert_eq!(
            zip_payload_prefix(&["wrap/addons/a".into(), "wrap/cfg/b".into()]),
            Some("wrap/".into())
        );
        assert_eq!(zip_payload_prefix(&["addons/a".into()]), None);
        assert_eq!(zip_payload_prefix(&["wrap/addons/a".into(), "other/cfg/b".into()]), None);
    }

    // ---- Task 2: standalone upstream staging ---------------------------------

    const TASK2_TAG: &str = "v1.4.5";
    const TASK2_BOT_AI: &str = "addons/counterstrikesharp/plugins/BotAI/BotAI.dll";
    const TASK2_UPSTREAM_MY_BOT: &str = "cfg/my_bot_rush_config.cfg";

    fn task2_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "usa-task2-{label}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Fixture shaped like a real upstream zip: upstream runtime/cfg/overrides,
    /// the two LA-owned cfg overlays, all three LA plugin directories, plus an
    /// upstream-owned `cfg/my_bot_*` that must survive the staging walk.
    fn task2_fixture_zip(path: &Path, bot_ai: &[u8], extra: Option<(&str, &[u8])>) {
        let mut entries: Vec<(&str, &[u8])> = vec![
            ("Panel v1.4.5.exe", b"panel-exe"),
            ("gameinfo.gi", b"root-gameinfo"),
            ("addons/metamod/RayTrace.vdf", b"raytrace"),
            (TASK2_BOT_AI, bot_ai),
            ("addons/BotHider/readme.txt", b"bothider"),
            (
                "addons/counterstrikesharp/plugins/PlusMatchCoordinator/PlusMatchCoordinator.dll",
                b"la-pmc",
            ),
            (
                "addons/counterstrikesharp/plugins/TeamLineupInjector/TeamLineupInjector.dll",
                b"la-tli",
            ),
            (
                "addons/counterstrikesharp/plugins/OfflineMatchTelemetry/OfflineMatchTelemetry.dll",
                b"la-omt",
            ),
            ("cfg/gamemode_deathmatch.cfg", b"gamemode"),
            (TASK2_UPSTREAM_MY_BOT, b"upstream-rush"),
            ("cfg/my_bot_ffa_config.cfg", b"la-ffa"),
            ("cfg/my_bot_normal_config.cfg", b"la-normal"),
            ("overrides/botprofile.vpk", b"botprofile"),
            ("backup/Online/gameinfo.gi", b"backup-gameinfo"),
        ];
        if let Some(entry) = extra {
            entries.push(entry);
        }
        write_zip(path, &entries);
    }

    struct Task2Fixture {
        base: PathBuf,
        zip: PathBuf,
        updates: PathBuf,
        exe_dir: PathBuf,
    }

    fn task2_fixture(label: &str, bot_ai: &[u8]) -> Task2Fixture {
        let base = task2_root(label);
        let zip = base.join("upstream.zip");
        task2_fixture_zip(&zip, bot_ai, None);
        let updates = base.join("updates");
        let exe_dir = base.join("panel-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        Task2Fixture { base, zip, updates, exe_dir }
    }

    fn stage_task2(fixture: &Task2Fixture) -> PathBuf {
        stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), fixture.zip.clone())),
            &fixture.updates,
            &fixture.exe_dir,
            true,
        )
        .unwrap()
    }

    fn manifest_from_disk(staging: &Path) -> installer::PayloadManifest {
        let bytes = fs::read(staging.join(installer::MANIFEST_FILE))
            .expect("the staged manifest must exist on disk");
        serde_json::from_slice(&bytes).expect("the staged manifest must be valid JSON")
    }

    #[test]
    fn unchecked_staging_reuses_the_tree_while_strict_staging_rejects_tampering() {
        let fixture = task2_fixture("verify-toggle", b"botai-v1");
        let staging = stage_task2(&fixture);

        // Tamper with a staged file behind the state file's back.
        let botai = staging.join(TASK2_BOT_AI.replace('/', "/"));
        fs::write(&botai, b"tampered").unwrap();

        // The polling path trusts the tree — that is the whole point of the split.
        let unchecked = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), fixture.zip.clone())),
            &fixture.updates,
            &fixture.exe_dir,
            false,
        )
        .unwrap();
        assert_eq!(unchecked, staging);

        // The strict path still catches it and rebuilds from the cached zip.
        let strict = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), fixture.zip.clone())),
            &fixture.updates,
            &fixture.exe_dir,
            true,
        )
        .unwrap();
        assert_eq!(fs::read(strict.join(&TASK2_BOT_AI)).unwrap(), b"botai-v1");
        fs::remove_dir_all(fixture.base).unwrap();
    }

    /// Files under `addons|cfg|overrides` that survive staging: exactly the set
    /// the generated manifest is allowed to describe.
    fn whitelisted_staged_files(staging: &Path) -> Vec<String> {
        let mut files = Vec::new();
        for top in ["addons", "cfg", "overrides"] {
            let root = staging.join(top);
            if !root.is_dir() {
                continue;
            }
            let mut found = Vec::new();
            walk_files(&root, &mut found).unwrap();
            for file in found {
                files.push(format!(
                    "{top}/{}",
                    file.strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                ));
            }
        }
        files.sort();
        files
    }

    /// The adjudicated exclusion set, not a blanket `my_bot_*` filter:
    /// exactly the three LA plugin dirs plus the two LA cfg overlays.
    fn is_excluded_la_path(path: &str) -> bool {
        LA_PLUGIN_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
            || LA_CFG_OVERLAYS.contains(&path)
    }

    fn assert_no_excluded_paths(manifest: &installer::PayloadManifest) {
        for entry in &manifest.entries {
            assert!(
                !is_excluded_la_path(&entry.path),
                "LA-owned path leaked into the upstream-only manifest: {}",
                entry.path
            );
        }
    }

    #[test]
    fn upstream_only_manifest_has_no_plus_entries() {
        let fixture = task2_fixture("no-plus", b"botai-v1");
        let staging = stage_task2(&fixture);
        // Read the file from disk, not an in-memory struct.
        let manifest = manifest_from_disk(&staging);
        let staged = whitelisted_staged_files(&staging);

        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.package_version, TASK2_TAG);
        assert_eq!(
            manifest.entries.len(),
            staged.len(),
            "every whitelisted staged file needs exactly one manifest entry"
        );
        let paths: Vec<&str> = manifest.entries.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(paths, staged.iter().map(String::as_str).collect::<Vec<_>>());
        for entry in &manifest.entries {
            assert_eq!(entry.ownership, "shared", "ownership for {}", entry.path);
            assert_eq!(entry.component, upstream_component_for(&entry.path));
            assert_eq!(entry.restore_policy, upstream_restore_policy(&entry.path));
        }
        assert_no_excluded_paths(&manifest);
        println!(
            "upstream_only_manifest_has_no_plus_entries: entries={} staged={} all_shared=true",
            manifest.entries.len(),
            staged.len()
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn upstream_only_keeps_upstream_my_bot_configs() {
        // Adjudication lock: upstream-owned cfg/my_bot_* MUST survive as shared,
        // while only the two LA-owned cfg overlays are excluded.
        let fixture = task2_fixture("my-bot-survives", b"botai-v1");
        let staging = stage_task2(&fixture);
        let manifest = manifest_from_disk(&staging);

        let rush = manifest
            .entries
            .iter()
            .find(|entry| entry.path == TASK2_UPSTREAM_MY_BOT)
            .expect("upstream cfg/my_bot_rush_config.cfg must survive staging");
        assert_eq!(rush.ownership, "shared");
        assert_eq!(rush.component, "configuration");
        assert_eq!(rush.restore_policy, "restore");
        assert!(staging.join(TASK2_UPSTREAM_MY_BOT).is_file());
        for overlay in LA_CFG_OVERLAYS {
            assert!(!manifest.entries.iter().any(|entry| entry.path == overlay));
            assert!(!staging.join(overlay).exists(), "LA overlay {overlay} must be dropped");
        }
        for prefix in LA_PLUGIN_PREFIXES {
            assert!(!manifest.entries.iter().any(|entry| entry.path.starts_with(prefix)));
        }
        assert_no_excluded_paths(&manifest);
        println!(
            "upstream_only_keeps_upstream_my_bot_configs: {} ownership={} size={}",
            rush.path, rush.ownership, rush.size
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn upstream_only_manifest_verifies() {
        let fixture = task2_fixture("verify", b"botai-v1");
        let staging = stage_task2(&fixture);
        let verified = installer::verify_payload(&staging)
            .expect("installer::verify_payload must accept the upstream-only payload");
        let disk = manifest_from_disk(&staging);
        assert_eq!(verified.schema_version, 1);
        assert_eq!(verified.entries.len(), disk.entries.len());
        for entry in &disk.entries {
            let file = staging.join(&entry.path);
            assert_eq!(entry.size, fs::metadata(&file).unwrap().len());
            assert_eq!(entry.sha256, update_core::sha256_file(&file).unwrap());
        }
        assert!(!fixture.updates.join("active-payload.json").exists());
        assert!(!staging.join("active-payload.json").exists());
        assert!(!staging.join(MERGE_STATE_FILE).exists());
        println!(
            "upstream_only_manifest_verifies: entries={} schema_version={}",
            verified.entries.len(),
            verified.schema_version
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn task2_happy() {
        let fixture = task2_fixture("happy", b"botai-v1");
        let staging = stage_task2(&fixture);
        assert_eq!(staging, fixture.updates.join(UPSTREAM_ONLY_DIR).join(TASK2_TAG));
        let manifest = manifest_from_disk(&staging);
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.package_version, TASK2_TAG);
        assert!(!manifest.entries.is_empty());
        assert!(manifest.entries.iter().all(|entry| entry.ownership == "shared"));
        assert_no_excluded_paths(&manifest);
        assert!(installer::verify_payload(&staging).is_ok());
        // The shared staging filters really ran.
        assert!(!staging.join("gameinfo.gi").exists());
        assert!(fixture.exe_dir.join("Panel v1.4.5.exe").is_file());
        assert!(staging.join("backup/Online/gameinfo.gi").is_file());
        assert!(staging.join(TASK2_UPSTREAM_MY_BOT).is_file());
        // Freshness marker is keyed by the zip sha256.
        let state: UpstreamOnlyState = serde_json::from_slice(
            &fs::read(staging.join(UPSTREAM_ONLY_STATE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(state.schema_version, 1);
        assert_eq!(state.tag, TASK2_TAG);
        assert_eq!(state.upstream_zip_sha256, update_core::sha256_file(&fixture.zip).unwrap());
        println!(
            "task2_happy: staging={} entries={} schema_version={} package_version={} zip_sha256={}",
            staging.display(),
            manifest.entries.len(),
            manifest.schema_version,
            manifest.package_version,
            state.upstream_zip_sha256
        );
        for entry in &manifest.entries {
            println!(
                "task2_happy entry: path={} size={} sha256={} component={} ownership={} restore_policy={}",
                entry.path, entry.size, entry.sha256, entry.component, entry.ownership, entry.restore_policy
            );
        }
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn task2_failure() {
        // Branch 1: the selection seam reports no cached zip.
        let fixture = task2_fixture("failure", b"botai-v1");
        let seam_error = stage_upstream_only_with_selection(None, &fixture.updates, &fixture.exe_dir, true)
            .unwrap_err();
        assert_eq!(seam_error.detail, UPSTREAM_UNAVAILABLE);
        assert_eq!(seam_error.code, "E1301");
        assert_eq!(seam_error.category, "payload");
        assert!(!fixture.updates.join(UPSTREAM_ONLY_DIR).exists());

        // Branch 2: the real public entry point against an empty cache root.
        // The state root stays empty, so the existing fresh-cache test remains
        // valid even if it runs concurrently.
        let _guard = app_storage::TEST_STATE_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let empty = task2_root("failure-empty-state");
        unsafe {
            std::env::set_var("CS2BI_STATE_ROOT", &empty);
        }
        let public_result = stage_upstream_only();
        unsafe {
            std::env::remove_var("CS2BI_STATE_ROOT");
        }
        drop(_guard);
        let public_error = public_result.unwrap_err();
        assert_eq!(public_error.detail, UPSTREAM_UNAVAILABLE);
        assert_eq!(public_error.code, "E1301");
        assert!(!empty.join("updates").join(UPSTREAM_ONLY_DIR).exists());
        assert!(!empty.join("updates").join(UPSTREAM_ONLY_DIR).join(TASK2_TAG)
            .join(installer::MANIFEST_FILE).exists());
        println!(
            "task2_failure: seam=({},{}) public=({},{}) message={}",
            seam_error.code, seam_error.category, public_error.code, public_error.category,
            public_error.detail
        );
        fs::remove_dir_all(&fixture.base).unwrap();
        fs::remove_dir_all(&empty).unwrap();
    }

    #[test]
    fn task2_manual_qa_dump() {
        // Stage from the existing fixture zip already used by the merge tests.
        let base = task2_root("manual-qa");
        let zip = base.join("upstream.zip");
        standard_upstream_zip(&zip);
        let updates = base.join("updates");
        let exe_dir = base.join("panel-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        let staging = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), zip)),
            &updates,
            &exe_dir,
            true,
        )
        .unwrap();
        let manifest_path = staging.join(installer::MANIFEST_FILE);
        let manifest = manifest_from_disk(&staging);
        assert!(installer::verify_payload(&staging).is_ok());
        println!(
            "task2_manual_qa_dump: schema_version={} package_version={} entries={} all_shared={}",
            manifest.schema_version,
            manifest.package_version,
            manifest.entries.len(),
            manifest.entries.iter().all(|entry| entry.ownership == "shared")
        );
        let la_paths = manifest
            .entries
            .iter()
            .filter(|entry| is_excluded_la_path(&entry.path))
            .count();
        println!("task2_manual_qa_dump: excluded_la_paths={la_paths}");
        if let Some(dump) = std::env::var_os("QA_DUMP") {
            fs::copy(&manifest_path, PathBuf::from(&dump)).unwrap();
            println!("task2_manual_qa_dump: wrote {}", PathBuf::from(dump).display());
        }
        // Optional second dump, additive to QA_DUMP: a richer fixture carrying an
        // upstream-owned cfg/my_bot_* plus every LA-owned path. It makes the
        // narrowed exclusion-set assertion non-vacuous on the real disk surface.
        if let Some(rich) = std::env::var_os("QA_DUMP_RICH") {
            let rich_zip = base.join("upstream-rich.zip");
            task2_fixture_zip(&rich_zip, b"botai-v1", None);
            let rich_updates = base.join("updates-rich");
            let rich_exe = base.join("panel-dir-rich");
            fs::create_dir_all(&rich_exe).unwrap();
            let rich_staging = stage_upstream_only_with_selection(
                Some((TASK2_TAG.to_string(), rich_zip)),
                &rich_updates,
                &rich_exe,
                true,
            )
            .unwrap();
            let rich_manifest = manifest_from_disk(&rich_staging);
            assert!(rich_manifest.entries.iter().any(|entry| {
                entry.path == TASK2_UPSTREAM_MY_BOT && entry.ownership == "shared"
            }));
            assert_no_excluded_paths(&rich_manifest);
            assert!(installer::verify_payload(&rich_staging).is_ok());
            fs::copy(
                rich_staging.join(installer::MANIFEST_FILE),
                PathBuf::from(&rich),
            )
            .unwrap();
            println!(
                "task2_manual_qa_dump: rich dump {} entries={} upstream_my_bot_survives=true",
                PathBuf::from(rich).display(),
                rich_manifest.entries.len()
            );
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn upstream_only_restages_when_zip_sha256_changes() {
        let fixture = task2_fixture("restage", b"botai-v1");
        let staging = stage_task2(&fixture);
        let manifest_path = staging.join(installer::MANIFEST_FILE);
        let first_bytes = fs::read(&manifest_path).unwrap();
        let first: installer::PayloadManifest = serde_json::from_slice(&first_bytes).unwrap();
        let first_bot_sha = first
            .entries
            .iter()
            .find(|entry| entry.path == TASK2_BOT_AI)
            .unwrap()
            .sha256
            .clone();

        // Same zip: freshness marker lets us reuse the staged tree verbatim.
        let sentinel = staging.join("REUSE_SENTINEL");
        fs::write(&sentinel, b"kept").unwrap();
        let reused = stage_task2(&fixture);
        assert_eq!(reused, staging);
        assert!(sentinel.is_file(), "unchanged zip must reuse the staged tree");
        assert_eq!(fs::read(&manifest_path).unwrap(), first_bytes);

        // Changed zip bytes: new sha256 forces a fresh manifest, not the cached one.
        task2_fixture_zip(&fixture.zip, b"botai-v2-longer", Some(("cfg/added_by_upstream.cfg", b"new")));
        let restaged = stage_task2(&fixture);
        assert!(!sentinel.exists(), "changed zip must re-stage from a clean root");
        let second_bytes = fs::read(restaged.join(installer::MANIFEST_FILE)).unwrap();
        assert_ne!(second_bytes, first_bytes, "the manifest file on disk must be regenerated");
        let second: installer::PayloadManifest = serde_json::from_slice(&second_bytes).unwrap();
        let second_bot = second
            .entries
            .iter()
            .find(|entry| entry.path == TASK2_BOT_AI)
            .unwrap();
        assert_ne!(first_bot_sha, second_bot.sha256);
        assert_eq!(
            second_bot.sha256,
            update_core::sha256_file(&restaged.join(TASK2_BOT_AI)).unwrap()
        );
        assert!(second
            .entries
            .iter()
            .any(|entry| entry.path == "cfg/added_by_upstream.cfg"));
        assert!(installer::verify_payload(&restaged).is_ok());
        let state: UpstreamOnlyState = serde_json::from_slice(
            &fs::read(restaged.join(UPSTREAM_ONLY_STATE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(state.upstream_zip_sha256, update_core::sha256_file(&fixture.zip).unwrap());
        println!(
            "upstream_only_restages_when_zip_sha256_changes: first_sha={} second_sha={} new_state={}",
            first_bot_sha, second_bot.sha256, state.upstream_zip_sha256
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn upstream_only_adversarial_stale_state() {
        // Change the fixture zip bytes and prove a fresh manifest is regenerated.
        let fixture = task2_fixture("adversarial-stale", b"old-byte-set");
        let staging = stage_task2(&fixture);
        let before = fs::read(staging.join(installer::MANIFEST_FILE)).unwrap();
        task2_fixture_zip(&fixture.zip, b"a-completely-different-byte-set", None);
        let after_staging = stage_task2(&fixture);
        let after = fs::read(after_staging.join(installer::MANIFEST_FILE)).unwrap();
        assert_ne!(before, after, "stale manifest must not be reused");
        let state: UpstreamOnlyState = serde_json::from_slice(
            &fs::read(after_staging.join(UPSTREAM_ONLY_STATE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(state.upstream_zip_sha256, update_core::sha256_file(&fixture.zip).unwrap());
        assert!(installer::verify_payload(&after_staging).is_ok());
        println!(
            "upstream_only_adversarial_stale_state: manifest_bytes_before={} after={} sha={}",
            before.len(),
            after.len(),
            state.upstream_zip_sha256
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn upstream_only_adversarial_misleading_success_output() {
        // Prove the assertions read the manifest FILE from disk, not an
        // in-memory struct: tamper the file and observe the tamper.
        let fixture = task2_fixture("adversarial-disk", b"botai-v1");
        let staging = stage_task2(&fixture);
        let path = staging.join(installer::MANIFEST_FILE);
        let before: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(before["schema_version"], 1);

        let mut tampered = before.clone();
        tampered["package_version"] = serde_json::json!("TAMPERED-ON-DISK");
        fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["package_version"], "TAMPERED-ON-DISK");
        assert_eq!(before["package_version"], TASK2_TAG);

        // verify_payload is disk-backed too: an entry whose file is absent fails.
        tampered["entries"].as_array_mut().unwrap().push(serde_json::json!({
            "path": "cfg/tamper_probe.cfg",
            "size": 1,
            "sha256": "0".repeat(64),
            "component": "configuration",
            "ownership": "shared",
            "restore_policy": "restore"
        }));
        fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(
            installer::verify_payload(&staging).is_err(),
            "verify_payload must read the on-disk manifest, not a cached struct"
        );
        println!(
            "upstream_only_adversarial_misleading_success_output: disk_tamper_observed=true verify_payload_failed_on_disk_entry=true"
        );
        fs::remove_dir_all(&fixture.base).unwrap();
    }

    #[test]
    fn upstream_only_adversarial_malformed_input() {
        // Shape 1: no addons/cfg layout at all -> defined error, no manifest.
        let base = task2_root("adversarial-malformed");
        let updates = base.join("updates");
        let exe_dir = base.join("panel-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        let no_layout = base.join("no-layout.zip");
        write_zip(&no_layout, &[("readme.txt", b"not a payload")]);
        let error = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), no_layout)),
            &updates,
            &exe_dir,
            true,
        )
        .unwrap_err();
        assert_eq!(error.detail, "Could not locate the upstream game/csgo payload");
        assert!(!updates.join(UPSTREAM_ONLY_DIR).join(TASK2_TAG).exists());

        // Shape 2: addons/cfg present but every file is LA-owned -> no empty manifest.
        let only_la = base.join("only-la.zip");
        write_zip(
            &only_la,
            &[
                ("addons/counterstrikesharp/plugins/PlusMatchCoordinator/x.dll", b"la"),
                ("cfg/my_bot_ffa_config.cfg", b"la"),
            ],
        );
        let error = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), only_la)),
            &updates,
            &exe_dir,
            true,
        )
        .unwrap_err();
        assert_eq!(
            error.detail,
            "The upstream package has no addons, cfg, or overrides payload files"
        );
        let staging = updates.join(UPSTREAM_ONLY_DIR).join(TASK2_TAG);
        assert!(!staging.exists(), "no partial staging root may be left behind");
        assert!(!staging.join(installer::MANIFEST_FILE).exists());
        println!(
            "upstream_only_adversarial_malformed_input: no_layout_error=defined only_la_error=defined manifest_written=false"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn upstream_only_adversarial_extraction_failure_leaves_no_partial_root() {
        // A zip-slip entry makes extraction fail mid-operation; the staging root
        // must be removed entirely (no half-extracted tree, no manifest).
        let base = task2_root("adversarial-interrupt");
        let updates = base.join("updates");
        let exe_dir = base.join("panel-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        let zip = base.join("slip.zip");
        write_zip(
            &zip,
            &[
                ("addons/x.dll", b"partial"),
                ("cfg/y.cfg", b"partial"),
                ("../evil.txt", b"evil"),
            ],
        );
        let error = stage_upstream_only_with_selection(
            Some((TASK2_TAG.to_string(), zip)),
            &updates,
            &exe_dir,
            true,
        )
        .unwrap_err();
        assert!(error.detail.contains("Unsafe ZIP entry path") || error.detail.contains("Invalid update ZIP"), "unexpected error: {}", error.detail);
        let staging = updates.join(UPSTREAM_ONLY_DIR).join(TASK2_TAG);
        assert!(!staging.exists(), "extraction failure left a partial staging root");
        assert!(!staging.join(installer::MANIFEST_FILE).exists());
        assert!(!base.join("evil.txt").exists(), "zip slip escaped the fixture");
        println!(
            "upstream_only_adversarial_extraction_failure_leaves_no_partial_root: error={} staging_root_exists=false",
            error.detail
        );
        fs::remove_dir_all(&base).unwrap();
    }

    /// A standalone upstream payload root whose directory name is deliberately NOT a release tag:
    /// deriving the tag from the path can therefore never produce the expected value.
    fn installed_state_payload(base: &Path) -> PathBuf {
        let payload = base.join("staging-root-not-a-tag");
        let cfg = payload.join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let file = cfg.join("bot_buy.cfg");
        fs::write(&file, b"upstream-cfg").unwrap();
        let manifest = installer::PayloadManifest {
            schema_version: 1,
            package_version: "1.4.5".to_string(),
            entries: vec![payload_entry(
                "cfg/bot_buy.cfg",
                &file,
                "config",
                "shared",
                "restore",
            )],
        };
        fs::write(
            payload.join(installer::MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        payload
    }

    fn installed_state_path() -> PathBuf {
        app_storage::root().unwrap().join(INSTALLED_STATE_FILE)
    }

    /// Runs `body` with `CS2BI_STATE_ROOT` pointed at a fresh directory, holding the crate-wide
    /// env lock so concurrent tests cannot observe the override.
    fn with_state_root<T>(label: &str, body: impl FnOnce(&Path) -> T) -> (PathBuf, T) {
        let _guard = app_storage::TEST_STATE_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let base = task2_root(label);
        let state = base.join("state-root");
        fs::create_dir_all(&state).unwrap();
        unsafe {
            std::env::set_var("CS2BI_STATE_ROOT", &state);
        }
        let value = body(&base);
        unsafe {
            std::env::remove_var("CS2BI_STATE_ROOT");
        }
        (base, value)
    }

    #[test]
    fn write_installed_state_uses_explicit_tag() {
        let (base, ()) = with_state_root("installed-state-tag", |base| {
            let payload = installed_state_payload(base);
            let csgo = base.join("csgo");
            fs::create_dir_all(&csgo).unwrap();

            let state = write_installed_state(&csgo, &payload, "v1.4.5").unwrap();
            assert_eq!(state.upstream_tag, "v1.4.5");
            assert_eq!(state.la_version, "1.4.5");
            assert_eq!(state.schema_version, 1);

            // misleading_success_output: assert the bytes on disk, not the returned struct.
            let raw = fs::read(installed_state_path()).unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(doc["upstream_tag"].as_str(), Some("v1.4.5"));
            assert_eq!(doc["la_version"].as_str(), Some("1.4.5"));
            assert_eq!(
                doc.as_object().unwrap().len(),
                8,
                "UpstreamInstalledState fields must stay unchanged: {doc}"
            );
            assert_eq!(
                read_installed_state().unwrap().unwrap().upstream_tag,
                "v1.4.5"
            );
        });
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn task4_happy() {
        let (base, ()) = with_state_root("task4-happy", |base| {
            let payload = installed_state_payload(base);
            let csgo = base.join("csgo");
            fs::create_dir_all(&csgo).unwrap();

            let first = write_installed_state(&csgo, &payload, "v1.4.5").unwrap();
            let second = write_installed_state(&csgo, &payload, "v1.4.6").unwrap();
            assert_eq!(first.upstream_tag, "v1.4.5");
            assert_eq!(second.upstream_tag, "v1.4.6");
            let doc: serde_json::Value =
                serde_json::from_slice(&fs::read(installed_state_path()).unwrap()).unwrap();
            assert_eq!(doc["upstream_tag"].as_str(), Some("v1.4.6"));
            assert_eq!(doc["target"].as_str(), Some(csgo.to_string_lossy().as_ref()));
            println!(
                "task4_happy: tag={} la_version={} target_ok=true",
                doc["upstream_tag"].as_str().unwrap(),
                doc["la_version"].as_str().unwrap()
            );
        });
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn task4_failure() {
        let (base, ()) = with_state_root("task4-failure", |base| {
            let payload = installed_state_payload(base);
            let csgo = base.join("csgo");
            fs::create_dir_all(&csgo).unwrap();
            write_installed_state(&csgo, &payload, "v1.4.5").unwrap();
            let before = fs::read(installed_state_path()).unwrap();

            // Branch 1: a tag that is not path-safe is refused before any write.
            let invalid = write_installed_state(&csgo, &payload, "../escape").unwrap_err();
            assert_eq!(invalid.code, "E1002");
            assert!(
                invalid.detail.contains("Invalid upstream tag"),
                "{}",
                invalid.detail
            );
            assert_eq!(fs::read(installed_state_path()).unwrap(), before);

            // Branch 2: a payload without a manifest is refused and the state is untouched.
            let empty = base.join("payload-without-manifest");
            fs::create_dir_all(&empty).unwrap();
            let missing = write_installed_state(&csgo, &empty, "v1.4.6").unwrap_err();
            assert_eq!(missing.code, "E1301");
            assert!(
                missing.detail.contains("manifest"),
                "{}",
                missing.detail
            );
            assert_eq!(fs::read(installed_state_path()).unwrap(), before);
            println!(
                "task4_failure: invalid_tag={} missing_manifest={}",
                invalid.code, missing.code
            );
        });
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn release_info_compares_the_installed_tag_with_semver() {
        let (base, ()) = with_state_root("release-info-update", |_base| {
            let state = app_storage::root().unwrap();
            fs::write(
                state.join(INSTALLED_STATE_FILE),
                serde_json::json!({
                    "schema_version": 1,
                    "upstream_tag": "v1.4.4",
                    "upstream_source": "api",
                    "upstream_installed_at": 0,
                    "la_version": "1.5.0",
                    "la_installed_at": 0,
                    "target": "C:/game/csgo",
                    "upstream_panel_exe": null,
                })
                .to_string(),
            )
            .unwrap();
            let release = |tag: &str| UpstreamRelease {
                tag: tag.into(),
                asset_url: "https://github.com/ed0ard/CS2-Bot-Improver/releases/download/v1.4.5/CS2BotImprover.zip".into(),
                size: 1024,
                digest: None,
                from_api: true,
            };
            assert!(info_from(release("v1.4.5"), None).unwrap().update_available);
            assert!(!info_from(release("v1.4.4"), None).unwrap().update_available);
            // A tag that is not SemVer falls back to string inequality.
            assert!(info_from(release("latest-build"), None).unwrap().update_available);
        });
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn task4_manual_qa_dump() {
        let (base, ()) = with_state_root("task4-manual-qa", |base| {
            let payload = installed_state_payload(base);
            let csgo = base.join("csgo");
            fs::create_dir_all(&csgo).unwrap();
            write_installed_state(&csgo, &payload, "v1.4.5").unwrap();

            let bytes = fs::read(installed_state_path()).unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(doc["upstream_tag"].as_str(), Some("v1.4.5"));
            if let Ok(dump) = std::env::var("QA_DUMP") {
                fs::write(&dump, &bytes).unwrap();
                println!(
                    "task4_manual_qa_dump: wrote {} bytes to {} (upstream_tag={})",
                    bytes.len(),
                    dump,
                    doc["upstream_tag"].as_str().unwrap()
                );
            } else {
                println!("task4_manual_qa_dump: QA_DUMP unset, skipped dump");
            }
        });
        fs::remove_dir_all(base).unwrap();
    }
}
