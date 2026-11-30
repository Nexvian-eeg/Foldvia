//! Capacity gate using real accounts, signatures, TCP connections and long polls.
//! Run in Release; no password bypass or production-only test switch exists.
use ed25519_dalek::{Signer, SigningKey};
use foldvia_core::{ServerEndpoint, service::ServiceClient};
use foldvia_protocol::{DeviceId, network::*, signaling::*};
use foldvia_server::{AppState, ServerLimits, Store, network::NetworkServer, router};
use foldvia_transport::{DeviceIdentity, hub::MediaHub, read_control, write_control};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 12)]
#[ignore = "release capacity gate: 2000 accounts, QUIC observers and native UDP probes held for 45 seconds"]
async fn two_thousand_authenticated_accounts_remain_online() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("foldvia_server::network=debug")
        .try_init();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/capacity");
    std::fs::create_dir_all(&root).unwrap();
    let suffix = hex::encode(rand::random::<[u8; 8]>());
    let db = rusqlite::Connection::open(root.join(format!("{suffix}.sqlite3"))).unwrap();
    let mut state = AppState::new(Store::with_limits(db, ServerLimits::default()).unwrap());
    let _network = NetworkServer::start(
        &mut state,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let api = ServiceClient::connect(
        ServerEndpoint::parse(&format!("http://{address}")).unwrap(),
        None,
    )
    .await
    .unwrap();
    let (reliable, native, certificate) = api.network_addresses().await.unwrap()[0];
    // Multiplex test clients on one endpoint to isolate server connection costs.
    // Native UDP retains a distinct production MediaHub/socket for every device.
    let endpoint = foldvia_transport::client("127.0.0.1:0".parse().unwrap(), certificate).unwrap();
    let cursor = Arc::new(AtomicUsize::new(0));
    let heartbeats = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let observer_failures = Arc::new(AtomicUsize::new(0));
    let mut workers = tokio::task::JoinSet::new();
    let started = Instant::now();
    for _ in 0..8 {
        let api = api.clone();
        let cursor = cursor.clone();
        let heartbeats = heartbeats.clone();
        let failures = failures.clone();
        let endpoint = endpoint.clone();
        let observations = observations.clone();
        let observer_failures = observer_failures.clone();
        workers.spawn(async move {
            let mut clients = Vec::new();
            loop {
                let index = cursor.fetch_add(1, Ordering::Relaxed);
                if index >= 2000 {
                    break;
                }
                let request = AccountLogin {
                    name: format!("capacity-{index:04}"),
                    password: hex::encode(rand::random::<[u8; 32]>()),
                };
                let account = loop {
                    match api.login(&request, true).await {
                        Ok(a) => break a,
                        Err(e) if e.retryable() => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(e) => panic!("create {index}: {e}"),
                    }
                };
                let key = SigningKey::generate(&mut rand::rngs::OsRng);
                let noise = DeviceIdentity::generate().unwrap();
                let descriptor = DeviceDescriptor {
                    server: Some(api.server()),
                    identity: DeviceId::of_key(&key.verifying_key()),
                    noise: noise.public,
                    signing_key: key.verifying_key().to_bytes(),
                    name: format!("Device {index}"),
                    certificate: rand::random(),
                    direct: vec![],
                    signature: Vec::new(),
                }
                .sign(&key)
                .unwrap();
                let registration = api.register(&descriptor, &key).await.unwrap();
                api.bind(&registration.lease, &descriptor, &key, &account.token)
                    .await
                    .unwrap();
                let api = api.clone();
                let lease = registration.lease;
                let connection = endpoint
                    .connect(reliable, "remotelink")
                    .unwrap()
                    .await
                    .unwrap_or_else(|error| panic!("QUIC observer {index}: {error}"));
                let (mut send, mut receive) = connection.open_bi().await.unwrap();
                let mut hello = NetworkHello {
                    lease: lease.clone(),
                    action: NetworkAction::Observe,
                    signature: Vec::new(),
                };
                let mut exporter = [0; 32];
                connection
                    .export_keying_material(&mut exporter, b"RemoteLink server network v4", b"")
                    .unwrap();
                hello.signature = key
                    .sign(&hello.signing_bytes(&exporter).unwrap())
                    .to_bytes()
                    .to_vec();
                write_control(&mut send, &hello).await.unwrap();
                let media = MediaHub::bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let observation: Observation = read_control(&mut receive).await.unwrap();
                assert_eq!(observation.reliable, endpoint.local_addr().unwrap());
                assert_eq!(
                    media.observe(native, &observation.ticket).await.unwrap(),
                    media.local_addr().unwrap()
                );
                observations.fetch_add(1, Ordering::Relaxed);
                if index.is_multiple_of(100) {
                    println!(
                        "established network observer {index}; completed probes {}",
                        observations.load(Ordering::Relaxed)
                    );
                }
                let completed = observations.clone();
                let failed = observer_failures.clone();
                let observer = tokio::spawn(async move {
                    loop {
                        let exchange = async {
                            tokio::time::sleep(Duration::from_secs(20)).await;
                            write_control(&mut send, &true).await?;
                            let observation: Observation = read_control(&mut receive).await?;
                            media.observe(native, &observation.ticket).await?;
                            Ok::<_, foldvia_transport::TransportError>(())
                        };
                        match tokio::time::timeout(Duration::from_secs(30), exchange).await {
                            Ok(Ok(())) if connection.close_reason().is_none() => {
                                completed.fetch_add(1, Ordering::Relaxed);
                            }
                            result => {
                                failed.fetch_add(1, Ordering::Relaxed);
                                panic!("authenticated observation failed: {result:?}");
                            }
                        }
                    }
                });
                let counts = heartbeats.clone();
                let errors = failures.clone();
                let heartbeat = tokio::spawn(async move {
                    loop {
                        match api.poll(&lease, 15).await {
                            Ok(_) => {
                                counts.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => {
                                errors.fetch_add(1, Ordering::Relaxed);
                                panic!("online heartbeat failed: {e}")
                            }
                        }
                    }
                });
                clients.push((heartbeat, observer));
            }
            clients
        });
    }
    let mut clients = Vec::new();
    while let Some(worker) = workers.join_next().await {
        clients.extend(worker.unwrap());
    }
    let setup_seconds = started.elapsed().as_secs_f64();
    assert_eq!(clients.len(), 2000);
    assert_eq!(state.online_devices().unwrap(), 2000);
    let observations_at_hold = observations.load(Ordering::Relaxed);
    println!(
        "2000 authenticated accounts, QUIC observers and native UDP sockets established; holding for 45 seconds"
    );
    let http = reqwest::Client::new();
    let mut latencies = Vec::new();
    let hold = Instant::now();
    while hold.elapsed() < Duration::from_secs(45) {
        let probe = Instant::now();
        http.post(format!("http://{address}/remotelink/server/status"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        latencies.push(probe.elapsed().as_micros() as u64);
        assert_eq!(state.online_devices().unwrap(), 2000);
        assert_eq!(failures.load(Ordering::Relaxed), 0);
        assert_eq!(observer_failures.load(Ordering::Relaxed), 0);
        assert!(
            clients
                .iter()
                .all(|(heartbeat, observer)| !heartbeat.is_finished() && !observer.is_finished())
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    latencies.sort_unstable();
    let p95 = latencies[(latencies.len() - 1) * 95 / 100];
    assert!(heartbeats.load(Ordering::Relaxed) >= 4000);
    assert!(observations.load(Ordering::Relaxed) >= observations_at_hold + 4000);
    assert!(
        p95 < 500_000,
        "health p95 exceeded 500 ms under 2000 online accounts"
    );
    let report = serde_json::json!({"scope":"real HTTP/Argon2id/SQLite, signed QUIC observers and 2000 production native UDP hubs; server and clients in one local process, test QUIC clients share one endpoint", "accounts_online":2000,"authenticated_quic_observers":2000,"native_udp_sockets":2000,"completed_native_observations":observations.load(Ordering::Relaxed),"native_observation_failures":observer_failures.load(Ordering::Relaxed),"setup_seconds":setup_seconds,"hold_seconds":hold.elapsed().as_secs_f64(),"completed_long_polls":heartbeats.load(Ordering::Relaxed),"heartbeat_failures":failures.load(Ordering::Relaxed),"status_p95_us":p95});
    println!("{report}");
    std::fs::write(
        root.join("2000-online-report.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    for (heartbeat, observer) in clients {
        heartbeat.abort();
        observer.abort();
    }
    endpoint.close(0u32.into(), b"capacity verification complete");
    server.abort();
}
