//! Self-update subcommand (`rebar update`) backed by GitHub Releases.
//!
//! Fetches release metadata and prebuilt binaries using system `curl` (with `gh` CLI
//! fallback for private repositories), verifies downloaded binaries fail-closed against
//! `checksums.sha256` using [`sha2::Sha256`], atomically replaces the executable via a
//! same-directory rename, and optionally runs `<new-rebar> install` to refresh embedded
//! harness rules and plugins.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};

use crate::types::{RebarError, RebarResult};

/// Default GitHub repository slug (`owner/repo`) for official Rebar releases.
pub const DEFAULT_REPO: &str = "jonpage0/rebar";

/// Current crate version embedded at compile time.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Environment variable overriding the release repository slug.
pub const REPO_ENV_VAR: &str = "REBAR_REPO";

/// Environment variable overriding the release download base URL (useful for mirrors and tests).
pub const RELEASE_BASE_URL_ENV_VAR: &str = "REBAR_RELEASE_BASE_URL";

/// Environment variable overriding the detected target triple (e.g. `darwin-arm64`).
pub const TARGET_ENV_VAR: &str = "REBAR_TARGET";

/// Whether `rebar update` only checks for a newer release or applies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateMode {
    /// Query release metadata only; do not download binaries or modify disk.
    Check,
    /// Download, verify SHA-256, replace binary, and refresh harnesses unless binary-only.
    #[default]
    Apply,
}

/// Whether `rebar update` refreshes installed harness configs after replacing the binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HarnessRefresh {
    /// Run `<updated-rebar> install` after swapping the binary.
    #[default]
    Refresh,
    /// Replace only the `rebar` binary.
    BinaryOnly,
}

/// Options controlling [`run_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOptions {
    /// Requested release version or tag (`None` means `latest`).
    pub version: Option<String>,
    /// GitHub `owner/repo` slug.
    pub repo: String,
    /// Optional explicit directory where the `rebar` binary should be written.
    pub bin_dir: Option<PathBuf>,
    /// Optional override for the release download base URL (supports `file://` and `https://`).
    pub release_base_url: Option<String>,
    /// Optional target triple override (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`).
    pub target_override: Option<String>,
    /// Check-only vs apply mode.
    pub mode: UpdateMode,
    /// Reinstall even when the target version is already installed or older.
    pub force: bool,
    /// Whether to invoke `<updated-rebar> install` after replacing the binary.
    pub harness_refresh: HarnessRefresh,
    /// Whether `<updated-rebar> install` should emit JSON (for `rebar update --json`).
    pub json_install_output: bool,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            version: None,
            repo: std::env::var(REPO_ENV_VAR)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_REPO.to_string()),
            bin_dir: None,
            release_base_url: std::env::var(RELEASE_BASE_URL_ENV_VAR)
                .ok()
                .filter(|s| !s.trim().is_empty()),
            target_override: std::env::var(TARGET_ENV_VAR)
                .ok()
                .filter(|s| !s.trim().is_empty()),
            mode: UpdateMode::Apply,
            force: false,
            harness_refresh: HarnessRefresh::Refresh,
            json_install_output: false,
        }
    }
}

/// High-level outcome of [`run_update`].
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    /// Installed version already matches or exceeds the target release.
    UpToDate,
    /// A newer (or explicitly requested) release is available (`--check` mode).
    UpdateAvailable,
    /// Binary was downloaded, verified, and atomically installed.
    Updated,
}

/// Structured report returned by [`run_update`].
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UpdateReport {
    pub status: UpdateStatus,
    pub current_version: String,
    pub target_version: String,
    pub tag: String,
    pub repo: String,
    pub target_platform: String,
    pub destination: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub harnesses_refreshed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_report: Option<Value>,
    pub message: String,
}

/// Lightweight SemVer parser covering `MAJOR.MINOR.PATCH` and optional `-prerelease`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

