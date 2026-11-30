//! Real API/lease/consent/dual-plane setup for feature and adversarial tests.
use foldvia_core::{
    ServerEndpoint,
    identity::DeviceProfile,
    peer::{ConnectedPeer, PeerNode},
    service::ServiceClient,
};
use foldvia_protocol::{Permissions, signaling::*};
use foldvia_server::{AppState, Store, router};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
pub struct Pair {
    pub host: Arc<PeerNode>,
    pub controller: Arc<PeerNode>,
    pub host_peer: Arc<ConnectedPeer>,
    pub controller_peer: Arc<ConnectedPeer>,
    pub offer: SessionOffer,
    pub root: PathBuf,
    server: tokio::task::JoinHandle<()>,
}
impl Pair {
    pub async fn open(permissions: Permissions) -> Self {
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
            .join("../../verification/clipboard")
            .join(hex::encode(rand::random::<[u8; 8]>()));
        let h = DeviceProfile::server(&root.join("host"), &endpoint, &api).unwrap();
        let c = DeviceProfile::server(&root.join("controller"), &endpoint, &api).unwrap();
        let host = Arc::new(
            PeerNode::start(
                api.clone(),
                h,
                "Clipboard host".into(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .await
            .unwrap(),
        );
        let controller = Arc::new(
            PeerNode::start(
                api.clone(),
                c,
                "Clipboard controller".into(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .await
            .unwrap(),
        );
        let account = api
            .login(
                &AccountLogin {
                    name: "clipboard-controller".into(),
                    password: "clipboard-fixture-password".into(),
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
        let mut candidate = offer.host.direct[0].clone();
        if !permissions.needs_media() {
            // Non-media sessions deliberately get an unreachable UDP-media
            // endpoint. Their authenticated QUIC path must remain sufficient.
            candidate.media = "127.0.0.2:9".parse().unwrap();
        }
        let (h, c) = tokio::join!(
            host.accept(),
            controller.connect_direct(&offer, permissions, &candidate)
        );
        Self {
            host,
            controller,
            host_peer: Arc::new(h.unwrap()),
            controller_peer: Arc::new(c.unwrap()),
            offer,
            root: root.canonicalize().unwrap(),
            server,
        }
    }
}
impl Drop for Pair {
    fn drop(&mut self) {
        self.host.shutdown();
        self.controller.shutdown();
        self.server.abort();
    }
}
