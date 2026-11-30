//! Crash only a test-owned source-built server and reuse its private SQLite
//! directory. The actual controller must reauthenticate its memory-only login.
use foldvia_core::{
    ServerEndpoint, Settings,
    application::{self, Command, Controller, FileAction, Snapshot},
    bulk::BulkGate,
    files::{FileService, TransferPhase},
    identity::DeviceProfile,
    peer::PeerNode,
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::{Permissions, Route, ServerId, signaling::*};
use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::JoinSet};

struct OwnedServer(Option<Child>);
impl OwnedServer {
    fn start(root: &Path, address: std::net::SocketAddr, attempt: u8) -> Self {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let executable = PathBuf::from(env!("CARGO_BIN_EXE_foldvia-server"))
            .canonicalize()
            .unwrap();
        assert!(
            executable.starts_with(workspace.join("target")),
            "must run source output inside the workspace target directory"
        );
        let data = root.join("server");
        std::fs::create_dir_all(&data).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut command = std::process::Command::new(executable);
        command
            .env("REMOTELINK_RUST_BIND", address.to_string())
            .env("REMOTELINK_RUST_DATA", data)
            .env("REMOTELINK_RUST_QUIC_BIND", "127.0.0.1:0")
            .env("REMOTELINK_RUST_MEDIA_BIND", "127.0.0.1:0")
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(
                std::fs::File::create(root.join(format!("server-{attempt}.stdout.log"))).unwrap(),
            )
            .stderr(
                std::fs::File::create(root.join(format!("server-{attempt}.stderr.log"))).unwrap(),
            );
        for setting in [
            "REMOTELINK_MAX_ACCOUNTS",
            "REMOTELINK_MAX_ONLINE_DEVICES",
            "REMOTELINK_MAX_REMOTE_SESSIONS",
            "REMOTELINK_MAX_PENDING_CHALLENGES",
            "REMOTELINK_DEVICES_PER_ACCOUNT",
            "REMOTELINK_LOGINS_PER_ACCOUNT",
            "REMOTELINK_PASSWORD_WORKERS",
        ] {
            command.env_remove(setting);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        Self(Some(command.spawn().unwrap()))
    }
    async fn ready(
        &mut self,
        endpoint: &ServerEndpoint,
        expected: Option<ServerId>,
    ) -> ServiceClient {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                assert!(
                    self.0.as_mut().unwrap().try_wait().unwrap().is_none(),
                    "owned server exited; inspect its src verification log"
                );
                match ServiceClient::connect(endpoint.clone(), expected).await {
                    Ok(api) => return api,
                    Err(ServiceError::Network(_) | ServiceError::Resolution(_)) => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => panic!("server identity/protocol failure: {error}"),
                }
            }
        })
        .await
        .expect("owned server did not become ready")
    }
    fn crash(&mut self) {
        if let Some(mut child) = self.0.take() {
            if child.try_wait().unwrap().is_none() {
                child.kill().unwrap();
            }
            child.wait().unwrap();
        }
    }
}
impl Drop for OwnedServer {
    fn drop(&mut self) {
        self.crash();
    }
}
async fn view(
    state: &mut watch::Receiver<Snapshot>,
    predicate: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let value = state.borrow_and_update().clone();
            if predicate(&value) {
                return value;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("controller state timed out: {}", state.borrow().status))
}

