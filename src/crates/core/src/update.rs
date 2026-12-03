//! Application-level update checks and downloads from GitHub Releases.
//!
//! This module owns version comparison, release validation, source selection and
//! the download lifecycle. Installation is coordinated by the client through the
//! official Inno Setup package; nothing here starts elevated processes.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};

pub const REPOSITORY: &str = "Nexvian-eeg/Foldvia";
pub const PROJECT_URL: &str = "https://github.com/Nexvian-eeg/Foldvia";
pub const RELEASES_URL: &str = "https://github.com/Nexvian-eeg/Foldvia/releases";
/// Portable archive kept on the release page; not used by in-app updates.
pub const WINDOWS_ASSET: &str = "Foldvia-windows-x64.zip";
/// In-app updates always install the signed Inno Setup package.
pub const UPDATE_ASSET_PREFIX: &str = "Foldvia-Setup-";
pub const UPDATE_ASSET_SUFFIX: &str = "-x64.exe";
/// Trusted release signing keys. Multiple entries allow key rotation: ship a
/// client that trusts both the old and new key, then switch the signing key.
pub const UPDATE_PUBLIC_KEYS: &[&str] =
    &["5ab2ad6ef93ee442bd1a30a78accebaa2b2a7e86dc1322abc87cb25bdf71ba11"];
const SIGNATURE_DOMAIN: &[u8] = b"foldvia-update-v1\0";
const SIGNATURE_LIMIT: u64 = 4096;
const DOWNLOAD_ATTEMPTS: usize = 3;
const LATEST_API: &str = "https://api.github.com/repos/Nexvian-eeg/Foldvia/releases/latest";
const ASSET_PREFIX: &str = "https://github.com/Nexvian-eeg/Foldvia/releases/download/";
const GH_PROXY: &str = "https://gh-proxy.org/";
const API_BODY_LIMIT: usize = 1024 * 1024;
const CHECKSUM_BODY_LIMIT: usize = 64 * 1024;
const DOWNLOAD_LIMIT: u64 = 256 * 1024 * 1024;
const NOTES_LIMIT: usize = 12_000;
const REDIRECT_LIMIT: usize = 3;
/// Release files may redirect from GitHub to its object CDN. Never follow a
/// redirect to an unrelated host supplied by an update proxy.
const TRUSTED_REDIRECT_HOSTS: [&str; 6] = [
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
    "gh-proxy.org",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateSource {
    #[default]
    Auto,
    GitHub,
    GhProxy,
}

impl UpdateSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动选择",
            Self::GitHub => "GitHub 官方源",
            Self::GhProxy => "GH-Proxy 加速源",
        }
    }
    pub fn index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::GitHub => 1,
            Self::GhProxy => 2,
        }
    }
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Auto),
            1 => Some(Self::GitHub),
            2 => Some(Self::GhProxy),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Checking,
    UpToDate,
    NoRelease,
    Available,
    Downloading,
    Downloaded,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseView {
    pub version: String,
    pub name: String,
    pub notes: String,
    pub published: String,
    pub size: u64,
    pub asset: String,
    pub downloadable: bool,
}

#[derive(Clone, Debug)]
pub struct UpdateView {
    pub source: UpdateSource,
    pub current: String,
    pub phase: Phase,
    pub message: String,
    /// Source that served the last successful check or download.
    pub route: Option<UpdateSource>,
    pub release: Option<ReleaseView>,
    pub progress: f32,
    pub downloaded: Option<PathBuf>,
    /// SHA-256 of the verified installer; re-checked immediately before launch.
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum UpdateError {
    #[error("网络请求失败，请检查网络连接。")]
    Network,
    #[error("请求超时，请稍后重试。")]
    Timeout,
    #[error("GitHub API 请求受限，请稍后重试或选择 GH-Proxy 加速源。")]
    RateLimited,
    #[error("更新服务暂时不可用，请稍后重试。")]
    Server,
    #[error("暂无正式发布版本。")]
    NoRelease,
    #[error("更新服务返回了无效数据，已停止本次检查。")]
    InvalidResponse,
    #[error("更新包完整性校验失败，已拒绝使用。")]
    Integrity,
    #[error("更新包签名校验失败，已拒绝使用。")]
    Signature,
    #[error("更新包大小异常，已停止下载。")]
    TooLarge,
    #[error("无法写入更新文件：{0}")]
    Storage(String),
    #[error("更新模块不可用。")]
    Unavailable,
}

impl UpdateError {
    fn retryable(&self) -> bool {
        matches!(
            self,
            Self::Network | Self::Timeout | Self::RateLimited | Self::Server
        )
    }
    fn from_status(status: reqwest::StatusCode) -> Self {
        if status == reqwest::StatusCode::NOT_FOUND {
            Self::NoRelease
        } else if status == reqwest::StatusCode::FORBIDDEN
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            Self::RateLimited
        } else if status.is_server_error() {
            Self::Server
        } else {
            Self::InvalidResponse
        }
    }
    fn from_reqwest(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Network
        }
    }
}

#[derive(Clone, Debug)]
struct Endpoints {
    api: String,
    proxy: String,
    asset_prefix: String,
    supported: bool,
}

impl Endpoints {
    fn production() -> Self {
        Self {
            api: LATEST_API.into(),
            proxy: GH_PROXY.into(),
            asset_prefix: ASSET_PREFIX.into(),
            supported: cfg!(all(target_os = "windows", target_arch = "x86_64")),
        }
    }
    fn api_url(&self, source: UpdateSource) -> String {
        match source {
            UpdateSource::GitHub => self.api.clone(),
            UpdateSource::GhProxy => format!("{}{}", self.proxy, self.api),
            UpdateSource::Auto => unreachable!("auto is expanded before building a URL"),
        }
    }
    fn asset_url(&self, source: UpdateSource, official: &str) -> Result<String, UpdateError> {
        if !official.starts_with(&self.asset_prefix)
            || official.contains(['?', '#'])
            || official.chars().any(char::is_whitespace)
        {
            return Err(UpdateError::InvalidResponse);
        }
        match source {
            UpdateSource::GitHub => Ok(official.to_string()),
            UpdateSource::GhProxy => Ok(format!("{}{}", self.proxy, official)),
            UpdateSource::Auto => unreachable!("auto is expanded before building a URL"),
        }
    }
}

fn routes(source: UpdateSource) -> &'static [UpdateSource] {
    match source {
        UpdateSource::Auto => &[UpdateSource::GitHub, UpdateSource::GhProxy],
        UpdateSource::GitHub => &[UpdateSource::GitHub],
        UpdateSource::GhProxy => &[UpdateSource::GhProxy],
    }
}

/// Public URL helpers so callers never assemble provider addresses themselves.
pub fn api_url(source: UpdateSource) -> String {
    Endpoints::production().api_url(source)
}
pub fn download_url(source: UpdateSource, official: &str) -> Result<String, UpdateError> {
    Endpoints::production().asset_url(source, official)
}

fn http_client(https_only: bool) -> Result<reqwest::Client, UpdateError> {
    let redirects = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= REDIRECT_LIMIT {
            return attempt.error("too many update redirects");
        }
        let trusted = attempt.url().scheme() == "https"
            && attempt
                .url()
                .host_str()
                .is_some_and(|host| TRUSTED_REDIRECT_HOSTS.contains(&host));
        if trusted {
            attempt.follow()
        } else {
            attempt.error("untrusted update redirect")
        }
    });
    reqwest::Client::builder()
        .user_agent(format!("Foldvia/{}", crate::APP_VERSION))
        .https_only(https_only)
        .connect_timeout(Duration::from_secs(8))
        // A total timeout would abort large installer downloads; only stall
        // detection is required here.
        .read_timeout(Duration::from_secs(30))
        .redirect(redirects)
        .build()
        .map_err(|_| UpdateError::Unavailable)
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<RawAsset>,
    #[serde(default)]
    full_name: String,
}

