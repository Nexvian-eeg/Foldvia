//! A real UDP forwarder creates one shared, bounded, rate-limited uplink for
//! Quinn and native media. This is an explicit test fixture, never production code.
use foldvia_media::flow::{CongestionController, Pacer};
use foldvia_media::loss::LossTracker;
use foldvia_protocol::{RateFeedback, SessionId};
use foldvia_transport::{
    QuicIdentity, client, listen,
    udp::{Purpose, Role, session_crypto},
};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};
use zeroize::Zeroizing;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
#[derive(Clone, Copy)]
pub struct Network {
    pub rate: Option<u64>,
    pub media_rate: u64,
    pub delay_ms: u64,
    pub jitter_ms: u64,
    pub loss_percent: f64,
    pub burst: bool,
    pub reorder: bool,
    pub cut: bool,
    pub adaptive: bool,
}
impl Network {
    pub fn clean(rate: Option<u64>, media_rate: u64) -> Self {
        Self {
            rate,
            media_rate,
            delay_ms: 0,
            jitter_ms: 0,
            loss_percent: 0.0,
            burst: false,
            reorder: false,
            cut: false,
            adaptive: false,
        }
    }
}
struct Packet {
    socket: Arc<UdpSocket>,
    target: SocketAddr,
    bytes: Vec<u8>,
    delay: Duration,
}
struct Proxy {
    address: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}
