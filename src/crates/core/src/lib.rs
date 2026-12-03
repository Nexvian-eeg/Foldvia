//! Deterministic policy: the only owner of mode, route and session transitions.
#![forbid(unsafe_code)]
pub mod application;
#[cfg(windows)]
pub mod audio;
pub mod bulk;
pub mod clipboard;
pub mod files;
pub mod identity;
pub mod lan;
pub mod peer;
pub mod service;
mod streams;
pub mod update;
pub mod video;
use foldvia_protocol::{DeviceId, Permissions, ServerId, SessionId, VerifiedGrant};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;
use url::Url;

/// Single build-time software version shared by UI, update checks and packaging.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEndpoint(Url);
impl ServerEndpoint {
    /// Accepts a bare host/IP (https is assumed), keeps an explicit scheme, and
    /// rejects credentials, query strings and non-root paths. Plain HTTP is
    /// parsed for migration of saved settings. Service requests restrict HTTP
    /// to literal loopback addresses.
    pub fn parse(value: &str) -> Result<Self, CoreError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(CoreError::Endpoint);
        }
        let candidate = if value.contains("://") {
            value.to_owned()
        } else {
            format!("https://{value}")
        };
        let url = Url::parse(&candidate).map_err(|_| CoreError::Endpoint)?;
        if !(url.scheme() == "https" || url.scheme() == "http")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(CoreError::Endpoint);
        }
        Ok(Self(url))
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    /// Plain HTTP leaks tokens and media metadata; the UI warns before saving.
    pub fn insecure(&self) -> bool {
        self.0.scheme() == "http"
    }
    pub fn permits_service_requests(&self) -> bool {
        !self.insecure()
            || matches!(self.0.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
            || matches!(self.0.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback())
    }
    pub fn official() -> Self {
        Self(Url::parse("https://remote.networkcore.top").expect("constant endpoint"))
    }
}

/// User-facing quality modes persisted by core; the UI never infers a mode
/// from raw dimensions, and "clear" is not forced to 4K.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoPreset {
    Smooth,
    #[default]
    Balanced,
    Clear,
    Custom,
}
impl VideoPreset {
    pub fn request(self) -> Option<foldvia_protocol::video::VideoRequest> {
        use foldvia_protocol::video::VideoRequest;
        Some(match self {
            Self::Smooth => VideoRequest {
                max_width: 1280,
                max_height: 720,
                fps: 30,
                bitrate: 4_000_000,
            },
            Self::Balanced => VideoRequest {
                max_width: 1920,
                max_height: 1080,
                fps: 60,
                bitrate: 8_000_000,
            },
            Self::Clear => VideoRequest {
                max_width: 2560,
                max_height: 1440,
                fps: 60,
                bitrate: 16_000_000,
            },
            Self::Custom => return None,
        })
    }
    pub fn matches(self, request: foldvia_protocol::video::VideoRequest) -> bool {
        self.request().is_some_and(|preset| preset == request)
    }
}

