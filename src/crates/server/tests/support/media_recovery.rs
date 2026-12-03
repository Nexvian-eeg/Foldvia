//! Interactive acceptance against the actual controller actor. The owned host
//! driver explicitly consents to each new grant and runs the production WGC
//! runtime; only the test NAT is allowed to discard packets.
use super::*;
use foldvia_core::{
    Settings,
    application::{self, Command, FileAction, Snapshot},
    files::TransferPhase,
};
use foldvia_protocol::{Route, SessionId};
use std::sync::atomic::Ordering;
use tokio::sync::watch;
use tracing_subscriber::{Layer, layer::SubscriberExt};
#[path = "wan.rs"]
mod wan;

#[derive(Clone, Copy, Default, serde::Serialize)]
struct FrameCounts {
    generation: u64,
    presented: u64,
    decoder_resets: u64,
    udp_overruns: u64,
    receive_capacity_drops: u64,
}
#[derive(Default)]
struct StatusFields {
    session: String,
    host: bool,
    counts: FrameCounts,
}
impl tracing::field::Visit for StatusFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "session" {
            self.session = format!("{value:?}");
        }
    }
    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if field.name() == "host" {
            self.host = value;
        }
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "generation" => self.counts.generation = value,
            "presented" => self.counts.presented = value,
            "decoder_resets" => self.counts.decoder_resets = value,
            "udp_overruns" => self.counts.udp_overruns = value,
            "receive_capacity_drops" => self.counts.receive_capacity_drops = value,
            _ => {}
        }
    }
}
#[derive(Clone, Default)]
struct Rendered(Arc<std::sync::Mutex<std::collections::HashMap<String, FrameCounts>>>);
impl<S: tracing::Subscriber> Layer<S> for Rendered {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "foldvia::video" {
            return;
        }
        let mut fields = StatusFields::default();
        event.record(&mut fields);
        if !fields.host {
            self.0.lock().unwrap().insert(fields.session, fields.counts);
        }
    }
}
impl Rendered {
    fn latest(&self, id: SessionId) -> FrameCounts {
        self.0
            .lock()
            .unwrap()
            .get(&format!("{id:?}"))
            .copied()
            .unwrap_or_default()
    }
    async fn ready(&self, id: SessionId) -> FrameCounts {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let counts = self.latest(id);
                if counts.presented >= 20 {
                    return counts;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("new viewer did not present 20 actual decoded GPU frames")
    }
}

async fn view(
    state: &mut watch::Receiver<Snapshot>,
    condition: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let current = state.borrow_and_update().clone();
            if condition(&current) {
                return current;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("controller state timed out: {}", state.borrow().status))
}

async fn consent_and_connect(
    host: &Arc<PeerNode>,
    expected: foldvia_protocol::DeviceId,
    previous: Option<SessionId>,
    state: &watch::Receiver<Snapshot>,
) -> foldvia_core::peer::ConnectedPeer {
    let offer = pending_offer(host, expected, previous).await;
    let id = offer.authorization.grant.session;
    assert_ne!(Some(id), previous);
    assert!(matches!(
        host.api().host_admission(&host.lease, id).await.unwrap(),
        Admission::Pending
    ));
    if let Some(old) = previous {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(state.borrow().sessions.iter().any(|session| {
            session.session == old
                && !session.files
                && !session.clipboard
                && !session.clipboard_sending
                && session.clipboard_bytes == 0
                && session.transfer.is_none()
        }));
        assert!(
            state
                .borrow()
                .sessions
                .iter()
                .all(|session| session.session != id)
        );
    }
    let approved = Permissions {
        control: true,
        files: true,
        ..Default::default()
    };
    assert_eq!(
        offer.authorization.grant.permissions,
        Permissions {
            audio: previous.is_none(),
            ..approved
        }
    );
    host.api()
        .decide(&host.lease, &offer, Some(approved))
        .await
        .unwrap();
    connect_approved(host, &offer, approved).await
}

async fn pending_offer(
    host: &Arc<PeerNode>,
    expected: foldvia_protocol::DeviceId,
    previous: Option<SessionId>,
) -> SessionOffer {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let pending = host.api().poll(&host.lease, 0).await.unwrap();
            if let Some(offer) = pending.offers.into_iter().find(|offer| {
                offer.controller.identity == expected
                    && Some(offer.authorization.grant.session) != previous
            }) {
                break offer;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("controller did not request fresh authorization")
}

async fn connect_approved(
    host: &Arc<PeerNode>,
    offer: &SessionOffer,
    approved: Permissions,
) -> foldvia_core::peer::ConnectedPeer {
    let id = offer.authorization.grant.session;
    let mut punching = JoinSet::new();
    let mut attempted = false;
    let peer = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let pending = host.api().poll(&host.lease, 0).await.unwrap();
            for path in pending
                .paths
                .into_iter()
                .filter(|path| path.offer.authorization.grant.session == id)
            {
                match path.route {
                    Route::Peer if !attempted => {
                        attempted = true;
                        if let Some(controller) = path.plan.controller {
                            let host = host.clone();
                            punching.spawn(async move {
                                let _ = host.punch(&path.offer, &controller).await;
                            });
                        }
                    }
                    Route::Relay => {
                        return host
                            .connect_relay(&path.offer, approved, SessionRole::Host)
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("automatic route did not reach the selected-server relay");
    assert_eq!(peer.session, id);
    assert_eq!(peer.route(), Route::Relay);
    peer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires unlocked Windows desktop and hardware H.264; media faults and registration recovery"]
async fn wgc_media_only_faults_reauthorize_and_restore_the_actual_controller() {
    tokio::time::timeout(Duration::from_secs(100), run(false))
        .await
        .unwrap();
}

async fn run(audio: bool) {
    static RENDERED: std::sync::OnceLock<Rendered> = std::sync::OnceLock::new();
    let rendered = RENDERED
        .get_or_init(|| {
            let rendered = Rendered::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry().with(rendered.clone()).with(
                    tracing_subscriber::filter::filter_fn(|m| m.target() == "foldvia::video"),
                ),
            )
            .unwrap();
            rendered
        })
        .clone();
    let source = fixture::SourceWindow::open();
    let mut server = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let _network = foldvia_server::network::NetworkServer::start(
        &mut server,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let app = router(server);
    let status: ServerStatus = {
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post("/remotelink/server/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    };
    let wan = wan::Wan::new(
        &status.network.unwrap(),
        wan::Conditions {
            bytes_per_second: None,
            impaired: false,
        },
        true,
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let mut services = JoinSet::new();
    let app = wan.wrap(app);
    services.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let api = ServiceClient::connect(endpoint.clone(), None)
        .await
        .unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/media-recovery")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    let host = Arc::new(
        PeerNode::start(
            api.clone(),
            DeviceProfile::server(&root.join("host"), &endpoint, &api).unwrap(),
            "Owned WGC recovery host".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap(),
    );
    *wan.projected_host.lock().unwrap() = Some(Arc::new(
        DeviceProfile::server(&root.join("host"), &endpoint, &api).unwrap(),
    ));
    let root = root.canonicalize().unwrap();
    let payload = vec![0x6d; 4099];
    let remote = root.join("reliable-proof.bin");
    tokio::fs::write(&remote, &payload).await.unwrap();
    let (controller, mut state) = application::start(
        root.join("controller"),
        Settings {
            selected: endpoint,
            ..Default::default()
        },
        "Owned WGC recovery controller".into(),
    );
    view(&mut state, |state| state.online && !state.busy).await;
    controller
        .submit(Command::Login {
            name: "media-recovery".into(),
            password: "media-recovery-verification-password".into(),
            create: true,
            remember: false,
        })
        .await
        .unwrap();
    let identity = view(&mut state, |state| state.account.is_some() && !state.busy)
        .await
        .local_device
        .unwrap();
    let registration = host.registration().unwrap();
    controller
        .submit(Command::View(JoinTarget::Code {
            number: registration.number,
            pin: registration.pin,
        }))
        .await
        .unwrap();
    if audio {
        audio_upgrade(
            &host,
            identity,
            &controller,
            &mut state,
            &source,
            &rendered,
            &mut services,
        )
        .await;
        controller.shutdown().await.unwrap();
        host.shutdown();
        services.shutdown().await;
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let mut previous = None;
    let mut previous_outage: Option<Instant> = None;
    let mut reports = Vec::new();
    let input_service = video::Services::default();
    let qos = Arc::new(foldvia_media::qos::Qos::new(30));
    enum Fault {
        Media(u8),
        Registration,
        Stop,
    }
    for (cycle, fault) in [
        Fault::Media(
            (1 << foldvia_transport::udp::Purpose::Media as u8)
                | (1 << foldvia_transport::udp::Purpose::Fec as u8),
        ),
        Fault::Media(1 << foldvia_transport::udp::Purpose::Feedback as u8),
        Fault::Registration,
        Fault::Stop,
    ]
    .into_iter()
    .enumerate()
    {
        let connected_at = Instant::now();
        let mut peer = consent_and_connect(&host, identity, previous, &state).await;
        let id = peer.session;
        let control = peer.take_control().unwrap();
        let inbox = peer.take_media_receiver().unwrap();
        let peer = Arc::new(peer);
        let gate = Arc::new(BulkGate::shared(qos.clone()).unwrap());
        let serving_peer = peer.clone();
        let serving_gate = gate.clone();
        services.spawn(async move {
            let mut streams = JoinSet::new();
            while let Ok(stream) = serving_peer.accept_stream(StreamPurpose::Files).await {
                let gate = serving_gate.clone();
                let permissions = serving_peer.permissions();
                streams.spawn(async move {
                    let _ = FileService::default()
                        .serve(stream, permissions, gate)
                        .await;
                });
                while let Some(result) = streams.try_join_next() {
                    result.unwrap();
                }
            }
        });
        let (status, mut updates) = mpsc::channel(64);
        let mut video = tokio::spawn(video::run(
            peer.clone(),
            control,
            inbox,
            video::Options {
                source: Source::Window(WindowId::from_raw(source.raw).unwrap()),
                ..Default::default()
            },
            gate,
            status,
            video::Runtime {
                updates: None,
                services: input_service.clone(),
                commands: None,
                notices: None,
            },
        ));
        let first = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let status = tokio::select! {
                    status = updates.recv() => status.unwrap(),
                    result = &mut video => panic!("host video ended before ready: {result:?}"),
                };
                if status.scheduled_frames >= 20 {
                    break status;
                }
            }
        })
        .await
        .unwrap();
        view(&mut state, |state| {
            state.sessions.iter().any(|session| {
                session.session == id && session.desktop && session.media.contains('×')
            })
        })
        .await;
        let frames = rendered.ready(id).await;
        assert_eq!(frames.decoder_resets, 0);
        assert_eq!(frames.udp_overruns, 0);
        // The controller actor owns the native viewer. This test borrows its
        // HWND for one real click; it must not close it when the borrow ends.
        let viewport = std::mem::ManuallyDrop::new(fixture::Viewer::find());
        viewport.resize();
        source.expose();
        let clicks = source.input.clicks.load(Ordering::Acquire);
        viewport.click((first.width, first.height), (0.5, 0.5));
        tokio::time::timeout(Duration::from_secs(3), async {
            while source.input.clicks.load(Ordering::Acquire) == clicks {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("recovered desktop did not deliver a reliable click");
        let to_usable_ms = connected_at.elapsed().as_secs_f64() * 1000.0;
        let restored_after_fault_ms =
            previous_outage.map(|outage| outage.elapsed().as_secs_f64() * 1000.0);
        if matches!(fault, Fault::Stop) {
            source.animated.store(false, Ordering::Release);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(6)) => {},
                result = &mut video => panic!("static source must remain usable: {result:?}"),
            }
            viewport.close();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), &mut video)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                video::VideoEnd::Stopped
            );
            view(&mut state, |state| state.sessions.is_empty()).await;
            reports.push(serde_json::json!({"cycle":cycle, "route":peer.route(),
                "usable_after_authorization_and_route_ms":to_usable_ms,
                "restored_after_fault_ms":restored_after_fault_ms,"viewer_ready":frames,
                "viewer_final":rendered.latest(id),"static_seconds":6, "normal_stop":true}));
        } else if matches!(fault, Fault::Registration) {
            *wan.native_fault.blocked.lock().unwrap() = None;
            let outage = Instant::now();
            previous_outage = Some(outage);
            controller.submit(Command::Reconnect).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(12), &mut video)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(result, Ok(video::VideoEnd::ConnectionClosed)),
                "registration refresh must close old media cleanly: {result:?}; connection={:?}",
                peer.connection.close_reason()
            );
            assert!(
                peer.network_interrupted(),
                "registration close must allow recovery: {:?}",
                peer.connection.close_reason()
            );
            let registered = view(&mut state, |s| s.online && !s.busy && s.account.is_some()).await;
            assert_eq!(registered.local_device, Some(identity));
            assert!(registered.sessions.iter().all(|s| !s.files && !s.clipboard));
            reports.push(serde_json::json!({"cycle":cycle,"route":peer.route(),
                "registration_refresh":true,"registration_ready_ms":outage.elapsed().as_secs_f64()*1000.0,
                "usable_after_authorization_and_route_ms":to_usable_ms,
                "restored_after_fault_ms":restored_after_fault_ms,"viewer_ready":frames,
                "viewer_final":rendered.latest(id)}));
        } else if let Fault::Media(mask) = fault {
            wan.native_fault.dropped.store(0, Ordering::Relaxed);
            wan.native_fault.feedback_passed.store(0, Ordering::Relaxed);
            assert_eq!(peer.route(), Route::Relay);
            let carrier = peer.media().unwrap().carrier_id();
            *wan.native_fault.blocked.lock().unwrap() = Some((carrier, mask));
            let outage = Instant::now();
            previous_outage = Some(outage);
            let local = root.join(format!("reliable-proof-{cycle}.bin"));
            controller
                .submit(Command::File {
                    session: id,
                    action: FileAction::Download {
                        remote: remote.to_str().unwrap().into(),
                        local: local.clone(),
                    },
                })
                .await
                .unwrap();
            let transferred = view(&mut state, |state| {
                state.sessions.iter().any(|session| {
                    session.session == id
                        && session
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| !transfer.active)
                })
            })
            .await;
            let transfer = transferred
                .sessions
                .iter()
                .find(|session| session.session == id)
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
            assert_eq!(tokio::fs::read(local).await.unwrap(), payload);
            assert!(
                peer.connection.close_reason().is_none(),
                "QUIC must remain connected during the media fault"
            );
            let reliable_ms = outage.elapsed().as_secs_f64() * 1000.0;
            let result = tokio::time::timeout(Duration::from_secs(8), &mut video).await;
            let dropped = wan.native_fault.dropped.load(Ordering::Relaxed);
            let feedback = wan.native_fault.feedback_passed.load(Ordering::Relaxed);
            assert!(
                dropped > 0,
                "fixture did not affect the active media carrier"
            );
            println!(
                "native fault cycle {cycle}: dropped={dropped}, feedback_passed={feedback}, reliable_file_ms={reliable_ms:.3}, result={result:?}, connection={:?}, controller_status={}, rendered={}",
                peer.connection.close_reason(),
                state.borrow().status,
                serde_json::to_string(&rendered.latest(id)).unwrap()
            );
            let error = result
                .expect("native media failure stayed hidden behind healthy QUIC/feedback")
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(error, video::VideoError::Unavailable(_)),
                "{error}"
            );
            if cycle == 0 {
                assert!(
                    feedback >= 10,
                    "feedback must keep flowing while video is lost"
                );
            } else {
                assert_eq!(feedback, 0, "the feedback fault must block feedback");
            }
            assert!(matches!(
                peer.connection.close_reason(),
                Some(quinn::ConnectionError::LocallyClosed)
            ));
            let detection_ms = outage.elapsed().as_secs_f64() * 1000.0;
            view(&mut state, |state| {
                state
                    .sessions
                    .iter()
                    .any(|session| session.session == id && session.media.contains("连接中断"))
            })
            .await;
            reports.push(serde_json::json!({"cycle":cycle,"route":peer.route(),
                "blocked_purposes_mask":mask,"dropped":dropped,"feedback_passed":feedback,
                "reliable_file_bytes":payload.len(),"reliable_file_ms":reliable_ms,
                "detection_ms":detection_ms,"usable_after_authorization_and_route_ms":to_usable_ms,
                "restored_after_fault_ms":restored_after_fault_ms,"viewer_ready":frames,
                "viewer_final":rendered.latest(id),
                "typed_failure":error.to_string()}));
        }
        previous = Some(id);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        state.borrow().sessions.is_empty(),
        "normal close must not restore the desktop"
    );
    assert!(
        host.api()
            .poll(&host.lease, 0)
            .await
            .unwrap()
            .offers
            .is_empty()
    );
    controller.shutdown().await.unwrap();
    host.shutdown();
    services.abort_all();
    assert!(wan.enabled.load(Ordering::Acquire));
    assert_eq!(
        wan.drops.load(Ordering::Relaxed),
        0,
        "unshaped path must not add unrelated loss"
    );
    let report = serde_json::json!({
        "scope":"owned animated WGC window, production hardware H.264/native UDP/QUIC/Noise; actual controller application actor and explicit host-driver consent; restricted test NAT forces selected-server relay; no public WAN or screen-to-screen latency claim",
        "host_driver":"production video runtime owns media termination; test driver explicitly approves each fresh grant and does not reconnect",
        "fresh_authorizations":reports.len(),"actual_reliable_clicks":reports.len(),"cycles":reports,
        "saved_pixels":false,"os_clipboard_access":false,
        "application_upload_limit_mbps":30
    });
    tokio::fs::write(
        root.parent().unwrap().join("global-qos-current.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();
    println!("{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "actual controller authorization upgrade, WGC, hardware codec and WASAPI; launch owned audio_tone separately"]
async fn active_audio_request_cancel_reject_approve_retry_and_revoke() {
    let tone: u32 = std::env::var("REMOTELINK_AUDIO_TONE_PID")
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(tone, std::process::id());
    tokio::time::timeout(Duration::from_secs(90), run(true))
        .await
        .unwrap();
}

async fn audio_upgrade(
    host: &Arc<PeerNode>,
    identity: foldvia_protocol::DeviceId,
    controller: &application::Controller,
    state: &mut watch::Receiver<Snapshot>,
    source: &fixture::SourceWindow,
    rendered: &Rendered,
    services: &mut JoinSet<()>,
) {
    let first = consent_and_connect(host, identity, None, state).await;
    let id = first.session;
    let HostedVideo {
        peer: old_peer,
        task: mut old_video,
        updates: _old_updates,
        commands: _old_commands,
    } = hosted_video(first, source, services);
    rendered.ready(id).await;
    println!("audio authorization: initial desktop ready");
    let logical = view(state, |s| s.sessions.iter().any(|v| v.session == id))
        .await
        .sessions[0]
        .connection;
    for cancel in [true, false] {
        println!("audio authorization: request cancel={cancel}");
        let before = rendered.latest(id).presented;
        controller.submit(Command::RequestAudio(id)).await.unwrap();
        let offer = pending_offer(host, identity, Some(id)).await;
        assert!(offer.authorization.grant.permissions.audio);
        assert!(
            state
                .borrow()
                .sessions
                .iter()
                .any(|v| v.session == id && !v.audio)
        );
        if cancel {
            controller
                .submit(Command::CancelAudioRequest(id))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match host
                        .api()
                        .host_admission(&host.lease, offer.authorization.grant.session)
                        .await
                    {
                        Ok(Admission::Pending) => {
                            tokio::time::sleep(Duration::from_millis(20)).await
                        }
                        Ok(Admission::Expired)
                        | Err(foldvia_core::service::ServiceError::Rejected(401)) => break,
                        other => panic!("unexpected cancellation admission: {other:?}"),
                    }
                }
            })
            .await
            .expect("cancellation did not revoke pending authority");
        } else {
            host.api().decide(&host.lease, &offer, None).await.unwrap();
        }
        let unchanged = view(state, |s| {
            s.sessions
                .iter()
                .any(|v| v.session == id && !v.audio_requested)
        })
        .await;
        assert_eq!(unchanged.sessions.len(), 1);
        assert!(!unchanged.sessions[0].audio);
        assert_eq!(unchanged.sessions[0].connection, logical);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(
            rendered.latest(id).presented > before,
            "declined audio must keep presenting video"
        );
        assert!(old_peer.connection.close_reason().is_none());
    }
    controller.submit(Command::RequestAudio(id)).await.unwrap();
    println!("audio authorization: final request");
    let offer = pending_offer(host, identity, Some(id)).await;
    let approved = offer.authorization.grant.permissions;
    assert!(approved.audio && approved.control && approved.files);
    host.api()
        .decide(&host.lease, &offer, Some(approved))
        .await
        .unwrap();
    let replacement = connect_approved(host, &offer, approved).await;
    println!("audio authorization: replacement transport connected");
    let next_id = replacement.session;
    assert_ne!(id, next_id);
    let probe = audio_probe::Probe::start();
    let HostedVideo {
        peer,
        task: mut video,
        mut updates,
        commands,
    } = hosted_video(replacement, source, services);
    let changed = view(state, |s| {
        s.sessions.iter().any(|v| v.session == next_id && v.audio)
    })
    .await;
    assert_eq!(changed.sessions.len(), 1);
    assert_eq!(changed.sessions[0].connection, logical);
    tokio::time::timeout(Duration::from_secs(5), &mut old_video)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    rendered.ready(next_id).await;
    println!("audio authorization: replacement desktop ready");
    let initial = next_audio_status(&mut updates, &mut video).await;
    controller
        .submit(Command::RetryAudio(next_id))
        .await
        .unwrap();
    let retried = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let status = next_audio_status(&mut updates, &mut video).await;
            if status.audio_generation > initial.audio_generation {
                break status;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        initial.generation, retried.generation,
        "audio retry must retain the desktop generation"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    let audible = probe.finish();
    assert!(
        audible.signal_packets > 20 && audible.peak_997_amplitude > 0.001,
        "{}",
        serde_json::to_string(&audible).unwrap()
    );
    commands.send(video::Command::RevokeAudio).await.unwrap();
    view(state, |s| {
        s.sessions.iter().any(|v| v.session == next_id && !v.audio)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let silence = audio_probe::Probe::start();
    controller
        .submit(Command::RetryAudio(next_id))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let silence = silence.finish();
    assert_eq!(
        silence.signal_packets, 0,
        "retry regained revoked audio authority"
    );
    assert!(peer.connection.close_reason().is_none());
    assert_eq!(
        rendered.latest(next_id).generation,
        retried.generation as u64
    );
    controller
        .submit(Command::Disconnect(logical))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), &mut video)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    println!(
        "{}",
        serde_json::json!({"scope":"actual controller actor; explicit owned-host consent; production WGC, hardware codec and WASAPI", "cancelled":true,"rejected_video_continues":true,"new_signed_audio_grant":true,"same_logical_connection":true,"retry_keeps_video_generation":true,"audible":audible,"revoked_output":silence})
    );
}

struct HostedVideo {
    peer: Arc<foldvia_core::peer::ConnectedPeer>,
    task: tokio::task::JoinHandle<Result<video::VideoEnd, video::VideoError>>,
    updates: mpsc::Receiver<VideoStatus>,
    commands: mpsc::Sender<video::Command>,
}
fn hosted_video(
    mut peer: foldvia_core::peer::ConnectedPeer,
    source: &fixture::SourceWindow,
    services: &mut JoinSet<()>,
) -> HostedVideo {
    let control = peer.take_control().unwrap();
    let inbox = peer.take_media_receiver().unwrap();
    let peer = Arc::new(peer);
    let gate = Arc::new(BulkGate::quic_only());
    let serving_peer = peer.clone();
    let serving_gate = gate.clone();
    services.spawn(async move {
        let mut streams = JoinSet::new();
        while let Ok(stream) = serving_peer.accept_stream(StreamPurpose::Files).await {
            let gate = serving_gate.clone();
            let permissions = serving_peer.permissions();
            streams.spawn(async move {
                let _ = FileService::default()
                    .serve(stream, permissions, gate)
                    .await;
            });
            while let Some(result) = streams.try_join_next() {
                result.unwrap();
            }
        }
        streams.shutdown().await;
    });
    let (status, updates) = mpsc::channel(64);
    let (commands, receiver) = mpsc::channel(4);
    let task = tokio::spawn(video::run(
        peer.clone(),
        control,
        inbox,
        video::Options {
            source: Source::Window(WindowId::from_raw(source.raw).unwrap()),
            ..Default::default()
        },
        gate,
        status,
        video::Runtime {
            updates: None,
            services: video::Services::default(),
            commands: Some(receiver),
            notices: None,
        },
    ));
    HostedVideo {
        peer,
        task,
        updates,
        commands,
    }
}
async fn next_audio_status(
    updates: &mut mpsc::Receiver<VideoStatus>,
    task: &mut tokio::task::JoinHandle<Result<video::VideoEnd, video::VideoError>>,
) -> VideoStatus {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let status = tokio::select! { status = updates.recv() => status.unwrap(), result = &mut *task => panic!("audio host ended: {result:?}") };
            if status.audio { return status; }
        }
    }).await.expect("authorized audio did not start")
}
