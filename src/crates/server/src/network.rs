//! Current-server network service. Admission stays in Directory; these maps own
//! only bounded in-flight probes and paired transport resources.
use crate::{AppState, unix_time};
mod relay_io;
use ed25519_dalek::{Signature, VerifyingKey};
use foldvia_protocol::{SessionId, network::*, signaling::*};
use foldvia_transport::{
    self as transport, QuicIdentity, TransportError,
    nat::{self, Packet},
};
pub use relay_io::TrafficSnapshot;
use relay_io::{Traffic, bridge};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Semaphore, oneshot},
    task::JoinHandle,
};
type Stream = (quinn::SendStream, quinn::RecvStream);
fn deadline(stage: &'static str) -> TransportError {
    TransportError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, stage))
}
enum RelayStop {
    Closed,
    RegistrationExpired,
}
/// Result of one relay authorization re-check.
enum RelayDecision {
    Continue,
    Registration,
    Ended,
}
enum RelayStream {
    Control,
    Auxiliary,
}
struct Probe {
    ticket: ProbeTicket,
    lease: DeviceLease,
    reliable: SocketAddr,
    expires: Instant,
    challenge: Option<(SocketAddr, [u8; 32])>,
    received: u16,
}
struct RelayPeer {
    tunnel: Option<SessionId>,
    _slot: tokio::sync::OwnedSemaphorePermit,
    connection: quinn::Connection,
    stream: Stream,
    credential: SessionCredential,
    permissions: foldvia_protocol::Permissions,
    media: Option<SocketAddr>,
    send_key: Secret,
}
struct Waiter {
    token: [u8; 16],
    role: SessionRole,
    sender: oneshot::Sender<RelayPeer>,
}
enum RelayEntry {
    Waiting(Waiter),
    Active([u8; 16]),
}
type Waiting = Arc<Mutex<HashMap<SessionId, RelayEntry>>>;
struct WaitSlot {
    session: SessionId,
    token: [u8; 16],
    waiting: Waiting,
}
impl Drop for WaitSlot {
    fn drop(&mut self) {
        if let Ok(mut waiting) = self.waiting.lock()
            && waiting.get(&self.session).is_some_and(|entry| match entry {
                RelayEntry::Waiting(w) => w.token == self.token,
                RelayEntry::Active(token) => *token == self.token,
            })
        {
            waiting.remove(&self.session);
        }
    }
}
type Observers = Arc<Mutex<HashMap<foldvia_protocol::DeviceId, quinn::Connection>>>;
struct ObserverSlot {
    device: foldvia_protocol::DeviceId,
    connection: usize,
    observers: Observers,
}
impl Drop for ObserverSlot {
    fn drop(&mut self) {
        if let Ok(mut observers) = self.observers.lock()
            && observers
                .get(&self.device)
                .is_some_and(|c| c.stable_id() == self.connection)
        {
            observers.remove(&self.device);
        }
    }
}
struct NativePeer {
    address: SocketAddr,
    auth: transport::relay::Receiver,
}
struct MediaRoute {
    permissions: foldvia_protocol::Permissions,
    a: NativePeer,
    b: NativePeer,
}
struct Runtime {
    traffic: Arc<Traffic>,
    state: AppState,
    observers: Observers,
    probes: Mutex<HashMap<[u8; 32], Probe>>,
    waiting: Waiting,
    media: Mutex<HashMap<SessionId, MediaRoute>>,
    slots: Arc<Semaphore>,
}
pub struct NetworkServer {
    traffic: Arc<Traffic>,
    endpoint: quinn::Endpoint,
    workers: Vec<JoinHandle<()>>,
}
impl NetworkServer {
    /// Process-local forwarded payload totals, without account IDs or contents.
    pub fn traffic(&self) -> TrafficSnapshot {
        self.traffic.snapshot()
    }

    /// Aggregate endpoint counters for capacity diagnostics.
    pub fn quic_stats(&self) -> quinn::EndpointStats {
        self.endpoint.stats()
    }