#[derive(Deserialize)]
struct RawAsset {
    name: String,
    #[serde(default)]
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone, Debug)]
struct ReleaseInfo {
    version: semver::Version,
    name: String,
    notes: String,
    published: String,
    assets: Vec<AssetInfo>,
}

#[derive(Clone, Debug)]
struct AssetInfo {
    name: String,
    size: u64,
    url: String,
    digest: Option<String>,
}

/// The signed installer pair selected for an in-app update.
#[derive(Clone, Debug)]
struct InstallerAssets {
    package: AssetInfo,
    signature: AssetInfo,
}

impl ReleaseInfo {
    fn view(&self, assets: Option<&InstallerAssets>) -> ReleaseView {
        ReleaseView {
            version: self.version.to_string(),
            name: self.name.clone(),
            notes: self.notes.clone(),
            published: self.published.clone(),
            size: assets.map_or(0, |a| a.package.size),
            asset: assets.map_or_else(String::new, |a| a.package.name.clone()),
            downloadable: assets.is_some(),
        }
    }
    fn checksums(&self) -> Option<&AssetInfo> {
        self.assets.iter().find(|a| {
            a.name.eq_ignore_ascii_case("SHA256SUMS.txt")
                || a.name.eq_ignore_ascii_case("SHA256SUMS")
        })
    }
}

#[derive(Debug)]
struct Checked {
    release: ReleaseInfo,
    assets: Option<InstallerAssets>,
    route: UpdateSource,
}

#[derive(Debug)]
struct CheckFailure {
    error: UpdateError,
    route: UpdateSource,
}

#[derive(Debug)]
enum Outcome {
    UpToDate { route: UpdateSource },
    Available(Box<Checked>),
}

fn parse_version(tag: &str) -> Option<semver::Version> {
    let trimmed = tag.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    semver::Version::parse(trimmed).ok()
}

fn parse_digest(value: &str) -> Option<String> {
    let value = value.trim();
    let value = value
        .strip_prefix("sha256:")
        .or_else(|| value.strip_prefix("SHA256:"))?
        .to_ascii_lowercase();
    (value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())).then_some(value)
}

fn sanitize_notes(body: Option<&str>) -> String {
    let body = body.unwrap_or_default();
    let mut notes = String::with_capacity(body.len().min(NOTES_LIMIT));
    for ch in body.chars() {
        if notes.len() >= NOTES_LIMIT {
            notes.push_str("\n…");
            break;
        }
        if !ch.is_control() || ch == '\n' {
            notes.push(ch);
        }
    }
    notes
}

fn validate_release(raw: RawRelease) -> Result<ReleaseInfo, UpdateError> {
    if raw.full_name != REPOSITORY || raw.draft {
        return Err(UpdateError::InvalidResponse);
    }
    let version = parse_version(&raw.tag_name).ok_or(UpdateError::InvalidResponse)?;
    if raw.prerelease || !version.pre.is_empty() {
        return Err(UpdateError::NoRelease);
    }
    let assets = raw
        .assets
        .into_iter()
        .map(|asset| AssetInfo {
            name: asset.name,
            size: asset.size,
            url: asset.browser_download_url,
            digest: asset.digest,
        })
        .collect::<Vec<_>>();
    let name = raw
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("Foldvia {version}"));
    Ok(ReleaseInfo {
        name,
        notes: sanitize_notes(raw.body.as_deref()),
        published: raw.published_at.unwrap_or_default(),
        version,
        assets,
    })
}

fn select_assets(release: &ReleaseInfo, supported: bool) -> Option<InstallerAssets> {
    if !supported {
        return None;
    }
    let package_name = format!(
        "{UPDATE_ASSET_PREFIX}{}{UPDATE_ASSET_SUFFIX}",
        release.version
    );
    let package = release
        .assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(&package_name) && asset.size > 0)?
        .clone();
    let signature_name = format!("{package_name}.sig");
    let signature = release
        .assets
        .iter()
        .find(|asset| {
            asset.name.eq_ignore_ascii_case(&signature_name)
                && asset.size > 0
                && asset.size <= SIGNATURE_LIMIT
        })?
        .clone();
    Some(InstallerAssets { package, signature })
}

/// Parses the compiled-in release keys. A malformed entry is ignored; the unit
/// tests require at least one valid key.
fn public_keys() -> Vec<[u8; 32]> {
    UPDATE_PUBLIC_KEYS
        .iter()
        .filter_map(|key| hex::decode(key).ok()?.try_into().ok())
        .collect()
}

/// The signature binds the release version and the installer digest together,
/// so an old signed installer cannot be replayed under a newer tag.
fn signature_message(version: &str, digest: &[u8; 32]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNATURE_DOMAIN.len() + version.len() + 1 + digest.len());
    message.extend_from_slice(SIGNATURE_DOMAIN);
    message.extend_from_slice(version.as_bytes());
    message.push(0);
    message.extend_from_slice(digest);
    message
}

fn parse_signature(bytes: &[u8]) -> Option<ed25519_dalek::Signature> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let decoded = hex::decode(text).ok()?;
    let signature: [u8; 64] = decoded.try_into().ok()?;
    Some(ed25519_dalek::Signature::from_bytes(&signature))
}

fn verify_signature(
    keys: &[[u8; 32]],
    version: &str,
    digest: &[u8; 32],
    signature: Option<ed25519_dalek::Signature>,
) -> Result<(), UpdateError> {
    let signature = signature.ok_or(UpdateError::Signature)?;
    let message = signature_message(version, digest);
    keys.iter()
        .any(|key| {
            ed25519_dalek::VerifyingKey::from_bytes(key)
                .is_ok_and(|verifying| verifying.verify_strict(&message, &signature).is_ok())
        })
        .then_some(())
        .ok_or(UpdateError::Signature)
}

/// Verifies a release artifact using the same trust roots as the updater.
pub fn verify_release_digest(
    version: &str,
    digest: &[u8; 32],
    detached: &[u8],
) -> Result<(), UpdateError> {
    verify_signature(&public_keys(), version, digest, parse_signature(detached))
}

