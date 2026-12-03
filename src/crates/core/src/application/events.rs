//! Application events; state remains owned by Actor.
use super::*;

impl Actor {
    pub(super) fn event(&mut self, event: Event) {
        match event {
            Event::LanStarted(result) => {
                self.snapshot.busy = false;
                match result {
                    Ok((lan, mut consent)) => {
                        self.snapshot.local_device = Some(lan.io.descriptor.identity);
                        self.snapshot.online = true;
                        self.snapshot.status = "局域网独立远程协助已启用。".into();
                        let events = self.events_tx.clone();
                        let epoch = self.epoch;
                        self.jobs.spawn(async move {
                            while let Some(request) = consent.recv().await {
                                if events
                                    .send((epoch, Event::LanConsent(request)))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Event::Background(Err("LAN consent service stopped".into()))
                        });
                        let mut credentials = lan.credentials();
                        let events = self.events_tx.clone();
                        self.jobs.spawn(async move {
                            while credentials.changed().await.is_ok() {
                                if events.send((epoch, Event::LanCredentials)).await.is_err() {
                                    break;
                                }
                            }
                            Event::Background(Err("LAN credential manager stopped".into()))
                        });
                        self.lan = Some(lan);
                        self.accept();
                    }
                    Err(e) => self.snapshot.status = format!("局域网启用失败：{e}"),
                }
            }
            Event::LanConsent(request) => {
                let requested = request.permissions;
                let supported = Permissions {
                    control: cfg!(windows),
                    clipboard: cfg!(windows),
                    files: true,
                    audio: cfg!(windows),
                };
                if self.settings.block_incoming
                    || !supported.contains(Permissions {
                        audio: false,
                        ..requested
                    })
                    || requested.audio && !requested.control
                {
                    let _ = request.decision.send(None);
                } else {
                    self.lan_pending.insert(request.session, request);
                }
            }
            Event::LanCredentials => {
                self.lan_pending.clear();
            }
            Event::Clipboard(id, received) => {
                if let Some(session) = self.sessions.get_mut(&id)
                    && session.view.clipboard
                {
                    session.view.clipboard_id = received.id;
                    session.view.clipboard_bytes = received.text.len();
                    session.pending_clipboard = Some((received.id, received.text));
                    self.snapshot.status = format!(
                        "已收到 {} 的文本（{} 字节），请确认后写入本机剪贴板。",
                        session.view.device, session.view.clipboard_bytes
                    );
                    let _ = received.stored.send(());
                }
            }
            Event::ClipboardSent(id, result) => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.view.clipboard_sending = false;
                    self.snapshot.status = match result {
                        Ok(()) => "对端已收到文本，等待对方确认写入剪贴板。".into(),
                        Err(e) => format!("文本发送失败：{e}"),
                    };
                }
            }
            Event::ClipboardUnavailable(id, reason) => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.clipboard = None;
                    session.pending_clipboard = None;
                    session.view.clipboard = false;
                    session.view.clipboard_sending = false;
                    session.view.clipboard_bytes = 0;
                    session.view.clipboard_id = 0;
                    self.snapshot.status = format!("此会话的剪贴板已断开：{reason}");
                }
            }
            Event::ClipboardCopied(id, transfer, text, result) => match result {
                Ok(()) => self.snapshot.status = "已把确认的远程文本写入本机剪贴板。".into(),
                Err(e) => {
                    if let Some(session) = self.sessions.get_mut(&id)
                        && session.view.clipboard_id == transfer
                        && session.pending_clipboard.is_none()
                        && let Some(text) = text
                    {
                        session.view.clipboard_bytes = text.len();
                        session.pending_clipboard = Some((transfer, text));
                    }
                    self.snapshot.status = format!("写入剪贴板失败，可重新确认：{e}");
                }
            },
            Event::RetryRegistration => {
                if self.registration_retry.is_some() {
                    self.refresh_registration();
                }
            }
            Event::Started(result) => {
                self.snapshot.busy = false;
                match result {
                    Ok((node, account, signed_out)) => {
                        self.registration_retry = None;
                        self.snapshot.local_device = Some(node.descriptor.identity);
                        self.login = LoginState::verified(account, node.profile.clone());
                        self.node = Some(node);
                        self.sync_policy();
                        self.snapshot.online = true;
                        self.snapshot.status = if signed_out {
                            "登录已失效，请重新登录。远程协助已启用。"
                        } else {
                            "远程协助已启用。"
                        }
                        .into();
                        self.poll(Duration::ZERO);
                        self.accept();
                        if self.login.credential().is_some() {
                            self.resume_recovery();
                            self.command(Command::RefreshDevices);
                        } else {
                            self.cancel_recovery();
                        }
                    }
                    Err(e) => {
                        self.snapshot.status = format!("连接失败：{e}");
                        if e.unavailable()
                            && let Some(retry) = self.registration_retry.as_mut()
                        {
                            let pause = retry.pause();
                            let wake = retry.deadline.min(tokio::time::Instant::now() + pause);
                            self.jobs.spawn(async move {
                                tokio::time::sleep_until(wake).await;
                                Event::RetryRegistration
                            });
                        } else {
                            self.registration_retry = None;
                            self.cancel_recovery();
                        }
                    }
                }
            }
            Event::Poll(result, ended) => {
                match result {
                    Ok(queue) => {
                        self.snapshot.online = true;
                        // The server reports a bounded slice of pending offers per
                        // poll, so absent offers stay queued locally until they are
                        // decided or expire instead of disappearing from the UI.
                        self.pending.retain(|id, o| {
                            !ended.contains(id) && o.authorization.grant.expires_at > unix_time()
                        });
                        if let Some(node) = self.node.clone() {
                            self.routing.retain(|_, expires| *expires > unix_time());
                            for request in queue.paths {
                                let id = request.offer.authorization.grant.session;
                                if self.settings.block_incoming
                                    || self.routing.contains_key(&(id, request.route))
                                {
                                    continue;
                                }
                                let Ok(grant) = request.offer.verify(
                                    node.api().signing_key(),
                                    node.api().server(),
                                    unix_time(),
                                ) else {
                                    continue;
                                };
                                if grant.grant().host != node.descriptor.identity
                                    || grant.grant().host_epoch != node.lease.epoch
                                {
                                    continue;
                                }
                                self.routing
                                    .insert((id, request.route), grant.grant().expires_at);
                                let route = request.route;
                                let node = node.clone();
                                self.jobs.spawn(async move {
                                    let result = async {
                                        let Admission::Approved(permissions) = node
                                            .api()
                                            .host_admission(&node.lease, id)
                                            .await
                                            .map_err(error)?
                                        else {
                                            return Err("Session no longer approved".into());
                                        };
                                        match route {
                                            foldvia_protocol::Route::Peer => {
                                                if let Some(controller) = request.plan.controller {
                                                    node.punch(&request.offer, &controller)
                                                        .await
                                                        .map_err(error)?;
                                                }
                                                Ok(None)
                                            }
                                            foldvia_protocol::Route::Relay => node
                                                .connect_relay(
                                                    &request.offer,
                                                    permissions,
                                                    SessionRole::Host,
                                                )
                                                .await
                                                .map(Some)
                                                .map_err(error),
                                            foldvia_protocol::Route::Lan => {
                                                Err("Invalid server route request".into())
                                            }
                                        }
                                    }
                                    .await;
                                    Event::Routed(id, route, result)
                                });
                            }
                            for offer in queue.offers {
                                let Ok(verified) = offer.verify(
                                    node.api().signing_key(),
                                    node.api().server(),
                                    unix_time(),
                                ) else {
                                    self.snapshot.status = "拒绝无效会话授权。".into();
                                    continue;
                                };
                                if verified.grant().host != node.descriptor.identity
                                    || verified.grant().host_epoch != node.lease.epoch
                                {
                                    continue;
                                }
                                let id = verified.grant().session;
                                if self.pending.contains_key(&id) {
                                    continue;
                                }
                                // Audio is filtered at decision time by the host
                                // setting, so a requested audio bit alone must
                                // not reject an otherwise valid desktop session.
                                let requested = verified.grant().permissions;
                                let supported = Permissions {
                                    control: cfg!(windows),
                                    clipboard: cfg!(windows),
                                    files: true,
                                    audio: cfg!(windows),
                                };
                                if !supported.contains(Permissions {
                                    audio: false,
                                    ..requested
                                }) || requested == Permissions::default()
                                    || self.settings.block_incoming
                                    || requested.audio && !requested.control
                                {
                                    let node = node.clone();
                                    self.jobs.spawn(async move {
                                        Event::Decision(
                                            id,
                                            node.api()
                                                .decide(&node.lease, &offer, None)
                                                .await
                                                .map_err(error),
                                        )
                                    });
                                    continue;
                                }
                                let auto = verified.grant().permissions.control
                                    && matches!(
                                        requires_confirmation(
                                            &self.settings,
                                            verified.grant().same_account_bound
                                        ),
                                        Ok(false)
                                    );
                                self.pending.insert(id, offer);
                                if auto {
                                    self.decide(
                                        id,
                                        true,
                                        Some(Permissions {
                                            control: true,
                                            ..Permissions::default()
                                        }),
                                    );
                                }
                            }
                        }
                        if self
                            .node
                            .as_ref()
                            .and_then(|n| n.registration().ok())
                            .is_some_and(|r| r.expires <= unix_time() + 30)
                        {
                            self.rotate(false);
                        }
                        self.poll(Duration::from_millis(250));
                    }
                    Err(ServiceError::Rejected(401)) => {
                        // After an expired lease or server restart, a signed
                        // registration creates a fresh epoch and ends old grants.
                        self.refresh_registration();
                    }
                    Err(e) => {
                        self.snapshot.online = false;
                        self.snapshot.status = format!("在线租约更新失败：{e}");
                        self.poll(Duration::from_secs(3));
                    }
                }
            }
            Event::Incoming(result) => {
                match result {
                    Ok(incoming) => {
                        // Twice the server's per-host active-session allowance.
                        if self.handshakes >= 16 || self.settings.block_incoming {
                            incoming.refuse();
                        } else if let Some(node) = self.node.clone() {
                            self.handshakes += 1;
                            self.jobs.spawn(async move {
                                Event::Accepted(
                                    node.dispatch_incoming(incoming).await.map_err(error),
                                )
                            });
                        } else if let Some(lan) = self.lan.clone()
                            && self.handshakes < 16
                        {
                            self.handshakes += 1;
                            self.jobs.spawn(async move {
                                Event::Accepted(
                                    lan.authorize_incoming(incoming)
                                        .await
                                        .map(Some)
                                        .map_err(error),
                                )
                            });
                        }
                        self.accept();
                    }
                    Err(e) => self.snapshot.status = format!("连接监听已结束：{e}"),
                }
            }
            Event::Routed(id, route, result) => {
                if result.is_err() {
                    self.routing.remove(&(id, route));
                }
                match result {
                    Ok(Some(peer)) if !self.settings.block_incoming => self.session(peer, None),
                    Ok(_) => {}
                    Err(e) => tracing::debug!(%e,?route,"requested route unavailable"),
                }
            }
            Event::Accepted(result) => {
                self.handshakes = self.handshakes.saturating_sub(1);
                match result {
                    Ok(Some(peer)) if !self.settings.block_incoming => self.session(peer, None),
                    Ok(_) => {}
                    Err(e) => self.snapshot.status = format!("入站会话：{e}"),
                }
            }
            Event::Connected(result) => {
                self.snapshot.busy = false;
                match result {
                    Ok(Outgoing { peer, intent }) => self.session(peer, Some(intent)),
                    Err(e) => self.snapshot.status = format!("连接失败：{e}"),
                }
            }
            Event::AudioReplacement(id, request, result) => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                if session
                    .audio_request
                    .as_ref()
                    .is_none_or(|active| active.id() != request)
                {
                    return;
                }
                session.audio_request = None;
                session.view.audio_requested = false;
                if session.connection.close_reason().is_some() {
                    return;
                }
                match result {
                    Ok(Outgoing { peer, intent }) => {
                        if session
                            .transfer
                            .as_ref()
                            .is_some_and(|transfer| transfer.active)
                        {
                            self.snapshot.status =
                                "当前文件仍在传输。请在传输结束后重新申请声音。".into();
                            return;
                        }
                        if let Some(old) = self.sessions.remove(&id) {
                            old.abort.abort();
                        }
                        self.session(peer, Some(intent));
                        self.snapshot.status = "含声音的会话已获授权，正在切换画面。".into();
                    }
                    Err(error) => self.snapshot.status = format!("声音授权未生效：{error}"),
                }
            }
            Event::Restored(id, result) => {
                if self.recovering.remove(&id).is_some() {
                    match result {
                        Ok(Outgoing { peer, intent }) => {
                            self.session(peer, Some(intent));
                            self.snapshot.status =
                                "已重新建立加密会话；未完成传输请重新发起。".into();
                        }
                        Err(error) => self.snapshot.status = format!("重新连接已停止：{error}"),
                    }
                }
            }
            Event::Operation(result) => {
                self.snapshot.busy = false;
                match result {
                    Ok(Outcome::Login(account, profile)) => {
                        self.login = LoginState::verified(Some(account), profile);
                        self.snapshot.devices.clear();
                        self.snapshot.status = "登录成功，设备已绑定。".into();
                        self.command(Command::RefreshDevices);
                    }
                    Ok(Outcome::Logout {
                        remote_error,
                        storage_error,
                    }) => {
                        self.snapshot.status =
                            account::signed_out_message(remote_error, storage_error);
                    }
                    Ok(Outcome::Devices(Ok(devices))) => {
                        self.snapshot.devices = devices;
                        self.snapshot.status = "设备列表已更新。".into();
                    }
                    Ok(Outcome::Devices(Err(ServiceError::Rejected(401)))) => self.expire_login(),
                    Ok(Outcome::Devices(Err(error))) => {
                        self.snapshot.status = format!("设备列表更新失败：{error}；可以重试。");
                    }
                    Ok(Outcome::Recovery(generation, code)) => {
                        if generation == self.recovery_generation {
                            self.recovery = Some(code);
                            self.snapshot.status =
                                "已生成新的恢复码，旧恢复码已失效。关闭弹窗后不再保留。".into();
                        }
                    }
                    Ok(Outcome::PasswordReset) => {
                        self.snapshot.status =
                            "密码已重置，旧登录与恢复码已失效，请重新登录。".into()
                    }
                    Err(e) => self.snapshot.status = format!("操作失败：{e}"),
                }
            }
            Event::Files(id, command, result) => {
                if let Some(browser) = self.sessions.get_mut(&id).and_then(|s| s.browser.as_mut()) {
                    browser.busy = false;
                    browser.revision = browser.revision.wrapping_add(1);
                    self.snapshot.status = match result {
                        Ok(mut reply) => {
                            if matches!(
                                command,
                                FileCommand::List {
                                    cursor: Some(_),
                                    ..
                                }
                            ) && let FileReply::Directory { path, entries, .. } = &mut reply
                                && let Some(FileReply::Directory {
                                    path: previous,
                                    entries: loaded,
                                    ..
                                }) = browser.reply.as_deref()
                                && previous == path
                            {
                                let mut all = loaded.clone();
                                all.append(entries);
                                *entries = all;
                            }
                            if matches!(reply, FileReply::Ok) {
                                // Preserve the displayed directory and cursor until refreshed.
                                "文件操作完成。".into()
                            } else {
                                browser.reply = Some(Arc::new(reply));
                                "文件操作完成。".into()
                            }
                        }
                        Err(e) => {
                            browser.reply = None;
                            format!("文件浏览操作失败：{e}；可以重新打开目录，当前会话保持连接。")
                        }
                    };
                }
                if self
                    .sessions
                    .get(&id)
                    .and_then(|s| s.browser.as_ref())
                    .is_some_and(|b| b.refresh_pending)
                    || matches!(
                        command,
                        FileCommand::CreateDirectory { .. }
                            | FileCommand::Rename { .. }
                            | FileCommand::Delete { .. }
                    )
                {
                    self.refresh_files(id);
                }
            }
            Event::FileTransfer(id, transfer, result) => {
                if let Some(t) = self.sessions.get_mut(&id).and_then(|s| s.transfer.as_mut())
                    && t.id == transfer
                {
                    t.active = false;
                    t.error = result.as_ref().err().cloned();
                    self.snapshot.status = match result {
                        Ok(_) => "文件传输完成。".into(),
                        Err(_) if t.control.progress().phase == TransferPhase::Cancelled => {
                            "文件传输已取消，当前会话保持连接。".into()
                        }
                        Err(e) => format!("文件传输失败：{e}；当前会话保持连接。"),
                    };
                    if t.control.progress().phase == TransferPhase::Completed
                        && t.kind == TransferKind::Upload
                    {
                        self.refresh_files(id);
                    }
                }
            }
            Event::Ended(id, message, interruption) => {
                let Some(session) = self.sessions.remove(&id) else {
                    return;
                };
                self.snapshot.status = message;
                if interruption.is_some() {
                    self.recover(id, session);
                    if matches!(interruption, Some(crate::peer::Interruption::Registration)) {
                        self.refresh_registration();
                    }
                }
            }
            Event::Media(id, status) => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.view.media = format!(
                        "{}×{} · 目标 {} fps / {:.1} Mbps",
                        status.width,
                        status.height,
                        status.fps,
                        status.bitrate as f64 / 1_000_000.0
                    );
                    if let Some(reason) = status.input_blocked {
                        session.view.media.push_str(&format!(" · {reason}"));
                    }
                    if let Some(audio_status) = status.audio_status {
                        session.view.media.push_str(&format!(" · {audio_status}"));
                    }
                }
            }
            Event::RetryPolicy => self.sync_policy(),
            Event::Policy(allow, result) => {
                self.policy_update = None;
                self.policy_confirmed = result.is_ok().then_some(allow);
                let changed = allow == self.settings.block_incoming;
                let retry = result.as_ref().is_err_and(ServiceError::unavailable);
                self.snapshot.status = match result {
                    Ok(()) if !changed => "入站设置已同步。".into(),
                    Ok(()) => "正在同步最新入站设置…".into(),
                    Err(error) => format!("入站设置同步失败：{error}"),
                };
                if changed {
                    self.sync_policy();
                } else if retry {
                    self.jobs.spawn(async {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        Event::RetryPolicy
                    });
                }
            }
            Event::Background(result) => {
                // Only the LAN consent/credential supervisor reports here; it
                // says nothing about settings, so never claim a settings result.
                self.snapshot.status = match result {
                    Ok(()) => "局域网服务已重新启动。".into(),
                    Err(e) => format!("局域网服务已停止：{e}；请点击重新连接。"),
                }
            }
            Event::Decision(id, result) => {
                self.pending.remove(&id);
                self.snapshot.status = match result {
                    Ok(()) => "请求已处理。".into(),
                    Err(e) => format!("请求处理失败：{e}"),
                };
            }
            Event::MediaNotice(id, notice) => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                let incoming = session.view.incoming;
                match notice {
                    crate::video::Notice::DroppedFile(file) => match file {
                        Ok(local) if !incoming => {
                            self.file_command(id, FileAction::UploadToDesktop { local })
                        }
                        Err(error) => self.snapshot.status = error,
                        _ => {}
                    },
                    crate::video::Notice::AudioRevoked => {
                        // The media runtime already stopped the stream: the view
                        // must follow, otherwise the UI keeps showing an active
                        // mute control that no longer reaches any audio path.
                        session.view.audio_requested = false;
                        session.view.audio = false;
                        session.view.audio_muted = false;
                        if let Some(intent) = &session.intent {
                            session.intent = Some(Arc::new(intent.without_audio()));
                        }
                        self.snapshot.status = if incoming {
                            "已停止向对方发送系统声音。".into()
                        } else {
                            "对方未允许接收系统声音，可再次请求。".into()
                        };
                    }
                }
            }
            Event::Rotated(foreground, result) => {
                self.rotating = false;
                if foreground {
                    self.snapshot.busy = false;
                }
                match result {
                    Ok(()) => {
                        self.pending
                            .retain(|_, o| o.authorization.grant.same_account_bound);
                        self.snapshot.status = "临时验证码与连接口令已更新。".into();
                    }
                    Err(e) => self.snapshot.status = format!("验证码更新失败：{e}"),
                }
            }
        }
    }
}
