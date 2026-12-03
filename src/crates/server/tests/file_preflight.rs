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
async fn desktop_drop_uses_the_local_leaf_and_existing_atomic_upload() {
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let pair = support::Pair::open(permissions).await;
    let (host, controller) = tokio::join!(
        pair.host_peer.accept_stream(StreamPurpose::Files),
        pair.controller_peer.open_stream(StreamPurpose::Files)
    );
    let destination = pair.root.join("synthetic-desktop");
    tokio::fs::create_dir(&destination).await.unwrap();
    let remote = destination.to_str().unwrap().to_owned();
    let serving = tokio::spawn(async move {
        let mut stream = host.unwrap();
        let bytes = stream.receiver.receive().await.unwrap();
        assert!(matches!(
            foldvia_protocol::files::decode::<FileCommand>(&bytes).unwrap(),
            FileCommand::Desktop
        ));
        stream
            .sender
            .send(&foldvia_protocol::files::encode(&FileReply::Desktop { path: remote }).unwrap())
            .await
            .unwrap();
        FileService::default()
            .serve(stream, permissions, Arc::new(BulkGate::quic_only()))
            .await
    });
    let source = pair.root.join("本机选择.bin");
    tokio::fs::write(&source, b"owned desktop-drop payload")
        .await
        .unwrap();
    let mut client = FileClient::new(controller.unwrap(), Arc::new(BulkGate::quic_only()));
    client
        .upload_to_desktop_monitored(&source, &Default::default())
        .await
        .unwrap();
    let uploaded = destination.join(source.file_name().unwrap());
    assert_eq!(
        tokio::fs::read(&uploaded).await.unwrap(),
        b"owned desktop-drop payload"
    );
    assert!(
        client
            .upload(&source, uploaded.to_str().unwrap().into())
            .await
            .is_err()
    );
    assert_eq!(
        tokio::fs::read(&uploaded).await.unwrap(),
        b"owned desktop-drop payload"
    );
    pair.controller_peer
        .connection
        .close(0u32.into(), b"complete");
    let _ = serving.await.unwrap();
}
#[tokio::test]
async fn desktop_drop_cancellation_also_interrupts_directory_resolution() {
    let pair = support::Pair::open(Permissions {
        files: true,
        ..Default::default()
    })
    .await;
    let (host, controller) = tokio::join!(
        pair.host_peer.accept_stream(StreamPurpose::Files),
        pair.controller_peer.open_stream(StreamPurpose::Files)
    );
    let mut host = host.unwrap();
    let mut client = FileClient::new(controller.unwrap(), Arc::new(BulkGate::quic_only()));
    let transfer = foldvia_core::files::Transfer::default();
    let cancel = transfer.clone();
    let request = async {
        host.receiver.receive().await.unwrap();
        assert!(cancel.cancel());
    };
    let source = pair.root.join("not-opened.bin");
    let upload = client.upload_to_desktop_monitored(&source, &transfer);
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(upload, request)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(FileError::Cancelled)));
}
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
