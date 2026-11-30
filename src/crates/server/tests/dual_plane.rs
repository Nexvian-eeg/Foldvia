//! Real sockets with a signed session, Noise identity proof and encrypted native UDP.
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use foldvia_core::GrantLedger;
use foldvia_media::{
    DecodeDecision,
    session::{MediaSession, PacketKind},
};
use foldvia_protocol::{
    Grant, MediaHeader, MediaKind, Permissions, ServerId, SessionId, SignedGrant, VERSION,
};
use foldvia_transport::{
    DeviceIdentity, QuicIdentity, client, finish_e2e, listen, read_control,
    udp::{Purpose, Role, session_crypto},
    write_control,
};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use zeroize::Zeroizing;

#[tokio::test]
async fn signed_noise_quic_and_native_udp_fec_under_packet_loss() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let key = SigningKey::generate(&mut rand::rngs::OsRng);
        let host = DeviceIdentity::generate().unwrap();
        let viewer = DeviceIdentity::generate().unwrap();
        let grant = SignedGrant::sign(
            Grant {
                version: VERSION,
                scope: foldvia_protocol::GrantScope::Server(ServerId::of_key(&key.verifying_key())),
                session: SessionId::random(),
                host: foldvia_protocol::DeviceId::random(),
                controller: foldvia_protocol::DeviceId::random(),
                host_noise: host.public,
                controller_noise: viewer.public,
                host_epoch: rand::random(),
                controller_epoch: rand::random(),
                permissions: Permissions {
                    control: true,
                    ..Default::default()
                },
                issued_at: 10,
                expires_at: 70,
                same_account_bound: false,
            },
            &key,
        )
        .unwrap();
        let verified = grant
            .verify(
                &key.verifying_key(),
                ServerId::of_key(&key.verifying_key()),
                grant.grant.host,
                grant.grant.controller,
                10,
            )
            .unwrap();
        let mut ledger = GrantLedger::new(grant.grant.scope, 8);
        ledger.consume(&verified, 10).unwrap();
        assert!(ledger.consume(&verified, 10).is_err());
        let certificate = QuicIdentity::generate().unwrap();
        let pin = certificate.fingerprint();
        let server = listen("127.0.0.1:0".parse().unwrap(), certificate).unwrap();
        let client = client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
        let (s, c) = tokio::join!(
            async { server.accept().await.unwrap().await.unwrap() },
            async {
                client
                    .connect(server.local_addr().unwrap(), "remotelink")
                    .unwrap()
                    .await
                    .unwrap()
            }
        );
        let transcript = grant.transcript();
        let host_id = host.public;
        let viewer_id = viewer.public;
        let session = grant.grant.session;
        let responder = async {
            let (mut tx, mut rx) = s.accept_bi().await.unwrap();
            let mut noise = host.responder(&transcript).unwrap();
            let first: Vec<u8> = read_control(&mut rx).await.unwrap();
            let mut buffer = [0u8; 512];
            noise.read_message(&first, &mut buffer).unwrap();
            let n = noise.write_message(&[], &mut buffer).unwrap();
            write_control(&mut tx, &buffer[..n].to_vec()).await.unwrap();
            let mut channel = finish_e2e(noise, viewer_id).unwrap();
            let encrypted: Vec<u8> = read_control(&mut rx).await.unwrap();
            let master = channel.decrypt(&encrypted).unwrap();
            let ack = channel.encrypt(b"media key accepted").unwrap();
            write_control(&mut tx, &ack.to_vec()).await.unwrap();
            tx.finish().unwrap();
            <[u8; 32]>::try_from(master.as_ref()).unwrap()
        };
        let initiator = async {
            let (mut tx, mut rx) = c.open_bi().await.unwrap();
            let mut noise = viewer.initiator(host_id, &transcript).unwrap();
            let mut buffer = [0u8; 512];
            let n = noise.write_message(&[], &mut buffer).unwrap();
            write_control(&mut tx, &buffer[..n].to_vec()).await.unwrap();
            let response: Vec<u8> = read_control(&mut rx).await.unwrap();
            noise.read_message(&response, &mut buffer).unwrap();
            let mut channel = finish_e2e(noise, host_id).unwrap();
            let master = rand::random::<[u8; 32]>();
            let encrypted = channel.encrypt(&master).unwrap();
            write_control(&mut tx, &encrypted.to_vec()).await.unwrap();
            let ack: Vec<u8> = read_control(&mut rx).await.unwrap();
            assert_eq!(
                channel.decrypt(&ack).unwrap().as_ref(),
                b"media key accepted"
            );
            tx.finish().unwrap();
            master
        };
        let (host_master, viewer_master) = tokio::join!(responder, initiator);
        assert_eq!(host_master, viewer_master);
        let (mut encrypt, _) = session_crypto(Zeroizing::new(host_master), session, Role::Host);
        let (_, mut decrypt) =
            session_crypto(Zeroizing::new(viewer_master), session, Role::Controller);
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = receiver.local_addr().unwrap();
        let now = Instant::now();
        let mut media_sender = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let mut media_receiver = MediaSession::new(1, 1, MediaKind::H264, now).unwrap();
        let frame = Bytes::from(vec![0x63; 5000]);
        let header = MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence: 1,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        };
        let packets = media_sender
            .prepare(
                header,
                frame.clone(),
                now,
                now + Duration::from_millis(200),
                true,
            )
            .unwrap();
        let sending = async {
            for (index, packet) in packets.into_iter().enumerate() {
                if index == 1 {
                    continue;
                } // Deliberate socket-level erasure: never send this shard.
                tokio::time::sleep_until(packet.ready.into()).await;
                let wire = encrypt.seal(Purpose::Fec, &packet.data).unwrap();
                sender.send_to(&wire, address).await.unwrap();
            }
        };
        let receiving = async {
            let mut buffer = [0u8; 1500];
            loop {
                let (n, source) = receiver.recv_from(&mut buffer).await.unwrap();
                assert_eq!(source, sender.local_addr().unwrap());
                let (purpose, plain) = decrypt.open(&buffer[..n]).unwrap();
                assert_eq!(purpose, Purpose::Fec);
                let mut output = media_receiver
                    .receive(PacketKind::Fec, plain, Instant::now())
                    .unwrap();
                if let Some((decision, decoded)) = output.pop() {
                    assert_eq!(decision, DecodeDecision::Decode);
                    assert_eq!(decoded.data, frame);
                    break;
                }
            }
        };
        tokio::join!(sending, receiving);
        client.close(0u32.into(), b"complete");
        server.close(0u32.into(), b"complete");
    })
    .await
    .expect("dual-plane test deadline");
}
