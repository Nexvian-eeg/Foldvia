//! Full application handshake through real API, persistent OS-protected identities,
//! independent Noise streams and native UDP. No pre-issued fixture grants.
use foldvia_core::{
    ServerEndpoint, identity::DeviceProfile, peer::PeerNode, service::ServiceClient,
};
use foldvia_core::{
    bulk::BulkGate,
    files::{FileClient, FileService},
};
use foldvia_protocol::files::{FileCommand, FileReply};
use foldvia_protocol::{Permissions, signaling::*};
use foldvia_server::{AppState, Store, router};
use foldvia_transport::udp::Purpose;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[tokio::test]
async fn guest_host_authenticated_controller_and_parallel_encrypted_planes() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let state = AppState::new(
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        let endpoint = ServerEndpoint::parse(&url).unwrap();
        let api = ServiceClient::connect(endpoint.clone(), None)
            .await
            .unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/peer")
            .join(hex::encode(rand::random::<[u8; 8]>()));
        let host_profile = DeviceProfile::server(&root.join("host"), &endpoint, &api).unwrap();
        let controller_profile =
            DeviceProfile::server(&root.join("controller"), &endpoint, &api).unwrap();
        let root=root.canonicalize().unwrap();
        let host = PeerNode::start(
            api.clone(),
            host_profile,
            "Guest host".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        let controller = PeerNode::start(
            api.clone(),
            controller_profile,
            "Controller".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        let account = api
            .login(
                &AccountLogin {
                    name: "controller".into(),
                    password: "full-session-password".into(),
                },
                true,
            )
            .await
            .unwrap();
        controller
            .profile()
            .bind(
                &api,
                &controller.lease,
                &controller.descriptor,
                &account,
            )
            .await
            .unwrap();
        let permissions = Permissions {
            control: true,
            clipboard: true,
            files: true,
            audio: true,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let offer = api
            .join(
                &JoinRequest {
                    controller: controller.lease.clone(),
                    account_token: account.token.clone(),
                    target: JoinTarget::Code {
                        number: host.registration().unwrap().number.clone(),
                        pin: host.registration().unwrap().pin.clone(),
                    },
                    permissions,
                },
                now,
            )
            .await
            .unwrap();
        assert!(!offer.authorization.grant.same_account_bound);
        api.decide(&host.lease, &offer, Some(permissions))
            .await
            .unwrap();
        // A mismatched native endpoint must not consume the grant or retain
        // its session slot. Rejecting it during encrypted setup is valid too;
        // this fixture does not represent an on-path UDP firewall.
        let unavailable = PeerAddress {
            reliable: offer.host.direct[0].reliable,
            media: std::net::SocketAddr::new(
                std::net::Ipv4Addr::new(127, 0, 0, 2).into(),
                offer.host.direct[0].media.port(),
            ),
        };
        let _black_hole = tokio::net::UdpSocket::bind(unavailable.media).await.unwrap();
        let (failed_host, failed_controller) = tokio::join!(
            host.accept(),
            tokio::time::timeout(
                Duration::from_millis(700),
                controller.connect_direct(&offer, permissions, &unavailable),
            )
        );
        assert!(failed_host.is_err());
        assert!(!matches!(failed_controller,Ok(Ok(_))));
        let (host_session, controller_session) = tokio::join!(
            host.accept(),
            controller.connect_direct(&offer, permissions, &offer.host.direct[0])
        );
        let mut host_session = host_session.unwrap();
        let mut controller_session = controller_session.unwrap();
        let (host_files, controller_files) = tokio::join!(
            host_session.accept_stream(foldvia_protocol::signaling::StreamPurpose::Files),
            controller_session.open_stream(foldvia_protocol::signaling::StreamPurpose::Files)
        );
        let gate=Arc::new(BulkGate::quic_only());
        let file_service=tokio::spawn(FileService::default().serve(host_files.unwrap(),permissions,gate.clone()));
        let mut files=FileClient::new(controller_files.unwrap(),gate);
        let storage=root.join("storage");let source=root.join("source.bin");let destination=root.join("download.bin");
        let payload=vec![0x57u8;2*1024*1024+37];tokio::fs::write(&source,&payload).await.unwrap();
        let transfer=async {
            files.command(&FileCommand::CreateDirectory {path:root.to_str().unwrap().into(),name:"storage".into()}).await.unwrap();
            let uploaded=storage.join("upload.bin");
            assert_eq!(files.upload(&source,uploaded.to_str().unwrap().into()).await.unwrap(),payload.len() as u64);
            assert_eq!(files.download(uploaded.to_str().unwrap().into(),&destination).await.unwrap(),payload.len() as u64);
            assert_eq!(Sha256::digest(tokio::fs::read(&destination).await.unwrap()),Sha256::digest(&payload));
            let listing=files.command(&FileCommand::List {path:storage.to_str().unwrap().into(),cursor:None}).await.unwrap();
            assert!(matches!(listing,FileReply::Directory {entries,..} if entries.len()==1 && entries[0].name=="upload.bin"));
            files.command(&FileCommand::Rename {path:uploaded.to_str().unwrap().into(),name:"renamed.bin".into()}).await.unwrap();
            let renamed=storage.join("renamed.bin");
            assert!(renamed.canonicalize().unwrap().starts_with(root.canonicalize().unwrap()));
            files.command(&FileCommand::Delete {path:renamed.to_str().unwrap().into(),recursive:false}).await.unwrap();
            assert!(!renamed.exists());
        };
        let mut host_control=host_session.take_control().unwrap();
        let mut controller_control=controller_session.take_control().unwrap();
        let mut host_inbox=host_session.take_media_receiver().unwrap();
        let mut controller_inbox=controller_session.take_media_receiver().unwrap();
        assert!(host_session.take_media_receiver().is_err());
        let control = async {
            use foldvia_protocol::{
                input::{InputBatch, InputEvent, Point, ScanCode},
                video::VideoControl,
            };
            let mut latency = Vec::new();
            for sequence in 0..64u16 {
                let scan = ScanCode { code: 0x1e, extended: false };
                let events = vec![
                    InputEvent::Move(Point { x: sequence * 1000, y: 65535 - sequence * 1000 }),
                    InputEvent::Key { scan, down: true },
                    InputEvent::Key { scan, down: false },
                    InputEvent::Text("可靠输入汉😀".into()),
                    InputEvent::ReleaseAll,
                ];
                let started = std::time::Instant::now();
                controller_control.sender.send_json(&VideoControl::Input(InputBatch {
                    generation: 1,
                    events: events.clone(),
                })).await.unwrap();
                let message = host_control.receiver.receive_json::<VideoControl>().await.unwrap();
                let VideoControl::Input(batch) = message else { panic!("wrong reliable input message") };
                batch.validate().unwrap();
                assert_eq!(batch.generation, 1);
                assert_eq!(batch.events, events);
                host_control.sender.send_json(&VideoControl::Ready {
                    generation: sequence as u32 + 1,
                }).await.unwrap();
                assert!(matches!(
                    controller_control.receiver.receive_json::<VideoControl>().await.unwrap(),
                    VideoControl::Ready { generation } if generation == sequence as u32 + 1
                ));
                latency.push(started.elapsed().as_micros());
            }
            latency.sort_unstable();
            println!("64 ordered QUIC/Noise input batches with concurrent UDP and file transfer: local reliable RTT p95={} us", latency[60]);
        };
        let media = async {
            host_session.media().unwrap()
                .send(Purpose::Media, &[0x73; 1000])
                .await
                .unwrap();
            assert_eq!(
                controller_inbox.receive().await.unwrap().data.as_ref(),
                [0x73; 1000]
            );
            controller_session.media().unwrap()
                .send(Purpose::Feedback, b"feedback")
                .await
                .unwrap();
            assert_eq!(
                host_inbox.receive().await.unwrap().data.as_ref(),
                b"feedback"
            );
        };
        tokio::join!(transfer,control,media);
        drop(files);
        // A corrupted commit never becomes a visible file. Disconnecting a
        // partial upload must also remove the draft, without touching neighbors.
        for cancel in [false,true] {
            let (server_stream,client_stream)=tokio::join!(host_session.accept_stream(foldvia_protocol::signaling::StreamPurpose::Files),controller_session.open_stream(foldvia_protocol::signaling::StreamPurpose::Files));
            let service=tokio::spawn(FileService::default().serve(server_stream.unwrap(),permissions,Arc::new(BulkGate::quic_only())));
            let mut stream=client_stream.unwrap();let target=storage.join(if cancel{"cancel.bin"}else{"corrupt.bin"});
            stream.sender.send(&foldvia_protocol::files::encode(&FileCommand::Upload{path:target.to_str().unwrap().into(),bytes:if cancel{100}else{3}}).unwrap()).await.unwrap();
            let ready:FileReply=foldvia_protocol::files::decode(&stream.receiver.receive().await.unwrap()).unwrap();assert!(matches!(ready,FileReply::Ready{..}));
            stream.sender.send(&[1,7,8,9]).await.unwrap();
            if !cancel {
                stream.sender.send(&foldvia_protocol::files::encode(&FileCommand::Commit{sha256:[0;32]}).unwrap()).await.unwrap();
                let reply:FileReply=foldvia_protocol::files::decode(&stream.receiver.receive().await.unwrap()).unwrap();assert!(matches!(reply,FileReply::Error{..}));
            }
            drop(stream);assert!(service.await.unwrap().is_err());assert!(!target.exists());
            assert!(!std::fs::read_dir(&storage).unwrap().any(|e|e.unwrap().file_name().to_string_lossy().starts_with(".foldvia-")));
        }
        // Blocking inbound access must revoke an already consumed session on
        // both independent planes, rather than only hiding future offers.
        api.post_empty("device/configure", &ConfigureDevice {
            lease:host.lease.clone(), allow_incoming:false, account_control:true,
        }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5),controller_session.connection.closed()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5),host_session.connection.closed()).await.unwrap();
        assert!(host_session.media().unwrap().send(Purpose::Media,b"revoked").await.is_err());
        assert!(controller_session.media().unwrap().send(Purpose::Feedback,b"revoked").await.is_err());
        host.shutdown();
        controller.shutdown();
        let _=file_service.await.unwrap();
        server.abort();
    })
    .await
    .expect("peer session deadline");
}