impl SemVer {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        // Strip optional `+build` metadata before comparing precedence.
        let without_build = trimmed.split('+').next()?;
        let (core, prerelease) = match without_build.split_once('-') {
            Some((c, pre)) if !pre.is_empty() => (c, Some(pre.to_string())),
            Some(_) => return None,
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Detect the release platform label matching `.github/workflows/release.yml`.
///
/// # Errors
///
/// Returns [`RebarError::Unavailable`] when running on an unsupported OS/architecture
/// or when `override_target` is not one of the four published platform labels.
pub fn resolve_target_platform(override_target: Option<&str>) -> RebarResult<String> {
    let target = match override_target {
        Some(t) => t.trim().to_string(),
        None => {
            let os = match std::env::consts::OS {
                "macos" => "darwin",
                "linux" => "linux",
                other => {
                    return Err(RebarError::Unavailable(format!(
                        "unsupported OS for prebuilt releases: {other} (supported: darwin-arm64, darwin-x64, linux-x64, linux-arm64)"
                    )));
                }
            };
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                "x86_64" => "x64",
                other => {
                    return Err(RebarError::Unavailable(format!(
                        "unsupported architecture for prebuilt releases: {other} (supported: darwin-arm64, darwin-x64, linux-x64, linux-arm64)"
                    )));
                }
            };
            format!("{os}-{arch}")
        }
    };

    match target.as_str() {
        "darwin-arm64" | "darwin-x64" | "linux-x64" | "linux-arm64" => Ok(target),
        _ => Err(RebarError::InvalidInput(format!(
            "unsupported target platform '{target}' (expected one of: darwin-arm64, darwin-x64, linux-x64, linux-arm64)"
        ))),
    }
}

/// Validate a GitHub `owner/repo` slug.
fn validate_repo_slug(repo: &str) -> RebarResult<&str> {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(RebarError::InvalidInput(format!(
            "invalid repository slug '{trimmed}' (expected owner/repo)"
        )));
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.contains('/')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !valid_part(owner) || !valid_part(name) {
        return Err(RebarError::InvalidInput(format!(
            "invalid repository slug '{trimmed}' (expected owner/repo)"
        )));
    }
    Ok(trimmed)
}

/// Normalize a user-supplied version/tag string into `(version, tag)`.
fn normalize_version_and_tag(raw: &str) -> RebarResult<(String, String)> {
    let trimmed = raw.trim();
    let version = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return Err(RebarError::InvalidInput(format!(
            "invalid release version '{raw}'"
        )));
    }
    Ok((version.to_string(), format!("v{version}")))
}

/// Look up the expected 64-character lowercase SHA-256 hex digest for `asset_name`
/// inside a standard `checksums.sha256` file.
///
/// # Errors
///
/// Returns [`RebarError::External`] if the asset is missing or its digest is malformed.
pub fn lookup_sha256(checksums_text: &str, asset_name: &str) -> RebarResult<String> {
    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file) = parts.next() else {
            continue;
        };
        let normalized_file = file
            .strip_prefix('*')
            .unwrap_or(file)
            .strip_prefix("./")
            .unwrap_or(file);
        if normalized_file == asset_name {
            let lower = hash.to_ascii_lowercase();
            if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(RebarError::External(format!(
                    "malformed SHA-256 entry for {asset_name} in checksums.sha256"
                )));
            }
            return Ok(lower);
        }
    }
    Err(RebarError::External(format!(
        "checksums.sha256 is missing an entry for {asset_name}"
    )))
}

/// Compute the lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Determine the binary path that `rebar update` will replace.
fn resolve_destination_path(bin_dir: Option<&Path>) -> RebarResult<PathBuf> {
    if let Some(dir) = bin_dir {
        return Ok(dir.join(binary_filename()));
    }
    let exe = std::env::current_exe().map_err(|err| {
        RebarError::Internal(format!(
            "could not determine current rebar executable: {err}"
        ))
    })?;
    let exe_str = exe.to_string_lossy();
    if exe_str.contains("/Cellar/") || exe_str.contains("\\Cellar\\") {
        return Err(RebarError::Unavailable(format!(
            "rebar appears to be managed by Homebrew ({}); run `brew upgrade rebar` or pass --bin-dir <DIR>",
            exe.display()
        )));
    }
    Ok(exe)
}

