//! One signed server registration and account revalidation attempt.
use super::*;

pub(super) struct Retry {
    pub deadline: tokio::time::Instant,
    seconds: u64,
}
impl Retry {
    pub(super) fn new() -> Self {
        Self {
            deadline: tokio::time::Instant::now()
                + Duration::from_secs(foldvia_protocol::AUTHORIZATION_SECONDS),
            seconds: 1,
        }
    }
    pub(super) fn pause(&mut self) -> Duration {
        let millis = rand::Rng::gen_range(
            &mut rand::thread_rng(),
            self.seconds * 750..=self.seconds * 1250,
        );
        self.seconds = (self.seconds * 2).min(8);
        Duration::from_millis(millis)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("重新连接超时，请重新发起连接。")]
    Deadline,
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error(transparent)]
    Peer(#[from] PeerError),
    #[error(transparent)]
    Service(#[from] ServiceError),
}
impl Failure {
    pub(super) fn unavailable(&self) -> bool {
        match self {
            Self::Service(error)
            | Self::Identity(IdentityError::Service(error))
            | Self::Peer(PeerError::Service(error))
            | Self::Peer(PeerError::Identity(IdentityError::Service(error))) => error.unavailable(),
            Self::Peer(error) => error.path_unavailable(),
            _ => false,
        }
    }
}
pub(super) async fn start(
    root: PathBuf,
    endpoint: crate::ServerEndpoint,
    name: String,
    blocked: bool,
    login: LoginState,
) -> Result<(Arc<PeerNode>, Option<AccountSession>, bool), Failure> {
    let pin = trusted_server(&root, &endpoint)?;
    let api = ServiceClient::connect(endpoint.clone(), pin).await?;
    let profile = DeviceProfile::server(&root, &endpoint, &api)?;
    let saved = login.restore(&profile)?;
    let node = Arc::new(PeerNode::start(api.clone(), profile, name, ([0u16; 8], 0).into()).await?);
    api.post_empty(
        "device/configure",
        &ConfigureDevice {
            lease: node.lease.clone(),
            allow_incoming: !blocked,
            account_control: true,
        },
    )
    .await?;
    let mut signed_out = false;
    let account = if let Some(saved) = saved {
        if saved.expires <= unix_time() {
            node.profile().save_account(None)?;
            signed_out = true;
            None
        } else {
            match node
                .profile()
                .bind(&api, &node.lease, &node.descriptor, &saved)
                .await
            {
                Ok(()) => Some(saved),
                Err(IdentityError::Service(ServiceError::Rejected(401))) => {
                    node.profile().save_account(None)?;
                    signed_out = true;
                    None
                }
                Err(error) => return Err(error.into()),
            }
        }
    } else {
        None
    };
    Ok((node, account, signed_out))
}
