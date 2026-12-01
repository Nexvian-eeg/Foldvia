use foldvia_core::{
    APP_VERSION, ServerEndpoint, Settings,
    application::{self, Command, Controller, FileAction, Snapshot},
    update::{self, Phase, UpdateSource, UpdateView},
};
use foldvia_platform::{load_settings, monitors, settings_directory, shell};
use foldvia_protocol::{
    DeviceId, SessionId,
    files::{FileCommand, FileReply},
    signaling::JoinTarget,
};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
slint::include_modules!();

struct DisplayChoice {
    key: Option<String>,
    label: String,
}
fn display_choices(monitors: &[foldvia_platform::Monitor]) -> Vec<DisplayChoice> {
    std::iter::once(DisplayChoice {
        key: None,
        label: "主显示器（自动）".into(),
    })
    .chain(monitors.iter().enumerate().map(|(i, m)| DisplayChoice {
        key: Some(m.name.clone()),
        label: format!(
            "显示器 {} · {}×{}{}",
            i + 1,
            m.width,
            m.height,
            if m.primary { " · 主屏" } else { "" }
        ),
    }))
    .collect()
}
fn show_displays(ui: &MainWindow, choices: &mut Vec<DisplayChoice>, selected: Option<&str>) {
    let index = choices
        .iter()
        .position(|d| d.key.as_deref() == selected)
        .unwrap_or_else(|| {
            choices.push(DisplayChoice {
                key: selected.map(String::from),
                label: format!("已保存的显示器（当前不可用）：{}", selected.unwrap_or("")),
            });
            choices.len() - 1
        });
    ui.set_display_labels(strings(choices.iter().map(|d| d.label.clone())));
    ui.set_display_index(index as i32);
}
fn video_request(
    width: i32,
    height: i32,
    fps: i32,
    mbps: &str,
) -> Result<foldvia_protocol::video::VideoRequest, String> {
    let fail =
        || "画质设置无效：分辨率 16–3840 × 16–2160，帧率 1–144，码率 0.5–80 Mbps。".to_string();
    let mbps = mbps.trim().parse::<f64>().map_err(|_| fail())?;
    let bits = mbps * 1_000_000.0;
    if !bits.is_finite() || bits < 0.0 || bits > u32::MAX as f64 {
        return Err(fail());
    }
    let request = foldvia_protocol::video::VideoRequest {
        max_width: u32::try_from(width).map_err(|_| fail())?,
        max_height: u32::try_from(height).map_err(|_| fail())?,
        fps: u32::try_from(fps).map_err(|_| fail())?,
        bitrate: bits.round() as u32,
    };
    request.validate().map_err(|_| fail())?;
    Ok(request)
}
fn pick_path(ui: &MainWindow, directory: bool) -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = ui.window().window_handle();
        let raw = handle.window_handle().map_err(|e| e.to_string())?.as_raw();
        let RawWindowHandle::Win32(owner) = raw else {
            return Err("当前窗口不支持原生文件选择。".into());
        };
        foldvia_platform::file_dialog::pick(
            owner.hwnd.get(),
            if directory {
                foldvia_platform::file_dialog::Kind::Directory
            } else {
                foldvia_platform::file_dialog::Kind::File
            },
        )
        .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (ui, directory);
        Err("本平台的原生文件选择尚未实现。".into())
    }
}

