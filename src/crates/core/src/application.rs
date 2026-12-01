//! Application state has one owner. UI commands never carry credentials back out.
use crate::{
    Settings,
    bulk::BulkGate,
    files::{Transfer, TransferPhase, TransferProgress},
    identity::{DeviceProfile, IdentityError, trusted_server},
    peer::{ConnectedPeer, PeerError, PeerNode},
    requires_confirmation,
    service::{ServiceClient, ServiceError},
};
use foldvia_platform::save_settings;
use foldvia_protocol::{
    DeviceId, Permissions, SessionId,
    files::{FileCommand, FileReply},
    signaling::*,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};
mod account;
mod api;
mod commands;
mod events;
mod scope;
mod session;
pub use api::*;
mod file_sessions;
mod reconnect;
mod registration;
use account::LoginState;
use file_sessions::{FileRequest, run_files};
use reconnect::{Dialer, Intent, Outgoing, Recovering};

struct SessionTransfer {
    id: TransferId,
    kind: TransferKind,
    name: String,
    active: bool,
    control: Transfer,
    error: Option<String>,
}
pub fn start(
    root: PathBuf,
    settings: Settings,
    name: String,
) -> (Controller, watch::Receiver<Snapshot>) {
    let mut settings = settings;
    // Core owns the quality mode: legacy or hand-edited files whose dimensions
    // no longer match a preset are treated as Custom instead of being inferred
    // by the UI from raw values.
    if settings.video_preset != crate::VideoPreset::Custom
        && !settings.video_preset.matches(settings.video)
    {
        settings.video_preset = crate::VideoPreset::Custom;
    }
    let qos = Arc::new(foldvia_media::qos::Qos::new(settings.upload_limit_mbps));
    let snapshot = Snapshot {
        settings: settings.clone(),
        status: String::new(),
        online: false,
        incoming_policy_synced: false,
        busy: false,
        account: None,
        recovery_available: false,
        local_device: None,
        number: String::new(),
        pin: String::new(),
        devices: vec![],
        pending: vec![],
        audio_request: None,
        sessions: vec![],
        file_browsers: HashMap::new(),
    };
    let (tx, rx) = mpsc::channel(32);
    let (views, view) = watch::channel(snapshot.clone());
    let (events_tx, events_rx) = mpsc::channel(32);
    tokio::spawn(
        Actor {
            qos,
            root,
            name,
            settings,
            snapshot,
            views,
            commands: rx,
            events_tx,
            events_rx,
            epoch: 0,
            handshakes: 0,
            rotating: false,
            recovery: None,
            recovery_generation: 0,
            registration_retry: None,
            jobs: JoinSet::new(),
            node: None,
            policy_update: None,
            policy_confirmed: None,
            lan: None,
            lan_pending: HashMap::new(),
            routing: HashSet::new(),
            login: LoginState::RestoreSaved,
            pending: HashMap::new(),
            sessions: HashMap::new(),
            recovering: HashMap::new(),
            audio_requests: VecDeque::new(),
            services: crate::video::Services::default(),
        }
        .run(),
    );
    (Controller(tx), view)
}
struct Session {
    media_commands: mpsc::Sender<crate::video::Command>,
    connection: quinn::Connection,
    termination: Arc<crate::peer::LocalTermination>,
    view: SessionView,
    abort: AbortHandle,
    files: Option<mpsc::Sender<FileRequest>>,
    transfer: Option<SessionTransfer>,
    browser: Option<FileBrowser>,
    clipboard: Option<mpsc::Sender<crate::clipboard::SendText>>,
    pending_clipboard: Option<(u64, zeroize::Zeroizing<String>)>,
    intent: Option<Arc<Intent>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.connection.close_reason().is_none() {
            self.termination
                .revoke(&self.connection, b"local session released");
        }
        self.abort.abort();
        if let Some(transfer) = &self.transfer {
            transfer.control.cancel();
        }
    }
}
struct Actor {
    qos: Arc<foldvia_media::qos::Qos>,
    services: crate::video::Services,
    root: PathBuf,
    name: String,
    settings: Settings,
    snapshot: Snapshot,
    views: watch::Sender<Snapshot>,
    commands: mpsc::Receiver<Command>,
    events_tx: mpsc::Sender<(u64, Event)>,
    events_rx: mpsc::Receiver<(u64, Event)>,
    epoch: u64,
    handshakes: usize,
    rotating: bool,
    recovery: Option<Secret>,
    recovery_generation: u64,
    registration_retry: Option<registration::Retry>,
    jobs: JoinSet<Event>,
    node: Option<Arc<PeerNode>>,
    policy_update: Option<bool>,
    policy_confirmed: Option<bool>,
    lan: Option<Arc<crate::lan::LanNode>>,
    lan_pending: HashMap<SessionId, crate::lan::Consent>,
    routing: HashSet<(SessionId, foldvia_protocol::Route)>,
    login: LoginState,
    pending: HashMap<SessionId, SessionOffer>,
    sessions: HashMap<SessionId, Session>,
    recovering: HashMap<SessionId, Recovering>,
    /// Incoming audio requests that still wait for a host decision. The UI shows
    /// the front entry only, so several controllers can ask without losing one.
    audio_requests: VecDeque<api::AudioRequestView>,
}
enum Event {
    LanStarted(
        Result<
            (
                Arc<crate::lan::LanNode>,
                mpsc::Receiver<crate::lan::Consent>,
            ),
            String,
        >,
    ),
    LanConsent(crate::lan::Consent),
    LanCredentials,
    Clipboard(SessionId, crate::clipboard::ReceivedText),
    ClipboardSent(SessionId, Result<(), String>),
    ClipboardCopied(
        SessionId,
        u64,
        Option<zeroize::Zeroizing<String>>,
        Result<(), String>,
    ),
    Started(Result<(Arc<PeerNode>, Option<AccountSession>, bool), registration::Failure>),
    RetryRegistration,
    Poll(Result<HostQueue, ServiceError>),
    Incoming(Result<quinn::Incoming, String>),
    Accepted(Result<Option<ConnectedPeer>, String>),
    Routed(
        SessionId,
        foldvia_protocol::Route,
        Result<Option<ConnectedPeer>, String>,
    ),
    Operation(Result<Outcome, String>),
    Connected(Result<Outgoing, String>),
    Restored(SessionId, Result<Outgoing, String>),
    Background(Result<(), String>),
    Policy(bool, Result<(), ServiceError>),
    RetryPolicy,
    Decision(SessionId, bool, Result<(), String>),
    AudioNotice(SessionId, crate::video::Notice),
    Rotated(bool, Result<(), String>),
    Files(SessionId, FileCommand, Result<FileReply, String>),
    FileTransfer(SessionId, TransferId, Result<u64, String>),
    Media(SessionId, crate::video::VideoStatus),
    Ended(SessionId, String, Option<crate::peer::Interruption>),
}
enum Outcome {
    Login(AccountSession, Arc<DeviceProfile>),
    Logout {
        remote_error: Option<String>,
        storage_error: Option<String>,
    },
    Devices(Result<Vec<ManagedDevice>, ServiceError>),
    Recovery(u64, Secret),
    PasswordReset,
}
fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}
const FILES: Permissions = Permissions {
    control: false,
    clipboard: false,
    files: true,
    audio: false,
};
impl Actor {
    async fn run(mut self) {
        self.begin_scope();
        self.publish();
        let mut progress = tokio::time::interval(Duration::from_millis(100));
        progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                command=self.commands.recv()=>match command {
                    Some(Command::Shutdown(done))=>{self.stop().await;self.commands.close();let _=done.send(());return;},
                    Some(c)=>self.command(c),None=>break
                },
                event=self.events_rx.recv()=>if let Some((epoch,e))=event && epoch==self.epoch{self.event(e)},
                result=self.jobs.join_next(),if !self.jobs.is_empty()=>match result {
                    Some(Ok(e))=>self.event(e),Some(Err(e)) if !e.is_cancelled()=>{self.close_scope();self.snapshot.busy=false;self.snapshot.status=format!("后台任务失败：{e}");},_=>{}
                },
                _=progress.tick(),if !self.recovering.is_empty() || self.sessions.values().any(|s|s.transfer.as_ref().is_some_and(|t|t.active))=>{self.expire_recovery();}
            }
            self.publish();
        }
        self.stop().await;
    }
    async fn stop(&mut self) {
        let node = self.node.clone();
        let mut jobs = std::mem::take(&mut self.jobs);
        self.close_scope();
        jobs.shutdown().await;
        self.snapshot.busy = false;
        self.publish();
        if let Some(node) = node {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                node.api().post_empty("device/unregister", &node.lease),
            )
            .await;
        }
    }
    fn publish(&mut self) {
        self.snapshot.incoming_policy_synced = self.settings.lan_only
            || self.policy_update.is_none()
                && self.policy_confirmed == Some(!self.settings.block_incoming);
        self.snapshot.settings = self.settings.clone();
        self.snapshot.account = self.login.credential().map(|a| a.name.clone());
        self.snapshot.recovery_available = self.recovery.is_some();
        self.lan_pending.retain(|_, r| !r.decision.is_closed());
        self.snapshot.pending = self
            .pending
            .values()
            .map(|o| PendingRequest {
                session: o.authorization.grant.session,
                requester: o.requester.clone(),
                device: o.controller.name.clone(),
                permissions: o.authorization.grant.permissions,
            })
            .collect();
        self.snapshot
            .pending
            .extend(self.lan_pending.values().map(|r| PendingRequest {
                session: r.session,
                requester: "局域网设备".into(),
                device: r.peer.name.clone(),
                permissions: r.permissions,
            }));
        if let Some(lan) = &self.lan {
            let credentials = lan.credentials();
            let credential = credentials.borrow();
            self.snapshot.number = lan.number.clone();
            self.snapshot.pin = if credential.expires > unix_time() {
                credential.pin.to_string()
            } else {
                String::new()
            };
        }
        self.snapshot.sessions = self
            .sessions
            .values()
            .map(|s| {
                let mut view = s.view.clone();
                view.transfer = s.transfer.as_ref().map(|t| TransferView {
                    id: t.id,
                    kind: t.kind,
                    name: t.name.clone(),
                    active: t.active,
                    progress: t.control.progress(),
                    error: t.error.clone(),
                });
                view
            })
            .collect();
        self.snapshot.sessions.extend(
            self.recovering
                .values()
                .map(|recovery| recovery.view.clone()),
        );
        self.snapshot.file_browsers = self
            .sessions
            .iter()
            .filter_map(|(id, s)| s.browser.clone().map(|b| (*id, b)))
            .collect();
        if let Some(node) = &self.node {
            match node.registration() {
                Ok(r) => {
                    self.snapshot.number = r.number;
                    // Expired pins are useless to the peer and misleading to the
                    // user; the number stays visible so the code can be re-issued.
                    self.snapshot.pin = if r.expires > unix_time() {
                        r.pin
                    } else {
                        String::new()
                    };
                }
                Err(e) => self.snapshot.status = error(e),
            }
        }
        self.project_audio_requests();
        self.views.send_replace(self.snapshot.clone());
    }
    /// The host answers one audio request at a time; keep the rest queued so a
    /// second controller's request is not silently dropped.
    fn queue_audio_request(&mut self, request: api::AudioRequestView) {
        self.audio_requests.retain(|r| r.session != request.session);
        self.audio_requests.push_back(request);
    }
    fn resolve_audio_request(&mut self, session: SessionId) {
        self.audio_requests.retain(|r| r.session != session);
    }
    fn project_audio_requests(&mut self) {
        self.snapshot.audio_request = self.audio_requests.front().cloned();
    }
    fn rotate(&mut self, foreground: bool) {
        if self.rotating {
            return;
        }
        if let Some(lan) = self.lan.clone() {
            self.rotating = true;
            if foreground {
                self.snapshot.busy = true;
            }
            self.jobs
                .spawn(async move { Event::Rotated(foreground, lan.rotate().await) });
            return;
        }
        if let Some(node) = self.node.clone() {
            self.rotating = true;
            if foreground {
                self.snapshot.busy = true;
            }
            self.jobs.spawn(async move {
                Event::Rotated(foreground, node.rotate().await.map_err(error))
            });
        }
    }
    fn decide(&mut self, session: SessionId, allow: bool, foreground: bool) {
        let accepted = allow && !self.settings.block_incoming;
        if let Some(request) = self.lan_pending.remove(&session) {
            let requested = request.permissions;
            let granted = accepted.then_some(Permissions {
                audio: requested.audio && self.settings.allow_audio && cfg!(windows),
                ..requested
            });
            let _ = request.decision.send(granted);
            self.snapshot.status = "局域网请求已处理。".into();
            return;
        }
        let (Some(offer), Some(node)) = (self.pending.get(&session).cloned(), self.node.clone())
        else {
            if foreground {
                self.snapshot.busy = false;
            }
            return;
        };
        let requested = offer.authorization.grant.permissions;
        let permissions = accepted.then_some(Permissions {
            audio: requested.audio && self.settings.allow_audio && cfg!(windows),
            ..requested
        });
        self.jobs.spawn(async move {
            Event::Decision(
                session,
                foreground,
                node.api()
                    .decide(&node.lease, &offer, permissions)
                    .await
                    .map_err(error),
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foldvia_transport::{self as transport, QuicIdentity};

    #[tokio::test]
    async fn releasing_session_revokes_before_the_worker_is_polled() {
        let identity = QuicIdentity::generate().unwrap();
        let pin = identity.fingerprint();
        let server = transport::listen("127.0.0.1:0".parse().unwrap(), identity).unwrap();
        let client = transport::client("127.0.0.1:0".parse().unwrap(), pin).unwrap();
        let (remote, local) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async { server.accept().await.unwrap().await.unwrap() },
                async {
                    client
                        .connect(server.local_addr().unwrap(), "remotelink")
                        .unwrap()
                        .await
                        .unwrap()
                }
            )
        })
        .await
        .unwrap();
        let termination = Arc::new(crate::peer::LocalTermination::default());
        let mut jobs = JoinSet::new();
        let abort = jobs.spawn(std::future::pending::<Event>());
        let (media_commands, _) = mpsc::channel(1);
        let control = Transfer::default();
        let session = Session {
            media_commands,
            connection: local.clone(),
            termination: termination.clone(),
            abort,
            view: SessionView {
                audio: false,
                audio_muted: false,
                audio_requested: false,
                device_id: DeviceId::random(),
                connection: ConnectionId::new(),
                session: SessionId::random(),
                device: String::new(),
                incoming: false,
                desktop: false,
                files: true,
                media: String::new(),
                clipboard: false,
                clipboard_sending: false,
                clipboard_id: 0,
                clipboard_bytes: 0,
                transfer: None,
            },
            files: None,
            browser: None,
            clipboard: None,
            pending_clipboard: None,
            intent: None,
            transfer: Some(SessionTransfer {
                id: TransferId(1),
                kind: TransferKind::Download,
                name: String::new(),
                active: true,
                control: control.clone(),
                error: None,
            }),
        };
        drop(session);
        // No yield: closing authority must not depend on scheduling cancellation.
        assert!(matches!(
            local.close_reason(),
            Some(quinn::ConnectionError::LocallyClosed)
        ));
        assert!(!termination.can_restore(&local));
        assert_eq!(control.progress().phase, TransferPhase::Cancelling);
        assert!(matches!(jobs.join_next().await, Some(Err(error)) if error.is_cancelled()));
        tokio::time::timeout(Duration::from_secs(2), remote.closed())
            .await
            .unwrap();
    }
}
