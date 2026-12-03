//! Established file IO lifetimes; application state and admission stay in Actor.
use super::*;
use crate::files::{FileClient, FileService};

pub(super) enum FileRequest {
    Metadata(FileCommand),
    Transfer {
        id: TransferId,
        kind: TransferKind,
        local: PathBuf,
        remote: Option<String>,
        control: Transfer,
    },
}
impl Actor {
    pub(super) fn file_command(&mut self, id: SessionId, action: FileAction) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let Some(sender) = session.files.as_ref() else {
            return;
        };
        let request = match action {
            FileAction::Metadata(command) => {
                if matches!(
                    command,
                    FileCommand::Upload { .. }
                        | FileCommand::Download { .. }
                        | FileCommand::Commit { .. }
                ) {
                    self.snapshot.status = "此命令必须使用独立文件传输。".into();
                    return;
                }
                let Some(browser) = session.browser.as_mut() else {
                    return;
                };
                if browser.busy {
                    self.snapshot.status = "目录操作正在进行，请等待结果。".into();
                    return;
                }
                if session.transfer.as_ref().is_some_and(|t| t.active)
                    && matches!(
                        command,
                        FileCommand::CreateDirectory { .. }
                            | FileCommand::Rename { .. }
                            | FileCommand::Delete { .. }
                    )
                {
                    self.snapshot.status =
                        "文件正在传输，可以浏览目录；修改操作请在传输结束后执行。".into();
                    return;
                }
                browser.busy = true;
                FileRequest::Metadata(command)
            }
            action => {
                if session.browser.as_ref().is_some_and(|b| b.busy) {
                    self.snapshot.status = "请等待目录操作结束后再开始传输。".into();
                    return;
                }
                if session.transfer.as_ref().is_some_and(|t| t.active) {
                    self.snapshot.status = "当前会话已有文件传输；可取消后再开始。".into();
                    return;
                }
                let (kind, local, remote) = match action {
                    FileAction::Upload { local, remote } => {
                        (TransferKind::Upload, local, Some(remote))
                    }
                    FileAction::UploadToDesktop { local } => (TransferKind::Upload, local, None),
                    FileAction::Download { remote, local } => {
                        (TransferKind::Download, local, Some(remote))
                    }
                    _ => unreachable!(),
                };
                let Some(next) = session
                    .transfer
                    .as_ref()
                    .map_or(Some(1), |t| t.id.0.checked_add(1))
                else {
                    self.snapshot.status = "文件传输序号已耗尽，请重新建立会话。".into();
                    return;
                };
                let id = TransferId(next);
                let control = Transfer::default();
                session.transfer = Some(SessionTransfer {
                    id,
                    kind,
                    name: local
                        .file_name()
                        .map(|v| v.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    active: true,
                    control: control.clone(),
                    error: None,
                });
                FileRequest::Transfer {
                    id,
                    kind,
                    local,
                    remote,
                    control,
                }
            }
        };
        if let Err(e) = sender.try_send(request) {
            match e.into_inner() {
                FileRequest::Metadata(_) => {
                    if let Some(b) = session.browser.as_mut() {
                        b.busy = false;
                    }
                }
                FileRequest::Transfer { control, .. } => {
                    control.finish(false);
                    if let Some(t) = session.transfer.as_mut() {
                        t.active = false;
                        t.error = Some("文件通道忙或已结束，请稍后重试。".into());
                    }
                }
            }
            self.snapshot.status = "文件通道忙或已结束。".into();
        } else {
            self.snapshot.status = "正在执行文件操作…".into();
        }
    }
    pub(super) fn refresh_files(&mut self, id: SessionId) {
        let Some(browser) = self.sessions.get_mut(&id).and_then(|s| s.browser.as_mut()) else {
            return;
        };
        if browser.busy {
            browser.refresh_pending = true;
            return;
        }
        browser.refresh_pending = false;
        let command = match browser.reply.as_deref() {
            Some(FileReply::Directory { path, .. }) => FileCommand::List {
                path: path.clone(),
                cursor: None,
            },
            Some(FileReply::Roots { .. }) => FileCommand::Roots,
            _ => return,
        };
        let status = self.snapshot.status.clone();
        self.file_command(id, FileAction::Metadata(command));
        self.snapshot.status = status;
    }
}
pub(super) async fn run_files(
    peer: Arc<ConnectedPeer>,
    commands: mpsc::Receiver<FileRequest>,
    epoch: u64,
    events: mpsc::Sender<(u64, Event)>,
    gate: Arc<BulkGate>,
) -> Result<(), String> {
    if !peer.permissions().files {
        peer.connection.closed().await;
        return Ok(());
    }
    if peer.role() != SessionRole::Host {
        return run_controller(peer, commands, epoch, events, gate).await;
    }
    let mut jobs = JoinSet::new();
    let capacity =
        foldvia_transport::MAX_BIDI_STREAMS - 1 - usize::from(peer.permissions().clipboard);
    loop {
        tokio::select! {
            _=peer.connection.closed()=>return Ok(()),
            stream=peer.accept_stream(StreamPurpose::Files),if jobs.len()<capacity=>{
                let stream=stream.map_err(error)?;
                let permissions=peer.permissions();let budget=gate.clone();
                jobs.spawn(async move {FileService::default().serve(stream,permissions,budget).await});
            }
            done=jobs.join_next(),if !jobs.is_empty()=>{
                if let Err(e)=done.ok_or("文件服务任务已结束。")?.map_err(error)? {
                    tracing::debug!(error=%e,"authorized file stream ended");
                }
            }
        }
    }
}
async fn run_controller(
    peer: Arc<ConnectedPeer>,
    mut commands: mpsc::Receiver<FileRequest>,
    epoch: u64,
    events: mpsc::Sender<(u64, Event)>,
    gate: Arc<BulkGate>,
) -> Result<(), String> {
    let mut metadata: Option<FileClient> = None;
    let mut transfers = JoinSet::new();
    let mut browsing = JoinSet::new();
    loop {
        let request = tokio::select! {
            biased;
            _=peer.connection.closed()=>return Ok(()),
            result=transfers.join_next(),if !transfers.is_empty()=>{
                let (id,result)=result.ok_or("文件任务已结束。")?.map_err(error)?;
                events.send((epoch,Event::FileTransfer(peer.session,id,result))).await.map_err(error)?;
                continue;
            }
            result=browsing.join_next(),if !browsing.is_empty()=>{
                let (client,command,result)=result.ok_or("目录任务已结束。")?.map_err(error)?;
                metadata=client;
                events.send((epoch,Event::Files(peer.session,command,result))).await.map_err(error)?;
                continue;
            }
            request=commands.recv()=>match request {Some(r)=>r,None=>return Ok(())},
        };
        match request {
            FileRequest::Metadata(command) => {
                if !browsing.is_empty() {
                    return Err("重复的目录流所有权。".into());
                }
                let mut metadata = metadata.take();
                let peer = peer.clone();
                let gate = gate.clone();
                browsing.spawn(async move {
                    let result = async {
                        if metadata.is_none() {
                            metadata = Some(FileClient::new(
                                peer.open_stream(StreamPurpose::Files)
                                    .await
                                    .map_err(error)?,
                                gate.clone(),
                            ));
                        }
                        let client = metadata.as_mut().unwrap();
                        let reply = async {
                            let reply = client.command(&command).await?;
                            if let FileReply::Desktop { path } = reply {
                                client
                                    .command(&FileCommand::List { path, cursor: None })
                                    .await
                            } else {
                                Ok(reply)
                            }
                        }
                        .await;
                        if reply
                            .as_ref()
                            .is_err_and(|e| !matches!(e, crate::files::FileError::Remote(_)))
                        {
                            metadata = None;
                        }
                        reply.map_err(error)
                    }
                    .await;
                    (metadata, command, result)
                });
            }
            FileRequest::Transfer {
                id,
                kind,
                local,
                remote,
                control,
            } => {
                if !transfers.is_empty() {
                    return Err("重复的文件传输所有权。".into());
                }
                let peer = peer.clone();
                let gate = gate.clone();
                transfers.spawn(async move {
                    // Complete Noise before cancellation; interrupting authentication
                    // would poison the connection's auxiliary-stream acceptor.
                    let result = async {
                        let mut client = FileClient::new(
                            peer.open_stream(StreamPurpose::Files)
                                .await
                                .map_err(error)?,
                            gate,
                        );
                        let result = match (kind, remote) {
                            (TransferKind::Upload, Some(remote)) => {
                                client.upload_monitored(&local, remote, &control).await
                            }
                            (TransferKind::Upload, None) => {
                                client.upload_to_desktop_monitored(&local, &control).await
                            }
                            (TransferKind::Download, Some(remote)) => {
                                client.download_monitored(remote, &local, &control).await
                            }
                            (TransferKind::Download, None) => {
                                Err(crate::files::FileError::Protocol)
                            }
                        }
                        .map_err(error);
                        drop(client);
                        result
                    }
                    .await;
                    control.finish(result.is_ok());
                    (id, result)
                });
            }
        }
    }
}