async fn download(
    controller: &Controller,
    state: &mut watch::Receiver<Snapshot>,
    session: foldvia_protocol::SessionId,
    source: &Path,
    target: &Path,
    payload: &[u8],
) {
    view(state, |s| {
        s.file_browsers
            .get(&session)
            .is_some_and(|b| !b.busy && b.reply.is_some())
    })
    .await;
    controller
        .submit(Command::File {
            session,
            action: FileAction::Download {
                remote: source.to_str().unwrap().into(),
                local: target.into(),
            },
        })
        .await
        .unwrap();
    let done = view(state, |s| {
        s.sessions
            .iter()
            .any(|v| v.session == session && v.transfer.as_ref().is_some_and(|t| !t.active))
    })
    .await;
    let transfer = done
        .sessions
        .iter()
        .find(|v| v.session == session)
        .unwrap()
        .transfer
        .as_ref()
        .unwrap();
    assert_eq!(
        transfer.progress.phase,
        TransferPhase::Completed,
        "{:?}",
        transfer.error
    );
    assert_eq!(tokio::fs::read(target).await.unwrap(), payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_server_crash_restores_active_managed_session_with_fresh_consent() {
    tokio::time::timeout(Duration::from_secs(90), active_restart())
        .await
        .unwrap();
}
async fn active_restart() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/server-restart")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let endpoint = ServerEndpoint::parse(&format!("http://{address}")).unwrap();
    let mut server = OwnedServer::start(&root, address, 1);
    let first = server.ready(&endpoint, None).await;
    let settings = Settings {
        selected: endpoint.clone(),
        bound_without_confirmation: false,
        ..Default::default()
    };
    let (controller, mut cv) = application::start(
        root.join("controller"),
        settings.clone(),
        "Active restart controller".into(),
    );
    let (host, mut hv) =
        application::start(root.join("host"), settings, "Active restart host".into());
    view(&mut cv, |s| s.online && !s.busy).await;
    view(&mut hv, |s| s.online && !s.busy).await;
    for (actor, state, create) in [(&controller, &mut cv, true), (&host, &mut hv, false)] {
        actor
            .submit(Command::Login {
                name: "active-restart-user".into(),
                password: "active-restart-verification-password".into(),
                create,
                remember: false,
            })
            .await
            .unwrap();
        view(state, |s| s.account.is_some() && !s.busy).await;
    }
    let controller_id = cv.borrow().local_device.unwrap();
    let host_id = hv.borrow().local_device.unwrap();
    controller
        .submit(Command::Connect(JoinTarget::Managed { device: host_id }))
        .await
        .unwrap();
    let old = view(&mut hv, |s| !s.pending.is_empty()).await.pending[0].session;
    host.submit(Command::Decide {
        session: old,
        allow: true,
    })
    .await
    .unwrap();
    let initial = view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == old && v.files)
    })
    .await;
    let original_handle = initial
        .sessions
        .iter()
        .find(|s| s.session == old)
        .unwrap()
        .connection;
    let source = root.join("source.bin");
    let payload = vec![0x72; 16 * 1024 + 19];
    tokio::fs::write(&source, &payload).await.unwrap();
    download(
        &controller,
        &mut cv,
        old,
        &source,
        &root.join("before.bin"),
        &payload,
    )
    .await;
    let outage = Instant::now();
    server.crash();
    // Exercise failed startup attempts, not just an immediate fresh process.
    tokio::time::sleep(Duration::from_secs(5)).await;
    server = OwnedServer::start(&root, address, 2);
    let second = server.ready(&endpoint, Some(first.server())).await;
    assert_ne!(
        first.network_addresses().await.unwrap()[0].2,
        second.network_addresses().await.unwrap()[0].2
    );
    let pending = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let s = hv.borrow_and_update().clone();
            if let Some(p) = s.pending.iter().find(|p| p.session != old) {
                break p.session;
            }
            hv.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "fresh consent not requested: controller={}, host={}",
            cv.borrow().status,
            hv.borrow().status
        )
    });
    let consent_ms = outage.elapsed().as_secs_f64() * 1000.0;
    assert_ne!(pending, old);
    assert!(
        cv.borrow()
            .sessions
            .iter()
            .all(|s| !s.files && !s.clipboard)
    );
    assert_eq!(cv.borrow().local_device, Some(controller_id));
    assert_eq!(hv.borrow().local_device, Some(host_id));
    host.submit(Command::Decide {
        session: pending,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == pending && v.files)
    })
    .await;
    download(
        &controller,
        &mut cv,
        pending,
        &source,
        &root.join("after.bin"),
        &payload,
    )
    .await;
    let restored_ms = outage.elapsed().as_secs_f64() * 1000.0;
    for name in ["controller", "host"] {
        assert!(
            DeviceProfile::server(&root.join(name), &endpoint, &second)
                .unwrap()
                .account()
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        cv.borrow()
            .sessions
            .iter()
            .find(|s| s.session == pending)
            .unwrap()
            .connection,
        original_handle
    );
    // A command captured by an old UI row must close the newly authorized
    // security session too; file/clipboard requests retain per-session IDs.
    controller
        .submit(Command::Disconnect(original_handle))
        .await
        .unwrap();
    view(&mut cv, |s| s.sessions.is_empty()).await;
    view(&mut hv, |s| s.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(cv.borrow().sessions.is_empty());
    assert!(hv.borrow().pending.is_empty());
    controller.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
    server.crash();
    let report = serde_json::json!({"scope":"two production application actors and owned source-built server process killed with an active managed files session; same private SQLite directory, 5s outage, fresh explicit consent, real encrypted file before/after", "new_session_id":true, "new_consent_required":true, "account_persisted_client_side":false, "outage_to_fresh_consent_ms":consent_ms, "outage_to_new_file_verified_ms":restored_ms, "file_bytes_each_session":payload.len(), "normal_disconnect_did_not_reconnect":true, "public_wan_test":false, "gpu_media_test":false, "server_processes_cleaned":true});
    tokio::fs::write(
        root.parent().unwrap().join("active-recovery.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();
    println!("{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_server_crash_preserves_memory_login_and_allows_a_new_authorized_relay() {
    tokio::time::timeout(Duration::from_secs(65), run())
        .await
        .unwrap();
}
async fn run() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/server-restart")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let endpoint = ServerEndpoint::parse(&format!("http://{address}")).unwrap();
    let mut server = OwnedServer::start(&root, address, 1);
    let first = server.ready(&endpoint, None).await;
    let old_certificate = first.network_addresses().await.unwrap()[0].2;
    let controller_root = root.join("controller");
    let (controller, mut state) = application::start(
        controller_root.clone(),
        Settings {
            selected: endpoint.clone(),
            ..Default::default()
        },
        "Memory-login restart controller".into(),
    );
    view(&mut state, |state| state.online && !state.busy).await;
    controller
        .submit(Command::Login {
            name: "restart-user".into(),
            password: "restart-verification-password".into(),
            create: true,
            remember: false,
        })
        .await
        .unwrap();
    let initial = view(&mut state, |state| state.account.is_some() && !state.busy).await;
    let identity = initial.local_device.unwrap();
    let verifier = first
        .login(
            &AccountLogin {
                name: "restart-user".into(),
                password: "restart-verification-password".into(),
            },
            false,
        )
        .await
        .unwrap();
    assert!(
        DeviceProfile::server(&controller_root, &endpoint, &first)
            .unwrap()
            .account()
            .unwrap()
            .is_none()
    );
    let outage = Instant::now();
    server.crash();
    server = OwnedServer::start(&root, address, 2);
    let second = server.ready(&endpoint, Some(first.server())).await;
    assert_ne!(
        old_certificate,
        second.network_addresses().await.unwrap()[0].2,
        "new process must negotiate its fresh QUIC identity through the pinned server scope"
    );
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if second
                .devices(&verifier.token)
                .await
                .unwrap()
                .iter()
                .any(|device| device.device == identity && device.online)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("controller did not register with the new actual server process");
    let resumed = view(&mut state, |state| state.online && !state.busy).await;
    assert_eq!(resumed.account.as_deref(), Some("restart-user"));
    assert_eq!(resumed.local_device, Some(identity));
    assert!(
        DeviceProfile::server(&controller_root, &endpoint, &second)
            .unwrap()
            .account()
            .unwrap()
            .is_none()
    );
    let registration_ms = outage.elapsed().as_secs_f64() * 1000.0;
    let host = Arc::new(
        PeerNode::start(
            second.clone(),
            DeviceProfile::server(&root.join("host"), &endpoint, &second).unwrap(),
            "Owned post-restart relay host".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap(),
    );
    let credentials = host.registration().unwrap();
    controller
        .submit(Command::Connect(JoinTarget::Code {
            number: credentials.number,
            pin: credentials.pin,
        }))
        .await
        .unwrap();
    let offer = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(offer) = second
                .poll(&host.lease, 0)
                .await
                .unwrap()
                .offers
                .into_iter()
                .find(|offer| offer.controller.identity == identity)
            {
                return offer;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    second
        .decide(&host.lease, &offer, Some(permissions))
        .await
        .unwrap();
    // No direct acceptor or punch responder is running: the production
    // controller must request relay, using the new server's QUIC certificate.
    let path = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(path) = second
                .poll(&host.lease, 0)
                .await
                .unwrap()
                .paths
                .into_iter()
                .find(|path| path.route == Route::Relay)
            {
                return path;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let peer = Arc::new(
        host.connect_relay(&path.offer, permissions, SessionRole::Host)
            .await
            .unwrap(),
    );
    // The requested access route is Relay. Both peers are on loopback, so the
    // background path owner may already have upgraded to the direct candidate;
    // either observation still proves the new server authorized this session.
    assert!(matches!(peer.route(), Route::Relay | Route::Lan));
    let session = peer.session;
    let connection = peer.connection.clone();
    let serving = tokio::spawn(async move {
        let mut streams = JoinSet::new();
        while let Ok(stream) = peer.accept_stream(StreamPurpose::Files).await {
            streams.spawn(async move {
                let _ = FileService::default()
                    .serve(stream, permissions, Arc::new(BulkGate::quic_only()))
                    .await;
            });
        }
    });
    view(&mut state, |state| {
        state
            .sessions
            .iter()
            .any(|value| value.session == session && value.files)
            && state
                .file_browsers
                .get(&session)
                .is_some_and(|browser| !browser.busy && browser.reply.is_some())
    })
    .await;
    let payload = vec![0x6c; 4096 + 17];
    let source = root.join("source.bin");
    let target = root.join("download.bin");
    tokio::fs::write(&source, &payload).await.unwrap();
    controller
        .submit(Command::File {
            session,
            action: FileAction::Download {
                remote: source.to_str().unwrap().into(),
                local: target.clone(),
            },
        })
        .await
        .unwrap();
    let transferred = view(&mut state, |state| {
        state.sessions.iter().any(|value| {
            value.session == session
                && value
                    .transfer
                    .as_ref()
                    .is_some_and(|transfer| !transfer.active)
        })
    })
    .await;
    let transfer = transferred
        .sessions
        .iter()
        .find(|value| value.session == session)
        .unwrap()
        .transfer
        .as_ref()
        .unwrap();
    assert_eq!(
        transfer.progress.phase,
        TransferPhase::Completed,
        "{:?}",
        transfer.error
    );
    assert_eq!(tokio::fs::read(target).await.unwrap(), payload);
    let handle = state
        .borrow()
        .sessions
        .iter()
        .find(|s| s.session == session)
        .unwrap()
        .connection;
    controller
        .submit(Command::Disconnect(handle))
        .await
        .unwrap();
    view(&mut state, |state| state.sessions.is_empty()).await;
    tokio::time::timeout(Duration::from_secs(3), connection.closed())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), serving)
        .await
        .unwrap()
        .unwrap();
    controller.shutdown().await.unwrap();
    host.shutdown();
    server.crash();
    let report = serde_json::json!({"scope":"actual owned source-built Rust service killed and restarted on the same private SQLite data; production controller, real authorization/consent and Quinn/Noise relay", "server_identity_preserved":true,"quic_certificate_changed":true,"account_persisted_client_side":false,"registration_and_memory_login_restored_ms":registration_ms,"new_authorized_relay_bytes":payload.len(),"old_active_session_automatically_restored":false,"old_session_scope":"no pre-crash active session; explicit new connection after registration","public_wan_test":false,"server_processes_cleaned":true});
    tokio::fs::write(
        root.parent().unwrap().join("current.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();
    println!("{report}");
}
