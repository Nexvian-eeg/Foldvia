//! Authenticated QUIC plus transport-independent E2E encryption.
#![forbid(unsafe_code)]
use bytes::Bytes;
use foldvia_protocol::{ALPN, MAX_CONTROL_BYTES, NoiseKey, ProtocolError};
use hmac::{Hmac, Mac};
use quinn::{ClientConfig, Endpoint, ServerConfig, TransportConfig};
use quinn_proto::{ConnectionId, ConnectionIdGenerator, InvalidCid};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use thiserror::Error;
use zeroize::Zeroizing;
pub mod hub;
pub mod nat;
pub mod paths;
pub mod records;
pub mod relay;
pub mod udp;
/// Read a complete UDP payload before enforcing the smaller protocol MTU. A
/// short buffer raises WSAEMSGSIZE on Windows rather than merely truncating.
pub const UDP_RECEIVE_BYTES: usize = 65536;
pub const CONTROL_STREAM_PRIORITY: i32 = 0;
pub const BULK_STREAM_PRIORITY: i32 = -10;
pub fn network_unavailable_io(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::NetworkDown
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::AddrNotAvailable
    )
}
pub fn network_interruption(error: &quinn::ConnectionError) -> bool {
    matches!(
        error,
        quinn::ConnectionError::TimedOut | quinn::ConnectionError::Reset
    ) || matches!(error,quinn::ConnectionError::ApplicationClosed(error) if error.error_code==foldvia_protocol::NETWORK_UNAVAILABLE_CLOSE_CODE.into())
}
pub async fn recv_udp(
    socket: &tokio::net::UdpSocket,
    buffer: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    loop {
        match socket.recv_from(buffer).await {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                continue;
            }
            result => return result,
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("transport I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC configuration: {0}")]
    Config(String),
    #[error("QUIC connection: {0}")]
    Connection(String),
    #[error("QUIC connection: {0}")]
    Quic(#[from] quinn::ConnectionError),
    #[error("end-to-end handshake or authentication failed")]
    Authentication,
    #[error("encrypted channel state is unavailable")]
    State,
}
impl From<quinn::WriteError> for TransportError {
    fn from(error: quinn::WriteError) -> Self {
        match error {
            quinn::WriteError::ConnectionLost(reason) => Self::Quic(reason),
            other => Self::Connection(other.to_string()),
        }
    }
}
impl From<quinn::ConnectError> for TransportError {
    fn from(error: quinn::ConnectError) -> Self {
        Self::Connection(error.to_string())
    }
}
impl From<quinn::ClosedStream> for TransportError {
    fn from(error: quinn::ClosedStream) -> Self {
        Self::Connection(error.to_string())
    }
}
impl From<quinn::ReadExactError> for TransportError {
    fn from(error: quinn::ReadExactError) -> Self {
        match error {
            quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(reason)) => {
                Self::Quic(reason)
            }
            other => Self::Connection(other.to_string()),
        }
    }
}
impl From<quinn::StoppedError> for TransportError {
    fn from(error: quinn::StoppedError) -> Self {
        match error {
            quinn::StoppedError::ConnectionLost(reason) => Self::Quic(reason),
            other => Self::Connection(other.to_string()),
        }
    }
}

pub struct QuicIdentity {
    pub certificate: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}
impl QuicIdentity {
    pub fn generate() -> Result<Self, TransportError> {
        let certified = rcgen::generate_simple_self_signed(vec!["foldvia".into()])
            .map_err(|e| TransportError::Config(e.to_string()))?;
        Ok(Self {
            certificate: certified.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
        })
    }
    pub fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(&self.certificate).into()
    }
}

pub const MAX_BIDI_STREAMS: usize = 8;
fn limits() -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    config.max_concurrent_bidi_streams((MAX_BIDI_STREAMS as u32).into());
    config.max_concurrent_uni_streams(4u32.into());
    // The default three-packet loss threshold falsely collapses Cubic under
    // short reordered bursts. 128 packets cover about 15 ms at the required
    // 80 Mbps/1200-byte operating point. A 1.5 RTT timer covers the measured
    // 20 +/- 5 ms path; actual loss still recovers without waiting for 128
    // later packets. Both knobs are checked with real loss/burst workloads.
    config.packet_threshold(128);
    config.time_threshold(1.5);
    // Reliable plane only. Native UDP owns all real-time traffic.
    config.datagram_receive_buffer_size(None);
    config.max_idle_timeout(Some(
        Duration::from_secs(20)
            .try_into()
            .expect("constant timeout"),
    ));
    config.keep_alive_interval(Some(Duration::from_secs(5)));
    config.receive_window((4u32 * 1024 * 1024).into());
    config.stream_receive_window((1024u32 * 1024).into());
    Arc::new(config)
}

