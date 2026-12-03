//! The versioned wire contract. No sockets, UI or mutable session registry.
#![forbid(unsafe_code)]
pub mod audio;
pub mod clipboard;
pub mod files;
pub mod input;
pub mod network;
pub mod pairing;
pub mod signaling;
pub mod video;
use bytes::{BufMut, Bytes, BytesMut};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const VERSION: u16 = 6;
pub const ALPN: &[u8] = b"remotelink/6";
/// Availability failure may request fresh authorization; ordinary end (0) and
/// identity/authorization failure (2) must never trigger automatic reconnect.
pub const NETWORK_UNAVAILABLE_CLOSE_CODE: u32 = 4;
pub const AUTHORIZATION_SECONDS: u64 = 120;
/// Active authority must be renewed, independently of device presence.
pub const SESSION_LEASE_SECONDS: u64 = 45;
pub const MAX_CONTROL_BYTES: usize = 16 * 1024;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MEDIA_HEADER_BYTES: usize = 32;
/// Leaves space for session envelope and AEAD tag below IPv6's minimum MTU.
pub const MAX_DATAGRAM_BYTES: usize = 1152;
/// FEC adds its own small header and shard length before the UDP AEAD envelope.
pub const MAX_MEDIA_PACKET_BYTES: usize = 1088;
/// 42-byte session header, 16-byte AEAD tag and 8-byte video send-clock echo.
pub const MEDIA_WIRE_OVERHEAD: usize = 66;

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub [u8; 32]);
        impl $name {
            pub fn random() -> Self {
                Self(rand::random())
            }
        }
    };
}
id!(ServerId);
id!(DeviceId);
id!(SessionId);
id!(NoiseKey);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GrantScope {
    Server(ServerId),
    Lan { host: DeviceId, instance: [u8; 32] },
}
impl GrantScope {
    pub fn server(self) -> Option<ServerId> {
        match self {
            Self::Server(id) => Some(id),
            Self::Lan { .. } => None,
        }
    }
    fn issuer(self, key: &VerifyingKey) -> bool {
        match self {
            Self::Server(id) => id == ServerId::of_key(key),
            Self::Lan { host, .. } => host == DeviceId::of_key(key),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Route {
    Lan,
    Peer,
    Relay,
}
impl DeviceId {
    pub fn of_key(key: &VerifyingKey) -> Self {
        Self(Sha256::digest(key.as_bytes()).into())
    }
}
impl ServerId {
    pub fn of_key(key: &VerifyingKey) -> Self {
        Self(Sha256::digest(key.as_bytes()).into())
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("unsupported protocol version")]
    Version,
    #[error("invalid or excessive message length")]
    Length,
    #[error("invalid wire data")]
    Malformed,
    #[error("authorization is invalid, expired or belongs to another server/peer")]
    Authorization,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub control: bool,
    pub clipboard: bool,
    pub files: bool,
    pub audio: bool,
}
impl Permissions {
    /// Desktop control includes viewing; clipboard/files alone need no media.
    pub fn needs_media(self) -> bool {
        self.control || self.audio
    }
    pub fn contains(self, requested: Self) -> bool {
        (!requested.control || self.control)
            && (!requested.clipboard || self.clipboard)
            && (!requested.files || self.files)
            && (!requested.audio || self.audio)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub version: u16,
    pub scope: GrantScope,
    pub session: SessionId,
    /// Stable signing identities, separate from the keys used by Noise.
    pub host: DeviceId,
    pub controller: DeviceId,
    pub host_noise: NoiseKey,
    pub controller_noise: NoiseKey,
    pub host_epoch: [u8; 32],
    pub controller_epoch: [u8; 32],
    pub permissions: Permissions,
    pub issued_at: u64,
    pub expires_at: u64,
    pub same_account_bound: bool,
}
impl Grant {
    fn canonical(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(180);
        bytes.extend_from_slice(b"RemoteLink session grant v4\0");
        bytes.extend_from_slice(&self.version.to_be_bytes());
        match self.scope {
            GrantScope::Server(server) => {
                bytes.push(0);
                bytes.extend_from_slice(&server.0);
            }
            GrantScope::Lan { host, instance } => {
                bytes.push(1);
                bytes.extend_from_slice(&host.0);
                bytes.extend_from_slice(&instance);
            }
        }
        for id in [
            &self.session.0,
            &self.host.0,
            &self.controller.0,
            &self.host_noise.0,
            &self.controller_noise.0,
            &self.host_epoch,
            &self.controller_epoch,
        ] {
            bytes.extend_from_slice(id);
        }
        for flag in [
            self.permissions.control,
            self.permissions.clipboard,
            self.permissions.files,
            self.permissions.audio,
            self.same_account_bound,
        ] {
            bytes.push(u8::from(flag));
        }
        bytes.extend_from_slice(&self.issued_at.to_be_bytes());
        bytes.extend_from_slice(&self.expires_at.to_be_bytes());
        bytes
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedGrant {
    pub grant: Grant,
    pub signature: Vec<u8>,
}
/// Can only be created by signature, scope, peer and expiry verification.
#[derive(Clone, Debug)]
pub struct VerifiedGrant(SignedGrant);
impl VerifiedGrant {
    pub fn grant(&self) -> &Grant {
        &self.0.grant
    }
    pub fn transcript(&self) -> [u8; 32] {
        self.0.transcript()
    }
    pub fn signed(&self) -> &SignedGrant {
        &self.0
    }
}
impl SignedGrant {
    pub fn sign(grant: Grant, key: &SigningKey) -> Result<Self, ProtocolError> {
        if !grant.scope.issuer(&key.verifying_key()) {
            return Err(ProtocolError::Authorization);
        }
        let signature = key.sign(&grant.canonical()).to_bytes().to_vec();
        Ok(Self { grant, signature })
    }
    pub fn verify(
        &self,
        key: &VerifyingKey,
        server: ServerId,
        host: DeviceId,
        controller: DeviceId,
        now: u64,
    ) -> Result<VerifiedGrant, ProtocolError> {
        self.verify_scope(key, GrantScope::Server(server), host, controller, now)
    }
    pub fn verify_scope(
        &self,
        key: &VerifyingKey,
        scope: GrantScope,
        host: DeviceId,
        controller: DeviceId,
        now: u64,
    ) -> Result<VerifiedGrant, ProtocolError> {
        let g = &self.grant;
        if g.version != VERSION {
            return Err(ProtocolError::Version);
        }
        if g.scope != scope
            || !scope.issuer(key)
            || g.host != host
            || g.controller != controller
            || g.host == g.controller
            || g.issued_at > now
            || g.expires_at <= now
            || g.expires_at <= g.issued_at
            || g.expires_at - g.issued_at > 120
            || matches!(scope,GrantScope::Lan {host:issuer,..} if issuer!=host || g.same_account_bound)
        {
            return Err(ProtocolError::Authorization);
        }
        let signature =
            Signature::from_slice(&self.signature).map_err(|_| ProtocolError::Authorization)?;
        key.verify_strict(&g.canonical(), &signature)
            .map_err(|_| ProtocolError::Authorization)?;
        Ok(VerifiedGrant(self.clone()))
    }
    /// Binds E2E encryption to every authorization field, including permissions.
    pub fn transcript(&self) -> [u8; 32] {
        Sha256::digest(self.grant.canonical()).into()
    }
}

pub fn encode_control<T: Serialize>(value: &T) -> Result<Bytes, ProtocolError> {
    let data = serde_json::to_vec(value).map_err(|_| ProtocolError::Malformed)?;
    if data.len() > MAX_CONTROL_BYTES {
        return Err(ProtocolError::Length);
    }
    let mut output = BytesMut::with_capacity(4 + data.len());
    output.put_u32(data.len() as u32);
    output.extend_from_slice(&data);
    Ok(output.freeze())
}
pub fn decode_control<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ProtocolError> {
    if bytes.len() < 4 {
        return Err(ProtocolError::Length);
    }
    let length =
        u32::from_be_bytes(bytes[..4].try_into().map_err(|_| ProtocolError::Length)?) as usize;
    if length > MAX_CONTROL_BYTES || length != bytes.len() - 4 {
        return Err(ProtocolError::Length);
    }
    serde_json::from_slice(&bytes[4..]).map_err(|_| ProtocolError::Malformed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    H264 = 1,
    Av1 = 2,
    Opus = 3,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateFeedback {
    pub sequence: u64,
    pub received_bytes: u64,
    /// Quinn UDP bytes received for this same session, in the same interval.
    /// Including reliable traffic prevents low-demand video from being mistaken
    /// for the total path's capacity while a file transfer is active.
    pub reliable_received_bytes: u64,
    pub interval_us: u32,
    pub lost_packets: u32,
    pub received_packets: u32,
    /// Opaque timestamp copied from the acknowledged sender's monotonic clock.
    pub echo_sent_us: u64,
    pub ack_delay_us: u32,
}

/// Network order; sequence space belongs to a stream generation, not a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaHeader {
    pub kind: MediaKind,
    pub keyframe: bool,
    pub stream: u16,
    pub generation: u32,
    pub sequence: u64,
    pub frame_bytes: u32,
    pub part: u16,
    pub parts: u16,
    pub captured_us: u64,
}
impl MediaHeader {
    pub fn write(self, payload: Bytes) -> Result<Bytes, ProtocolError> {
        self.validate(payload.len())?;
        let mut b = BytesMut::with_capacity(MEDIA_HEADER_BYTES + payload.len());
        b.put_u8(VERSION as u8);
        b.put_u8(self.kind as u8 | if self.keyframe { 0x80 } else { 0 });
        b.put_u16(self.stream);
        b.put_u32(self.generation);
        b.put_u64(self.sequence);
        b.put_u32(self.frame_bytes);
        b.put_u16(self.part);
        b.put_u16(self.parts);
        b.put_u64(self.captured_us);
        b.extend_from_slice(&payload);
        Ok(b.freeze())
    }
    pub fn parse(packet: Bytes) -> Result<(Self, Bytes), ProtocolError> {
        if packet.len() <= MEDIA_HEADER_BYTES || packet.len() > MAX_MEDIA_PACKET_BYTES {
            return Err(ProtocolError::Length);
        }
        if packet[0] != VERSION as u8 {
            return Err(ProtocolError::Version);
        }
        let kind = match packet[1] & 0x7f {
            1 => MediaKind::H264,
            2 => MediaKind::Av1,
            3 => MediaKind::Opus,
            _ => return Err(ProtocolError::Malformed),
        };
        let h = Self {
            kind,
            keyframe: packet[1] & 0x80 != 0,
            stream: u16::from_be_bytes(packet[2..4].try_into().unwrap()),
            generation: u32::from_be_bytes(packet[4..8].try_into().unwrap()),
            sequence: u64::from_be_bytes(packet[8..16].try_into().unwrap()),
            frame_bytes: u32::from_be_bytes(packet[16..20].try_into().unwrap()),
            part: u16::from_be_bytes(packet[20..22].try_into().unwrap()),
            parts: u16::from_be_bytes(packet[22..24].try_into().unwrap()),
            captured_us: u64::from_be_bytes(packet[24..32].try_into().unwrap()),
        };
        h.validate(packet.len() - MEDIA_HEADER_BYTES)?;
        Ok((h, packet.slice(MEDIA_HEADER_BYTES..)))
    }
    fn validate(self, payload: usize) -> Result<(), ProtocolError> {
        let stride = MAX_MEDIA_PACKET_BYTES - MEDIA_HEADER_BYTES;
        if self.sequence == 0
            || self.generation == 0
            || self.parts == 0
            || self.part >= self.parts
            || self.frame_bytes == 0
            || self.frame_bytes as usize > MAX_FRAME_BYTES
            || (self.frame_bytes as usize).div_ceil(stride) != self.parts as usize
            || payload
                != if self.part + 1 == self.parts {
                    (self.frame_bytes as usize - 1) % stride + 1
                } else {
                    stride
                }
        {
            return Err(ProtocolError::Length);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lan_authority_is_bound_to_host_instance_and_cannot_claim_account_trust() {
        let key = SigningKey::generate(&mut rand::rngs::OsRng);
        let host = DeviceId::of_key(&key.verifying_key());
        let controller = DeviceId::random();
        let scope = GrantScope::Lan {
            host,
            instance: rand::random(),
        };
        let grant = Grant {
            version: VERSION,
            scope,
            session: SessionId::random(),
            host,
            controller,
            host_noise: NoiseKey::random(),
            controller_noise: NoiseKey::random(),
            host_epoch: rand::random(),
            controller_epoch: rand::random(),
            permissions: Permissions {
                files: true,
                ..Default::default()
            },
            issued_at: 10,
            expires_at: 70,
            same_account_bound: false,
        };
        let signed = SignedGrant::sign(grant.clone(), &key).unwrap();
        assert!(
            signed
                .verify_scope(&key.verifying_key(), scope, host, controller, 10)
                .is_ok()
        );
        assert!(
            signed
                .verify_scope(
                    &key.verifying_key(),
                    GrantScope::Lan {
                        host,
                        instance: rand::random()
                    },
                    host,
                    controller,
                    10
                )
                .is_err()
        );
        assert!(
            signed
                .verify(
                    &key.verifying_key(),
                    ServerId::of_key(&key.verifying_key()),
                    host,
                    controller,
                    10
                )
                .is_err()
        );
        let mut account = grant;
        account.same_account_bound = true;
        assert!(
            SignedGrant::sign(account, &key)
                .unwrap()
                .verify_scope(&key.verifying_key(), scope, host, controller, 10)
                .is_err()
        );
        assert!(
            SignedGrant::sign(signed.grant, &SigningKey::generate(&mut rand::rngs::OsRng)).is_err()
        );
    }
    #[test]
    fn grant_rejects_tampering_cross_server_expiry_and_peers() {
        let key = SigningKey::generate(&mut rand::rngs::OsRng);
        let grant = Grant {
            version: VERSION,
            scope: GrantScope::Server(ServerId::of_key(&key.verifying_key())),
            session: SessionId::random(),
            host: DeviceId::random(),
            controller: DeviceId::random(),
            host_noise: NoiseKey::random(),
            controller_noise: NoiseKey::random(),
            host_epoch: rand::random(),
            controller_epoch: rand::random(),
            permissions: Permissions::default(),
            issued_at: 10,
            expires_at: 70,
            same_account_bound: false,
        };
        let mut signed = SignedGrant::sign(grant.clone(), &key).unwrap();
        let check = |s: &SignedGrant, server, now| {
            s.verify(
                &key.verifying_key(),
                server,
                grant.host,
                grant.controller,
                now,
            )
            .map(|_| ())
        };
        assert!(check(&signed, ServerId::of_key(&key.verifying_key()), 10).is_ok());
        assert!(check(&signed, ServerId::random(), 10).is_err());
        assert!(check(&signed, ServerId::of_key(&key.verifying_key()), 70).is_err());
        assert!(check(&signed, ServerId::of_key(&key.verifying_key()), 9).is_err());
        signed.grant.permissions.files = true;
        assert!(check(&signed, ServerId::of_key(&key.verifying_key()), 10).is_err());
    }
    #[test]
    fn framing_rejects_truncation_trailing_and_huge_length() {
        let frame = encode_control(&vec![1, 2, 3]).unwrap();
        assert_eq!(decode_control::<Vec<u8>>(&frame).unwrap(), [1, 2, 3]);
        for n in 0..frame.len() {
            assert!(decode_control::<Vec<u8>>(&frame[..n]).is_err());
        }
        assert!(decode_control::<Vec<u8>>(&[255; 8]).is_err());
        assert!(encode_control(&vec![0u8; MAX_CONTROL_BYTES]).is_err());
    }
}