    pub fn start(
        state: &mut AppState,
        reliable: SocketAddr,
        media: SocketAddr,
    ) -> Result<Self, TransportError> {
        if state.network.is_some() {
            return Err(TransportError::State);
        }
        let identity = QuicIdentity::generate()?;
        let certificate = identity.fingerprint();
        let endpoint = transport::listen_service(reliable, identity)?;
        let udp = Arc::new(transport::bind_udp(media)?);
        let max_sessions = state.store.limits.remote_sessions;
        let traffic = Arc::new(Traffic::default());
        let capacity = max_sessions
            .checked_mul(4)
            .and_then(|n| n.checked_add(state.store.limits.online_devices))
            .filter(|n| *n <= Semaphore::MAX_PERMITS)
            .ok_or(TransportError::State)?;
        state.network = Some(NetworkService {
            reliable_port: endpoint.local_addr()?.port(),
            media_port: udp.local_addr()?.port(),
            certificate,
        });
        let runtime = Arc::new(Runtime {
            traffic: traffic.clone(),
            state: state.clone(),
            observers: Arc::new(Mutex::new(HashMap::new())),
            probes: Mutex::new(HashMap::new()),
            waiting: Arc::new(Mutex::new(HashMap::new())),
            media: Mutex::new(HashMap::new()),
            slots: Arc::new(Semaphore::new(capacity)),
        });
        let listener = endpoint.clone();
        let accept_runtime = runtime.clone();
        let accept = tokio::spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            // This bounds unauthenticated work, independently of online capacity.
            let handshakes = Arc::new(Semaphore::new(256));
            loop {
                tokio::select! {
                    incoming=listener.accept()=>{let Some(incoming)=incoming else {break};if !incoming.remote_address_validated(){let _=incoming.retry();continue}let Ok(slot)=handshakes.clone().try_acquire_owned() else {incoming.refuse();continue};let r=accept_runtime.clone();jobs.spawn(async move {if let Err(error)=r.connection(incoming,slot).await{tracing::debug!(%error,"network connection ended");}});},
                    _=jobs.join_next(),if !jobs.is_empty()=>{},
                }
            }
        });
        let native = tokio::spawn(async move {
            let mut bytes = [0; transport::UDP_RECEIVE_BYTES];
            loop {
                let Ok((n, source)) = transport::recv_udp(&udp, &mut bytes).await else {
                    break;
                };
                let source = transport::canonical_address(source);
                if let Some(id) = nat::ticket_id(&bytes[..n]) {
                    let response = runtime.probe(id, source, &bytes[..n]);
                    if let Ok(Some(response)) = response {
                        let _ = udp
                            .send_to(
                                &response,
                                transport::socket_destination(
                                    udp.local_addr().unwrap_or(media),
                                    source,
                                ),
                            )
                            .await;
                    }
                    continue;
                }
                let Ok(session) = transport::relay::session_id(&bytes[..n]) else {
                    continue;
                };
                let destination = runtime.media.lock().ok().and_then(|mut routes| {
                    let route = routes.get_mut(&session)?;
                    if !transport::udp::Purpose::try_from(bytes[1])
                        .ok()?
                        .permitted(route.permissions)
                    {
                        return None;
                    }
                    let (sender, destination) = if source == route.a.address {
                        (&mut route.a, route.b.address)
                    } else if source == route.b.address {
                        (&mut route.b, route.a.address)
                    } else {
                        return None;
                    };
                    sender
                        .auth
                        .verify(&bytes[..n])
                        .ok()
                        .map(|packet| (destination, packet.len()))
                });
                if let Some((destination, length)) = destination {
                    let bytes_purpose = bytes[1];
                    let forwarded = udp
                        .send_to(
                            &bytes[..length],
                            transport::socket_destination(
                                udp.local_addr().unwrap_or(media),
                                destination,
                            ),
                        )
                        .await;
                    if let Ok(bytes) = forwarded {
                        runtime.traffic.media_forwarded(
                            bytes,
                            transport::udp::Purpose::try_from(bytes_purpose)
                                .expect("validated envelope purpose"),
                        );
                    }
                } else {
                    runtime.traffic.media_rejected();
                }
            }
        });
        Ok(Self {
            traffic,
            endpoint,
            workers: vec![accept, native],
        })
    }
}
impl Drop for NetworkServer {
    fn drop(&mut self) {
        self.endpoint.close(
            foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
            b"network service stopped",
        );
        for worker in &self.workers {
            worker.abort();
        }
    }
}
impl Runtime {
    fn probe(
        &self,
        id: [u8; 32],
        source: SocketAddr,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, TransportError> {
        let mut probes = self.probes.lock().map_err(|_| TransportError::State)?;
        let Some(probe) = probes.get_mut(&id).filter(|p| p.expires > Instant::now()) else {
            return Ok(None);
        };
        let packet = nat::decode(&probe.ticket, false, bytes)?;
        if probe.received >= 64 {
            return Ok(None);
        }
        probe.received += 1;
        let packet = match packet {
            Packet::Request => {
                let (address, cookie) = *probe
                    .challenge
                    .get_or_insert_with(|| (source, rand::random()));
                if address != source {
                    return Ok(None);
                }
                Packet::Challenge { address, cookie }
            }
            Packet::Confirm { cookie } if probe.challenge == Some((source, cookie)) => {
                self.state
                    .directory
                    .lock()
                    .map_err(|_| TransportError::State)?
                    .observed(
                        &probe.lease,
                        ObservedPath {
                            reliable: probe.reliable,
                            media: source,
                        },
                        unix_time(),
                    )
                    .map_err(|_| TransportError::Authentication)?;
                Packet::Verified { address: source }
            }
            _ => return Ok(None),
        };
        Ok(Some(nat::encode(&probe.ticket, true, &packet)?))
    }
    async fn connection(
        self: Arc<Self>,
        incoming: quinn::Incoming,
        handshake: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<(), TransportError> {
        let connection = tokio::time::timeout(Duration::from_secs(3), incoming)
            .await
            .map_err(|_| deadline("QUIC handshake deadline expired"))?
            .map_err(TransportError::from)?;
        let result = self.handle(&connection, handshake).await;
        // A successful relay handoff transfers this connection to its paired worker.
        if !matches!(result, Ok(true)) && connection.close_reason().is_none() {
            // The close code is the client's retry contract: reporting an
            // availability failure as an identity failure made the peer treat a
            // transient server condition as final and drop the whole session.
            let code = match &result {
                Err(TransportError::Authentication) => 2u32,
                Err(_) => foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE,
                Ok(_) => 0,
            };
            connection.close(code.into(), b"network exchange ended");
        }
        result.map(|_| ())
    }
    async fn handle(
        self: &Arc<Self>,
        connection: &quinn::Connection,
        handshake: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<bool, TransportError> {
        let (mut tx, mut rx) = tokio::time::timeout(Duration::from_secs(5), connection.accept_bi())
            .await
            .map_err(|_| deadline("network stream deadline expired"))?
            .map_err(TransportError::from)?;
        let hello: NetworkHello =
            tokio::time::timeout(Duration::from_secs(5), transport::read_control(&mut rx))
                .await
                .map_err(|_| deadline("network hello deadline expired"))??;
        let descriptor = self
            .state
            .directory
            .lock()
            .map_err(|_| TransportError::State)?
            .network_identity(&hello.lease, unix_time())
            .map_err(|_| TransportError::Authentication)?;
        let mut exporter = [0; 32];
        connection
            .export_keying_material(&mut exporter, b"RemoteLink server network v4", b"")
            .map_err(|_| TransportError::Authentication)?;
        let key = VerifyingKey::from_bytes(&descriptor.signing_key)
            .map_err(|_| TransportError::Authentication)?;
        key.verify_strict(
            &hello
                .signing_bytes(&exporter)
                .map_err(|_| TransportError::Authentication)?,
            &Signature::from_slice(&hello.signature).map_err(|_| TransportError::Authentication)?,
        )
        .map_err(|_| TransportError::Authentication)?;
        drop(handshake);
        let _slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| TransportError::State)?;
        match &hello.action {
            NetworkAction::Observe => {
                let old = self
                    .observers
                    .lock()
                    .map_err(|_| TransportError::State)?
                    .insert(hello.lease.device, connection.clone());
                if let Some(old) = old {
                    old.close(0u32.into(), b"new device observation connection");
                }
                let _observer = ObserverSlot {
                    device: hello.lease.device,
                    connection: connection.stable_id(),
                    observers: self.observers.clone(),
                };
                loop {
                    self.state
                        .directory
                        .lock()
                        .map_err(|_| TransportError::State)?
                        .network_identity(&hello.lease, unix_time())
                        .map_err(|_| TransportError::Authentication)?;
                    let ticket = ProbeTicket {
                        id: rand::random(),
                        key: Secret::random(),
                    };
                    let reliable = transport::canonical_address(connection.remote_address());
                    {
                        let mut probes = self.probes.lock().map_err(|_| TransportError::State)?;
                        probes.retain(|_, p| {
                            p.expires > Instant::now() && p.lease.device != hello.lease.device
                        });
                        if probes.len() >= self.state.store.limits.online_devices {
                            return Err(TransportError::State);
                        }
                        probes.insert(
                            ticket.id,
                            Probe {
                                ticket: ticket.clone(),
                                lease: hello.lease.clone(),
                                reliable,
                                expires: Instant::now() + Duration::from_secs(60),
                                challenge: None,
                                received: 0,
                            },
                        );
                    }
                    transport::write_control(&mut tx, &Observation { reliable, ticket }).await?;
                    tokio::time::timeout(
                        Duration::from_secs(35),
                        transport::read_control::<bool>(&mut rx),
                    )
                    .await
                    .map_err(|_| deadline("network observation renewal deadline expired"))??;
                }
            }
            NetworkAction::Relay { .. } | NetworkAction::Tunnel { .. } => {
                let tunnel = match &hello.action {
                    NetworkAction::Tunnel { tunnel, .. } => Some(*tunnel),
                    _ => None,
                };
                let state = self.state.clone();
                let (credential, permissions, observed) = tokio::task::spawn_blocking(move || {
                    state
                        .directory
                        .lock()
                        .map_err(|_| TransportError::State)?
                        .relay_authority(&state.store, &hello, unix_time())
                        .map_err(|_| TransportError::Authentication)
                })
                .await
                .map_err(|_| TransportError::State)??;
                let session = tunnel.unwrap_or(credential.session);
                let role = credential.role;
                let peer = RelayPeer {
                    tunnel,
                    _slot,
                    connection: connection.clone(),
                    stream: (tx, rx),
                    credential,
                    permissions,
                    media: observed.map(|p| p.media),
                    send_key: Secret::random(),
                };
                let (sender, receiver) = oneshot::channel();
                let token = rand::random();
                let previous = {
                    let mut waiting = self.waiting.lock().map_err(|_| TransportError::State)?;
                    if waiting.get(&session).is_some_and(|entry| match entry {
                        RelayEntry::Waiting(w) => w.role == role,
                        RelayEntry::Active(_) => true,
                    }) {
                        return Err(TransportError::Authentication);
                    }
                    match waiting.remove(&session) {
                        Some(RelayEntry::Waiting(previous)) => {
                            waiting.insert(session, RelayEntry::Active(previous.token));
                            Some(previous)
                        }
                        Some(RelayEntry::Active(_)) => return Err(TransportError::State),
                        None => {
                            waiting.insert(
                                session,
                                RelayEntry::Waiting(Waiter {
                                    token,
                                    role,
                                    sender,
                                }),
                            );
                            None
                        }
                    }
                };
                if let Some(previous) = previous {
                    previous
                        .sender
                        .send(peer)
                        .map_err(|_| TransportError::State)?;
                    return Ok(true);
                }
                let _waiting = WaitSlot {
                    session,
                    token,
                    waiting: self.waiting.clone(),
                };
                let other = tokio::select! {r=tokio::time::timeout(Duration::from_secs(12),receiver)=>r.map_err(|_|deadline("relay pairing deadline expired"))?.map_err(|_|TransportError::State)?,_=connection.closed()=>return Err(TransportError::State)};
                self.relay(peer, other).await?;
                Ok(false)
            }
        }
    }
    async fn relay(&self, mut a: RelayPeer, mut b: RelayPeer) -> Result<(), TransportError> {
        let id = a.tunnel.unwrap_or(a.credential.session);
        validate_pair(
            &a.credential,
            a.permissions,
            a.tunnel,
            &b.credential,
            b.permissions,
            b.tunnel,
        )?;
        let (a_key, b_key) = (a.send_key.clone(), b.send_key.clone());
        let permissions = a.permissions;
        if (a.permissions.needs_media() || a.tunnel.is_some())
            && let (Some(a), Some(b)) = (a.media, b.media)
        {
            self.media
                .lock()
                .map_err(|_| TransportError::State)?
                .insert(
                    id,
                    MediaRoute {
                        permissions,
                        a: NativePeer {
                            address: a,
                            auth: transport::relay::Receiver::new(a_key.clone()),
                        },
                        b: NativePeer {
                            address: b,
                            auth: transport::relay::Receiver::new(b_key.clone()),
                        },
                    },
                );
        }
        let result=async {
            transport::write_control(&mut a.stream.0,&RelayReady{session:id,send_key:a_key}).await?;
            transport::write_control(&mut b.stream.0,&RelayReady{session:id,send_key:b_key}).await?;
            let ac=a.connection.clone();let bc=b.connection.clone();
            let traffic=self.traffic.clone();
            let mut streams=tokio::task::JoinSet::new();streams.spawn(async move {(RelayStream::Control,bridge(a.stream,b.stream,transport::CONTROL_STREAM_PRIORITY,traffic).await)});
            let mut tick=tokio::time::interval(Duration::from_secs(3));
            loop {tokio::select! {
                incoming=ac.accept_bi(),if streams.len()<transport::MAX_BIDI_STREAMS=>{let incoming=incoming.map_err(TransportError::from)?;streams.spawn(relay_auxiliary(incoming,bc.clone(),self.traffic.clone()));},
                incoming=bc.accept_bi(),if streams.len()<transport::MAX_BIDI_STREAMS=>{let incoming=incoming.map_err(TransportError::from)?;streams.spawn(relay_auxiliary(incoming,ac.clone(),self.traffic.clone()));},
                _=ac.closed()=>return Ok(RelayStop::Closed),_=bc.closed()=>return Ok(RelayStop::Closed),
                Some(result)=streams.join_next(),if !streams.is_empty()=>{
                    let (kind,result)=result.map_err(|_|TransportError::State)?;
                    match kind {RelayStream::Control=>result?,RelayStream::Auxiliary=>if let Err(error)=result {tracing::debug!(%error,"auxiliary relay stream ended; session remains active");}}
                },
                _=tick.tick()=>{
                    let state=self.state.clone();let x=a.credential.clone();let y=b.credential.clone();let permissions=a.permissions;
                    let decision=tokio::task::spawn_blocking(move||{
                        let mut d=state.directory.lock().map_err(|_| TransportError::State)?;
                        let mut registration= false;
                        for credential in [x,y] {match d.admission(&state.store,&credential,unix_time()) {
                            Ok(Admission::Approved(p)) if p==permissions=>{},
                            // The registration epoch rotated: the session can be
                            // re-established, so report it as unavailable.
                            Ok(Admission::RegistrationExpired)=>registration=true,
                            // The session record is gone (one side finished, the
                            // lease ran out or the account was unbound): that is a
                            // normal end, not an identity failure.
                            Ok(Admission::Expired) | Ok(Admission::Denied)=>return Ok(RelayDecision::Ended),
                            _=>return Err(TransportError::Authentication),
                        }}Ok(if registration {RelayDecision::Registration} else {RelayDecision::Continue})
                    }).await.map_err(|_|TransportError::State)?;
                    match decision? {
                        RelayDecision::Continue => {}
                        RelayDecision::Registration => return Ok(RelayStop::RegistrationExpired),
                        RelayDecision::Ended => return Ok(RelayStop::Closed),
                    }
                }
            }}
        }.await;
        if let Ok(mut media) = self.media.lock() {
            media.remove(&id);
        }
        let closed = [a.connection.close_reason(), b.connection.close_reason()];
        let code = if matches!(&result, Err(TransportError::Authentication)) {
            2
        } else if matches!(result, Ok(RelayStop::RegistrationExpired))
            || closed.iter().flatten().any(transport::network_interruption)
        {
            foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE
        } else {
            0
        };
        for connection in [&a.connection, &b.connection] {
            if connection.close_reason().is_none() {
                connection.close(code.into(), b"relay ended");
            }
        }
        // Logical session supervision (or its bounded lease) owns revocation.
        // Retiring a bootstrap/standby transport must not revoke a live path.
        result.map(|_| ())
    }
}
async fn relay_auxiliary(
    incoming: Stream,
    target: quinn::Connection,
    traffic: Arc<Traffic>,
) -> (RelayStream, Result<(), TransportError>) {
    let result = async {
        let outgoing = target.open_bi().await.map_err(TransportError::from)?;
        bridge(incoming, outgoing, transport::BULK_STREAM_PRIORITY, traffic).await
    }
    .await;
    (RelayStream::Auxiliary, result)
}

// Directory authenticated each endpoint independently; pairing must preserve
// the original logical authorization even when path IDs collide.
fn validate_pair(
    a: &SessionCredential,
    ap: foldvia_protocol::Permissions,
    at: Option<SessionId>,
    b: &SessionCredential,
    bp: foldvia_protocol::Permissions,
    bt: Option<SessionId>,
) -> Result<(), TransportError> {
    if a.session != b.session || a.role == b.role || ap != bp || at != bt {
        return Err(TransportError::Authentication);
    }
    Ok(())
}
#[cfg(test)]
mod pairing_tests {
    use super::*;
    #[test]
    fn colliding_path_sets_cannot_pair_different_business_sessions() {
        let a = SessionCredential {
            session: SessionId::random(),
            role: SessionRole::Host,
            secret: Secret::random(),
        };
        let mut b = SessionCredential {
            session: SessionId::random(),
            role: SessionRole::Controller,
            secret: Secret::random(),
        };
        let permissions = foldvia_protocol::Permissions {
            files: true,
            ..Default::default()
        };
        let tunnel = Some(SessionId::random());
        assert!(validate_pair(&a, permissions, tunnel, &b, permissions, tunnel).is_err());
        b.session = a.session;
        assert!(validate_pair(&a, permissions, tunnel, &b, permissions, tunnel).is_ok());
        b.role = SessionRole::Host;
        assert!(validate_pair(&a, permissions, tunnel, &b, permissions, tunnel).is_err());
    }
}