/// A window choice is local to this process. Persist the selection mode, but
/// never a reusable HWND; after restart the user must explicitly select again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSelection {
    #[cfg(windows)]
    #[serde(skip)]
    pub id: Option<foldvia_platform::win32::capture::WindowId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub close_to_tray: bool,
    /// Application send admission cap in Mbps; zero leaves paths uncapped.
    #[serde(default)]
    pub upload_limit_mbps: u32,
    pub lan_only: bool,
    pub selected: ServerEndpoint,
    pub saved_servers: Vec<ServerEndpoint>,
    pub block_incoming: bool,
    pub bound_without_confirmation: bool,
    #[serde(default)]
    pub request_clipboard: bool,
    /// Host-side: allow a controller to receive this machine's system audio.
    #[serde(default = "default_true")]
    pub allow_audio: bool,
    #[serde(default)]
    pub video: foldvia_protocol::video::VideoRequest,
    /// Persisted quality mode; Custom uses `video` as the authority.
    #[serde(default)]
    pub video_preset: VideoPreset,
    /// Local OS display name; None follows the primary display for new shares.
    #[serde(default)]
    pub capture_display: Option<String>,
    #[serde(default)]
    pub capture_window: Option<WindowSelection>,
    /// Preferred update transport; unknown legacy values fall back to automatic.
    #[serde(default, deserialize_with = "deserialize_update_source")]
    pub update_source: crate::update::UpdateSource,
    /// Background check after startup; never blocks the UI or a live session.
    #[serde(default = "default_true")]
    pub check_updates_on_start: bool,
    /// Reduce non-essential UI motion; visual transitions become immediate.
    #[serde(default)]
    pub reduce_motion: bool,
}
fn default_true() -> bool {
    true
}
/// A future or unknown update source must never make the whole settings file
/// unreadable; the rest of the configuration remains authoritative.
fn deserialize_update_source<'de, D>(
    deserializer: D,
) -> Result<crate::update::UpdateSource, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            close_to_tray: false,
            upload_limit_mbps: 0,
            lan_only: false,
            selected: ServerEndpoint::official(),
            saved_servers: vec![],
            block_incoming: false,
            bound_without_confirmation: true,
            request_clipboard: false,
            allow_audio: true,
            video: Default::default(),
            video_preset: VideoPreset::Balanced,
            capture_display: None,
            capture_window: None,
            update_source: crate::update::UpdateSource::Auto,
            check_updates_on_start: true,
            reduce_motion: false,
        }
    }
}
impl Settings {
    pub fn active_server(&self) -> Option<&ServerEndpoint> {
        if self.lan_only {
            None
        } else {
            Some(&self.selected)
        }
    }
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.upload_limit_mbps > 1000 {
            return Err(CoreError::Configuration);
        }
        self.video
            .validate()
            .map_err(|_| CoreError::Configuration)?;
        if self.capture_display.as_ref().is_some_and(|name| {
            name.is_empty() || name.len() > 128 || name.chars().any(char::is_control)
        }) {
            return Err(CoreError::Configuration);
        }
        if self.saved_servers.len() > 32 {
            return Err(CoreError::Endpoint);
        }
        // Deserialization must obey the same endpoint policy as user input.
        for endpoint in self.saved_servers.iter().chain([&self.selected]) {
            ServerEndpoint::parse(endpoint.as_str())?;
        }
        Ok(())
    }
}

