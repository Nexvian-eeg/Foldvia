//! Real loopback sockets; measures host scheduling and encryption, not Internet NAT.
use bytes::Bytes;
use foldvia_media::flow::Pacer;
use foldvia_protocol::SessionId;
use foldvia_transport::{
    QuicIdentity, client, listen,
    udp::{Purpose, Role, session_crypto},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::UdpSocket, sync::oneshot};
use zeroize::Zeroizing;

#[tokio::main]
async fn main() {
    let _scheduling = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let seconds: u64 = std::env::var("REMOTELINK_BENCH_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5)
        .clamp(1, 30);
    run(seconds, false).await;
    run(seconds, true).await;
}
async fn run(seconds: u64, bulk: bool) {
    let identity = QuicIdentity::generate().unwrap();
    let pin = identity.fingerprint();
    let server = listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
    let client = client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
    let (s, c) = tokio::join!(
        async { server.accept().await.unwrap().await.unwrap() },
        async {
            client
                .connect(server.local_addr().unwrap(), "remotelink")
                .unwrap()
                .await
                .unwrap()
        }
    );
    let tx = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = rx.local_addr().unwrap();
    let source = tx.local_addr().unwrap();
    let session = SessionId::random();
    let (mut encrypt, _) = session_crypto(Zeroizing::new([9; 32]), session, Role::Host);
    let (_, mut decrypt) = session_crypto(Zeroizing::new([9; 32]), session, Role::Controller);
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let (done_tx, mut done_rx) = oneshot::channel::<()>();
    let receiver = tokio::spawn(async move {
        let mut buffer = [0u8; 1500];
        let mut samples = Vec::new();
        let mut received = 0u64;
        loop {
            tokio::select! {
                result = rx.recv_from(&mut buffer) => {
                    let (n, from) = result.unwrap(); assert_eq!(from, source);
                    let (_, data) = decrypt.open(&buffer[..n]).unwrap();
                    let sent = u64::from_be_bytes(data[..8].try_into().unwrap());
                    samples.push((start.elapsed().as_micros() as u64).saturating_sub(sent)); received += n as u64;
                }
                _ = &mut done_rx => break,
            }
        }
        samples.sort_unstable();
        (samples, received)
    });
    let write_connection = c.clone();
    let bulk_task = tokio::spawn(async move {
        if !bulk {
            return 0u64;
        }
        let mut stream = write_connection.open_uni().await.unwrap();
        stream
            .set_priority(foldvia_transport::BULK_STREAM_PRIORITY)
            .unwrap();
        let block = Bytes::from(vec![0u8; 16 * 1024]);
        let mut bytes = 0u64;
        // A finite application cap. Native-media QoS never delegates bulk pacing to QUIC alone.
        let mut pacer = Pacer::new(4_000_000, start).unwrap();
        while Instant::now() < end {
            let Some(ready) = pacer.reserve(block.len(), Instant::now(), end) else {
                break;
            };
            if ready > Instant::now() {
                tokio::time::sleep_until(ready.into()).await;
            }
            if stream.write_all(&block).await.is_err() {
                break;
            }
            bytes += block.len() as u64;
        }
        stream.finish().unwrap();
        bytes
    });
    let read_connection = s.clone();
    let reliable_reader = tokio::spawn(async move {
        if !bulk {
            return 0usize;
        }
        let mut stream = read_connection.accept_uni().await.unwrap();
        let mut buffer = [0u8; 64 * 1024];
        let mut n = 0;
        while let Some(count) = stream.read(&mut buffer).await.unwrap() {
            n += count;
        }
        n
    });
    let mut pacer = Pacer::new(1_000_000, start).unwrap();
    let mut sent = 0u64;
    while Instant::now() < end {
        let mut data = [0x5au8; 1000];
        data[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_be_bytes());
        let wire = encrypt.seal(Purpose::Media, &data).unwrap();
        let Some(ready) = pacer.reserve(wire.len(), Instant::now(), end) else {
            break;
        };
        if ready > Instant::now() {
            tokio::time::sleep_until(ready.into()).await;
        }
        // Timestamp includes pacer wait, so reported latency includes sender queueing.
        tx.send_to(&wire, address).await.unwrap();
        sent += 1;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = done_tx.send(());
    let (samples, bytes) = receiver.await.unwrap();
    let bulk_sent = bulk_task.await.unwrap();
    let bulk_received = reliable_reader.await.unwrap();
    assert_eq!(bulk_sent, bulk_received as u64);
    let percentile = |p: f64| {
        samples
            .get(((samples.len().saturating_sub(1)) as f64 * p) as usize)
            .copied()
            .unwrap_or(0)
    };
    assert!(
        bytes >= 1_000_000 * seconds * 9 / 10,
        "native UDP failed to reach 90% of configured wire rate"
    );
    assert!(
        samples.len() as u64 * 1000 >= sent * 999,
        "excessive native UDP loopback loss"
    );
    assert!(percentile(0.95) < 50_000, "native UDP p95 exceeded 50 ms");
    println!(
        "{}",
        serde_json::json!({"scenario":if bulk {"udp-with-quic-bulk"} else {"udp-only"}, "scope":"real IPv4 loopback, no link shaper", "duration_seconds":seconds,
        "sent_packets":sent, "received_packets":samples.len(), "loss_percent":100.0 * (sent.saturating_sub(samples.len() as u64)) as f64 / sent.max(1) as f64,
        "udp_wire_mbps":bytes as f64 * 8.0 / seconds as f64 / 1e6, "p50_us":percentile(0.5), "p95_us":percentile(0.95), "p99_us":percentile(0.99), "quic_bytes":bulk_received})
    );
    client.close(0u32.into(), b"benchmark done");
    server.close(0u32.into(), b"benchmark done");
}
