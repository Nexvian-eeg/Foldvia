//! Exactly one native-UDP receive task per local endpoint; sessions never race
//! recv_from on a shared socket. The hub routes ciphertext and owns no media policy.
use crate::{
    TransportError, bind_udp, canonical_address,
    udp::{self, MediaReceiver, MediaSender, Purpose, ReceivedDatagram, Role, session_crypto},
};
use foldvia_protocol::SessionId;
use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Waker},
};
use tokio::{net::UdpSocket, sync::mpsc};
use zeroize::Zeroizing;

struct Slot {
    remote: SocketAddr,
    sender: mpsc::Sender<(SocketAddr, Vec<u8>)>,
    route: Arc<Route>,
}
type Registry = Mutex<HashMap<SessionId, Slot>>;
type Probes = Mutex<HashMap<[u8; 32], (SocketAddr, mpsc::Sender<Vec<u8>>)>>;
struct ProbeSlot {
    id: [u8; 32],
    probes: Arc<Probes>,
}
impl Drop for ProbeSlot {
    fn drop(&mut self) {
        if let Ok(mut probes) = self.probes.lock() {
            probes.remove(&self.id);
        }
    }
}
struct Route {
    allowed: Mutex<Vec<SocketAddr>>,
    session: SessionId,
    registry: Weak<Registry>,
    closed: AtomicBool,
    overruns: AtomicU64,
    rejected: AtomicU64,
    send_failures: AtomicU64,
    control: OnceLock<ControlLifetime>,
}
type ControlClosed = Pin<Box<dyn Future<Output = quinn::ConnectionError> + Send + Sync>>;
fn control_closed(connection: &quinn::Connection) -> ControlClosed {
    let connection = connection.clone();
    Box::pin(async move { connection.closed().await })
}
struct ControlLifetime {
    connection: quinn::Connection,
    pending: Mutex<Option<ControlClosed>>,
}
impl ControlLifetime {
    fn ended(&self) -> bool {
        let Ok(mut pending) = self.pending.lock() else {
            return true;
        };
        let Some(notified) = pending.as_mut() else {
            return true;
        };
        // Reuse Quinn's close notification. Healthy media packets do not
        // acquire the reliable connection's I/O state lock.
        if notified
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
        {
            *pending = None;
            true
        } else {
            false
        }
    }
}
impl Route {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self.control.get().is_some_and(ControlLifetime::ended)
    }
    fn close(self: &Arc<Self>) {
        self.closed.store(true, Ordering::Release);
        if let Some(registry) = self.registry.upgrade()
            && let Ok(mut routes) = registry.lock()
            && routes
                .get(&self.session)
                .is_some_and(|s| Arc::ptr_eq(&s.route, self))
        {
            routes.remove(&self.session);
        }
    }
}
pub struct MediaHub {
    socket: Arc<UdpSocket>,
    registry: Arc<Registry>,
    probes: Arc<Probes>,
    worker: tokio::task::JoinHandle<()>,
    stopped: AtomicBool,
}
impl MediaHub {
    pub fn bind(address: SocketAddr) -> Result<Self, TransportError> {
        let socket = Arc::new(bind_udp(address)?);
        let registry = Arc::new(Registry::new(HashMap::new()));
        let receive_socket = socket.clone();
        let routes = registry.clone();
        let probes = Arc::new(Probes::new(HashMap::new()));
        let probe_routes = probes.clone();
        let worker = tokio::spawn(async move {
            let mut buffer = [0u8; crate::UDP_RECEIVE_BYTES];
            loop {
                let Ok((n, source)) = crate::recv_udp(&receive_socket, &mut buffer).await else {
                    break;
                };
                if let Some(id) = crate::nat::ticket_id(&buffer[..n]) {
                    if let Ok(probes) = probe_routes.lock()
                        && let Some((remote, sender)) = probes.get(&id)
                        && *remote == canonical_address(source)
                    {
                        let _ = sender.try_send(buffer[..n].to_vec());
                    }
                    continue;
                }
                let Ok(session) = udp::session_id(&buffer[..n]) else {
                    continue;
                };
                let Ok(routes) = routes.lock() else {
                    break;
                };
                if let Some(slot) = routes.get(&session)
                    && (slot.remote == canonical_address(source)
                        || slot
                            .route
                            .allowed
                            .lock()
                            .is_ok_and(|a| a.contains(&canonical_address(source))))
                    && !slot.route.closed.load(Ordering::Acquire)
                    && let Err(mpsc::error::TrySendError::Full(_)) = slot
                        .sender
                        .try_send((canonical_address(source), buffer[..n].to_vec()))
                {
                    slot.route.overruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Ok(Self {
            socket,
            registry,
            probes,
            worker,
            stopped: AtomicBool::new(false),
        })
    }
    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.socket.local_addr()?)
    }
    pub async fn observe(
        &self,
        server: SocketAddr,
        ticket: &foldvia_protocol::network::ProbeTicket,
    ) -> Result<SocketAddr, TransportError> {
        let (tx, mut rx) = mpsc::channel(8);
        {
            let mut probes = self.probes.lock().map_err(|_| TransportError::State)?;
            if self.stopped.load(Ordering::Acquire)
                || probes.len() >= 8
                || probes.contains_key(&ticket.id)
            {
                return Err(TransportError::State);
            }
            probes.insert(ticket.id, (canonical_address(server), tx));
        }
        let _slot = ProbeSlot {
            id: ticket.id,
            probes: self.probes.clone(),
        };
        let mut packet = crate::nat::Packet::Request;
        let mut retry = tokio::time::interval(std::time::Duration::from_millis(200));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let exchange = async {
            loop {
                tokio::select! {
                    _=retry.tick()=>{let bytes=crate::nat::encode(ticket,false,&packet)?;self.socket.send_to(&bytes,crate::socket_destination(self.local_addr()?,server)).await?;},
                    bytes=rx.recv()=>{let bytes=bytes.ok_or(TransportError::State)?;match crate::nat::decode(ticket,true,&bytes)? {
                        crate::nat::Packet::Challenge{cookie,..}=>packet=crate::nat::Packet::Confirm{cookie},
                        crate::nat::Packet::Verified{address}=>return Ok(address),
                        _=>return Err(TransportError::Authentication),
                    }}
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), exchange)
            .await
            .map_err(|_| TransportError::State)?
    }
    pub fn attach(
        &self,
        session: SessionId,
        remote: SocketAddr,
        master: Zeroizing<[u8; 32]>,
        role: Role,
    ) -> Result<MediaLink, TransportError> {
        let mut registry = self.registry.lock().map_err(|_| TransportError::State)?;
        if self.stopped.load(Ordering::Acquire)
            || registry.contains_key(&session)
            || registry.len() >= 32
        {
            return Err(TransportError::State);
        }
        let (tx, rx) = mpsc::channel(128);
        let route = Arc::new(Route {
            allowed: Mutex::new(Vec::new()),
            session,
            registry: Arc::downgrade(&self.registry),
            closed: AtomicBool::new(false),
            overruns: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            send_failures: AtomicU64::new(0),
            control: OnceLock::new(),
        });
        let remote = canonical_address(remote);
        registry.insert(
            session,
            Slot {
                remote,
                sender: tx,
                route: route.clone(),
            },
        );
        let (sender, receiver) = session_crypto(master, session, role);
        Ok(MediaLink {
            relay: None,
            socket: self.socket.clone(),
            remote,
            primary: Mutex::new(remote),
            sender: Mutex::new(sender),
            incoming: Mutex::new(Some(MediaInbox {
                inner: Inbox::Raw(Box::new(RawMediaInbox {
                    receiver,
                    incoming: rx,
                    route: route.clone(),
                    control_closed: None,
                })),
            })),
            route,
        })
    }
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut probes) = self.probes.lock() {
            probes.clear();
        }
        self.worker.abort();
        if let Ok(mut routes) = self.registry.lock() {
            for slot in routes.values() {
                slot.route.closed.store(true, Ordering::Release);
            }
            routes.clear();
        }
    }
}
impl Drop for MediaHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}
pub struct MediaLink {
    relay: Option<crate::relay::Sender>,
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    primary: Mutex<SocketAddr>,
    sender: Mutex<MediaSender>,
    incoming: Mutex<Option<MediaInbox>>,
    route: Arc<Route>,
}
impl MediaLink {
    /// Identifies this native UDP carrier. Adaptive sessions can replace the
    /// original carrier while retaining their application session ID.
    pub fn carrier_id(&self) -> SessionId {
        self.route.session
    }

