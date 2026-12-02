//! A scope owns one QUIC endpoint and one media socket. Both planes use the
//! same signed grant, consent result and registration epoch.
use crate::{
    identity::{DeviceProfile, IdentityError},
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::{Permissions, SessionId, VerifiedGrant, signaling::*};
use foldvia_transport::{
    self as transport, QuicIdentity, TransportError,
    hub::{MediaHub, MediaInbox, MediaLink},
    records::{self, SecureStream},
    udp::{Purpose, Role},
};
use std::{
    net::{IpAddr, SocketAddr, SocketAddrV6},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
pub(crate) mod link;
mod migration;
mod network;
mod routing;
use foldvia_protocol::Route;
pub use link::LocalEndpoint;
use link::{MediaPath, SessionContext};
use zeroize::Zeroizing;

#[derive(Debug, Error)]
pub enum PeerError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("session identity, epoch or permission mismatch")]
    Authorization,
    #[error("no reachable session path")]
    Unreachable,
    #[error("peer handshake deadline expired")]
    Deadline,
    #[error("network interfaces: {0}")]
    Interfaces(#[from] std::io::Error),
    #[error("selected-server network service failed: {0}")]
    NetworkRejected(String),
}
impl PeerError {
    pub(crate) fn path_unavailable(&self) -> bool {
        match self {
            Self::Unreachable | Self::Deadline => true,
            Self::Transport(TransportError::Quic(reason)) => {
                transport::network_interruption(reason)
            }
            Self::Interfaces(error) | Self::Transport(TransportError::Io(error)) => {
                transport::network_unavailable_io(error)
            }
            _ => false,
        }
    }
    pub(crate) fn authorization_failure(&self) -> bool {
        matches!(
            self,
            Self::Authorization
                | Self::Identity(_)
                | Self::Transport(TransportError::Authentication | TransportError::Protocol(_))
        )
    }
}
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub struct PeerNode {
    api: ServiceClient,
    pub(crate) io: Arc<LocalEndpoint>,
    pub lease: DeviceLease,
    registration: RwLock<Registration>,
    network: Option<network::NetworkLink>,
}
pub struct ConnectedPeer {
    migration: Option<migration::Migrating>,
    pub connection: quinn::Connection,
    control: Option<SecureStream>,
    media: Option<Arc<MediaLink>>,
    incoming: Option<MediaInbox>,
    pub session: SessionId,
    streams: crate::streams::ReliableStreams,
    remote_name: String,
    pub(crate) supervisor: Option<tokio::task::JoinHandle<()>>,
    route: Route,
    pub(crate) termination: Arc<LocalTermination>,
}
#[derive(Clone, Copy)]
#[repr(u8)]
enum LocalEnd {
    Unavailable = 1,
    Registration = 2,
    Authorization = 3,
}
#[derive(Clone, Copy)]
pub(crate) enum Interruption {
    Network,
    Registration,
}
#[derive(Default)]
pub(crate) struct LocalTermination(std::sync::atomic::AtomicU8);
impl LocalTermination {
    fn remote_end(&self, restore: bool) {
        self.0.fetch_max(
            if restore {
                LocalEnd::Unavailable as u8
            } else {
                LocalEnd::Authorization as u8
            },
            std::sync::atomic::Ordering::AcqRel,
        );
    }

    pub(crate) fn registration_expired(&self, connection: &quinn::Connection) {
        self.close(connection, LocalEnd::Registration, b"registration expired");
    }
    pub(crate) fn revoke(&self, connection: &quinn::Connection, message: &[u8]) {
        self.close(connection, LocalEnd::Authorization, message);
    }
    fn close(&self, connection: &quinn::Connection, reason: LocalEnd, message: &[u8]) {
        use std::sync::atomic::Ordering;
        // Revocation is terminal even when a media failure races with it.
        self.0.fetch_max(reason as u8, Ordering::AcqRel);
        if connection.close_reason().is_none() {
            let code = if self.0.load(Ordering::Acquire) == LocalEnd::Authorization as u8 {
                2
            } else {
                foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE
            };
            connection.close(code.into(), message);
        }
    }
    pub(crate) fn can_restore(&self, connection: &quinn::Connection) -> bool {
        if self.0.load(std::sync::atomic::Ordering::Acquire) == LocalEnd::Authorization as u8 {
            return false;
        }
        connection.close_reason().is_none() || self.interrupted(connection)
    }
    fn refreshing_registration(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == LocalEnd::Registration as u8
    }
    fn interrupted(&self, connection: &quinn::Connection) -> bool {
        let reason = self.0.load(std::sync::atomic::Ordering::Acquire);
        if reason == LocalEnd::Authorization as u8 {
            return false;
        }
        match connection.close_reason() {
            Some(quinn::ConnectionError::LocallyClosed) => {
                reason == LocalEnd::Unavailable as u8 || reason == LocalEnd::Registration as u8
            }
            Some(error) => transport::network_interruption(&error),
            None => false,
        }
    }
}
/// A dropped/aborted handshake must release its remote peer and UDP slot too.
pub(crate) struct PendingConnection(pub(crate) Option<quinn::Connection>);
impl PendingConnection {
    pub(crate) fn commit(mut self) {
        self.0.take();
    }
}
impl Drop for PendingConnection {
    fn drop(&mut self) {
        if let Some(connection) = &self.0
            && connection.close_reason().is_none()
        {
            connection.close(1u32.into(), b"handshake ended");
        }
    }
}
impl PeerNode {
    pub async fn start(
        api: ServiceClient,
        profile: DeviceProfile,
        name: String,
        bind: SocketAddr,
    ) -> Result<Self, PeerError> {
        Self::start_advertised(api, profile, name, bind, None).await
    }
    /// Publishes a media endpoint that differs from the local socket. The
    /// caller is responsible for forwarding the advertised address to
    /// [`LocalEndpoint::media_address`]; production callers use [`Self::start`].
    pub async fn start_advertised(
        api: ServiceClient,
        profile: DeviceProfile,
        name: String,
        bind: SocketAddr,
        advertised_media: Option<SocketAddr>,
    ) -> Result<Self, PeerError> {
        let io = LocalEndpoint::bind_advertised(profile, name, bind, advertised_media)?;
        let registration = io.profile.register(&api, &io.descriptor).await?;
        let network = api.has_network().then(|| {
            network::NetworkLink::start(io.clone(), api.clone(), registration.lease.clone())
        });
        Ok(Self {
            network,
            api,
            io,
            lease: registration.lease.clone(),
            registration: RwLock::new(registration),
        })
    }
    pub fn api(&self) -> &ServiceClient {
        &self.api
    }
    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }
    pub fn registration(&self) -> Result<Registration, PeerError> {
        Ok(self
            .registration
            .read()
            .map_err(|_| PeerError::Authorization)?
            .clone())
    }
    pub async fn rotate(&self) -> Result<(), PeerError> {
        let next: Registration = self.api.post("device/rotate", &self.lease).await?;
        if next.lease.device != self.lease.device
            || next.lease.epoch != self.lease.epoch
            || next.lease.secret.digest() != self.lease.secret.digest()
        {
            return Err(PeerError::Authorization);
        }
        *self
            .registration
            .write()
            .map_err(|_| PeerError::Authorization)? = next;
        Ok(())
    }
    pub async fn accept(&self) -> Result<ConnectedPeer, PeerError> {
        loop {
            if let Some(peer) = self.dispatch_incoming(self.incoming().await?).await? {
                return Ok(peer);
            }
        }
    }
    pub async fn incoming(&self) -> Result<quinn::Incoming, PeerError> {
        self.endpoint.accept().await.ok_or(PeerError::Unreachable)
    }
    pub async fn authorize_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<ConnectedPeer, PeerError> {
        self.dispatch_incoming(incoming)
            .await?
            .ok_or(PeerError::Unreachable)
    }
    pub async fn dispatch_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<Option<ConnectedPeer>, PeerError> {
        let connection = tokio::time::timeout(Duration::from_secs(3), incoming)
            .await
            .map_err(|_| PeerError::Deadline)?
            .map_err(|e| PeerError::Transport(TransportError::from(e)))?;
        let pending = PendingConnection(Some(connection.clone()));
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            self.accept_connection(connection.clone()),
        )
        .await
        .unwrap_or(Err(PeerError::Deadline));
        if matches!(result, Ok(Some(_))) {
            pending.commit();
        }
        result
    }
    async fn accept_connection(
        &self,
        connection: quinn::Connection,
    ) -> Result<Option<ConnectedPeer>, PeerError> {
        let (mut tx, mut rx) = connection.accept_bi().await.map_err(TransportError::from)?;
        let hello: foldvia_protocol::network::ConnectHello =
            transport::read_control(&mut rx).await?;
        let hello = match hello {
            foldvia_protocol::network::ConnectHello::Session(hello) => hello,
            foldvia_protocol::network::ConnectHello::Punch(hello) => {
                self.verify_punch(&connection, &hello)?;
                transport::write_control(&mut tx, &true).await?;
                tx.finish().map_err(TransportError::from)?;
                let _ = tx.stopped().await;
                return Ok(None);
            }
        };
        if hello.purpose != StreamPurpose::Control {
            return Err(PeerError::Authorization);
        }
        let grant = hello
            .authorization
            .verify(
                self.api.signing_key(),
                self.api.server(),
                self.descriptor.identity,
                hello.authorization.grant.controller,
                now(),
            )
            .map_err(|_| PeerError::Authorization)?;
        let g = grant.grant();
        hello
            .peer
            .verify_server(self.api.server())
            .map_err(|_| PeerError::Authorization)?;
        if hello.peer.identity != g.controller || hello.peer.noise != g.controller_noise {
            return Err(PeerError::Authorization);
        }
        if g.host_epoch != self.lease.epoch || g.host_noise != self.profile.noise_key() {
            return Err(PeerError::Authorization);
        }
        let Admission::Approved(approved) = self.api.host_admission(&self.lease, g.session).await?
        else {
            return Err(PeerError::Authorization);
        };
        if approved != hello.permissions {
            return Err(PeerError::Authorization);
        }
        let id = g.session;
        let context = SessionContext {
            grant,
            permissions: approved,
            remote: hello.peer,
        };
        let physical = connection.clone();
        let peer = self
            .io
            .host_session(
                connection,
                (tx, rx),
                context,
                None,
                |route, proposed| async move {
                    if !matches!(route, Route::Lan | Route::Peer) {
                        return Err(PeerError::Authorization);
                    }
                    match proposed {
                        Some(path) => {
                            let expected = if route == Route::Peer {
                                let plan: foldvia_protocol::network::PathPlan = self
                                    .api
                                    .post(
                                        "session/paths",
                                        &HostSessionRequest {
                                            lease: self.lease.clone(),
                                            session: id,
                                        },
                                    )
                                    .await?;
                                MediaPath {
                                    local: plan.host.ok_or(PeerError::Unreachable)?.media,
                                    remote: plan.controller.ok_or(PeerError::Unreachable)?.media,
                                }
                            } else {
                                self.io.direct_media(&physical, path.local.port())?
                            };
                            Ok(Some(expected))
                        }
                        None => Ok(None),
                    }
                },
                || async {
                    if self.api.consume(&self.lease, id).await? != approved {
                        return Err(PeerError::Authorization);
                    }
                    Ok(())
                },
            )
            .await?;
        let mut peer = self.migrate(peer, None).await?;
        peer.supervisor = Some(self.supervise(&peer, None));
        Ok(Some(peer))
    }
    /// This is the concrete direct connector. The routing owner decides whether
    /// candidates are LAN or public P2P and whether to try the current relay next.
    pub async fn connect_direct(
        &self,
        offer: &SessionOffer,
        permissions: Permissions,
        address: &PeerAddress,
    ) -> Result<ConnectedPeer, PeerError> {
        self.connect_path(offer, permissions, address, Route::Lan)
            .await
    }
    async fn connect_path(
        &self,
        offer: &SessionOffer,
        permissions: Permissions,
        address: &PeerAddress,
        route: Route,
    ) -> Result<ConnectedPeer, PeerError> {
        let grant = self.controller_grant(offer)?;
        let connection = self
            .io
            .connect(address.reliable, offer.host.certificate)
            .await?;
        self.connect_established(
            PendingConnection(Some(connection)),
            offer,
            &grant,
            permissions,
            address,
            route,
        )
        .await
    }
    fn controller_grant(&self, offer: &SessionOffer) -> Result<VerifiedGrant, PeerError> {
        let grant = offer
            .verify(self.api.signing_key(), self.api.server(), now())
            .map_err(|_| PeerError::Authorization)?;
        if grant.grant().controller != self.descriptor.identity
            || grant.grant().controller_epoch != self.lease.epoch
            || grant.grant().controller_noise != self.profile.noise_key()
        {
            return Err(PeerError::Authorization);
        }
        Ok(grant)
    }
    async fn connect_established(
        &self,
        pending: PendingConnection,
        offer: &SessionOffer,
        grant: &VerifiedGrant,
        permissions: Permissions,
        address: &PeerAddress,
        route: Route,
    ) -> Result<ConnectedPeer, PeerError> {
        let connection = pending.0.as_ref().ok_or(PeerError::Unreachable)?.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            self.connect_handshake(
                connection.clone(),
                offer,
                grant,
                permissions,
                address,
                route,
            ),
        )
        .await
        .unwrap_or(Err(PeerError::Deadline));
        if result.is_ok() {
            pending.commit();
        }
        result
    }
    async fn connect_handshake(
        &self,
        connection: quinn::Connection,
        offer: &SessionOffer,
        grant: &VerifiedGrant,
        permissions: Permissions,
        address: &PeerAddress,
        route: Route,
    ) -> Result<ConnectedPeer, PeerError> {
        let (mut tx, rx) = connection.open_bi().await.map_err(TransportError::from)?;
        transport::write_control(
            &mut tx,
            &foldvia_protocol::network::ConnectHello::Session(SessionHello {
                authorization: offer.authorization.clone(),
                purpose: StreamPurpose::Control,
                permissions,
                peer: self.descriptor.clone(),
            }),
        )
        .await?;
        let context = SessionContext {
            grant: grant.clone(),
            permissions,
            remote: offer.host.clone(),
        };
        let path = if permissions.needs_media() {
            Some(MediaPath {
                local: if route == Route::Peer {
                    self.observed()
                        .await?
                        .local
                        .ok_or(PeerError::Unreachable)?
                        .media
                } else {
                    self.io.local_media(&connection)?
                },
                remote: address.media,
            })
        } else {
            None
        };
        let peer = self
            .io
            .controller_session(connection, (tx, rx), context, route, path, None)
            .await?;
        let mut peer = self.migrate(peer, Some(offer.relay_secret.clone())).await?;
        peer.supervisor = Some(self.supervise(&peer, Some(offer.relay_secret.clone())));
        Ok(peer)
    }
    pub fn shutdown(&self) {
        self.close_scope(0, b"scope closed");
    }
    pub(crate) fn registration_expired(&self) {
        self.close_scope(
            foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE,
            b"registration expired",
        );
    }
    fn close_scope(&self, code: u32, reason: &[u8]) {
        if let Some(network) = &self.network {
            network.shutdown();
        }
        self.endpoint.close(code.into(), reason);
        self.media.shutdown();
    }
    fn supervise(
        &self,
        peer: &ConnectedPeer,
        secret: Option<Secret>,
    ) -> tokio::task::JoinHandle<()> {
        let connection = peer.connection.clone();
        let media = peer.media.as_ref().map(Arc::downgrade);
        let session = peer.session;
        let role = peer.role();
        let permissions = peer.permissions();
        let termination = peer.termination.clone();
        let carrier_drained = peer.migration.as_ref().map(|m| m.paths.completion());
        let api = self.api.clone();
        let lease = self.lease.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut valid_until = tokio::time::Instant::now()
                + Duration::from_secs(foldvia_protocol::SESSION_LEASE_SECONDS);
            loop {
                tokio::select! {_=tick.tick()=>{},_=connection.closed()=>break}
                let requested_at = tokio::time::Instant::now();
                let renew = async {
                    let admission = match role {
                        SessionRole::Host => api.host_admission(&lease, session).await,
                        SessionRole::Controller => match &secret {
                            Some(secret) => {
                                api.admission(&SessionCredential {
                                    session,
                                    role,
                                    secret: secret.clone(),
                                })
                                .await
                            }
                            None => Err(ServiceError::Identity),
                        },
                    };
                    if matches!(
                        &admission,
                        Ok(Admission::Expired) | Err(ServiceError::Rejected(401))
                    ) && api.registration_stale(&lease).await?
                    {
                        return Ok(None);
                    }
                    Ok::<_, ServiceError>(Some(admission?))
                };
                let admission = tokio::select! {result=tokio::time::timeout_at(valid_until,renew)=>result,_=connection.closed()=>break};
                match &admission {
                    Ok(Ok(Some(Admission::Approved(p)))) if *p == permissions => {
                        valid_until = requested_at
                            + Duration::from_secs(foldvia_protocol::SESSION_LEASE_SECONDS);
                        continue;
                    }
                    Ok(Err(error))
                        if error.unavailable() && tokio::time::Instant::now() < valid_until =>
                    {
                        continue;
                    }
                    _ => {}
                }
                let unavailable = admission.is_err()
                    || matches!(&admission,Ok(Err(error)) if error.unavailable())
                    || matches!(&admission, Ok(Ok(Some(Admission::RegistrationExpired))));
                termination.close(
                    &connection,
                    if unavailable {
                        LocalEnd::Unavailable
                    } else if matches!(admission, Ok(Ok(None))) {
                        LocalEnd::Registration
                    } else {
                        LocalEnd::Authorization
                    },
                    b"session supervision ended",
                );
                if let Some(media) = media.as_ref().and_then(|m| m.upgrade()) {
                    media.close();
                }
                break;
            }
            // During local registration refresh let the authenticated carrier
            // shutdown reach the peer before clearing its server admission.
            // Otherwise the same refresh can be mistaken for a revocation.
            if termination.refreshing_registration()
                && let Some(mut finished) = carrier_drained
            {
                let _ =
                    tokio::time::timeout(Duration::from_secs(1), finished.wait_for(|done| *done))
                        .await;
            }
            // This connection owns the monitor's lifetime. Peer drop closes it;
            // keep the task alive for the bounded revocation request so closed
            // sessions cannot retain a host's server quota for 24 hours.
            let finished = match role {
                SessionRole::Host => {
                    api.post_empty(
                        "session/host/finish",
                        &HostSessionRequest { lease, session },
                    )
                    .await
                }
                SessionRole::Controller => match secret {
                    Some(secret) => {
                        api.post_empty(
                            "session/finish",
                            &SessionCredential {
                                session,
                                role,
                                secret,
                            },
                        )
                        .await
                    }
                    None => return,
                },
            };
            if let Err(error) = finished {
                tracing::debug!(%error, "session revocation not acknowledged; session lease expiry remains the server cleanup bound");
            }
        })
    }
}
impl std::ops::Deref for PeerNode {
    type Target = LocalEndpoint;
    fn deref(&self) -> &Self::Target {
        &self.io
    }
}
impl ConnectedPeer {
    #[cfg(windows)]
    pub(crate) fn close_media_unavailable(&self) {
        if self.connection.close_reason().is_none() {
            self.termination.close(
                &self.connection,
                LocalEnd::Unavailable,
                b"native media unavailable",
            );
        }
    }
    pub fn network_interrupted(&self) -> bool {
        self.termination.interrupted(&self.connection)
    }
    pub(crate) fn interruption(&self) -> Option<Interruption> {
        self.network_interrupted().then(|| {
            if self
                .termination
                .0
                .load(std::sync::atomic::Ordering::Acquire)
                == LocalEnd::Registration as u8
            {
                Interruption::Registration
            } else {
                Interruption::Network
            }
        })
    }
    pub fn adaptive_paths(&self) -> bool {
        self.migration.is_some()
    }
    pub fn path_generation(&self) -> u64 {
        self.migration.as_ref().map_or(0, |m| m.paths.generation())
    }
    #[cfg(windows)]
    pub(crate) fn recover_path(&self) -> bool {
        self.migration.as_ref().is_some_and(|m| m.paths.recover())
    }
    pub fn route(&self) -> Route {
        self.migration
            .as_ref()
            .map_or(self.route, |m| m.paths.route())
    }
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }
    pub fn remote_identity(&self) -> foldvia_protocol::DeviceId {
        self.streams.remote_identity()
    }
    pub fn media(&self) -> Result<&Arc<MediaLink>, PeerError> {
        self.media.as_ref().ok_or(PeerError::Authorization)
    }
    pub fn permissions(&self) -> Permissions {
        self.streams.permissions()
    }
    pub fn role(&self) -> SessionRole {
        self.streams.role()
    }
    pub fn take_control(&mut self) -> Result<SecureStream, PeerError> {
        self.control.take().ok_or(PeerError::Authorization)
    }
    pub fn take_media_receiver(&mut self) -> Result<MediaInbox, PeerError> {
        self.incoming.take().ok_or(PeerError::Authorization)
    }
    pub async fn open_stream(&self, purpose: StreamPurpose) -> Result<SecureStream, PeerError> {
        self.streams.open(purpose).await
    }
    pub async fn accept_stream(&self, purpose: StreamPurpose) -> Result<SecureStream, PeerError> {
        self.streams.receive(purpose).await
    }
}
impl Drop for ConnectedPeer {
    fn drop(&mut self) {
        if let Some(migration) = &self.migration {
            migration.paths.finish(self.network_interrupted());
        }
        // The monitor observes this close and completes its bounded server
        // revocation. Aborting it here would leak the server authorization.
        drop(self.supervisor.take());
        if let Some(media) = &self.media {
            media.close();
        }
        if self.connection.close_reason().is_none() {
            self.connection.close(0u32.into(), b"session ended");
        }
    }
}
impl Drop for PeerNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_availability_keeps_authorization_and_unknown_errors_terminal() {
        for reason in [
            quinn::ConnectionError::TimedOut,
            quinn::ConnectionError::Reset,
            quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                error_code: foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
                reason: bytes::Bytes::new(),
            }),
        ] {
            let error = TransportError::from(quinn::ReadExactError::ReadError(
                quinn::ReadError::ConnectionLost(reason),
            ));
            assert!(PeerError::Transport(error).path_unavailable());
        }
        for kind in [
            std::io::ErrorKind::NetworkUnreachable,
            std::io::ErrorKind::HostUnreachable,
            std::io::ErrorKind::NetworkDown,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::AddrNotAvailable,
        ] {
            assert!(PeerError::Transport(TransportError::Io(kind.into())).path_unavailable());
            assert!(PeerError::Interfaces(kind.into()).path_unavailable());
        }
        for error in [
            PeerError::Authorization,
            PeerError::Transport(TransportError::Quic(quinn::ConnectionError::LocallyClosed)),
            PeerError::Transport(TransportError::Quic(
                quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                    error_code: 2u32.into(),
                    reason: bytes::Bytes::new(),
                }),
            )),
            PeerError::Transport(TransportError::Authentication),
            PeerError::Transport(TransportError::Protocol(
                foldvia_protocol::ProtocolError::Authorization,
            )),
            PeerError::Transport(TransportError::Connection("network unreachable".into())),
            PeerError::Transport(TransportError::Io(
                std::io::ErrorKind::PermissionDenied.into(),
            )),
            PeerError::Transport(TransportError::State),
        ] {
            assert!(!error.path_unavailable());
        }
    }
    #[tokio::test]
    async fn revocation_dominates_concurrent_media_termination() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for order in 0..3 {
                let identity = QuicIdentity::generate().unwrap();
                let pin = identity.fingerprint();
                let server = transport::listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
                let client = transport::client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
                let (remote, local) = tokio::join!(
                    async { server.accept().await.unwrap().await.unwrap() },
                    async {
                        client
                            .connect(server.local_addr().unwrap(), "remotelink")
                            .unwrap()
                            .await
                            .unwrap()
                    },
                );
                let termination = LocalTermination::default();
                let barrier = std::sync::Barrier::new(2);
                match order {
                    0 => {
                        termination.close(&local, LocalEnd::Unavailable, b"media unavailable");
                        assert!(termination.interrupted(&local));
                        termination.revoke(&local, b"revoked");
                    }
                    1 => {
                        termination.revoke(&local, b"revoked");
                        termination.close(&local, LocalEnd::Unavailable, b"media unavailable");
                    }
                    _ => std::thread::scope(|scope| {
                        scope.spawn(|| {
                            barrier.wait();
                            termination.revoke(&local, b"revoked");
                        });
                        barrier.wait();
                        termination.close(&local, LocalEnd::Unavailable, b"media unavailable");
                    }),
                }
                assert!(!termination.interrupted(&local));
                assert!(matches!(
                    local.close_reason(),
                    Some(quinn::ConnectionError::LocallyClosed)
                ));
                tokio::time::timeout(Duration::from_secs(2), remote.closed())
                    .await
                    .unwrap();
            }
        })
        .await
        .expect("real termination policy check timed out");
    }
}
