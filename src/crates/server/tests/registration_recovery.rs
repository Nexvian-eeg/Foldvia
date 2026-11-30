//! Real signed re-registration and application account lifetime. No production
//! registration/authentication hooks; middleware delays replies or fails the
//! optional device-list read without bypassing real login/bind verification.
use foldvia_core::{
    ServerEndpoint, Settings,
    application::{self, Command, Controller, Snapshot},
    identity::DeviceProfile,
    peer::PeerNode,
    service::{ServiceClient, ServiceError},
};
use foldvia_protocol::{DeviceId, signaling::*};
use foldvia_server::{AppState, Store, router};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, watch};

#[derive(Default)]
struct LogoutGate {
    hold: AtomicBool,
    hold_status: AtomicBool,
    unavailable_devices: AtomicBool,
    unavailable_status: AtomicBool,
    status_failure: Notify,
    device_failure: Notify,
    entered: Notify,
    release: Notify,
}
struct Fixture {
    root: PathBuf,
    endpoint: ServerEndpoint,
    api: ServiceClient,
    gate: Arc<LogoutGate>,
    server: tokio::task::JoinHandle<()>,
}
impl Fixture {
    async fn open() -> Self {
        let state = AppState::new(
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
        );
        let gate = Arc::new(LogoutGate::default());
        let delaying = gate.clone();
        let app = router(state).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let gate = delaying.clone();
                async move {
                    if request.uri().path() == "/remotelink/server/status"
                        && gate.unavailable_status.load(Ordering::Acquire)
                    {
                        gate.status_failure.notify_one();
                        return axum::response::Response::builder()
                            .status(503)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    if request.uri().path() == "/remotelink/v4/account/devices"
                        && gate.unavailable_devices.load(Ordering::Acquire)
                    {
                        gate.device_failure.notify_one();
                        return axum::response::Response::builder()
                            .status(503)
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    let hold = request.uri().path() == "/remotelink/v4/account/logout"
                        && gate.hold.load(Ordering::Acquire)
                        || request.uri().path() == "/remotelink/server/status"
                            && gate.hold_status.load(Ordering::Acquire);
                    let response = next.run(request).await;
                    if hold {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    response
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = ServiceClient::connect(endpoint.clone(), None)
            .await
            .unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/registration")
            .join(hex::encode(rand::random::<[u8; 8]>()));
        Self {
            root,
            endpoint,
            api,
            gate,
            server,
        }
    }
    fn start(&self, name: &str) -> (Controller, watch::Receiver<Snapshot>) {
        application::start(
            self.root.join(name),
            Settings {
                selected: self.endpoint.clone(),
                ..Default::default()
            },
            name.into(),
        )
    }
    fn profile(&self, name: &str) -> DeviceProfile {
        DeviceProfile::server(&self.root.join(name), &self.endpoint, &self.api).unwrap()
    }
    async fn replace_registration(&self, name: &str, expected: DeviceId) {
        // A second valid registration with the same real device key invalidates
        // the actor's lease. Its normal poll must detect 401 and register anew.
        let probe = PeerNode::start(
            self.api.clone(),
            self.profile(name),
            "Owned registration epoch probe".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(probe.descriptor.identity, expected);
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                match self.api.poll(&probe.lease, 0).await {
                    Err(ServiceError::Rejected(401)) => break,
                    Ok(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                    Err(error) => panic!("unexpected epoch probe failure: {error}"),
                }
            }
        })
        .await
        .expect("application did not replace its expired registration");
        probe.shutdown();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.gate.release.notify_waiters();
        self.server.abort();
    }
}
async fn view(
    state: &mut watch::Receiver<Snapshot>,
    predicate: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let value = state.borrow_and_update().clone();
            if predicate(&value) {
                return value;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("application state timed out: {}", state.borrow().status))
}
async fn login(
    controller: &Controller,
    state: &mut watch::Receiver<Snapshot>,
    remember: bool,
) -> Snapshot {
    view(state, |state| state.online && !state.busy).await;
    controller
        .submit(Command::Login {
            name: "registration-user".into(),
            password: "registration-verification-password".into(),
            create: true,
            remember,
        })
        .await
        .unwrap();
    view(state, |state| state.account.is_some() && !state.busy).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guest_assistance_retries_transient_registration_failure() {
    let f = Fixture::open().await;
    f.gate.unavailable_status.store(true, Ordering::Release);
    let (host, mut hv) = f.start("guest");
    tokio::time::timeout(Duration::from_secs(3), f.gate.status_failure.notified())
        .await
        .unwrap();
    view(&mut hv, |s| !s.online && !s.busy).await;
    f.gate.unavailable_status.store(false, Ordering::Release);
    let initial = view(&mut hv, |s| s.online && !s.busy).await;
    f.gate.unavailable_status.store(true, Ordering::Release);
    let probe = PeerNode::start(
        f.api.clone(),
        f.profile("guest"),
        "Owned replacement".into(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(22), f.gate.status_failure.notified())
        .await
        .unwrap();
    view(&mut hv, |s| !s.online && !s.busy).await;
    f.gate.unavailable_status.store(false, Ordering::Release);
    let restored = view(&mut hv, |s| s.online && !s.busy).await;
    assert_eq!(restored.local_device, initial.local_device);
    assert!(restored.account.is_none());
    assert!(matches!(
        f.api.poll(&probe.lease, 0).await,
        Err(ServiceError::Rejected(401))
    ));
    host.shutdown().await.unwrap();
    probe.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_intent_survives_either_registration_but_not_denial_or_cancel() {
    let f = Fixture::open().await;
    let (controller, mut cv) = f.start("controller");
    let initial = login(&controller, &mut cv, false).await;
    let settings = Settings {
        selected: f.endpoint.clone(),
        bound_without_confirmation: false,
        ..Default::default()
    };
    let (host, mut hv) = application::start(f.root.join("host"), settings, "Owned host".into());
    view(&mut hv, |s| s.online && !s.busy).await;
    host.submit(Command::Login {
        name: "registration-user".into(),
        password: "registration-verification-password".into(),
        create: false,
        remember: false,
    })
    .await
    .unwrap();
    let ready = view(&mut hv, |s| s.account.is_some() && !s.busy).await;
    let target = JoinTarget::Managed {
        device: ready.local_device.unwrap(),
    };
    controller
        .submit(Command::Connect(target.clone()))
        .await
        .unwrap();
    let original = view(&mut hv, |s| !s.pending.is_empty()).await.pending[0].session;
    host.submit(Command::Decide {
        session: original,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == original && v.files)
    })
    .await;
    f.replace_registration("controller", initial.local_device.unwrap())
        .await;
    let renewed = view(&mut hv, |s| s.pending.iter().any(|v| v.session != original))
        .await
        .pending[0]
        .session;
    assert_ne!(original, renewed);
    let waiting = cv.borrow().clone();
    assert_eq!(waiting.account.as_deref(), Some("registration-user"));
    assert!(waiting.sessions.iter().all(|s| !s.files && !s.clipboard));
    host.submit(Command::Decide {
        session: renewed,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == renewed && v.files)
    })
    .await;
    f.replace_registration("host", ready.local_device.unwrap())
        .await;
    let third = view(&mut hv, |s| s.pending.iter().any(|v| v.session != renewed))
        .await
        .pending[0]
        .session;
    assert_ne!(third, renewed);
    host.submit(Command::Decide {
        session: third,
        allow: false,
    })
    .await
    .unwrap();
    view(&mut cv, |s| s.sessions.is_empty() && !s.busy).await;
    // A real denial must remain terminal even if registration is refreshed.
    controller.submit(Command::Reconnect).await.unwrap();
    view(&mut cv, |s| s.online && !s.busy).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(hv.borrow().pending.is_empty());
    assert!(cv.borrow().sessions.is_empty());

    controller.submit(Command::Connect(target)).await.unwrap();
    let next = view(&mut hv, |s| !s.pending.is_empty()).await.pending[0].session;
    host.submit(Command::Decide {
        session: next,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == next && v.files)
    })
    .await;
    f.gate.hold_status.store(true, Ordering::Release);
    let handle = cv
        .borrow()
        .sessions
        .iter()
        .find(|s| s.session == next)
        .unwrap()
        .connection;
    controller.submit(Command::Reconnect).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), f.gate.entered.notified())
        .await
        .unwrap();
    controller
        .submit(Command::Disconnect(handle))
        .await
        .unwrap();
    view(&mut cv, |s| s.sessions.is_empty()).await;
    f.gate.hold_status.store(false, Ordering::Release);
    f.gate.release.notify_one();
    view(&mut cv, |s| s.online && !s.busy).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(cv.borrow().sessions.is_empty());
    assert!(
        hv.borrow().pending.is_empty(),
        "cancelled intent must not dial after startup"
    );
    controller.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unremembered_login_survives_signed_reregistration_but_revoked_token_does_not() {
    let f = Fixture::open().await;
    let (controller, mut state) = f.start("controller");
    let ready = login(&controller, &mut state, false).await;
    let identity = ready.local_device.unwrap();
    assert!(f.profile("controller").account().unwrap().is_none());
    f.replace_registration("controller", identity).await;
    let resumed = view(&mut state, |state| state.online && !state.busy).await;
    assert_eq!(
        resumed.account.as_deref(),
        Some("registration-user"),
        "remember=false forbids disk persistence, not current-process authentication"
    );
    assert_eq!(resumed.local_device, Some(identity));
    assert!(f.profile("controller").account().unwrap().is_none());
    let account = f
        .api
        .login(
            &AccountLogin {
                name: "registration-user".into(),
                password: "registration-verification-password".into(),
            },
            false,
        )
        .await
        .unwrap();
    let recovery: RecoveryCode = f
        .api
        .post(
            "account/recovery",
            &RecoveryRequest {
                token: account.token,
                password: "registration-verification-password".into(),
            },
        )
        .await
        .unwrap();
    f.api
        .post_empty(
            "account/reset",
            &PasswordReset {
                name: "registration-user".into(),
                code: recovery.code,
                password: "registration-new-verification-password".into(),
            },
        )
        .await
        .unwrap();
    f.replace_registration("controller", identity).await;
    let signed_out = view(&mut state, |state| state.online && !state.busy).await;
    assert!(
        signed_out.account.is_none(),
        "revoked memory token must not restore login"
    );
    assert!(f.profile("controller").account().unwrap().is_none());
    controller.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logout_is_local_before_network_reply_and_cannot_revive_during_reregistration() {
    let f = Fixture::open().await;
    let (controller, mut state) = f.start("controller");
    let ready = login(&controller, &mut state, true).await;
    let saved = f.profile("controller").account().unwrap().unwrap();
    let (host, mut host_state) = f.start("host");
    let ready_host = view(&mut host_state, |state| state.online && !state.busy).await;
    controller
        .submit(Command::Connect(JoinTarget::Code {
            number: ready_host.number,
            pin: ready_host.pin,
        }))
        .await
        .unwrap();
    let request = view(&mut host_state, |state| !state.pending.is_empty())
        .await
        .pending[0]
        .session;
    host.submit(Command::Decide {
        session: request,
        allow: true,
    })
    .await
    .unwrap();
    view(&mut state, |state| {
        state.sessions.iter().any(|session| !session.incoming)
    })
    .await;
    f.gate.hold.store(true, Ordering::Release);
    controller.submit(Command::Logout).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), f.gate.entered.notified())
        .await
        .unwrap();
    assert!(
        f.profile("controller").account().unwrap().is_none(),
        "local credential erasure must precede a potentially blocked HTTP logout"
    );
    let local = view(&mut state, |state| {
        state.account.is_none() && state.sessions.is_empty()
    })
    .await;
    assert!(
        local.busy,
        "remote revocation is deliberately still waiting"
    );
    view(&mut host_state, |state| state.sessions.is_empty()).await;
    f.replace_registration("controller", ready.local_device.unwrap())
        .await;
    let refreshed = view(&mut state, |state| state.online && !state.busy).await;
    assert!(refreshed.account.is_none() && refreshed.sessions.is_empty());
    f.gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match f.api.devices(&saved.token).await {
                Err(ServiceError::Rejected(401)) => break,
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("unexpected account check: {error}"),
            }
        }
    })
    .await
    .expect("held logout was not really executed by the server");
    assert!(state.borrow().account.is_none());
    controller.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logout_during_registration_cancels_restore_and_keeps_the_next_refresh_signed_out() {
    let f = Fixture::open().await;
    let (controller, mut state) = f.start("controller");
    login(&controller, &mut state, true).await;
    let saved = f.profile("controller").account().unwrap().unwrap();
    f.gate.hold_status.store(true, Ordering::Release);
    controller.submit(Command::Reconnect).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), f.gate.entered.notified())
        .await
        .unwrap();
    view(&mut state, |state| {
        !state.online && state.busy && state.account.is_some()
    })
    .await;
    controller.submit(Command::Logout).await.unwrap();
    let signed_out = view(&mut state, |state| state.account.is_none() && !state.busy).await;
    assert!(!signed_out.online);
    assert!(signed_out.status.contains("服务器令牌撤销未确认"));
    assert!(f.profile("controller").account().unwrap().is_none());
    f.gate.hold_status.store(false, Ordering::Release);
    f.gate.release.notify_one();
    controller.submit(Command::Reconnect).await.unwrap();
    let refreshed = view(&mut state, |state| state.online && !state.busy).await;
    assert!(refreshed.account.is_none());
    assert!(f.profile("controller").account().unwrap().is_none());
    // The account was explicitly signed out locally while no verified current
    // node existed. Its old remote token was not claimed to have been revoked.
    assert!(f.api.devices(&saved.token).await.is_ok());
    controller.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn device_list_outage_keeps_login_but_actual_token_revocation_signs_out() {
    let f = Fixture::open().await;
    let (controller, mut state) = f.start("controller");
    f.gate.unavailable_devices.store(true, Ordering::Release);
    let ready = login(&controller, &mut state, true).await;
    tokio::time::timeout(Duration::from_secs(3), f.gate.device_failure.notified())
        .await
        .unwrap();
    assert!(ready.account.is_some());
    assert!(ready.status.contains("设备列表更新失败"));
    let saved = f.profile("controller").account().unwrap().unwrap();
    f.gate.unavailable_devices.store(false, Ordering::Release);
    controller.submit(Command::RefreshDevices).await.unwrap();
    view(&mut state, |state| {
        !state.busy
            && state
                .devices
                .iter()
                .any(|device| Some(device.device) == ready.local_device && device.online)
    })
    .await;
    assert!(
        f.api.devices(&saved.token).await.is_ok(),
        "optional read failure must not revoke successful authentication"
    );
    let recovery: RecoveryCode = f
        .api
        .post(
            "account/recovery",
            &RecoveryRequest {
                token: saved.token,
                password: "registration-verification-password".into(),
            },
        )
        .await
        .unwrap();
    f.api
        .post_empty(
            "account/reset",
            &PasswordReset {
                name: "registration-user".into(),
                code: recovery.code,
                password: "new-device-list-verification-password".into(),
            },
        )
        .await
        .unwrap();
    controller.submit(Command::RefreshDevices).await.unwrap();
    let invalid = view(&mut state, |state| !state.busy && state.account.is_none()).await;
    assert!(invalid.status.contains("登录已失效"));
    assert!(invalid.devices.is_empty());
    assert!(f.profile("controller").account().unwrap().is_none());
    assert!(
        invalid.online,
        "guest assistance remains enabled after account expiry"
    );
    controller.shutdown().await.unwrap();
}
