//! Capacity gate using real accounts, signatures, TCP connections and long polls.
//! Run in Release; no password bypass or production-only test switch exists.
use ed25519_dalek::{Signer, SigningKey};
use foldvia_core::{
    ServerEndpoint,
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::{DeviceId, network::*, signaling::*};
use foldvia_server::{AppState, ServerLimits, Store, network::NetworkServer, router};
use foldvia_transport::{DeviceIdentity, hub::MediaHub, read_control, write_control};
use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct PrivateServer {
    child: Child,
    executable: PathBuf,
}
impl Drop for PrivateServer {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.executable);
    }
}

impl PrivateServer {
    async fn start(root: &Path) -> (Self, std::net::SocketAddr, ServiceClient) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let data = root.join("server");
        std::fs::create_dir(&data).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // A long-running fixture must not lock Cargo's build output on Windows.
        // Use the exact built binary in its owned directory, without rebuilding
        // or changing the server's runtime behavior.
        let built = Path::new(env!("CARGO_BIN_EXE_foldvia-server"));
        let executable = root.join(built.file_name().unwrap());
        std::fs::copy(built, &executable).unwrap();
        let mut command = std::process::Command::new(&executable);
        command
            .env("FOLDVIA_BIND", address.to_string())
            .env("FOLDVIA_QUIC_BIND", "127.0.0.1:0")
            .env("FOLDVIA_MEDIA_BIND", "127.0.0.1:0")
            .env("FOLDVIA_DATA", data)
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(root.join("server.stdout")).unwrap())
            .stderr(std::fs::File::create(root.join("server.stderr")).unwrap());
        for name in [
            "FOLDVIA_MAX_ACCOUNTS",
            "FOLDVIA_MAX_ONLINE_DEVICES",
            "FOLDVIA_MAX_REMOTE_SESSIONS",
            "FOLDVIA_MAX_PENDING_CHALLENGES",
            "FOLDVIA_DEVICES_PER_ACCOUNT",
            "FOLDVIA_LOGINS_PER_ACCOUNT",
            "FOLDVIA_PASSWORD_WORKERS",
        ] {
            command.env_remove(name);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        let mut child = Self {
            child: command.spawn().unwrap(),
            executable,
        };
        let endpoint = ServerEndpoint::parse(&format!("http://{address}")).unwrap();
        let api = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                assert!(
                    child.child.try_wait().unwrap().is_none(),
                    "private capacity server stopped"
                );
                match ServiceClient::connect(endpoint.clone(), None).await {
                    Ok(api) => break api,
                    Err(ServiceError::Network(_)) => {
                        tokio::time::sleep(Duration::from_millis(25)).await
                    }
                    Err(error) => panic!("private capacity server: {error}"),
                }
            }
        })
        .await
        .expect("private capacity server did not start");
        (child, address, api)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 12)]