const fn binary_filename() -> &'static str {
    if cfg!(windows) {
        "rebar.exe"
    } else {
        "rebar"
    }
}

fn github_token_from_env() -> Option<String> {
    std::env::var("GH_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("GITHUB_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
}

fn find_curl() -> RebarResult<PathBuf> {
    which::which("curl").map_err(|_| {
        RebarError::Unavailable("`curl` is required on PATH to download Rebar releases".to_string())
    })
}

fn find_gh() -> Option<PathBuf> {
    which::which("gh").ok()
}

fn curl_download_bytes(url: &str, headers: &[(&str, String)]) -> RebarResult<Vec<u8>> {
    let curl = find_curl()?;
    let mut cmd = Command::new(curl);
    cmd.args(["-fsSL", "--retry", "3"]);
    for (name, value) in headers {
        cmd.arg("-H").arg(format!("{name}: {value}"));
    }
    cmd.arg(url);
    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RebarError::External(format!(
            "curl failed for {url}: {}",
            if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            }
        )));
    }
    Ok(output.stdout)
}

fn file_url_to_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://localhost/") {
        return Some(PathBuf::from(format!("/{rest}")));
    }
    if let Some(rest) = url.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    None
}

fn download_from_base_url(base_url: &str, filename: &str) -> RebarResult<Vec<u8>> {
    let trimmed = base_url.trim_end_matches('/');
    let full_url = format!("{trimmed}/{filename}");
    if let Some(path) = file_url_to_path(&full_url) {
        return fs::read(&path).map_err(|err| {
            RebarError::NotFound(format!(
                "release asset not found at {}: {err}",
                path.display()
            ))
        });
    }
    curl_download_bytes(
        &full_url,
        &[("User-Agent", format!("rebar/{CURRENT_VERSION}"))],
    )
}

#[derive(Debug, Clone)]
struct ReleaseMetadata {
    tag: String,
    version: String,
    release_json: Option<Value>,
}

fn fetch_github_release_json(
    repo: &str,
    tag: Option<&str>,
    token: Option<&str>,
) -> RebarResult<Value> {
    let api_url = match tag {
        Some(t) => format!("https://api.github.com/repos/{repo}/releases/tags/{t}"),
        None => format!("https://api.github.com/repos/{repo}/releases/latest"),
    };
    let mut headers = vec![
        ("Accept", "application/vnd.github+json".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        ("User-Agent", format!("rebar/{CURRENT_VERSION}")),
    ];
    if let Some(tok) = token {
        headers.push(("Authorization", format!("Bearer {tok}")));
    }
    let body = curl_download_bytes(&api_url, &headers)?;
    serde_json::from_slice::<Value>(&body).map_err(RebarError::from)
}

fn resolve_release_metadata(
    repo: &str,
    requested_version: Option<&str>,
    release_base_url: Option<&str>,
    token: Option<&str>,
) -> RebarResult<ReleaseMetadata> {
    if let Some(req) = requested_version {
        if !req.eq_ignore_ascii_case("latest") {
            let (version, tag) = normalize_version_and_tag(req)?;
            return Ok(ReleaseMetadata {
                tag,
                version,
                release_json: None,
            });
        }
    }

    if let Some(base_url) = release_base_url {
        let trimmed = base_url.trim_end_matches('/');
        let latest_url = format!("{trimmed}/latest.txt");
        if let Some(path) = file_url_to_path(&latest_url) {
            if path.is_file() {
                let raw = fs::read_to_string(&path)?;
                let (version, tag) = normalize_version_and_tag(&raw)?;
                return Ok(ReleaseMetadata {
                    tag,
                    version,
                    release_json: None,
                });
            }
        }
        return Err(RebarError::InvalidInput(
            "--version is required when using REBAR_RELEASE_BASE_URL (unless latest.txt exists)"
                .to_string(),
        ));
    }

    match fetch_github_release_json(repo, None, token) {
        Ok(json) => {
            let tag_raw = json
                .get("tag_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RebarError::External(format!(
                        "GitHub latest release response for {repo} is missing tag_name"
                    ))
                })?;
            let (version, tag) = normalize_version_and_tag(tag_raw)?;
            Ok(ReleaseMetadata {
                tag,
                version,
                release_json: Some(json),
            })
        }
        Err(curl_err) => {
            if let Some(gh) = find_gh() {
                let output = Command::new(gh)
                    .args([
                        "release", "view", "--repo", repo, "--json", "tagName", "--jq", ".tagName",
                    ])
                    .output()?;
                if output.status.success() {
                    let raw = String::from_utf8_lossy(&output.stdout);
                    let (version, tag) = normalize_version_and_tag(&raw)?;
                    return Ok(ReleaseMetadata {
                        tag,
                        version,
                        release_json: None,
                    });
                }
            }
            Err(RebarError::External(format!(
                "failed to resolve latest release for {repo}: {curl_err} (if {repo} is private, authenticate with `gh auth login` or set GH_TOKEN)"
            )))
        }
    }
}