async fn proxy(
    target: SocketAddr,
    queue: mpsc::Sender<Packet>,
    drops: Arc<AtomicU64>,
    network: Network,
) -> Proxy {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let address = socket.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut buffer = [0u8; 65536];
        let mut client = None;
        let mut rng = StdRng::seed_from_u64(0x524c5633);
        let epoch = Instant::now();
        loop {
            let (n, from) = socket.recv_from(&mut buffer).await.unwrap();
            if network.loss_percent > 0.0 && rng.gen_range(0.0..100.0) < network.loss_percent
                || network.burst && epoch.elapsed().as_millis() % 3000 >= 2900
            {
                drops.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if from == target {
                if let Some(client) = client {
                    socket.send_to(&buffer[..n], client).await.unwrap();
                }
            } else {
                client = Some(from);
                if queue
                    .try_send(Packet {
                        socket: socket.clone(),
                        target,
                        bytes: buffer[..n].to_vec(),
                        delay: Duration::from_millis(
                            (network.delay_ms
                                + if network.jitter_ms > 0 {
                                    rng.gen_range(0..=network.jitter_ms * 2)
                                } else {
                                    0
                                })
                            .saturating_sub(network.jitter_ms)
                                + if network.reorder && rng.gen_ratio(1, 12) {
                                    15
                                } else {
                                    0
                                },
                        ),
                    })
                    .is_err()
                {
                    drops.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
    Proxy { address, task }
}
pub async fn run(seconds: u64, name: &str, network: Network) {
    let link_rate = network.rate.unwrap_or(24_000_000);
    let media_rate = network.media_rate;
    let drops = Arc::new(AtomicU64::new(0));
    let (queue, mut dequeue) = mpsc::channel::<Packet>(128);
    let shaper = tokio::spawn(async move {
        let epoch = Instant::now();
        let slots = Arc::new(tokio::sync::Semaphore::new(2048));
        let mut pending = tokio::task::JoinSet::new();
        let mut pacer = Pacer::new(link_rate, Instant::now()).unwrap();
        while let Some(packet) = dequeue.recv().await {
            let now = Instant::now();
            if network.cut {
                pacer.set_rate(if epoch.elapsed() >= Duration::from_secs(seconds / 2) {
                    link_rate * 2 / 5
                } else {
                    link_rate
                });
            }
            let ready = if network.rate.is_some() {
                pacer
                    .reserve(packet.bytes.len(), now, now + Duration::from_secs(2))
                    .unwrap()
            } else {
                now
            };
            if ready > Instant::now() {
                tokio::time::sleep_until(ready.into()).await;
            }
            while pending.try_join_next().is_some() {}
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            pending.spawn(async move {
                let _permit = permit;
                if !packet.delay.is_zero() {
                    tokio::time::sleep(packet.delay).await;
                }
                packet
                    .socket
                    .send_to(&packet.bytes, packet.target)
                    .await
                    .unwrap();
            });
        }
    });
    let identity = QuicIdentity::generate().unwrap();
    let pin = identity.fingerprint();
    let server = listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
    let quic_proxy = proxy(
        server.local_addr().unwrap(),
        queue.clone(),
        drops.clone(),
        network,
    )
    .await;
    let client = client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
    let (s, c) = tokio::join!(
        async { server.accept().await.unwrap().await.unwrap() },
        async {
            client
                .connect(quic_proxy.address, "remotelink")
                .unwrap()
                .await
                .unwrap()
        }
    );
    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let media_proxy = proxy(
        receiver.local_addr().unwrap(),
        queue,
        drops.clone(),
        network,
    )
    .await;
    let sender = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let session = SessionId::random();
    let (mut encrypt, mut feedback_decrypt) =
        session_crypto(Zeroizing::new([8; 32]), session, Role::Host);
    let (mut feedback_encrypt, mut decrypt) =
        session_crypto(Zeroizing::new([8; 32]), session, Role::Controller);
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let controller = Arc::new(Mutex::new(
        CongestionController::new(125000, link_rate, link_rate.max(25_000_000), start).unwrap(),
    ));
    let feedback_controller = controller.clone();
    let feedback_socket = sender.clone();
    let observed_quic = c.clone();
    let trace = std::env::var_os("REMOTELINK_BENCH_TRACE").is_some();
    let feedback_task = tokio::spawn(async move {
        let mut buffer = [0u8; 1500];
        loop {
            let (n, _) = feedback_socket.recv_from(&mut buffer).await.unwrap();
            if let Ok((Purpose::Feedback, plain)) = feedback_decrypt.open(&buffer[..n])
                && let Ok(report) = serde_json::from_slice::<RateFeedback>(&plain)
            {
                let mut controller = feedback_controller.lock().unwrap();
                controller.report(
                    match foldvia_media::flow::Feedback::acknowledged(report, start.elapsed()) {
                        Some(f) => f,
                        None => continue,
                    },
                    Instant::now(),
                );
                if trace {
                    let budget = controller.budget(Instant::now(), media_rate);
                    let stats = observed_quic.stats();
                    println!(
                        "{}",
                        serde_json::json!({"trace_seconds":start.elapsed().as_secs_f64(),
                        "media_budget":budget.media_bytes_per_second,"bulk_budget":budget.bulk_bytes_per_second,
                        "delivered_media_bytes":report.received_bytes,"delivered_reliable_bytes":report.reliable_received_bytes,
                        "feedback_interval_us":report.interval_us,"media_lost":report.lost_packets,
                        "quic_rtt_us":stats.path.rtt.as_micros(),"quic_cwnd":stats.path.cwnd,
                        "quic_lost_packets":stats.path.lost_packets,"quic_udp_tx_bytes":stats.udp_tx.bytes})
                    );
                }
            }
        }
    });
    let (done, mut finished) = oneshot::channel();
    let received_reliable = s.clone();
    let reading = tokio::spawn(async move {
        let mut buffer = [0u8; 1500];
        let mut samples = Vec::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut report_at = Instant::now();
        let mut reliable_at = received_reliable.stats().udp_rx.bytes;
        let mut received_bytes = 0u64;
        let mut received_packets = 0u32;
        let mut loss = LossTracker::new(Duration::from_millis(50));
        let mut report_sequence = 0u64;
        let mut destination = None;
        let mut echo_sent_us = 0;
        let mut last_receive = Instant::now();
        loop {
            tokio::select! {
                packet = receiver.recv_from(&mut buffer) => {
                    let (n,source) = packet.unwrap(); let (_, data) = decrypt.open(&buffer[..n]).unwrap();
                    destination=Some(source);received_bytes+=n as u64;received_packets+=1;
                    loss.observe(u64::from_be_bytes(data[8..16].try_into().unwrap()),Instant::now());
                    let stamp = u64::from_be_bytes(data[..8].try_into().unwrap());
                    let latency=(start.elapsed().as_micros() as u64).saturating_sub(stamp);echo_sent_us=stamp;last_receive=Instant::now();samples.push(latency);
                }
                _=ticker.tick(),if network.adaptive=>{
                    let elapsed=report_at.elapsed();
                    if let Some(target)=destination
                        && elapsed>=Duration::from_millis(50) && received_packets>0 {
                            report_sequence+=1;
                            let reliable_now = received_reliable.stats().udp_rx.bytes;
                            let report=RateFeedback {sequence:report_sequence,received_bytes,reliable_received_bytes:reliable_now.saturating_sub(reliable_at),interval_us:elapsed.as_micros().min(u32::MAX as u128) as u32,
                                lost_packets:loss.take_lost(Instant::now()),received_packets,echo_sent_us,ack_delay_us:last_receive.elapsed().as_micros().min(u32::MAX as u128) as u32};
                            let packet=feedback_encrypt.seal(Purpose::Feedback,&serde_json::to_vec(&report).unwrap()).unwrap();receiver.send_to(&packet,target).await.unwrap();
                            reliable_at=reliable_now;received_bytes=0;received_packets=0;report_at=Instant::now();
                    }
                }
                _ = &mut finished => break,
            }
        }
        samples.sort_unstable();
        samples
    });
    let bulk = name != "media-only";
    let qos = name.starts_with("bulk-qos-");
    let write_connection = c.clone();
    let bulk_controller = controller.clone();
    let writing = tokio::spawn(async move {
        if !bulk {
            return 0u64;
        }
        let mut stream = write_connection.open_uni().await.unwrap();
        stream
            .set_priority(foldvia_transport::BULK_STREAM_PRIORITY)
            .unwrap();
        let block = [0u8; 4096];
        let mut count = 0u64;
        // A known-link experiment: 10% headroom, media reserve, then bulk.
        // The adaptive controller must learn this value in a deployed network.
        let mut pacer = Pacer::new(
            (link_rate * 9 / 10).saturating_sub(media_rate).max(1),
            start,
        )
        .unwrap();
        loop {
            if Instant::now() >= end {
                break;
            }
            if qos {
                if network.adaptive {
                    let budget = bulk_controller
                        .lock()
                        .unwrap()
                        .budget(Instant::now(), media_rate);
                    if budget.bulk_bytes_per_second == 0 {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    pacer.set_rate(budget.bulk_bytes_per_second);
                }
                let Some(ready) = pacer.reserve(block.len(), Instant::now(), end) else {
                    break;
                };
                if ready > Instant::now() {
                    tokio::time::sleep_until(ready.into()).await;
                }
            }
            match tokio::time::timeout_at(end.into(), stream.write(&block)).await {
                Ok(Ok(n)) => count += n as u64,
                _ => break,
            }
        }
        let _ = stream.finish();
        count
    });
    let read_connection = s.clone();
    let bulk_reader = tokio::spawn(async move {
        if !bulk {
            return (0u64, 0u64);
        }
        let mut stream = read_connection.accept_uni().await.unwrap();
        let mut buffer = [0u8; 65536];
        let mut count = 0u64;
        let mut after_cut = 0u64;
        while let Ok(Ok(Some(n))) = tokio::time::timeout_at(
            (end + Duration::from_millis(500)).into(),
            stream.read(&mut buffer),
        )
        .await
        {
            count += n as u64;
            if Instant::now() >= start + Duration::from_secs(seconds / 2) {
                after_cut += n as u64;
            }
        }
        (count, after_cut)
    });
    let mut pacer = Pacer::new(media_rate, start).unwrap();
    let mut count = 0u64;
    while Instant::now() < end {
        if network.adaptive {
            pacer.set_rate(
                controller
                    .lock()
                    .unwrap()
                    .budget(Instant::now(), media_rate)
                    .media_bytes_per_second
                    .max(1),
            );
        }
        let mut payload = [0x63u8; 1000];
        payload[8..16].copy_from_slice(&(count + 1u64).to_be_bytes());
        payload[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_be_bytes());
        let wire = encrypt.seal(Purpose::Media, &payload).unwrap();
        let Some(ready) = pacer.reserve(wire.len(), Instant::now(), end) else {
            break;
        };
        if ready > Instant::now() {
            tokio::time::sleep_until(ready.into()).await;
        }
        sender.send_to(&wire, media_proxy.address).await.unwrap();
        count += 1;
    }
    let bulk_sent = writing.await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = done.send(());
    let samples = reading.await.unwrap();
    let (bulk_received, bulk_after_cut) = bulk_reader.await.unwrap();
    let percentile = |p: f64| {
        samples
            .get((samples.len().saturating_sub(1) as f64 * p) as usize)
            .copied()
            .unwrap_or(0)
    };
    if qos
        && network.delay_ms == 0
        && network.loss_percent == 0.0
        && !network.burst
        && !network.reorder
        && !network.cut
    {
        assert!(
            samples.len() as u64 * 1058 >= media_rate * seconds * 9 / 10,
            "QoS failed to sustain media wire throughput"
        );
        assert!(
            samples.len() as u64 * 1000 >= count * 995,
            "QoS media loss exceeded 0.5%"
        );
        assert!(percentile(0.95) < 50_000, "QoS media p95 exceeded 50 ms");
    }
    println!(
        "{}",
        serde_json::json!({"scenario":name,"scope":"real sockets, shared FIFO uplink shaper, known configured rate", "link_mbps":network.rate.map(|r|r as f64*8.0/1e6),"media_target_mbps":media_rate as f64*8.0/1e6,
        "delay_ms":network.delay_ms,"jitter_ms":network.jitter_ms,"configured_loss_percent":network.loss_percent,"burst_loss":network.burst,"reorder":network.reorder,"bandwidth_cut":network.cut,"adaptive_feedback":network.adaptive,
        "seconds":seconds,"sent":count,"received":samples.len(),"media_delivered_mbps":samples.len() as f64*1058.0*8.0/seconds as f64/1e6,"media_loss_percent":100.0 * count.saturating_sub(samples.len() as u64) as f64 / count.max(1) as f64,
        "p50_us":percentile(0.5),"p95_us":percentile(0.95),"p99_us":percentile(0.99),"late_over_100ms":samples.iter().filter(|s| **s>100000).count(),
        "quic_application_bytes":bulk_sent,"quic_received_bytes":bulk_received,"quic_after_cut_bytes":bulk_after_cut,
        "quic_lost_packets":c.stats().path.lost_packets,"quic_rtt_us":c.stats().path.rtt.as_micros(),
        "shaper_drops_both_planes":drops.load(Ordering::Relaxed)})
    );
    if network.adaptive && network.cut {
        let sustainable =
            (media_rate.min(link_rate * 9 / 10) + media_rate.min(link_rate * 2 / 5 * 9 / 10)) / 2;
        assert!(
            samples.len() as u64 * 100 >= count * 98,
            "adaptive loss exceeded 2%"
        );
        if name == "bulk-qos-low-demand" {
            let residual = (link_rate * 2 / 5 * 9 / 10).saturating_sub(media_rate);
            assert!(
                bulk_after_cut * 5 >= residual * (seconds / 2),
                "low-demand media starved reliable traffic after capacity changed"
            );
        }
        assert!(percentile(0.95) < 100_000, "adaptive p95 exceeded 100 ms");
        assert!(
            samples.len() as u64 * 1058 * 10 >= sustainable * seconds * 7,
            "adaptive utilization below 70% of sustainable media budget"
        );
    }
    c.close(0u32.into(), b"done");
    s.close(0u32.into(), b"done");
    server.close(0u32.into(), b"done");
    client.close(0u32.into(), b"done");
    media_proxy.task.abort();
    quic_proxy.task.abort();
    shaper.abort();
    feedback_task.abort();
}
