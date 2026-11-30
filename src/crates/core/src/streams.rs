//! One authenticated auxiliary-stream acceptor per connection. Features never
//! race accept_bi or select identities from a different application scope.
use crate::{
    identity::DeviceProfile,
    peer::{LocalTermination, PeerError},
};
use foldvia_protocol::{Permissions, VerifiedGrant, signaling::*};
use foldvia_transport::{
    self as transport,
    records::{self, SecureStream},
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
};

const AUXILIARY_STREAMS: usize = transport::MAX_BIDI_STREAMS - 1;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
struct Identity {
    profile: Arc<DeviceProfile>,
    descriptor: DeviceDescriptor,
    grant: VerifiedGrant,
    role: SessionRole,
    permissions: Permissions,
}
pub(crate) struct ReliableStreams {
    identity: Arc<Identity>,
    connection: quinn::Connection,
    files: Mutex<mpsc::Receiver<SecureStream>>,
    clipboard: Mutex<mpsc::Receiver<SecureStream>>,
    acceptor: tokio::task::JoinHandle<()>,
}
impl ReliableStreams {
    pub fn new(
        connection: quinn::Connection,
        profile: Arc<DeviceProfile>,
        descriptor: DeviceDescriptor,
        grant: VerifiedGrant,
        role: SessionRole,
        permissions: Permissions,
        termination: Arc<LocalTermination>,
    ) -> Self {
        let identity = Arc::new(Identity {
            profile,
            descriptor,
            grant,
            role,
            permissions,
        });
        let (file_tx, files) = mpsc::channel(AUXILIARY_STREAMS);
        let (clip_tx, clipboard) = mpsc::channel(1);
        let local = identity.clone();
        let channel = connection.clone();
        let acceptor = tokio::spawn(async move {
            if let Err(e) = accept(local, &channel, file_tx, clip_tx).await
                && (channel.close_reason().is_none() || e.authorization_failure())
            {
                tracing::warn!(error=%e,"auxiliary reliable stream rejected");
                termination.revoke(&channel, b"auxiliary stream authorization ended");
            }
        });
        Self {
            identity,
            connection,
            files: Mutex::new(files),
            clipboard: Mutex::new(clipboard),
            acceptor,
        }
    }
    pub(crate) fn grant(&self) -> VerifiedGrant {
        self.identity.grant.clone()
    }
    pub fn permissions(&self) -> Permissions {
        self.identity.permissions
    }
    pub fn role(&self) -> SessionRole {
        self.identity.role
    }
    pub fn remote_identity(&self) -> foldvia_protocol::DeviceId {
        let grant = self.identity.grant.grant();
        match self.identity.role {
            SessionRole::Host => grant.controller,
            SessionRole::Controller => grant.host,
        }
    }
    pub async fn open(&self, purpose: StreamPurpose) -> Result<SecureStream, PeerError> {
        let i = &self.identity;
        if i.role != SessionRole::Controller
            || purpose == StreamPurpose::Control
            || !purpose.permitted(i.permissions)
        {
            return Err(PeerError::Authorization);
        }
        tokio::time::timeout(HANDSHAKE_DEADLINE, async {
            let (mut tx, rx) = self.connection.open_bi().await.map_err(connection_error)?;
            transport::write_control(
                &mut tx,
                &SessionHello {
                    authorization: i.grant.signed().clone(),
                    purpose,
                    permissions: i.permissions,
                    peer: i.descriptor.clone(),
                },
            )
            .await?;
            let stream = records::handshake(
                tx,
                rx,
                i.profile.noise(),
                &i.grant,
                i.role,
                i.permissions,
                purpose,
            )
            .await?;
            Ok(stream)
        })
        .await
        .map_err(|_| PeerError::Deadline)?
    }
    pub async fn receive(&self, purpose: StreamPurpose) -> Result<SecureStream, PeerError> {
        if self.role() != SessionRole::Host || !purpose.permitted(self.permissions()) {
            return Err(PeerError::Authorization);
        }
        let receiver = match purpose {
            StreamPurpose::Files => &self.files,
            StreamPurpose::Clipboard => &self.clipboard,
            _ => return Err(PeerError::Authorization),
        };
        receiver
            .lock()
            .await
            .recv()
            .await
            .ok_or(PeerError::Authorization)
    }
}
impl Drop for ReliableStreams {
    fn drop(&mut self) {
        self.acceptor.abort();
    }
}
fn connection_error(e: quinn::ConnectionError) -> PeerError {
    transport::TransportError::Connection(e.to_string()).into()
}
async fn authenticate(
    i: Arc<Identity>,
    tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
) -> Result<(StreamPurpose, SecureStream), PeerError> {
    let hello: SessionHello = transport::read_control(&mut rx).await?;
    if hello.purpose == StreamPurpose::Control
        || !hello.purpose.permitted(i.permissions)
        || hello.permissions != i.permissions
        || hello.authorization.grant != *i.grant.grant()
        || hello.authorization.signature != i.grant.signed().signature
    {
        return Err(PeerError::Authorization);
    }
    hello
        .peer
        .verify_scope(i.grant.grant().scope)
        .map_err(|_| PeerError::Authorization)?;
    if hello.peer.identity != i.grant.grant().controller
        || hello.peer.noise != i.grant.grant().controller_noise
    {
        return Err(PeerError::Authorization);
    }
    let stream = records::handshake(
        tx,
        rx,
        i.profile.noise(),
        &i.grant,
        i.role,
        i.permissions,
        hello.purpose,
    )
    .await?;
    Ok((hello.purpose, stream))
}
async fn accept(
    i: Arc<Identity>,
    connection: &quinn::Connection,
    files: mpsc::Sender<SecureStream>,
    clipboard: mpsc::Sender<SecureStream>,
) -> Result<(), PeerError> {
    let mut handshakes = JoinSet::new();
    let mut clipboard_claimed = false;
    loop {
        tokio::select! {
            _=connection.closed()=>return Ok(()),
            stream=connection.accept_bi(),if handshakes.len()<AUXILIARY_STREAMS=>{
                let (tx,rx)=stream.map_err(connection_error)?;
                if i.role!=SessionRole::Host {return Err(PeerError::Authorization);}
                let identity=i.clone();
                handshakes.spawn(async move {tokio::time::timeout(HANDSHAKE_DEADLINE,authenticate(identity,tx,rx)).await.map_err(|_|PeerError::Deadline)?});
            }
            result=handshakes.join_next(),if !handshakes.is_empty()=>{
                let (purpose,stream)=result.ok_or(PeerError::Authorization)?.map_err(|_|PeerError::Authorization)??;
                let output=match purpose {
                    StreamPurpose::Files=>&files,
                    StreamPurpose::Clipboard if !clipboard_claimed=>{clipboard_claimed=true;&clipboard},
                    _=>return Err(PeerError::Authorization),
                };
                output.try_send(stream).map_err(|_|PeerError::Authorization)?;
            }
        }
    }
}
