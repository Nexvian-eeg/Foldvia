//! Real localhost QUIC and native UDP. Delaying the inbound acceptor deliberately
//! makes direct routes fail; this does not pretend to emulate a public NAT.
use foldvia_core::{
    ServerEndpoint,
    identity::DeviceProfile,
    peer::{ConnectedPeer, PeerNode},
    service::ServiceClient,
};
use foldvia_protocol::{Permissions, Route, network::RouteRequest, signaling::*};
use foldvia_server::{AppState, Store, network::NetworkServer, router};
use foldvia_transport::udp::Purpose;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const PERMISSIONS: Permissions = Permissions {
    control: true,
    files: true,
    clipboard: false,
    audio: false,
};
#[path = "support/global_qos.rs"]
mod global_qos;
#[path = "support/wan.rs"]
mod wan;
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_and_partial_network_hellos_close_as_unavailable() {
    let fixture = Fixture::new("127.0.0.1").await;
    let (address, _, pin) = fixture.host.api().network_addresses().await.unwrap()[0];
    let endpoint = foldvia_transport::client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
    let check = |partial: bool| {
        let endpoint = endpoint.clone();
        async move {
            let connection = endpoint
                .connect(address, "remotelink")
                .unwrap()
                .await
                .unwrap();
            let _streams = if partial {
                let (mut send, receive) = connection.open_bi().await.unwrap();
                send.write_all(&[0]).await.unwrap();
                Some((send, receive))
            } else {
                None
            };
            let reason = tokio::time::timeout(Duration::from_secs(7), connection.closed())
                .await
                .unwrap();
            assert!(
                matches!(&reason, quinn::ConnectionError::ApplicationClosed(close)
                if close.error_code == foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into()),
                "a deadline must not become an authentication rejection: {reason:?}"
            );
        }
    };
    tokio::join!(check(false), check(true));
}
struct Fixture {
    host: Arc<PeerNode>,
    controller: Arc<PeerNode>,
    offer: SessionOffer,
    server: tokio::task::JoinHandle<()>,
    _network: NetworkServer,
    wan: Option<wan::Wan>,
    _direct_blackhole: Option<tokio::net::UdpSocket>,
    root: std::path::PathBuf,
    endpoint: ServerEndpoint,
    account: AccountSession,
}
impl Fixture {
    async fn new(ip: &str) -> Self {
        Self::open(ip, ip).await
    }
    async fn open(host_ip: &str, controller_ip: &str) -> Self {
        Self::open_permissions(host_ip, controller_ip, PERMISSIONS).await
    }
    async fn open_permissions(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
    ) -> Self {
        Self::open_network(host_ip, controller_ip, permissions, None).await
    }
    async fn open_network(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
        conditions: Option<wan::Conditions>,
    ) -> Self {
        Self::open_network_certificate(host_ip, controller_ip, permissions, conditions, None, true)
            .await
    }
    /// Advertise the WAN's peer fronts as both media candidates. Every direct
    /// carrier then passes through the same bounded shaper as the relay.
    async fn open_shaped_paths(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
        conditions: Option<wan::Conditions>,
    ) -> Self {
        Self::open_network_shaped(
            host_ip,
            controller_ip,
            permissions,
            conditions,
            None,
            true,
            true,
            false,
        )
        .await
    }
    /// Keep both peers on the relay by publishing an unresponsive direct media
    /// candidate; relay media and reliable traffic remain fully reachable.
    async fn open_relay_only(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
        conditions: Option<wan::Conditions>,
    ) -> Self {
        Self::open_network_shaped(
            host_ip,
            controller_ip,
            permissions,
            conditions,
            None,
            true,
            false,
            true,
        )
        .await
    }
    async fn open_network_certificate(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
        conditions: Option<wan::Conditions>,
        certificate: Option<[u8; 32]>,
        native_available: bool,
    ) -> Self {
        Self::open_network_shaped(
            host_ip,
            controller_ip,
            permissions,
            conditions,
            certificate,
            native_available,
            false,
            false,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn open_network_shaped(
        host_ip: &str,
        controller_ip: &str,
        permissions: Permissions,
        conditions: Option<wan::Conditions>,
        certificate: Option<[u8; 32]>,
        native_available: bool,
        shape_peers: bool,
        relay_only: bool,
    ) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let mut state = AppState::new(
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
        );
        let bind = if host_ip == controller_ip && host_ip == "[::1]" {
            "[::1]:0"
        } else {
            "[::]:0"
        };
        let network =
            NetworkServer::start(&mut state, bind.parse().unwrap(), bind.parse().unwrap()).unwrap();
        let host_listener = tokio::net::TcpListener::bind(format!("{host_ip}:0"))
            .await
            .unwrap();
        let controller_listener = tokio::net::TcpListener::bind(format!("{controller_ip}:0"))
            .await
            .unwrap();
        let host_endpoint =
            ServerEndpoint::parse(&format!("http://{}", host_listener.local_addr().unwrap()))
                .unwrap();
        let endpoint = ServerEndpoint::parse(&format!(
            "http://{}",
            controller_listener.local_addr().unwrap()
        ))
        .unwrap();
        let mut host_routes = router(state.clone());
        let mut controller_routes = router(state);
        if let Some(certificate) = certificate {
            host_routes = network_certificate(host_routes, certificate);
            controller_routes = network_certificate(controller_routes, certificate);
        }
        let wan = if let Some(conditions) = conditions {
            use tower::ServiceExt;
            let response = host_routes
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
            let status: ServerStatus = serde_json::from_slice(&bytes).unwrap();
            let wan = wan::Wan::new(&status.network.unwrap(), conditions, native_available).await;
            assert!(wan.native_fault.blocked.lock().unwrap().is_none());
            host_routes = wan.wrap(host_routes);
            controller_routes = wan.wrap(controller_routes);
            Some(wan)
        } else {
            None
        };
        let direct_blackhole = if relay_only {
            Some(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
        } else {
            None
        };
        let peer_fronts = if shape_peers {
            wan.as_ref().map(wan::Wan::media_fronts)
        } else {
            direct_blackhole.as_ref().map(|hole| {
                let address = hole.local_addr().unwrap();
                [address, address]
            })
        };
        let server = tokio::spawn(async move {
            tokio::join!(
                async { axum::serve(host_listener, host_routes).await.unwrap() },
                async {
                    axum::serve(controller_listener, controller_routes)
                        .await
                        .unwrap()
                }
            );
        });
        let host_api = ServiceClient::connect(host_endpoint.clone(), None)
            .await
            .unwrap();
        let api = ServiceClient::connect(endpoint.clone(), None)
            .await
            .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/network")
            .join(hex::encode(rand::random::<[u8; 8]>()));
        let host = Arc::new(
            PeerNode::start_advertised(
                host_api.clone(),
                DeviceProfile::server(&root.join("host"), &host_endpoint, &host_api).unwrap(),
                "network host".into(),
                format!("{host_ip}:0").parse().unwrap(),
                peer_fronts.map(|fronts| fronts[0]),
            )
            .await
            .unwrap(),
        );
        let controller = Arc::new(
            PeerNode::start_advertised(
                api.clone(),
                DeviceProfile::server(&root.join("controller"), &endpoint, &api).unwrap(),
                "network controller".into(),
                format!("{controller_ip}:0").parse().unwrap(),
                peer_fronts.map(|fronts| fronts[1]),
            )
            .await
            .unwrap(),
        );
        if let (Some(wan), true) = (wan.as_ref(), shape_peers) {
            wan.bind_peer_media(
                host.media_address().unwrap(),
                controller.media_address().unwrap(),
            );
        }
        let account = api
            .login(
                &AccountLogin {
                    name: "network-controller".into(),
                    password: "network-fixture-password".into(),
                },
                true,
            )
            .await
            .unwrap();
        controller
            .profile()
            .bind(&api, &controller.lease, &controller.descriptor, &account)
            .await
            .unwrap();
        let registration = host.registration().unwrap();
        let offer = api
            .join(
                &JoinRequest {
                    controller: controller.lease.clone(),
                    account_token: account.token.clone(),
                    target: JoinTarget::Code {
                        number: registration.number,
                        pin: registration.pin,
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
        api.decide(&host.lease, &offer, Some(permissions))
            .await
            .unwrap();
        Self {
            host,
            controller,
            offer,
            server,
            _network: network,
            wan,
            _direct_blackhole: direct_blackhole,
            root,
            endpoint,
            account,
        }
    }
    fn credential(&self) -> SessionCredential {
        SessionCredential {
            session: self.offer.authorization.grant.session,
            role: SessionRole::Controller,
            secret: self.offer.relay_secret.clone(),
        }
    }
    async fn wait_route(&self, route: Route) -> foldvia_protocol::network::PathRequest {
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let queue = self.host.api().poll(&self.host.lease, 1).await.unwrap();
                if let Some(request) = queue.paths.into_iter().find(|r| r.route == route) {
                    return request;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn relay_session(&self, permissions: Permissions) -> (ConnectedPeer, ConnectedPeer) {
        self.controller
            .api()
            .post::<_, foldvia_protocol::network::PathPlan>(
                "session/route",
                &RouteRequest {
                    credential: self.credential(),
                    route: Route::Relay,
                },
            )
            .await
            .unwrap();
        let request = self.wait_route(Route::Relay).await;
        assert_eq!(
            request.offer.authorization.grant.session,
            self.offer.authorization.grant.session
        );
        let (host, controller) = tokio::join!(
            self.host
                .connect_relay(&request.offer, permissions, SessionRole::Host),
            self.controller
                .connect_relay(&self.offer, permissions, SessionRole::Controller)
        );
        (host.unwrap(), controller.unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.host.shutdown();
        self.controller.shutdown();
        self.server.abort();
    }
}
fn network_certificate(app: axum::Router, certificate: [u8; 32]) -> axum::Router {
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            let status = request.uri().path() == "/remotelink/server/status";
            let response = next.run(request).await;
            if !status || !response.status().is_success() {
                return response;
            }
            let (mut parts, body) = response.into_parts();
            let bytes = axum::body::to_bytes(body, 65536).await.unwrap();
            let mut status: ServerStatus = serde_json::from_slice(&bytes).unwrap();
            status.network.as_mut().unwrap().certificate = certificate;
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            axum::response::Response::from_parts(
                parts,
                axum::body::Body::from(serde_json::to_vec(&status).unwrap()),
            )
        },
    ))
}
async fn traffic(mut host: ConnectedPeer, mut controller: ConnectedPeer, route: Route) {
    assert_eq!(host.route(), route);
    assert_eq!(controller.route(), route);
    let mut h = host.take_control().unwrap();
    let mut c = controller.take_control().unwrap();
    c.sender
        .send_json(&"end to end across selected route")
        .await
        .unwrap();
    assert_eq!(
        h.receiver.receive_json::<String>().await.unwrap(),
        "end to end across selected route"
    );
    let mut inbox = controller.take_media_receiver().unwrap();
    if route == Route::Relay && !host.permissions().audio {
        host.media()
            .unwrap()
            .send(Purpose::Audio, b"not granted audio")
            .await
            .unwrap();
    }
    host.media()
        .unwrap()
        .send(Purpose::Media, b"opaque native media")
        .await
        .unwrap();
    let media = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let packet = inbox.receive().await?;
            if packet.purpose != Purpose::Probe {
                return Ok::<_, foldvia_transport::TransportError>(packet);
            }
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(media.data.as_ref(), b"opaque native media");
    if route == Route::Relay && !host.permissions().audio {
        assert!(
            tokio::time::timeout(Duration::from_millis(50), async {
                loop {
                    let packet = inbox.receive().await.unwrap();
                    assert_ne!(
                        packet.purpose,
                        Purpose::Audio,
                        "relay forwarded audio without grant"
                    );
                }
            })
            .await
            .is_err()
        );
    }
    let (c, h) = tokio::join!(
        controller.open_stream(StreamPurpose::Files),
        host.accept_stream(StreamPurpose::Files)
    );
    let (mut c, mut h) = (c.unwrap(), h.unwrap());
    c.sender
        .send_json(&"independent reliable file stream")
        .await
        .unwrap();
    assert_eq!(
        h.receiver.receive_json::<String>().await.unwrap(),
        "independent reliable file stream"
    );
}
#[test]
fn releasing_a_session_outside_runtime_context_still_reclaims_authority() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fixture = runtime.block_on(Fixture::new("127.0.0.1"));
    let peers = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (host, controller) = tokio::join!(
                fixture.host.accept(),
                fixture.controller.connect_auto(&fixture.offer, PERMISSIONS)
            );
            (host.unwrap(), controller.unwrap())
        })
        .await
        .unwrap()
    });
    // A native UI can release its final owner while no runtime is entered.
    assert!(tokio::runtime::Handle::try_current().is_err());
    drop(peers);
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    fixture
                        .controller
                        .api()
                        .admission(&fixture.credential())
                        .await
                        .unwrap(),
                    Admission::Expired
                ) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("detached bounded cleanup did not release session authority");
    });
    drop(fixture);
    runtime.shutdown_timeout(Duration::from_secs(2));
}

