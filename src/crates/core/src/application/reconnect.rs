//! Ephemeral outgoing connection intent. Actor alone owns retry visibility and
//! cancellation; every attempt obtains fresh authority through the normal path.
use super::*;
use zeroize::Zeroize;

pub(super) struct Intent {
    pub(super) connection: ConnectionId,
    target: JoinTarget,
    permissions: Permissions,
    expected: Option<DeviceId>,
}
impl Drop for Intent {
    fn drop(&mut self) {
        if let JoinTarget::Code { pin, .. } = &mut self.target {
            pin.zeroize();
        }
    }
}
pub(super) struct Outgoing {
    pub peer: ConnectedPeer,
    pub intent: Arc<Intent>,
}
pub(super) struct Recovering {
    pub view: SessionView,
    pub abort: Option<AbortHandle>,
    intent: Arc<Intent>,
    deadline: tokio::time::Instant,
}
impl Recovering {
    pub(super) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
}
pub(super) enum Dialer {
    Lan(Arc<crate::lan::LanNode>),
    Server(Arc<PeerNode>, String),
}
struct Failure {
    temporary: bool,
    message: String,
}
impl From<ServiceError> for Failure {
    fn from(error: ServiceError) -> Self {
        Self {
            temporary: error.unavailable(),
            message: error.to_string(),
        }
    }
}
impl From<PeerError> for Failure {
    fn from(error: PeerError) -> Self {
        let temporary = error.path_unavailable()
            || matches!(&error, PeerError::Service(error) if error.unavailable());
        Self {
            temporary,
            message: error.to_string(),
        }
    }
}
fn terminal(message: &str) -> Failure {
    Failure {
        temporary: false,
        message: message.into(),
    }
}