fn send(ui: &slint::Weak<MainWindow>, controller: &Controller, command: Command) {
    if let Err(e) = controller.send(command)
        && let Some(ui) = ui.upgrade()
    {
        ui.set_status_text(e.to_string().into());
    }
}
fn device(value: &str) -> Option<DeviceId> {
    Some(DeviceId(hex::decode(value).ok()?.try_into().ok()?))
}
fn session(value: &str) -> Option<SessionId> {
    Some(SessionId(hex::decode(value).ok()?.try_into().ok()?))
}
fn connection(value: &str) -> Option<foldvia_core::application::ConnectionId> {
    Some(foldvia_core::application::ConnectionId(
        hex::decode(value).ok()?.try_into().ok()?,
    ))
}
fn strings(values: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}
struct SavePending {
    target: Settings,
    deadline: Instant,
}
struct SpeedSample {
    at: Instant,
    processed: u64,
    bytes_per_second: f64,
}
#[derive(Default)]
struct FileView {
    target: Option<DeviceId>,
    session: Option<SessionId>,
    revision: u64,
    path: String,
    /// Outgoing file sessions when a code-based file connection was requested.
    waiting: Option<usize>,
    /// UI-side transfer rate estimate derived from snapshot byte deltas.
    speeds: HashMap<SessionId, SpeedSample>,
}
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
fn transfer_fields(
    transfer: &foldvia_core::application::TransferView,
) -> (String, String, String, String, String) {
    use foldvia_core::{application::TransferKind, files::TransferPhase};
    let direction = match transfer.kind {
        TransferKind::Upload => "上传",
        TransferKind::Download => "下载",
    };
    let state = match transfer.progress.phase {
        TransferPhase::Preparing => "准备中",
        TransferPhase::Transferring => "传输中",
        TransferPhase::Cancelling => "正在取消",
        TransferPhase::Committing => "正在提交",
        TransferPhase::Completed => "已完成",
        TransferPhase::Cancelled => "已取消",
        TransferPhase::Failed => "失败",
    };
    let bytes = transfer
        .progress
        .total
        .map(|total| {
            format!(
                "{} / {}",
                human_bytes(transfer.progress.processed),
                human_bytes(total)
            )
        })
        .unwrap_or_else(|| human_bytes(transfer.progress.processed));
    (
        direction.into(),
        transfer.name.clone(),
        state.into(),
        bytes,
        transfer.error.clone().unwrap_or_default(),
    )
}
fn show_local(ui: &MainWindow, path: &str) {
    let result = if path.is_empty() {
        foldvia_platform::filesystem::roots().map(|roots| {
            let entries = roots
                .into_iter()
                .map(|root| LocalEntryItem {
                    name: root.clone().into(),
                    path: root.into(),
                    directory: true,
                    size: SharedString::default(),
                })
                .collect::<Vec<_>>();
            ("此电脑".to_string(), String::new(), entries)
        })
    } else {
        let base = PathBuf::from(path);
        foldvia_platform::filesystem::list(&base).map(|entries| {
            let caption = base.to_string_lossy().into_owned();
            let mut items = Vec::with_capacity(entries.len() + 1);
            if let Some(parent) = base.parent() {
                items.push(LocalEntryItem {
                    name: "..".into(),
                    path: parent.to_string_lossy().into_owned().into(),
                    directory: true,
                    size: SharedString::default(),
                });
            }
            items.extend(entries.into_iter().map(|entry| LocalEntryItem {
                name: entry.name.into(),
                path: entry.path.to_string_lossy().into_owned().into(),
                directory: entry.directory,
                size: if entry.directory {
                    SharedString::default()
                } else {
                    human_bytes(entry.bytes).into()
                },
            }));
            (caption.clone(), caption, items)
        })
    };
    match result {
        Ok((caption, resolved, entries)) => {
            ui.set_local_caption(caption.into());
            ui.set_local_path(resolved.into());
            ui.set_local_entries(ModelRc::new(VecModel::from(entries)));
        }
        Err(error) => ui.set_status_text(format!("无法读取本地目录：{error}").into()),
    }
}
fn save_tracked(
    ui: &slint::Weak<MainWindow>,
    controller: &Controller,
    pending: &Rc<RefCell<Option<SavePending>>>,
    next: Settings,
) {
    if let Some(ui) = ui.upgrade() {
        ui.set_saving_settings(true);
        ui.set_save_feedback(SharedString::default());
    }
    *pending.borrow_mut() = Some(SavePending {
        target: next.clone(),
        deadline: Instant::now() + Duration::from_secs(2),
    });
    if let Err(error) = controller.send(Command::Save(next)) {
        *pending.borrow_mut() = None;
        if let Some(ui) = ui.upgrade() {
            ui.set_saving_settings(false);
            ui.set_status_text(error.to_string().into());
            ui.set_message_text(error.to_string().into());
        }
    }
}
/// 连续修改设置时以上一次待提交的目标为基准，避免用旧快照覆盖尚未确认的改动。
fn editable_settings(
    latest: &Rc<RefCell<Snapshot>>,
    pending: &Rc<RefCell<Option<SavePending>>>,
) -> Settings {
    pending
        .borrow()
        .as_ref()
        .map(|pending| pending.target.clone())
        .unwrap_or_else(|| latest.borrow().settings.clone())
}
/// 底部临时消息面向普通用户，网络层原始错误改为可读提示；诊断页仍展示原始状态。
fn friendly_status(status: &str) -> String {
    const NETWORK: [&str; 5] = [
        "error sending request",
        "service request failed",
        "tcp connect error",
        "dns error",
        "connection refused",
    ];
    if status.starts_with("连接失败") && NETWORK.iter().any(|marker| status.contains(marker)) {
        "无法连接服务器，请检查网络或服务器地址。".into()
    } else {
        status.to_string()
    }
}
fn push_message(
    ui: &MainWindow,
    status: &str,
    message: &Rc<RefCell<Option<(String, Instant)>>>,
    last_status: &Rc<RefCell<String>>,
) {
    if status == last_status.borrow().as_str() {
        return;
    }
    last_status.borrow_mut().clear();
    last_status.borrow_mut().push_str(status);
    if status.is_empty() {
        return;
    }
    let shown = friendly_status(status);
    *message.borrow_mut() = Some((shown.clone(), Instant::now() + Duration::from_secs(8)));
    ui.set_message_text(shown.into());
}
fn sync_settings(ui: &MainWindow, s: &Snapshot, displays: &mut Vec<DisplayChoice>) {
    show_displays(ui, displays, s.settings.capture_display.as_deref());
    ui.set_upload_limit_text(s.settings.upload_limit_mbps.to_string().into());
    ui.set_video_width(s.settings.video.max_width as i32);
    ui.set_video_height(s.settings.video.max_height as i32);
    ui.set_video_fps(s.settings.video.fps as i32);
    ui.set_video_mbps(
        (s.settings.video.bitrate as f64 / 1_000_000.0)
            .to_string()
            .into(),
    );
    ui.set_lan_only(s.settings.lan_only);
    ui.set_runtime_lan_only(s.settings.lan_only);
    ui.set_block_incoming(s.settings.block_incoming);
    ui.set_allow_incoming(!s.settings.block_incoming);
    ui.set_auto_confirm(s.settings.bound_without_confirmation);
    ui.set_request_clipboard(s.settings.request_clipboard);
    ui.set_request_audio(s.settings.request_audio);
    ui.set_reduce_motion(s.settings.reduce_motion);
    ui.set_use_official(s.settings.selected == ServerEndpoint::official());
    if s.settings.selected != ServerEndpoint::official() {
        ui.set_server_input(s.settings.selected.as_str().into());
    }
    ui.set_servers(strings(
        s.settings
            .saved_servers
            .iter()
            .map(|s| s.as_str().to_owned()),
    ));
}
fn render_update(ui: &MainWindow, view: &UpdateView, automatic: bool) {
    let has_release = view.release.is_some()
        && matches!(
            view.phase,
            Phase::Available | Phase::Downloading | Phase::Downloaded
        );
    let downloadable = has_release
        && view.phase == Phase::Available
        && view
            .release
            .as_ref()
            .is_some_and(|release| release.downloadable);
    ui.set_update_source(view.source.index());
    ui.set_update_auto_check(automatic);
    ui.set_update_checking(view.phase == Phase::Checking);
    ui.set_update_available(has_release);
    ui.set_update_downloadable(downloadable);
    ui.set_update_downloading(view.phase == Phase::Downloading);
    ui.set_update_downloaded(view.phase == Phase::Downloaded);
    ui.set_update_progress(view.progress);
    ui.set_update_status(view.message.clone().into());
    ui.set_update_route(
        view.route
            .map(|source| format!("最近一次使用：{}", source.label()))
            .unwrap_or_default()
            .into(),
    );
    match view.release.as_ref().filter(|_| has_release) {
        Some(release) => {
            ui.set_update_latest_version(release.version.clone().into());
            ui.set_update_release_name(
                if release.name.is_empty() {
                    format!("Foldvia {}", release.version)
                } else {
                    release.name.clone()
                }
                .into(),
            );
            ui.set_update_release_notes(
                if release.notes.trim().is_empty() {
                    "本次发布未提供更新说明。".to_string()
                } else {
                    release.notes.clone()
                }
                .into(),
            );
            let mut meta = Vec::new();
            if !release.published.is_empty() {
                meta.push(format!("发布于 {}", release.published));
            }
            if release.downloadable {
                meta.push(format!("{} · {}", release.asset, human_bytes(release.size)));
            } else {
                meta.push("当前平台暂无自动更新包".to_string());
            }
            ui.set_update_release_meta(meta.join(" · ").into());
        }
        None => {
            ui.set_update_latest_version(SharedString::default());
            ui.set_update_release_name(SharedString::default());
            ui.set_update_release_notes(SharedString::default());
            ui.set_update_release_meta(SharedString::default());
        }
    }
}