#[tokio::test]
async fn ipv4_and_ipv6_authenticated_dual_plane_relay() {
    for ip in ["127.0.0.1", "[::1]"] {
        let f = Fixture::new(ip).await;
        // Allow both authenticated return-path observations to reach Directory.
        tokio::time::sleep(Duration::from_millis(300)).await;
        f.controller
            .api()
            .post::<_, foldvia_protocol::network::PathPlan>(
                "session/route",
                &RouteRequest {
                    credential: f.credential(),
                    route: Route::Relay,
                },
            )
            .await
            .unwrap();
        let request = f.wait_route(Route::Relay).await;
        let (h, c) = tokio::join!(
            f.host
                .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host),
            f.controller
                .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
        );
        traffic(h.unwrap(), c.unwrap(), Route::Relay).await;
        let totals = f._network.traffic();
        assert!(totals.reliable_forwarded_bytes > 0);
        assert!(totals.media_forwarded_bytes > 0);
        assert!(
            totals.media_rejected_datagrams > 0,
            "unauthorized audio is counted as rejected"
        );
    }
}
#[tokio::test]
async fn automatic_fallback_to_p2p_with_authenticated_punch() {
    let f = Fixture::new("127.0.0.1").await;
    let controller = f.controller.clone();
    let offer = f.offer.clone();
    let connect = tokio::spawn(async move { controller.connect_auto(&offer, PERMISSIONS).await });
    let request = f.wait_route(Route::Peer).await;
    let controller = f.controller.clone();
    let punches = tokio::spawn(async move {
        while let Ok(incoming) = controller.incoming().await {
            let _ = controller.dispatch_incoming(incoming).await;
        }
    });
    let host = f.host.clone();
    let accept = tokio::spawn(async move {
        loop {
            match host.accept().await {
                Ok(peer) => return peer,
                Err(_) => continue,
            }
        }
    });
    let path = request
        .plan
        .controller
        .expect("verified controller endpoints");
    f.host.punch(&request.offer, &path).await.unwrap();
    let c = connect.await.unwrap().unwrap();
    let h = accept.await.unwrap();
    punches.abort();
    traffic(h, c, Route::Peer).await;
}
#[tokio::test]
async fn automatic_fallback_to_current_server_and_revocation() {
    let f = Fixture::new("127.0.0.1").await;
    let controller = f.controller.clone();
    let offer = f.offer.clone();
    let connect = tokio::spawn(async move { controller.connect_auto(&offer, PERMISSIONS).await });
    let request = f.wait_route(Route::Relay).await;
    let h = f
        .host
        .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host)
        .await
        .unwrap();
    let c = connect.await.unwrap().unwrap();
    assert_eq!(c.route(), Route::Relay);
    assert_eq!(h.route(), Route::Relay);
    f.controller
        .api()
        .post_empty("session/finish", &f.credential())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), c.connection.closed())
        .await
        .unwrap();
    assert!(
        f.controller
            .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn ipv6_host_and_ipv4_controller_share_the_same_relay() {
    let f = Fixture::open("[::1]", "127.0.0.1").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let controller = f.controller.clone();
    let offer = f.offer.clone();
    let connect = tokio::spawn(async move { controller.connect_auto(&offer, PERMISSIONS).await });
    let request = f.wait_route(Route::Relay).await;
    assert!(request.plan.host.as_ref().unwrap().media.is_ipv6());
    assert!(request.plan.controller.as_ref().unwrap().media.is_ipv4());
    let host = f
        .host
        .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host)
        .await
        .unwrap();
    let controller = connect.await.unwrap().unwrap();
    traffic(host, controller, Route::Relay).await;
}