pub fn listen(bind: SocketAddr, identity: QuicIdentity) -> Result<Endpoint, TransportError> {
    listen_with_config(bind, identity, quinn::EndpointConfig::default())
}

/// Address-validated service listener. Quinn's default hashed CID has a
/// 24-bit nonce, and Retry generates a CID without consulting the active CID
/// map. A wider nonce avoids Retry collisions in a large live population.
pub fn listen_service(
    bind: SocketAddr,
    identity: QuicIdentity,
) -> Result<Endpoint, TransportError> {
    let mut config = quinn::EndpointConfig::default();
    config.cid_generator(|| Box::new(ServiceConnectionIds::new()));
    listen_with_config(bind, identity, config)
}

struct ServiceConnectionIds(Hmac<Sha256>);
impl ServiceConnectionIds {
    const NONCE_BYTES: usize = 8;
    const TAG_BYTES: usize = 8;
    const LEN: usize = Self::NONCE_BYTES + Self::TAG_BYTES;

    fn new() -> Self {
        let key = Zeroizing::new(rand::random::<[u8; 32]>());
        // HMAC accepts a key of any size.
        Self(Hmac::new_from_slice(key.as_slice()).expect("valid HMAC key"))
    }
}
impl ConnectionIdGenerator for ServiceConnectionIds {
    fn generate_cid(&mut self) -> ConnectionId {
        let nonce = rand::random::<[u8; Self::NONCE_BYTES]>();
        let mut mac = self.0.clone();
        mac.update(&nonce);
        let tag = mac.finalize().into_bytes();
        let mut cid = [0u8; Self::LEN];
        cid[..Self::NONCE_BYTES].copy_from_slice(&nonce);
        cid[Self::NONCE_BYTES..].copy_from_slice(&tag[..Self::TAG_BYTES]);
        ConnectionId::new(&cid)
    }

    fn validate(&self, cid: &ConnectionId) -> Result<(), InvalidCid> {
        if cid.len() != Self::LEN {
            return Err(InvalidCid);
        }
        let (nonce, tag) = cid.split_at(Self::NONCE_BYTES);
        let mut mac = self.0.clone();
        mac.update(nonce);
        mac.verify_truncated_left(tag).map_err(|_| InvalidCid)
    }

    fn cid_len(&self) -> usize {
        Self::LEN
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

fn listen_with_config(
    bind: SocketAddr,
    identity: QuicIdentity,
    endpoint: quinn::EndpointConfig,
) -> Result<Endpoint, TransportError> {
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![identity.certificate], identity.key.into())
        .map_err(|e| TransportError::Config(e.to_string()))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| TransportError::Config(e.to_string()))?;
    let mut config = ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(limits());
    Endpoint::new(
        endpoint,
        Some(config),
        udp_socket(bind)?,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(Into::into)
}
fn udp_socket(bind: SocketAddr) -> Result<std::net::UdpSocket, TransportError> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(bind),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    if bind.is_ipv6() {
        // Windows only supports dual-stack binding on the wildcard address.
        // An explicit IPv6 interface/loopback is a single-family endpoint.
        socket.set_only_v6(!bind.ip().is_unspecified())?;
    }
    socket.set_nonblocking(true)?;
    socket.set_recv_buffer_size(4 * 1024 * 1024)?;
    socket.set_send_buffer_size(1024 * 1024)?;
    socket.bind(&bind.into())?;
    Ok(socket.into())
}
pub fn bind_udp(bind: SocketAddr) -> Result<tokio::net::UdpSocket, TransportError> {
    Ok(tokio::net::UdpSocket::from_std(udp_socket(bind)?)?)
}

