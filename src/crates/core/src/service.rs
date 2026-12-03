//! Shared client for one server instance; UI and tests cannot bypass scope checks.
use crate::ServerEndpoint;
use ed25519_dalek::{SigningKey, VerifyingKey};
use foldvia_protocol::{MAX_CONTROL_BYTES, Permissions, ServerId, VERSION, signaling::*};
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("远程服务器必须使用 HTTPS。明文 HTTP 仅支持本机 127.0.0.1 或 [::1]。")]
    InsecureEndpoint,
    #[error("service request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("server name resolution failed: {0}")]
    Resolution(#[source] std::io::Error),
    #[error("service rejected request ({0})")]
    Rejected(u16),
    #[error("service identity or protocol mismatch")]
    Identity,
    #[error("invalid service response")]
    Response,
    #[error("invalid device proof")]
    Proof,
}
impl ServiceError {
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Rejected(429 | 503))
    }
    pub(crate) fn unavailable(&self) -> bool {
        use std::error::Error;
        if self.retryable() {
            return true;
        }
        if let Self::Resolution(error) = self {
            return !matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::Unsupported
            );
        }
        let Self::Network(error) = self else {
            return false;
        };
        if error.is_timeout() {
            return true;
        }
        let mut cause = error.source();
        while let Some(error) = cause {
            if let Some(error) = error.downcast_ref::<std::io::Error>()
                && foldvia_transport::network_unavailable_io(error)
            {
                return true;
            }
            cause = error.source();
        }
        false
    }
}
#[derive(Clone)]
pub struct ServiceClient {
    http: reqwest::Client,
    endpoint: ServerEndpoint,
    identity: ServerId,
    key: VerifyingKey,
    registration_epoch: [u8; 32],
    network: Option<foldvia_protocol::network::NetworkService>,
}
impl ServiceClient {
    pub async fn connect(
        endpoint: ServerEndpoint,
        expected: Option<ServerId>,
    ) -> Result<Self, ServiceError> {
        if !endpoint.permits_service_requests() {
            return Err(ServiceError::InsecureEndpoint);
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none());
        if endpoint.insecure() {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        let response = http
            .post(format!("{}remotelink/server/status", endpoint.as_str()))
            .send()
            .await
            .map_err(without_url)?;
        let status: ServerStatus = decode(response).await?;
        let key =
            VerifyingKey::from_bytes(&status.signing_key).map_err(|_| ServiceError::Identity)?;
        if status.protocol != VERSION
            || status.server != ServerId::of_key(&key)
            || expected.is_some_and(|id| id != status.server)
            || !status.capabilities.iter().any(|c| c == "sessions-v6")
        {
            return Err(ServiceError::Identity);
        }
        Ok(Self {
            http,
            endpoint,
            identity: status.server,
            key,
            registration_epoch: status.registration_epoch,
            network: status.network,
        })
    }
    pub async fn network_addresses(
        &self,
    ) -> Result<Vec<(std::net::SocketAddr, std::net::SocketAddr, [u8; 32])>, ServiceError> {
        let network = self.network.as_ref().ok_or(ServiceError::Response)?;
        let url = url::Url::parse(self.endpoint.as_str()).map_err(|_| ServiceError::Response)?;
        let host = url
            .host_str()
            .ok_or(ServiceError::Response)?
            .trim_matches(['[', ']']);
        let addresses = tokio::net::lookup_host((host, network.reliable_port))
            .await
            .map_err(ServiceError::Resolution)?;
        let mut result = Vec::new();
        for reliable in addresses {
            let mut media = reliable;
            media.set_port(network.media_port);
            result.push((reliable, media, network.certificate));
        }
        if result.is_empty() {
            return Err(ServiceError::Resolution(std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                "server name resolved to no endpoints",
            )));
        }
        Ok(result)
    }
    pub fn has_network(&self) -> bool {
        self.network.is_some()
    }
    pub(crate) async fn registration_stale(
        &self,
        lease: &DeviceLease,
    ) -> Result<bool, ServiceError> {
        // The stable server pin must still match. A restart invalidates grants,
        // but never constitutes authority for a new remote-control session.
        let current = Self::connect(self.endpoint.clone(), Some(self.identity)).await?;
        if current.registration_epoch != self.registration_epoch {
            return Ok(true);
        }
        match self.poll(lease, 0).await {
            Err(ServiceError::Rejected(401)) => Ok(true),
            Err(error) => Err(error),
            Ok(_) => Ok(false),
        }
    }
    pub fn server(&self) -> ServerId {
        self.identity
    }
    pub fn signing_key(&self) -> &VerifyingKey {
        &self.key
    }
    pub async fn post<T: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        path: &str,
        request: &T,
    ) -> Result<R, ServiceError> {
        decode(self.send(path, request).await?).await
    }
    pub async fn post_empty<T: Serialize + ?Sized>(
        &self,
        path: &str,
        request: &T,
    ) -> Result<(), ServiceError> {
        let response = self.send(path, request).await?;
        if !response.status().is_success() {
            return Err(ServiceError::Rejected(response.status().as_u16()));
        }
        Ok(())
    }
    async fn send<T: Serialize + ?Sized>(
        &self,
        path: &str,
        request: &T,
    ) -> Result<reqwest::Response, ServiceError> {
        if path.is_empty()
            || path.contains("..")
            || !path.bytes().all(|c| c.is_ascii_lowercase() || c == b'/')
        {
            return Err(ServiceError::Response);
        }
        let data = serde_json::to_vec(request).map_err(|_| ServiceError::Response)?;
        if data.len() > MAX_CONTROL_BYTES {
            return Err(ServiceError::Response);
        }
        self.http
            .post(format!("{}remotelink/v4/{path}", self.endpoint.as_str()))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(data)
            .send()
            .await
            .map_err(without_url)
    }
    pub async fn login(
        &self,
        request: &AccountLogin,
        create: bool,
    ) -> Result<AccountSession, ServiceError> {
        let session: AccountSession = self
            .post(
                if create {
                    "account/create"
                } else {
                    "account/login"
                },
                request,
            )
            .await?;
        if session.server != self.identity {
            return Err(ServiceError::Identity);
        }
        Ok(session)
    }
    async fn challenge(
        &self,
        descriptor: &DeviceDescriptor,
        purpose: ProofPurpose,
    ) -> Result<Challenge, ServiceError> {
        let challenge: Challenge = self
            .post(
                "device/challenge",
                &ChallengeRequest {
                    device: descriptor.identity,
                    signing_key: descriptor.signing_key,
                    purpose,
                },
            )
            .await?;
        if challenge.server != self.identity {
            return Err(ServiceError::Identity);
        }
        Ok(challenge)
    }
    pub async fn register(
        &self,
        descriptor: &DeviceDescriptor,
        key: &SigningKey,
    ) -> Result<Registration, ServiceError> {
        descriptor.validate().map_err(|_| ServiceError::Proof)?;
        let challenge = self.challenge(descriptor, ProofPurpose::Register).await?;
        let proof = DeviceProof::sign(challenge, ProofPurpose::Register, descriptor, None, key)
            .map_err(|_| ServiceError::Proof)?;
        self.post(
            "device/register",
            &RegisterDevice {
                device: descriptor.clone(),
                proof,
            },
        )
        .await
    }
    pub async fn bind(
        &self,
        lease: &DeviceLease,
        descriptor: &DeviceDescriptor,
        key: &SigningKey,
        token: &str,
    ) -> Result<(), ServiceError> {
        let challenge = self.challenge(descriptor, ProofPurpose::Bind).await?;
        let proof = DeviceProof::sign(challenge, ProofPurpose::Bind, descriptor, Some(token), key)
            .map_err(|_| ServiceError::Proof)?;
        self.post_empty(
            "device/bind",
            &BindDevice {
                lease: lease.clone(),
                account_token: token.into(),
                proof,
            },
        )
        .await
    }
    pub async fn join(
        &self,
        request: &JoinRequest,
        now: u64,
    ) -> Result<SessionOffer, ServiceError> {
        let offer: SessionOffer = self.post("session/join", request).await?;
        offer
            .verify(&self.key, self.identity, now)
            .map_err(|_| ServiceError::Identity)?;
        if offer.controller.identity != request.controller.device
            || offer.controller_epoch != request.controller.epoch
            || (matches!(&request.target, JoinTarget::ManagedConfirmed { .. })
                && offer.authorization.grant.same_account_bound)
            || match &request.target {
                JoinTarget::Managed { device }
                | JoinTarget::ManagedConfirmed { device }
                | JoinTarget::Invitation { device, .. } => offer.host.identity != *device,
                JoinTarget::Code { .. } => false,
            }
        {
            return Err(ServiceError::Identity);
        }
        Ok(offer)
    }
    pub async fn poll(
        &self,
        lease: &DeviceLease,
        wait_seconds: u8,
    ) -> Result<HostQueue, ServiceError> {
        self.post(
            "device/poll",
            &PollRequest {
                lease: lease.clone(),
                wait_seconds,
            },
        )
        .await
    }
    pub async fn devices(&self, token: &str) -> Result<Vec<ManagedDevice>, ServiceError> {
        let mut devices = Vec::new();
        let mut after = None;
        loop {
            let page: DevicePage = self
                .post(
                    "account/devices",
                    &DevicePageRequest {
                        token: token.into(),
                        after,
                        limit: 16,
                    },
                )
                .await?;
            if page.devices.len() > 16
                || devices.len() + page.devices.len() > 10000
                || page.next.is_some() && (page.next == after || page.devices.is_empty())
            {
                return Err(ServiceError::Response);
            }
            devices.extend(page.devices);
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        devices.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(devices)
    }
    pub async fn admission(
        &self,
        credential: &SessionCredential,
    ) -> Result<Admission, ServiceError> {
        self.post("session/check", credential).await
    }
    pub async fn host_admission(
        &self,
        lease: &DeviceLease,
        session: foldvia_protocol::SessionId,
    ) -> Result<Admission, ServiceError> {
        self.post(
            "session/inspect",
            &HostSessionRequest {
                lease: lease.clone(),
                session,
            },
        )
        .await
    }
    pub async fn consume(
        &self,
        lease: &DeviceLease,
        session: foldvia_protocol::SessionId,
    ) -> Result<Permissions, ServiceError> {
        self.post(
            "session/consume",
            &HostSessionRequest {
                lease: lease.clone(),
                session,
            },
        )
        .await
    }
    pub async fn decide(
        &self,
        lease: &DeviceLease,
        offer: &SessionOffer,
        permissions: Option<Permissions>,
    ) -> Result<(), ServiceError> {
        if offer.host.identity != lease.device || offer.host_epoch != lease.epoch {
            return Err(ServiceError::Identity);
        }
        self.post_empty(
            "session/decision",
            &HostDecision {
                lease: lease.clone(),
                session: offer.authorization.grant.session,
                permissions,
            },
        )
        .await
    }
}
fn without_url(e: reqwest::Error) -> ServiceError {
    ServiceError::Network(e.without_url())
}
async fn decode<T: DeserializeOwned>(mut response: reqwest::Response) -> Result<T, ServiceError> {
    if !response.status().is_success() {
        return Err(ServiceError::Rejected(response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_CONTROL_BYTES as u64)
    {
        return Err(ServiceError::Response);
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(without_url)? {
        if data.len() + chunk.len() > MAX_CONTROL_BYTES {
            return Err(ServiceError::Response);
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| ServiceError::Response)
}

#[cfg(test)]
mod tests {
    use super::ServiceError;
    use std::io::ErrorKind;
    #[tokio::test]
    async fn cleartext_service_is_rejected_before_remote_resolution() {
        let endpoint = super::ServerEndpoint::parse("http://foldvia-test.invalid").unwrap();
        assert!(matches!(
            super::ServiceClient::connect(endpoint, None).await,
            Err(ServiceError::InsecureEndpoint)
        ));
        for address in [
            "http://127.0.0.1:8720",
            "http://[::1]:8720",
            "https://foldvia-test.invalid",
        ] {
            assert!(
                super::ServerEndpoint::parse(address)
                    .unwrap()
                    .permits_service_requests()
            );
        }
    }
    #[test]
    fn resolution_outages_retry_but_invalid_authority_and_permissions_do_not() {
        for kind in [ErrorKind::NotFound, ErrorKind::TimedOut, ErrorKind::Other] {
            assert!(ServiceError::Resolution(kind.into()).unavailable());
        }
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidInput,
            ErrorKind::Unsupported,
        ] {
            assert!(!ServiceError::Resolution(kind.into()).unavailable());
        }
        assert!(!ServiceError::Identity.unavailable());
        assert!(!ServiceError::Response.unavailable());
    }
}