#[tokio::test]
async fn file_only_relay_has_no_media_channel() {
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let f = Fixture::open_permissions("127.0.0.1", "127.0.0.1", permissions).await;
    f.controller
        .api()
        .post::<_, foldvia_protocol::network::PathPlan>(
            "session/route",
            &RouteRequest {
                credential: f.credential(),
                route: Route::Relay,
            },
        )
        .await
        .unwrap();
    let request = f.wait_route(Route::Relay).await;
    let (host, controller) = tokio::join!(
        f.host
            .connect_relay(&request.offer, permissions, SessionRole::Host),
        f.controller
            .connect_relay(&f.offer, permissions, SessionRole::Controller)
    );
    let (host, controller) = (host.unwrap(), controller.unwrap());
    assert!(host.media().is_err() && controller.media().is_err());
    let (h, c) = tokio::join!(
        host.accept_stream(StreamPurpose::Files),
        controller.open_stream(StreamPurpose::Files)
    );
    let (mut h, mut c) = (h.unwrap(), c.unwrap());
    c.sender
        .send_json(&"file only, no media permission")
        .await
        .unwrap();
    assert_eq!(
        h.receiver.receive_json::<String>().await.unwrap(),
        "file only, no media permission"
    );
}

#[tokio::test]
async fn blocked_server_udp_preserves_authenticated_direct_files() {
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let f = Fixture::open_network_certificate(
        "127.0.0.1",
        "127.0.0.1",
        permissions,
        Some(wan::Conditions {
            bytes_per_second: None,
            impaired: false,
        }),
        None,
        false,
    )
    .await;
    let (host, controller) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            f.host.accept(),
            f.controller.connect_auto(&f.offer, permissions)
        )
    })
    .await
    .unwrap();
    let (mut host, mut controller) = (host.unwrap(), controller.unwrap());
    assert_eq!(host.route(), Route::Lan);
    assert_eq!(controller.route(), Route::Lan);
    assert!(!host.adaptive_paths() && !controller.adaptive_paths());
    let mut host_control = host.take_control().unwrap();
    let mut controller_control = controller.take_control().unwrap();
    controller_control
        .sender
        .send_json(&"application control after negotiated fallback")
        .await
        .unwrap();
    assert_eq!(
        host_control
            .receiver
            .receive_json::<String>()
            .await
            .unwrap(),
        "application control after negotiated fallback"
    );
    let (host_stream, controller_stream) = tokio::join!(
        host.accept_stream(StreamPurpose::Files),
        controller.open_stream(StreamPurpose::Files)
    );
    let (mut host_stream, mut controller_stream) =
        (host_stream.unwrap(), controller_stream.unwrap());
    let payload = vec![0x5au8; 2048];
    for _ in 0..32 {
        controller_stream.sender.send_json(&payload).await.unwrap();
        assert_eq!(
            host_stream
                .receiver
                .receive_json::<Vec<u8>>()
                .await
                .unwrap(),
            payload
        );
    }
}

#[tokio::test]
async fn oversized_udp_cannot_disable_the_relay_receiver() {
    let f = Fixture::new("127.0.0.1").await;
    let (_, native, _) = f.controller.api().network_addresses().await.unwrap()[0];
    let rogue = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    rogue.send_to(&vec![0xff; 65500], native).await.unwrap();
    f.controller
        .api()
        .post::<_, foldvia_protocol::network::PathPlan>(
            "session/route",
            &RouteRequest {
                credential: f.credential(),
                route: Route::Relay,
            },
        )
        .await
        .unwrap();
    let request = f.wait_route(Route::Relay).await;
    let (host, controller) = tokio::join!(
        f.host
            .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host),
        f.controller
            .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
    );
    traffic(host.unwrap(), controller.unwrap(), Route::Relay).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "real authenticated relay WAN matrix; synthetic media/bulk, no capture or public NAT claim"]
async fn authenticated_relay_bandwidth_and_impairment_matrix() {
    let _timer = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let mut reports = Vec::new();
    for mbps in [Some(30u64), Some(40), Some(80), None] {
        for impaired in [false, true] {
            let conditions = wan::Conditions {
                bytes_per_second: mbps.map(|rate| rate * 1_000_000 / 8),
                impaired,
            };
            let f =
                Fixture::open_relay_only("127.0.0.1", "127.0.0.1", PERMISSIONS, Some(conditions))
                    .await;
            f.controller
                .api()
                .post::<_, foldvia_protocol::network::PathPlan>(
                    "session/route",
                    &RouteRequest {
                        credential: f.credential(),
                        route: Route::Relay,
                    },
                )
                .await
                .unwrap();
            let request = f.wait_route(Route::Relay).await;
            let (host, controller) = tokio::join!(
                f.host
                    .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host),
                f.controller
                    .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
            );
            let report = relay_load(
                host.unwrap(),
                controller.unwrap(),
                conditions,
                &f.wan.as_ref().unwrap().drops,
                Route::Relay,
            )
            .await;
            let report = serde_json::json!({"link_mbps":mbps,"impaired":impaired,"shaper_drops_both_directions":f.wan.as_ref().unwrap().drops.load(std::sync::atomic::Ordering::Relaxed),"measurement":report});
            println!("{report}");
            reports.push(report);
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/network");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("relay-bandwidth-matrix.json"), serde_json::to_vec_pretty(&serde_json::json!({
        "scope":"real signed leases and consent, Quinn/Noise relay, native UDP hop authentication and end-to-end AEAD; test-only symmetric shared FIFO WAN; synthetic media and bulk payloads, not hardware video or public NAT",
        "impaired_path":"15-25 ms delay and 1% independent packet loss in each direction on each relay access leg; 1 in 12 packets adds 15 ms reordering delay",
        "cases":reports,
    })).unwrap()).unwrap();
}

