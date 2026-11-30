//! The real UI actor receives, replaces, dismisses and rejects stale accepts.
//! No clipboard read/write is requested: only the interactive sequence is read.
#![cfg(windows)]
use foldvia_core::{
    ServerEndpoint, Settings,
    application::{self, Command, Snapshot},
    bulk::BulkGate,
    clipboard::{self, SendText},
    identity::DeviceProfile,
    peer::PeerNode,
    service::ServiceClient,
};
use foldvia_protocol::{Permissions, signaling::*};
use foldvia_server::{AppState, Store, router};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot, watch};
async fn view(
    rx: &mut watch::Receiver<Snapshot>,
    condition: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let s = rx.borrow_and_update().clone();
            if condition(&s) {
                return s;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("clipboard actor stalled: {}", rx.borrow().status))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_text_requires_current_user_confirmation_and_dies_with_scope() {
    let sequence = clipboard_win::seq_num();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let api = ServiceClient::connect(endpoint.clone(), None)
        .await
        .unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/clipboard-application")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    let (host, mut snapshots) = application::start(
        root.join("host"),
        Settings {
            selected: endpoint.clone(),
            ..Default::default()
        },
        "Clipboard receiver".into(),
    );
    let h = view(&mut snapshots, |s| s.online && !s.busy).await;
    let profile = DeviceProfile::server(&root.join("controller"), &endpoint, &api).unwrap();
    let node = PeerNode::start(
        api.clone(),
        profile,
        "Clipboard sender".into(),
        "[::]:0".parse().unwrap(),
    )
    .await
    .unwrap();
    let account = api
        .login(
            &AccountLogin {
                name: "clipboard-app".into(),
                password: "clipboard-app-fixture-password".into(),
            },
            true,
        )
        .await
        .unwrap();
    node.profile()
        .bind(&api, &node.lease, &node.descriptor, &account)
        .await
        .unwrap();
    // Exercise the real application's desktop admission before starting any
    // GPU work. An old files-only migration guard silently rejected this.
    let desktop = Permissions {
        control: true,
        files: true,
        clipboard: true,
        audio: false,
    };
    let desktop_offer = api
        .join(
            &JoinRequest {
                controller: node.lease.clone(),
                account_token: account.token.clone(),
                target: JoinTarget::Code {
                    number: h.number.clone(),
                    pin: h.pin.clone(),
                },
                permissions: desktop,
            },
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await
        .unwrap();
    let pending = view(&mut snapshots, |s| !s.pending.is_empty()).await;
    assert_eq!(pending.pending[0].permissions, desktop);
    host.submit(Command::Decide {
        session: desktop_offer.authorization.grant.session,
        allow: false,
    })
    .await
    .unwrap();
    view(&mut snapshots, |s| s.pending.is_empty()).await;
    // Unsupported permissions must still be rejected, rather than silently
    // accepting a session with an absent feature or reducing its permissions.
    let audio_offer = api
        .join(
            &JoinRequest {
                controller: node.lease.clone(),
                account_token: account.token.clone(),
                target: JoinTarget::Code {
                    number: h.number.clone(),
                    pin: h.pin.clone(),
                },
                permissions: Permissions {
                    audio: true,
                    ..Default::default()
                },
            },
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await
        .unwrap();
    let audio_credential = SessionCredential {
        session: audio_offer.authorization.grant.session,
        role: SessionRole::Controller,
        secret: audio_offer.relay_secret,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match api.admission(&audio_credential).await.unwrap() {
                Admission::Pending => tokio::time::sleep(Duration::from_millis(20)).await,
                Admission::Denied => break,
                other => panic!("unsupported audio admission: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(snapshots.borrow().pending.is_empty());
    let permissions = Permissions {
        clipboard: true,
        ..Default::default()
    };
    let offer = api
        .join(
            &JoinRequest {
                controller: node.lease.clone(),
                account_token: account.token,
                target: JoinTarget::Code {
                    number: h.number,
                    pin: h.pin,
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
    let pending = view(&mut snapshots, |s| !s.pending.is_empty()).await;
    assert_eq!(pending.pending[0].permissions, permissions);
    host.submit(Command::Decide {
        session: offer.authorization.grant.session,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut snapshots, |s| s.pending.is_empty()).await;
    let peer = Arc::new(
        node.connect_direct(&offer, permissions, &offer.host.direct[0])
            .await
            .unwrap(),
    );
    let stream = peer.open_stream(StreamPurpose::Clipboard).await.unwrap();
    let (send, requests) = mpsc::channel(1);
    let (incoming, _received) = mpsc::channel(1);
    let running = tokio::spawn(clipboard::run(
        peer.clone(),
        stream,
        requests,
        incoming,
        Arc::new(BulkGate::quic_only()),
    ));
    let id = peer.session;
    for index in 1..=3u64 {
        let text = format!("Fixture {index} 中文😀");
        let (done, ack) = oneshot::channel();
        send.send(SendText {
            text: zeroize::Zeroizing::new(text.clone()),
            completed: done,
        })
        .await
        .unwrap();
        ack.await.unwrap().unwrap();
        let current = view(&mut snapshots, |s| {
            s.sessions
                .iter()
                .any(|s| s.clipboard_id == index && s.clipboard_bytes == text.len())
        })
        .await;
        assert!(
            current.sessions[0].clipboard
                && !current.sessions[0].desktop
                && !current.sessions[0].files
        );
        assert_eq!(current.sessions[0].device, "Clipboard sender");
        let stale = if index == 1 { index } else { index - 1 };
        if index == 1 {
            host.submit(Command::ReceiveClipboard {
                session: id,
                id: index,
                accept: false,
            })
            .await
            .unwrap();
            view(&mut snapshots, |s| s.sessions[0].clipboard_bytes == 0).await;
        }
        host.submit(Command::ReceiveClipboard {
            session: id,
            id: stale,
            accept: true,
        })
        .await
        .unwrap();
        view(&mut snapshots, |s| s.status.contains("文本已更新")).await;
    }
    let current = snapshots.borrow().clone();
    let mut settings = current.settings;
    settings.lan_only = true;
    host.submit(Command::Save(settings)).await.unwrap();
    let closed = view(&mut snapshots, |s| {
        s.settings.lan_only && s.sessions.is_empty()
    })
    .await;
    assert!(closed.sessions.is_empty());
    tokio::time::timeout(Duration::from_secs(2), peer.connection.closed())
        .await
        .unwrap();
    running.await.unwrap().unwrap();
    host.shutdown().await.unwrap();
    node.shutdown();
    server.abort();
    assert_eq!(
        sequence,
        clipboard_win::seq_num(),
        "a remote transfer or stale confirmation changed local clipboard"
    );
}
