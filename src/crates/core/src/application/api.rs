//! UI-facing intents and read-only projections. No network or retry ownership.
use super::*;

pub enum Command {
    Shutdown(oneshot::Sender<()>),
    Save(Settings),
    Reconnect,
    Login {
        name: String,
        password: String,
        create: bool,
        remember: bool,
    },
    Logout,
    RefreshDevices,
    Rename {
        device: DeviceId,
        name: String,
    },
    Remove(DeviceId),
    Connect(JoinTarget),
    ConnectFileCode {
        number: String,
        pin: String,
        connection: ConnectionId,
    },
    View(JoinTarget),
    Decide {
        session: SessionId,
        allow: bool,
    },
    DecidePermissions {
        session: SessionId,
        permissions: Permissions,
    },
    /// A viewer asks the host for system audio during an authorized session.
    RequestAudio(SessionId),
    /// Cancel only the pending replacement authorization, keeping the live desktop.
    CancelAudioRequest(SessionId),
    /// The host withdraws audio from a live session.
    RevokeAudio(SessionId),
    /// The viewer mutes or restores local playback without changing permission.
    SetAudioMuted {
        session: SessionId,
        muted: bool,
    },
    SetVideoPreset(crate::VideoPreset),
    Rotate,
    CopyCode,
    GenerateRecovery {
        password: String,
    },
    ClearRecovery,
    CopyRecovery,
    ResetPassword {
        name: String,
        code: Secret,
        password: String,
    },
    File {
        session: SessionId,
        action: FileAction,
    },
    CancelTransfer {
        session: SessionId,
        transfer: TransferId,
    },
    Disconnect(ConnectionId),
    RetryAudio(SessionId),
    SendClipboard(SessionId),
    ReceiveClipboard {
        session: SessionId,
        id: u64,
        accept: bool,
    },
}
pub enum FileAction {
    UploadToDesktop { local: PathBuf },
    Metadata(FileCommand),
    Upload { local: PathBuf, remote: String },
    Download { remote: String, local: PathBuf },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind {
    Upload,
    Download,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferView {
    pub id: TransferId,
    pub kind: TransferKind,
    pub name: String,
    pub active: bool,
    pub progress: TransferProgress,
    pub error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub session: SessionId,
    pub requester: String,
    pub device: String,
    pub permissions: Permissions,
}
/// Host-side audio consent raised during an already authorized session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionView {
    pub audio: bool,
    pub audio_muted: bool,
    pub audio_requested: bool,
    pub device_id: DeviceId,
    pub connection: ConnectionId,
    pub session: SessionId,
    pub device: String,
    pub incoming: bool,
    pub desktop: bool,
    pub files: bool,
    pub media: String,
    pub clipboard: bool,
    pub clipboard_sending: bool,
    pub clipboard_id: u64,
    pub clipboard_bytes: usize,
    pub transfer: Option<TransferView>,
}
/// Local user connection lifetime; never an authorization or a wire session ID.
/// Kept only in memory, including while a fresh security session is negotiated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub [u8; 16]);
impl ConnectionId {
    pub fn new() -> Self {
        Self(rand::random())
    }
}
impl Default for ConnectionId {
    fn default() -> Self {
        Self::new()
    }
}
#[derive(Clone)]
pub struct FileBrowser {
    pub revision: u64,
    pub reply: Option<Arc<FileReply>>,
    pub busy: bool,
    pub(super) refresh_pending: bool,
}
#[derive(Clone)]
pub struct Snapshot {
    pub settings: Settings,
    pub status: String,
    pub online: bool,
    pub incoming_policy_synced: bool,
    pub busy: bool,
    pub account: Option<String>,
    pub recovery_available: bool,
    pub local_device: Option<DeviceId>,
    pub number: String,
    pub pin: String,
    pub devices: Vec<ManagedDevice>,
    pub pending: Vec<PendingRequest>,
    pub sessions: Vec<SessionView>,
    pub file_browsers: HashMap<SessionId, FileBrowser>,
}
#[derive(Clone)]
pub struct Controller(pub(super) mpsc::Sender<Command>);
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("application command queue is busy")]
    Busy,
    #[error("application has stopped")]
    Closed,
}
impl Controller {
    pub async fn shutdown(&self) -> Result<(), CommandError> {
        let (tx, rx) = oneshot::channel();
        self.submit(Command::Shutdown(tx)).await?;
        rx.await.map_err(|_| CommandError::Closed)
    }
    pub fn send(&self, command: Command) -> Result<(), CommandError> {
        self.0.try_send(command).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => CommandError::Busy,
            mpsc::error::TrySendError::Closed(_) => CommandError::Closed,
        })
    }
    pub async fn submit(&self, command: Command) -> Result<(), CommandError> {
        self.0.send(command).await.map_err(|_| CommandError::Closed)
    }
}