fn find_asset_api_url(release_json: &Value, asset_name: &str) -> Option<String> {
    release_json
        .get("assets")
        .and_then(Value::as_array)?
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(asset_name))
        .and_then(|asset| asset.get("url").and_then(Value::as_str))
        .map(ToString::to_string)
}

fn download_release_pair(
    repo: &str,
    meta: &ReleaseMetadata,
    asset_name: &str,
    release_base_url: Option<&str>,
    token: Option<&str>,
) -> RebarResult<(String, Vec<u8>)> {
    if let Some(base_url) = release_base_url {
        let checksums_bytes = download_from_base_url(base_url, "checksums.sha256")?;
        let checksums = String::from_utf8(checksums_bytes).map_err(|err| {
            RebarError::External(format!("checksums.sha256 is not valid UTF-8: {err}"))
        })?;
        let binary = download_from_base_url(base_url, asset_name)?;
        return Ok((checksums, binary));
    }

    // 1. Public direct download (fastest path when repo is public).
    let public_base = format!("https://github.com/{repo}/releases/download/{}", meta.tag);
    let ua = [("User-Agent", format!("rebar/{CURRENT_VERSION}"))];
    if let Ok(checksums_bytes) =
        curl_download_bytes(&format!("{public_base}/checksums.sha256"), &ua)
    {
        if let Ok(binary) = curl_download_bytes(&format!("{public_base}/{asset_name}"), &ua) {
            let checksums = String::from_utf8(checksums_bytes).map_err(|err| {
                RebarError::External(format!("checksums.sha256 is not valid UTF-8: {err}"))
            })?;
            return Ok((checksums, binary));
        }
    }

    // 2. Authenticated GitHub API asset download (works on private repos with GH_TOKEN).
    if let Some(tok) = token {
        let json = match &meta.release_json {
            Some(existing) => existing.clone(),
            None => fetch_github_release_json(repo, Some(&meta.tag), Some(tok))?,
        };
        let checksums_url = find_asset_api_url(&json, "checksums.sha256").ok_or_else(|| {
            RebarError::NotFound(format!("release {} is missing checksums.sha256", meta.tag))
        })?;
        let asset_url = find_asset_api_url(&json, asset_name).ok_or_else(|| {
            RebarError::NotFound(format!(
                "release {} is missing asset {asset_name}",
                meta.tag
            ))
        })?;
        let api_headers = [
            ("Authorization", format!("Bearer {tok}")),
            ("Accept", "application/octet-stream".to_string()),
            ("X-GitHub-Api-Version", "2022-11-28".to_string()),
            ("User-Agent", format!("rebar/{CURRENT_VERSION}")),
        ];
        let checksums_bytes = curl_download_bytes(&checksums_url, &api_headers)?;
        let checksums = String::from_utf8(checksums_bytes).map_err(|err| {
            RebarError::External(format!("checksums.sha256 is not valid UTF-8: {err}"))
        })?;
        let binary = curl_download_bytes(&asset_url, &api_headers)?;
        return Ok((checksums, binary));
    }

    // 3. Fallback to `gh release download` (works on private repos with `gh auth login`).
    if let Some(gh) = find_gh() {
        let tmp_dir = TempDir::new()?;
        let output = Command::new(gh)
            .args([
                "release",
                "download",
                &meta.tag,
                "--repo",
                repo,
                "--pattern",
                asset_name,
                "--pattern",
                "checksums.sha256",
                "--dir",
            ])
            .arg(tmp_dir.path())
            .arg("--clobber")
            .output()?;
        if output.status.success() {
            let checksums = fs::read_to_string(tmp_dir.path().join("checksums.sha256"))?;
            let binary = fs::read(tmp_dir.path().join(asset_name))?;
            return Ok((checksums, binary));
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(RebarError::External(format!(
            "failed to download release {} ({asset_name}) via gh: {stderr}",
            meta.tag
        )));
    }

    Err(RebarError::External(format!(
        "failed to download release {} ({asset_name}) from {repo}; if the repository is private, run `gh auth login` or set GH_TOKEN",
        meta.tag
    )))
}

/// Atomically replace `dest_path` using a temporary file in the same directory so the
/// running executable's inode is never overwritten in place.
fn atomic_install_binary(dest_path: &Path, binary_bytes: &[u8]) -> RebarResult<()> {
    let parent = dest_path.parent().ok_or_else(|| {
        RebarError::InvalidInput(format!(
            "cannot determine parent directory for {}",
            dest_path.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    let mut staged = NamedTempFile::new_in(parent)?;
    staged.write_all(binary_bytes)?;
    staged.flush()?;
    staged.as_file().sync_all()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755))?;
    }

    staged.persist(dest_path).map_err(|err| {
        RebarError::Io(std::io::Error::new(
            err.error.kind(),
            format!("failed to replace {}: {}", dest_path.display(), err.error),
        ))
    })?;
    Ok(())
}

/// Decide whether the requested update should proceed or report `UpToDate`.
fn should_skip_as_up_to_date(
    current: &str,
    target: &str,
    pinned_version: bool,
    force: bool,
) -> bool {
    if force {
        return false;
    }
    if current == target {
        return true;
    }
    if pinned_version {
        return false;
    }
    match (SemVer::parse(current), SemVer::parse(target)) {
        (Some(cur), Some(tgt)) => tgt <= cur,
        _ => false,
    }
}

/// Execute `rebar update` with the provided [`UpdateOptions`].
///
/// # Errors
///
/// Returns a [`RebarError`] when arguments are invalid, release lookup or download fails,
/// SHA-256 verification fails, the destination binary cannot be replaced, or post-update
/// harness refresh returns a non-zero exit status.
pub fn run_update(options: &UpdateOptions) -> RebarResult<UpdateReport> {
    let repo = validate_repo_slug(&options.repo)?.to_string();
    let target_platform = resolve_target_platform(options.target_override.as_deref())?;
    let destination = resolve_destination_path(options.bin_dir.as_deref())?;
    let token = github_token_from_env();

    let pinned_version = options
        .version
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty() && !v.eq_ignore_ascii_case("latest"));

    let meta = resolve_release_metadata(
        &repo,
        options.version.as_deref(),
        options.release_base_url.as_deref(),
        token.as_deref(),
    )?;

    if should_skip_as_up_to_date(
        CURRENT_VERSION,
        &meta.version,
        pinned_version,
        options.force,
    ) {
        let message = if CURRENT_VERSION == meta.version {
            format!(
                "rebar {} is already up to date (latest: {}). Pass --force to reinstall.",
                CURRENT_VERSION, meta.tag
            )
        } else {
            format!(
                "rebar {} is newer than latest release {} ({}). Pass --force or --version {} to install it.",
                CURRENT_VERSION, meta.tag, meta.version, meta.tag
            )
        };
        return Ok(UpdateReport {
            status: UpdateStatus::UpToDate,
            current_version: CURRENT_VERSION.to_string(),
            target_version: meta.version,
            tag: meta.tag,
            repo,
            target_platform,
            destination,
            sha256: None,
            harnesses_refreshed: false,
            install_output: None,
            install_report: None,
            message,
        });
    }

    if options.mode == UpdateMode::Check {
        let message = format!(
            "Update available: rebar {} -> {} ({}). Run `rebar update` to install.",
            CURRENT_VERSION, meta.version, meta.tag
        );
        return Ok(UpdateReport {
            status: UpdateStatus::UpdateAvailable,
            current_version: CURRENT_VERSION.to_string(),
            target_version: meta.version,
            tag: meta.tag,
            repo,
            target_platform,
            destination,
            sha256: None,
            harnesses_refreshed: false,
            install_output: None,
            install_report: None,
            message,
        });
    }

    let asset_name = format!("rebar-{}-{target_platform}", meta.version);
    let (checksums, binary_bytes) = download_release_pair(
        &repo,
        &meta,
        &asset_name,
        options.release_base_url.as_deref(),
        token.as_deref(),
    )?;

    let expected_sha = lookup_sha256(&checksums, &asset_name)?;
    let actual_sha = sha256_hex(&binary_bytes);
    if actual_sha != expected_sha {
        return Err(RebarError::External(format!(
            "SHA-256 mismatch for {asset_name}: expected {expected_sha}, got {actual_sha}"
        )));
    }

    atomic_install_binary(&destination, &binary_bytes)?;

    let mut harnesses_refreshed = false;
    let mut install_output = None;
    let mut install_report = None;
    if options.harness_refresh == HarnessRefresh::Refresh {
        let mut cmd = Command::new(&destination);
        cmd.arg("install");
        if options.json_install_output {
            cmd.arg("--json");
        }
        let output = cmd.output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(RebarError::External(format!(
                "updated binary at {} to {}, but `rebar install` failed: {detail}",
                destination.display(),
                meta.tag
            )));
        }
        harnesses_refreshed = true;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if options.json_install_output {
            install_report = serde_json::from_str::<Value>(&stdout).ok();
        }
        if !stdout.is_empty() {
            install_output = Some(stdout);
        }
    }

    let message = if harnesses_refreshed {
        format!(
            "Updated rebar {} -> {} at {} (SHA-256 verified) and refreshed installed harnesses.",
            CURRENT_VERSION,
            meta.version,
            destination.display()
        )
    } else {
        format!(
            "Updated rebar {} -> {} at {} (SHA-256 verified; skipped harness refresh).",
            CURRENT_VERSION,
            meta.version,
            destination.display()
        )
    };

    Ok(UpdateReport {
        status: UpdateStatus::Updated,
        current_version: CURRENT_VERSION.to_string(),
        target_version: meta.version,
        tag: meta.tag,
        repo,
        target_platform,
        destination,
        sha256: Some(actual_sha),
        harnesses_refreshed,
        install_output,
        install_report,
        message,
    })
}

