//! The UI's actual application controller, through real server and peer sockets.
use foldvia_core::{
    ServerEndpoint, Settings,
    application::{self, Command, Controller, FileAction, Snapshot, TransferId},
    files::TransferPhase,
};
use foldvia_protocol::{
    Permissions,
    files::{FileCommand, FileReply},
    signaling::JoinTarget,
};
use foldvia_server::{AppState, Store, router};
use std::{path::PathBuf, time::Duration};
use tokio::sync::watch;
async fn view(
    rx: &mut watch::Receiver<Snapshot>,
    predicate: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let state = rx.borrow_and_update().clone();
            if predicate(&state) {
                return state;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "application did not reach expected state: {}",
            rx.borrow().status
        )
    })
}
fn transferred(
    s: &Snapshot,
    id: foldvia_protocol::SessionId,
    number: u64,
    phase: TransferPhase,
) -> bool {
    s.sessions.iter().any(|v| {
        v.session == id
            && v.transfer
                .as_ref()
                .is_some_and(|t| t.id.0 == number && !t.active && t.progress.phase == phase)
    }) && s.file_browsers.get(&id).is_some_and(|b| !b.busy)
}
async fn send(c: &Controller, command: Command) {
    c.submit(command).await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_offer_is_reconciled_without_treating_poll_page_absence_as_cancellation() {
    use foldvia_core::{identity::DeviceProfile, peer::PeerNode, service::ServiceClient};
    use foldvia_protocol::signaling::*;
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let root = std::env::temp_dir().join(format!(
        "foldvia-consent-{}",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    let (host, mut state) = application::start(
        root.join("host"),
        Settings {
            selected: endpoint.clone(),
            ..Default::default()
        },
        "Host".into(),
    );
    let ready = view(&mut state, |s| s.online && !s.busy).await;
    let api = ServiceClient::connect(endpoint.clone(), None)
        .await
        .unwrap();
    let client = PeerNode::start(
        api.clone(),
        DeviceProfile::server(&root.join("client"), &endpoint, &api).unwrap(),
        "Client".into(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .await
    .unwrap();
    let account = api
        .login(
            &AccountLogin {
                name: "consent-reconciliation".into(),
                password: "isolated-consent-reconciliation-password".into(),
            },
            true,
        )
        .await
        .unwrap();
    client
        .profile()
        .bind(&api, &client.lease, &client.descriptor, &account)
        .await
        .unwrap();
    for _ in 0..2 {
        let offer = api
            .join(
                &JoinRequest {
                    controller: client.lease.clone(),
                    account_token: account.token.clone(),
                    target: JoinTarget::Code {
                        number: ready.number.clone(),
                        pin: ready.pin.clone(),
                    },
                    permissions: Permissions {
                        files: true,
                        ..Default::default()
                    },
                },
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await
            .unwrap();
        let id = offer.authorization.grant.session;
        view(&mut state, |s| s.pending.iter().any(|p| p.session == id)).await;
        api.post_empty(
            "session/finish",
            &SessionCredential {
                session: id,
                role: SessionRole::Controller,
                secret: offer.relay_secret,
            },
        )
        .await
        .unwrap();
        view(&mut state, |s| s.pending.is_empty()).await;
        assert!(state.borrow().online);
    }
    host.shutdown().await.unwrap();
    drop(client);
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ui_controller_hosts_confirms_transfers_revokes_and_isolates_lan() {
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/application")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    let settings = Settings {
        selected: endpoint.clone(),
        ..Default::default()
    };
    let (host, mut hv) = application::start(root.join("host"), settings.clone(), "Host".into());
    let (controller, mut cv) = application::start(
        root.join("controller"),
        settings.clone(),
        "Controller".into(),
    );
    let h = view(&mut hv, |s| s.online && !s.busy).await;
    view(&mut cv, |s| s.online && !s.busy).await;
    send(
        &controller,
        Command::Login {
            name: "engine-user".into(),
            password: "actual-engine-secret".into(),
            create: true,
            remember: false,
        },
    )
    .await;
    let c = view(&mut cv, |s| s.account.is_some() && !s.busy).await;
    assert_eq!(c.devices.len(), 1);
    send(
        &controller,
        Command::Connect(JoinTarget::Code {
            number: h.number,
            pin: h.pin,
        }),
    )
    .await;
    let pending = view(&mut hv, |s| !s.pending.is_empty()).await;
    assert!(!pending.pending[0].permissions.control);
    send(
        &host,
        Command::Decide {
            session: pending.pending[0].session,
            allow: true,
        },
    )
    .await;
    let c = view(&mut cv, |s| !s.sessions.is_empty()).await;
    view(&mut hv, |s| !s.sessions.is_empty()).await;
    let id = c.sessions[0].session;
    let c = view(&mut cv, |s| {
        s.file_browsers.get(&id).is_some_and(|b| b.reply.is_some())
    })
    .await;
    assert!(
        matches!(c.file_browsers[&id].reply.as_deref(),Some(FileReply::Roots{paths})if !paths.is_empty())
    );
    let (second, mut sv) = application::start(
        root.join("second-host"),
        settings.clone(),
        "Second host".into(),
    );
    let ready = view(&mut sv, |s| s.online && !s.busy).await;
    let requested_connection = foldvia_core::application::ConnectionId::new();
    send(
        &controller,
        Command::ConnectFileCode {
            number: ready.number,
            pin: ready.pin,
            connection: requested_connection,
        },
    )
    .await;
    let pending = view(&mut sv, |s| !s.pending.is_empty()).await;
    send(
        &second,
        Command::Decide {
            session: pending.pending[0].session,
            allow: true,
        },
    )
    .await;
    let connected = view(&mut cv, |s| s.sessions.len() == 2 && !s.busy).await;
    let second_view = connected
        .sessions
        .iter()
        .find(|s| s.connection == requested_connection)
        .unwrap();
    assert_eq!(second_view.device_id, ready.local_device.unwrap());
    assert_ne!(second_view.session, id);
    let other = second_view.session;
    view(&mut cv, |s| {
        s.file_browsers.len() == 2 && s.file_browsers.values().all(|b| b.reply.is_some())
    })
    .await;
    let root = root.canonicalize().unwrap();
    let a = root.join("files-a");
    let b = root.join("files-b");
    tokio::fs::create_dir_all(&a).await.unwrap();
    tokio::fs::create_dir_all(&b).await.unwrap();
    tokio::fs::write(a.join("only-a.txt"), b"a").await.unwrap();
    tokio::fs::write(b.join("only-b.txt"), b"b").await.unwrap();
    for (session, path) in [(id, &a), (other, &b)] {
        send(
            &controller,
            Command::File {
                session,
                action: FileAction::Metadata(FileCommand::List {
                    path: path.to_str().unwrap().into(),
                    cursor: None,
                }),
            },
        )
        .await;
    }
    let listings=view(&mut cv,|s|[(id,"only-a.txt"),(other,"only-b.txt")].iter().all(|(id,name)|matches!(s.file_browsers.get(id).and_then(|b|b.reply.as_deref()),Some(FileReply::Directory{entries,..}) if entries.iter().any(|e|e.name==*name)))).await;
    assert_eq!(listings.file_browsers.len(), 2);
    let source = root.join("payload.bin");
    let target = a.join("uploaded.bin");
    let copied = root.join("downloaded.bin");
    let payload = vec![0x6a; 512 * 1024 + 3];
    tokio::fs::write(&source, &payload).await.unwrap();
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Upload {
                local: source.clone(),
                remote: target.to_str().unwrap().into(),
            },
        },
    )
    .await;
    view(&mut cv, |s| transferred(s, id, 1, TransferPhase::Completed)).await;
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Upload {
                local: source.clone(),
                remote: target.to_str().unwrap().into(),
            },
        },
    )
    .await;
    let failed = view(&mut cv, |s| transferred(s, id, 2, TransferPhase::Failed)).await;
    assert_eq!(failed.sessions.len(), 2);
    assert_eq!(tokio::fs::read(&target).await.unwrap(), payload);
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Download {
                remote: target.to_str().unwrap().into(),
                local: root.join("missing-directory").join("file.bin"),
            },
        },
    )
    .await;
    let failed = view(&mut cv, |s| transferred(s, id, 3, TransferPhase::Failed)).await;
    assert_eq!(failed.sessions.len(), 2);
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Download {
                remote: target.to_str().unwrap().into(),
                local: copied.clone(),
            },
        },
    )
    .await;
    view(&mut cv, |s| transferred(s, id, 4, TransferPhase::Completed)).await;
    assert_eq!(tokio::fs::read(&copied).await.unwrap(), payload);
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Metadata(FileCommand::List {
                path: root.join("missing-directory").to_str().unwrap().into(),
                cursor: None,
            }),
        },
    )
    .await;
    let failed = view(&mut cv, |s| {
        s.file_browsers.get(&id).is_some_and(|b| b.reply.is_none())
    })
    .await;
    assert!(
        matches!(failed.file_browsers[&other].reply.as_deref(),Some(FileReply::Directory{entries,..}) if entries.iter().any(|e|e.name=="only-b.txt"))
    );
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Metadata(FileCommand::List {
                path: a.to_str().unwrap().into(),
                cursor: None,
            }),
        },
    )
    .await;
    view(&mut cv,|s|matches!(s.file_browsers.get(&id).and_then(|b|b.reply.as_deref()),Some(FileReply::Directory{entries,..}) if entries.iter().any(|e|e.name=="uploaded.bin"))).await;
    // The core snapshot, rather than the UI, owns all loaded pages.
    for n in 0..25 {
        tokio::fs::write(a.join(format!("page-{n:02}.txt")), [])
            .await
            .unwrap();
    }
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Metadata(FileCommand::List {
                path: a.to_str().unwrap().into(),
                cursor: None,
            }),
        },
    )
    .await;
    let mut listing=view(&mut cv,|s|!s.file_browsers[&id].busy && matches!(s.file_browsers[&id].reply.as_deref(),Some(FileReply::Directory {entries,cursor:Some(_),..}) if entries.len()==8)).await;
    loop {
        let Some(FileReply::Directory {
            path,
            cursor,
            entries,
        }) = listing.file_browsers[&id].reply.as_deref()
        else {
            panic!("missing directory");
        };
        let Some(cursor) = cursor.clone() else {
            assert_eq!(entries.len(), 27);
            assert_eq!(
                entries
                    .iter()
                    .map(|e| &e.name)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                27
            );
            break;
        };
        let revision = listing.file_browsers[&id].revision;
        send(
            &controller,
            Command::File {
                session: id,
                action: FileAction::Metadata(FileCommand::List {
                    path: path.clone(),
                    cursor: Some(cursor),
                }),
            },
        )
        .await;
        listing = view(&mut cv, |s| {
            !s.file_browsers[&id].busy && s.file_browsers[&id].revision > revision
        })
        .await;
    }
    let mutations = root.join("mutations");
    tokio::fs::create_dir(&mutations).await.unwrap();
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Metadata(FileCommand::List {
                path: mutations.to_str().unwrap().into(),
                cursor: None,
            }),
        },
    )
    .await;
    view(&mut cv,|s|!s.file_browsers[&id].busy && matches!(s.file_browsers[&id].reply.as_deref(),Some(FileReply::Directory {path,entries,..}) if path==mutations.to_str().unwrap() && entries.is_empty())).await;
    for (command, expected) in [
        (
            FileCommand::CreateDirectory {
                path: mutations.to_str().unwrap().into(),
                name: "created".into(),
            },
            Some("created"),
        ),
        (
            FileCommand::Rename {
                path: mutations.join("created").to_str().unwrap().into(),
                name: "renamed".into(),
            },
            Some("renamed"),
        ),
        (
            FileCommand::Delete {
                path: mutations.join("renamed").to_str().unwrap().into(),
                recursive: false,
            },
            None,
        ),
    ] {
        let revision = cv.borrow().file_browsers[&id].revision;
        send(
            &controller,
            Command::File {
                session: id,
                action: FileAction::Metadata(command),
            },
        )
        .await;
        view(&mut cv,|s|!s.file_browsers[&id].busy && s.file_browsers[&id].revision>revision && matches!(s.file_browsers[&id].reply.as_deref(),Some(FileReply::Directory {entries,..}) if expected.map_or(entries.is_empty(),|name|entries.len()==1 && entries[0].name==name))).await;
    }
    // Cancel before file authentication finishes. The established connection
    // must survive, and an old transfer ID must not target a later operation.
    let cancelled = mutations.join("cancelled.bin");
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Upload {
                local: source.clone(),
                remote: cancelled.to_str().unwrap().into(),
            },
        },
    )
    .await;
    send(
        &controller,
        Command::CancelTransfer {
            session: id,
            transfer: TransferId(4),
        },
    )
    .await;
    send(
        &controller,
        Command::CancelTransfer {
            session: id,
            transfer: TransferId(5),
        },
    )
    .await;
    let done = view(&mut cv, |s| transferred(s, id, 5, TransferPhase::Cancelled)).await;
    assert_eq!(done.sessions.len(), 2);
    assert!(!cancelled.exists());
    send(
        &controller,
        Command::File {
            session: id,
            action: FileAction::Upload {
                local: source.clone(),
                remote: cancelled.to_str().unwrap().into(),
            },
        },
    )
    .await;
    send(
        &controller,
        Command::CancelTransfer {
            session: id,
            transfer: TransferId(5),
        },
    )
    .await;
    view(&mut cv, |s| transferred(s, id, 6, TransferPhase::Completed)).await;
    assert_eq!(tokio::fs::read(cancelled).await.unwrap(), payload);
    println!(
        "two isolated application file browsers; automatic roots, upload collision, unwritable download and recovery preserved both connections"
    );
    send(
        &host,
        Command::Save(Settings {
            block_incoming: true,
            ..settings.clone()
        }),
    )
    .await;
    view(&mut hv, |s| {
        s.sessions.is_empty() && s.settings.block_incoming
    })
    .await;
    view(&mut cv, |s| {
        s.sessions.len() == 1 && s.sessions[0].session == other
    })
    .await;
    second.shutdown().await.unwrap();
    assert!(!sv.borrow().online);
    assert!(sv.borrow().sessions.is_empty());
    assert!(matches!(
        second.send(Command::RefreshDevices),
        Err(foldvia_core::application::CommandError::Closed)
    ));
    let closed = view(&mut cv, |s| s.sessions.is_empty()).await;
    assert!(closed.file_browsers.is_empty());
    send(&host, Command::Save(settings.clone())).await;
    view(&mut hv, |s| {
        !s.settings.block_incoming && s.incoming_policy_synced
    })
    .await;
    send(
        &host,
        Command::Login {
            name: "engine-user".into(),
            password: "actual-engine-secret".into(),
            create: false,
            remember: false,
        },
    )
    .await;
    let h = view(&mut hv, |s| s.account.is_some() && !s.busy).await;
    send(
        &host,
        Command::GenerateRecovery {
            password: "actual-engine-secret".into(),
        },
    )
    .await;
    view(&mut hv, |s| s.recovery_available && !s.busy).await;
    send(&host, Command::ClearRecovery).await;
    view(&mut hv, |s| !s.recovery_available).await;
    send(
        &controller,
        Command::Connect(JoinTarget::Managed {
            device: h.local_device.unwrap(),
        }),
    )
    .await;
    let awaiting_files = view(&mut hv, |s| !s.pending.is_empty()).await;
    let request = &awaiting_files.pending[0];
    assert!(request.permissions.files && !request.permissions.control);
    assert!(
        cv.borrow().sessions.is_empty(),
        "file-only requests need host consent"
    );
    send(
        &host,
        Command::DecidePermissions {
            session: request.session,
            permissions: Permissions {
                files: true,
                ..Permissions::default()
            },
        },
    )
    .await;
    view(&mut cv, |s| !s.sessions.is_empty()).await;
    let h = view(&mut hv, |s| !s.sessions.is_empty()).await;
    assert!(
        h.pending.is_empty(),
        "approved file connection should leave the pending queue"
    );
    let ready = view(&mut cv, |s| {
        s.file_browsers
            .values()
            .any(|b| !b.busy && b.reply.is_some())
    })
    .await;
    let reused = ready.sessions[0].session;
    let revision = ready.file_browsers[&reused].revision;
    send(
        &controller,
        Command::Connect(JoinTarget::Managed {
            device: h.local_device.unwrap(),
        }),
    )
    .await;
    let c = view(&mut cv, |s| {
        s.file_browsers
            .get(&reused)
            .is_some_and(|b| !b.busy && b.revision > revision)
    })
    .await;
    assert_eq!(
        c.sessions.len(),
        1,
        "opening files must reuse approved rights, not create another grant/connection"
    );
    assert_eq!(c.sessions[0].session, reused);
    assert_eq!(c.sessions[0].device_id, h.local_device.unwrap());
    assert!(hv.borrow().pending.is_empty());
    send(
        &host,
        Command::Save(Settings {
            block_incoming: true,
            ..settings.clone()
        }),
    )
    .await;
    view(&mut hv, |s| {
        s.sessions.is_empty() && s.settings.block_incoming
    })
    .await;
    let c = view(&mut cv, |s| s.sessions.is_empty() && !s.busy).await;
    // Blocking inbound connections must leave this device able to control peers.
    send(
        &host,
        Command::Connect(JoinTarget::Managed {
            device: c.local_device.unwrap(),
        }),
    )
    .await;
    let inbound = view(&mut cv, |s| !s.pending.is_empty()).await;
    send(
        &controller,
        Command::Decide {
            session: inbound.pending[0].session,
            allow: true,
        },
    )
    .await;
    view(&mut hv, |s| s.sessions.iter().any(|s| !s.incoming)).await;
    view(&mut cv, |s| s.sessions.iter().any(|s| s.incoming)).await;
    send(&host, Command::Logout).await;
    view(&mut hv, |s| {
        s.account.is_none() && s.sessions.is_empty() && !s.busy
    })
    .await;
    view(&mut cv, |s| s.sessions.is_empty()).await;
    send(
        &controller,
        Command::Save(Settings {
            lan_only: true,
            ..settings
        }),
    )
    .await;
    let c = view(&mut cv, |s| s.settings.lan_only && !s.busy).await;
    assert!(c.online);
    assert_eq!(c.number.len(), 9);
    assert_eq!(c.pin.len(), 6);
    assert!(c.sessions.is_empty());
    assert!(c.account.is_none());
    assert!(c.devices.is_empty());
    assert_eq!(c.settings.selected, endpoint);
    host.shutdown().await.unwrap();
    controller.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_inbound_policy_changes_are_serial_and_latest_wins() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    #[derive(Default)]
    struct Requests {
        armed: AtomicBool,
        active: AtomicUsize,
        overlap: AtomicBool,
        order: Mutex<Vec<bool>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    let requests = Arc::new(Requests::default());
    let observed = requests.clone();
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let app = router(state).layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let observed = observed.clone();
            async move {
                if !request.uri().path().ends_with("/device/configure")
                    || !observed.armed.load(Ordering::Acquire)
                {
                    return next.run(request).await;
                }
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 4096).await.unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let allow = value["allow_incoming"].as_bool().unwrap();
                if observed.active.fetch_add(1, Ordering::AcqRel) > 0 {
                    observed.overlap.store(true, Ordering::Release);
                }
                if !allow {
                    observed.started.notify_one();
                    observed.release.notified().await;
                }
                let response = next
                    .run(axum::extract::Request::from_parts(
                        parts,
                        axum::body::Body::from(bytes),
                    ))
                    .await;
                assert!(response.status().is_success());
                observed.order.lock().unwrap().push(allow);
                observed.active.fetch_sub(1, Ordering::AcqRel);
                response
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = Settings {
        selected: ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap()))
            .unwrap(),
        ..Default::default()
    };
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/application")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    let (host, mut state) =
        application::start(root, settings.clone(), "Policy ordering host".into());
    view(&mut state, |s| {
        s.online && !s.busy && s.incoming_policy_synced
    })
    .await;
    requests.armed.store(true, Ordering::Release);
    send(
        &host,
        Command::Save(Settings {
            block_incoming: true,
            ..settings.clone()
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), requests.started.notified())
        .await
        .unwrap();
    send(&host, Command::Save(settings)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    requests.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if requests.order.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !requests.overlap.load(Ordering::Acquire),
        "configuration requests must not race"
    );
    assert_eq!(*requests.order.lock().unwrap(), vec![false, true]);
    host.shutdown().await.unwrap();
    server.abort();
}
