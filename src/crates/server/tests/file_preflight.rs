#[path = "support/peer.rs"]
mod support;
use foldvia_core::{
    bulk::BulkGate,
    files::{FileClient, FileError, FileService},
};
use foldvia_protocol::{
    Permissions,
    files::{FileCommand, FileReply},
    signaling::StreamPurpose,
};
use std::{sync::Arc, time::Duration};
#[tokio::test]
async fn existing_local_destination_is_rejected_before_any_remote_request() {
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let pair = support::Pair::open(permissions).await;
    assert_eq!(
        pair.offer.authorization.grant.session,
        pair.controller_peer.session
    );
    let (host, controller) = tokio::join!(
        pair.host_peer.accept_stream(StreamPurpose::Files),
        pair.controller_peer.open_stream(StreamPurpose::Files)
    );
    let serving = tokio::spawn(FileService::default().serve(
        host.unwrap(),
        permissions,
        Arc::new(BulkGate::quic_only()),
    ));
    let mut client = FileClient::new(controller.unwrap(), Arc::new(BulkGate::quic_only()));
    let existing = pair.root.join("existing-local.bin");
    tokio::fs::write(&existing, b"must stay unchanged")
        .await
        .unwrap();
    let error = client
        .download("this-remote-source-must-never-be-opened".into(), &existing)
        .await
        .unwrap_err();
    assert!(matches!(error,FileError::Io(ref e) if e.kind()==std::io::ErrorKind::AlreadyExists));
    assert_eq!(
        tokio::fs::read(&existing).await.unwrap(),
        b"must stay unchanged"
    );
    assert!(matches!(
        client.command(&FileCommand::Roots).await.unwrap(),
        FileReply::Roots { .. }
    ));
    pair.controller_peer
        .connection
        .close(0u32.into(), b"test complete");
    let _ = tokio::time::timeout(Duration::from_secs(2), serving)
        .await
        .unwrap()
        .unwrap();
}