/// Re-hashes an installer immediately before it is executed. The digest was
/// covered by the release signature during download.
pub fn verify_sha256(path: &Path, expected: &str) -> Result<(), UpdateError> {
    let expected = expected.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(UpdateError::Integrity);
    }
    let mut file =
        std::fs::File::open(path).map_err(|error| UpdateError::Storage(error.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)
            .map_err(|error| UpdateError::Storage(error.to_string()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    (hex::encode(hasher.finalize()) == expected)
        .then_some(())
        .ok_or(UpdateError::Integrity)
}

/// True when `candidate` is a strictly newer stable-ish version than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, UpdateError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(UpdateError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?
    {
        if body.len() + chunk.len() > limit {
            return Err(UpdateError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn fetch_release(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    current: &semver::Version,
) -> Result<Outcome, UpdateError> {
    let response = client
        .get(endpoints.api_url(source))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?;
    if !response.status().is_success() {
        return Err(UpdateError::from_status(response.status()));
    }
    let body = read_limited(response, API_BODY_LIMIT).await?;
    let raw: RawRelease =
        serde_json::from_slice(&body).map_err(|_| UpdateError::InvalidResponse)?;
    let release = validate_release(raw)?;
    if release.version <= *current {
        return Ok(Outcome::UpToDate { route: source });
    }
    let assets = select_assets(&release, endpoints.supported);
    if let Some(assets) = &assets {
        endpoints.asset_url(source, &assets.package.url)?;
        endpoints.asset_url(source, &assets.signature.url)?;
    }
    Ok(Outcome::Available(Box::new(Checked {
        release,
        assets,
        route: source,
    })))
}

async fn check(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    current: &semver::Version,
) -> Result<Outcome, CheckFailure> {
    let mut last = CheckFailure {
        error: UpdateError::Unavailable,
        route: routes(source)[0],
    };
    for route in routes(source) {
        match fetch_release(client, endpoints, *route, current).await {
            Ok(outcome) => return Ok(outcome),
            Err(error) if error.retryable() => {
                last = CheckFailure {
                    error,
                    route: *route,
                };
            }
            Err(error) => {
                return Err(CheckFailure {
                    error,
                    route: *route,
                });
            }
        }
    }
    Err(last)
}

#[derive(Default)]
struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    fn ratio(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f64 / total as f64).clamp(0.0, 1.0) as f32
    }
}

async fn fetch_checksum(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    release: &ReleaseInfo,
    asset: &AssetInfo,
) -> Result<String, UpdateError> {
    if let Some(digest) = asset.digest.as_deref() {
        return parse_digest(digest).ok_or(UpdateError::Integrity);
    }
    let checksums = release.checksums().ok_or(UpdateError::Integrity)?;
    let url = endpoints.asset_url(source, &checksums.url)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?;
    if !response.status().is_success() {
        return Err(UpdateError::from_status(response.status()));
    }
    let body = read_limited(response, CHECKSUM_BODY_LIMIT).await?;
    let text = String::from_utf8(body).map_err(|_| UpdateError::InvalidResponse)?;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name == asset.name
            && let Some(hash) = parse_digest(hash)
        {
            return Ok(hash);
        }
    }
    Err(UpdateError::Integrity)
}

async fn fetch_signature(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    assets: &InstallerAssets,
) -> Result<ed25519_dalek::Signature, UpdateError> {
    let url = endpoints.asset_url(source, &assets.signature.url)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?;
    if !response.status().is_success() {
        return Err(UpdateError::from_status(response.status()));
    }
    let body = read_limited(response, SIGNATURE_LIMIT as usize).await?;
    parse_signature(&body).ok_or(UpdateError::Signature)
}

async fn hash_file(path: &Path) -> Result<[u8; 32], UpdateError> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|e| UpdateError::Storage(e.to_string()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

async fn remove_file(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

/// Parses `Content-Range: bytes <start>-<end>/<total>` for a resumed request.
fn parse_content_range(value: &str, expected_start: u64, size: u64) -> bool {
    let Some(rest) = value.strip_prefix("bytes ") else {
        return false;
    };
    let Some((range, total)) = rest.split_once('/') else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end), Ok(total)) = (
        start.trim().parse::<u64>(),
        end.trim().parse::<u64>(),
        total.trim().parse::<u64>(),
    ) else {
        return false;
    };
    start == expected_start && start <= end && end.checked_add(1) == Some(total) && total == size
}

/// Everything a download attempt needs beyond the route that serves it.
struct DownloadJob<'a> {
    client: &'a reqwest::Client,
    endpoints: &'a Endpoints,
    release: &'a ReleaseInfo,
    assets: &'a InstallerAssets,
    directory: &'a Path,
    progress: &'a Progress,
    keys: &'a [[u8; 32]],
}

async fn download_once(
    job: &DownloadJob<'_>,
    source: UpdateSource,
) -> Result<(PathBuf, String, UpdateSource), UpdateError> {
    let asset = &job.assets.package;
    let version = job.release.version.to_string();
    let expected = fetch_checksum(job.client, job.endpoints, source, job.release, asset).await?;
    tokio::fs::create_dir_all(job.directory)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    let final_path = job.directory.join(&asset.name);
    let part_path = job.directory.join(format!(".{}.part", asset.name));

    // Reuse a complete installer when it is still valid, so repeated checks do
    // not redownload the package.
    if let Ok(metadata) = tokio::fs::metadata(&final_path).await
        && metadata.len() == asset.size
    {
        let digest = hash_file(&final_path).await?;
        if hex::encode(digest) == expected {
            let signature = fetch_signature(job.client, job.endpoints, source, job.assets).await?;
            verify_signature(job.keys, &version, &digest, Some(signature))?;
            job.progress.done.store(asset.size, Ordering::Relaxed);
            job.progress.total.store(asset.size, Ordering::Relaxed);
            return Ok((final_path, hex::encode(digest), source));
        }
        remove_file(&final_path).await;
    }

    let mut existing = tokio::fs::metadata(&part_path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if existing >= asset.size {
        remove_file(&part_path).await;
        existing = 0;
    }

    let url = job.endpoints.asset_url(source, &asset.url)?;
    let mut request = job.client.get(url);
    if existing > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={existing}-"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?;
    let status = response.status();
    if existing > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
        let valid = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| parse_content_range(value, existing, asset.size));
        if !valid {
            remove_file(&part_path).await;
            return Err(UpdateError::Network);
        }
    } else if existing > 0 && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        remove_file(&part_path).await;
        return Err(UpdateError::Network);
    } else if existing > 0 && status.is_success() {
        // The server ignored the range request; restart from zero.
        remove_file(&part_path).await;
        existing = 0;
    }
    if !status.is_success() {
        return Err(UpdateError::from_status(status));
    }
    let remaining = asset.size - existing;
    if response
        .content_length()
        .is_some_and(|length| length != remaining)
    {
        return Err(UpdateError::TooLarge);
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/"))
    {
        remove_file(&part_path).await;
        return Err(UpdateError::InvalidResponse);
    }

    job.progress.done.store(existing, Ordering::Relaxed);
    job.progress.total.store(asset.size, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    let mut magic = [0u8; 4];
    let mut magic_len = 0usize;
    if existing > 0 {
        let mut resumed = tokio::fs::File::open(&part_path)
            .await
            .map_err(|e| UpdateError::Storage(e.to_string()))?;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = resumed
                .read(&mut buffer)
                .await
                .map_err(|e| UpdateError::Storage(e.to_string()))?;
            if read == 0 {
                break;
            }
            if magic_len < magic.len() {
                let copy = (magic.len() - magic_len).min(read);
                magic[magic_len..magic_len + copy].copy_from_slice(&buffer[..copy]);
                magic_len += copy;
            }
            hasher.update(&buffer[..read]);
        }
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&part_path)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    let mut response = response;
    let mut written = existing;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?
    {
        written = written.saturating_add(chunk.len() as u64);
        if written > DOWNLOAD_LIMIT || written > asset.size {
            remove_file(&part_path).await;
            return Err(UpdateError::TooLarge);
        }
        if magic_len < magic.len() {
            let copy = (magic.len() - magic_len).min(chunk.len());
            magic[magic_len..magic_len + copy].copy_from_slice(&chunk[..copy]);
            magic_len += copy;
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| UpdateError::Storage(e.to_string()))?;
        job.progress.done.store(written, Ordering::Relaxed);
    }
    file.flush()
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    drop(file);
    if written != asset.size || !magic.starts_with(b"MZ") {
        remove_file(&part_path).await;
        return Err(UpdateError::Integrity);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if hex::encode(digest) != expected {
        remove_file(&part_path).await;
        return Err(UpdateError::Integrity);
    }
    let signature = fetch_signature(job.client, job.endpoints, source, job.assets).await?;
    verify_signature(job.keys, &version, &digest, Some(signature))?;
    if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
        remove_file(&final_path).await;
    }
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    Ok((final_path, hex::encode(digest), source))
}

