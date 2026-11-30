//! Explicit test-only NAT and shared FIFO WAN; all production protocol/crypto
//! remains unchanged. Upload and download have independent symmetric budgets.
use foldvia_media::flow::Pacer;
use foldvia_protocol::network::NetworkService;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    task::{JoinHandle, JoinSet},
};

#[derive(Clone, Copy)]
pub struct Conditions {
    pub bytes_per_second: Option<u64>,
    pub impaired: bool,
}
struct Packet {
    socket: Arc<UdpSocket>,
    target: SocketAddr,
    bytes: Vec<u8>,
}
pub struct Wan {
    pub reliable: SocketAddr,
    pub native: SocketAddr,
    /// Advertised direct media endpoints for the host and controller. Both are
    /// valid only after `bind_peer_media`; all their traffic shares this WAN's
    /// bounded shapers, so a background direct upgrade cannot leave it.
    #[allow(dead_code)]
    peer_media: [SocketAddr; 2],
    #[allow(dead_code)]
    peer_actual: Arc<Mutex<Option<(SocketAddr, SocketAddr)>>>,
    #[allow(dead_code)]
    pub peer_forwarded: Arc<AtomicU64>,
    /// Independent gate for the direct carrier; relay fronts stay available.
    #[allow(dead_code)]
    pub peer_enabled: Arc<AtomicBool>,
    pub drops: Arc<AtomicU64>,
    pub enabled: Arc<AtomicBool>,
    pub unavailable_session: Arc<Mutex<Option<foldvia_protocol::SessionId>>>,
    pub projected_host: Arc<Mutex<Option<Arc<foldvia_core::identity::DeviceProfile>>>>,
    pub native_fault: Arc<NativeFault>,
    _blackhole: UdpSocket,
    workers: Vec<JoinHandle<()>>,
}
/// Session/purpose-selective packet loss, without interrupting Quinn, address
/// observations or the media packets of a newly authorized session.
#[derive(Default)]
pub struct NativeFault {
    pub blocked: Mutex<Option<(foldvia_protocol::SessionId, u8)>>,
    pub dropped: AtomicU64,
    pub feedback_passed: AtomicU64,
}
impl NativeFault {
    fn intercept(&self, wire: &[u8]) -> bool {
        let Some((session, purposes)) = *self.blocked.lock().unwrap() else {
            return false;
        };
        if foldvia_transport::relay::session_id(wire).ok() != Some(session) {
            return false;
        }
        let purpose = wire[1];
        if purposes & 1u8.checked_shl(u32::from(purpose)).unwrap_or(0) != 0 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            if purpose == foldvia_transport::udp::Purpose::Feedback as u8 {
                self.feedback_passed.fetch_add(1, Ordering::Relaxed);
            }
            false
        }
    }
}
impl Wan {
    pub async fn new(
        service: &NetworkService,
        conditions: Conditions,
        native_available: bool,
    ) -> Self {
        let drops = Arc::new(AtomicU64::new(0));
        let enabled = Arc::new(AtomicBool::new(true));
        let native_fault = Arc::new(NativeFault::default());
        let peer_actual = Arc::new(Mutex::new(None));
        let peer_forwarded = Arc::new(AtomicU64::new(0));
        let peer_enabled = Arc::new(AtomicBool::new(true));
        let (upload, up) = mpsc::channel(128);
        let (download, down) = mpsc::channel(128);
        let mut workers = vec![
            tokio::spawn(shape(up, conditions, drops.clone(), 0x524c01)),
            tokio::spawn(shape(down, conditions, drops.clone(), 0x524c02)),
        ];
        let mut fronts = Vec::new();
        for (native, port) in [(false, service.reliable_port), (true, service.media_port)] {
            let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            fronts.push(front.local_addr().unwrap());
            let upload = upload.clone();
            let download = download.clone();
            let drops = drops.clone();
            let enabled = enabled.clone();
            let native_fault = native_fault.clone();
            workers.push(tokio::spawn(async move {
                let target = SocketAddr::from(([127, 0, 0, 1], port));
                let mut clients: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
                let mut replies = JoinSet::new();
                let mut bytes = [0; 65536];
                loop {
                    let (n, source) = foldvia_transport::recv_udp(&front, &mut bytes)
                        .await
                        .unwrap();
                    if !enabled.load(Ordering::Acquire) || (native && !native_available) {
                        drops.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if native && native_fault.intercept(&bytes[..n]) {
                        continue;
                    }
                    let upstream = match clients.get(&source) {
                        Some(socket) => socket.clone(),
                        None => {
                            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                            let receive = socket.clone();
                            let front = front.clone();
                            let download = download.clone();
                            let drops = drops.clone();
                            let enabled = enabled.clone();
                            let native_fault = native_fault.clone();
                            replies.spawn(async move {
                                let mut bytes = [0; 65536];
                                loop {
                                    let (n, from) =
                                        foldvia_transport::recv_udp(&receive, &mut bytes)
                                            .await
                                            .unwrap();
                                    // Address/port-restricted NAT: unsolicited
                                    // peer punches cannot enter a mapping made
                                    // for the selected server endpoint.
                                    if from != target {
                                        continue;
                                    }
                                    if !enabled.load(Ordering::Acquire)
                                        || (native && !native_available)
                                    {
                                        drops.fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    if native && native_fault.intercept(&bytes[..n]) {
                                        continue;
                                    }
                                    enqueue(
                                        &download,
                                        &drops,
                                        Packet {
                                            socket: front.clone(),
                                            target: source,
                                            bytes: bytes[..n].to_vec(),
                                        },
                                    );
                                }
                            });
                            clients.insert(source, socket.clone());
                            socket
                        }
                    };
                    enqueue(
                        &upload,
                        &drops,
                        Packet {
                            socket: upstream,
                            target,
                            bytes: bytes[..n].to_vec(),
                        },
                    );
                }
            }));
        }
        let peer_media = [
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        ];
        let peer_addresses = [
            peer_media[0].local_addr().unwrap(),
            peer_media[1].local_addr().unwrap(),
        ];
        workers.push(peer_front(
            peer_media[0].clone(),
            peer_media[1].clone(),
            0,
            peer_actual.clone(),
            upload.clone(),
            drops.clone(),
            peer_forwarded.clone(),
            enabled.clone(),
            peer_enabled.clone(),
            native_available,
            native_fault.clone(),
        ));
        workers.push(peer_front(
            peer_media[1].clone(),
            peer_media[0].clone(),
            1,
            peer_actual.clone(),
            download.clone(),
            drops.clone(),
            peer_forwarded.clone(),
            enabled.clone(),
            peer_enabled.clone(),
            native_available,
            native_fault.clone(),
        ));
        Self {
            reliable: fronts[0],
            native: fronts[1],
            peer_media: peer_addresses,
            peer_actual,
            peer_forwarded,
            peer_enabled,
            drops,
            enabled,
            unavailable_session: Arc::new(Mutex::new(None)),
            projected_host: Arc::new(Mutex::new(None)),
            native_fault,
            _blackhole: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            workers,
        }
    }
    /// `[host, controller]` advertised direct media fronts.
    #[allow(dead_code)]
    pub fn media_fronts(&self) -> [SocketAddr; 2] {
        self.peer_media
    }
    /// Start forwarding the peer fronts to the actual media sockets. Until this
    /// is set, no direct candidate can carry traffic.
    #[allow(dead_code)]
    pub fn bind_peer_media(&self, host: SocketAddr, controller: SocketAddr) {
        *self.peer_actual.lock().unwrap() = Some((
            foldvia_transport::canonical_address(host),
            foldvia_transport::canonical_address(controller),
        ));
    }
    /// Advertise the fixture's external ports, as a real NAT port mapping does.
    /// This middleware exists only in tests; authority and TLS pins are intact.
    pub fn wrap(&self, app: axum::Router) -> axum::Router {
        let reliable = self.reliable.port();
        let native = self.native.port();
        let unavailable = self.unavailable_session.clone();
        let projection = self.projected_host.clone();
        let blackhole = self._blackhole.local_addr().unwrap();
        app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let unavailable = unavailable.clone();
                let projection = projection.clone();
                async move {
                    let status = request.uri().path() == "/remotelink/server/status";
                    let join = request.uri().path() == "/remotelink/v4/session/join";
                    let target = *unavailable.lock().unwrap();
                    let request = if request.uri().path() == "/remotelink/v4/session/check"
                        && target.is_some()
                    {
                        let (parts, body) = request.into_parts();
                        let bytes = axum::body::to_bytes(body, foldvia_protocol::MAX_CONTROL_BYTES)
                            .await
                            .unwrap();
                        let credential: foldvia_protocol::signaling::SessionCredential =
                            serde_json::from_slice(&bytes).unwrap();
                        if Some(credential.session) == target {
                            return axum::response::Response::builder()
                                .status(503)
                                .body(axum::body::Body::empty())
                                .unwrap();
                        }
                        axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes))
                    } else {
                        request
                    };
                    let response = next.run(request).await;
                    if !response.status().is_success() || !status && !join {
                        return response;
                    }
                    let (mut parts, body) = response.into_parts();
                    let body = axum::body::to_bytes(body, foldvia_protocol::MAX_CONTROL_BYTES)
                        .await
                        .unwrap();
                    let body = if status {
                        let mut status: foldvia_protocol::signaling::ServerStatus =
                            serde_json::from_slice(&body).unwrap();
                        let service = status.network.as_mut().unwrap();
                        service.reliable_port = reliable;
                        service.media_port = native;
                        serde_json::to_vec(&status).unwrap()
                    } else {
                        let mut offer: foldvia_protocol::signaling::SessionOffer =
                            serde_json::from_slice(&body).unwrap();
                        if let Some(profile) = projection.lock().unwrap().as_ref()
                            && profile.identity() == offer.host.identity
                        {
                            offer.host = profile
                                .descriptor(
                                    offer.host.name.clone(),
                                    offer.host.certificate,
                                    vec![foldvia_protocol::signaling::PeerAddress {
                                        reliable: blackhole,
                                        media: blackhole,
                                    }],
                                )
                                .unwrap();
                        }
                        serde_json::to_vec(&offer).unwrap()
                    };
                    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
                    axum::response::Response::from_parts(parts, axum::body::Body::from(body))
                }
            },
        ))
    }
}
#[allow(clippy::too_many_arguments)]
fn peer_front(
    front: Arc<UdpSocket>,
    reply: Arc<UdpSocket>,
    index: usize,
    actual: Arc<Mutex<Option<(SocketAddr, SocketAddr)>>>,
    queue: mpsc::Sender<Packet>,
    drops: Arc<AtomicU64>,
    forwarded: Arc<AtomicU64>,
    enabled: Arc<AtomicBool>,
    peer_enabled: Arc<AtomicBool>,
    native_available: bool,
    native_fault: Arc<NativeFault>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut bytes = [0; 65536];
        loop {
            let (n, source) = match foldvia_transport::recv_udp(&front, &mut bytes).await {
                Ok(packet) => packet,
                Err(_) => break,
            };
            let Some((host, controller)) = *actual.lock().unwrap() else {
                drops.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            // Front 0 is the host endpoint; only the controller may use it.
            let (expected, target) = if index == 0 {
                (controller, host)
            } else {
                (host, controller)
            };
            if foldvia_transport::canonical_address(source) != expected {
                drops.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if !enabled.load(Ordering::Acquire)
                || !peer_enabled.load(Ordering::Acquire)
                || !native_available
            {
                drops.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if native_fault.intercept(&bytes[..n]) {
                continue;
            }
            forwarded.fetch_add(n as u64, Ordering::Relaxed);
            enqueue(
                &queue,
                &drops,
                Packet {
                    socket: reply.clone(),
                    target,
                    bytes: bytes[..n].to_vec(),
                },
            );
        }
    })
}
impl Drop for Wan {
    fn drop(&mut self) {
        for worker in &self.workers {
            worker.abort();
        }
    }
}
fn enqueue(queue: &mpsc::Sender<Packet>, drops: &AtomicU64, packet: Packet) {
    if queue.try_send(packet).is_err() {
        drops.fetch_add(1, Ordering::Relaxed);
    }
}
async fn shape(
    mut queue: mpsc::Receiver<Packet>,
    conditions: Conditions,
    drops: Arc<AtomicU64>,
    seed: u64,
) {
    let mut pacer = conditions
        .bytes_per_second
        .map(|rate| Pacer::new(rate, Instant::now()).unwrap());
    let mut random = StdRng::seed_from_u64(seed);
    let mut pending = JoinSet::new();
    while let Some(packet) = queue.recv().await {
        while let Some(result) = pending.try_join_next() {
            result.unwrap();
        }
        if conditions.impaired && random.gen_ratio(1, 100) {
            drops.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(pacer) = pacer.as_mut() {
            let now = Instant::now();
            let ready = pacer
                .reserve(packet.bytes.len(), now, now + Duration::from_secs(2))
                .unwrap();
            if ready > Instant::now() {
                tokio::time::sleep_until(ready.into()).await;
            }
        }
        let delay = if conditions.impaired {
            Duration::from_millis(
                random.gen_range(15..=25) + if random.gen_ratio(1, 12) { 15 } else { 0 },
            )
        } else {
            Duration::ZERO
        };
        pending.spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            packet
                .socket
                .send_to(&packet.bytes, packet.target)
                .await
                .unwrap();
        });
    }
}
