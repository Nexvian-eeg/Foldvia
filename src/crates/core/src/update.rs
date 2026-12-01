//! Application-level update checks and downloads from GitHub Releases.
//!
//! This module owns version comparison, release validation, source selection and
//! download lifecycle. The UI only submits requests and renders the projection;
//! no executable is installed or started here.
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
    io::AsyncWriteExt,
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};

pub const REPOSITORY: &str = "Nexvian-eeg/Foldvia";
pub const PROJECT_URL: &str = "https://github.com/Nexvian-eeg/Foldvia";
pub const RELEASES_URL: &str = "https://github.com/Nexvian-eeg/Foldvia/releases";
pub const WINDOWS_ASSET: &str = "Foldvia-windows-x64.zip";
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
        .timeout(Duration::from_secs(30))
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

impl ReleaseInfo {
    fn view(&self, asset: Option<&AssetInfo>) -> ReleaseView {
        ReleaseView {
            version: self.version.to_string(),
            name: self.name.clone(),
            notes: self.notes.clone(),
            published: self.published.clone(),
            size: asset.map_or(0, |a| a.size),
            asset: asset.map_or_else(String::new, |a| a.name.clone()),
            downloadable: asset.is_some(),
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
    asset: Option<AssetInfo>,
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

fn select_asset(release: &ReleaseInfo, supported: bool) -> Option<AssetInfo> {
    supported
        .then(|| {
            release
                .assets
                .iter()
                .find(|asset| asset.name.eq_ignore_ascii_case(WINDOWS_ASSET) && asset.size > 0)
        })
        .flatten()
        .cloned()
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
    let asset = select_asset(&release, endpoints.supported);
    if let Some(asset) = &asset {
        endpoints.asset_url(source, &asset.url)?;
    }
    Ok(Outcome::Available(Box::new(Checked {
        release,
        asset,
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

struct PartialFile {
    path: PathBuf,
    keep: bool,
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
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

async fn download_once(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    release: &ReleaseInfo,
    asset: &AssetInfo,
    directory: &Path,
    progress: &Progress,
) -> Result<(PathBuf, UpdateSource), UpdateError> {
    let expected = fetch_checksum(client, endpoints, source, release, asset).await?;
    let url = endpoints.asset_url(source, &asset.url)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?;
    if !response.status().is_success() {
        return Err(UpdateError::from_status(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length != asset.size)
    {
        return Err(UpdateError::TooLarge);
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/"))
    {
        return Err(UpdateError::InvalidResponse);
    }
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    let final_path = directory.join(&asset.name);
    let part_path = directory.join(format!(".{}.part", asset.name));
    if tokio::fs::try_exists(&part_path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(&part_path).await;
    }
    let mut partial = PartialFile {
        path: part_path.clone(),
        keep: false,
    };
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(asset.size, Ordering::Relaxed);
    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut magic = [0u8; 4];
    let mut magic_len = 0usize;
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| UpdateError::from_reqwest(&e))?
    {
        written = written.saturating_add(chunk.len() as u64);
        if written > DOWNLOAD_LIMIT || written > asset.size {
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
        progress.done.store(written, Ordering::Relaxed);
    }
    file.flush()
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    drop(file);
    if written != asset.size || !magic.starts_with(b"PK\x03\x04") {
        return Err(UpdateError::Integrity);
    }
    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        return Err(UpdateError::Integrity);
    }
    if tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
        tokio::fs::remove_file(&final_path)
            .await
            .map_err(|e| UpdateError::Storage(e.to_string()))?;
    }
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| UpdateError::Storage(e.to_string()))?;
    partial.keep = true;
    Ok((final_path, source))
}

async fn download(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    source: UpdateSource,
    release: &ReleaseInfo,
    asset: &AssetInfo,
    directory: &Path,
    progress: &Progress,
) -> Result<(PathBuf, UpdateSource), UpdateError> {
    let mut last = UpdateError::Unavailable;
    for route in routes(source) {
        match download_once(
            client, endpoints, *route, release, asset, directory, progress,
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(error) if error.retryable() => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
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
    Checked(Box<Checked>),
    UpToDate {
        route: UpdateSource,
    },
    CheckFailed {
        manual: bool,
        error: UpdateError,
        route: UpdateSource,
    },
    Downloaded(Result<(PathBuf, UpdateSource), UpdateError>),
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
    start_with(
        root,
        current,
        source,
        automatic,
        Endpoints::production(),
        true,
    )
}

fn start_with(
    root: PathBuf,
    current: &str,
    source: UpdateSource,
    automatic: bool,
    endpoints: Endpoints,
    https_only: bool,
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
    };
    let (views, receiver) = watch::channel(view.clone());
    let (commands, requests) = mpsc::channel(8);
    tokio::spawn(
        Service {
            root,
            endpoints,
            https_only,
            current: parse_version(current).unwrap_or_else(|| semver::Version::new(0, 0, 0)),
            automatic,
            view,
            views,
            requests,
            jobs: JoinSet::new(),
            task: None,
            release: None,
            asset: None,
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
    current: semver::Version,
    automatic: bool,
    view: UpdateView,
    views: watch::Sender<UpdateView>,
    requests: mpsc::Receiver<Request>,
    jobs: JoinSet<Event>,
    task: Option<AbortHandle>,
    release: Option<ReleaseInfo>,
    asset: Option<AssetInfo>,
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
                    self.task = None;
                    match result {
                        Ok(event) => self.event(event),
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
                        if self.automatic && self.task.is_none() {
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
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.jobs.abort_all();
    }

    fn command(&mut self, client: &reqwest::Client, request: Request) {
        match request {
            Request::Check { manual } => {
                if self.task.is_some() {
                    if manual {
                        self.view.message = "已有更新任务正在进行。".into();
                        self.publish();
                    }
                    return;
                }
                self.check(client, manual);
            }
            Request::Download => {
                let (Some(release), Some(asset)) = (self.release.clone(), self.asset.clone())
                else {
                    self.view.phase = Phase::Available;
                    self.view.message = "当前没有可下载的更新包。".into();
                    self.publish();
                    return;
                };
                if self.task.is_some() {
                    self.view.message = "已有更新任务正在进行。".into();
                    self.publish();
                    return;
                }
                self.view.phase = Phase::Downloading;
                self.view.progress = 0.0;
                self.view.message = "正在下载更新包…".into();
                self.view.downloaded = None;
                self.progress = Arc::new(Progress::default());
                self.last_reported = -1.0;
                let client = client.clone();
                let endpoints = self.endpoints.clone();
                let source = self.view.source;
                let directory = self.root.join("updates").join(release.version.to_string());
                let progress = self.progress.clone();
                let task = self.jobs.spawn(async move {
                    Event::Downloaded(
                        download(
                            &client, &endpoints, source, &release, &asset, &directory, &progress,
                        )
                        .await,
                    )
                });
                self.task = Some(task);
                self.publish();
            }
            Request::Cancel => {
                if self.view.phase != Phase::Downloading {
                    return;
                }
                self.abort_tasks();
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
        let task = self.jobs.spawn(async move {
            match check(&client, &endpoints, source, &current).await {
                Ok(Outcome::UpToDate { route }) => Event::UpToDate { route },
                Ok(Outcome::Available(checked)) => Event::Checked(checked),
                Err(failure) => Event::CheckFailed {
                    manual,
                    error: failure.error,
                    route: failure.route,
                },
            }
        });
        self.task = Some(task);
        self.publish();
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Checked(checked) => {
                let checked = *checked;
                self.release = Some(checked.release.clone());
                self.asset = checked.asset.clone();
                self.view.route = Some(checked.route);
                self.view.release = Some(checked.release.view(checked.asset.as_ref()));
                self.view.phase = Phase::Available;
                self.view.progress = 0.0;
                self.view.downloaded = None;
                self.view.message = if checked.asset.is_some() {
                    format!("发现新版本 {}。", checked.release.version)
                } else {
                    format!(
                        "发现新版本 {}，当前平台暂无自动更新包，可前往发布页面手动下载。",
                        checked.release.version
                    )
                };
            }
            Event::UpToDate { route } => {
                self.view.phase = Phase::UpToDate;
                self.view.route = Some(route);
                self.view.message = format!("已是最新版本（{}）。", self.view.current);
                self.view.release = None;
                self.release = None;
                self.asset = None;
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
                self.release = None;
                self.asset = None;
            }
            Event::Downloaded(result) => match result {
                Ok((path, route)) => {
                    self.view.phase = Phase::Downloaded;
                    self.view.route = Some(route);
                    self.view.progress = 1.0;
                    self.view.message =
                        "更新包已下载并通过 SHA-256 完整性校验，请手动运行安装包。".into();
                    self.view.downloaded = Some(path);
                }
                Err(error) => {
                    self.view.phase = Phase::Available;
                    self.view.progress = 0.0;
                    self.view.message = error.to_string();
                }
            },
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
    }

    impl Response {
        fn json(body: &str) -> Self {
            Self {
                status: 200,
                content_type: "application/json",
                body: body.as_bytes().to_vec(),
                delay: None,
                location: None,
            }
        }
        fn bytes(content_type: &'static str, body: Vec<u8>, delay: Option<Duration>) -> Self {
            Self {
                status: 200,
                content_type,
                body,
                delay,
                location: None,
            }
        }
        fn status(status: u16) -> Self {
            Self {
                status,
                content_type: "text/plain",
                body: Vec::new(),
                delay: None,
                location: None,
            }
        }
        fn redirect(location: &'static str) -> Self {
            Self {
                status: 302,
                content_type: "text/plain",
                body: Vec::new(),
                delay: None,
                location: Some(location),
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
                    let head = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n{location}Connection: close\r\n\r\n",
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

    fn release_json(base: &str, version: &str, sha: &str, size: usize) -> String {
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
                        "name":"Foldvia-windows-x64.zip",
                        "size":{size},
                        "browser_download_url":"{base}/releases/download/v{version}/Foldvia-windows-x64.zip",
                        "digest":"sha256:{sha}"
                    }}
                ]
            }}"#
        )
    }

    /// Serves a release document whose asset points at this fixture and returns
    /// the package bytes for every non-API request.
    async fn package_fixture(version: &str, body: Vec<u8>, delay: Option<Duration>) -> Fixture {
        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let body_for_handler = body.clone();
        let sha = digest(&body);
        let version = version.to_string();
        let fixture = fixture(Arc::new(move |path| {
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&release_json(&base, &version, &sha, body_for_handler.len()))
            } else {
                Response::bytes("application/zip", body_for_handler.clone(), delay)
            }
        }))
        .await;
        *base_state.lock().unwrap() = fixture.base.clone();
        fixture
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
        let body = b"PK\x03\x04hello".to_vec();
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
            assert!(checked.asset.is_some());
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
        let body = b"PK\x03\x04hello".to_vec();
        let sha = digest(&body);
        let fixture = fixture(Arc::new(move |path| {
            let base = base_for_handler.lock().unwrap().clone();
            if path.contains("/api/") && !path.contains("/proxy/") {
                Response::status(503)
            } else {
                Response::json(&release_json(&base, "9.9.9", &sha, body.len()))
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
        let body = b"PK\x03\x04hello".to_vec();
        let package = package_fixture("9.9.9", body.clone(), None).await;
        let client = http_client(false).unwrap();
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
        let (path, route) = download(
            &client,
            &package.endpoints,
            UpdateSource::GitHub,
            &checked.release,
            checked.asset.as_ref().unwrap(),
            directory.path(),
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(route, UpdateSource::GitHub);
        assert_eq!(std::fs::read(&path).unwrap(), body);
        assert_eq!(progress.ratio(), 1.0);

        let base_state = Arc::new(Mutex::new(String::new()));
        let base_for_handler = base_state.clone();
        let tampered_body = b"PK\x03\x04different".to_vec();
        let served_body = tampered_body.clone();
        let tampered = fixture(Arc::new(move |path| {
            if path.contains("/api/") {
                let base = base_for_handler.lock().unwrap().clone();
                Response::json(&release_json(
                    &base,
                    "9.9.9",
                    &"0".repeat(64),
                    served_body.len(),
                ))
            } else {
                Response::bytes("application/zip", tampered_body.clone(), None)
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
        let error = download(
            &client,
            &tampered.endpoints,
            UpdateSource::GitHub,
            &checked.release,
            checked.asset.as_ref().unwrap(),
            directory.path(),
            &Progress::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, UpdateError::Integrity);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn download_rejects_non_zip_payloads() {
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
        let error = download(
            &client,
            &fixture.endpoints,
            UpdateSource::GitHub,
            &checked.release,
            checked.asset.as_ref().unwrap(),
            directory.path(),
            &Progress::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, UpdateError::Integrity);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn service_reports_up_to_date() {
        let fixture = package_fixture("0.1.0", b"PK\x03\x04hello".to_vec(), None).await;
        let directory = tempfile::tempdir().unwrap();
        let (handle, views) = start_with(
            directory.path().to_path_buf(),
            "0.1.0",
            UpdateSource::GitHub,
            false,
            fixture.endpoints.clone(),
            false,
        );
        assert!(handle.check(true));
        wait_for(&views, |view| view.phase == Phase::UpToDate).await;
        assert!(handle.shutdown().await);
    }

    #[tokio::test]
    async fn service_download_flow_and_cancel() {
        let fixture = package_fixture(
            "9.9.9",
            vec![7; 512 * 1024],
            Some(Duration::from_millis(15)),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let (handle, views) = start_with(
            directory.path().to_path_buf(),
            "0.1.0",
            UpdateSource::GitHub,
            false,
            fixture.endpoints.clone(),
            false,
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
                .join(WINDOWS_ASSET)
                .exists()
        );
        assert!(handle.shutdown().await);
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