fn render(
    ui: &MainWindow,
    s: &Snapshot,
    previous: Option<&Snapshot>,
    apply_settings: bool,
    files: &mut FileView,
    displays: &mut Vec<DisplayChoice>,
    controller: &Controller,
) {
    ui.set_status_text(s.status.clone().into());
    ui.set_busy(s.busy);
    ui.set_online(s.online);
    ui.set_account_name(s.account.clone().unwrap_or_default().into());
    ui.set_recovery_ready(s.recovery_available);
    ui.set_local_number(s.number.clone().into());
    ui.set_local_pin(s.pin.clone().into());
    ui.set_server_label(
        if s.settings.lan_only {
            "局域网独立模式"
        } else if s.settings.selected == ServerEndpoint::official() {
            "官方服务器"
        } else {
            "自建服务器"
        }
        .into(),
    );
    ui.set_has_file_sessions(s.sessions.iter().any(|s| s.files && !s.incoming));
    ui.set_has_transfers(s.sessions.iter().any(|s| s.transfer.is_some()));
    if previous.is_some_and(|p| p.account.is_none()) && s.account.is_some() {
        ui.set_account_open(false);
        ui.set_reset_mode(false);
        ui.set_register_mode(false);
        ui.set_form_error(SharedString::default());
        ui.set_confirm_text(SharedString::default());
    }
    if previous.is_none_or(|p| p.settings != s.settings) {
        // 有尚未确认的保存时保留界面上的新编辑，避免旧快照回写吞掉用户的下一次操作。
        if apply_settings {
            sync_settings(ui, s, displays);
        }
        if previous.is_some_and(|p| {
            p.settings.lan_only != s.settings.lan_only || p.settings.selected != s.settings.selected
        }) {
            ui.set_upload_source("".into());
            ui.set_download_folder("".into());
            ui.set_delete_open(false);
            ui.set_delete_session("".into());
        }
    }
    if previous.is_none_or(|p| p.devices != s.devices || p.local_device != s.local_device) {
        ui.set_devices(ModelRc::new(VecModel::from(
            s.devices
                .iter()
                .map(|d| DeviceItem {
                    id: hex::encode(d.device.0).into(),
                    name: d.name.clone().into(),
                    online: d.online,
                    local: Some(d.device) == s.local_device,
                })
                .collect::<Vec<_>>(),
        )));
    }
    if previous.is_none_or(|p| p.pending != s.pending) {
        ui.set_pending(ModelRc::new(VecModel::from(
            s.pending
                .iter()
                .map(|p| PendingItem {
                    id: hex::encode(p.session.0).into(),
                    title: format!("{} · {}", p.requester, p.device).into(),
                    permissions: [
                        p.permissions.control.then_some("桌面控制（含键鼠）"),
                        p.permissions.files.then_some("文件访问"),
                        p.permissions
                            .clipboard
                            .then_some("文本剪贴板（接收需确认）"),
                        p.permissions.audio.then_some("系统播放声音（无麦克风）"),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("、")
                    .into(),
                })
                .collect::<Vec<_>>(),
        )));
    }
    if previous.is_none_or(|p| p.sessions != s.sessions) {
        ui.set_has_clipboard_notice(s.sessions.iter().any(|s| s.clipboard_bytes > 0));
        if let Some(pending) = s.sessions.iter().find(|s| s.clipboard_bytes > 0) {
            ui.set_clipboard_banner_session(hex::encode(pending.session.0).into());
            ui.set_clipboard_banner_id(pending.clipboard_id.to_string().into());
            ui.set_clipboard_banner_title(pending.device.clone().into());
            ui.set_clipboard_banner_size(pending.clipboard_bytes.to_string().into());
        } else {
            ui.set_clipboard_banner_session(SharedString::default());
            ui.set_clipboard_banner_id(SharedString::default());
            ui.set_clipboard_banner_title(SharedString::default());
            ui.set_clipboard_banner_size(SharedString::default());
        }
        let now = Instant::now();
        for view in &s.sessions {
            if let Some(transfer) = view.transfer.as_ref().filter(|t| {
                t.active && t.progress.phase == foldvia_core::files::TransferPhase::Transferring
            }) {
                let sample = files.speeds.entry(view.session).or_insert(SpeedSample {
                    at: now,
                    processed: transfer.progress.processed,
                    bytes_per_second: 0.0,
                });
                let elapsed = now.duration_since(sample.at).as_secs_f64();
                if elapsed >= 0.4 {
                    sample.bytes_per_second =
                        transfer.progress.processed.saturating_sub(sample.processed) as f64
                            / elapsed;
                    sample.at = now;
                    sample.processed = transfer.progress.processed;
                }
            }
        }
        files.speeds.retain(|id, _| {
            s.sessions.iter().any(|view| {
                view.session == *id
                    && view.transfer.as_ref().is_some_and(|t| {
                        t.active
                            && t.progress.phase == foldvia_core::files::TransferPhase::Transferring
                    })
            })
        });
        let items = s
            .sessions
            .iter()
            .map(|p| {
                let (direction, name, state, bytes, error) =
                    p.transfer.as_ref().map(transfer_fields).unwrap_or_default();
                let speed = files
                    .speeds
                    .get(&p.session)
                    .filter(|sample| sample.bytes_per_second > 0.0)
                    .map(|sample| format!("{}/s", human_bytes(sample.bytes_per_second as u64)))
                    .unwrap_or_default();
                SessionItem {
                    connection: hex::encode(p.connection.0).into(),
                    id: hex::encode(p.session.0).into(),
                    title: p.device.clone().into(),
                    incoming: p.incoming,
                    desktop: p.desktop,
                    audio: p.audio,
                    files: p.files,
                    media: p.media.clone().into(),
                    transfer_id: p
                        .transfer
                        .as_ref()
                        .map(|t| t.id.0.to_string())
                        .unwrap_or_default()
                        .into(),
                    transfer_active: p.transfer.as_ref().is_some_and(|t| t.active),
                    transfer_cancellable: p
                        .transfer
                        .as_ref()
                        .is_some_and(|t| t.active && t.progress.phase.cancellable()),
                    transfer_ratio: p
                        .transfer
                        .as_ref()
                        .and_then(|t| {
                            t.progress.total.map(|n| {
                                if n == 0 {
                                    0.0
                                } else {
                                    t.progress.processed as f64 / n as f64
                                }
                            })
                        })
                        .unwrap_or(0.0) as f32,
                    transfer_indeterminate: p.transfer.as_ref().is_some_and(|t| {
                        matches!(
                            t.progress.phase,
                            foldvia_core::files::TransferPhase::Preparing
                                | foldvia_core::files::TransferPhase::Committing
                                | foldvia_core::files::TransferPhase::Cancelling
                        )
                    }),
                    transfer_direction: direction.into(),
                    transfer_name: name.into(),
                    transfer_state: state.into(),
                    transfer_bytes: bytes.into(),
                    transfer_error: error.into(),
                    transfer_speed: speed.into(),
                    clipboard: p.clipboard,
                    clipboard_sending: p.clipboard_sending,
                    clipboard_id: p.clipboard_id.to_string().into(),
                    clipboard_size: if p.clipboard_bytes > 0 {
                        p.clipboard_bytes.to_string().into()
                    } else {
                        SharedString::default()
                    },
                }
            })
            .collect::<Vec<_>>();
        ui.set_sessions(ModelRc::new(VecModel::from(items)));
    }
    if ui.get_delete_open()
        && !s
            .sessions
            .iter()
            .any(|v| Some(v.session) == session(ui.get_delete_session().as_str()))
    {
        ui.set_delete_open(false);
    }
    if let Some(target) = files.target {
        if let Some(view) = s
            .sessions
            .iter()
            .find(|v| v.device_id == target && v.files && !v.incoming)
        {
            ui.set_selected_session(hex::encode(view.session.0).into());
            ui.set_page(2);
            files.target = None;
        } else if !s.busy {
            files.target = None;
        }
    }
    if let Some(base) = files.waiting {
        let outgoing = s
            .sessions
            .iter()
            .filter(|v| v.files && !v.incoming)
            .collect::<Vec<_>>();
        if outgoing.len() > base {
            if let Some(view) = outgoing.last() {
                ui.set_selected_session(hex::encode(view.session.0).into());
                ui.set_page(2);
            }
            files.waiting = None;
        } else if !s.busy {
            files.waiting = None;
        }
    }
    let selected = session(ui.get_selected_session().as_str());
    if !s
        .sessions
        .iter()
        .any(|s| Some(s.session) == selected && s.files && !s.incoming)
    {
        ui.set_selected_session("".into());
        ui.set_entries(ModelRc::default());
        ui.set_roots(ModelRc::default());
        ui.set_has_next(false);
        files.path.clear();
        if let Some(session) = s.sessions.iter().find(|s| !s.incoming && s.files) {
            ui.set_selected_session(hex::encode(session.session.0).into());
        }
    }
    let selected = session(ui.get_selected_session().as_str());
    ui.set_file_busy(
        selected
            .and_then(|id| s.file_browsers.get(&id))
            .is_some_and(|b| b.busy),
    );
    ui.set_transfer_busy(
        selected
            .and_then(|id| s.sessions.iter().find(|v| v.session == id))
            .and_then(|s| s.transfer.as_ref())
            .is_some_and(|t| t.active),
    );
    if files.session != selected {
        files.session = selected;
        files.revision = 0;
        files.path.clear();
        ui.set_entries(ModelRc::default());
        ui.set_roots(ModelRc::default());
        ui.set_has_next(false);
        ui.set_remote_path("".into());
        ui.set_remote_file("".into());
        // 选中文件会话后自动读取磁盘根，避免用户面对空白远程面板。
        if let Some(id) = selected
            && s.file_browsers
                .get(&id)
                .is_none_or(|browser| browser.reply.is_none() && !browser.busy)
            && let Err(error) = controller.send(Command::File {
                session: id,
                action: FileAction::Metadata(FileCommand::Roots),
            })
        {
            ui.set_status_text(error.to_string().into());
        }
    }
    if let Some(browser) = selected.and_then(|id| s.file_browsers.get(&id))
        && files.revision != browser.revision
    {
        files.revision = browser.revision;
        let Some(reply) = browser.reply.as_deref() else {
            files.path.clear();
            ui.set_entries(ModelRc::default());
            ui.set_roots(ModelRc::default());
            ui.set_has_next(false);
            ui.set_remote_path("".into());
            ui.set_remote_file("".into());
            return;
        };
        match reply {
            FileReply::Roots { paths } => {
                ui.set_roots(strings(paths.clone()));
                ui.set_entries(ModelRc::default());
                ui.set_has_next(false);
                ui.set_remote_path("".into());
                ui.set_remote_file("".into());
                files.path.clear();
            }
            FileReply::Directory {
                path,
                entries,
                cursor,
            } => {
                if files.path != *path {
                    ui.set_remote_file("".into());
                }
                files.path = path.clone();
                ui.set_remote_path(path.clone().into());
                ui.set_entries(ModelRc::new(VecModel::from(
                    entries
                        .iter()
                        .map(|e| EntryItem {
                            name: e.name.clone().into(),
                            directory: e.directory,
                            size: format!("{} B", e.bytes).into(),
                        })
                        .collect::<Vec<_>>(),
                )));
                ui.set_has_next(cursor.is_some());
            }
            FileReply::Desktop { path } => ui.set_remote_path(path.clone().into()),
            _ => {}
        }
    }
}
#[cfg(windows)]
fn fit_main_window(ui: &MainWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = ui.window().window_handle();
    let Ok(raw) = handle.window_handle() else {
        return;
    };
    if let RawWindowHandle::Win32(raw) = raw.as_raw()
        && let Err(error) = foldvia_platform::window::fit_to_work_area(raw.hwnd.get())
    {
        eprintln!("Foldvia window placement failed: {error}");
    }
}
#[cfg(not(windows))]
fn fit_main_window(_: &MainWindow) {}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut directory = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!(
                    "Foldvia 折距 {}（线协议 {}）",
                    APP_VERSION,
                    foldvia_protocol::VERSION
                );
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "Foldvia 折距 {}\n\n用法: foldvia-client [--data-dir <绝对路径>] [--inspect-platform] [--version]",
                    APP_VERSION
                );
                return Ok(());
            }
            "--inspect-platform" => {
                for m in monitors()? {
                    println!(
                        "{}x{} at {},{} primary={}",
                        m.width, m.height, m.left, m.top, m.primary
                    );
                }
                return Ok(());
            }
            "--data-dir" => {
                directory = Some(PathBuf::from(
                    args.next()
                        .ok_or("--data-dir needs an absolute directory")?,
                ))
            }
            _ => return Err(format!("unknown argument: {arg}").into()),
        }
    }
    let directory = directory.map_or_else(settings_directory, Ok)?;
    if !directory.is_absolute() {
        return Err("data directory must be absolute".into());
    }
    let settings: Settings = load_settings(&directory.join("settings.json"))?.unwrap_or_default();
    settings.validate()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Foldvia".into());
    let (controller, mut views, updater, update_views) = {
        let _guard = runtime.enter();
        let (controller, views) = application::start(directory.clone(), settings.clone(), name);
        let (updater, update_views) = update::start(
            directory.clone(),
            APP_VERSION,
            settings.update_source,
            settings.check_updates_on_start,
        );
        (controller, views, updater, update_views)
    };
    let ui = MainWindow::new()?;
    let catalog = monitors();
    let displays = Rc::new(RefCell::new(display_choices(
        catalog.as_deref().unwrap_or_default(),
    )));
    let current_views = views.clone();
    {
        let w = ui.as_weak();
        let displays = displays.clone();
        ui.on_refresh_displays(move || {
            let Some(ui) = w.upgrade() else {
                return;
            };
            let selected = usize::try_from(ui.get_display_index())
                .ok()
                .and_then(|i| displays.borrow().get(i).map(|d| d.key.clone()));
            match (monitors(), selected) {
                (Ok(monitors), Some(selected)) => {
                    let mut choices = display_choices(&monitors);
                    show_displays(&ui, &mut choices, selected.as_deref());
                    *displays.borrow_mut() = choices;
                }
                (Err(e), _) => ui.set_status_text(format!("显示器列表刷新失败：{e}").into()),
                _ => ui.set_status_text("共享显示器选择已失效，请重新打开设置。".into()),
            }
        });
    }
    {
        let w = ui.as_weak();
        let current = current_views.clone();
        ui.on_pick_local(move |directory| {
            let Some(ui) = w.upgrade() else {
                return;
            };
            let scope = current.borrow().settings.clone();
            match pick_path(&ui, directory) {
                Ok(Some(path)) => {
                    let now = current.borrow();
                    if scope.selected != now.settings.selected
                        || scope.lan_only != now.settings.lan_only
                    {
                        ui.set_status_text("连接范围已改变，请重新选择本机路径。".into());
                        return;
                    }
                    match path.to_str() {
                        Some(path) => {
                            if directory {
                                ui.set_download_folder(path.into());
                            } else {
                                ui.set_upload_source(path.into());
                            }
                        }
                        None => ui.set_status_text("所选路径无法转换为 Unicode。".into()),
                    }
                }
                Ok(None) => {}
                Err(e) => ui.set_status_text(e.into()),
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_local_browse(move |path| {
            if let Some(ui) = w.upgrade() {
                show_local(&ui, path.as_str());
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_generate_recovery(move |password| {
            send(
                &w,
                &c,
                Command::GenerateRecovery {
                    password: password.to_string(),
                },
            )
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_clear_recovery(move || send(&w, &c, Command::ClearRecovery));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_copy_recovery(move || send(&w, &c, Command::CopyRecovery));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_reset_password(move |name, code, password| {
            if password.chars().count() < 10 {
                if let Some(ui) = w.upgrade() {
                    ui.set_form_error("新密码至少 10 位字符。".into());
                }
                return;
            }
            match hex::decode(code.trim())
                .ok()
                .and_then(|v| v.try_into().ok())
            {
                Some(bytes) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_form_error(SharedString::default());
                    }
                    send(
                        &w,
                        &c,
                        Command::ResetPassword {
                            name: name.to_string(),
                            code: foldvia_protocol::signaling::Secret(bytes),
                            password: password.to_string(),
                        },
                    );
                }
                None => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_form_error("请输入完整的 64 位十六进制恢复码。".into());
                    }
                }
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_cancel_transfer(move |id, transfer| {
            if let (Some(session), Ok(transfer)) = (session(&id), transfer.parse::<u64>()) {
                send(
                    &w,
                    &c,
                    Command::CancelTransfer {
                        session,
                        transfer: foldvia_core::application::TransferId(transfer),
                    },
                );
            }
        });
    }
    ui.on_parse_pair(
        |input| match foldvia_protocol::pairing::PairCode::parse(&input) {
            Some(p) => PairedEntry {
                number: p.number.into(),
                pin: p.pin.into(),
                valid: true,
            },
            None => PairedEntry::default(),
        },
    );
    ui.set_platform_text(
        match catalog {
            Ok(m) => format!("已识别 {} 台显示器", m.len()),
            Err(e) => format!("显示器枚举：{e}"),
        }
        .into(),
    );
    ui.set_version_text(format!("Foldvia 折距 · 版本 {APP_VERSION}").into());
    ui.set_protocol_text(format!("线协议 v{}", foldvia_protocol::VERSION).into());
    show_local(&ui, "");
    let latest = Rc::new(RefCell::new(views.borrow_and_update().clone()));
    let latest_update = Rc::new(RefCell::new(update_views.borrow().clone()));
    let files = Rc::new(RefCell::new(FileView::default()));
    let pending_save = Rc::new(RefCell::new(None::<SavePending>));
    let save_ok_until = Rc::new(RefCell::new(None::<Instant>));
    let message = Rc::new(RefCell::new(None::<(String, Instant)>));
    let last_status = Rc::new(RefCell::new(String::new()));
    render(
        &ui,
        &latest.borrow(),
        None,
        true,
        &mut files.borrow_mut(),
        &mut displays.borrow_mut(),
        &controller,
    );
    {
        let status = latest.borrow().status.clone();
        push_message(&ui, &status, &message, &last_status);
    }
    render_update(
        &ui,
        &latest_update.borrow(),
        latest.borrow().settings.check_updates_on_start,
    );
    let timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let latest = latest.clone();
        let files = files.clone();
        let displays = displays.clone();
        let controller = controller.clone();
        let pending_save = pending_save.clone();
        let save_ok_until = save_ok_until.clone();
        let message = message.clone();
        let last_status = last_status.clone();
        let latest_update = latest_update.clone();
        let mut update_views = update_views.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                let now = Instant::now();
                let pending = pending_save
                    .borrow()
                    .as_ref()
                    .map(|pending| (pending.target.clone(), pending.deadline));
                if let Some((target, deadline)) = pending {
                    let current = views.borrow().settings.clone();
                    if current == target {
                        *pending_save.borrow_mut() = None;
                        if let Some(ui) = weak.upgrade() {
                            ui.set_saving_settings(false);
                            ui.set_save_feedback("已保存".into());
                        }
                        *save_ok_until.borrow_mut() = Some(now + Duration::from_secs(2));
                    } else if now >= deadline {
                        *pending_save.borrow_mut() = None;
                        if let Some(ui) = weak.upgrade() {
                            ui.set_saving_settings(false);
                            ui.set_save_feedback(SharedString::default());
                            let snapshot = views.borrow();
                            sync_settings(&ui, &snapshot, &mut displays.borrow_mut());
                        }
                    }
                }
                let feedback_expired = save_ok_until.borrow().is_some_and(|until| now >= until);
                if feedback_expired {
                    *save_ok_until.borrow_mut() = None;
                    if let Some(ui) = weak.upgrade() {
                        ui.set_save_feedback(SharedString::default());
                    }
                }
                let message_expired = message
                    .borrow()
                    .as_ref()
                    .is_some_and(|(_, until)| now >= *until);
                if message_expired {
                    *message.borrow_mut() = None;
                    if let Some(ui) = weak.upgrade() {
                        ui.set_message_text(SharedString::default());
                    }
                }
                if views.has_changed().unwrap_or(false)
                    && let Some(ui) = weak.upgrade()
                {
                    let next = views.borrow_and_update().clone();
                    push_message(&ui, &next.status, &message, &last_status);
                    let apply_settings = pending_save.borrow().is_none();
                    render(
                        &ui,
                        &next,
                        Some(&latest.borrow()),
                        apply_settings,
                        &mut files.borrow_mut(),
                        &mut displays.borrow_mut(),
                        &controller,
                    );
                    *latest.borrow_mut() = next;
                }
                if update_views.has_changed().unwrap_or(false) {
                    let next = update_views.borrow_and_update().clone();
                    if let Some(ui) = weak.upgrade() {
                        render_update(&ui, &next, latest.borrow().settings.check_updates_on_start);
                    }
                    *latest_update.borrow_mut() = next;
                }
            },
        );
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_reconnect(move || send(&w, &c, Command::Reconnect));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_login(move |name, password, create, remember| {
            if let Some(ui) = w.upgrade() {
                if name.trim().is_empty() {
                    ui.set_form_error("请输入账号。".into());
                    return;
                }
                if password.chars().count() < 10 {
                    ui.set_form_error("密码至少 10 位字符。".into());
                    return;
                }
                ui.set_form_error(SharedString::default());
            }
            send(
                &w,
                &c,
                Command::Login {
                    name: name.to_string(),
                    password: password.to_string(),
                    create,
                    remember,
                },
            )
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_logout(move || send(&w, &c, Command::Logout));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_refresh_devices(move || send(&w, &c, Command::RefreshDevices));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_rotate(move || send(&w, &c, Command::Rotate));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_copy_code(move || send(&w, &c, Command::CopyCode));
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_rename_device(move |id, name| {
            if let Some(device) = device(&id) {
                send(
                    &w,
                    &c,
                    Command::Rename {
                        device,
                        name: name.to_string(),
                    },
                );
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_remove_device(move |id| {
            if let Some(device) = device(&id) {
                send(&w, &c, Command::Remove(device));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_view_code(move |number, pin| {
            send(
                &w,
                &c,
                Command::View(JoinTarget::Code {
                    number: number.to_string(),
                    pin: pin.to_string(),
                }),
            )
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_view_device(move |id| {
            if let Some(device) = device(&id) {
                send(&w, &c, Command::View(JoinTarget::Managed { device }));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let files = files.clone();
        let latest = latest.clone();
        ui.on_connect_code(move |number, pin| {
            files.borrow_mut().waiting = Some(
                latest
                    .borrow()
                    .sessions
                    .iter()
                    .filter(|v| v.files && !v.incoming)
                    .count(),
            );
            send(
                &w,
                &c,
                Command::Connect(JoinTarget::Code {
                    number: number.to_string(),
                    pin: pin.to_string(),
                }),
            )
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let files = files.clone();
        ui.on_connect_device(move |id| {
            if let Some(device) = device(&id) {
                files.borrow_mut().target = Some(device);
                send(&w, &c, Command::Connect(JoinTarget::Managed { device }));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_decide(move |id, allow| {
            if let Some(session) = session(&id) {
                send(&w, &c, Command::Decide { session, allow });
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_disconnect(move |id| {
            if let Some(connection) = connection(&id) {
                send(&w, &c, Command::Disconnect(connection));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_retry_audio(move |id| {
            if let Some(id) = session(&id) {
                send(&w, &c, Command::RetryAudio(id));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_send_clipboard(move |id| {
            if let Some(id) = session(&id) {
                send(&w, &c, Command::SendClipboard(id));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_receive_clipboard(move |id, transfer, accept| {
            if let (Some(session), Ok(id)) = (session(&id), transfer.parse::<u64>()) {
                send(
                    &w,
                    &c,
                    Command::ReceiveClipboard {
                        session,
                        id,
                        accept,
                    },
                );
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        ui.on_save_preference(move |key, value| {
            let mut next = editable_settings(&latest, &pending);
            match key.as_str() {
                "allow-incoming" => next.block_incoming = !value,
                "auto-confirm" => next.bound_without_confirmation = value,
                "clipboard" => next.request_clipboard = value,
                "audio" => next.request_audio = value,
                "reduce-motion" => next.reduce_motion = value,
                _ => return,
            }
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let displays = displays.clone();
        let pending = pending_save.clone();
        ui.on_save_display(move |index| {
            let Some(display) = usize::try_from(index)
                .ok()
                .and_then(|i| displays.borrow().get(i).map(|d| d.key.clone()))
            else {
                if let Some(ui) = w.upgrade() {
                    ui.set_status_text("共享显示器选择无效。".into());
                    ui.set_message_text("共享显示器选择无效。".into());
                }
                return;
            };
            let mut next = editable_settings(&latest, &pending);
            next.capture_display = display;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        ui.on_apply_connection(move |lan, official, address| {
            let mut next = editable_settings(&latest, &pending);
            let endpoint = if lan {
                Ok(next.selected.clone())
            } else if official {
                Ok(ServerEndpoint::official())
            } else {
                ServerEndpoint::parse(&address)
            };
            match endpoint {
                Ok(endpoint) => {
                    next.selected = endpoint;
                    next.lan_only = lan;
                    if next.selected != ServerEndpoint::official()
                        && !next.saved_servers.contains(&next.selected)
                    {
                        next.saved_servers.push(next.selected.clone());
                    }
                    save_tracked(&w, &c, &pending, next);
                }
                Err(e) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_status_text(e.to_string().into());
                        ui.set_message_text(e.to_string().into());
                    }
                }
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        ui.on_apply_quality(move |width, height, fps, mbps| {
            let request = match video_request(width, height, fps, mbps.as_str()) {
                Ok(r) => r,
                Err(e) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_status_text(e.clone().into());
                        ui.set_message_text(e.into());
                    }
                    return;
                }
            };
            let mut next = editable_settings(&latest, &pending);
            next.video = request;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        ui.on_apply_upload(move |limit| {
            let limit = match limit.trim().parse::<u32>() {
                Ok(limit) if limit <= 1000 => limit,
                _ => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_status_text("发送上限需为 0–1000 Mbps，0 表示不限速。".into());
                        ui.set_message_text("发送上限需为 0–1000 Mbps，0 表示不限速。".into());
                    }
                    return;
                }
            };
            let mut next = editable_settings(&latest, &pending);
            next.upload_limit_mbps = limit;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let w = ui.as_weak();
        let updater = updater.clone();
        ui.on_check_update(move || {
            if !updater.check(true)
                && let Some(ui) = w.upgrade()
            {
                ui.set_status_text("更新模块正忙，请稍后重试。".into());
            }
        });
    }
    {
        let w = ui.as_weak();
        let updater = updater.clone();
        ui.on_download_update(move || {
            if !updater.download()
                && let Some(ui) = w.upgrade()
            {
                ui.set_status_text("更新模块正忙，请稍后重试。".into());
            }
        });
    }
    {
        let updater = updater.clone();
        ui.on_cancel_update(move || {
            updater.cancel();
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        let updater = updater.clone();
        ui.on_select_update_source(move |index| {
            let Some(source) = UpdateSource::from_index(index) else {
                if let Some(ui) = w.upgrade() {
                    ui.set_status_text("无效的更新源。".into());
                }
                return;
            };
            updater.set_source(source);
            let mut next = editable_settings(&latest, &pending);
            next.update_source = source;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        let updater = updater.clone();
        ui.on_toggle_update_auto_check(move |enabled| {
            updater.set_automatic(enabled);
            let mut next = editable_settings(&latest, &pending);
            next.check_updates_on_start = enabled;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let w = ui.as_weak();
        let directory = directory.clone();
        let latest_update = latest_update.clone();
        ui.on_open_download_folder(move || {
            let downloaded = latest_update.borrow().downloaded.clone();
            let target = downloaded.unwrap_or_else(|| directory.join("updates"));
            if !target.exists()
                && let Err(error) = std::fs::create_dir_all(&target)
            {
                if let Some(ui) = w.upgrade() {
                    ui.set_status_text(format!("无法打开更新目录：{error}").into());
                }
                return;
            }
            if let Err(error) = shell::reveal(&target)
                && let Some(ui) = w.upgrade()
            {
                ui.set_status_text(format!("无法打开更新目录：{error}").into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_open_project_page(move || {
            if let Err(error) = shell::open_url(update::PROJECT_URL)
                && let Some(ui) = w.upgrade()
            {
                ui.set_status_text(format!("无法打开项目主页：{error}").into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_open_releases_page(move || {
            if let Err(error) = shell::open_url(update::RELEASES_URL)
                && let Some(ui) = w.upgrade()
            {
                ui.set_status_text(format!("无法打开发布页面：{error}").into());
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_browse(move |id, path| {
            if let Some(session) = session(&id) {
                let command = if path.is_empty() {
                    FileCommand::Roots
                } else {
                    FileCommand::List {
                        path: path.to_string(),
                        cursor: None,
                    }
                };
                send(
                    &w,
                    &c,
                    Command::File {
                        session,
                        action: FileAction::Metadata(command),
                    },
                );
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        ui.on_file_action(move |id, action, remote, local| {
            let Some(session) = session(&id) else {
                return;
            };
            let action = match action.as_str() {
                "desktop" => FileAction::Metadata(FileCommand::Desktop),
                "next" => {
                    let snapshot = latest.borrow();
                    let Some(FileReply::Directory {
                        path,
                        cursor: Some(cursor),
                        ..
                    }) = snapshot
                        .file_browsers
                        .get(&session)
                        .and_then(|b| b.reply.as_deref())
                    else {
                        return;
                    };
                    if path != remote.as_str() {
                        return;
                    }
                    FileAction::Metadata(FileCommand::List {
                        path: path.clone(),
                        cursor: Some(cursor.clone()),
                    })
                }
                "upload" => FileAction::Upload {
                    local: PathBuf::from(local.as_str()),
                    remote: match foldvia_core::files::upload_path(
                        remote.as_str(),
                        std::path::Path::new(local.as_str()),
                    ) {
                        Ok(path) => path,
                        Err(e) => {
                            if let Some(ui) = w.upgrade() {
                                ui.set_status_text(e.to_string().into());
                            }
                            return;
                        }
                    },
                },
                "download" => FileAction::Download {
                    remote: remote.to_string(),
                    local: match foldvia_core::files::download_path(
                        std::path::Path::new(local.as_str()),
                        remote.as_str(),
                    ) {
                        Ok(path) => path,
                        Err(e) => {
                            if let Some(ui) = w.upgrade() {
                                ui.set_status_text(e.to_string().into());
                            }
                            return;
                        }
                    },
                },
                "mkdir" => FileAction::Metadata(FileCommand::CreateDirectory {
                    path: remote.to_string(),
                    name: local.to_string(),
                }),
                "rename" => FileAction::Metadata(FileCommand::Rename {
                    path: remote.to_string(),
                    name: local.to_string(),
                }),
                "delete" => FileAction::Metadata(FileCommand::Delete {
                    path: remote.to_string(),
                    recursive: true,
                }),
                _ => return,
            };
            send(&w, &c, Command::File { session, action });
        });
    }
    ui.show()?;
    {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(150), move || {
            if let Some(ui) = weak.upgrade() {
                fit_main_window(&ui);
            }
        });
    }
    let result = ui.run();
    timer.stop();
    drop(ui);
    let _ = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), async {
            let _ = controller.shutdown().await;
            let _ = updater.shutdown().await;
        })
        .await
    });
    drop(controller);
    drop(updater);
    runtime.shutdown_timeout(Duration::from_secs(2));
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quality_request_rejects_non_finite_overflow_and_out_of_range_inputs() {
        for (input, expected) in [
            ("0.5", 500_000),
            ("30", 30_000_000),
            ("40", 40_000_000),
            ("80", 80_000_000),
        ] {
            assert_eq!(
                video_request(1920, 1080, 60, input).unwrap().bitrate,
                expected
            );
        }
        for input in ["NaN", "inf", "-1", "0", "0.49", "80.01", "1e100", "text"] {
            assert!(
                video_request(1920, 1080, 60, input).is_err(),
                "accepted {input}"
            );
        }
        assert!(video_request(1920, 1080, 0, "8").is_err());
        assert!(video_request(-1, 1080, 60, "8").is_err());
        assert!(video_request(1920, 1080, 60, "8").is_ok());
    }
}