#[derive(Debug)]
struct Pin([u8; 32]);
impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if <[u8; 32]>::from(Sha256::digest(certificate)) != self.0 {
            return Err(rustls::Error::General(
                "peer certificate pin mismatch".into(),
            ));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signature,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn client_config(fingerprint: [u8; 32]) -> Result<ClientConfig, TransportError> {
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin(fingerprint)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.enable_early_data = false;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| TransportError::Config(e.to_string()))?;
    let mut config = ClientConfig::new(Arc::new(crypto));
    config.transport_config(limits());
    Ok(config)
}
pub fn client(bind: SocketAddr, fingerprint: [u8; 32]) -> Result<Endpoint, TransportError> {
    let mut endpoint = Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        udp_socket(bind)?,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(client_config(fingerprint)?);
    Ok(endpoint)
}
pub fn canonical_address(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(v4.into(), v6.port()),
            None => address,
        },
        _ => address,
    }
}
pub fn socket_destination(local: SocketAddr, remote: SocketAddr) -> SocketAddr {
    match (local, remote) {
        (SocketAddr::V6(_), SocketAddr::V4(v4)) => {
            std::net::SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0).into()
        }
        _ => remote,
    }
}

pub async fn write_control<T: serde::Serialize>(
    stream: &mut quinn::SendStream,
    value: &T,
) -> Result<(), TransportError> {
    stream
        .write_all(&foldvia_protocol::encode_control(value)?)
        .await
        .map_err(TransportError::from)
}
pub async fn read_control<T: serde::de::DeserializeOwned>(
    stream: &mut quinn::RecvStream,
) -> Result<T, TransportError> {
    let mut length = [0; 4];
    stream
        .read_exact(&mut length)
        .await
        .map_err(TransportError::from)?;
    let count = u32::from_be_bytes(length) as usize;
    if count > MAX_CONTROL_BYTES {
        return Err(ProtocolError::Length.into());
    }
    let mut framed = Vec::with_capacity(4 + count);
    framed.extend_from_slice(&length);
    framed.resize(4 + count, 0);
    stream
        .read_exact(&mut framed[4..])
        .await
        .map_err(TransportError::from)?;
    Ok(foldvia_protocol::decode_control(&framed)?)
}

const NOISE: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
/// Private keys are zeroized at drop. Static public keys are device identities.
pub struct DeviceIdentity {
    private: Zeroizing<Vec<u8>>,
    pub public: NoiseKey,
}
impl DeviceIdentity {
    pub fn generate() -> Result<Self, TransportError> {
        let key = snow::Builder::new(NOISE.parse().map_err(|_| TransportError::Authentication)?)
            .generate_keypair()
            .map_err(|_| TransportError::Authentication)?;
        Ok(Self {
            public: NoiseKey(
                key.public
                    .try_into()
                    .map_err(|_| TransportError::Authentication)?,
            ),
            private: Zeroizing::new(key.private),
        })
    }
    pub fn from_secret(secret: [u8; 32]) -> Self {
        let secret = x25519_dalek::StaticSecret::from(secret);
        let public = NoiseKey(x25519_dalek::PublicKey::from(&secret).to_bytes());
        Self {
            private: Zeroizing::new(secret.to_bytes().to_vec()),
            public,
        }
    }
    pub fn initiator(
        &self,
        peer: NoiseKey,
        transcript: &[u8; 32],
    ) -> Result<snow::HandshakeState, TransportError> {
        snow::Builder::new(NOISE.parse().map_err(|_| TransportError::Authentication)?)
            .local_private_key(&self.private)
            .map_err(|_| TransportError::Authentication)?
            .remote_public_key(&peer.0)
            .map_err(|_| TransportError::Authentication)?
            .prologue(transcript)
            .map_err(|_| TransportError::Authentication)?
            .build_initiator()
            .map_err(|_| TransportError::Authentication)
    }
    pub fn responder(&self, transcript: &[u8; 32]) -> Result<snow::HandshakeState, TransportError> {
        snow::Builder::new(NOISE.parse().map_err(|_| TransportError::Authentication)?)
            .local_private_key(&self.private)
            .map_err(|_| TransportError::Authentication)?
            .prologue(transcript)
            .map_err(|_| TransportError::Authentication)?
            .build_responder()
            .map_err(|_| TransportError::Authentication)
    }
}

