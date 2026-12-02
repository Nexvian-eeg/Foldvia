//! Independent LAN authority. No server account, lease, or server key enters this module.
mod discovery;
mod pake;
use crate::{
    GrantLedger,
    identity::DeviceProfile,
    peer::{ConnectedPeer, LocalEndpoint, PeerError, PendingConnection, link::SessionContext, now},
};
pub use discovery::Candidate;
use foldvia_protocol::{
    Grant, GrantScope, Permissions, Route, SessionId, SignedGrant, signaling::DeviceDescriptor,
};
use foldvia_transport::{self as transport, TransportError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use zeroize::Zeroizing;

const PIN_SECONDS: u64 = 600;
pub const DISCOVERY_PORT: u16 = 47983;
pub struct Consent {
    pub session: SessionId,
    pub peer: DeviceDescriptor,
    pub permissions: Permissions,
    /// None rejects; Some carries the per-session permissions the host granted.
    pub decision: oneshot::Sender<Option<Permissions>>,
}
pub struct Credential {
    pub pin: Zeroizing<String>,
    pub expires: u64,
    revision: [u8; 32],
    password: pake::Password,
}
impl Credential {
    fn new(id: foldvia_protocol::DeviceId) -> Result<Arc<Self>, PeerError> {
        use rand::Rng;
        let pin = Zeroizing::new(format!(
            "{:06}",
            rand::thread_rng().gen_range(0..1_000_000u32)
        ));
        let password = pake::Password::new(pin.as_bytes(), &id.0)?;
        Ok(Arc::new(Self {
            pin,
            expires: now() + PIN_SECONDS,
            revision: rand::random(),
            password,
        }))
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Start {
    peer: DeviceDescriptor,
    epoch: [u8; 32],
    number: String,
    permissions: Permissions,
    request: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
struct Host {
    peer: DeviceDescriptor,
    epoch: [u8; 32],
    scope: GrantScope,
    revision: [u8; 32],
}
#[derive(Serialize, Deserialize)]
struct Response {
    host: Host,
    response: Vec<u8>,
}
pub struct LanNode {
    pub io: Arc<LocalEndpoint>,
    pub number: String,
    epoch: [u8; 32],
    scope: GrantScope,
    credentials: watch::Receiver<Arc<Credential>>,
    rotate: mpsc::Sender<oneshot::Sender<Result<(), String>>>,
    credential_task: tokio::task::JoinHandle<()>,
    discovery: Vec<tokio::task::JoinHandle<()>>,
    consent: mpsc::Sender<Consent>,
    blocked: watch::Sender<bool>,
    attempts: Mutex<VecDeque<(Instant, [u8; 16])>>,
    authentication: Arc<Semaphore>,
    ledger: Mutex<GrantLedger>,
    discovery_port: u16,
}
impl LanNode {
    pub async fn start(
        profile: DeviceProfile,
        name: String,
        bind: SocketAddr,
        discovery_port: u16,
        blocked: bool,
        consent: mpsc::Sender<Consent>,
    ) -> Result<Arc<Self>, PeerError> {
        let io = LocalEndpoint::bind(profile, name, bind)?;
        if io.descriptor.server.is_some() {
            return Err(PeerError::Authorization);
        }
        let id = io.descriptor.identity;
        let number = format!(
            "{:09}",
            u64::from_be_bytes(id.0[..8].try_into().map_err(|_| PeerError::Authorization)?)
                % 1_000_000_000
        );
        let credential = tokio::task::spawn_blocking(move || Credential::new(id))
            .await
            .map_err(|_| PeerError::Authorization)??;
        let (credential_tx, credentials) = watch::channel(credential);
        let (rotate, mut requests) = mpsc::channel::<oneshot::Sender<Result<(), String>>>(1);
        let discovery = discovery::listen(&io, &number, bind, discovery_port)?;
        let credential_task = tokio::spawn(async move {
            loop {
                let expires = credential_tx.borrow().expires;
                let request = tokio::select! {
                    request=requests.recv()=>match request {Some(r)=>Some(r),None=>break},
                    _=tokio::time::sleep(Duration::from_secs(expires.saturating_sub(now())))=>None,
                };
                let next = tokio::task::spawn_blocking(move || Credential::new(id)).await;
                match next {
                    Ok(Ok(next)) => {
                        credential_tx.send_replace(next);
                        if let Some(r) = request {
                            let _ = r.send(Ok(()));
                        }
                    }
                    _ => {
                        tracing::error!("LAN credential rotation failed");
                        if let Some(r) = request {
                            let _ = r.send(Err("LAN credential rotation failed".into()));
                        }
                        break;
                    }
                }
            }
        });
        let scope = GrantScope::Lan {
            host: id,
            instance: rand::random(),
        };
        let (blocked, _) = watch::channel(blocked);
        Ok(Arc::new(Self {
            io,
            number,
            epoch: rand::random(),
            scope,
            credentials,
            rotate,
            credential_task,
            discovery,
            consent,
            blocked,
            attempts: Mutex::new(VecDeque::new()),
            authentication: Arc::new(Semaphore::new(2)),
            ledger: Mutex::new(GrantLedger::new(scope, 64)),
            discovery_port,
        }))
    }
    pub fn credentials(&self) -> watch::Receiver<Arc<Credential>> {
        self.credentials.clone()
    }
    pub fn set_blocked(&self, blocked: bool) {
        self.blocked.send_if_modified(|value| {
            if *value == blocked {
                false
            } else {
                *value = blocked;
                true
            }
        });
    }
    pub async fn rotate(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.rotate
            .send(tx)
            .await
            .map_err(|_| "LAN credential manager stopped".to_string())?;
        rx.await
            .map_err(|_| "LAN credential manager stopped".to_string())?
    }
    pub async fn incoming(&self) -> Result<quinn::Incoming, PeerError> {
        self.io
            .endpoint
            .accept()
            .await
            .ok_or(PeerError::Unreachable)
    }
    pub async fn discover(&self, number: &str) -> Result<Vec<Candidate>, PeerError> {
        if number == self.number || number.len() != 9 || !number.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(PeerError::Authorization);
        }
        discovery::find(number, self.discovery_port).await
    }
    pub async fn connect(
        &self,
        candidate: &Candidate,
        number: String,
        pin: Zeroizing<String>,
        permissions: Permissions,
    ) -> Result<ConnectedPeer, PeerError> {
        if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PeerError::Authorization);
        }
        let connection = self
            .io
            .connect(candidate.address.reliable, candidate.certificate)
            .await?;
        let pending = PendingConnection(Some(connection.clone()));
        let peer = tokio::time::timeout(
            Duration::from_secs(110),
            self.controller(connection, candidate, number, pin, permissions),
        )
        .await
        .map_err(|_| PeerError::Deadline)??;
        pending.commit();
        Ok(peer)
    }
    async fn controller(
        &self,
        connection: quinn::Connection,
        candidate: &Candidate,
        number: String,
        pin: Zeroizing<String>,
        permissions: Permissions,
    ) -> Result<ConnectedPeer, PeerError> {
        let (mut tx, mut rx) = connection.open_bi().await.map_err(TransportError::from)?;
        let (state, request) = pake::client_start(pin.as_bytes())?;
        let start = Start {
            peer: self.io.descriptor.clone(),
            epoch: self.epoch,
            number,
            permissions,
            request,
        };
        transport::write_control(&mut tx, &start).await?;
        let response: Response = transport::read_control(&mut rx).await?;
        response
            .host
            .peer
            .verify_scope(response.host.scope)
            .map_err(|_| PeerError::Authorization)?;
        if response.host.peer.identity != candidate.identity
            || response.host.peer.certificate != candidate.certificate
            || !matches!(response.host.scope,GrantScope::Lan{host,..} if host==candidate.identity)
        {
            return Err(PeerError::Authorization);
        }
        let context = context(&connection, &start, &response.host)?;
        let finalization = tokio::task::spawn_blocking(move || {
            pake::client_finish(state, pin.as_bytes(), &response.response, &context)
        })
        .await
        .map_err(|_| PeerError::Authorization)??;
        transport::write_control(&mut tx, &finalization).await?;
        let authorization: SignedGrant = transport::read_control(&mut rx).await?;
        let host = response.host;
        let key = ed25519_dalek::VerifyingKey::from_bytes(&host.peer.signing_key)
            .map_err(|_| PeerError::Authorization)?;
        let grant = authorization
            .verify_scope(
                &key,
                host.scope,
                host.peer.identity,
                self.io.descriptor.identity,
                now(),
            )
            .map_err(|_| PeerError::Authorization)?;
        let g = grant.grant();
        if g.controller_epoch != self.epoch
            || g.host_epoch != host.epoch
            || g.controller_noise != self.io.descriptor.noise
            || g.host_noise != host.peer.noise
            || g.permissions == Permissions::default()
            || !permissions.contains(g.permissions)
        {
            return Err(PeerError::Authorization);
        }
        let permissions = g.permissions;
        let path = permissions
            .needs_media()
            .then(|| {
                self.io
                    .direct_media(&connection, candidate.address.media.port())
            })
            .transpose()?;
        tokio::time::timeout(
            Duration::from_secs(10),
            self.io.controller_session(
                connection,
                (tx, rx),
                SessionContext {
                    grant,
                    permissions,
                    remote: host.peer,
                },
                Route::Lan,
                path,
                None,
            ),
        )
        .await
        .map_err(|_| PeerError::Deadline)?
    }
    pub async fn authorize_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<ConnectedPeer, PeerError> {
        let connection = tokio::time::timeout(Duration::from_secs(3), incoming)
            .await
            .map_err(|_| PeerError::Deadline)?
            .map_err(TransportError::from)?;
        let pending = PendingConnection(Some(connection.clone()));
        let peer = self.host(connection).await?;
        pending.commit();
        Ok(peer)
    }
    async fn host(&self, connection: quinn::Connection) -> Result<ConnectedPeer, PeerError> {
        let mut credentials = self.credentials.clone();
        let credential = credentials.borrow_and_update().clone();
        let mut blocked = self.blocked.subscribe();
        if *blocked.borrow_and_update() || credential.expires <= now() {
            return Err(PeerError::Authorization);
        }
        let permit = self
            .authentication
            .clone()
            .try_acquire_owned()
            .map_err(|_| PeerError::Authorization)?;
        let attempt = rand::random();
        {
            let mut attempts = self.attempts.lock().map_err(|_| PeerError::Authorization)?;
            attempts.retain(|(time, _)| time.elapsed() < Duration::from_secs(60));
            if attempts.len() >= 8 {
                return Err(PeerError::Authorization);
            }
            attempts.push_back((Instant::now(), attempt));
        }
        let handshake = async {
            let (mut tx, mut rx) = connection.accept_bi().await.map_err(TransportError::from)?;
            let start: Start = transport::read_control(&mut rx).await?;
            if start.number != self.number
                || start.peer.identity == self.io.descriptor.identity
                || start.peer.server.is_some()
                || start.permissions == Permissions::default()
            {
                return Err(PeerError::Authorization);
            }
            start
                .peer
                .validate()
                .map_err(|_| PeerError::Authorization)?;
            let host = Host {
                peer: self.io.descriptor.clone(),
                epoch: self.epoch,
                scope: self.scope,
                revision: credential.revision,
            };
            let context = context(&connection, &start, &host)?;
            let (state, response) = credential.password.start(
                &start.request,
                &self.io.descriptor.identity.0,
                &context,
            )?;
            transport::write_control(&mut tx, &Response { host, response }).await?;
            let finalization: Vec<u8> = transport::read_control(&mut rx).await?;
            pake::server_finish(state, &finalization, &context)?;
            Ok::<_, PeerError>((tx, rx, start))
        };
        let (mut tx, rx, start) = tokio::time::timeout(Duration::from_secs(10), handshake)
            .await
            .map_err(|_| PeerError::Deadline)??;
        drop(permit);
        self.attempts
            .lock()
            .map_err(|_| PeerError::Authorization)?
            .retain(|(_, token)| *token != attempt);
        let session = SessionId::random();
        let (decision, answer) = oneshot::channel();
        let consent = Consent {
            session,
            peer: start.peer.clone(),
            permissions: start.permissions,
            decision,
        };
        let approve = async {
            self.consent
                .send(consent)
                .await
                .map_err(|_| PeerError::Unreachable)?;
            answer.await.map_err(|_| PeerError::Authorization)
        };
        let allowed = tokio::select! {
            result=tokio::time::timeout(Duration::from_secs(90),approve)=>result.map_err(|_|PeerError::Deadline)??,
            _=credentials.changed()=>return Err(PeerError::Authorization),
            _=blocked.changed()=>return Err(PeerError::Authorization),
            _=connection.closed()=>return Err(PeerError::Unreachable),
        };
        let Some(permissions) = allowed.filter(|permissions| {
            *permissions != Permissions::default()
                && start.permissions.contains(*permissions)
                && !blocked.has_changed().unwrap_or(true)
                && !*blocked.borrow()
                && credential.expires > now()
                && credentials.borrow().revision == credential.revision
        }) else {
            return Err(PeerError::Authorization);
        };
        let authorization = self.io.profile.sign_lan(Grant {
            version: foldvia_protocol::VERSION,
            scope: self.scope,
            session,
            host: self.io.descriptor.identity,
            controller: start.peer.identity,
            host_noise: self.io.descriptor.noise,
            controller_noise: start.peer.noise,
            host_epoch: self.epoch,
            controller_epoch: start.epoch,
            permissions,
            issued_at: now(),
            expires_at: now() + 60,
            same_account_bound: false,
        })?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(&self.io.descriptor.signing_key)
            .map_err(|_| PeerError::Authorization)?;
        let grant = authorization
            .verify_scope(
                &key,
                self.scope,
                self.io.descriptor.identity,
                start.peer.identity,
                now(),
            )
            .map_err(|_| PeerError::Authorization)?;
        transport::write_control(&mut tx, &authorization).await?;
        let physical = connection.clone();
        let commit_grant = grant.clone();
        let handshake = self.io.host_session(
            connection,
            (tx, rx),
            SessionContext {
                grant,
                permissions,
                remote: start.peer,
            },
            None,
            |route, path| async move {
                if route != Route::Lan {
                    return Err(PeerError::Authorization);
                }
                path.map(|p| self.io.direct_media(&physical, p.local.port()))
                    .transpose()
            },
            || async {
                if *blocked.borrow()
                    || blocked.has_changed().unwrap_or(true)
                    || self.credentials.borrow().revision != credential.revision
                    || credential.expires <= now()
                {
                    return Err(PeerError::Authorization);
                }
                self.ledger
                    .lock()
                    .map_err(|_| PeerError::Authorization)?
                    .consume(&commit_grant, now())
                    .map_err(|_| PeerError::Authorization)
            },
        );
        let mut peer = tokio::time::timeout(Duration::from_secs(10), handshake)
            .await
            .map_err(|_| PeerError::Deadline)??;
        let conn = peer.connection.clone();
        let termination = peer.termination.clone();
        let media = peer.media().ok().map(Arc::downgrade);
        peer.supervisor = Some(tokio::spawn(async move {
            // Preserve the handshake's policy version. Even block→unblock before
            // this task runs must revoke this pre-existing inbound session.
            tokio::select! {
                _=conn.closed()=>{},
                _=blocked.changed()=>{
                    termination.revoke(&conn,b"incoming authorization revoked");
                    if let Some(media)=media.and_then(|m|m.upgrade()){media.close();}
                }
            }
        }));
        Ok(peer)
    }
    pub fn shutdown(&self) {
        self.io.shutdown();
        self.credential_task.abort();
        for worker in &self.discovery {
            worker.abort();
        }
    }
}
impl Drop for LanNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}
fn context(
    connection: &quinn::Connection,
    start: &Start,
    host: &Host,
) -> Result<Vec<u8>, PeerError> {
    let mut exporter = [0; 32];
    connection
        .export_keying_material(&mut exporter, b"RemoteLink LAN pairing v4", b"")
        .map_err(|_| PeerError::Authorization)?;
    let transcript = serde_json::to_vec(&(start, host)).map_err(|_| PeerError::Authorization)?;
    let mut hash = Sha256::new();
    hash.update(exporter);
    hash.update(transcript);
    Ok(hash.finalize().to_vec())
}
