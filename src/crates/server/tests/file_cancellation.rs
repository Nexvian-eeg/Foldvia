#[path = "support/peer.rs"]
mod support;
use foldvia_core::{
    bulk::{BulkGate, BulkRate},
    files::{FileClient, FileError, FileService, Transfer, TransferPhase},
};
use foldvia_protocol::{
    Permissions,
    files::{FileCommand, FileReply, decode, encode},
    signaling::StreamPurpose,
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::task::JoinSet;

async fn progress(t: &Transfer) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let p = t.progress();
            assert!(!p.phase.finished(), "premature transfer end: {p:?}");
            if p.processed > 0 && p.processed < p.total.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}
async fn clean(path: &Path, destination: &Path) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let names = std::fs::read_dir(path)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            if names.iter().all(|n| !n.starts_with(".foldvia-")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!destination.exists());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_upload_download_cancel_cleanup_and_reuse_connection() {
    let permissions = Permissions {
        files: true,
        ..Default::default()
    };
    let pair = support::Pair::open(permissions).await;
    assert_eq!(
        pair.offer.authorization.grant.session,
        pair.controller_peer.session
    );
    let host = pair.host_peer.clone();
    let host_gate = Arc::new(BulkGate::quic_only());
    host_gate.update(BulkRate::Limited(128 * 1024)).unwrap();
    let budget = host_gate.clone();
    let serving = tokio::spawn(async move {
        let mut jobs = JoinSet::new();
        loop {
            tokio::select! {
                stream=host.accept_stream(StreamPurpose::Files)=>{
                    let stream=stream.unwrap();let gate=budget.clone();
                    jobs.spawn(async move {let _=FileService::default().serve(stream,permissions,gate).await;});
                }
                _=jobs.join_next(),if !jobs.is_empty()=>{}
            }
        }
    });
    let source = pair.root.join("source.bin");
    let bytes = vec![0x75; 4 * 1024 * 1024 + 3];
    tokio::fs::write(&source, &bytes).await.unwrap();
    let upload = pair.root.join("cancelled-upload.bin");
    let upload_gate = Arc::new(BulkGate::quic_only());
    upload_gate.update(BulkRate::Limited(128 * 1024)).unwrap();
    let transfer = Transfer::default();
    let state = transfer.clone();
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        upload_gate.clone(),
    );
    let from = source.clone();
    let target = upload.clone();
    let job = tokio::spawn(async move {
        client
            .upload_monitored(&from, target.to_str().unwrap().into(), &state)
            .await
    });
    progress(&transfer).await;
    // A separate metadata stream must remain usable while a transfer is paced.
    let mut browser = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    assert!(matches!(
        browser.command(&FileCommand::Roots).await.unwrap(),
        FileReply::Roots { .. }
    ));
    let start = std::time::Instant::now();
    assert!(transfer.cancel());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), job)
            .await
            .unwrap()
            .unwrap(),
        Err(FileError::Cancelled)
    ));
    assert_eq!(transfer.progress().phase, TransferPhase::Cancelled);
    clean(&pair.root, &upload).await;
    println!("upload cancellation and cleanup: {:?}", start.elapsed());

    let download = pair.root.join("cancelled-download.bin");
    let transfer = Transfer::default();
    let state = transfer.clone();
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    let from = source.to_str().unwrap().to_string();
    let target = download.clone();
    let job = tokio::spawn(async move { client.download_monitored(from, &target, &state).await });
    progress(&transfer).await;
    assert!(transfer.cancel());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), job)
            .await
            .unwrap()
            .unwrap(),
        Err(FileError::Cancelled)
    ));
    clean(&pair.root, &download).await;

    // Existing remote targets must be rejected before any paced file body.
    upload_gate.update(BulkRate::Paused).unwrap();
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        upload_gate,
    );
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            client.upload(&source, source.to_str().unwrap().into())
        )
        .await
        .unwrap(),
        Err(FileError::Remote(_))
    ));
    assert_eq!(tokio::fs::read(&source).await.unwrap(), bytes);
    drop(client);

    let empty = pair.root.join("empty.bin");
    tokio::fs::write(&empty, []).await.unwrap();
    let remote = pair.root.join("empty-remote.bin");
    let copied = pair.root.join("empty-local.bin");
    let state = Transfer::default();
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    assert_eq!(
        client
            .upload_monitored(&empty, remote.to_str().unwrap().into(), &state)
            .await
            .unwrap(),
        0
    );
    assert_eq!(state.progress().total, Some(0));
    assert_eq!(state.progress().phase, TransferPhase::Completed);
    assert!(!state.cancel());
    let state = Transfer::default();
    assert_eq!(
        client
            .download_monitored(remote.to_str().unwrap().into(), &copied, &state)
            .await
            .unwrap(),
        0
    );
    assert_eq!(tokio::fs::metadata(copied).await.unwrap().len(), 0);
    assert!(pair.controller_peer.connection.close_reason().is_none());
    assert!(matches!(
        browser.command(&FileCommand::Roots).await.unwrap(),
        FileReply::Roots { .. }
    ));
    serving.abort();
}