struct PendingAuthorization {
    api: ServiceClient,
    credential: Option<SessionCredential>,
}
impl Drop for PendingAuthorization {
    fn drop(&mut self) {
        if let Some(credential) = self.credential.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let api = self.api.clone();
            runtime.spawn(async move {
                let _ = api.post_empty("session/finish", &credential).await;
            });
        }
    }
}
impl Dialer {
    async fn connect(&self, intent: &Intent) -> Result<(ConnectedPeer, DeviceId), Failure> {
        let peer = match self {
            Self::Lan(lan) => {
                let JoinTarget::Code { number, pin } = &intent.target else {
                    return Err(terminal("局域网独立连接请使用控制码与验证码。"));
                };
                let candidates = lan.discover(number).await.map_err(Failure::from)?;
                let mut connected = None;
                for candidate in candidates {
                    if intent
                        .expected
                        .is_some_and(|expected| expected != candidate.identity)
                    {
                        return Err(terminal("设备身份已变化，已停止重新连接。"));
                    }
                    match lan
                        .connect(
                            &candidate,
                            number.clone(),
                            zeroize::Zeroizing::new(pin.clone()),
                            intent.permissions,
                        )
                        .await
                    {
                        Ok(peer) => {
                            connected = Some((peer, candidate.identity));
                            break;
                        }
                        Err(error) if error.path_unavailable() => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                connected.ok_or_else(|| Failure {
                    temporary: true,
                    message: "暂时无法连接局域网设备。".into(),
                })?
            }
            Self::Server(node, token) => {
                let result = node
                    .api()
                    .join(
                        &JoinRequest {
                            controller: node.lease.clone(),
                            account_token: token.clone(),
                            target: intent.target.clone(),
                            permissions: intent.permissions,
                        },
                        unix_time(),
                    )
                    .await;
                let offer = match result {
                    Err(ServiceError::Rejected(401)) => {
                        let stale = node.api().registration_stale(&node.lease).await?;
                        return Err(Failure {
                            temporary: stale,
                            message: "连接授权已失效或设备正在重新注册。".into(),
                        });
                    }
                    Err(error) => return Err(error.into()),
                    Ok(offer) => offer,
                };
                let credential = SessionCredential {
                    session: offer.authorization.grant.session,
                    role: SessionRole::Controller,
                    secret: offer.relay_secret.clone(),
                };
                let mut pending = PendingAuthorization {
                    api: node.api().clone(),
                    credential: Some(credential.clone()),
                };
                if intent
                    .expected
                    .is_some_and(|expected| expected != offer.host.identity)
                {
                    return Err(terminal("设备身份已变化，已停止重新连接。"));
                }
                let peer = tokio::time::timeout(Duration::from_secs(110), async {
                    let approved = loop {
                        match node.api().admission(&credential).await? {
                            Admission::Approved(permissions) => break permissions,
                            Admission::Pending => {
                                tokio::time::sleep(Duration::from_millis(300)).await
                            }
                            Admission::RegistrationExpired => {
                                return Err(Failure {
                                    temporary: true,
                                    message: "设备注册已变化，正在重新请求授权。".into(),
                                });
                            }
                            _ => return Err(terminal("对方拒绝请求或授权已过期。")),
                        }
                    };
                    node.connect_auto(&offer, approved)
                        .await
                        .map_err(Failure::from)
                })
                .await
                .map_err(|_| terminal("连接授权或验证超时。"))??;
                drop(pending.credential.take());
                (peer, offer.host.identity)
            }
        };
        Ok(peer)
    }
}
pub(super) async fn initial(
    dialer: Dialer,
    target: JoinTarget,
    permissions: Permissions,
) -> Result<Outgoing, String> {
    let mut intent = Intent {
        connection: ConnectionId::new(),
        target,
        permissions,
        expected: None,
    };
    let (peer, identity) = dialer
        .connect(&intent)
        .await
        .map_err(|error| error.message)?;
    intent.expected = Some(identity);
    // Reconnection can only request the permissions actually approved.
    intent.permissions = peer.permissions();
    Ok(Outgoing {
        peer,
        intent: Arc::new(intent),
    })
}
async fn restore(
    dialer: Dialer,
    intent: Arc<Intent>,
    deadline: tokio::time::Instant,
) -> Result<Outgoing, String> {
    // One authorization window, including human confirmation. No persistent
    // history, unlimited retry loop, old grant, file or clipboard replay.
    let mut delay = 1u64;
    loop {
        let pause = Duration::from_millis(rand::Rng::gen_range(
            &mut rand::thread_rng(),
            delay * 750..=delay * 1250,
        ));
        tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + pause)).await;
        if tokio::time::Instant::now() >= deadline {
            return Err("重新连接超时，请重新发起连接。".into());
        }
        match tokio::time::timeout_at(deadline, dialer.connect(&intent)).await {
            Ok(Ok((peer, _))) => return Ok(Outgoing { peer, intent }),
            Ok(Err(error)) if !error.temporary => return Err(error.message),
            Ok(Err(_)) if tokio::time::Instant::now() < deadline => {
                delay = (delay * 2).min(8);
            }
            _ => return Err("重新连接超时，请重新发起连接。".into()),
        }
    }
}
impl Actor {
    pub(super) fn recover(&mut self, id: SessionId, mut session: Session) {
        let Some(intent) = session.intent.take() else {
            return;
        };
        let mut view = session.view.clone();
        view.files = false;
        view.clipboard = false;
        view.audio = false;
        view.clipboard_sending = false;
        view.clipboard_bytes = 0;
        view.clipboard_id = 0;
        view.transfer = None;
        view.media = "连接中断，正在重新请求授权…".into();
        self.recovering.insert(
            id,
            Recovering {
                view,
                abort: None,
                intent,
                deadline: tokio::time::Instant::now()
                    + Duration::from_secs(foldvia_protocol::AUTHORIZATION_SECONDS),
            },
        );
        self.resume_recovery();
        self.snapshot.status = "连接中断，正在重新请求授权；可点击断开停止。".into();
    }
    pub(super) fn pause_for_registration(&mut self) -> HashMap<SessionId, Recovering> {
        let sessions = std::mem::take(&mut self.sessions);
        // Do not redial through the node that is being retired.
        let node = self.node.take();
        for (id, session) in sessions {
            if session.termination.can_restore(&session.connection) {
                // Relay connections have their own Quinn endpoint. Close the
                // actual session before abort drops its reliable control stream.
                session
                    .termination
                    .registration_expired(&session.connection);
                self.recover(id, session);
            }
        }
        self.node = node;
        if let Some(node) = &self.node {
            node.registration_expired();
        }
        let mut pending = std::mem::take(&mut self.recovering);
        for recovery in pending.values_mut() {
            if let Some(abort) = recovery.abort.take() {
                abort.abort();
            }
            recovery.view.media = "正在恢复服务注册，随后重新请求授权…".into();
        }
        pending.retain(|_, recovery| recovery.deadline > tokio::time::Instant::now());
        pending
    }
    pub(super) fn resume_recovery(&mut self) {
        self.expire_recovery();
        for (&id, recovery) in &mut self.recovering {
            if recovery.abort.is_some() {
                continue;
            }
            let dialer = if let Some(lan) = self.lan.clone() {
                Dialer::Lan(lan)
            } else if let (Some(node), Some(account)) = (self.node.clone(), self.login.credential())
            {
                Dialer::Server(node, account.token.clone())
            } else {
                continue;
            };
            let intent = recovery.intent.clone();
            let deadline = recovery.deadline;
            recovery.abort = Some(self.jobs.spawn(async move {
                Event::Restored(id, restore(dialer, intent, deadline).await)
            }));
        }
    }
    pub(super) fn expire_recovery(&mut self) {
        let now = tokio::time::Instant::now();
        let before = self.recovering.len();
        self.recovering.retain(|_, recovery| {
            if recovery.deadline > now {
                return true;
            }
            if let Some(abort) = recovery.abort.take() {
                abort.abort();
            }
            false
        });
        if before != self.recovering.len() {
            self.snapshot.status = "重新连接超时，请重新发起连接。".into();
        }
    }
    pub(super) fn cancel_recovery(&mut self) {
        for (_, recovery) in self.recovering.drain() {
            if let Some(abort) = recovery.abort {
                abort.abort();
            }
        }
    }
}
