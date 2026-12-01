use foldvia_core::{
    Settings,
    application::{self, Command, FileAction, Snapshot},
    files::TransferPhase,
};
use foldvia_protocol::signaling::JoinTarget;
use std::{path::Path, time::Duration};
use tokio::sync::watch;
async fn view(rx: &mut watch::Receiver<Snapshot>, test: impl Fn(&Snapshot) -> bool) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = rx.borrow_and_update().clone();
            if test(&s) {
                return s;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}", rx.borrow().status))
}

#[tokio::test]
async fn lan_reconnect_requires_fresh_pake_consent_and_stops_on_denial() {
    use foldvia_core::{identity::DeviceProfile, lan::LanNode};
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/lan-reconnect");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::tempdir_in(base).unwrap();
    let (consents, mut requests) = tokio::sync::mpsc::channel(4);
    let host = LanNode::start(
        DeviceProfile::lan(&root.path().join("host")).unwrap(),
        "Reconnecting LAN host".into(),
        "[::]:0".parse().unwrap(),
        foldvia_core::lan::DISCOVERY_PORT,
        false,
        consents,
    )
    .await
    .unwrap();
    let (controller, mut state) = application::start(
        root.path().join("controller"),
        Settings {
            lan_only: true,
            ..Default::default()
        },
        "Reconnecting LAN controller".into(),
    );
    let ready = view(&mut state, |state| state.online && !state.busy).await;
    let accepting = host.clone();
    let first = tokio::spawn(async move {
        accepting
            .authorize_incoming(accepting.incoming().await?)
            .await
    });
    let pin = host.credentials().borrow().pin.to_string();
    controller
        .submit(Command::Connect(JoinTarget::Code {
            number: host.number.clone(),
            pin,
        }))
        .await
        .unwrap();
    let request = tokio::time::timeout(Duration::from_secs(10), requests.recv())
        .await
        .unwrap()
        .unwrap();
    let previous = request.session;
    assert_eq!(Some(request.peer.identity), ready.local_device);
    request.decision.send(Some(request.permissions)).unwrap();
    let peer = first.await.unwrap().unwrap();
    view(&mut state, |state| {
        state
            .sessions
            .iter()
            .any(|session| session.session == previous && session.files)
    })
    .await;
    let accepting = host.clone();
    let restored = tokio::spawn(async move {
        accepting
            .authorize_incoming(accepting.incoming().await?)
            .await
    });
    peer.connection.close(
        foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
        b"owned test availability fault",
    );
    view(&mut state, |state| {
        state
            .sessions
            .iter()
            .any(|session| session.session == previous && session.media.contains("连接中断"))
    })
    .await;
    let request = tokio::time::timeout(Duration::from_secs(10), requests.recv())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "LAN reconnection consent missing; status={}, host_finished={}",
                state.borrow().status,
                restored.is_finished()
            )
        })
        .unwrap();
    assert_ne!(request.session, previous);
    assert_eq!(Some(request.peer.identity), ready.local_device);
    assert!(
        request.permissions.files && !request.permissions.control && !request.permissions.clipboard
    );
    let current = request.session;
    assert!(state.borrow().sessions.iter().all(|session| !session.files));
    request.decision.send(Some(request.permissions)).unwrap();
    let peer = restored.await.unwrap().unwrap();
    let ready = view(&mut state, |state| {
        state
            .sessions
            .iter()
            .any(|session| session.session == current && session.files)
    })
    .await;
    assert!(ready.account.is_none() && ready.devices.is_empty());
    peer.connection
        .close(2u32.into(), b"owned test authorization revocation");
    view(&mut state, |state| state.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(state.borrow().sessions.is_empty() && requests.try_recv().is_err());
    controller.shutdown().await.unwrap();
    host.shutdown();
}
#[tokio::test]
async fn accountless_actor_consent_files_and_mode_isolation() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/lan-application");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::tempdir_in(base).unwrap();
    let root = root.path().canonicalize().unwrap();
    let settings = Settings {
        lan_only: true,
        ..Settings::default()
    };
    let (host, mut hv) = application::start(
        root.join("host"),
        settings.clone(),
        "Independent host".into(),
    );
    let (controller, mut cv) = application::start(
        root.join("controller"),
        settings,
        "Independent controller".into(),
    );
    let h = view(&mut hv, |s| s.online && !s.busy).await;
    let c = view(&mut cv, |s| s.online && !s.busy).await;
    assert!(h.account.is_none() && c.account.is_none());
    assert!(h.devices.is_empty() && c.devices.is_empty());
    controller
        .submit(Command::Connect(JoinTarget::Code {
            number: h.number,
            pin: h.pin,
        }))
        .await
        .unwrap();
    let pending = view(&mut hv, |s| !s.pending.is_empty()).await;
    let id = pending.pending[0].session;
    assert!(cv.borrow().sessions.is_empty());
    host.submit(Command::Decide {
        session: id,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut hv, |s| s.sessions.iter().any(|s| s.session == id)).await;
    view(&mut cv, |s| s.sessions.iter().any(|s| s.session == id)).await;
    view(&mut cv, |s| {
        s.file_browsers
            .get(&id)
            .is_some_and(|b| !b.busy && b.reply.is_some())
    })
    .await;
    let payload = vec![0x72; 256 * 1024];
    let source = root.join("owned-source.bin");
    let target = root.join("owned-download.bin");
    std::fs::write(&source, &payload).unwrap();
    controller
        .submit(Command::File {
            session: id,
            action: FileAction::Download {
                remote: source.to_string_lossy().into_owned(),
                local: target.clone(),
            },
        })
        .await
        .unwrap();
    view(&mut cv, |s| {
        s.sessions.iter().any(|s| {
            s.transfer
                .as_ref()
                .is_some_and(|t| !t.active && t.progress.phase == TransferPhase::Completed)
        })
    })
    .await;
    assert_eq!(std::fs::read(target).unwrap(), payload);
    let mut blocked = hv.borrow().settings.clone();
    blocked.block_incoming = true;
    host.submit(Command::Save(blocked)).await.unwrap();
    view(&mut hv, |s| s.sessions.is_empty()).await;
    view(&mut cv, |s| s.sessions.is_empty()).await;
    controller.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}