#[ignore = "release capacity gate: 2000 accounts, QUIC observers and native UDP probes held for 45 seconds"]
async fn two_thousand_authenticated_accounts_remain_online() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("foldvia_server::network=debug")
        .try_init();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/capacity");
    std::fs::create_dir_all(&root).unwrap();
    let suffix = hex::encode(rand::random::<[u8; 8]>());
    let root = root.join(suffix);
    std::fs::create_dir(&root).unwrap();
    let external = std::env::var_os("FOLDVIA_CAPACITY_SERVER_PROCESS").is_some();
    let mut child = None;
    let mut in_process = None;
    let (address, api) = if external {
        let (server, address, api) = PrivateServer::start(&root).await;
        child = Some(server);
        (address, api)
    } else {
        let db = rusqlite::Connection::open(root.join("server.sqlite3")).unwrap();
        let mut state = AppState::new(Store::with_limits(db, ServerLimits::default()).unwrap());
        let network = NetworkServer::start(
            &mut state,
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = router(state.clone());
        let http = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = ServiceClient::connect(
            ServerEndpoint::parse(&format!("http://{address}")).unwrap(),
            None,
        )
        .await
        .unwrap();
        in_process = Some((state, network, http));
        (address, api)
    };
    let (reliable, native, certificate) = api.network_addresses().await.unwrap()[0];
    // Keep one shared client endpoint as the reference. Sharding identifies
    // generator contention without changing accounts, connections or traffic.
    let endpoint_count: usize = std::env::var("FOLDVIA_CAPACITY_CLIENT_ENDPOINTS")
        .map_or(1, |value| {
            value.parse().expect("numeric client endpoint count")
        });
    assert!((1..=8).contains(&endpoint_count));
    let hold_windows: usize = std::env::var("FOLDVIA_CAPACITY_HOLD_WINDOWS").map_or(1, |value| {
        value.parse().expect("numeric capacity hold window count")
    });
    assert!((1..=160).contains(&hold_windows));
    let endpoints: Vec<_> = (0..endpoint_count)
        .map(|_| foldvia_transport::client("127.0.0.1:0".parse().unwrap(), certificate).unwrap())
        .collect();
    let cursor = Arc::new(AtomicUsize::new(0));
    let heartbeats = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(AtomicUsize::new(0));
    let observer_failures = Arc::new(AtomicUsize::new(0));
    let initialized = Arc::new(AtomicUsize::new(0));
    let mut workers = tokio::task::JoinSet::new();
    let started = Instant::now();
    for worker in 0..8 {
        let api = api.clone();
        let cursor = cursor.clone();
        let heartbeats = heartbeats.clone();
        let failures = failures.clone();
        let endpoint = endpoints[worker % endpoint_count].clone();
        let observations = observations.clone();
        let observer_failures = observer_failures.clone();
        let initialized = initialized.clone();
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
                let setup = Instant::now();
                let account = loop {
                    match api.login(&request, true).await {
                        Ok(a) => break a,
                        Err(e) if e.retryable() => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(e) => panic!("create {index}: {e}"),
                    }
                };
                let login_ms = setup.elapsed().as_millis();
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
                let bind_ms = setup.elapsed().as_millis();
                let api = api.clone();
                let lease = registration.lease;
                let connection = endpoint
                    .connect(reliable, "remotelink")
                    .unwrap()
                    .await
                    .unwrap_or_else(|error| panic!(
                        "QUIC observer {index}, worker {worker}: {error}; login={login_ms}ms bound={bind_ms}ms total={}ms client_endpoints={endpoint_count} completed={} local_endpoint={:?}",
                        setup.elapsed().as_millis(),
                        observations.load(Ordering::Relaxed),
                        endpoint.stats()
                    ));
                let quic_ms = setup.elapsed().as_millis();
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
                initialized.fetch_add(1, Ordering::Relaxed);
                if index.is_multiple_of(100) {
                    println!(
                        "established network observer {index}; completed probes {}; cumulative login={login_ms}ms bind={bind_ms}ms quic={quic_ms}ms udp={}ms",
                        observations.load(Ordering::Relaxed), setup.elapsed().as_millis()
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
        if worker.is_err() {
            if let Some((state, network, _)) = &in_process {
                eprintln!(
                    "setup stopped with directory={:?}, listener={:?}",
                    state.online_devices(),
                    network.quic_stats()
                );
            }
            eprintln!(
                "{} authenticated observers fully initialized",
                initialized.load(Ordering::Relaxed)
            );
        }
        clients.extend(worker.unwrap());
    }
    let setup_seconds = started.elapsed().as_secs_f64();
    assert_eq!(clients.len(), 2000);
    if let Some((state, _, _)) = &in_process {
        assert_eq!(state.online_devices().unwrap(), 2000);
    }
    println!(
        "2000 authenticated accounts, QUIC observers and native UDP sockets established; holding for {hold_windows} × 45 seconds"
    );
    let http = reqwest::Client::new();
    let mut latencies = Vec::new();
    let hold = Instant::now();
    for window in 1..=hold_windows {
        let start = Instant::now();
        let observations_before = observations.load(Ordering::Relaxed);
        let heartbeats_before = heartbeats.load(Ordering::Relaxed);
        while start.elapsed() < Duration::from_secs(45) {
            let probe = Instant::now();
            http.post(format!("http://{address}/remotelink/server/status"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            latencies.push(probe.elapsed().as_micros() as u64);
            if let Some((state, _, _)) = &in_process {
                assert_eq!(state.online_devices().unwrap(), 2000);
            }
            if let Some(child) = &mut child {
                assert!(child.child.try_wait().unwrap().is_none());
            }
            assert_eq!(failures.load(Ordering::Relaxed), 0);
            assert_eq!(observer_failures.load(Ordering::Relaxed), 0);
            assert!(clients.iter().all(|(heartbeat, observer)| {
                !heartbeat.is_finished() && !observer.is_finished()
            }));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let polls = heartbeats.load(Ordering::Relaxed) - heartbeats_before;
        let renewals = observations.load(Ordering::Relaxed) - observations_before;
        assert!(
            polls >= 4000 && renewals >= 4000,
            "hold window {window}: {polls} polls, {renewals} UDP observations"
        );
        println!("hold window {window}/{hold_windows}: {polls} polls, {renewals} UDP observations");
    }
    latencies.sort_unstable();
    let p95 = latencies[(latencies.len() * 95).div_ceil(100) - 1];
    assert!(
        p95 < 500_000,
        "health p95 exceeded 500 ms under 2000 online accounts"
    );
    let report = serde_json::json!({"scope":"real HTTP/Argon2id/SQLite, signed QUIC observers and 2000 production native UDP hubs on loopback", "server_process_separate":external,"server_directory_count_checked":!external,"client_endpoints":endpoint_count,"accounts_online":2000,"authenticated_quic_observers":2000,"native_udp_sockets":2000,"completed_native_observations":observations.load(Ordering::Relaxed),"native_observation_failures":observer_failures.load(Ordering::Relaxed),"setup_seconds":setup_seconds,"hold_windows":hold_windows,"hold_seconds":hold.elapsed().as_secs_f64(),"completed_long_polls":heartbeats.load(Ordering::Relaxed),"heartbeat_failures":failures.load(Ordering::Relaxed),"status_p95_us":p95});
    println!("{report}");
    std::fs::write(
        root.join("2000-online.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    for (heartbeat, observer) in clients {
        heartbeat.abort();
        observer.abort();
    }
    for endpoint in endpoints {
        endpoint.close(0u32.into(), b"capacity verification complete");
    }
    if let Some((_, _, http)) = in_process {
        http.abort();
    }
}
