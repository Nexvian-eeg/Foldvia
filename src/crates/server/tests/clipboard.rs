#[path = "support/peer.rs"]
mod support;
use foldvia_core::{
    bulk::{BulkGate, BulkRate},
    clipboard::{self, SendText},
    files::{FileClient, FileService},
};
use foldvia_protocol::{
    Permissions,
    clipboard::{MAX_TEXT_BYTES, Record},
    signaling::*,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use support::Pair;
use tokio::sync::{mpsc, oneshot};
fn permissions() -> Permissions {
    Permissions {
        clipboard: true,
        files: true,
        ..Default::default()
    }
}
#[tokio::test]
async fn purpose_specific_noise_keys_and_duplicate_clipboard_are_rejected() {
    let p = Pair::open(permissions()).await;
    let (mut tx, rx) = p.controller_peer.connection.open_bi().await.unwrap();
    foldvia_transport::write_control(
        &mut tx,
        &SessionHello {
            authorization: p.offer.authorization.clone(),
            purpose: StreamPurpose::Files,
            permissions: permissions(),
            peer: p.controller.descriptor.clone(),
        },
    )
    .await
    .unwrap();
    let grant = p
        .offer
        .verify(
            p.controller.api().signing_key(),
            p.controller.api().server(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    let wrong = tokio::time::timeout(
        Duration::from_secs(2),
        foldvia_transport::records::handshake(
            tx,
            rx,
            p.controller.profile().noise(),
            &grant,
            SessionRole::Controller,
            permissions(),
            StreamPurpose::Clipboard,
        ),
    )
    .await
    .unwrap();
    assert!(wrong.is_err());
    tokio::time::timeout(
        Duration::from_secs(2),
        p.controller_peer.connection.closed(),
    )
    .await
    .unwrap();
    let p = Pair::open(permissions()).await;
    let (h, c) = tokio::join!(
        p.host_peer.accept_stream(StreamPurpose::Clipboard),
        p.controller_peer.open_stream(StreamPurpose::Clipboard)
    );
    let (_h, _c) = (h.unwrap(), c.unwrap());
    let _second = p
        .controller_peer
        .open_stream(StreamPurpose::Clipboard)
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        p.controller_peer.connection.closed(),
    )
    .await
    .unwrap();
}
#[tokio::test]
async fn independent_stream_dispatch_duplex_unicode_and_delivery_receipts() {
    tokio::time::timeout(Duration::from_secs(20),async {
        let p=Pair::open(permissions()).await;
        assert!(p.host_peer.media().is_err() && p.controller_peer.media().is_err());
        // Keep the file consumer waiting while clipboard is opened FIRST.
        // A feature-local accept_bi would steal that stream or deadlock here.
        let (host_file,(client_clip,client_file))=tokio::join!(
            p.host_peer.accept_stream(StreamPurpose::Files),
            async {let clip=p.controller_peer.open_stream(StreamPurpose::Clipboard).await.unwrap();let file=p.controller_peer.open_stream(StreamPurpose::Files).await.unwrap();(clip,file)}
        );
        let host_clip=p.host_peer.accept_stream(StreamPurpose::Clipboard).await.unwrap();
        let host_gate=Arc::new(BulkGate::quic_only());
        let client_gate=Arc::new(BulkGate::quic_only());
        host_gate.update(BulkRate::Limited(512_000)).unwrap();client_gate.update(BulkRate::Limited(512_000)).unwrap();
        let file_job=tokio::spawn(FileService::default().serve(host_file.unwrap(),permissions(),host_gate.clone()));
        let mut files=FileClient::new(client_file,client_gate.clone());
        let (hs,hr)=mpsc::channel(1);let (cs,cr)=mpsc::channel(1);
        let (hi,mut hrecv)=mpsc::channel(1);let (ci,mut crecv)=mpsc::channel(1);
        let host_job=tokio::spawn(clipboard::run(p.host_peer.clone(),host_clip,hr,hi,host_gate));
        let client_job=tokio::spawn(clipboard::run(p.controller_peer.clone(),client_clip,cr,ci,client_gate));
        let pattern="中文😀x";let maximum=format!("{}{}",pattern.repeat(MAX_TEXT_BYTES/pattern.len()),"x".repeat(MAX_TEXT_BYTES%pattern.len()));
        let reverse="反方向\r\n🦀".repeat(4000);
        let payload=vec![0x55;256*1024+17];let source=p.root.join("payload.bin");let target=p.root.join("uploaded.bin");tokio::fs::write(&source,&payload).await.unwrap();
        let started=Instant::now();
        let transfer=async {
            let (hd,mut hdone)=oneshot::channel();let (cd,mut cdone)=oneshot::channel();
            hs.send(SendText{text:zeroize::Zeroizing::new(reverse.clone()),completed:hd}).await.unwrap();
            cs.send(SendText{text:zeroize::Zeroizing::new(maximum.clone()),completed:cd}).await.unwrap();
            let h=hrecv.recv().await.unwrap();let c=crecv.recv().await.unwrap();
            assert_eq!(h.id,1);assert_eq!(c.id,1);assert_eq!(*h.text,maximum);assert_eq!(*c.text,reverse);
            assert!(matches!(hdone.try_recv(),Err(oneshot::error::TryRecvError::Empty)));
            assert!(matches!(cdone.try_recv(),Err(oneshot::error::TryRecvError::Empty)));
            h.stored.send(()).unwrap();c.stored.send(()).unwrap();
            hdone.await.unwrap().unwrap();cdone.await.unwrap().unwrap();
            let (done,ack)=oneshot::channel();cs.send(SendText{text:zeroize::Zeroizing::new("second".into()),completed:done}).await.unwrap();
            let next=hrecv.recv().await.unwrap();assert_eq!(next.id,2);assert_eq!(*next.text,"second");next.stored.send(()).unwrap();ack.await.unwrap().unwrap();
        };
        let file=async {assert_eq!(files.upload(&source,target.to_str().unwrap().into()).await.unwrap(),payload.len() as u64);assert_eq!(tokio::fs::read(&target).await.unwrap(),payload);};
        tokio::join!(transfer,file);
        println!("authenticated file/clipboard dispatch, simultaneous {} + {} byte Unicode transfers, receipts and 256 KiB file: {:.3} s",maximum.len(),reverse.len(),started.elapsed().as_secs_f64());
        p.controller_peer.connection.close(0u32.into(),b"test complete");
        host_job.await.unwrap().unwrap();client_job.await.unwrap().unwrap();let _=file_job.await.unwrap();
    }).await.unwrap();
}
#[tokio::test]
async fn denied_purpose_and_stalled_handshake_do_not_cross_authorization() {
    let p = Pair::open(Permissions {
        files: true,
        ..Default::default()
    })
    .await;
    assert!(
        p.controller_peer
            .open_stream(StreamPurpose::Clipboard)
            .await
            .is_err()
    );
    assert!(p.host_peer.open_stream(StreamPurpose::Files).await.is_err());
    assert!(
        p.controller_peer
            .accept_stream(StreamPurpose::Files)
            .await
            .is_err()
    );
    let (_stalled_tx, _stalled_rx) = p.controller_peer.connection.open_bi().await.unwrap();
    // Quinn only exposes a locally opened stream after its first byte.
    let mut stalled_tx = _stalled_tx;
    tokio::io::AsyncWriteExt::write_all(&mut stalled_tx, &[0])
        .await
        .unwrap();
    let (h, c) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            p.host_peer.accept_stream(StreamPurpose::Files),
            p.controller_peer.open_stream(StreamPurpose::Files)
        )
    })
    .await
    .unwrap();
    assert!(h.is_ok() && c.is_ok());
    let (mut bad, _) = p.controller_peer.connection.open_bi().await.unwrap();
    foldvia_transport::write_control(
        &mut bad,
        &SessionHello {
            authorization: p.offer.authorization.clone(),
            purpose: StreamPurpose::Clipboard,
            permissions: Permissions {
                files: true,
                ..Default::default()
            },
            peer: p.controller.descriptor.clone(),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        p.controller_peer.connection.closed(),
    )
    .await
    .unwrap();
}
#[tokio::test]
async fn malformed_clipboard_never_publishes_pending_text() {
    let p = Pair::open(Permissions {
        clipboard: true,
        ..Default::default()
    })
    .await;
    let (h, c) = tokio::join!(
        p.host_peer.accept_stream(StreamPurpose::Clipboard),
        p.controller_peer.open_stream(StreamPurpose::Clipboard)
    );
    let mut c = c.unwrap();
    let (_requests, rx) = mpsc::channel(1);
    let (incoming, mut received) = mpsc::channel(1);
    let job = tokio::spawn(clipboard::run(
        p.host_peer.clone(),
        h.unwrap(),
        rx,
        incoming,
        Arc::new(BulkGate::quic_only()),
    ));
    c.sender
        .send(&Record::Start { id: 1, bytes: 3 }.encode().unwrap())
        .await
        .unwrap();
    c.sender
        .send(&Record::Chunk(&[0xff, 0xff, 0xff]).encode().unwrap())
        .await
        .unwrap();
    c.sender.send(&Record::End.encode().unwrap()).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), job)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(received.recv().await.is_none());
}