/// Format an [`UpdateReport`] for terminal output.
#[must_use]
pub fn format_update_report(report: &UpdateReport) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "{}", report.message);
    if let Some(sha) = &report.sha256 {
        let _ = writeln!(&mut out, "  sha256: {sha}");
    }
    if let Some(install_out) = &report.install_output {
        if !install_out.is_empty() {
            let _ = writeln!(&mut out);
            let _ = writeln!(&mut out, "{install_out}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_release_dir(
        dir: &Path,
        version: &str,
        target: &str,
        payload: &[u8],
        corrupt_checksum: bool,
    ) -> String {
        let asset_name = format!("rebar-{version}-{target}");
        fs::write(dir.join(&asset_name), payload).expect("write fake release asset");
        let sha = if corrupt_checksum {
            "0".repeat(64)
        } else {
            sha256_hex(payload)
        };
        let checksums = format!("{sha}  {asset_name}\n");
        fs::write(dir.join("checksums.sha256"), checksums).expect("write fake checksums");
        fs::write(dir.join("latest.txt"), format!("v{version}\n")).expect("write latest.txt");
        format!("file://{}", dir.display())
    }

    #[test]
    fn semver_ordering_handles_stable_and_prerelease() {
        let v040 = SemVer::parse("0.4.0").expect("parse 0.4.0");
        let v041 = SemVer::parse("v0.4.1").expect("parse v0.4.1");
        let v050_rc1 = SemVer::parse("0.5.0-rc.1").expect("parse rc.1");
        let v050_rc2 = SemVer::parse("0.5.0-rc.2").expect("parse rc.2");
        let v050 = SemVer::parse("0.5.0").expect("parse 0.5.0");

        assert!(v040 < v041);
        assert!(v041 < v050_rc1);
        assert!(v050_rc1 < v050_rc2);
        assert!(v050_rc2 < v050);
    }

    #[test]
    fn lookup_sha256_parses_standard_and_binary_mode_lines() {
        let hash = "a".repeat(64);
        let text = format!(
            "# comment\n\n{}  *./rebar-0.5.0-darwin-arm64\n",
            hash.to_uppercase()
        );
        assert_eq!(
            lookup_sha256(&text, "rebar-0.5.0-darwin-arm64").expect("lookup"),
            hash
        );
        assert!(lookup_sha256(&text, "rebar-0.5.0-linux-x64").is_err());
    }

    #[test]
    fn validate_repo_and_version_reject_malformed_inputs() {
        assert!(validate_repo_slug("jonpage0/rebar").is_ok());
        assert!(validate_repo_slug("not-a-slug").is_err());
        assert!(validate_repo_slug("a/b/c").is_err());
        assert!(validate_repo_slug("../evil").is_err());

        assert_eq!(
            normalize_version_and_tag("0.5.0").expect("0.5.0"),
            ("0.5.0".to_string(), "v0.5.0".to_string())
        );
        assert_eq!(
            normalize_version_and_tag("v0.5.0-rc.1").expect("v0.5.0-rc.1"),
            ("0.5.0-rc.1".to_string(), "v0.5.0-rc.1".to_string())
        );
        assert!(normalize_version_and_tag("").is_err());
        assert!(normalize_version_and_tag("../bad").is_err());
    }

    #[test]
    fn update_check_and_apply_work_against_file_release_mirror() {
        let release_dir = TempDir::new().expect("release dir");
        let bin_dir = TempDir::new().expect("bin dir");
        let target = resolve_target_platform(None).expect("host target");
        let payload = b"#!/bin/sh\necho 'fake-rebar 9.9.9'\n";
        let base_url = write_fake_release_dir(release_dir.path(), "9.9.9", &target, payload, false);

        // 1. Check mode reports UpdateAvailable without creating destination file.
        let check_opts = UpdateOptions {
            version: None,
            repo: DEFAULT_REPO.to_string(),
            bin_dir: Some(bin_dir.path().to_path_buf()),
            release_base_url: Some(base_url.clone()),
            target_override: Some(target.clone()),
            mode: UpdateMode::Check,
            force: false,
            harness_refresh: HarnessRefresh::BinaryOnly,
            json_install_output: false,
        };
        let check_report = run_update(&check_opts).expect("check update");
        assert_eq!(check_report.status, UpdateStatus::UpdateAvailable);
        assert_eq!(check_report.target_version, "9.9.9");
        assert!(!bin_dir.path().join(binary_filename()).exists());

        // 2. Apply mode verifies SHA-256 and installs atomically.
        let apply_opts = UpdateOptions {
            mode: UpdateMode::Apply,
            ..check_opts
        };
        let apply_report = run_update(&apply_opts).expect("apply update");
        assert_eq!(apply_report.status, UpdateStatus::Updated);
        assert_eq!(
            apply_report.sha256.as_deref(),
            Some(sha256_hex(payload).as_str())
        );
        assert_eq!(
            fs::read(bin_dir.path().join(binary_filename())).expect("read installed binary"),
            payload
        );
    }

    #[test]
    fn update_fails_closed_on_sha256_mismatch_without_touching_existing_binary() {
        let release_dir = TempDir::new().expect("release dir");
        let bin_dir = TempDir::new().expect("bin dir");
        let target = resolve_target_platform(None).expect("host target");
        let existing = b"original-good-binary";
        fs::write(bin_dir.path().join(binary_filename()), existing).expect("seed existing binary");

        let base_url =
            write_fake_release_dir(release_dir.path(), "9.9.9", &target, b"tampered", true);
        let opts = UpdateOptions {
            version: Some("9.9.9".to_string()),
            repo: DEFAULT_REPO.to_string(),
            bin_dir: Some(bin_dir.path().to_path_buf()),
            release_base_url: Some(base_url),
            target_override: Some(target),
            mode: UpdateMode::Apply,
            force: true,
            harness_refresh: HarnessRefresh::BinaryOnly,
            json_install_output: false,
        };
        let err = run_update(&opts).expect_err("must fail on checksum mismatch");
        assert!(err.to_string().contains("SHA-256 mismatch"), "err={err}");
        assert_eq!(
            fs::read(bin_dir.path().join(binary_filename())).expect("existing binary preserved"),
            existing
        );
    }

    #[test]
    fn update_reports_up_to_date_when_latest_matches_current_unless_forced() {
        let release_dir = TempDir::new().expect("release dir");
        let bin_dir = TempDir::new().expect("bin dir");
        let target = resolve_target_platform(None).expect("host target");
        let base_url = write_fake_release_dir(
            release_dir.path(),
            CURRENT_VERSION,
            &target,
            b"same-version-payload",
            false,
        );

        let opts = UpdateOptions {
            version: None,
            repo: DEFAULT_REPO.to_string(),
            bin_dir: Some(bin_dir.path().to_path_buf()),
            release_base_url: Some(base_url),
            target_override: Some(target),
            mode: UpdateMode::Apply,
            force: false,
            harness_refresh: HarnessRefresh::BinaryOnly,
            json_install_output: false,
        };
        let report = run_update(&opts).expect("up-to-date check");
        assert_eq!(report.status, UpdateStatus::UpToDate);
        assert!(!bin_dir.path().join(binary_filename()).exists());

        let forced = run_update(&UpdateOptions {
            force: true,
            ..opts
        })
        .expect("forced reinstall");
        assert_eq!(forced.status, UpdateStatus::Updated);
        assert!(bin_dir.path().join(binary_filename()).exists());
    }

    #[test]
    fn update_invokes_new_binary_install_when_harness_refresh_enabled() {
        let release_dir = TempDir::new().expect("release dir");
        let bin_dir = TempDir::new().expect("bin dir");
        let target = resolve_target_platform(None).expect("host target");
        // Fake new binary that outputs JSON when invoked with `install --json`.
        let payload = b"#!/bin/sh\nif [ \"$1\" = \"install\" ] && [ \"$2\" = \"--json\" ]; then\n  printf '{\"ok\":true,\"refreshed\":4}\\n'\n  exit 0\nfi\necho 'install ok'\n";
        let base_url = write_fake_release_dir(release_dir.path(), "9.9.9", &target, payload, false);

        let opts = UpdateOptions {
            version: Some("9.9.9".to_string()),
            repo: DEFAULT_REPO.to_string(),
            bin_dir: Some(bin_dir.path().to_path_buf()),
            release_base_url: Some(base_url),
            target_override: Some(target),
            mode: UpdateMode::Apply,
            force: false,
            harness_refresh: HarnessRefresh::Refresh,
            json_install_output: true,
        };
        let report = run_update(&opts).expect("update + install refresh");
        assert_eq!(report.status, UpdateStatus::Updated);
        assert!(report.harnesses_refreshed);
        assert_eq!(
            report.install_report,
            Some(serde_json::json!({ "ok": true, "refreshed": 4 }))
        );
    }
}
