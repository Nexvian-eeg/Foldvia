//! Four separately authorized sessions on one actual Quinn/native-UDP relay
//! and shared FIFO WAN: two synthetic media senders and two real downloads.
use super::*;
use foldvia_core::{
    bulk::BulkGate,
    files::{FileClient, FileError, FileService, Transfer},
};
use foldvia_media::{flow::Pacer, qos::Qos};
use foldvia_transport::udp::Purpose;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
#[derive(Default)]
struct AudioLoad {
    sent: AtomicU64,
    send_at: Mutex<Vec<Instant>>,
    times: Mutex<Vec<u64>>,
    decoded: Mutex<(u64, f64, u64)>,
}
fn opus_frames() -> Vec<bytes::Bytes> {
    use foldvia_media::audio::*;
    let mut encoder = Encoder::new().unwrap();
    let mut pcm = [0f32; SAMPLES];
    (0..200)
        .map(|frame| {
            for (i, stereo) in pcm.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
                stereo.fill(
                    (std::f32::consts::TAU * 997.0 * (frame * FRAMES + i) as f32 / RATE as f32)
                        .sin()
                        * 0.1,
                );
            }
            let packet = encoder.encode(&pcm).unwrap();
            let mut wire = Vec::with_capacity(12 + packet.data.len());
            wire.extend_from_slice(&1u32.to_be_bytes());
            wire.extend_from_slice(&packet.wire());
            wire.into()
        })
        .collect()
}

