//! Scope-bound persistent identities and OS-protected account credentials.
use crate::{
    ServerEndpoint,
    service::{ServiceClient, ServiceError},
};
use ed25519_dalek::SigningKey;
use foldvia_platform::{PlatformError, load_settings, save_settings, vault};
use foldvia_protocol::{DeviceId, NoiseKey, ServerId, signaling::*};
use foldvia_transport::DeviceIdentity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error(transparent)]
    Protocol(#[from] foldvia_protocol::ProtocolError),
    #[error(transparent)]
    Platform(#[from] PlatformError),
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error("corrupt private identity store")]
    Corrupt,
    #[error("saved account belongs to another server")]
    Scope,
}
#[derive(Serialize, Deserialize)]
struct Trust {
    endpoint: String,
    server: ServerId,
}
fn label(value: &[u8]) -> String {
    hex::encode(Sha256::digest(value))
}
pub fn trusted_server(
    root: &Path,
    endpoint: &ServerEndpoint,
) -> Result<Option<ServerId>, IdentityError> {
    let path = root
        .join("trust")
        .join(format!("{}.json", label(endpoint.as_str().as_bytes())));
    let trust = load_settings::<Trust>(&path)?;
    match trust {
        Some(t) if t.endpoint != endpoint.as_str() => Err(IdentityError::Corrupt),
        Some(t) => Ok(Some(t.server)),
        None => Ok(None),
    }
}
pub struct DeviceProfile {
    signing: SigningKey,
    noise: DeviceIdentity,
    account_path: PathBuf,
    server: Option<ServerId>,
}
impl DeviceProfile {
    pub fn lan(root: &Path) -> Result<Self, IdentityError> {
        Self::open(root, "independent-lan-v3", None)
    }
    pub fn server(
        root: &Path,
        endpoint: &ServerEndpoint,
        api: &ServiceClient,
    ) -> Result<Self, IdentityError> {
        let previous = trusted_server(root, endpoint)?;
        if previous.is_some_and(|s| s != api.server()) {
            return Err(IdentityError::Scope);
        }
        let profile = Self::open(
            root,
            &format!("{}:{}", endpoint.as_str(), hex::encode(api.server().0)),
            Some(api.server()),
        )?;
        let path = root
            .join("trust")
            .join(format!("{}.json", label(endpoint.as_str().as_bytes())));
        if previous.is_none() {
            save_settings(
                &path,
                &Trust {
                    endpoint: endpoint.as_str().into(),
                    server: api.server(),
                },
            )?;
        }
        Ok(profile)
    }
    fn open(root: &Path, scope: &str, server: Option<ServerId>) -> Result<Self, IdentityError> {
        let directory = root.join("profiles").join(label(scope.as_bytes()));
        let path = directory.join("identity.json");
        let secret = match vault::load(&path)? {
            Some(secret) => secret,
            None => {
                let mut secret = Zeroizing::new(Vec::with_capacity(64));
                secret.extend_from_slice(&rand::random::<[u8; 32]>());
                secret.extend_from_slice(&rand::random::<[u8; 32]>());
                vault::save(&path, &secret)?;
                secret
            }
        };
        if secret.len() != 64 {
            return Err(IdentityError::Corrupt);
        }
        let signing = SigningKey::from_bytes(
            secret[..32]
                .try_into()
                .map_err(|_| IdentityError::Corrupt)?,
        );
        let noise = DeviceIdentity::from_secret(
            secret[32..]
                .try_into()
                .map_err(|_| IdentityError::Corrupt)?,
        );
        Ok(Self {
            signing,
            noise,
            account_path: directory.join("account.json"),
            server,
        })
    }
    pub(crate) fn network_hello(
        &self,
        connection: &quinn::Connection,
        lease: DeviceLease,
        action: foldvia_protocol::network::NetworkAction,
    ) -> Result<foldvia_protocol::network::NetworkHello, IdentityError> {
        use ed25519_dalek::Signer;
        let mut hello = foldvia_protocol::network::NetworkHello {
            lease,
            action,
            signature: Vec::new(),
        };
        let mut exporter = [0; 32];
        connection
            .export_keying_material(&mut exporter, b"RemoteLink server network v4", b"")
            .map_err(|_| IdentityError::Scope)?;
        hello.signature = self
            .signing
            .sign(
                &hello
                    .signing_bytes(&exporter)
                    .map_err(|_| IdentityError::Scope)?,
            )
            .to_bytes()
            .to_vec();
        Ok(hello)
    }
    pub(crate) fn punch_hello(
        &self,
        connection: &quinn::Connection,
        authorization: foldvia_protocol::SignedGrant,
        peer: DeviceDescriptor,
    ) -> Result<foldvia_protocol::network::PunchHello, IdentityError> {
        use ed25519_dalek::Signer;
        let mut hello = foldvia_protocol::network::PunchHello {
            authorization,
            peer,
            signature: Vec::new(),
        };
        let mut exporter = [0; 32];
        connection
            .export_keying_material(&mut exporter, b"RemoteLink peer punch v4", b"")
            .map_err(|_| IdentityError::Scope)?;
        hello.signature = self
            .signing
            .sign(
                &hello
                    .signing_bytes(&exporter)
                    .map_err(|_| IdentityError::Scope)?,
            )
            .to_bytes()
            .to_vec();
        Ok(hello)
    }
    pub fn identity(&self) -> DeviceId {
        DeviceId::of_key(&self.signing.verifying_key())
    }
    pub fn noise_key(&self) -> NoiseKey {
        self.noise.public
    }
    pub(crate) fn sign_lan(
        &self,
        grant: foldvia_protocol::Grant,
    ) -> Result<foldvia_protocol::SignedGrant, IdentityError> {
        if self.server.is_some()
            || !matches!(grant.scope,foldvia_protocol::GrantScope::Lan{host,..} if host==self.identity())
        {
            return Err(IdentityError::Scope);
        }
        foldvia_protocol::SignedGrant::sign(grant, &self.signing).map_err(|_| IdentityError::Scope)
    }
    pub fn descriptor(
        &self,
        name: String,
        certificate: [u8; 32],
        direct: Vec<PeerAddress>,
    ) -> Result<DeviceDescriptor, IdentityError> {
        Ok(DeviceDescriptor {
            server: self.server,
            identity: self.identity(),
            noise: self.noise.public,
            signing_key: self.signing.verifying_key().to_bytes(),
            name,
            certificate,
            direct,
            signature: Vec::new(),
        }
        .sign(&self.signing)?)
    }
    pub async fn register(
        &self,
        api: &ServiceClient,
        descriptor: &DeviceDescriptor,
    ) -> Result<Registration, IdentityError> {
        if self.server != Some(api.server()) || descriptor.identity != self.identity() {
            return Err(IdentityError::Scope);
        }
        Ok(api.register(descriptor, &self.signing).await?)
    }
    pub async fn bind(
        &self,
        api: &ServiceClient,
        lease: &DeviceLease,
        descriptor: &DeviceDescriptor,
        account: &AccountSession,
    ) -> Result<(), IdentityError> {
        if self.server != Some(api.server()) || account.server != api.server() {
            return Err(IdentityError::Scope);
        }
        Ok(api
            .bind(lease, descriptor, &self.signing, &account.token)
            .await?)
    }
    pub fn account(&self) -> Result<Option<AccountSession>, IdentityError> {
        let Some(secret) = vault::load(&self.account_path)? else {
            return Ok(None);
        };
        let record: Option<AccountSession> =
            serde_json::from_slice(&secret).map_err(|_| IdentityError::Corrupt)?;
        if record
            .as_ref()
            .is_some_and(|a| Some(a.server) != self.server)
        {
            return Err(IdentityError::Scope);
        }
        Ok(record)
    }
    pub fn save_account(&self, account: Option<&AccountSession>) -> Result<(), IdentityError> {
        if account.is_some_and(|a| Some(a.server) != self.server) || self.server.is_none() {
            return Err(IdentityError::Scope);
        }
        let encoded =
            Zeroizing::new(serde_json::to_vec(&account).map_err(|_| IdentityError::Corrupt)?);
        vault::save(&self.account_path, &encoded)?;
        Ok(())
    }
    pub fn noise(&self) -> &DeviceIdentity {
        &self.noise
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_survives_reload_and_lan_does_not_accept_accounts() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/profiles")
            .join(format!("{}", std::process::id()));
        let a = DeviceProfile::lan(&root).unwrap();
        let b = DeviceProfile::lan(&root).unwrap();
        assert_eq!(a.identity(), b.identity());
        assert_eq!(a.noise_key(), b.noise_key());
        assert!(a.save_account(None).is_err());
        assert!(a.account().unwrap().is_none());
        let c = DeviceProfile::open(&root, "another-scope", Some(ServerId::random())).unwrap();
        assert_ne!(a.identity(), c.identity());
    }
}