/// Construct only after verifying the grant and consuming its one-time authorization.
pub fn finish_e2e(
    handshake: snow::HandshakeState,
    expected: NoiseKey,
) -> Result<EncryptedChannel, TransportError> {
    if !handshake.is_handshake_finished()
        || handshake.get_remote_static() != Some(expected.0.as_slice())
    {
        return Err(TransportError::Authentication);
    }
    Ok(EncryptedChannel(
        handshake
            .into_transport_mode()
            .map_err(|_| TransportError::Authentication)?,
    ))
}
/// Ordered reliable records. Native UDP has an independent AEAD envelope.
pub struct EncryptedChannel(snow::TransportState);
impl EncryptedChannel {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Bytes, TransportError> {
        if plaintext.len() > MAX_CONTROL_BYTES {
            return Err(ProtocolError::Length.into());
        }
        let mut record = vec![0; plaintext.len() + 16];
        let length = self
            .0
            .write_message(plaintext, &mut record)
            .map_err(|_| TransportError::Authentication)?;
        record.truncate(length);
        Ok(Bytes::from(record))
    }
    pub fn decrypt(&mut self, record: &[u8]) -> Result<Bytes, TransportError> {
        if record.len() < 16 || record.len() > MAX_CONTROL_BYTES + 16 {
            return Err(ProtocolError::Length.into());
        }
        let mut plaintext = vec![0; record.len() - 16];
        let length = self
            .0
            .read_message(record, &mut plaintext)
            .map_err(|_| TransportError::Authentication)?;
        plaintext.truncate(length);
        Ok(Bytes::from(plaintext))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_connection_ids_are_scoped_to_the_listener() {
        let mut ids = ServiceConnectionIds::new();
        let other = ServiceConnectionIds::new();
        let id = ids.generate_cid();
        assert_eq!(id.len(), 16);
        assert_ne!(id, ids.generate_cid());
        assert!(ids.validate(&id).is_ok());
        assert!(other.validate(&id).is_err());
        assert!(ids.validate(&ConnectionId::new(&id[..8])).is_err());
    }
    #[test]
    fn e2e_identity_transcript_and_replay() {
        let host = DeviceIdentity::generate().unwrap();
        let controller = DeviceIdentity::generate().unwrap();
        let mut i = controller.initiator(host.public, &[7; 32]).unwrap();
        let mut r = host.responder(&[7; 32]).unwrap();
        let mut wire = [0u8; 512];
        let mut plain = [0u8; 512];
        let n = i.write_message(&[], &mut wire).unwrap();
        r.read_message(&wire[..n], &mut plain).unwrap();
        let n = r.write_message(&[], &mut wire).unwrap();
        i.read_message(&wire[..n], &mut plain).unwrap();
        let mut i = finish_e2e(i, host.public).unwrap();
        let mut r = finish_e2e(r, controller.public).unwrap();
        let packet = i.encrypt(b"authorized input").unwrap();
        assert_eq!(r.decrypt(&packet).unwrap().as_ref(), b"authorized input");
        assert!(r.decrypt(&packet).is_err());
        let mut wrong = host.responder(&[8; 32]).unwrap();
        let mut i = controller.initiator(host.public, &[7; 32]).unwrap();
        let n = i.write_message(&[], &mut wire).unwrap();
        assert!(wrong.read_message(&wire[..n], &mut plain).is_err());
    }
    #[tokio::test]
    async fn real_quic_stream_with_pin_rejection() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let identity = QuicIdentity::generate().unwrap();
            let pin = identity.fingerprint();
            let server = listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
            let client = client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
            let address = server.local_addr().unwrap();
            let accept = async { server.accept().await.unwrap().await.unwrap() };
            let connect = async {
                client
                    .connect(address, "remotelink")
                    .unwrap()
                    .await
                    .unwrap()
            };
            let (s, c) = tokio::join!(accept, connect);
            let send = async {
                let (mut tx, _) = c.open_bi().await.unwrap();
                write_control(&mut tx, &vec![1u8, 2, 3]).await.unwrap();
                tx.finish().unwrap();
            };
            let receive = async {
                let (_, mut rx) = s.accept_bi().await.unwrap();
                assert_eq!(read_control::<Vec<u8>>(&mut rx).await.unwrap(), [1, 2, 3]);
            };
            tokio::join!(send, receive);
            c.close(0u32.into(), b"complete");
            s.close(0u32.into(), b"complete");
            let wrong = super::client("127.0.0.1:0".parse().unwrap(), [0; 32]).unwrap();
            let accept = async {
                assert!(server.accept().await.unwrap().await.is_err());
            };
            let connect = async {
                assert!(wrong.connect(address, "remotelink").unwrap().await.is_err());
            };
            tokio::join!(accept, connect);
            server.close(0u32.into(), b"shutdown");
        })
        .await
        .expect("QUIC test deadline");
    }
}