    pub(crate) fn allow_paths(&self, candidates: &[SocketAddr]) -> Result<(), TransportError> {
        if candidates.len() > 16 {
            return Err(TransportError::State);
        }
        let mut allowed = self
            .route
            .allowed
            .lock()
            .map_err(|_| TransportError::State)?;
        if !allowed.is_empty() {
            return Err(TransportError::State);
        }
        *allowed = candidates
            .iter()
            .copied()
            .map(crate::canonical_address)
            .collect();
        Ok(())
    }
    pub(crate) fn select_path(&self, address: SocketAddr) -> Result<(), TransportError> {
        let address = crate::canonical_address(address);
        if address != self.remote
            && !self
                .route
                .allowed
                .lock()
                .map_err(|_| TransportError::State)?
                .contains(&address)
        {
            return Err(TransportError::Authentication);
        }
        *self.primary.lock().map_err(|_| TransportError::State)? = address;
        Ok(())
    }
    pub(crate) async fn send_path(
        &self,
        purpose: Purpose,
        data: &[u8],
        address: SocketAddr,
    ) -> Result<usize, TransportError> {
        let encrypted = self
            .sender
            .lock()
            .map_err(|_| TransportError::State)?
            .seal(purpose, data)?;
        self.send_wire_to(encrypted, address).await
    }

