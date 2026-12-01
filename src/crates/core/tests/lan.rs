use foldvia_core::{
    identity::DeviceProfile,
    lan::{Candidate, LanNode},
    peer::ConnectedPeer,
};
use foldvia_protocol::{Permissions, Route, signaling::StreamPurpose};
use foldvia_transport::udp::Purpose;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

struct Node {
    _root: tempfile::TempDir,
    node: Arc<LanNode>,
    consent: mpsc::Receiver<foldvia_core::lan::Consent>,
}
async fn node(port: u16, name: &str) -> Node {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../verification/lan");
    std::fs::create_dir_all(&path).unwrap();
    let root = tempfile::tempdir_in(path).unwrap();
    let profile = DeviceProfile::lan(root.path()).unwrap();
    let (tx, consent) = mpsc::channel(16);
    let node = LanNode::start(
        profile,
        name.into(),
        "127.0.0.1:0".parse().unwrap(),
        port,
        false,
        tx,
    )
    .await
    .unwrap();
    Node {
        _root: root,
        node,
        consent,
    }
}
fn port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn candidate(host: &LanNode) -> Candidate {
    Candidate {
        identity: host.io.descriptor.identity,
        certificate: host.io.descriptor.certificate,
        address: host.io.descriptor.direct[0].clone(),
    }
}
fn pin(host: &LanNode) -> Zeroizing<String> {
    host.credentials().borrow().pin.clone()
}
const FILES: Permissions = Permissions {
    control: false,
    files: true,
    clipboard: false,
    audio: false,
};
async fn pair(
    host: &mut Node,
    client: &Node,
    permissions: Permissions,
) -> (ConnectedPeer, ConnectedPeer) {
    let h = host.node.clone();
    let accept = tokio::spawn(async move { h.authorize_incoming(h.incoming().await?).await });
    let c = client.node.clone();
    let address = candidate(&host.node);
    let number = host.node.number.clone();
    let pin = pin(&host.node);
    let connect = tokio::spawn(async move { c.connect(&address, number, pin, permissions).await });
    let request = tokio::time::timeout(Duration::from_secs(10), host.consent.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.peer.identity, client.node.io.descriptor.identity);
    assert_eq!(request.permissions, permissions);
    host.node.set_blocked(false); // Saving unrelated settings must not cancel consent.
    request.decision.send(Some(request.permissions)).unwrap();
    let (host, client) = (accept.await.unwrap(), connect.await.unwrap());
    assert!(
        host.is_ok() && client.is_ok(),
        "host={:?}; client={:?}",
        host.as_ref().err(),
        client.as_ref().err()
    );
    (host.unwrap(), client.unwrap())
}
#[tokio::test]
async fn independent_lan_discovery_consent_and_both_planes() {
    let port = port();
    let mut host = node(port, "LAN host").await;
    let client = node(port, "LAN controller").await;
    let discovered = client.node.discover(&host.node.number).await.unwrap();
    assert!(
        discovered
            .iter()
            .any(|c| c.identity == host.node.io.descriptor.identity)
    );
    let (mut h, mut c) = pair(
        &mut host,
        &client,
        Permissions {
            control: true,
            ..FILES
        },
    )
    .await;
    assert_eq!(c.route(), Route::Lan);
    assert_eq!(h.session, c.session);
    let mut hs = h.take_control().unwrap();
    let mut cs = c.take_control().unwrap();
    cs.sender
        .send_json(&"LAN authenticated control")
        .await
        .unwrap();
    assert_eq!(
        hs.receiver.receive_json::<String>().await.unwrap(),
        "LAN authenticated control"
    );
    let mut incoming = c.take_media_receiver().unwrap();
    h.media()
        .unwrap()
        .send(Purpose::Media, b"native UDP frame")
        .await
        .unwrap();
    let packet = tokio::time::timeout(Duration::from_secs(2), incoming.receive())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(packet.data.as_ref(), b"native UDP frame");
    let (controller, host) = tokio::join!(
        c.open_stream(StreamPurpose::Files),
        h.accept_stream(StreamPurpose::Files)
    );
    let mut controller = controller.unwrap();
    let mut host = host.unwrap();
    controller
        .sender
        .send_json(&"independent E2E file channel")
        .await
        .unwrap();
    assert_eq!(
        host.receiver.receive_json::<String>().await.unwrap(),
        "independent E2E file channel"
    );
}
#[tokio::test]
async fn wrong_pin_denial_rotation_and_block_fail_closed() {
    let port = port();
    let mut host = node(port, "host").await;
    let client = node(port, "controller").await;
    let old = pin(&host.node);
    let wrong = if old.as_str() == "000000" {
        "111111"
    } else {
        "000000"
    };
    let h = host.node.clone();
    let accept = tokio::spawn(async move { h.authorize_incoming(h.incoming().await?).await });
    assert!(
        client
            .node
            .connect(
                &candidate(&host.node),
                host.node.number.clone(),
                Zeroizing::new(wrong.into()),
                FILES
            )
            .await
            .is_err()
    );
    assert!(accept.await.unwrap().is_err());
    assert!(host.consent.try_recv().is_err());
    let h = host.node.clone();
    let accept = tokio::spawn(async move { h.authorize_incoming(h.incoming().await?).await });
    let c = client.node.clone();
    let address = candidate(&host.node);
    let number = host.node.number.clone();
    let secret = old.clone();
    let connect = tokio::spawn(async move { c.connect(&address, number, secret, FILES).await });
    let request = host.consent.recv().await.unwrap();
    host.node.rotate().await.unwrap();
    assert!(accept.await.unwrap().is_err());
    assert!(connect.await.unwrap().is_err());
    assert!(request.decision.is_closed());
    let (h, c) = pair(&mut host, &client, FILES).await;
    host.node.set_blocked(true);
    host.node.set_blocked(false); // A rapid unblock must never resurrect the old session.
    tokio::time::timeout(Duration::from_secs(2), c.connection.closed())
        .await
        .unwrap();
    assert!(h.connection.close_reason().is_some());
}
