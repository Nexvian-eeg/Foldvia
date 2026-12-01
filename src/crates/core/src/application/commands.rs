//! Application commands; state remains owned by Actor.
use super::*;

impl Actor {
    pub(super) fn command(&mut self, command: Command) {
        let desktop = matches!(&command, Command::View(_));
        if let Some(lan) = self.lan.clone() {
            match command {
                Command::Connect(target) | Command::View(target) => {
                    if self.snapshot.busy {
                        return;
                    }
                    if !matches!(target, JoinTarget::Code { .. }) {
                        self.snapshot.status = "局域网独立连接请使用控制码与验证码。".into();
                        return;
                    }
                    let permissions = if desktop {
                        Permissions {
                            control: true,
                            files: true,
                            clipboard: self.settings.request_clipboard,
                            // Requested up front; the host filters it by its
                            // own setting and may grant it per session.
                            audio: true,
                        }
                    } else {
                        FILES
                    };
                    self.snapshot.busy = true;
                    self.snapshot.status = "正在发现局域网设备并验证验证码…".into();
                    self.jobs.spawn(async move {
                        Event::Connected(
                            reconnect::initial(Dialer::Lan(lan), target, permissions).await,
                        )
                    });
                    return;
                }
                Command::Rotate => {
                    self.rotate(true);
                    return;
                }
                Command::CopyCode => {
                    let credentials = lan.credentials();
                    let credential = credentials.borrow();
                    self.snapshot.status = if credential.expires <= unix_time() {
                        "临时验证码已过期。".into()
                    } else {
                        match foldvia_protocol::pairing::PairCode::new(&lan.number, &credential.pin)
                            .ok_or_else(|| "无效控制码。".to_string())
                            .and_then(|code| {
                                foldvia_platform::clipboard::set_text(&code.encode()).map_err(error)
                            }) {
                            Ok(()) => "局域网连接口令已复制。".into(),
                            Err(e) => format!("复制失败：{e}"),
                        }
                    };
                    return;
                }
                _ => {}
            }
        }
        match command {
            Command::RetryAudio(id) => {
                self.snapshot.status = match self.sessions.get(&id).filter(|s| s.view.audio) {
                    Some(session) => match session
                        .media_commands
                        .try_send(crate::video::Command::RetryAudio)
                    {
                        Ok(()) => "正在重新连接已授权的系统声音。".into(),
                        Err(_) => "媒体命令队列不可用，请稍后重试。".into(),
                    },
                    None => "当前会话没有可用的声音授权。".into(),
                };
            }
            Command::SendClipboard(id) => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                let Some(sender) = session.clipboard.clone() else {
                    self.snapshot.status = "当前会话没有文本剪贴板权限。".into();
                    return;
                };
                if session.view.clipboard_sending {
                    self.snapshot.status = "请等待当前文本发送完成。".into();
                    return;
                }
                session.view.clipboard_sending = true;
                self.snapshot.status = "正在读取并发送本机文本剪贴板…".into();
                self.jobs.spawn(async move {
                    Event::ClipboardSent(
                        id,
                        async {
                            let text = tokio::time::timeout(
                                Duration::from_secs(5),
                                tokio::task::spawn_blocking(foldvia_platform::clipboard::read_text),
                            )
                            .await
                            .map_err(|_| "读取本机剪贴板超时。".to_string())?
                            .map_err(error)?
                            .map_err(error)?
                            .ok_or("剪贴板没有文本。")?;
                            foldvia_protocol::clipboard::validate(&text).map_err(|_| {
                                "剪贴板文本为空、含空字符或超过 64 KiB。".to_string()
                            })?;
                            let (completed, receipt) = oneshot::channel();
                            sender
                                .send(crate::clipboard::SendText { text, completed })
                                .await
                                .map_err(|_| "文本通道已结束。")?;
                            receipt.await.map_err(|_| "文本通道已结束。".to_string())?
                        }
                        .await,
                    )
                });
            }
            Command::ReceiveClipboard {
                session: id,
                id: transfer,
                accept,
            } => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                if session
                    .pending_clipboard
                    .as_ref()
                    .is_none_or(|p| p.0 != transfer)
                {
                    self.snapshot.status = "文本已更新或会话已结束，请重新选择。".into();
                    return;
                }
                let (_, text) = session.pending_clipboard.take().unwrap();
                session.view.clipboard_bytes = 0;
                if !accept {
                    self.snapshot.status = "已忽略远程文本。".into();
                    return;
                }
                self.jobs.spawn(async move {
                    match tokio::task::spawn_blocking(move || {
                        let result = foldvia_platform::clipboard::set_text(&text).map_err(error);
                        (text, result)
                    })
                    .await
                    {
                        Ok((text, result)) => {
                            Event::ClipboardCopied(id, transfer, Some(text), result)
                        }
                        Err(e) => Event::ClipboardCopied(id, transfer, None, Err(error(e))),
                    }
                });
            }
            Command::Save(settings) => {
                if let Err(e) = settings.validate().map_err(error).and_then(|_| {
                    save_settings(&self.root.join("settings.json"), &settings).map_err(error)
                }) {
                    self.snapshot.status = e;
                    return;
                }
                let scope_changed = settings.lan_only != self.settings.lan_only
                    || settings.selected != self.settings.selected;
                if let Err(e) = self.qos.set_limit(settings.upload_limit_mbps) {
                    self.snapshot.status = e.to_string();
                    return;
                }
                self.settings = settings;
                if scope_changed {
                    self.begin_scope();
                    return;
                }
                if let Some(lan) = &self.lan {
                    lan.set_blocked(self.settings.block_incoming);
                }
                if self.settings.block_incoming {
                    self.lan_pending.clear();
                    self.pending.clear();
                    self.sessions.retain(|_, s| {
                        if s.view.incoming {
                            s.abort.abort();
                            false
                        } else {
                            true
                        }
                    });
                }
                self.sync_policy();
                self.snapshot.status = if self.policy_update.is_some() {
                    "设置已保存，正在同步入站设置…"
                } else {
                    "设置已保存。"
                }
                .into();
            }
            Command::Reconnect => self.refresh_registration(),
            Command::Logout => self.logout(),
            Command::Decide { session, allow } => self.decide(session, allow, false),
            Command::RequestAudio(id) => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                if session.view.incoming || !session.view.desktop || session.view.audio {
                    self.snapshot.status = "当前会话无需请求声音。".into();
                    return;
                }
                if session.view.audio_requested {
                    return;
                }
                match session
                    .media_commands
                    .try_send(crate::video::Command::RequestAudio)
                {
                    Ok(()) => {
                        session.view.audio_requested = true;
                        self.snapshot.status = "已向对方请求接收系统声音，等待确认。".into();
                    }
                    Err(_) => {
                        self.snapshot.status = "声音请求未被接受，请稍后重试。".into();
                    }
                }
            }
            Command::DecideAudio { session: id, allow } => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                if !session.view.incoming {
                    self.snapshot.status = "只有受控端可以处理声音请求。".into();
                    return;
                }
                let command = if allow {
                    crate::video::Command::AllowAudio
                } else {
                    crate::video::Command::DenyAudio
                };
                if session.media_commands.try_send(command).is_err() {
                    self.snapshot.status = "声音请求处理失败，请稍后重试。".into();
                    return;
                }
                session.view.audio = allow;
                session.view.audio_requested = false;
                session.view.audio_muted = false;
                self.resolve_audio_request(id);
                self.project_audio_requests();
                self.snapshot.status = if allow {
                    "已允许对方接收本机系统声音（仅本次会话）。".into()
                } else {
                    "已拒绝本次声音请求。".into()
                };
            }
            Command::RevokeAudio(id) => {
                let Some(session) = self.sessions.get_mut(&id) else {
                    return;
                };
                if !session.view.incoming || !session.view.audio {
                    self.snapshot.status = "当前会话没有可撤销的声音授权。".into();
                    return;
                }
                if session
                    .media_commands
                    .try_send(crate::video::Command::RevokeAudio)
                    .is_err()
                {
                    self.snapshot.status = "撤销声音失败，请稍后重试。".into();
                    return;
                }
                session.view.audio = false;
                session.view.audio_muted = false;
                self.snapshot.status = "已撤销本会话的系统声音授权。".into();
            }
            Command::SetAudioMuted { session, muted } => {
                let Some(session) = self.sessions.get_mut(&session) else {
                    return;
                };
                if session.view.incoming || !session.view.audio {
                    return;
                }
                // The view must never claim a mute the runtime did not accept.
                if session
                    .media_commands
                    .try_send(crate::video::Command::SetAudioMuted(muted))
                    .is_err()
                {
                    self.snapshot.status = "声音控制未生效，请稍后重试。".into();
                    return;
                }
                session.view.audio_muted = muted;
            }
            Command::SetVideoPreset(preset) => {
                let mut next = self.settings.clone();
                next.video_preset = preset;
                if let Some(request) = preset.request() {
                    next.video = request;
                }
                self.command(Command::Save(next));
            }
            Command::ClearRecovery => {
                self.recovery = None;
                self.recovery_generation = self.recovery_generation.wrapping_add(1);
            }
            Command::CopyRecovery => {
                self.snapshot.status = match self.recovery.as_ref() {
                    Some(code) => match foldvia_platform::clipboard::set_text(
                        &zeroize::Zeroizing::new(hex::encode(code.0)),
                    ) {
                        Ok(()) => "恢复码已复制，请妥善保管。".into(),
                        Err(e) => error(e),
                    },
                    None => "请先生成恢复码。".into(),
                };
            }
            Command::CopyCode => {
                let result = self
                    .node
                    .as_ref()
                    .ok_or_else(|| "远程协助尚未连接。".to_string())
                    .and_then(|node| node.registration().map_err(error))
                    .and_then(|r| {
                        if r.expires <= unix_time() {
                            return Err("临时验证码已过期。".into());
                        }
                        let code = foldvia_protocol::pairing::PairCode::new(&r.number, &r.pin)
                            .ok_or_else(|| "无效控制码。".to_string())?;
                        foldvia_platform::clipboard::set_text(&code.encode()).map_err(error)
                    });
                self.snapshot.status = match result {
                    Ok(()) => "连接口令已复制，对方粘贴即可填入控制码和验证码。".into(),
                    Err(e) => format!("复制失败：{e}"),
                };
            }
            Command::Disconnect(id) => {
                let active = self
                    .sessions
                    .iter()
                    .find_map(|(&key, s)| (s.view.connection == id).then_some(key));
                if let Some(key) = active
                    && let Some(s) = self.sessions.remove(&key)
                {
                    s.abort.abort();
                }
                let recovering = self
                    .recovering
                    .iter()
                    .find_map(|(&key, s)| (s.view.connection == id).then_some(key));
                if let Some(key) = recovering
                    && let Some(recovery) = self.recovering.remove(&key)
                    && let Some(abort) = recovery.abort
                {
                    abort.abort();
                }
                self.snapshot.status = "会话已结束。".into();
            }
            Command::File { session, action } => {
                self.file_command(session, action);
            }
            Command::CancelTransfer { session, transfer } => {
                if let Some(t) = self
                    .sessions
                    .get(&session)
                    .and_then(|s| s.transfer.as_ref())
                    && t.id == transfer
                    && t.active
                {
                    self.snapshot.status = if t.control.cancel() {
                        "正在取消文件传输…"
                    } else {
                        "文件正在提交或已结束，不能再取消；请等待结果。"
                    }
                    .into();
                }
            }
            command => {
                if self.snapshot.busy {
                    self.snapshot.status = "请等待当前操作完成。".into();
                    return;
                }
                let Some(node) = self.node.clone() else {
                    self.snapshot.status = "服务尚未连接。".into();
                    return;
                };
                match command {
                    Command::GenerateRecovery { password } => {
                        let Some(account) = self.login.credential() else {
                            self.snapshot.status = "请先登录账号。".into();
                            return;
                        };
                        let token = account.token.clone();
                        let generation = self.recovery_generation;
                        self.snapshot.busy = true;
                        self.jobs.spawn(async move {
                            Event::Operation(
                                node.api()
                                    .post::<_, RecoveryCode>(
                                        "account/recovery",
                                        &RecoveryRequest { token, password },
                                    )
                                    .await
                                    .map(|r| Outcome::Recovery(generation, r.code))
                                    .map_err(error),
                            )
                        });
                    }
                    Command::ResetPassword {
                        name,
                        code,
                        password,
                    } => {
                        if self.login.credential().is_some() {
                            self.snapshot.status = "请先退出账号再使用恢复码。".into();
                            return;
                        }
                        self.snapshot.busy = true;
                        self.jobs.spawn(async move {
                            Event::Operation(
                                node.api()
                                    .post_empty(
                                        "account/reset",
                                        &PasswordReset {
                                            name,
                                            code,
                                            password,
                                        },
                                    )
                                    .await
                                    .map(|_| Outcome::PasswordReset)
                                    .map_err(error),
                            )
                        });
                    }
                    Command::Login {
                        name,
                        password,
                        create,
                        remember,
                    } => {
                        if self.login.credential().is_some() {
                            self.snapshot.status = "请先退出当前账号。".into();
                            return;
                        }
                        self.login_account(node, name, password, create, remember);
                    }
                    Command::RefreshDevices | Command::Rename { .. } | Command::Remove(_) => {
                        let Some(account) = self.login.credential() else {
                            self.snapshot.status = "请先登录账号。".into();
                            return;
                        };
                        let token = account.token.clone();
                        self.snapshot.busy = true;
                        self.jobs.spawn(async move {
                            let result = async {
                                match command {
                                    Command::Rename { device, name } => {
                                        node.api()
                                            .post_empty(
                                                "account/device/rename",
                                                &DeviceOperation {
                                                    token: token.clone(),
                                                    device,
                                                    name: Some(name),
                                                },
                                            )
                                            .await?
                                    }
                                    Command::Remove(device) => {
                                        node.api()
                                            .post_empty(
                                                "account/device/remove",
                                                &DeviceOperation {
                                                    token: token.clone(),
                                                    device,
                                                    name: None,
                                                },
                                            )
                                            .await?
                                    }
                                    _ => {}
                                }
                                node.api().devices(&token).await
                            }
                            .await;
                            Event::Operation(Ok(Outcome::Devices(result)))
                        });
                    }
                    Command::Rotate => {
                        self.rotate(true);
                    }
                    Command::Connect(target) | Command::View(target) => {
                        let Some(account) = self.login.credential() else {
                            self.snapshot.status = "请先登录当前服务器账号。".into();
                            return;
                        };
                        let token = account.token.clone();
                        if !desktop
                            && let JoinTarget::Managed { device } = &target
                            && let Some(id) = self.sessions.iter().find_map(|(&id, s)| {
                                (!s.view.incoming
                                    && s.view.files
                                    && s.view.device_id == *device
                                    && s.connection.close_reason().is_none())
                                .then_some(id)
                            })
                        {
                            self.refresh_files(id);
                            self.snapshot.status = "正在使用当前已授权的文件会话。".into();
                            return;
                        }
                        self.snapshot.busy = true;
                        self.snapshot.status = "正在请求授权，等待对方确认…".into();
                        let requested_clipboard = self.settings.request_clipboard;
                        self.jobs.spawn(async move {
                            Event::Connected(
                                reconnect::initial(
                                    Dialer::Server(node, token),
                                    target,
                                    if desktop {
                                        Permissions {
                                            control: true,
                                            files: true,
                                            clipboard: requested_clipboard,
                                            audio: true,
                                        }
                                    } else {
                                        FILES
                                    },
                                )
                                .await,
                            )
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}