pub use foldvia_protocol::Route;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Authorizing,
    Dialing(Route),
    AwaitingConsent(Route),
    Active(Route),
    Closed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unreachable,
    Identity,
    Authorization,
    Protocol,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Dial(Route),
    RequestConsent,
    Connected,
    Closed,
    Ignore,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CoreError {
    #[error(transparent)]
    Qos(#[from] foldvia_media::qos::QosError),
    #[error("无效的画质、共享显示器或发送上限设置。")]
    Configuration,
    #[error("invalid or insecure server endpoint")]
    Endpoint,
    #[error("invalid session state transition")]
    Transition,
    #[error("session scope or identity mismatch")]
    Scope,
    #[error("inbound control is blocked")]
    Blocked,
}

/// One instance per live session. No history or reconnect credentials are persisted.
pub struct SessionMachine {
    phase: Phase,
    generation: u64,
    server: Option<ServerId>,
    session: Option<SessionId>,
    host: DeviceId,
    permissions: Permissions,
}
impl SessionMachine {
    pub fn new(host: DeviceId) -> Self {
        Self {
            phase: Phase::Idle,
            generation: 0,
            server: None,
            session: None,
            host,
            permissions: Permissions::default(),
        }
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn permissions(&self) -> Permissions {
        self.permissions
    }
    pub fn begin(&mut self, server: Option<ServerId>) -> Result<u64, CoreError> {
        if !matches!(self.phase, Phase::Idle | Phase::Closed) {
            return Err(CoreError::Transition);
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(CoreError::Transition)?;
        self.server = server;
        self.session = None;
        self.permissions = Permissions::default();
        self.phase = if server.is_some() {
            Phase::Authorizing
        } else {
            Phase::Dialing(Route::Lan)
        };
        Ok(self.generation)
    }
    pub fn authorized(
        &mut self,
        generation: u64,
        verified: &VerifiedGrant,
    ) -> Result<Decision, CoreError> {
        if generation != self.generation {
            return Ok(Decision::Ignore);
        }
        if self.phase != Phase::Authorizing {
            return Err(CoreError::Transition);
        }
        let grant = verified.grant();
        if self.server.map(foldvia_protocol::GrantScope::Server) != Some(grant.scope)
            || self.host != grant.host
        {
            self.close();
            return Err(CoreError::Scope);
        }
        self.session = Some(grant.session);
        self.permissions = grant.permissions;
        self.phase = Phase::Dialing(Route::Lan);
        Ok(Decision::Dial(Route::Lan))
    }
    pub fn failed(&mut self, generation: u64, failure: Failure) -> Result<Decision, CoreError> {
        if generation != self.generation {
            return Ok(Decision::Ignore);
        }
        let Phase::Dialing(route) = self.phase else {
            return Err(CoreError::Transition);
        };
        if failure != Failure::Unreachable || self.server.is_none() {
            return Ok(self.close());
        }
        let next = match route {
            Route::Lan => Route::Peer,
            Route::Peer => Route::Relay,
            Route::Relay => return Ok(self.close()),
        };
        self.phase = Phase::Dialing(next);
        Ok(Decision::Dial(next))
    }
    pub fn authenticated(&mut self, generation: u64) -> Result<Decision, CoreError> {
        if generation != self.generation {
            return Ok(Decision::Ignore);
        }
        let Phase::Dialing(route) = self.phase else {
            return Err(CoreError::Transition);
        };
        self.phase = Phase::AwaitingConsent(route);
        Ok(Decision::RequestConsent)
    }
    pub fn consent(
        &mut self,
        generation: u64,
        permissions: Option<Permissions>,
    ) -> Result<Decision, CoreError> {
        if generation != self.generation {
            return Ok(Decision::Ignore);
        }
        let Phase::AwaitingConsent(route) = self.phase else {
            return Err(CoreError::Transition);
        };
        let Some(p) = permissions else {
            return Ok(self.close());
        };
        if self.server.is_some() && !self.permissions.contains(p) {
            self.close();
            return Err(CoreError::Scope);
        }
        self.permissions = p;
        self.phase = Phase::Active(route);
        Ok(Decision::Connected)
    }
    pub fn close(&mut self) -> Decision {
        self.phase = Phase::Closed;
        self.session = None;
        self.permissions = Permissions::default();
        Decision::Closed
    }
}

/// Host-owned, bounded one-time admission. Restarting must tear down all sessions
/// and rotate host registration before accepting new grants.
pub struct GrantLedger {
    scope: foldvia_protocol::GrantScope,
    consumed: HashMap<SessionId, u64>,
    capacity: usize,
}
impl GrantLedger {
    pub fn new(scope: foldvia_protocol::GrantScope, capacity: usize) -> Self {
        Self {
            scope,
            consumed: HashMap::new(),
            capacity,
        }
    }
    pub fn consume(&mut self, verified: &VerifiedGrant, now: u64) -> Result<(), CoreError> {
        let grant = verified.grant();
        self.consumed.retain(|_, expiry| *expiry > now);
        if grant.scope != self.scope
            || grant.expires_at <= now
            || grant.issued_at > now
            || self.consumed.contains_key(&grant.session)
            || self.consumed.len() >= self.capacity
        {
            return Err(CoreError::Scope);
        }
        self.consumed.insert(grant.session, grant.expires_at);
        Ok(())
    }
}

/// Input is verified grant metadata, never a peer-supplied UI flag.
pub fn requires_confirmation(
    settings: &Settings,
    verified_same_account_bound: bool,
) -> Result<bool, CoreError> {
    if settings.block_incoming {
        return Err(CoreError::Blocked);
    }
    Ok(settings.lan_only || !settings.bound_without_confirmation || !verified_same_account_bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_input_normalizes_scheme_and_flags_http() {
        assert_eq!(
            ServerEndpoint::parse(" 192.168.1.10:8443 ")
                .unwrap()
                .as_str(),
            "https://192.168.1.10:8443/"
        );
        let insecure = ServerEndpoint::parse("http://example.com").unwrap();
        assert!(insecure.insecure());
        assert!(!ServerEndpoint::parse("example.com").unwrap().insecure());
        assert!(ServerEndpoint::parse("ftp://example.com").is_err());
        assert!(ServerEndpoint::parse("https://user@example.com").is_err());
        assert!(ServerEndpoint::parse("https://example.com/path").is_err());
    }
    #[test]
    fn audio_is_allowed_by_default_and_clear_is_not_4k() {
        let settings = Settings::default();
        assert!(settings.allow_audio);
        let clear = VideoPreset::Clear.request().unwrap();
        assert_eq!((clear.max_width, clear.max_height), (2560, 1440));
        assert!(VideoPreset::Clear.matches(clear));
        assert!(!VideoPreset::Clear.matches(settings.video));
    }
    fn verified(host: DeviceId) -> VerifiedGrant {
        use foldvia_protocol::{Grant, SignedGrant, VERSION};
        let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let server = ServerId::of_key(&key.verifying_key());
        let controller = DeviceId::random();
        SignedGrant::sign(
            Grant {
                version: VERSION,
                scope: foldvia_protocol::GrantScope::Server(server),
                session: SessionId::random(),
                host,
                controller,
                host_noise: foldvia_protocol::NoiseKey::random(),
                controller_noise: foldvia_protocol::NoiseKey::random(),
                host_epoch: rand::random(),
                controller_epoch: rand::random(),
                permissions: Permissions::default(),
                issued_at: 10,
                expires_at: 70,
                same_account_bound: false,
            },
            &key,
        )
        .unwrap()
        .verify(&key.verifying_key(), server, host, controller, 10)
        .unwrap()
    }
    #[test]
    fn ordered_routes_and_stale_events() {
        let host = DeviceId::random();
        let grant = verified(host);
        let server = grant.grant().scope.server().unwrap();
        let mut s = SessionMachine::new(host);
        let first = s.begin(Some(server)).unwrap();
        s.authorized(first, &grant).unwrap();
        assert_eq!(
            s.failed(first, Failure::Unreachable).unwrap(),
            Decision::Dial(Route::Peer)
        );
        assert_eq!(
            s.failed(first, Failure::Unreachable).unwrap(),
            Decision::Dial(Route::Relay)
        );
        assert_eq!(
            s.failed(first, Failure::Unreachable).unwrap(),
            Decision::Closed
        );
        let second = s.begin(None).unwrap();
        assert_eq!(s.authenticated(first).unwrap(), Decision::Ignore);
        assert_eq!(
            s.failed(second, Failure::Unreachable).unwrap(),
            Decision::Closed
        );
    }
    #[test]
    fn identity_failure_never_falls_back() {
        let host = DeviceId::random();
        let grant = verified(host);
        let server = grant.grant().scope.server().unwrap();
        let mut s = SessionMachine::new(host);
        let g = s.begin(Some(server)).unwrap();
        s.authorized(g, &grant).unwrap();
        assert_eq!(s.failed(g, Failure::Identity).unwrap(), Decision::Closed);
    }
    #[test]
    fn mode_isolation_and_confirmation_policy() {
        let mut settings = Settings::default();
        let previous = settings.selected.clone();
        settings.lan_only = true;
        assert!(settings.active_server().is_none());
        assert_eq!(requires_confirmation(&settings, true), Ok(true));
        settings.lan_only = false;
        assert_eq!(settings.active_server(), Some(&previous));
        assert_eq!(requires_confirmation(&settings, true), Ok(false));
        assert_eq!(requires_confirmation(&settings, false), Ok(true));
        settings.block_incoming = true;
        assert_eq!(
            requires_confirmation(&settings, true),
            Err(CoreError::Blocked)
        );
        // Plain HTTP is accepted for testing; the UI must show its warning.
        assert!(
            ServerEndpoint::parse("http://example.com")
                .unwrap()
                .insecure()
        );
        assert!(ServerEndpoint::parse("https://user:secret@example.com").is_err());
    }
    #[test]
    fn grant_consumption_is_single_use_and_scope_bound() {
        let grant = verified(DeviceId::random());
        let mut ledger = GrantLedger::new(grant.grant().scope, 8);
        assert!(ledger.consume(&grant, 10).is_ok());
        assert!(ledger.consume(&grant, 11).is_err());
        assert!(
            GrantLedger::new(foldvia_protocol::GrantScope::Server(ServerId::random()), 8)
                .consume(&grant, 10)
                .is_err()
        );
        assert!(
            GrantLedger::new(grant.grant().scope, 8)
                .consume(&grant, 70)
                .is_err()
        );
    }
}