async fn wait_for_route(host: &ConnectedPeer, controller: &ConnectedPeer, route: Route) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if host.route() == route && controller.route() == route {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("background migration to {route:?} did not complete"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_direct_upgrade_uses_only_shaped_media_fronts() {
    let f = Fixture::open_shaped_paths(
        "127.0.0.1",
        "127.0.0.1",
        PERMISSIONS,
        Some(wan::Conditions {
            bytes_per_second: Some(30 * 125_000),
            impaired: false,
        }),
    )
    .await;
    let (host, mut controller) = f.relay_session(PERMISSIONS).await;
    assert!(host.adaptive_paths() && controller.adaptive_paths());
    wait_for_route(&host, &controller, Route::Lan).await;
    let mut inbox = controller.take_media_receiver().unwrap();
    host.media()
        .unwrap()
        .send(Purpose::Media, b"direct carrier through shaped front")
        .await
        .unwrap();
    let packet = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let packet = inbox.receive().await.unwrap();
            if packet.purpose != Purpose::Probe {
                return packet;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(packet.data.as_ref(), b"direct carrier through shaped front");
    assert!(
        f.wan
            .as_ref()
            .unwrap()
            .peer_forwarded
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0,
        "direct media did not traverse the shaped peer front"
    );
    // Retiring the direct front must fall back to the shaped relay while the
    // same authorization and session stay alive.
    f.wan
        .as_ref()
        .unwrap()
        .peer_enabled
        .store(false, std::sync::atomic::Ordering::Release);
    wait_for_route(&host, &controller, Route::Relay).await;
    host.media()
        .unwrap()
        .send(Purpose::Media, b"relay carrier after shaped direct loss")
        .await
        .unwrap();
    let packet = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let packet = inbox.receive().await.unwrap();
            if packet.purpose != Purpose::Probe {
                return packet;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        packet.data.as_ref(),
        b"relay carrier after shaped direct loss"
    );
    assert_eq!(host.route(), Route::Relay);
    assert_eq!(controller.route(), Route::Relay);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "real path upgrade through a shared FIFO peer front; synthetic media/bulk, no capture or public NAT claim"]
async fn authenticated_path_upgrade_qos_matrix_shapes_every_carrier() {
    let _timer = foldvia_platform::RealtimeScheduling::acquire().unwrap();
    let mut reports = Vec::new();
    for mbps in [Some(30u64), Some(40), Some(80), None] {
        for impaired in [false, true] {
            let conditions = wan::Conditions {
                bytes_per_second: mbps.map(|rate| rate * 1_000_000 / 8),
                impaired,
            };
            let f =
                Fixture::open_shaped_paths("127.0.0.1", "127.0.0.1", PERMISSIONS, Some(conditions))
                    .await;
            let (host, controller) = f.relay_session(PERMISSIONS).await;
            assert!(host.adaptive_paths() && controller.adaptive_paths());
            wait_for_route(&host, &controller, Route::Lan).await;
            let report = relay_load(
                host,
                controller,
                conditions,
                &f.wan.as_ref().unwrap().drops,
                Route::Lan,
            )
            .await;
            let peer_forwarded = f
                .wan
                .as_ref()
                .unwrap()
                .peer_forwarded
                .load(std::sync::atomic::Ordering::Relaxed);
            assert!(
                peer_forwarded > 0,
                "direct carriers bypassed the shared shaper"
            );
            let report = serde_json::json!({
                "link_mbps":mbps,
                "impaired":impaired,
                "peer_front_forwarded_bytes":peer_forwarded,
                "measurement":report,
            });
            println!("{report}");
            reports.push(report);
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/network");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("path-upgrade-matrix.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "scope":"real signed leases and consent, Quinn/Noise relay upgraded to a validated LAN path; both the relay access legs and the direct media fronts pass one bounded shared FIFO; synthetic media and bulk payloads, not hardware video or public NAT",
            "impaired_path":"15-25 ms delay and 1% independent packet loss in each direction on the shaper; 1 in 12 packets adds 15 ms reordering delay",
            "cases":reports,
        }))
        .unwrap(),
    )
    .unwrap();
}

async fn relay_load(
    mut host: ConnectedPeer,
    mut controller: ConnectedPeer,
    conditions: wan::Conditions,
    shaper_drops: &std::sync::atomic::AtomicU64,
    expected: Route,
) -> serde_json::Value {
    use foldvia_core::bulk::{BulkGate, BulkRate};
    use foldvia_media::{
        flow::{CongestionController, Feedback, Pacer},
        loss::LossTracker,
    };
    use foldvia_protocol::RateFeedback;
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::Instant,
    };
    let (files_host, files_controller) = tokio::join!(
        host.accept_stream(StreamPurpose::Files),
        controller.open_stream(StreamPurpose::Files)
    );
    let mut files_host = files_host.unwrap();
    let mut files_controller = files_controller.unwrap();
    let mut host_control = host.take_control().unwrap();
    let mut controller_control = controller.take_control().unwrap();
    let mut receive = controller.take_media_receiver().unwrap();
    let mut feedback = host.take_media_receiver().unwrap();
    let sending = host.media().unwrap().clone();
    let replying = controller.media().unwrap().clone();
    let receiving = controller.media().unwrap().clone();
    let overhead = sending.wire_overhead();
    let initial = conditions.bytes_per_second.unwrap_or(12_500_000);
    let demand = initial * 2 / 3;
    let start = Instant::now();
    let end = start + Duration::from_secs(5);
    let congestion = Arc::new(Mutex::new(
        CongestionController::new(125_000, initial, 25_000_000, start).unwrap(),
    ));
    let gate = Arc::new(BulkGate::quic_only());
    gate.update(BulkRate::Paused).unwrap();
    let delivered_bulk = Arc::new(AtomicU64::new(0));
    let (done, mut stop) = tokio::sync::oneshot::channel();
    let mut workers = tokio::task::JoinSet::new();
    let receiving_connection = controller.connection.clone();
    let media_read = tokio::spawn(async move {
        let mut samples = Vec::new();
        let mut loss = LossTracker::new(Duration::from_millis(50));
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut report_at = Instant::now();
        let mut reliable_at = receiving_connection.stats().udp_rx.bytes;
        let (mut bytes, mut packets, mut sequence, mut echo) = (0, 0, 0, 0);
        let mut last_packet = Instant::now();
        loop {
            tokio::select! {
                packet = receive.receive() => {
                    let packet = packet.unwrap();
                if packet.purpose == Purpose::Probe {continue;}
                    assert_eq!(packet.purpose, Purpose::Media);
                    assert_eq!(packet.data.len(), 1000);
                    assert!(packet.data[16..].iter().all(|byte| *byte == 0x63));
                    echo = u64::from_be_bytes(packet.data[..8].try_into().unwrap());
                    loss.observe(u64::from_be_bytes(packet.data[8..16].try_into().unwrap()), Instant::now());
                    samples.push((start.elapsed().as_micros() as u64).saturating_sub(echo));
                    bytes += (packet.data.len() + overhead) as u64;
                    packets += 1;
                    last_packet = Instant::now();
                },
                _ = ticker.tick() => {
                    if packets > 0 && report_at.elapsed() >= Duration::from_millis(50) {
                        sequence += 1;
                        let reliable = receiving_connection.stats().udp_rx.bytes;
                        let report = RateFeedback {sequence, received_bytes:bytes, reliable_received_bytes:reliable.saturating_sub(reliable_at), interval_us:report_at.elapsed().as_micros() as u32,
                            lost_packets:loss.take_lost(Instant::now()), received_packets:packets, echo_sent_us:echo, ack_delay_us:last_packet.elapsed().as_micros() as u32};
                        replying.send(Purpose::Feedback, &serde_json::to_vec(&report).unwrap()).await.unwrap();
                        reliable_at = reliable; report_at = Instant::now(); bytes = 0; packets = 0;
                    }
                },
                _ = &mut stop => break,
            }
        }
        samples.sort_unstable();
        samples
    });
    let estimating = congestion.clone();
    workers.spawn(async move {
        loop {
            let packet = feedback.receive().await.unwrap();
            if packet.purpose == Purpose::Probe {
                continue;
            }
            assert_eq!(packet.purpose, Purpose::Feedback);
            let report = serde_json::from_slice(&packet.data).unwrap();
            if let Some(report) = Feedback::acknowledged(report, start.elapsed()) {
                estimating.lock().unwrap().report(report, Instant::now());
            }
        }
    });
    workers.spawn(async move {
        loop {
            let input = match host_control.receiver.receive_json::<u64>().await {
                Ok(input) => input,
                Err(error) => {
                    assert!(Instant::now() >= end, "control ended early: {error}");
                    break;
                }
            };
            host_control.sender.send_json(&input).await.unwrap();
        }
    });
    let inputs = tokio::spawn(async move {
        let mut samples = Vec::new();
        while Instant::now() < end {
            let at = Instant::now();
            let sequence = samples.len() as u64;
            controller_control
                .sender
                .send_json(&sequence)
                .await
                .unwrap();
            let received: u64 = tokio::time::timeout(
                Duration::from_secs(2),
                controller_control.receiver.receive_json(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(received, sequence);
            samples.push(at.elapsed().as_micros() as u64);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        samples.sort_unstable();
        samples
    });
    let bulk_gate = gate.clone();
    let bulk_write = tokio::spawn(async move {
        let block = [0xa7; 16 * 1024];
        let mut count = 0u64;
        while Instant::now() < end {
            let write = async {
                bulk_gate.acquire(block.len()).await.unwrap();
                files_host.sender.send(&block).await.unwrap();
            };
            if tokio::time::timeout_at(end.into(), write).await.is_err() {
                break;
            }
            count += block.len() as u64;
        }
        count
    });
    let bulk_count = delivered_bulk.clone();
    workers.spawn(async move {
        loop {
            let bytes = match files_controller.receiver.receive().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    assert!(Instant::now() >= end, "bulk ended early: {error}");
                    break;
                }
            };
            assert_eq!(bytes.len(), 16 * 1024);
            assert!(bytes.iter().all(|byte| *byte == 0xa7));
            bulk_count.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
    });
    let mut pacer = Pacer::new(demand, start).unwrap();
    let mut sent = 0u64;
    let mut peak_total_budget = 0u64;
    while Instant::now() < end {
        let budget = congestion.lock().unwrap().budget(Instant::now(), demand);
        peak_total_budget =
            peak_total_budget.max(budget.media_bytes_per_second + budget.bulk_bytes_per_second);
        gate.update(BulkRate::Limited(budget.bulk_bytes_per_second))
            .unwrap();
        pacer.set_rate(budget.media_bytes_per_second.max(1));
        let Some(ready) = pacer.reserve(1000 + overhead, Instant::now(), end) else {
            break;
        };
        if ready > Instant::now() {
            tokio::time::sleep_until(ready.into()).await;
        }
        let mut payload = [0x63; 1000];
        sent += 1;
        payload[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_be_bytes());
        payload[8..16].copy_from_slice(&sent.to_be_bytes());
        sending.send(Purpose::Media, &payload).await.unwrap();
    }
    let bulk_sent = bulk_write.await.unwrap();
    let input_samples = inputs.await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    done.send(()).unwrap();
    let samples = media_read.await.unwrap();
    if expected == Route::Relay {
        // One initial confirmation is allowed; an excursion and return also invalidates this shaper.
        assert!(
            host.path_generation() <= 1 && controller.path_generation() <= 1,
            "carrier migrated outside legacy server-only shaper"
        );
        assert_eq!(
            host.route(),
            Route::Relay,
            "legacy server-only shaper was bypassed by a validated direct path; shape all carrier paths before publishing a WAN result"
        );
        assert_eq!(
            controller.route(),
            Route::Relay,
            "legacy server-only shaper was bypassed by a validated direct path"
        );
    } else {
        // The fixture advertised only shaped media fronts; reaching this route
        // proves the background upgrade itself remained inside the shaper.
        assert!(
            host.path_generation() >= 1 && controller.path_generation() >= 1,
            "background direct upgrade never happened through the shaped fronts"
        );
        assert_eq!(host.route(), expected);
        assert_eq!(controller.route(), expected);
    }
    let (host_generation, controller_generation) =
        (host.path_generation(), controller.path_generation());
    let (host_route, controller_route) = (host.route(), controller.route());
    let bulk_received = delivered_bulk.load(Ordering::Relaxed);
    let percentile = |samples: &[u64], p: usize| samples[(samples.len() - 1) * p / 100];
    assert!(!samples.is_empty() && input_samples.len() >= 10);
    let report = serde_json::json!({"seconds":5,"media_target_wire_mbps":demand as f64*8.0/1e6,"media_sent_packets":sent,"media_received_packets":samples.len(),
        "host_route":format!("{host_route:?}"),"controller_route":format!("{controller_route:?}"),
        "host_path_generation":host_generation,"controller_path_generation":controller_generation,
        "media_delivered_wire_mbps":samples.len() as f64*(1000+overhead) as f64*8.0/5e6,
        "media_loss_percent":100.0*(sent-samples.len() as u64) as f64/sent as f64,"media_p50_us":percentile(&samples,50),"media_p95_us":percentile(&samples,95),"media_p99_us":percentile(&samples,99),
        "reliable_input_round_trips":input_samples.len(),"reliable_input_rtt_p95_us":percentile(&input_samples,95),"reliable_bulk_sent_bytes":bulk_sent,"reliable_bulk_received_bytes":bulk_received,
        "native_queue_overruns":sending.queue_overruns()+receiving.queue_overruns(),"native_rejected_packets":sending.rejected_packets()+receiving.rejected_packets(),
        "native_sender_queue_overruns":sending.queue_overruns(),"native_receiver_queue_overruns":receiving.queue_overruns(),
        "shaper_drops_both_directions":shaper_drops.load(Ordering::Relaxed),"maximum_total_budget_wire_mbps":peak_total_budget as f64*8.0/1e6});
    println!(
        "relay measurement before gates: impaired={} link_bytes_per_second={:?} {report}",
        conditions.impaired, conditions.bytes_per_second
    );
    assert!(
        bulk_received >= 65536,
        "reliable bulk made no useful progress"
    );
    assert!(
        samples.len() as u64 * (1000 + overhead) as u64 * 100
            >= demand * 5 * if conditions.impaired { 50 } else { 85 },
        "relay did not sustain the requested media load"
    );
    assert!(
        if conditions.impaired {
            samples.len() as u64 * 100 >= sent * 94
        } else {
            samples.len() as u64 * 1000 >= sent * 995
        },
        "media loss exceeded the case budget"
    );
    assert!(
        percentile(&samples, 95)
            < if conditions.impaired {
                250_000
            } else {
                100_000
            },
        "relay media latency exceeded the case budget"
    );
    workers.abort_all();
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result {
            assert!(error.is_cancelled(), "background task failed: {error}");
        }
    }
    report
}

#[tokio::test]
async fn unreachable_adapters_do_not_starve_a_reachable_lan_candidate() {
    let f = Fixture::new("127.0.0.1").await;
    let sink_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let sink_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut addresses = vec![sink_a.local_addr().unwrap(), sink_b.local_addr().unwrap()]
        .into_iter()
        .map(|address| PeerAddress {
            reliable: address,
            media: address,
        })
        .collect::<Vec<_>>();
    addresses.extend(f.offer.host.direct.clone());
    let mut offer = f.offer.clone();
    offer.host = f
        .host
        .profile()
        .descriptor(offer.host.name.clone(), offer.host.certificate, addresses)
        .unwrap();
    let (host, controller) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            f.host.accept(),
            f.controller.connect_auto(&offer, PERMISSIONS)
        )
    })
    .await
    .expect("third LAN candidate must be tried before either blackhole expires");
    traffic(host.unwrap(), controller.unwrap(), Route::Lan).await;
}