    /// Bind the committed session once. Handshake probes precede this binding;
    /// application traffic may never outlive its authorized reliable plane.
    pub fn bind_control(&self, connection: &quinn::Connection) -> Result<(), TransportError> {
        self.route
            .control
            .set(ControlLifetime {
                connection: connection.clone(),
                pending: Mutex::new(Some(control_closed(connection))),
            })
            .map_err(|_| TransportError::State)
    }
    pub fn path_send_failures(&self) -> u64 {
        self.route.send_failures.load(Ordering::Relaxed)
    }
    fn available_send(
        &self,
        result: Result<usize, TransportError>,
    ) -> Result<usize, TransportError> {
        match result {
            Err(TransportError::Io(error)) if crate::network_unavailable_io(&error) => {
                let count = self.route.send_failures.fetch_add(1, Ordering::Relaxed) + 1;
                if count.is_power_of_two() {
                    tracing::debug!(%error,count,"UDP path unavailable; retaining bounded path recovery");
                }
                Ok(0)
            }
            result => result,
        }
    }
    pub fn current_destination(&self) -> Result<SocketAddr, TransportError> {
        Ok(*self.primary.lock().map_err(|_| TransportError::State)?)
    }
    pub fn wire_overhead(&self) -> usize {
        foldvia_protocol::MEDIA_WIRE_OVERHEAD
            + if self.relay.is_some() {
                crate::relay::TAG_BYTES
            } else {
                0
            }
    }
    pub fn with_relay_auth(mut self, key: foldvia_protocol::signaling::Secret) -> Self {
        self.relay = Some(crate::relay::Sender::new(key));
        self
    }
    pub(crate) async fn send_close(
        &self,
        restore: bool,
        address: SocketAddr,
    ) -> Result<(), TransportError> {
        let encrypted = self
            .sender
            .lock()
            .map_err(|_| TransportError::State)?
            .seal(Purpose::Path, &[if restore { 3 } else { 2 }])?;
        let encrypted = match &self.relay {
            Some(relay) if address == self.remote => relay.seal(encrypted)?,
            _ => encrypted,
        };
        self.socket
            .send_to(
                &encrypted,
                crate::socket_destination(self.socket.local_addr()?, address),
            )
            .await?;
        Ok(())
    }
    pub(crate) fn record_overrun(&self) {
        self.route.overruns.fetch_add(1, Ordering::Relaxed);
    }
    pub fn queue_overruns(&self) -> u64 {
        self.route.overruns.load(Ordering::Relaxed)
    }
    pub fn rejected_packets(&self) -> u64 {
        self.route.rejected.load(Ordering::Relaxed)
    }
    pub async fn send(&self, purpose: Purpose, data: &[u8]) -> Result<usize, TransportError> {
        if self.route.closed.load(Ordering::Acquire) {
            return Err(TransportError::State);
        }
        let encrypted = self
            .sender
            .lock()
            .map_err(|_| TransportError::State)?
            .seal(purpose, data)?;
        self.send_wire(encrypted).await
    }
    pub async fn send_timed(
        &self,
        purpose: Purpose,
        sent_us: u64,
        data: &[u8],
    ) -> Result<usize, TransportError> {
        if self.route.closed.load(Ordering::Acquire) {
            return Err(TransportError::State);
        }
        let encrypted = self
            .sender
            .lock()
            .map_err(|_| TransportError::State)?
            .seal_timed(purpose, sent_us, data)?;
        self.send_wire(encrypted).await
    }
    async fn send_wire(&self, encrypted: bytes::Bytes) -> Result<usize, TransportError> {
        let address = *self.primary.lock().map_err(|_| TransportError::State)?;
        if address == self.remote {
            return self.available_send(self.send_wire_to(encrypted, address).await);
        }
        let sent = self.send_wire_to(encrypted.clone(), address).await;
        if matches!(&sent,Err(TransportError::Io(error)) if crate::network_unavailable_io(error)) {
            self.available_send(self.send_wire_to(encrypted, self.remote).await)
        } else {
            self.available_send(sent)
        }
    }
    async fn send_wire_to(
        &self,
        encrypted: bytes::Bytes,
        address: SocketAddr,
    ) -> Result<usize, TransportError> {
        if self.route.is_closed() {
            return Err(TransportError::State);
        }
        let encrypted = match &self.relay {
            Some(relay) if address == self.remote => relay.seal(encrypted)?,
            _ => encrypted,
        };
        Ok(self
            .socket
            .send_to(
                &encrypted,
                crate::socket_destination(self.socket.local_addr()?, address),
            )
            .await?)
    }
    /// Move receive/decryption ownership once, from handshake to session actor.
    pub fn take_receiver(&self) -> Result<MediaInbox, TransportError> {
        self.incoming
            .lock()
            .map_err(|_| TransportError::State)?
            .take()
            .ok_or(TransportError::State)
    }
    pub fn close(&self) {
        self.route.close();
    }
    /// Classify the reliable lifetime before releasing a routed media inbox.
    /// Endpoint::close notifies connection drivers asynchronously, so it cannot
    /// by itself order the consumer's channel closure after the close reason.
    pub(crate) fn close_control(&self, code: u32, reason: &[u8]) {
        if let Some(control) = self.route.control.get() {
            control.connection.close(code.into(), reason);
        }
    }
}
pub struct MediaInbox {
    inner: Inbox,
}
enum Inbox {
    Raw(Box<RawMediaInbox>),
    Routed(mpsc::Receiver<ReceivedDatagram>, u64),
}
impl MediaInbox {
    pub(crate) fn channel() -> (mpsc::Sender<ReceivedDatagram>, Self) {
        let (tx, rx) = mpsc::channel(128);
        (
            tx,
            Self {
                inner: Inbox::Routed(rx, 0),
            },
        )
    }
    pub fn highest_sequence(&self) -> u64 {
        match &self.inner {
            Inbox::Raw(r) => r.highest_sequence(),
            Inbox::Routed(_, highest) => *highest,
        }
    }
    pub async fn receive(&mut self) -> Result<ReceivedDatagram, TransportError> {
        match &mut self.inner {
            Inbox::Raw(r) => r.receive().await,
            Inbox::Routed(rx, highest) => {
                let p = rx.recv().await.ok_or(TransportError::State)?;
                *highest = (*highest).max(p.sequence);
                Ok(p)
            }
        }
    }
}
struct RawMediaInbox {
    receiver: MediaReceiver,
    incoming: mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    route: Arc<Route>,
    control_closed: Option<ControlClosed>,
}
impl RawMediaInbox {
    pub fn highest_sequence(&self) -> u64 {
        self.receiver.highest_sequence()
    }
    pub async fn receive(&mut self) -> Result<ReceivedDatagram, TransportError> {
        loop {
            if self.route.closed.load(Ordering::Acquire) {
                return Err(TransportError::State);
            }
            if self.control_closed.is_none()
                && let Some(control) = self.route.control.get()
            {
                self.control_closed = Some(control_closed(&control.connection));
            }
            let packet = if let Some(closed) = &mut self.control_closed {
                tokio::select! {
                    biased;
                    _ = closed => {
                        self.route.close();
                        return Err(TransportError::State);
                    },
                    packet = self.incoming.recv() => packet.ok_or(TransportError::State)?,
                }
            } else {
                self.incoming.recv().await.ok_or(TransportError::State)?
            };
            if self.route.is_closed() {
                return Err(TransportError::State);
            }
            let (source, packet) = packet;
            let result = self.receiver.open_owned(packet).map(|mut p| {
                p.source = Some(source);
                p
            });
            match result {
                Err(TransportError::Authentication | TransportError::Protocol(_)) => {
                    self.route.rejected.fetch_add(1, Ordering::Relaxed);
                }
                result => return result,
            }
        }
    }
}
impl Drop for RawMediaInbox {
    fn drop(&mut self) {
        self.route.close();
    }
}
impl Drop for MediaLink {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn native_media_stops_when_its_bound_control_connection_ends() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let identity = crate::QuicIdentity::generate().unwrap();
            let pin = identity.fingerprint();
            let server = crate::listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
            let client = crate::client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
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
            let hub = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let link = hub
                .attach(
                    SessionId::random(),
                    hub.local_addr().unwrap(),
                    Zeroizing::new([3; 32]),
                    Role::Controller,
                )
                .unwrap();
            link.bind_control(&local).unwrap();
            assert!(link.bind_control(&local).is_err());
            let send_only = hub
                .attach(
                    SessionId::random(),
                    hub.local_addr().unwrap(),
                    Zeroizing::new([4; 32]),
                    Role::Controller,
                )
                .unwrap();
            send_only.bind_control(&local).unwrap();
            let mut inbox = link.take_receiver().unwrap();
            let (waiting, ready) = tokio::sync::oneshot::channel();
            let receiving = tokio::spawn(async move {
                let receive = inbox.receive();
                tokio::pin!(receive);
                std::future::poll_fn(|context| {
                    assert!(std::future::Future::poll(receive.as_mut(), context).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                waiting.send(()).unwrap();
                receive.await
            });
            ready.await.unwrap();
            remote.close(2u32.into(), b"owned session revoked");
            local.closed().await;
            // This route has no receiving task or supervisor to update its
            // closed flag. Both sends must observe the actual connection end.
            assert!(matches!(
                send_only.send(Purpose::Feedback, b"must not send").await,
                Err(TransportError::State)
            ));
            assert!(matches!(
                send_only
                    .send_timed(Purpose::Media, 0, b"must not send")
                    .await,
                Err(TransportError::State)
            ));
            assert!(matches!(
                link.send(Purpose::Feedback, b"must not send").await,
                Err(TransportError::State)
            ));
            assert!(matches!(
                link.send_timed(Purpose::Media, 0, b"must not send").await,
                Err(TransportError::State)
            ));
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(1), receiving)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(TransportError::State)
            ));
        })
        .await
        .expect("real media/control lifetime check timed out");
    }
    #[tokio::test]
    async fn oversized_datagrams_do_not_stop_the_only_media_receiver() {
        let host = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let controller = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let id = SessionId::random();
        let master = [5; 32];
        let h = host
            .attach(
                id,
                controller.local_addr().unwrap(),
                Zeroizing::new(master),
                Role::Host,
            )
            .unwrap();
        let c = controller
            .attach(
                id,
                host.local_addr().unwrap(),
                Zeroizing::new(master),
                Role::Controller,
            )
            .unwrap();
        let mut incoming = h.take_receiver().unwrap();
        controller
            .socket
            .send_to(&vec![0xff; 65500], host.local_addr().unwrap())
            .await
            .unwrap();
        c.send(Purpose::Probe, b"receiver survives oversized UDP")
            .await
            .unwrap();
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), incoming.receive())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.data.as_ref(), b"receiver survives oversized UDP");
    }
    #[tokio::test]
    async fn shutdown_cannot_install_unserviced_routes() {
        let hub = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        hub.shutdown();
        assert!(
            hub.attach(
                SessionId::random(),
                "127.0.0.1:9000".parse().unwrap(),
                Zeroizing::new([2; 32]),
                Role::Host,
            )
            .is_err()
        );
    }
    #[tokio::test]
    async fn dropping_closed_link_does_not_remove_reused_session() {
        let host = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let viewer = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let id = SessionId::random();
        let attach_host = |secret| {
            host.attach(
                id,
                viewer.local_addr().unwrap(),
                Zeroizing::new(secret),
                Role::Host,
            )
            .unwrap()
        };
        let old = attach_host([7; 32]);
        old.close();
        let new = attach_host([8; 32]);
        drop(old);
        let peer = viewer
            .attach(
                id,
                host.local_addr().unwrap(),
                Zeroizing::new([8; 32]),
                Role::Controller,
            )
            .unwrap();
        peer.send(Purpose::Feedback, b"new route").await.unwrap();
        let mut inbox = new.take_receiver().unwrap();
        assert!(new.take_receiver().is_err());
        let packet = tokio::time::timeout(std::time::Duration::from_secs(2), inbox.receive())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(packet.data.as_ref(), b"new route");
        assert_eq!(packet.sequence, 1);
        assert_eq!(packet.wire_bytes, b"new route".len() + 58);
    }
    #[tokio::test]
    async fn simultaneous_sessions_are_demultiplexed_without_competing_readers() {
        let host = MediaHub::bind("[::]:0".parse().unwrap()).unwrap();
        let viewer = MediaHub::bind("[::]:0".parse().unwrap()).unwrap();
        let address = |port| SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port);
        let mut pairs = Vec::new();
        for _ in 0..4 {
            let id = SessionId::random();
            let secret = rand::random::<[u8; 32]>();
            pairs.push((
                host.attach(
                    id,
                    address(viewer.local_addr().unwrap().port()),
                    Zeroizing::new(secret),
                    Role::Host,
                )
                .unwrap(),
                viewer
                    .attach(
                        id,
                        address(host.local_addr().unwrap().port()),
                        Zeroizing::new(secret),
                        Role::Controller,
                    )
                    .unwrap(),
            ));
        }
        for (index, (host, _)) in pairs.iter().enumerate() {
            let mut bad = host
                .sender
                .lock()
                .unwrap()
                .seal(Purpose::Media, b"bad tag")
                .unwrap()
                .to_vec();
            *bad.last_mut().unwrap() ^= 1;
            host.socket
                .send_to(
                    &bad,
                    crate::socket_destination(host.socket.local_addr().unwrap(), host.remote),
                )
                .await
                .unwrap();
            host.send(Purpose::Media, &[index as u8; 50]).await.unwrap();
        }
        for (index, (_, viewer)) in pairs.iter().enumerate() {
            let mut inbox = viewer.take_receiver().unwrap();
            let payload = tokio::time::timeout(std::time::Duration::from_secs(2), inbox.receive())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(payload.data.as_ref(), [index as u8; 50]);
            assert_eq!(viewer.rejected_packets(), 1);
        }
    }
}
