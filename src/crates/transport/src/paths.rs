//! Stable QUIC endpoint over authenticated UDP paths. Media bypasses QUIC and
//! shares only the path decision; Quinn preserves streams, ordering and retransmission.
use crate::{
    QuicIdentity, TransportError,
    hub::{MediaInbox, MediaLink},
    udp::Purpose,
};
use bytes::Bytes;
use foldvia_protocol::Route;
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::UdpSocket, sync::watch};

const FRAGMENT: usize = 1024;
const PACKET: usize = 2048;
const DEAD: Duration = Duration::from_secs(2);
/// Conservative bulk admission profile at QUIC's 1200-byte baseline: reserve
/// 64 bytes for QUIC framing/TLS, and two native fragments with E2E/hop envelopes.
/// ACKs, short control packets, IP headers and retransmissions retain the QoS headroom.
pub fn bulk_admission_bytes(bytes: usize) -> Option<usize> {
    const BODY: usize = 1200 - 64;
    const WIRE: usize =
        1200 + 1200usize.div_ceil(FRAGMENT) * (12 + 42 + 16 + crate::relay::TAG_BYTES);
    bytes.checked_mul(WIRE).map(|cost| cost.div_ceil(BODY))
}
pub struct Proxy {
    pub endpoint: quinn::Endpoint,
    socket: Arc<UdpSocket>,
    pub certificate: [u8; 32],
}
impl Proxy {
    pub fn bind() -> Result<Self, TransportError> {
        let identity = QuicIdentity::generate()?;
        let certificate = identity.fingerprint();
        let endpoint = crate::listen("127.0.0.1:0".parse().unwrap(), identity)?;
        let socket = Arc::new(crate::bind_udp("127.0.0.1:0".parse().unwrap())?);
        Ok(Self {
            endpoint,
            socket,
            certificate,
        })
    }
    pub fn address(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.socket.local_addr()?)
    }
    pub fn start(
        self,
        link: Arc<MediaLink>,
        incoming: MediaInbox,
        candidates: Vec<(SocketAddr, Route)>,
        initial: Route,
        permissions: foldvia_protocol::Permissions,
        on_close: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Result<(Paths, MediaInbox), TransportError> {
        let allowed = candidates.iter().map(|p| p.0).collect::<Vec<_>>();
        link.allow_paths(&allowed)?;
        if let Some((address, _)) = candidates.iter().find(|(_, route)| *route == initial) {
            link.select_path(*address)?;
        }
        let (tx, inbox) = MediaInbox::channel();
        let (state, route) = watch::channel((initial, 0));
        let (fallback, requests) = tokio::sync::mpsc::channel(1);
        let (end, shutdown) = watch::channel(None);
        let (done, completed) = watch::channel(false);
        let endpoint = self.endpoint.clone();
        let worker = tokio::spawn(async move {
            // Keep the consumer open until termination has been classified.
            // Otherwise the end of the data channel can win the close race.
            if let Err(error) = run(
                self,
                link.clone(),
                incoming,
                candidates,
                CarrierControl {
                    state,
                    fallback: requests,
                    shutdown,
                    on_close: on_close.clone(),
                },
                tx.clone(),
                permissions,
            )
            .await
            {
                tracing::debug!(%error,"authorized UDP carrier ended");
                on_close(true);
                link.close_control(
                    foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE,
                    b"authorized paths ended",
                );
                endpoint.close(
                    foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
                    b"authorized paths ended",
                );
                link.close();
            }
            done.send_replace(true);
        });
        Ok((
            Paths {
                _worker: worker,
                route,
                fallback,
                end,
                completed,
            },
            inbox,
        ))
    }
}
pub struct Paths {
    _worker: tokio::task::JoinHandle<()>,
    route: watch::Receiver<(Route, u64)>,
    fallback: tokio::sync::mpsc::Sender<()>,
    end: watch::Sender<Option<bool>>,
    completed: watch::Receiver<bool>,
}
impl Paths {
    pub fn finish(&self, restore: bool) {
        self.end.send_if_modified(|end| {
            if *end == Some(false) {
                false
            } else {
                *end = Some(restore);
                true
            }
        });
    }
    pub fn completion(&self) -> watch::Receiver<bool> {
        self.completed.clone()
    }
    pub fn generation(&self) -> u64 {
        self.route.borrow().1
    }
    pub fn recover(&self) -> bool {
        self.route() != Route::Relay && self.fallback.try_send(()).is_ok()
    }
    pub fn route(&self) -> Route {
        self.route.borrow().0
    }
}
impl Drop for Paths {
    fn drop(&mut self) {
        if self.end.borrow().is_none() {
            self.end.send_replace(Some(false));
        }
        // The bounded carrier drain owns its final datagrams; dropping a JoinHandle detaches it.
    }
}
struct Assembly {
    parts: [Option<Bytes>; 2],
    length: usize,
    count: usize,
    at: Instant,
}
struct Reassembly(HashMap<u64, Assembly>);
impl Reassembly {
    fn push(&mut self, bytes: Bytes, now: Instant) -> Option<Vec<u8>> {
        if bytes.len() < 12 {
            return None;
        }
        let id = u64::from_be_bytes(bytes[..8].try_into().ok()?);
        let part = bytes[8] as usize;
        let count = bytes[9] as usize;
        let length = u16::from_be_bytes(bytes[10..12].try_into().ok()?) as usize;
        if length == 0
            || length > PACKET
            || count != length.div_ceil(FRAGMENT)
            || part >= count
            || bytes.len() - 12 != (length - part * FRAGMENT).min(FRAGMENT)
        {
            return None;
        }
        self.0
            .retain(|_, v| now.duration_since(v.at) < Duration::from_millis(250));
        if self.0.len() >= 64 && !self.0.contains_key(&id) {
            return None;
        }
        let assembly = self.0.entry(id).or_insert_with(|| Assembly {
            parts: [None, None],
            length,
            count,
            at: now,
        });
        if assembly.length != length || assembly.count != count {
            return None;
        }
        assembly.parts[part] = Some(bytes.slice(12..));
        if !assembly.parts[..count].iter().all(Option::is_some) {
            return None;
        }
        let assembly = self.0.remove(&id)?;
        let mut packet = Vec::with_capacity(length);
        for part in assembly.parts.into_iter().take(count) {
            packet.extend_from_slice(&part?)
        }
        Some(packet)
    }
}
struct CarrierControl {
    state: watch::Sender<(Route, u64)>,
    fallback: tokio::sync::mpsc::Receiver<()>,
    shutdown: watch::Receiver<Option<bool>>,
    on_close: Arc<dyn Fn(bool) + Send + Sync>,
}
async fn close_paths(link: &MediaLink, candidates: &[(SocketAddr, Route)], restore: bool) {
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        for _ in 0..3 {
            for (address, _) in candidates {
                let _ = link.send_close(restore, *address).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}
async fn run(
    proxy: Proxy,
    link: Arc<MediaLink>,
    mut incoming: MediaInbox,
    candidates: Vec<(SocketAddr, Route)>,
    control: CarrierControl,
    output: tokio::sync::mpsc::Sender<crate::udp::ReceivedDatagram>,
    permissions: foldvia_protocol::Permissions,
) -> Result<(), TransportError> {
    let CarrierControl {
        state,
        mut fallback,
        mut shutdown,
        on_close,
    } = control;
    let local = proxy.endpoint.local_addr()?;
    let mut buffer = [0u8; PACKET];
    let mut serial = 0u64;
    let mut assembly = Reassembly(HashMap::new());
    let mut live: HashMap<SocketAddr, Instant> = HashMap::new();
    let mut challenges: HashMap<SocketAddr, VecDeque<([u8; 16], Instant)>> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut round = 0u64;
    let mut primary = None;
    let mut retired: HashMap<SocketAddr, (Instant, u32)> = HashMap::new();
    loop {
        tokio::select! {
            _=shutdown.changed()=>{
                let restore=shutdown.borrow().unwrap_or(false);
                close_paths(&link,&candidates,restore).await;
                link.close();return Ok(());
            },
            packet=proxy.socket.recv_from(&mut buffer)=>{
                let(n,source)=packet?;if source!=local{continue}
                serial=serial.checked_add(1).ok_or(TransportError::State)?;
                for(part,chunk)in buffer[..n].chunks(FRAGMENT).enumerate(){
                    let mut fragment=Vec::with_capacity(12+chunk.len());fragment.extend_from_slice(&serial.to_be_bytes());fragment.push(part as u8);fragment.push(n.div_ceil(FRAGMENT) as u8);fragment.extend_from_slice(&(n as u16).to_be_bytes());fragment.extend_from_slice(chunk);
                    link.send(Purpose::Reliable,&fragment).await?;
                }
            },
            packet=incoming.receive()=>{
                let packet=match packet {
                    Ok(packet)=>packet,
                    Err(error)=>{
                        let _=tokio::time::timeout(Duration::from_millis(100),shutdown.changed()).await;
                        let restore=shutdown.borrow().unwrap_or(true);
                        close_paths(&link,&candidates,restore).await;
                        return Err(error);
                    }
                };
            if !packet.purpose.permitted(permissions){continue}
                match packet.purpose{
                    Purpose::Reliable=>if let Some(bytes)=assembly.push(packet.data,Instant::now()){proxy.socket.send_to(&bytes,local).await?;},
                    Purpose::Path=>{
                        let Some(source)=packet.source else{continue};
                        if packet.data.len()==1 && matches!(packet.data[0],2|3) {
                            let restore=packet.data[0]==3;
                            on_close(restore);
                            link.close_control(if restore{foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE}else{0},b"authenticated peer shutdown");
                            proxy.endpoint.close(if restore{foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE}else{0}.into(),b"authenticated peer shutdown");
                            return Ok(());
                        }
                        if packet.data.len()!=17{continue}
                        match packet.data[0]{
                            0=>{let mut response=packet.data.to_vec();response[0]=1;let _=link.send_path(Purpose::Path,&response,source).await;},
                            1=>{let now=Instant::now();if let Some(pending)=challenges.get_mut(&source) && let Some(index)=pending.iter().position(|(nonce,sent)|nonce[..]==packet.data[1..] && now.duration_since(*sent)<DEAD){pending.remove(index);live.insert(source,now);
                            }},
                            _=>{},
                        }
                    },
                    _=>{if matches!(output.try_send(packet),Err(tokio::sync::mpsc::error::TrySendError::Full(_))){link.record_overrun();}},
                }
            },
            Some(())=fallback.recv()=>{
                if let Some(address)=primary {
                    live.remove(&address);
                    let failures=retired.get(&address).map_or(1,|(_,n)|n.saturating_add(1));
                    let pause=DEAD.saturating_mul(1u32.checked_shl(failures.min(5)).unwrap_or(32)).min(Duration::from_secs(foldvia_protocol::AUTHORIZATION_SECONDS));
                    retired.insert(address,(Instant::now()+pause,failures));
                }
            },
            _=tick.tick()=>{
                let now=Instant::now();round=round.wrapping_add(1);
                live.retain(|_,last|now.duration_since(*last)<DEAD);
                if let Some((address,route))=candidates.iter().find(|(address,_)|live.contains_key(address) && retired.get(address).is_none_or(|(until,_)|*until<=now)) && primary!=Some(*address) {tracing::debug!(?route,"authorized path changed");link.select_path(*address)?;primary=Some(*address);
                    // A path that carries traffic again has paid its penalty: without
                    // this the backoff counter only ever grew, so after a few jitters a
                    // recovered direct path stayed demoted to the relay for up to 64s.
                    retired.remove(address);
                    state.send_modify(|current|{current.0 = *route;current.1=current.1.wrapping_add(1);});
                }
                for(address,route)in &candidates{
                    if *route!=Route::Relay && !live.contains_key(address) && round%8!=1{continue}
                    let nonce=rand::random::<[u8;16]>();let pending=challenges.entry(*address).or_default();
                    pending.retain(|(_,at)|now.duration_since(*at)<DEAD);
                    if pending.len()>=4 {pending.pop_front();}pending.push_back((nonce,now));
                    let mut bytes=[0u8;17];bytes[1..].copy_from_slice(&nonce);
                    // Reachability failures never invalidate identity or authorize a new path.
                    let _=link.send_path(Purpose::Path,&bytes,*address).await;
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reassembly_is_bounded_and_rejects_metadata_changes() {
        let mut r = Reassembly(HashMap::new());
        let now = Instant::now();
        assert!(r.push(Bytes::from_static(b"bad"), now).is_none());
        for id in 1u64..100 {
            let mut b = id.to_be_bytes().to_vec();
            b.extend_from_slice(&[0, 2, 8, 0]);
            b.extend_from_slice(&[1; 1024]);
            assert!(r.push(b.into(), now).is_none());
        }
        assert_eq!(r.0.len(), 64);
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    use crate::{hub::MediaHub, udp::Role};
    use foldvia_protocol::{Permissions, SessionId, signaling::Secret};
    use std::sync::atomic::{AtomicBool, Ordering};
    #[tokio::test]
    async fn one_quic_stream_survives_upgrade_blackout_fallback_and_return() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let host = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let controller = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addresses = [host.local_addr().unwrap(), controller.local_addr().unwrap()];
            let relay = Arc::new(crate::bind_udp("127.0.0.1:0".parse().unwrap()).unwrap());
            let direct = Arc::new(crate::bind_udp("127.0.0.1:0".parse().unwrap()).unwrap());
            let relay_addr = relay.local_addr().unwrap();
            let direct_addr = direct.local_addr().unwrap();
            let enabled = Arc::new(AtomicBool::new(true));
            let mut tasks = tokio::task::JoinSet::new();
            let keys = [Secret::random(), Secret::random()];
            let mut auth = [
                crate::relay::Receiver::new(keys[0].clone()),
                crate::relay::Receiver::new(keys[1].clone()),
            ];
            tasks.spawn(async move {
                let mut bytes = [0u8; crate::UDP_RECEIVE_BYTES];
                loop {
                    let (n, from) = relay.recv_from(&mut bytes).await.unwrap();
                    let Some(index) = addresses.iter().position(|a| *a == from) else {
                        continue;
                    };
                    if let Ok(inner) = auth[index].verify(&bytes[..n]) {
                        relay.send_to(inner, addresses[1 - index]).await.unwrap();
                    }
                }
            });
            let gate = enabled.clone();
            tasks.spawn(async move {
                let mut bytes = [0u8; crate::UDP_RECEIVE_BYTES];
                loop {
                    let (n, from) = direct.recv_from(&mut bytes).await.unwrap();
                    if !gate.load(Ordering::Relaxed) {
                        continue;
                    }
                    let Some(index) = addresses.iter().position(|a| *a == from) else {
                        continue;
                    };
                    direct
                        .send_to(&bytes[..n], addresses[1 - index])
                        .await
                        .unwrap();
                }
            });
            let id = SessionId::random();
            let master = [19u8; 32];
            let hl = Arc::new(
                host.attach(id, relay_addr, zeroize::Zeroizing::new(master), Role::Host)
                    .unwrap()
                    .with_relay_auth(keys[0].clone()),
            );
            let cl = Arc::new(
                controller
                    .attach(
                        id,
                        relay_addr,
                        zeroize::Zeroizing::new(master),
                        Role::Controller,
                    )
                    .unwrap()
                    .with_relay_auth(keys[1].clone()),
            );
            let hp = Proxy::bind().unwrap();
            let cp = Proxy::bind().unwrap();
            let he = hp.endpoint.clone();
            let ce = cp.endpoint.clone();
            let certificate = hp.certificate;
            let target = cp.address().unwrap();
            let candidates = vec![(direct_addr, Route::Peer), (relay_addr, Route::Relay)];
            let permissions = Permissions {
                control: true,
                files: true,
                clipboard: false,
                audio: false,
            };
            let remote_end = Arc::new(AtomicBool::new(false));
            let observed = remote_end.clone();
            let (hpaths, mut hin) = hp
                .start(
                    hl.clone(),
                    hl.take_receiver().unwrap(),
                    candidates.clone(),
                    Route::Relay,
                    permissions,
                    Arc::new(|_| {}),
                )
                .unwrap();
            let (cpaths, mut cin) = cp
                .start(
                    cl.clone(),
                    cl.take_receiver().unwrap(),
                    candidates,
                    Route::Relay,
                    permissions,
                    Arc::new(move |restore| {
                        observed.store(restore, Ordering::Release);
                    }),
                )
                .unwrap();
            let (c, h) = tokio::join!(
                async {
                    ce.connect_with(
                        crate::client_config(certificate).unwrap(),
                        target,
                        "remotelink",
                    )
                    .unwrap()
                    .await
                    .unwrap()
                },
                async { he.accept().await.unwrap().await.unwrap() }
            );
            hl.bind_control(&h).unwrap();
            cl.bind_control(&c).unwrap();
            let stable = c.stable_id();
            let wait = |paths: &Paths, expected| {
                let mut route = paths.route.clone();
                async move {
                    while route.borrow_and_update().0 != expected {
                        route.changed().await.unwrap();
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait(&cpaths, Route::Peer))
                .await
                .unwrap();
            let (mut tx, rx) = c.open_bi().await.unwrap();
            let transfer = tokio::spawn(async move {
                for i in 0..512u32 {
                    let block = vec![(i % 251) as u8; 4096];
                    tx.write_all(&block).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                tx.finish().unwrap();
                drop(rx);
            });
            let (_, mut rx) = h.accept_bi().await.unwrap();
            let receive = tokio::spawn(async move { rx.read_to_end(512 * 4096).await.unwrap() });
            enabled.store(false, Ordering::Relaxed);
            tokio::time::timeout(Duration::from_secs(4), wait(&cpaths, Route::Relay))
                .await
                .unwrap();
            // Native media uses the same selected path, independently of reliable streams.
            cl.send(Purpose::Media, b"media after direct outage")
                .await
                .unwrap();
            assert_eq!(
                hin.receive().await.unwrap().data.as_ref(),
                b"media after direct outage"
            );
            enabled.store(true, Ordering::Relaxed);
            tokio::time::timeout(Duration::from_secs(6), wait(&cpaths, Route::Peer))
                .await
                .unwrap();
            assert!(
                hpaths.recover(),
                "media delivery can retire a direct route without closing QUIC"
            );
            tokio::time::timeout(Duration::from_secs(2), wait(&hpaths, Route::Relay))
                .await
                .unwrap();
            hl.send(Purpose::Media, b"media after explicit recovery")
                .await
                .unwrap();
            assert_eq!(
                cin.receive().await.unwrap().data.as_ref(),
                b"media after explicit recovery"
            );
            transfer.await.unwrap();
            let bytes = receive.await.unwrap();
            assert_eq!(bytes.len(), 512 * 4096);
            for (i, block) in bytes.chunks(4096).enumerate() {
                assert!(block.iter().all(|b| *b == (i % 251) as u8));
            }
            assert_eq!(stable, c.stable_id());
            assert!(c.close_reason().is_none());
            hpaths.finish(true);
            h.close(
                foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
                b"owned registration ended",
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(2), cin.receive())
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(
                c.close_reason().is_some(),
                "routed media must not close before reliable termination is classified"
            );
            tokio::time::timeout(Duration::from_secs(2), c.closed())
                .await
                .unwrap();
            assert!(
                remote_end.load(Ordering::Acquire),
                "authenticated close cause survives carrier shutdown"
            );
            drop(hpaths);
            drop(cpaths);
            tasks.shutdown().await;
        })
        .await
        .expect("live path migration timed out");
    }
}
