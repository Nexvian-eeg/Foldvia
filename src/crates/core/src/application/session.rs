//! Authorized session capability orchestration and resource lifetime.
use super::*;

impl Actor {
    pub(super) fn session(&mut self, peer: ConnectedPeer, intent: Option<Arc<Intent>>) {
        if self.node.is_none() && self.lan.is_none() {
            return;
        }
        let id = peer.session;
        let gate = match BulkGate::shared(self.qos.clone()) {
            Ok(gate) => Arc::new(gate.with_packet_carrier(peer.adaptive_paths())),
            Err(e) => {
                self.snapshot.status = e.to_string();
                return;
            }
        };
        let name = peer.remote_name().to_owned();
        let incoming = peer.role() == SessionRole::Host;
        let (tx, rx) = mpsc::channel(8);
        let (clip_tx, clip_rx) = mpsc::channel(1);
        let clipboard_allowed = peer.permissions().clipboard;
        let files_allowed = peer.permissions().files;
        if !incoming && files_allowed {
            tx.try_send(FileRequest::Metadata(FileCommand::Roots))
                .expect("fresh file command channel has capacity");
        }
        let events = self.events_tx.clone();
        let (media_commands, media_incoming) = mpsc::channel(4);
        let view = SessionView {
            audio: peer.permissions().audio,
            audio_muted: false,
            audio_requested: false,
            device_id: peer.remote_identity(),
            connection: intent
                .as_ref()
                .map_or_else(ConnectionId::new, |intent| intent.connection),
            session: id,
            device: name,
            incoming,
            desktop: peer.permissions().control,
            files: files_allowed,
            clipboard: clipboard_allowed,
            clipboard_sending: false,
            clipboard_id: 0,
            clipboard_bytes: 0,
            transfer: None,
            media: if peer.permissions().control {
                "正在配置桌面…".into()
            } else {
                String::new()
            },
        };
        let epoch = self.epoch;
        let connection = peer.connection.clone();
        let termination = peer.termination.clone();
        let services = self.services.clone();
        let video_options = crate::video::Options {
            source: self.settings.capture_display.clone().map_or(
                crate::video::Source::PrimaryDisplay,
                crate::video::Source::DisplayName,
            ),
            request: self.settings.video,
        };
        let abort = self.jobs.spawn(async move {
            let (notice_tx, notice_rx) = mpsc::channel(4);
            let (result, interrupted) = run_session(
                peer,
                rx,
                clip_rx,
                epoch,
                events,
                notice_rx,
                SessionRuntime {
                    media: crate::video::Runtime {
                        services,
                        commands: Some(media_incoming),
                        notices: Some(notice_tx),
                    },
                    video: video_options,
                    gate,
                },
            )
            .await;
            Event::Ended(
                id,
                match result {
                    Ok(()) => "会话已结束。".into(),
                    Err(e) => format!("会话已结束：{e}"),
                },
                interrupted,
            )
        });
        self.sessions.insert(
            id,
            Session {
                media_commands,
                connection,
                termination,
                view,
                abort,
                files: if incoming || !files_allowed {
                    None
                } else {
                    Some(tx)
                },
                browser: (!incoming && files_allowed).then_some(FileBrowser {
                    revision: 0,
                    reply: None,
                    busy: true,
                    refresh_pending: false,
                }),
                transfer: None,
                clipboard: clipboard_allowed.then_some(clip_tx),
                pending_clipboard: None,
                intent,
                audio_request: None,
            },
        );
        self.pending.remove(&id);
        self.snapshot.status = "已建立端到端加密会话。".into();
    }
}
struct SessionRuntime {
    media: crate::video::Runtime,
    video: crate::video::Options,
    gate: Arc<BulkGate>,
}
async fn run_session(
    mut peer: ConnectedPeer,
    commands: mpsc::Receiver<FileRequest>,
    clip_requests: mpsc::Receiver<crate::clipboard::SendText>,
    epoch: u64,
    events: mpsc::Sender<(u64, Event)>,
    mut notices: mpsc::Receiver<crate::video::Notice>,
    runtime: SessionRuntime,
) -> (Result<(), String>, Option<crate::peer::Interruption>) {
    let SessionRuntime {
        media: media_runtime,
        video: video_options,
        gate,
    } = runtime;
    let desktop = peer.permissions().control;
    let video = if desktop {
        match peer
            .take_control()
            .and_then(|control| peer.take_media_receiver().map(|inbox| (control, inbox)))
        {
            Ok(video) => Some(video),
            Err(error) => return (Err(error.to_string()), None),
        }
    } else {
        None
    };
    let peer = Arc::new(peer);
    let clipboard = async {
        if let Err(reason) = run_clipboard(
            peer.clone(),
            clip_requests,
            epoch,
            events.clone(),
            gate.clone(),
        )
        .await
            && peer.connection.close_reason().is_none()
        {
            let _ = events
                .send((epoch, Event::ClipboardUnavailable(peer.session, reason)))
                .await;
        }
        peer.connection.closed().await;
        Ok(())
    };
    let files = run_files(peer.clone(), commands, epoch, events.clone(), gate.clone());
    let mut allow_recovery = true;
    let result = if let Some((control, inbox)) = video {
        let (status, mut updates) = mpsc::channel(2);
        let id = peer.session;
        let forward = async {
            while let Some(status) = updates.recv().await {
                events
                    .send((epoch, Event::Media(id, status)))
                    .await
                    .map_err(error)?;
            }
            std::future::pending::<Result<(), String>>().await
        };
        let notice_forward = async {
            while let Some(notice) = notices.recv().await {
                events
                    .send((epoch, Event::AudioNotice(id, notice)))
                    .await
                    .map_err(error)?;
            }
            std::future::pending::<Result<(), String>>().await
        };
        tokio::select! {
            result=files=>result,
            result=clipboard=>result,
            result=crate::video::run(peer.clone(),control,inbox,video_options,gate.clone(),status,media_runtime)=>match result {
                Ok(crate::video::VideoEnd::Stopped)=>{allow_recovery=false;Ok(())},
                Ok(crate::video::VideoEnd::ConnectionClosed)=>Ok(()),
                Err(error)=>{
                    allow_recovery=error.recoverable(peer.connection.close_reason().is_some());
                    Err(error.to_string())
                },
            },
            result=forward=>result,
            result=notice_forward=>result,
        }
    } else {
        tokio::select! {result=files=>result,result=clipboard=>result}
    };
    let interrupted = if allow_recovery {
        peer.interruption()
    } else {
        None
    };
    (result, interrupted)
}
async fn run_clipboard(
    peer: Arc<ConnectedPeer>,
    requests: mpsc::Receiver<crate::clipboard::SendText>,
    epoch: u64,
    events: mpsc::Sender<(u64, Event)>,
    gate: Arc<BulkGate>,
) -> Result<(), String> {
    if !peer.permissions().clipboard {
        peer.connection.closed().await;
        return Ok(());
    }
    let stream = tokio::time::timeout(Duration::from_secs(15), async {
        if peer.role() == SessionRole::Host {
            peer.accept_stream(StreamPurpose::Clipboard).await
        } else {
            peer.open_stream(StreamPurpose::Clipboard).await
        }
    })
    .await
    .map_err(|_| "文本通道握手超时。")?
    .map_err(error)?;
    let (received, mut transfers) = mpsc::channel(1);
    let id = peer.session;
    let forward = async {
        while let Some(transfer) = transfers.recv().await {
            events
                .send((epoch, Event::Clipboard(id, transfer)))
                .await
                .map_err(error)?;
        }
        std::future::pending::<Result<(), String>>().await
    };
    tokio::select! {result=crate::clipboard::run(peer,stream,requests,received,gate)=>result,result=forward=>result}
}