#[tokio::test]
async fn wrong_reply_and_lost_commit_ack_are_explicit() {
    let pair = support::Pair::open(Permissions {
        files: true,
        ..Default::default()
    })
    .await;
    assert_eq!(
        pair.offer.authorization.grant.session,
        pair.controller_peer.session
    );
    let host = pair.host_peer.clone();
    let adversary = tokio::spawn(async move {
        let mut stream = host.accept_stream(StreamPurpose::Files).await.unwrap();
        let request: FileCommand = decode(&stream.receiver.receive().await.unwrap()).unwrap();
        assert!(matches!(request, FileCommand::Roots));
        stream
            .sender
            .send(
                &encode(&FileReply::Directory {
                    path: "wrong".into(),
                    entries: vec![],
                    cursor: None,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        // Keep the endpoint alive until the response is consumed.
        let _ = stream.receiver.receive().await;
    });
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    assert!(matches!(
        client.command(&FileCommand::Roots).await,
        Err(FileError::Protocol)
    ));
    drop(client);
    adversary.await.unwrap();
    let empty = pair.root.join("empty.bin");
    tokio::fs::write(&empty, []).await.unwrap();
    let target = pair.root.join("actually-committed.bin");
    let saved = target.clone();
    let host = pair.host_peer.clone();
    let adversary = tokio::spawn(async move {
        let mut stream = host.accept_stream(StreamPurpose::Files).await.unwrap();
        let request: FileCommand = decode(&stream.receiver.receive().await.unwrap()).unwrap();
        assert!(matches!(request, FileCommand::Upload { bytes: 0, .. }));
        stream
            .sender
            .send(&encode(&FileReply::Ready { bytes: 0 }).unwrap())
            .await
            .unwrap();
        let request: FileCommand = decode(&stream.receiver.receive().await.unwrap()).unwrap();
        assert!(matches!(request, FileCommand::Commit { .. }));
        tokio::fs::write(saved, []).await.unwrap();
        stream.abort();
    });
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    let state = Transfer::default();
    assert!(matches!(
        client
            .upload_monitored(&empty, target.to_str().unwrap().into(), &state)
            .await,
        Err(FileError::CommitUncertain(_))
    ));
    adversary.await.unwrap();
    assert!(target.exists());
    assert!(!state.cancel());
    assert!(pair.controller_peer.connection.close_reason().is_none());
}

#[tokio::test]
async fn cancellation_is_denied_after_commit_while_waiting_for_the_real_ack() {
    let pair = support::Pair::open(Permissions {
        files: true,
        ..Default::default()
    })
    .await;
    assert_eq!(
        pair.offer.authorization.grant.session,
        pair.controller_peer.session
    );
    let empty = pair.root.join("empty-commit.bin");
    tokio::fs::write(&empty, []).await.unwrap();
    let target = pair.root.join("committed-before-ack.bin");
    let saved = target.clone();
    let (committed, seen) = tokio::sync::oneshot::channel();
    let (release, ack) = tokio::sync::oneshot::channel();
    let host = pair.host_peer.clone();
    let serving = tokio::spawn(async move {
        let mut stream = host.accept_stream(StreamPurpose::Files).await.unwrap();
        assert!(matches!(
            decode::<FileCommand>(&stream.receiver.receive().await.unwrap()).unwrap(),
            FileCommand::Upload { bytes: 0, .. }
        ));
        stream
            .sender
            .send(&encode(&FileReply::Ready { bytes: 0 }).unwrap())
            .await
            .unwrap();
        let FileCommand::Commit { sha256 } =
            decode(&stream.receiver.receive().await.unwrap()).unwrap()
        else {
            panic!("expected commit")
        };
        tokio::fs::write(saved, []).await.unwrap();
        committed.send(()).unwrap();
        ack.await.unwrap();
        stream
            .sender
            .send(&encode(&FileReply::Complete { bytes: 0, sha256 }).unwrap())
            .await
            .unwrap();
        let _ = stream.receiver.receive().await;
    });
    let mut client = FileClient::new(
        pair.controller_peer
            .open_stream(StreamPurpose::Files)
            .await
            .unwrap(),
        Arc::new(BulkGate::quic_only()),
    );
    let state = Transfer::default();
    let executing = state.clone();
    let destination = target.to_str().unwrap().to_string();
    let task = tokio::spawn(async move {
        client
            .upload_monitored(&empty, destination, &executing)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), seen)
        .await
        .unwrap()
        .unwrap();
    assert!(target.exists());
    assert_eq!(state.progress().phase, TransferPhase::Committing);
    assert!(!state.cancel());
    assert_eq!(state.progress().phase, TransferPhase::Committing);
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(state.progress().phase, TransferPhase::Completed);
    serving.await.unwrap();
}