#[tokio::test]
async fn server_observation_identity_failure_never_becomes_route_unavailability() {
    let f = Fixture::open_network_certificate(
        "127.0.0.1",
        "127.0.0.1",
        PERMISSIONS,
        None,
        Some([0x5a; 32]),
        true,
    )
    .await;
    let sink = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut offer = f.offer.clone();
    offer.host = f
        .host
        .profile()
        .descriptor(
            offer.host.name.clone(),
            offer.host.certificate,
            vec![PeerAddress {
                reliable: sink.local_addr().unwrap(),
                media: sink.local_addr().unwrap(),
            }],
        )
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        f.controller.connect_auto(&offer, PERMISSIONS),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            result,
            Err(foldvia_core::peer::PeerError::NetworkRejected(_))
        ),
        "actual pinned observer handshake failure must stay terminal"
    );
    assert!(
        f.host
            .api()
            .poll(&f.host.lease, 0)
            .await
            .unwrap()
            .paths
            .is_empty(),
        "an observer identity failure must not request P2P or relay fallback"
    );
}
#[tokio::test]
async fn candidate_identity_failure_stops_without_requesting_a_different_route() {
    let f = Fixture::new("127.0.0.1").await;
    let mut offer = f.offer.clone();
    offer.host = f
        .host
        .profile()
        .descriptor(
            offer.host.name.clone(),
            rand::random(),
            offer.host.direct.clone(),
        )
        .unwrap();
    let (_, connected) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            f.host.accept(),
            f.controller.connect_auto(&offer, PERMISSIONS)
        )
    })
    .await
    .unwrap();
    assert!(matches!(
        connected,
        Err(foldvia_core::peer::PeerError::Transport(
            foldvia_transport::TransportError::Authentication
        ))
    ));
    assert!(
        f.host
            .api()
            .poll(&f.host.lease, 0)
            .await
            .unwrap()
            .paths
            .is_empty()
    );
}

