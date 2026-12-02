//! Versioned signaling shared by the service and clients. No bearer appears in a URL.
use crate::{DeviceId, NoiseKey, Permissions, ProtocolError, ServerId, SignedGrant};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountLogin {
    pub name: String,
    pub password: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSession {
    pub name: String,
    pub token: String,
    pub expires: u64,
    pub server: ServerId,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryCode {
    pub code: Secret,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRequest {
    pub token: String,
    pub password: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordReset {
    pub name: String,
    pub code: Secret,
    pub password: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerStatus {
    pub protocol: u16,
    pub server: ServerId,
    /// Volatile authorization directory generation, renewed on service restart.
    pub registration_epoch: [u8; 32],
    pub signing_key: [u8; 32],
    pub capabilities: Vec<String>,
    pub network: Option<crate::network::NetworkService>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub [u8; 32]);
impl Secret {
    pub fn random() -> Self {
        Self(rand::random())
    }
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.0).into()
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProofPurpose {
    Register,
    Bind,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeRequest {
    pub device: DeviceId,
    pub signing_key: [u8; 32],
    pub purpose: ProofPurpose,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Challenge {
    pub server: ServerId,
    pub nonce: [u8; 32],
    pub expires: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerAddress {
    pub reliable: SocketAddr,
    pub media: SocketAddr,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceDescriptor {
    pub server: Option<ServerId>,
    pub identity: DeviceId,
    pub noise: NoiseKey,
    pub signing_key: [u8; 32],
    pub name: String,
    pub certificate: [u8; 32],
    pub direct: Vec<PeerAddress>,
    pub signature: Vec<u8>,
}
impl DeviceDescriptor {
    pub fn verify_scope(&self, scope: crate::GrantScope) -> Result<(), ProtocolError> {
        match scope {
            crate::GrantScope::Server(server) => self.verify_server(server),
            crate::GrantScope::Lan { .. } if self.server.is_none() => self.validate(),
            _ => Err(ProtocolError::Authorization),
        }
    }
    pub fn verify_server(&self, server: ServerId) -> Result<(), ProtocolError> {
        if self.server != Some(server) {
            return Err(ProtocolError::Authorization);
        }
        self.validate()
    }
    fn binding_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut bytes = b"RemoteLink device key binding v3\0".to_vec();
        bytes.extend_from_slice(
            &serde_json::to_vec(&(
                self.server,
                self.identity,
                self.noise,
                self.signing_key,
                &self.name,
                self.certificate,
                &self.direct,
            ))
            .map_err(|_| ProtocolError::Malformed)?,
        );
        Ok(bytes)
    }
    pub fn sign(mut self, key: &SigningKey) -> Result<Self, ProtocolError> {
        if key.verifying_key().to_bytes() != self.signing_key {
            return Err(ProtocolError::Authorization);
        }
        self.signature = key.sign(&self.binding_bytes()?).to_bytes().to_vec();
        self.validate()?;
        Ok(self)
    }
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.name.trim().is_empty()
            || self.name.len() > 160
            || self.name.chars().any(char::is_control)
            || self.direct.len() > 8
            || self.direct.iter().any(|p| {
                p.reliable.port() == 0
                    || p.media.port() == 0
                    || p.reliable.ip().is_unspecified()
                    || p.media.ip().is_unspecified()
                    || p.reliable.ip().is_multicast()
                    || p.media.ip().is_multicast()
            })
        {
            return Err(ProtocolError::Malformed);
        }
        let key = VerifyingKey::from_bytes(&self.signing_key)
            .map_err(|_| ProtocolError::Authorization)?;
        if self.identity != DeviceId::of_key(&key) {
            return Err(ProtocolError::Authorization);
        }
        let signature =
            Signature::from_slice(&self.signature).map_err(|_| ProtocolError::Authorization)?;
        key.verify_strict(&self.binding_bytes()?, &signature)
            .map_err(|_| ProtocolError::Authorization)?;
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProof {
    pub challenge: Challenge,
    pub signature: Vec<u8>,
}
fn proof_bytes(
    challenge: &Challenge,
    purpose: ProofPurpose,
    descriptor: &DeviceDescriptor,
    token: Option<&str>,
) -> Result<Vec<u8>, ProtocolError> {
    let mut bytes = b"RemoteLink device possession v3\0".to_vec();
    bytes.extend_from_slice(&challenge.server.0);
    bytes.extend_from_slice(&challenge.nonce);
    bytes.extend_from_slice(&challenge.expires.to_be_bytes());
    bytes.push(match purpose {
        ProofPurpose::Register => 1,
        ProofPurpose::Bind => 2,
    });
    bytes.extend_from_slice(&serde_json::to_vec(descriptor).map_err(|_| ProtocolError::Malformed)?);
    bytes.extend_from_slice(&Sha256::digest(token.unwrap_or("").as_bytes()));
    Ok(bytes)
}
impl DeviceProof {
    pub fn sign(
        challenge: Challenge,
        purpose: ProofPurpose,
        device: &DeviceDescriptor,
        token: Option<&str>,
        key: &SigningKey,
    ) -> Result<Self, ProtocolError> {
        if key.verifying_key().to_bytes() != device.signing_key {
            return Err(ProtocolError::Authorization);
        }
        let signature = key
            .sign(&proof_bytes(&challenge, purpose, device, token)?)
            .to_bytes()
            .to_vec();
        Ok(Self {
            challenge,
            signature,
        })
    }
    pub fn verify(
        &self,
        server: ServerId,
        purpose: ProofPurpose,
        device: &DeviceDescriptor,
        token: Option<&str>,
        now: u64,
    ) -> Result<(), ProtocolError> {
        device.verify_server(server)?;
        if self.challenge.server != server
            || self.challenge.expires <= now
            || self.challenge.expires > now.saturating_add(60)
        {
            return Err(ProtocolError::Authorization);
        }
        let key = VerifyingKey::from_bytes(&device.signing_key)
            .map_err(|_| ProtocolError::Authorization)?;
        let signature =
            Signature::from_slice(&self.signature).map_err(|_| ProtocolError::Authorization)?;
        key.verify_strict(
            &proof_bytes(&self.challenge, purpose, device, token)?,
            &signature,
        )
        .map_err(|_| ProtocolError::Authorization)
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterDevice {
    pub device: DeviceDescriptor,
    pub proof: DeviceProof,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceLease {
    pub device: DeviceId,
    pub secret: Secret,
    pub epoch: [u8; 32],
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub lease: DeviceLease,
    pub number: String,
    pub pin: String,
    pub invitation: Secret,
    pub expires: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindDevice {
    pub lease: DeviceLease,
    pub account_token: String,
    pub proof: DeviceProof,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedDevice {
    pub device: DeviceId,
    pub name: String,
    pub online: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePageRequest {
    pub token: String,
    pub after: Option<DeviceId>,
    pub limit: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePage {
    pub devices: Vec<ManagedDevice>,
    pub next: Option<DeviceId>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountCredential {
    pub token: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceOperation {
    pub token: String,
    pub device: DeviceId,
    pub name: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JoinTarget {
    Code {
        number: String,
        pin: String,
    },
    Invitation {
        device: DeviceId,
        secret: Secret,
    },
    Managed {
        device: DeviceId,
    },
    /// Same ownership check as Managed, with prompt required on the host.
    ManagedConfirmed {
        device: DeviceId,
    },
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinRequest {
    pub controller: DeviceLease,
    pub account_token: String,
    pub target: JoinTarget,
    pub permissions: Permissions,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionOffer {
    pub authorization: SignedGrant,
    pub host: DeviceDescriptor,
    pub host_epoch: [u8; 32],
    pub controller: DeviceDescriptor,
    pub controller_epoch: [u8; 32],
    pub requester: String,
    pub relay_secret: Secret,
}
impl SessionOffer {
    pub fn verify(
        &self,
        key: &VerifyingKey,
        server: ServerId,
        now: u64,
    ) -> Result<crate::VerifiedGrant, ProtocolError> {
        self.host.verify_server(server)?;
        self.controller.verify_server(server)?;
        let grant = &self.authorization.grant;
        if grant.host_noise != self.host.noise
            || grant.controller_noise != self.controller.noise
            || grant.host_epoch != self.host_epoch
            || grant.controller_epoch != self.controller_epoch
        {
            return Err(ProtocolError::Authorization);
        }
        self.authorization.verify(
            key,
            server,
            self.host.identity,
            self.controller.identity,
            now,
        )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRole {
    Host,
    Controller,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCredential {
    pub session: crate::SessionId,
    pub role: SessionRole,
    pub secret: Secret,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollRequest {
    pub lease: DeviceLease,
    pub wait_seconds: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostQueue {
    pub offers: Vec<SessionOffer>,
    pub paths: Vec<crate::network::PathRequest>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostDecision {
    pub lease: DeviceLease,
    pub session: crate::SessionId,
    pub permissions: Option<Permissions>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostSessionRequest {
    pub lease: DeviceLease,
    pub session: crate::SessionId,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Admission {
    Pending,
    Approved(Permissions),
    Denied,
    /// Authenticated old grant whose device registration is no longer current.
    RegistrationExpired,
    Expired,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigureDevice {
    pub lease: DeviceLease,
    pub allow_incoming: bool,
    pub account_control: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamPurpose {
    Control,
    Files,
    Clipboard,
}
impl StreamPurpose {
    pub fn permitted(self, permissions: Permissions) -> bool {
        match self {
            Self::Control => true, // Every session needs its initial authenticated control stream.
            Self::Files => permissions.files,
            Self::Clipboard => permissions.clipboard,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionHello {
    pub authorization: SignedGrant,
    pub purpose: StreamPurpose,
    pub permissions: Permissions,
    pub peer: DeviceDescriptor,
}

/// Sent inside the authenticated control channel after native UDP round-trip
/// validation. A connection is usable only after the host commits its grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SessionReady {
    PathsValidated(crate::SessionId),
    Committed(crate::SessionId),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_binding_cannot_substitute_keys_endpoints_or_server_scope() {
        let key = SigningKey::from_bytes(&[9; 32]);
        let server = ServerId([3; 32]);
        let device = DeviceDescriptor {
            server: Some(server),
            identity: DeviceId::of_key(&key.verifying_key()),
            noise: NoiseKey([4; 32]),
            signing_key: key.verifying_key().to_bytes(),
            name: "Owned device".into(),
            certificate: [5; 32],
            direct: vec![PeerAddress {
                reliable: "127.0.0.1:5001".parse().unwrap(),
                media: "127.0.0.1:5002".parse().unwrap(),
            }],
            signature: Vec::new(),
        }
        .sign(&key)
        .unwrap();
        assert!(device.verify_server(server).is_ok());
        assert!(device.verify_server(ServerId([6; 32])).is_err());
        for part in 0..7 {
            let mut substituted = device.clone();
            match part {
                0 => substituted.noise = NoiseKey([7; 32]),
                1 => substituted.certificate = [7; 32],
                2 => substituted.direct[0].media.set_port(6002),
                3 => substituted.server = Some(ServerId([7; 32])),
                4 => substituted.name = "Impersonator".into(),
                5 => substituted.signature[0] ^= 1,
                _ => substituted.server = None,
            }
            assert!(
                substituted.validate().is_err(),
                "accepted substituted binding field {part}"
            );
        }
        let mut missing = device;
        missing.signature.clear();
        assert!(missing.validate().is_err());
    }
}