async fn download(
    job: &DownloadJob<'_>,
    source: UpdateSource,
) -> Result<(PathBuf, String, UpdateSource), UpdateError> {
    let mut last = UpdateError::Unavailable;
    for route in routes(source) {
        for attempt in 0..DOWNLOAD_ATTEMPTS {
            match download_once(job, *route).await {
                Ok(result) => return Ok(result),
                Err(error) if error.retryable() && attempt + 1 < DOWNLOAD_ATTEMPTS => {
                    last = error;
                    tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
                }
                Err(error) if error.retryable() => {
                    last = error;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Err(last)
}

/// Written before an elevated silent install starts, so the next launch can
/// distinguish a successful upgrade from a cancelled or failed one.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingUpdate {
    pub version: String,
    pub setup: PathBuf,
    pub log: PathBuf,
    pub started_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingOutcome {
    None,
    Updated { version: String },
    Failed { version: String },
}

pub fn pending_path(root: &Path) -> PathBuf {
    root.join("updates").join("pending.json")
}

pub fn write_pending(root: &Path, pending: &PendingUpdate) -> Result<(), UpdateError> {
    let path = pending_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| UpdateError::Storage(e.to_string()))?;
    }
    let data = serde_json::to_vec_pretty(pending).map_err(|_| UpdateError::InvalidResponse)?;
    let temporary = path.with_extension("json.new");
    std::fs::write(&temporary, data).map_err(|e| UpdateError::Storage(e.to_string()))?;
    std::fs::rename(&temporary, &path).map_err(|e| UpdateError::Storage(e.to_string()))
}

pub fn read_pending(root: &Path) -> Option<PendingUpdate> {
    let data = std::fs::read(pending_path(root)).ok()?;
    serde_json::from_slice(&data).ok()
}

pub fn clear_pending(root: &Path) {
    let _ = std::fs::remove_file(pending_path(root));
}

/// Deletes downloaded installers after a confirmed upgrade.
pub fn cleanup_versions(root: &Path) {
    let updates = root.join("updates");
    let Ok(entries) = std::fs::read_dir(&updates) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub fn reconcile_pending(root: &Path, current: &str) -> PendingOutcome {
    let Some(pending) = read_pending(root) else {
        return PendingOutcome::None;
    };
    let (Some(target), Some(current)) = (parse_version(&pending.version), parse_version(current))
    else {
        clear_pending(root);
        return PendingOutcome::None;
    };
    if current >= target {
        clear_pending(root);
        cleanup_versions(root);
        PendingOutcome::Updated {
            version: pending.version,
        }
    } else {
        PendingOutcome::Failed {
            version: pending.version,
        }
    }
}

enum Request {
    Check { manual: bool },
    Download,
    Cancel,
    SetSource(UpdateSource),
    SetAutomatic(bool),
    Shutdown(oneshot::Sender<()>),
}

enum Event {
    Checked {
        checked: Box<Checked>,
        manual: bool,
    },
    UpToDate {
        route: UpdateSource,
    },
    CheckFailed {
        manual: bool,
        error: UpdateError,
        route: UpdateSource,
    },
    Downloaded(Result<(PathBuf, String, UpdateSource), UpdateError>),
}

#[derive(Clone)]
pub struct Handle(mpsc::Sender<Request>);

impl Handle {
    pub fn check(&self, manual: bool) -> bool {
        self.0.try_send(Request::Check { manual }).is_ok()
    }
    pub fn download(&self) -> bool {
        self.0.try_send(Request::Download).is_ok()
    }
    pub fn cancel(&self) -> bool {
        self.0.try_send(Request::Cancel).is_ok()
    }
    pub fn set_source(&self, source: UpdateSource) -> bool {
        self.0.try_send(Request::SetSource(source)).is_ok()
    }
    pub fn set_automatic(&self, enabled: bool) -> bool {
        self.0.try_send(Request::SetAutomatic(enabled)).is_ok()
    }
    pub async fn shutdown(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.0.send(Request::Shutdown(tx)).await.is_err() {
            return false;
        }
        rx.await.is_ok()
    }
}

pub fn start(
    root: PathBuf,
    current: &str,
    source: UpdateSource,
    automatic: bool,
) -> (Handle, watch::Receiver<UpdateView>) {
    let keys = public_keys();
    assert!(!keys.is_empty(), "compiled update signing key");
    start_with(
        root,
        current,
        source,
        automatic,
        Endpoints::production(),
        true,
        keys,
    )
}

fn start_with(
    root: PathBuf,
    current: &str,
    source: UpdateSource,
    automatic: bool,
    endpoints: Endpoints,
    https_only: bool,
    keys: Vec<[u8; 32]>,
) -> (Handle, watch::Receiver<UpdateView>) {
    let view = UpdateView {
        source,
        current: current.to_string(),
        phase: Phase::Idle,
        message: String::new(),
        route: None,
        release: None,
        progress: 0.0,
        downloaded: None,
        sha256: None,
    };
    let (views, receiver) = watch::channel(view.clone());
    let (commands, requests) = mpsc::channel(8);
    tokio::spawn(
        Service {
            root,
            endpoints,
            https_only,
            keys,
            current: parse_version(current).unwrap_or_else(|| semver::Version::new(0, 0, 0)),
            automatic,
            view,
            views,
            requests,
            jobs: JoinSet::new(),
            release: None,
            assets: None,
            progress: Arc::new(Progress::default()),
            last_reported: -1.0,
        }
        .run(),
    );
    (Handle(commands), receiver)
}

struct Service {
    root: PathBuf,
    endpoints: Endpoints,
    https_only: bool,
    keys: Vec<[u8; 32]>,
    current: semver::Version,
    automatic: bool,
    view: UpdateView,
    views: watch::Sender<UpdateView>,
    requests: mpsc::Receiver<Request>,
    jobs: JoinSet<Event>,
    release: Option<ReleaseInfo>,
    assets: Option<InstallerAssets>,
    progress: Arc<Progress>,
    last_reported: f32,
}

impl Service {
    async fn run(mut self) {
        let client = match http_client(self.https_only) {
            Ok(client) => client,
            Err(error) => {
                self.view.phase = Phase::Failed;
                self.view.message = error.to_string();
                self.publish();
                return;
            }
        };
        self.publish();
        let mut ticker = tokio::time::interval(Duration::from_millis(150));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut automatic_deadline = self
            .automatic
            .then(|| tokio::time::Instant::now() + Duration::from_secs(4));
        loop {
            tokio::select! {
                request = self.requests.recv() => {
                    let Some(request) = request else { break };
                    match request {
                        Request::Shutdown(done) => {
                            self.abort_tasks();
                            let _ = done.send(());
                            return;
                        }
                        other => self.command(&client, other),
                    }
                },
                Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    match result {
                        Ok(event) => self.event(&client, event),
                        Err(error) if !error.is_cancelled() => {
                            self.view.phase = Phase::Failed;
                            self.view.message = format!("更新任务异常结束：{error}");
                        }
                        Err(_) => {}
                    }
                    self.publish();
                },
                _ = ticker.tick() => {
                    if self.view.phase == Phase::Downloading {
                        let ratio = self.progress.ratio();
                        if (ratio - self.last_reported).abs() >= 0.005 {
                            self.last_reported = ratio;
                            self.view.progress = ratio;
                            self.publish();
                        }
                    }
                    if automatic_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                        automatic_deadline = None;
                        if self.automatic && self.jobs.is_empty() {
                            self.check(&client, false);
                            self.publish();
                        }
                    }
                },
            }
        }
        self.abort_tasks();
    }

    fn publish(&self) {
        self.views.send_replace(self.view.clone());
    }

    fn abort_tasks(&mut self) {
        // An aborted task still owns its slot until JoinSet reaps it. Reusing
        // the slot sooner lets its late completion overwrite a newer attempt.
        self.jobs.abort_all();
    }

    fn command(&mut self, client: &reqwest::Client, request: Request) {
        match request {
            Request::Check { manual } => {
                if !self.jobs.is_empty() {
                    if manual {
                        self.view.message = "已有更新任务正在进行。".into();
                        self.publish();
                    }
                    return;
                }
                self.check(client, manual);
            }
            Request::Download => self.begin_download(client),
            Request::Cancel => {
                if self.view.phase != Phase::Downloading {
                    return;
                }
                self.abort_tasks();
                if let (Some(release), Some(assets)) = (self.release.as_ref(), self.assets.as_ref())
                {
                    let directory = self.root.join("updates").join(release.version.to_string());
                    let part = directory.join(format!(".{}.part", assets.package.name));
                    let _ = std::fs::remove_file(part);
                }
                self.view.phase = Phase::Available;
                self.view.progress = 0.0;
                self.view.message = "已取消下载。".into();
                self.publish();
            }
            Request::SetSource(source) => {
                self.view.source = source;
                self.publish();
            }
            Request::SetAutomatic(enabled) => {
                self.automatic = enabled;
            }
            Request::Shutdown(_) => {}
        }
    }

    fn check(&mut self, client: &reqwest::Client, manual: bool) {
        self.view.phase = Phase::Checking;
        self.view.message = if manual {
            format!("正在通过{}检查更新…", self.view.source.label())
        } else {
            String::new()
        };
        self.view.progress = 0.0;
        let client = client.clone();
        let endpoints = self.endpoints.clone();
        let source = self.view.source;
        let current = self.current.clone();
        self.jobs.spawn(async move {
            match check(&client, &endpoints, source, &current).await {
                Ok(Outcome::UpToDate { route }) => Event::UpToDate { route },
                Ok(Outcome::Available(checked)) => Event::Checked { checked, manual },
                Err(failure) => Event::CheckFailed {
                    manual,
                    error: failure.error,
                    route: failure.route,
                },
            }
        });
        self.publish();
    }

    fn begin_download(&mut self, client: &reqwest::Client) {
        let (Some(release), Some(assets)) = (self.release.clone(), self.assets.clone()) else {
            self.view.phase = Phase::Available;
            self.view.message = "当前没有可下载的更新包。".into();
            self.publish();
            return;
        };
        if !self.jobs.is_empty() {
            self.view.message = "已有更新任务正在进行。".into();
            self.publish();
            return;
        }
        self.view.phase = Phase::Downloading;
        self.view.progress = 0.0;
        self.view.message = "正在下载更新包…".into();
        self.view.downloaded = None;
        self.view.sha256 = None;
        self.progress = Arc::new(Progress::default());
        self.last_reported = -1.0;
        let client = client.clone();
        let endpoints = self.endpoints.clone();
        let source = self.view.source;
        let directory = self.root.join("updates").join(release.version.to_string());
        let progress = self.progress.clone();
        let keys = self.keys.clone();
        self.jobs.spawn(async move {
            let job = DownloadJob {
                client: &client,
                endpoints: &endpoints,
                release: &release,
                assets: &assets,
                directory: &directory,
                progress: &progress,
                keys: &keys,
            };
            Event::Downloaded(download(&job, source).await)
        });
        self.publish();
    }

    fn event(&mut self, client: &reqwest::Client, event: Event) {
        let mut auto_download = false;
        match event {
            Event::Checked { checked, manual } => {
                let checked = *checked;
                self.release = Some(checked.release.clone());
                self.assets = checked.assets.clone();
                self.view.route = Some(checked.route);
                self.view.release = Some(checked.release.view(checked.assets.as_ref()));
                self.view.phase = Phase::Available;
                self.view.progress = 0.0;
                self.view.downloaded = None;
                self.view.sha256 = None;
                self.view.message = if checked.assets.is_some() {
                    format!("发现新版本 {}。", checked.release.version)
                } else {
                    format!(
                        "发现新版本 {}，当前平台暂无自动更新包，可前往发布页面手动下载。",
                        checked.release.version
                    )
                };
                auto_download = !manual && self.automatic && checked.assets.is_some();
            }
            Event::UpToDate { route } => {
                self.view.phase = Phase::UpToDate;
                self.view.route = Some(route);
                self.view.message = format!("已是最新版本（{}）。", self.view.current);
                self.view.release = None;
                self.view.sha256 = None;
                self.release = None;
                self.assets = None;
            }
            Event::CheckFailed {
                manual,
                error,
                route,
            } => {
                self.view.route = Some(route);
                if manual || error == UpdateError::NoRelease {
                    self.view.phase = if error == UpdateError::NoRelease {
                        Phase::NoRelease
                    } else {
                        Phase::Failed
                    };
                    self.view.message = error.to_string();
                } else {
                    self.view.phase = Phase::Idle;
                    self.view.message.clear();
                }
                self.view.release = None;
                self.view.sha256 = None;
                self.release = None;
                self.assets = None;
            }
            Event::Downloaded(result) => match result {
                Ok((path, sha256, route)) => {
                    self.view.phase = Phase::Downloaded;
                    self.view.route = Some(route);
                    self.view.progress = 1.0;
                    self.view.message =
                        "更新包已下载并通过 SHA-256 与 Ed25519 校验，可以重启安装。".into();
                    self.view.downloaded = Some(path);
                    self.view.sha256 = Some(sha256);
                }
                Err(error) => {
                    self.view.phase = Phase::Available;
                    self.view.progress = 0.0;
                    self.view.message = error.to_string();
                    self.view.sha256 = None;
                }
            },
        }
        if auto_download && self.jobs.is_empty() {
            self.begin_download(client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    struct Response {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
        delay: Option<Duration>,
        location: Option<&'static str>,
        headers: Vec<(String, String)>,
    }

    impl Response {
        fn json(body: &str) -> Self {
            Self {
                status: 200,
                content_type: "application/json",
                body: body.as_bytes().to_vec(),
                delay: None,
                location: None,
                headers: Vec::new(),
            }
        }
        fn bytes(content_type: &'static str, body: Vec<u8>, delay: Option<Duration>) -> Self {
            Self {
                status: 200,
                content_type,
                body,
                delay,
                location: None,
                headers: Vec::new(),
            }
        }
        fn status(status: u16) -> Self {
            Self {
                status,
                content_type: "text/plain",
                body: Vec::new(),
                delay: None,
                location: None,
                headers: Vec::new(),
            }
        }
        fn redirect(location: &'static str) -> Self {
            Self {
                status: 302,
                content_type: "text/plain",
                body: Vec::new(),
                delay: None,
                location: Some(location),
                headers: Vec::new(),
            }
        }
        fn range(start: u64, total: u64, body: Vec<u8>) -> Self {
            Self {
                status: 206,
                content_type: "application/octet-stream",
                body,
                delay: None,
                location: None,
                headers: vec![(
                    "Content-Range".into(),
                    format!("bytes {start}-{}/{total}", total.saturating_sub(1)),
                )],
            }
        }
    }

    type Handler = Arc<dyn Fn(&str) -> Response + Send + Sync>;

    struct Fixture {
        base: String,
        endpoints: Endpoints,
        hits: Arc<Mutex<Vec<String>>>,
    }

    async fn fixture(handler: Handler) -> Fixture {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    recorded.lock().unwrap().push(path.clone());
                    let response = handler(&path);
                    let location = response
                        .location
                        .map(|value| format!("Location: {value}\r\n"))
                        .unwrap_or_default();
                    let extra = response
                        .headers
                        .iter()
                        .map(|(name, value)| format!("{name}: {value}\r\n"))
                        .collect::<String>();
                    let head = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{location}{extra}Connection: close\r\n\r\n",
                        response.status,
                        response.content_type,
                        response.body.len()
                    );
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    if let Some(delay) = response.delay {
                        for piece in response.body.chunks(4096) {
                            if socket.write_all(piece).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(delay).await;
                        }
                    } else {
                        let _ = socket.write_all(&response.body).await;
                    }
                });
            }
        });
        let endpoints = Endpoints {
            api: format!("{base}/api/latest"),
            proxy: format!("{base}/proxy/"),
            asset_prefix: format!("{base}/releases/download/"),
            supported: true,
        };
        Fixture {
            base,
            endpoints,
            hits,
        }
    }

    fn digest(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn test_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn test_public_key() -> [u8; 32] {
        test_key().verifying_key().to_bytes()
    }

    fn signature_hex(key: &ed25519_dalek::SigningKey, version: &str, body: &[u8]) -> String {
        use ed25519_dalek::Signer;
        let digest: [u8; 32] = Sha256::digest(body).into();
        hex::encode(key.sign(&signature_message(version, &digest)).to_bytes())
    }

    fn setup_name(version: &str) -> String {
        format!("{UPDATE_ASSET_PREFIX}{version}{UPDATE_ASSET_SUFFIX}")
    }

    fn release_json(
        base: &str,
        version: &str,
        sha: &str,
        size: usize,
        signature_size: usize,
    ) -> String {
        let package = setup_name(version);
        format!(
            r#"{{
                "tag_name":"v{version}",
                "name":"Foldvia {version}",
                "body":"- 修复若干问题\n- 更新说明",
                "published_at":"2026-11-30T00:00:00Z",
                "draft":false,
                "prerelease":false,
                "full_name":"Nexvian-eeg/Foldvia",
                "assets":[
                    {{
                        "name":"{package}",
                        "size":{size},
                        "browser_download_url":"{base}/releases/download/v{version}/{package}",
                        "digest":"sha256:{sha}"
                    }},
                    {{
                        "name":"{package}.sig",
                        "size":{signature_size},
                        "browser_download_url":"{base}/releases/download/v{version}/{package}.sig"
                    }}
                ]
            }}"#
        )
    }

    /// Serves a release document whose installer and signature point at this
    /// fixture and returns the package bytes for every non-API request.
    async fn package_fixture(version: &str, body: Vec<u8>, delay: Option<Duration>) -> Fixture {
        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let body_for_handler = body.clone();
        let sha = digest(&body);
        let signature = signature_hex(&test_key(), version, &body);
        let signature_size = signature.len();
        let version = version.to_string();
        let fixture = fixture(Arc::new(move |path| {
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&release_json(
                    &base,
                    &version,
                    &sha,
                    body_for_handler.len(),
                    signature_size,
                ))
            } else if path.ends_with(".sig") {
                Response::bytes(
                    "application/octet-stream",
                    signature.clone().into_bytes(),
                    None,
                )
            } else {
                Response::bytes("application/octet-stream", body_for_handler.clone(), delay)
            }
        }))
        .await;
        *base_state.lock().unwrap() = fixture.base.clone();
        fixture
    }

    async fn run_download(
        client: &reqwest::Client,
        endpoints: &Endpoints,
        checked: &Checked,
        directory: &Path,
        progress: &Progress,
        keys: &[[u8; 32]],
    ) -> Result<(PathBuf, String, UpdateSource), UpdateError> {
        let job = DownloadJob {
            client,
            endpoints,
            release: &checked.release,
            assets: checked.assets.as_ref().expect("installer assets"),
            directory,
            progress,
            keys,
        };
        download(&job, UpdateSource::GitHub).await
    }

    #[test]
    fn version_comparison_handles_prefix_and_prerelease() {
        assert_eq!(
            parse_version("v1.2.3").unwrap(),
            semver::Version::new(1, 2, 3)
        );
        assert_eq!(
            parse_version("V0.1.0").unwrap(),
            semver::Version::new(0, 1, 0)
        );
        assert!(parse_version("1.2").is_none());
        let stable = parse_version("1.2.3").unwrap();
        let release = parse_version("1.2.4").unwrap();
        assert!(release > stable);
        assert!(!parse_version("1.2.4-rc.1").unwrap().pre.is_empty());
    }

    #[test]
    fn urls_are_centralized_and_reject_foreign_assets() {
        assert_eq!(
            api_url(UpdateSource::GitHub),
            "https://api.github.com/repos/Nexvian-eeg/Foldvia/releases/latest"
        );
        assert_eq!(
            api_url(UpdateSource::GhProxy),
            "https://gh-proxy.org/https://api.github.com/repos/Nexvian-eeg/Foldvia/releases/latest"
        );
        let official = "https://github.com/Nexvian-eeg/Foldvia/releases/download/v0.1.0/Foldvia-windows-x64.zip";
        assert_eq!(
            download_url(UpdateSource::GhProxy, official).unwrap(),
            format!("https://gh-proxy.org/{official}")
        );
        assert!(download_url(UpdateSource::GitHub, "https://example.com/foldvia.zip").is_err());
        assert!(
            download_url(
                UpdateSource::GitHub,
                "https://github.com/Nexvian-eeg/Foldvia/releases/download/v0.1.0/f.zip?x=1"
            )
            .is_err()
        );
    }

    #[test]
    fn release_view_marks_missing_asset_as_manual_download() {
        let raw = RawRelease {
            tag_name: "v2.0.0".into(),
            name: None,
            body: Some("notes".into()),
            published_at: None,
            draft: false,
            prerelease: false,
            assets: vec![],
            full_name: REPOSITORY.into(),
        };
        let release = validate_release(raw).unwrap();
        let view = release.view(None);
        assert_eq!(view.version, "2.0.0");
        assert_eq!(view.name, "Foldvia 2.0.0");
        assert!(!view.downloadable);
        assert_eq!(view.notes, "notes");
    }

    #[tokio::test]
    async fn official_and_proxy_checks_find_new_versions() {
        let body = b"MZ\x90\x00hello".to_vec();
        let fixture = package_fixture("9.9.9", body, None).await;
        let client = http_client(false).unwrap();
        for source in [UpdateSource::GitHub, UpdateSource::GhProxy] {
            let outcome = check(
                &client,
                &fixture.endpoints,
                source,
                &semver::Version::new(0, 1, 0),
            )
            .await
            .unwrap();
            let Outcome::Available(checked) = outcome else {
                panic!("expected an available release");
            };
            assert_eq!(checked.release.version.to_string(), "9.9.9");
            assert!(checked.assets.is_some());
            assert_eq!(checked.route, source);
        }
        assert!(
            fixture
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(|path| path.contains("/proxy/"))
        );
    }

    #[tokio::test]
    async fn auto_mode_falls_back_to_proxy_when_official_is_unavailable() {
        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let body = b"MZ\x90\x00hello".to_vec();
        let sha = digest(&body);
        let signature_size = signature_hex(&test_key(), "9.9.9", &body).len();
        let fixture = fixture(Arc::new(move |path| {
            let base = base_for_handler.lock().unwrap().clone();
            if path.contains("/api/") && !path.contains("/proxy/") {
                Response::status(503)
            } else {
                Response::json(&release_json(
                    &base,
                    "9.9.9",
                    &sha,
                    body.len(),
                    signature_size,
                ))
            }
        }))
        .await;
        *base_state.lock().unwrap() = fixture.base.clone();
        let client = http_client(false).unwrap();
        let outcome = check(
            &client,
            &fixture.endpoints,
            UpdateSource::Auto,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap();
        let Outcome::Available(checked) = outcome else {
            panic!("expected a fallback release");
        };
        assert_eq!(checked.route, UpdateSource::GhProxy);
    }

    #[tokio::test]
    async fn no_release_and_invalid_response_are_reported() {
        let missing = fixture(Arc::new(|_| Response::status(404))).await;
        let client = http_client(false).unwrap();
        for source in [UpdateSource::GitHub, UpdateSource::Auto] {
            let failure = check(
                &client,
                &missing.endpoints,
                source,
                &semver::Version::new(0, 1, 0),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.error, UpdateError::NoRelease);
            assert_eq!(failure.route, UpdateSource::GitHub);
        }

        let invalid = fixture(Arc::new(|_| Response::json("not json"))).await;
        let failure = check(
            &client,
            &invalid.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.error, UpdateError::InvalidResponse);
        assert_eq!(failure.route, UpdateSource::GitHub);
    }

    #[tokio::test]
    async fn untrusted_redirect_hosts_are_rejected() {
        let fixture = fixture(Arc::new(|_| {
            Response::redirect("https://example.com/arbitrary-executable.zip")
        }))
        .await;
        let client = http_client(false).unwrap();
        let failure = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.error, UpdateError::Network);
        assert_eq!(failure.route, UpdateSource::GitHub);
    }

    #[tokio::test]
    async fn download_verifies_digest_and_rejects_tampering() {
        let body = b"MZ\x90\x00hello".to_vec();
        let package = package_fixture("9.9.9", body.clone(), None).await;
        let client = http_client(false).unwrap();
        let keys = [test_public_key()];
        let Outcome::Available(checked) = check(
            &client,
            &package.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        let directory = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let (path, sha256, route) = run_download(
            &client,
            &package.endpoints,
            &checked,
            directory.path(),
            &progress,
            &keys,
        )
        .await
        .unwrap();
        assert_eq!(route, UpdateSource::GitHub);
        assert_eq!(sha256, digest(&body));
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert_eq!(progress.ratio(), 1.0);

        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let tampered_body = b"MZ\x90\x00different".to_vec();
        let served_body = tampered_body.clone();
        let signature = signature_hex(&test_key(), "9.9.9", &tampered_body);
        let signature_size = signature.len();
        let tampered = fixture(Arc::new(move |path| {
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&release_json(
                    &base,
                    "9.9.9",
                    &"0".repeat(64),
                    served_body.len(),
                    signature_size,
                ))
            } else if path.ends_with(".sig") {
                Response::bytes(
                    "application/octet-stream",
                    signature.clone().into_bytes(),
                    None,
                )
            } else {
                Response::bytes("application/octet-stream", tampered_body.clone(), None)
            }
        }))
        .await;
        *base_state.lock().unwrap() = tampered.base.clone();
        let Outcome::Available(checked) = check(
            &client,
            &tampered.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        let directory = tempfile::tempdir().unwrap();
        let error = run_download(
            &client,
            &tampered.endpoints,
            &checked,
            directory.path(),
            &Progress::default(),
            &keys,
        )
        .await
        .unwrap_err();
        assert_eq!(error, UpdateError::Integrity);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn download_rejects_non_executable_payloads() {
        let fixture = package_fixture("9.9.9", b"<html>not a package</html>".to_vec(), None).await;
        let client = http_client(false).unwrap();
        let Outcome::Available(checked) = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        let directory = tempfile::tempdir().unwrap();
        let error = run_download(
            &client,
            &fixture.endpoints,
            &checked,
            directory.path(),
            &Progress::default(),
            &[test_public_key()],
        )
        .await
        .unwrap_err();
        assert_eq!(error, UpdateError::Integrity);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn service_reports_up_to_date() {
        let fixture = package_fixture("0.1.0", b"MZ\x90\x00hello".to_vec(), None).await;
        let directory = tempfile::tempdir().unwrap();
        let (handle, views) = start_with(
            directory.path().to_path_buf(),
            "0.1.0",
            UpdateSource::GitHub,
            false,
            fixture.endpoints.clone(),
            false,
            vec![test_public_key()],
        );
        assert!(handle.check(true));
        wait_for(&views, |view| view.phase == Phase::UpToDate).await;
        assert!(handle.shutdown().await);
    }

    #[tokio::test]
    async fn cancelled_download_releases_its_slot_only_after_completion() {
        let fixture = package_fixture("9.9.9", b"MZ-owned-package".to_vec(), None).await;
        let client = http_client(false).unwrap();
        let Outcome::Available(checked) = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release")
        };
        let root = tempfile::tempdir().unwrap();
        let view = UpdateView {
            source: UpdateSource::GitHub,
            current: "0.1.0".into(),
            phase: Phase::Available,
            message: String::new(),
            route: None,
            release: None,
            progress: 0.0,
            downloaded: None,
            sha256: None,
        };
        let mut service = Service {
            root: root.path().to_path_buf(),
            endpoints: fixture.endpoints,
            https_only: false,
            keys: vec![test_public_key()],
            current: semver::Version::new(0, 1, 0),
            automatic: false,
            views: watch::channel(view.clone()).0,
            view,
            requests: mpsc::channel(8).1,
            jobs: JoinSet::new(),
            release: Some(checked.release),
            assets: checked.assets,
            progress: Arc::new(Progress::default()),
            last_reported: -1.0,
        };
        service.command(&client, Request::Download);
        assert_eq!(service.jobs.len(), 1);
        service.command(&client, Request::Cancel);
        // No yield: cancellation has been requested but the old worker has not
        // exited. A new check must not overlap it or consume its completion.
        service.command(&client, Request::Check { manual: true });
        assert_eq!(
            service.jobs.len(),
            1,
            "cancelled download still owns its slot"
        );
        assert_eq!(service.view.phase, Phase::Available);
        assert!(matches!(service.jobs.join_next().await, Some(Err(error)) if error.is_cancelled()));
        service.command(&client, Request::Check { manual: true });
        assert_eq!(service.jobs.len(), 1);
        assert_eq!(service.view.phase, Phase::Checking);
    }

    #[tokio::test]
    async fn service_download_flow_and_cancel() {
        let body = {
            let mut body = vec![7; 512 * 1024];
            body[..2].copy_from_slice(b"MZ");
            body
        };
        let fixture = package_fixture("9.9.9", body, Some(Duration::from_millis(15))).await;
        let directory = tempfile::tempdir().unwrap();
        let (handle, views) = start_with(
            directory.path().to_path_buf(),
            "0.1.0",
            UpdateSource::GitHub,
            false,
            fixture.endpoints.clone(),
            false,
            vec![test_public_key()],
        );
        assert!(handle.check(true));
        wait_for(&views, |view| view.phase == Phase::Available).await;
        assert!(handle.download());
        wait_for(&views, |view| view.phase == Phase::Downloading).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(handle.cancel());
        wait_for(&views, |view| {
            view.phase == Phase::Available && view.message.contains("取消")
        })
        .await;
        assert!(
            !directory
                .path()
                .join("updates")
                .join("9.9.9")
                .join(setup_name("9.9.9"))
                .exists()
        );
        assert!(
            !directory
                .path()
                .join("updates")
                .join("9.9.9")
                .join(format!(".{}.part", setup_name("9.9.9")))
                .exists()
        );
        assert!(handle.shutdown().await);
    }

    #[tokio::test]
    async fn missing_signature_asset_disables_the_update_package() {
        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let body = b"MZ\x90\x00hello".to_vec();
        let sha = digest(&body);
        let size = body.len();
        let fixture = fixture(Arc::new(move |path| {
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&format!(
                    r#"{{
                        "tag_name":"v9.9.9","name":"Foldvia 9.9.9","body":"","draft":false,
                        "prerelease":false,"full_name":"Nexvian-eeg/Foldvia",
                        "assets":[{{
                            "name":"{}","size":{size},
                            "browser_download_url":"{base}/releases/download/v9.9.9/{}",
                            "digest":"sha256:{sha}"
                        }}]
                    }}"#,
                    setup_name("9.9.9"),
                    setup_name("9.9.9")
                ))
            } else {
                Response::bytes("application/octet-stream", body.clone(), None)
            }
        }))
        .await;
        *base_state.lock().unwrap() = fixture.base.clone();
        let client = http_client(false).unwrap();
        let Outcome::Available(checked) = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        assert!(checked.assets.is_none());
        assert!(!checked.release.view(None).downloadable);
    }

    #[tokio::test]
    async fn signature_from_a_different_key_is_rejected() {
        let body = b"MZ\x90\x00signed".to_vec();
        let fixture = package_fixture("9.9.9", body, None).await;
        let client = http_client(false).unwrap();
        let Outcome::Available(checked) = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        let error = run_download(
            &client,
            &fixture.endpoints,
            &checked,
            tempfile::tempdir().unwrap().path(),
            &Progress::default(),
            &[[9u8; 32]],
        )
        .await
        .unwrap_err();
        assert_eq!(error, UpdateError::Signature);
    }

    #[tokio::test]
    async fn automatic_checks_download_once_and_reuse_the_package() {
        let body = b"MZ\x90\x00automatic".to_vec();
        let fixture = package_fixture("9.9.9", body, None).await;
        let directory = tempfile::tempdir().unwrap();
        let package = setup_name("9.9.9");
        let (handle, views) = start_with(
            directory.path().to_path_buf(),
            "0.1.0",
            UpdateSource::GitHub,
            true,
            fixture.endpoints.clone(),
            false,
            vec![test_public_key()],
        );
        assert!(handle.check(false));
        wait_for(&views, |view| view.phase == Phase::Downloaded).await;
        let hits = fixture.hits.lock().unwrap().clone();
        assert_eq!(
            hits.iter().filter(|path| path.ends_with(&package)).count(),
            1
        );
        assert!(handle.check(false));
        wait_for(&views, |view| {
            view.phase == Phase::Downloaded && view.downloaded.is_some()
        })
        .await;
        let hits = fixture.hits.lock().unwrap().clone();
        assert_eq!(
            hits.iter().filter(|path| path.ends_with(&package)).count(),
            1,
            "a verified package must not be downloaded again"
        );
        assert!(handle.shutdown().await);
    }

    #[tokio::test]
    async fn resumed_download_uses_a_range_request() {
        let body = {
            let mut body = vec![0u8; 4096];
            body[..2].copy_from_slice(b"MZ");
            for (index, byte) in body.iter_mut().enumerate().skip(2) {
                *byte = (index % 251) as u8;
            }
            body
        };
        let total = body.len();
        let sha = digest(&body);
        let signature = signature_hex(&test_key(), "9.9.9", &body);
        let signature_size = signature.len();
        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let served = body.clone();
        let fixture = raw_fixture(Arc::new(move |request| {
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&release_json(&base, "9.9.9", &sha, total, signature_size))
            } else if path.ends_with(".sig") {
                Response::bytes(
                    "application/octet-stream",
                    signature.clone().into_bytes(),
                    None,
                )
            } else {
                let lower = request.to_ascii_lowercase();
                if let Some(start) = lower
                    .split("range: bytes=")
                    .nth(1)
                    .and_then(|rest| rest.split('-').next())
                    .and_then(|value| value.trim().parse::<usize>().ok())
                {
                    Response::range(start as u64, total as u64, served[start..].to_vec())
                } else {
                    Response::bytes("application/octet-stream", served.clone(), None)
                }
            }
        }))
        .await;
        *base_state.lock().unwrap() = fixture.base.clone();
        let directory = tempfile::tempdir().unwrap();
        let version_dir = directory.path().join("updates").join("9.9.9");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!(".{}.part", setup_name("9.9.9"))),
            &body[..1024],
        )
        .unwrap();

        let client = http_client(false).unwrap();
        let Outcome::Available(checked) = check(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &semver::Version::new(0, 1, 0),
        )
        .await
        .unwrap() else {
            panic!("expected a release");
        };
        let (path, _, _) = run_download(
            &client,
            &fixture.endpoints,
            &checked,
            &version_dir,
            &Progress::default(),
            &[test_public_key()],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), body);
        assert!(
            fixture
                .hits
                .lock()
                .unwrap()
                .iter()
                .any(|path| { path.ends_with(&setup_name("9.9.9")) })
        );
    }

    #[test]
    fn pending_marker_reconciles_success_and_failure() {
        let directory = tempfile::tempdir().unwrap();
        let version_dir = directory.path().join("updates").join("9.9.9");
        std::fs::create_dir_all(&version_dir).unwrap();
        let pending = PendingUpdate {
            version: "9.9.9".into(),
            setup: version_dir.join(setup_name("9.9.9")),
            log: version_dir.join("install.log"),
            started_at: 1,
        };
        write_pending(directory.path(), &pending).unwrap();
        assert_eq!(
            reconcile_pending(directory.path(), "0.1.0"),
            PendingOutcome::Failed {
                version: "9.9.9".into()
            }
        );
        assert!(read_pending(directory.path()).is_some());
        assert!(version_dir.exists());

        assert_eq!(
            reconcile_pending(directory.path(), "9.9.9"),
            PendingOutcome::Updated {
                version: "9.9.9".into()
            }
        );
        assert!(read_pending(directory.path()).is_none());
        assert!(!version_dir.exists());
    }

    #[test]
    fn compiled_update_key_is_valid() {
        assert!(!public_keys().is_empty());
    }

    #[test]
    fn resumed_range_covers_exactly_the_remaining_package() {
        assert!(parse_content_range("bytes 5-9/10", 5, 10));
        for invalid in [
            "bytes 5-4/10",
            "bytes 5-8/10",
            "bytes 4-9/10",
            "bytes 5-9/11",
        ] {
            assert!(!parse_content_range(invalid, 5, 10), "{invalid}");
        }
    }

    #[test]
    fn signature_is_bound_to_the_release_version() {
        use ed25519_dalek::Signer;
        let key = test_key();
        let digest: [u8; 32] = Sha256::digest(b"MZ signed installer").into();
        let signature = key.sign(&signature_message("1.2.3", &digest));
        assert!(verify_signature(&[test_public_key()], "1.2.3", &digest, Some(signature)).is_ok());
        assert!(verify_signature(&[test_public_key()], "1.2.4", &digest, Some(signature)).is_err());
    }

    #[test]
    fn verifies_a_signature_produced_by_the_release_tool() {
        // Vector generated by `foldvia-release-tool sign` with the test seed.
        let digest: [u8; 32] = Sha256::digest(b"MZ installer bytes").into();
        let signature = parse_signature(
            b"0d9001571633af4a2868ade7bbafb8cf003541552403d8d03a41618480f0e0dbb966b962533493a2b88a7f046448d2050fcb97078c9a5699fd572e35452d7e09",
        )
        .unwrap();
        assert!(verify_signature(&[test_public_key()], "1.2.3", &digest, Some(signature)).is_ok());
        assert!(verify_signature(&[test_public_key()], "1.2.4", &digest, Some(signature)).is_err());
    }

    #[test]
    fn any_trusted_key_can_verify_after_rotation() {
        use ed25519_dalek::Signer;
        let key = test_key();
        let digest: [u8; 32] = Sha256::digest(b"MZ rotation").into();
        let signature = key.sign(&signature_message("2.0.0", &digest));
        let keys = [[9u8; 32], test_public_key()];
        assert!(verify_signature(&keys, "2.0.0", &digest, Some(signature)).is_ok());
        assert!(verify_signature(&[[9u8; 32]], "2.0.0", &digest, Some(signature)).is_err());
    }

    #[test]
    fn pre_execution_hash_check_rejects_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("setup.exe");
        std::fs::write(&path, b"MZ trusted").unwrap();
        let expected = digest(b"MZ trusted");
        verify_sha256(&path, &expected).unwrap();
        std::fs::write(&path, b"MZ replaced").unwrap();
        assert_eq!(verify_sha256(&path, &expected), Err(UpdateError::Integrity));
        assert_eq!(
            verify_sha256(&path, "not-a-digest"),
            Err(UpdateError::Integrity)
        );
    }

    #[test]
    fn install_guard_requires_a_strict_upgrade() {
        assert!(is_newer_version("0.2.0", "0.1.0"));
        assert!(is_newer_version("v1.0.0", "0.9.9"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.0.9", "0.1.0"));
        assert!(!is_newer_version("invalid", "0.1.0"));
    }

    async fn raw_fixture(handler: Handler) -> Fixture {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer).to_string();
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    recorded.lock().unwrap().push(path);
                    let response = handler(&request);
                    let extra = response
                        .headers
                        .iter()
                        .map(|(name, value)| format!("{name}: {value}\r\n"))
                        .collect::<String>();
                    let head = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                        response.status,
                        response.content_type,
                        response.body.len()
                    );
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = socket.write_all(&response.body).await;
                });
            }
        });
        let endpoints = Endpoints {
            api: format!("{base}/api/latest"),
            proxy: format!("{base}/proxy/"),
            asset_prefix: format!("{base}/releases/download/"),
            supported: true,
        };
        Fixture {
            base,
            endpoints,
            hits,
        }
    }

    async fn wait_for(
        views: &watch::Receiver<UpdateView>,
        predicate: impl Fn(&UpdateView) -> bool,
    ) {
        let mut views = views.clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if predicate(&views.borrow()) {
                    return;
                }
                if views.changed().await.is_err() {
                    panic!("update service stopped");
                }
            }
        })
        .await
        .expect("update state did not arrive");
    }
}