async fn relay(
    f: &Fixture,
    permissions: Permissions,
    first: bool,
) -> (Arc<ConnectedPeer>, Arc<ConnectedPeer>) {
    let offer = if first {
        f.offer.clone()
    } else {
        let r = f.host.registration().unwrap();
        let offer = f
            .controller
            .api()
            .join(
                &JoinRequest {
                    controller: f.controller.lease.clone(),
                    account_token: f.account.token.clone(),
                    target: JoinTarget::Code {
                        number: r.number,
                        pin: r.pin,
                    },
                    permissions,
                },
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await
            .unwrap();
        f.host
            .api()
            .decide(&f.host.lease, &offer, Some(permissions))
            .await
            .unwrap();
        offer
    };
    let credential = SessionCredential {
        session: offer.authorization.grant.session,
        role: SessionRole::Controller,
        secret: offer.relay_secret.clone(),
    };
    f.controller
        .api()
        .post::<_, foldvia_protocol::network::PathPlan>(
            "session/route",
            &RouteRequest {
                credential,
                route: Route::Relay,
            },
        )
        .await
        .unwrap();
    let path = f.wait_route(Route::Relay).await;
    assert_eq!(
        path.offer.authorization.grant.session,
        offer.authorization.grant.session
    );
    let (h, c) = tokio::join!(
        f.host
            .connect_relay(&path.offer, permissions, SessionRole::Host),
        f.controller
            .connect_relay(&offer, permissions, SessionRole::Controller)
    );
    match (h, c) {
        (Ok(h), Ok(c)) => (Arc::new(h), Arc::new(c)),
        (h, c) => panic!(
            "relay setup session={:?} permissions={permissions:?}: host={:?}, controller={:?}",
            offer.authorization.grant.session,
            h.as_ref().err(),
            c.as_ref().err()
        ),
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "128 real paired relay handshakes under the shared 40 Mbps impaired WAN; lifecycle stress, no retry"]
async fn impaired_relay_handshakes_commit_both_roles_without_retry() {
    for round in 0..32 {
        let f = Fixture::open_shaped_paths(
            "127.0.0.1",
            "127.0.0.1",
            PERMISSIONS,
            Some(wan::Conditions {
                bytes_per_second: Some(40 * 125_000),
                impaired: true,
            }),
        )
        .await;
        let mut pairs = Vec::new();
        for index in 0..4 {
            let permissions = if index < 2 {
                PERMISSIONS
            } else {
                Permissions {
                    files: true,
                    ..Default::default()
                }
            };
            let (mut h, mut c) = relay(&f, permissions, index == 0).await;
            let mut hc = Arc::get_mut(&mut h).unwrap().take_control().unwrap();
            let mut cc = Arc::get_mut(&mut c).unwrap().take_control().unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                cc.sender.send(b"controller committed").await.unwrap();
                assert_eq!(
                    hc.receiver.receive().await.unwrap().as_ref(),
                    b"controller committed"
                );
                hc.sender.send(b"host committed").await.unwrap();
                assert_eq!(
                    cc.receiver.receive().await.unwrap().as_ref(),
                    b"host committed"
                );
            })
            .await
            .unwrap();
            pairs.push((h, c, hc, cc));
        }
        println!("impaired handshake lifecycle round {round}: four pairs committed both roles");
        drop(pairs);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real four-session shared FIFO WAN matrix with encrypted media and two actual file transfers"]
async fn four_sessions_share_global_budget_without_starving_media_or_files() {
    matrix(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "four authenticated sessions, real Opus/jitter, synthetic video and actual downloads on shared FIFO; no native audio render"]
async fn opus_video_and_files_share_global_budget_under_network_impairment() {
    matrix(true).await;
}
async fn matrix(audio: bool) {
    let _timer = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let mut reports = Vec::new();
    for mbps in [30u32, 40, 80, 0] {
        for impaired in [false, true] {
            let report = run_case(mbps, impaired, audio).await;
            println!("{report}");
            reports.push(report);
        }
    }
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/global-qos");
    tokio::fs::create_dir_all(&directory).await.unwrap();
    tokio::fs::write(directory.join(if audio {"audio-network-matrix.json"} else {"network-matrix.json"}),serde_json::to_vec_pretty(&serde_json::json!({
        "scope":"four separately authenticated sessions start on the selected-server relay and upgrade to shaped LAN fronts; one FIFO shaper covers both carrier generations; synthetic native UDP media, two production encrypted file downloads; not captured desktop, public NAT or whole-OS wire shaping",
        "conditions":"application cap and shared access-leg FIFO both 30/40/80 Mbps or unlimited; impaired legs each 15-25ms, 1% random loss and periodic 15ms reordering",
        "real_opus_codec_and_jitter":audio,"native_audio_render":false,"cases":reports
    })).unwrap()).await.unwrap();
}
async fn run_case(mbps: u32, impaired: bool, audio: bool) -> serde_json::Value {
    let desktop = Permissions {
        audio,
        ..PERMISSIONS
    };
    let f = Fixture::open_shaped_paths(
        "127.0.0.1",
        "127.0.0.1",
        desktop,
        Some(wan::Conditions {
            bytes_per_second: (mbps > 0).then_some(mbps as u64 * 125_000),
            impaired,
        }),
    )
    .await;
    let qos = Arc::new(Qos::new(mbps));
    let mut pairs = Vec::new();
    for index in 0..4 {
        let permissions = if index < 2 {
            desktop
        } else {
            Permissions {
                files: true,
                ..Default::default()
            }
        };
        pairs.push(relay(&f, permissions, index == 0).await);
    }
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if pairs
                .iter()
                .all(|(h, c)| h.route() == Route::Lan && c.route() == Route::Lan)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("four-session background upgrade did not reach the shaped LAN path")
    });
    let source = f.root.canonicalize().unwrap().join("qos-source.bin");
    tokio::fs::write(&source, vec![0x57; 16 * 1024 * 1024])
        .await
        .unwrap();
    let mut workers = tokio::task::JoinSet::new();
    let clock = Arc::new(std::sync::OnceLock::<Instant>::new());
    let barrier = Arc::new(tokio::sync::Barrier::new(if audio { 6 } else { 5 }));
    let sound = audio.then(|| Arc::new(AudioLoad::default()));
    let opus = Arc::new(if audio { opus_frames() } else { Vec::new() });
    let mut transfers = Vec::new();
    let mut senders = Vec::new();
    let mut receivers = Vec::new();
    let mut latencies = Vec::new();
    for (index, (h, c)) in pairs.iter_mut().enumerate() {
        let gate = Arc::new(
            BulkGate::shared(qos.clone())
                .unwrap()
                .with_packet_carrier(h.adaptive_paths()),
        );
        if index < 2 {
            let own_sound = if index == 0 { sound.clone() } else { None };
            let audio_rate = if own_sound.is_some() {
                (opus[0].len() + h.media().unwrap().wire_overhead()) as u64 * 50
            } else {
                0
            };
            gate.media_limit(500_000 + audio_rate).unwrap();
            if let Some(sound) = own_sound.clone() {
                let (ready, clock, frames, gate, link) = (
                    barrier.clone(),
                    clock.clone(),
                    opus.clone(),
                    gate.clone(),
                    h.media().unwrap().clone(),
                );
                workers.spawn(async move {
                    ready.wait().await;
                    for (index, frame) in frames.iter().enumerate() {
                        let due = *clock.get().unwrap() + Duration::from_millis(index as u64 * 20);
                        tokio::time::sleep_until(due.into()).await;
                        loop {
                            match gate
                                .media_ready(
                                    frame.len() + link.wire_overhead(),
                                    Instant::now(),
                                    due + Duration::from_millis(60),
                                )
                                .unwrap()
                            {
                                foldvia_media::qos::Admission::Ready => break,
                                foldvia_media::qos::Admission::Wait(at) => {
                                    tokio::time::sleep_until(at.into()).await
                                }
                                foldvia_media::qos::Admission::Expired => {
                                    panic!("Opus admission missed its deadline")
                                }
                            }
                        }
                        sound.send_at.lock().unwrap().push(Instant::now());
                        link.send(Purpose::Audio, frame).await.unwrap();
                        sound.sent.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            let mut inbox = Arc::get_mut(c).unwrap().take_media_receiver().unwrap();
            let seen = Arc::new(AtomicU64::new(0));
            let seen_copy = seen.clone();
            receivers.push(seen);
            let times = Arc::new(Mutex::new(Vec::<u64>::new()));
            latencies.push(times.clone());
            let elapsed = clock.clone();
            workers.spawn(async move {
                let mut jitter = foldvia_media::audio::Jitter::default();
                let mut decoder = foldvia_media::audio::Decoder::new().unwrap();
                let mut pcm = [0f32; foldvia_media::audio::SAMPLES];
                let mut resets = 0;
                while let Ok(packet) = inbox.receive().await {
                    // Authenticated path probes can arrive after the handshake,
                    // especially on the delayed/reordered shared FIFO.
                    if packet.purpose == Purpose::Probe {
                        continue;
                    }
                    if packet.purpose == Purpose::Audio {
                        let sound = own_sound.as_ref().expect("audio without grant/load");
                        assert_eq!(&packet.data[..4], &1u32.to_be_bytes());
                        let packet =
                            foldvia_media::audio::Packet::parse(packet.data.slice(4..)).unwrap();
                        let sent = sound.send_at.lock().unwrap()[packet.sequence as usize - 1];
                        sound
                            .times
                            .lock()
                            .unwrap()
                            .push(sent.elapsed().as_micros() as u64);
                        jitter.push(packet, Instant::now());
                    } else {
                        assert_eq!(packet.purpose, Purpose::Media);
                        assert_eq!(packet.data.len(), 1100);
                        let sent = u64::from_be_bytes(packet.data[8..16].try_into().unwrap());
                        times.lock().unwrap().push(
                            (elapsed.get().unwrap().elapsed().as_nanos() as u64 - sent) / 1000,
                        );
                        seen_copy.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(sound) = &own_sound {
                        if jitter.resets != resets {
                            decoder = foldvia_media::audio::Decoder::new().unwrap();
                            resets = jitter.resets;
                        }
                        while let Some(frame) = jitter.pop(Instant::now()) {
                            let concealed =
                                !matches!(&frame, foldvia_media::audio::Playout::Packet(_));
                            decoder.decode(frame, &mut pcm).unwrap();
                            let mut decoded = sound.decoded.lock().unwrap();
                            decoded.0 += 1;
                            decoded.1 += pcm.iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
                            decoded.2 += u64::from(concealed);
                        }
                    }
                }
            });
            let sent = Arc::new(AtomicU64::new(0));
            senders.push(sent.clone());
            let link = h.media().unwrap().clone();
            let elapsed = clock.clone();
            let ready = barrier.clone();
            workers.spawn(async move {
                ready.wait().await;
                let stop = *elapsed.get().unwrap() + Duration::from_secs(4);
                let mut pacer = Pacer::new(500_000, Instant::now()).unwrap();
                let mut data = vec![0x6d; 1100];
                let bytes = data.len() + link.wire_overhead();
                while Instant::now() < stop {
                    let now = Instant::now();
                    let deadline = now + Duration::from_millis(100);
                    let at = pacer.reserve(bytes, now, deadline).unwrap();
                    tokio::time::sleep_until(at.into()).await;
                    loop {
                        match gate.media_ready(bytes, Instant::now(), deadline).unwrap() {
                            foldvia_media::qos::Admission::Ready => break,
                            foldvia_media::qos::Admission::Wait(at) => {
                                tokio::time::sleep_until(at.into()).await
                            }
                            foldvia_media::qos::Admission::Expired => {
                                panic!("global admission exceeded media deadline")
                            }
                        }
                    }
                    let sequence = sent.load(Ordering::Relaxed) + 1;
                    data[..8].copy_from_slice(&sequence.to_be_bytes());
                    data[8..16].copy_from_slice(
                        &(elapsed.get().unwrap().elapsed().as_nanos() as u64).to_be_bytes(),
                    );
                    link.send(Purpose::Media, &data).await.unwrap();
                    sent.fetch_add(1, Ordering::Relaxed);
                }
            });
        } else {
            let (outgoing, incoming) = tokio::join!(
                c.open_stream(StreamPurpose::Files),
                h.accept_stream(StreamPurpose::Files)
            );
            let incoming = incoming.unwrap();
            let permissions = h.permissions();
            workers.spawn(async move {
                let _ = FileService::default()
                    .serve(incoming, permissions, gate)
                    .await;
            });
            let mut client = FileClient::new(outgoing.unwrap(), Arc::new(BulkGate::quic_only()));
            let transfer = Transfer::default();
            transfers.push(transfer.clone());
            let source = source.to_str().unwrap().to_owned();
            let destination = f
                .root
                .canonicalize()
                .unwrap()
                .join(format!("qos-download-{index}.bin"));
            let ready = barrier.clone();
            workers.spawn(async move {
                ready.wait().await;
                let result = client
                    .download_monitored(source, &destination, &transfer)
                    .await;
                assert!(
                    result.is_ok() || matches!(result, Err(FileError::Cancelled)),
                    "{result:?}"
                );
            });
        }
    }
    let start = Instant::now();
    clock.set(start).unwrap();
    barrier.wait().await;
    tokio::time::sleep_until((start + Duration::from_secs(4)).into()).await;
    let elapsed = start.elapsed().as_secs_f64();
    let file_bytes: Vec<_> = transfers.iter().map(|t| t.progress().processed).collect();
    for transfer in &transfers {
        transfer.cancel();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut media = Vec::new();
    let mut native_wire = 0u64;
    for index in 0..2 {
        let sent = senders[index].load(Ordering::Relaxed);
        let received = receivers[index].load(Ordering::Relaxed);
        let mut times = latencies[index].lock().unwrap().clone();
        assert!(!times.is_empty(), "no native media delivered");
        times.sort_unstable();
        let p95 = times[times.len() * 95 / 100] as f64 / 1000.0;
        let loss = sent.saturating_sub(received) as f64 / sent as f64;
        let wire_bytes = 1100 + pairs[index].0.media().unwrap().wire_overhead();
        assert!(
            received as f64 * wire_bytes as f64 / elapsed >= 500_000.0 * 0.85,
            "media throughput starved: {received} packets in {elapsed}s at {mbps}Mbps impaired={impaired}"
        );
        assert!(
            p95 < 100.0,
            "media P95 {p95}ms at {mbps}Mbps impaired={impaired}"
        );
        assert!(
            loss < if impaired { 0.05 } else { 0.005 },
            "media loss {loss} at {mbps}Mbps impaired={impaired}"
        );
        native_wire += sent * wire_bytes as u64;
        media.push(serde_json::json!({"sent":sent,"received":received,"loss":loss,"p95_ms":p95}));
    }
    assert!(
        file_bytes.iter().all(|&n| n >= 65_536),
        "file starvation: {file_bytes:?}"
    );
    let audio_report=sound.as_ref().map(|sound| {
        let sent=sound.sent.load(Ordering::Relaxed);let mut times=sound.times.lock().unwrap().clone();times.sort_unstable();
        assert!(times.len()>=170,"Opus throughput starved");let p95=times[times.len()*95/100] as f64/1000.0;
        let loss=(sent-times.len() as u64) as f64/sent as f64;
        assert!(p95<100.0,"Opus latency {p95}ms at {mbps}Mbps impaired={impaired}");
        assert!(loss<if impaired {0.05} else {0.005},"Opus loss {loss} at {mbps}Mbps impaired={impaired}");
        let decoded=sound.decoded.lock().unwrap();assert!(decoded.0>=170 && decoded.1>1.0,"Opus playout lost its signal");
        native_wire+=sent*(opus[0].len()+pairs[0].0.media().unwrap().wire_overhead()) as u64;
        serde_json::json!({"sent":sent,"received":times.len(),"p95_ms":p95,"loss":loss,"decoded_blocks":decoded.0,"decoded_signal_energy":decoded.1,"concealed_blocks_including_drain":decoded.2,"native_render":false})
    });
    let total_rate = (file_bytes.iter().sum::<u64>() + native_wire) as f64 / elapsed;
    if mbps > 0 {
        assert!(
            total_rate < mbps as f64 * 125_000.0 * 0.95 + 16_384.0 / elapsed,
            "aggregate admission exceeded cap: {total_rate}"
        );
    }
    assert!(pairs.iter().all(
        |(h, c)| h.connection.close_reason().is_none() && c.connection.close_reason().is_none()
    ));
    assert!(
        pairs.iter().all(|(h, c)| h.route() == Route::Lan
            && c.route() == Route::Lan
            && h.path_generation() >= 1
            && c.path_generation() >= 1),
        "background direct upgrade did not traverse the shaped peer fronts"
    );
    assert!(
        f.wan
            .as_ref()
            .unwrap()
            .peer_forwarded
            .load(Ordering::Relaxed)
            > 0,
        "four-session direct carriers bypassed the shared shaper"
    );
    let state = qos.snapshot().unwrap();
    for (h, c) in &pairs {
        h.connection.close(0u32.into(), b"qos check complete");
        c.connection.close(0u32.into(), b"qos check complete");
    }
    workers.abort_all();
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result {
            assert!(error.is_cancelled(), "{error}");
        }
    }
    assert_eq!(
        qos.snapshot().unwrap().sessions,
        0,
        "all scheduler memberships must be released"
    );
    serde_json::json!({"mbps":mbps,"impaired":impaired,"elapsed_seconds":elapsed,"file_received_bytes":file_bytes,"media":media,"audio":audio_report,"aggregate_payload_and_native_wire_bytes_per_second":total_rate,
        "bulk_budget_bytes_per_second":state.bulk_bytes_per_second,"separately_authorized_sessions":4,"source_memberships_released":true,
        "host_path_generations":pairs.iter().map(|(h,_)|h.path_generation()).collect::<Vec<_>>(),"controller_path_generations":pairs.iter().map(|(_,c)|c.path_generation()).collect::<Vec<_>>(),
        "peer_front_forwarded_bytes":f.wan.as_ref().unwrap().peer_forwarded.load(Ordering::Relaxed),
        "shaper_drops":f.wan.as_ref().unwrap().drops.load(Ordering::Relaxed)})
}