#[tokio::test]
async fn closing_either_role_releases_direct_and_relay_authorization() {
    for relay in [false, true] {
        for close_host in [false, true] {
            let f = Fixture::new("127.0.0.1").await;
            let (host, controller) = if relay {
                f.controller
                    .api()
                    .post::<_, foldvia_protocol::network::PathPlan>(
                        "session/route",
                        &RouteRequest {
                            credential: f.credential(),
                            route: Route::Relay,
                        },
                    )
                    .await
                    .unwrap();
                let request = f.wait_route(Route::Relay).await;
                tokio::join!(
                    f.host
                        .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host),
                    f.controller
                        .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
                )
            } else {
                tokio::join!(
                    f.host.accept(),
                    f.controller.connect_auto(&f.offer, PERMISSIONS)
                )
            };
            let (host, controller) = (host.unwrap(), controller.unwrap());
            assert!(
                matches!(
                    f.controller
                        .api()
                        .post_empty(
                            "session/host/finish",
                            &HostSessionRequest {
                                lease: f.controller.lease.clone(),
                                session: host.session
                            }
                        )
                        .await,
                    Err(foldvia_core::service::ServiceError::Rejected(401))
                ),
                "a controller lease cannot exercise host authority"
            );
            assert!(matches!(
                f.controller.api().admission(&f.credential()).await.unwrap(),
                Admission::Approved(_)
            ));
            let remaining = if close_host {
                drop(host);
                controller
            } else {
                drop(controller);
                host
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(
                        f.controller.api().admission(&f.credential()).await.unwrap(),
                        Admission::Expired
                    ) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("closed transport must release server authorization and device quota");
            tokio::time::timeout(Duration::from_secs(5), remaining.connection.closed())
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn application_host_routes_through_restricted_nat_and_closes_cleanly() {
    use foldvia_core::{
        Settings,
        application::{self, Command},
        bulk::BulkGate,
        files::FileClient,
    };
    let f = Fixture::open_network(
        "127.0.0.1",
        "127.0.0.1",
        PERMISSIONS,
        Some(wan::Conditions {
            bytes_per_second: None,
            impaired: false,
        }),
    )
    .await;
    let root = f.root.join("application-host");
    let (host, mut state) = application::start(
        root.clone(),
        Settings {
            selected: f.endpoint.clone(),
            ..Default::default()
        },
        "Application relay host".into(),
    );
    let ready = tokio::time::timeout(
        Duration::from_secs(10),
        state.wait_for(|state| state.online && !state.busy),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let mut offer = f
        .controller
        .api()
        .join(
            &JoinRequest {
                controller: f.controller.lease.clone(),
                account_token: f.account.token.clone(),
                target: JoinTarget::Code {
                    number: ready.number,
                    pin: ready.pin,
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
    let request = tokio::time::timeout(
        Duration::from_secs(10),
        state.wait_for(|state| !state.pending.is_empty()),
    )
    .await
    .unwrap()
    .unwrap()
    .pending[0]
        .session;
    host.submit(Command::Decide {
        session: request,
        allow: true,
    })
    .await
    .unwrap();
    // The owned test host signs an unreachable LAN adapter projection. Both
    // actual NAT mappings reject peer traffic, forcing the production router
    // to wake the application host and establish the current-server relay.
    let profile = DeviceProfile::server(&root, &f.endpoint, f.controller.api()).unwrap();
    assert_eq!(profile.identity(), offer.host.identity);
    offer.host = profile
        .descriptor(
            offer.host.name.clone(),
            offer.host.certificate,
            vec![PeerAddress {
                reliable: "[::1]:9".parse().unwrap(),
                media: "[::1]:9".parse().unwrap(),
            }],
        )
        .unwrap();
    let connected = tokio::time::timeout(
        Duration::from_secs(25),
        f.controller.connect_auto(&offer, permissions),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(connected.route(), Route::Relay);
    let id = connected.session;
    tokio::time::timeout(
        Duration::from_secs(10),
        state.wait_for(|state| {
            state
                .sessions
                .iter()
                .any(|session| session.session == id && session.incoming)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let source = root.canonicalize().unwrap().join("relay-source.bin");
    let target = source.with_file_name("relay-download.bin");
    let payload = vec![0x5a; 128 * 1024 + 3];
    tokio::fs::write(&source, &payload).await.unwrap();
    let stream = connected.open_stream(StreamPurpose::Files).await.unwrap();
    let mut files = FileClient::new(stream, Arc::new(BulkGate::quic_only()));
    assert_eq!(
        files
            .download(source.to_str().unwrap().into(), &target)
            .await
            .unwrap(),
        payload.len() as u64
    );
    assert_eq!(tokio::fs::read(&target).await.unwrap(), payload);
    let handle = state
        .borrow()
        .sessions
        .iter()
        .find(|s| s.session == id)
        .unwrap()
        .connection;
    host.submit(Command::Disconnect(handle)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), connected.connection.closed())
        .await
        .unwrap();
    let credential = SessionCredential {
        session: id,
        role: SessionRole::Controller,
        secret: offer.relay_secret,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                f.controller.api().admission(&credential).await.unwrap(),
                Admission::Expired
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    host.shutdown().await.unwrap();
}

async fn app_view(
    state: &mut tokio::sync::watch::Receiver<foldvia_core::application::Snapshot>,
    condition: impl Fn(&foldvia_core::application::Snapshot) -> bool,
) -> foldvia_core::application::Snapshot {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let current = state.borrow_and_update().clone();
            if condition(&current) {
                return current;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("application state timed out: {}", state.borrow().status))
}

#[tokio::test]
async fn managed_relay_recovers_host_registration_with_new_authorization() {
    use foldvia_core::{
        Settings,
        application::{self, Command, FileAction},
        files::TransferPhase,
    };
    let f = Fixture::open_network(
        "127.0.0.1",
        "127.0.0.1",
        PERMISSIONS,
        Some(wan::Conditions {
            bytes_per_second: None,
            impaired: false,
        }),
    )
    .await;
    let settings = Settings {
        selected: f.endpoint.clone(),
        bound_without_confirmation: false,
        ..Default::default()
    };
    let host_root = f.root.join("registration-relay-host");
    let (host, mut hv) = application::start(
        host_root.clone(),
        settings.clone(),
        "Registration relay host".into(),
    );
    let (controller, mut cv) = application::start(
        f.root.join("registration-relay-controller"),
        settings,
        "Registration relay controller".into(),
    );
    app_view(&mut hv, |s| s.online && !s.busy).await;
    app_view(&mut cv, |s| s.online && !s.busy).await;
    *f.wan.as_ref().unwrap().projected_host.lock().unwrap() = Some(Arc::new(
        DeviceProfile::server(&host_root, &f.endpoint, f.controller.api()).unwrap(),
    ));
    for (actor, state) in [(&host, &mut hv), (&controller, &mut cv)] {
        actor
            .submit(Command::Login {
                name: "network-controller".into(),
                password: "network-fixture-password".into(),
                create: false,
                remember: false,
            })
            .await
            .unwrap();
        app_view(state, |s| s.account.is_some() && !s.busy).await;
    }
    let device = hv.borrow().local_device.unwrap();
    controller
        .submit(Command::Connect(JoinTarget::Managed { device }))
        .await
        .unwrap();
    let old = app_view(&mut hv, |s| !s.pending.is_empty()).await.pending[0].session;
    host.submit(Command::Decide {
        session: old,
        allow: true,
    })
    .await
    .unwrap();
    app_view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == old && v.files)
    })
    .await;
    let started = std::time::Instant::now();
    host.submit(Command::Reconnect).await.unwrap();
    let new = app_view(&mut hv, |s| s.pending.iter().any(|v| v.session != old))
        .await
        .pending[0]
        .session;
    assert_ne!(new, old);
    assert!(
        cv.borrow()
            .sessions
            .iter()
            .all(|s| !s.files && !s.clipboard)
    );
    host.submit(Command::Decide {
        session: new,
        allow: true,
    })
    .await
    .unwrap();
    app_view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == new && v.files)
            && s.file_browsers
                .get(&new)
                .is_some_and(|b| !b.busy && b.reply.is_some())
    })
    .await;
    let source = f
        .root
        .canonicalize()
        .unwrap()
        .join("registration-source.bin");
    let target = source.with_file_name("registration-download.bin");
    let payload = vec![0x69; 8192 + 31];
    tokio::fs::write(&source, &payload).await.unwrap();
    controller
        .submit(Command::File {
            session: new,
            action: FileAction::Download {
                remote: source.to_str().unwrap().into(),
                local: target.clone(),
            },
        })
        .await
        .unwrap();
    let done = app_view(&mut cv, |s| {
        s.sessions
            .iter()
            .any(|v| v.session == new && v.transfer.as_ref().is_some_and(|t| !t.active))
    })
    .await;
    let transfer = done
        .sessions
        .iter()
        .find(|s| s.session == new)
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
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let blocked = Settings {
        block_incoming: true,
        ..hv.borrow().settings.clone()
    };
    host.submit(Command::Save(blocked)).await.unwrap();
    app_view(&mut cv, |s| s.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        cv.borrow().sessions.is_empty(),
        "real policy revocation remains terminal"
    );
    let report = serde_json::json!({"scope":"two production application actors; selected-server bootstrap and adaptive paths, host registration refresh, fresh explicit consent, real file, then inbound policy revocation", "restored_and_file_verified_ms":elapsed_ms,"file_bytes":payload.len(),"new_session_id":true,"new_confirmation":true,"policy_revocation_terminal":true,"public_wan_test":false,"gpu_media_test":false});
    let reports =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/server-restart");
    tokio::fs::create_dir_all(&reports).await.unwrap();
    tokio::fs::write(
        reports.join("relay-registration.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();
    println!("{report}");
    controller.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn relay_blackout_preserves_direct_session_and_inflight_writes() {
    use foldvia_core::{
        Settings,
        application::{self, Command, FileAction},
        files::TransferPhase,
    };
    use std::sync::atomic::Ordering;
    let f = Fixture::open_network(
        "127.0.0.1",
        "127.0.0.1",
        PERMISSIONS,
        Some(wan::Conditions {
            bytes_per_second: None,
            impaired: false,
        }),
    )
    .await;
    let settings = Settings {
        selected: f.endpoint.clone(),
        ..Default::default()
    };
    let root = f.root.join("upgrade-host");
    let (host, mut hv) = application::start(root.clone(), settings.clone(), "Upgrade host".into());
    let (controller, mut cv) = application::start(
        f.root.join("upgrade-controller"),
        settings,
        "Upgrade controller".into(),
    );
    let ready = app_view(&mut hv, |s| s.online && !s.busy).await;
    app_view(&mut cv, |s| s.online && !s.busy).await;
    let wan = f.wan.as_ref().unwrap();
    *wan.projected_host.lock().unwrap() = Some(Arc::new(
        DeviceProfile::server(&root, &f.endpoint, f.controller.api()).unwrap(),
    ));
    controller
        .submit(Command::Login {
            name: "network-controller".into(),
            password: "network-fixture-password".into(),
            create: false,
            remember: false,
        })
        .await
        .unwrap();
    app_view(&mut cv, |s| s.account.is_some() && !s.busy).await;
    controller
        .submit(Command::Connect(JoinTarget::Code {
            number: ready.number,
            pin: ready.pin,
        }))
        .await
        .unwrap();
    let id = app_view(&mut hv, |s| !s.pending.is_empty()).await.pending[0].session;
    host.submit(Command::Decide {
        session: id,
        allow: true,
    })
    .await
    .unwrap();
    let initial = app_view(&mut cv, |s| {
        s.sessions.iter().any(|v| v.session == id && v.files)
            && s.file_browsers.get(&id).is_some_and(|b| !b.busy)
    })
    .await;
    let connection = initial
        .sessions
        .iter()
        .find(|v| v.session == id)
        .unwrap()
        .connection;
    let source = root.canonicalize().unwrap().join("owned-upload.bin");
    let target = source.with_file_name("one-committed-copy.bin");
    let payload = vec![0x6d; 128 * 1024 + 3];
    tokio::fs::write(&source, &payload).await.unwrap();
    // This shaper only cuts current-server traffic. Newly validated peer paths
    // are intentionally independent of it; the logical session must survive.
    wan.enabled.store(false, Ordering::Release);
    controller
        .submit(Command::File {
            session: id,
            action: FileAction::Upload {
                local: source,
                remote: target.to_str().unwrap().into(),
            },
        })
        .await
        .unwrap();
    let done = app_view(&mut cv, |s| {
        s.sessions
            .iter()
            .any(|v| v.session == id && v.transfer.as_ref().is_some_and(|t| !t.active))
    })
    .await;
    let session = done.sessions.iter().find(|v| v.session == id).unwrap();
    assert_eq!(session.connection, connection);
    assert_eq!(
        session.transfer.as_ref().unwrap().progress.phase,
        TransferPhase::Completed,
        "{:?}",
        session.transfer.as_ref().unwrap().error
    );
    assert_eq!(tokio::fs::read(&target).await.unwrap(), payload);
    assert!(
        hv.borrow().pending.is_empty(),
        "changing path must not request new consent"
    );
    wan.enabled.store(true, Ordering::Release);
    controller
        .submit(Command::Disconnect(connection))
        .await
        .unwrap();
    app_view(&mut cv, |s| s.sessions.is_empty()).await;
    app_view(&mut hv, |s| s.sessions.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(hv.borrow().pending.is_empty());
    assert!(cv.borrow().sessions.is_empty());
    host.shutdown().await.unwrap();
    controller.shutdown().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires an interactive Windows desktop and an available H.264 decoder for the real controller video runtime"]
async fn desktop_control_reauthorizes_after_network_loss_and_stops_on_video_stop() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("foldvia_core=debug,foldvia_transport=debug,foldvia_server=debug")
        .with_test_writer()
        .try_init();
    use foldvia_core::{
        Settings,
        application::{self, Command},
    };
    use foldvia_protocol::video::VideoControl;
    let f = Fixture::new("127.0.0.1").await;
    let (controller, mut state) = application::start(
        f.root.join("desktop-recovery-controller"),
        Settings {
            selected: f.endpoint.clone(),
            ..Default::default()
        },
        "Desktop recovery controller".into(),
    );
    app_view(&mut state, |state| state.online && !state.busy).await;
    controller
        .submit(Command::Login {
            name: "network-controller".into(),
            password: "network-fixture-password".into(),
            create: false,
            remember: false,
        })
        .await
        .unwrap();
    let ready = app_view(&mut state, |state| state.account.is_some() && !state.busy).await;
    let registration = f.host.registration().unwrap();
    controller
        .submit(Command::View(JoinTarget::Code {
            number: registration.number,
            pin: registration.pin,
        }))
        .await
        .unwrap();
    let mut previous = None;
    for interrupted in [true, false] {
        let offer = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some(offer) = f
                    .host
                    .api()
                    .poll(&f.host.lease, 0)
                    .await
                    .unwrap()
                    .offers
                    .into_iter()
                    .find(|offer| {
                        Some(offer.controller.identity) == ready.local_device
                            && Some(offer.authorization.grant.session) != previous
                    })
                {
                    break offer;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("fresh desktop authorization must require host consent");
        let id = offer.authorization.grant.session;
        assert_ne!(Some(id), previous);
        f.host
            .api()
            .decide(&f.host.lease, &offer, Some(PERMISSIONS))
            .await
            .unwrap();
        let mut peer = tokio::time::timeout(Duration::from_secs(12), f.host.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peer.session, id);
        assert_eq!(peer.permissions(), PERMISSIONS);
        let mut control = peer.take_control().unwrap();
        let request = tokio::time::timeout(
            Duration::from_secs(3),
            control.receiver.receive_json::<VideoControl>(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(request, VideoControl::Capabilities {decoders, cursors} if !decoders.is_empty() && !cursors.is_empty())
        );
        let request = tokio::time::timeout(
            Duration::from_secs(3),
            control.receiver.receive_json::<VideoControl>(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(request, VideoControl::Start(_)));
        // No format is sent: the actual controller video runtime initializes
        // its executor but never captures pixels, opens a viewer or injects input.
        app_view(&mut state, |state| {
            state.sessions.iter().any(|s| s.session == id && s.desktop)
        })
        .await;
        if interrupted {
            peer.connection.close(
                foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into(),
                b"owned desktop route unavailable",
            );
            app_view(&mut state, |state| {
                state.sessions.iter().any(|s| {
                    s.session == id && s.media.contains("连接中断") && !s.files && !s.clipboard
                })
            })
            .await;
        } else {
            control.sender.send_json(&VideoControl::Stop).await.unwrap();
            app_view(&mut state, |state| state.sessions.is_empty()).await;
            tokio::time::timeout(Duration::from_secs(3), peer.connection.closed())
                .await
                .unwrap();
        }
        previous = Some(id);
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(state.borrow().sessions.is_empty());
    assert!(
        f.host
            .api()
            .poll(&f.host.lease, 0)
            .await
            .unwrap()
            .offers
            .into_iter()
            .all(|offer| Some(offer.controller.identity) != ready.local_device)
    );
    controller.shutdown().await.unwrap();
}

#[tokio::test]
async fn resetting_auxiliary_stream_preserves_relay_control_media_and_new_streams() {
    let f = Fixture::new("127.0.0.1").await;
    f.controller
        .api()
        .post::<_, foldvia_protocol::network::PathPlan>(
            "session/route",
            &RouteRequest {
                credential: f.credential(),
                route: Route::Relay,
            },
        )
        .await
        .unwrap();
    let request = f.wait_route(Route::Relay).await;
    let (host, controller) = tokio::join!(
        f.host
            .connect_relay(&request.offer, PERMISSIONS, SessionRole::Host),
        f.controller
            .connect_relay(&f.offer, PERMISSIONS, SessionRole::Controller)
    );
    let (host, controller) = (host.unwrap(), controller.unwrap());
    let (client, server) = tokio::join!(
        controller.open_stream(StreamPurpose::Files),
        host.accept_stream(StreamPurpose::Files)
    );
    let (mut client, server) = (client.unwrap(), server.unwrap());
    client.abort();
    drop(client);
    drop(server);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        host.connection.close_reason().is_none() && controller.connection.close_reason().is_none(),
        "ending one auxiliary stream must not close its shared session"
    );
    traffic(host, controller, Route::Relay).await;
}
