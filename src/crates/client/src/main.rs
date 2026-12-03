#![cfg_attr(windows, windows_subsystem = "windows")]
use foldvia_core::{
    APP_VERSION, ServerEndpoint, Settings,
    application::{self, Command, Controller, FileAction, Snapshot},
    update::{self, PendingOutcome, Phase, UpdateSource, UpdateView},
};
use foldvia_platform::{load_settings, monitors, settings_directory, shell};
use foldvia_protocol::{
    DeviceId, SessionId,
    files::{FileCommand, FileReply},
    signaling::JoinTarget,
};
#[cfg(windows)]
use slint::Model;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use update_install::{InstallOutcome, InstallRequest};
slint::include_modules!();
mod update_install;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CaptureChoice {
    Display(Option<String>),
    Window(foldvia_core::WindowSelection),
}
impl CaptureChoice {
    fn selected(settings: &Settings) -> Self {
        settings.capture_window.clone().map_or_else(
            || Self::Display(settings.capture_display.clone()),
            Self::Window,
        )
    }
    fn apply(self, settings: &mut Settings) {
        match self {
            Self::Display(name) => {
                settings.capture_display = name;
                settings.capture_window = None;
            }
            Self::Window(window) => settings.capture_window = Some(window),
        }
    }
}
#[derive(Clone)]
struct DisplayChoice {
    key: CaptureChoice,
    label: String,
}
fn display_choices(monitors: &[foldvia_platform::Monitor]) -> Vec<DisplayChoice> {
    std::iter::once(DisplayChoice {
        key: CaptureChoice::Display(None),
        label: "主显示器（自动）".into(),
    })
    .chain(monitors.iter().enumerate().map(|(i, m)| DisplayChoice {
        key: CaptureChoice::Display(Some(m.name.clone())),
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
fn capture_choices() -> Result<Vec<DisplayChoice>, String> {
    let choices = display_choices(&monitors().map_err(|e| e.to_string())?);
    #[cfg(windows)]
    let choices = {
        let mut choices = choices;
        for window in foldvia_platform::win32::capture::windows().map_err(|e| e.to_string())? {
            choices.push(DisplayChoice {
                key: CaptureChoice::Window(foldvia_core::WindowSelection {
                    id: Some(window.id),
                }),
                label: format!(
                    "窗口 · {}{}",
                    window.title,
                    if window.minimized {
                        "（已最小化）"
                    } else {
                        ""
                    }
                ),
            });
        }
        choices
    };
    Ok(choices)
}
fn show_displays(ui: &MainWindow, choices: &mut Vec<DisplayChoice>, selected: CaptureChoice) {
    let index = choices
        .iter()
        .position(|d| d.key == selected)
        .unwrap_or_else(|| {
            choices.push(DisplayChoice {
                label: match &selected {
                    CaptureChoice::Display(name) => format!(
                        "已保存的显示器（当前不可用）：{}",
                        name.as_deref().unwrap_or("")
                    ),
                    CaptureChoice::Window(_) => "窗口已关闭或需重新选择（不自动共享桌面）".into(),
                },
                key: selected,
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

fn recover_settings(
    path: &std::path::Path,
    detail: String,
) -> Result<Option<Settings>, slint::PlatformError> {
    let window = SettingsRecovery::new()?;
    window.set_detail(format!("{}\n{detail}", path.display()).into());
    let restored = Rc::new(RefCell::new(None));
    let result = restored.clone();
    let path = path.to_owned();
    let weak = window.as_weak();
    window.on_restore(move || {
        let Some(window) = weak.upgrade() else { return };
        let settings = Settings {
            block_incoming: true,
            lan_only: true,
            bound_without_confirmation: false,
            allow_audio: false,
            check_updates_on_start: false,
            ..Settings::default()
        };
        let attempt = (|| -> Result<_, Box<dyn std::error::Error>> {
            use std::io::Write;
            let suffix = hex::encode(foldvia_core::application::ConnectionId::new().0);
            let backup = path.with_extension(format!("damaged-{suffix}.json"));
            {
                let mut original = std::fs::File::open(&path)?;
                let mut copy = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(backup)?;
                std::io::copy(&mut original, &mut copy)?;
                copy.flush()?;
                copy.sync_all()?;
                // Close both handles before replacing the original on Windows.
            }
            foldvia_platform::save_settings(&path, &settings)?;
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                result.replace(Some(settings));
                if let Err(error) = window.hide() {
                    window.set_detail(error.to_string().into());
                }
            }
            Err(error) => window.set_detail(format!("恢复失败：{error}").into()),
        }
    });
    let weak = window.as_weak();
    window.on_exit(move || {
        if let Some(window) = weak.upgrade()
            && let Err(error) = window.hide()
        {
            window.set_detail(error.to_string().into());
        }
    });
    window.run()?;
    Ok(restored.take())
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
    /// Remote entries accumulated across cursor pages of the same directory.
    /// The exact connection requested by the file connection form.
    waiting: Option<foldvia_core::application::ConnectionId>,
    selected_connection: Option<foldvia_core::application::ConnectionId>,
    /// UI-side transfer rate estimate derived from snapshot byte deltas.
    speeds: HashMap<SessionId, SpeedSample>,
}
/// 控制码/验证码每三位分组显示，复制时仍使用原始值。
fn group_digits(value: &str) -> String {
    let digits: Vec<char> = value.chars().filter(char::is_ascii_digit).collect();
    digits
        .chunks(3)
        .map(|chunk| chunk.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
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
fn local_browser(ui: &MainWindow, runtime: &tokio::runtime::Runtime) {
    use foldvia_platform::filesystem::{self, DirectoryEntry};
    let (requests, mut work) = tokio::sync::watch::channel((0u64, String::new(), false));
    let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let start = {
        let generation = generation.clone();
        let weak = ui.as_weak();
        move |path: String, next: bool| {
            if let Some(ui) = weak.upgrade() {
                let id = generation.fetch_add(1, Ordering::AcqRel) + 1;
                ui.set_local_loading(true);
                ui.set_local_notice(SharedString::default());
                requests.send_replace((id, path, next));
            }
        }
    };
    let navigate = start.clone();
    ui.on_local_browse(move |path| navigate(path.to_string(), false));
    let weak = ui.as_weak();
    let next = start.clone();
    ui.on_local_next(move || {
        if let Some(ui) = weak.upgrade() {
            next(ui.get_local_path().to_string(), true);
        }
    });
    let weak = ui.as_weak();
    runtime.spawn(async move {
        let mut cursor = None;
        while work.changed().await.is_ok() {
            let (id, path, next) = work.borrow_and_update().clone();
            let previous = if next { cursor.take() } else { None };
            let base = PathBuf::from(&path);
            let result = tokio::task::spawn_blocking(move || {
                if path.is_empty() {
                    return filesystem::roots().map(|roots| {
                        let rows = roots
                            .into_iter()
                            .map(|root| DirectoryEntry {
                                name: root.clone(),
                                path: root.into(),
                                directory: true,
                                bytes: 0,
                            })
                            .collect();
                        (base, rows, None, 0usize)
                    });
                }
                let page = filesystem::list_page(&base, previous.as_ref())?;
                let mut rows = page.entries;
                if let Some(parent) = base.parent() {
                    rows.insert(
                        0,
                        DirectoryEntry {
                            name: "..".into(),
                            path: parent.to_owned(),
                            directory: true,
                            bytes: 0,
                        },
                    );
                }
                Ok((base, rows, page.next, page.unreadable))
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            let result = result.map(|(base, entries, next, unreadable)| {
                cursor = next;
                (base, entries, cursor.is_some(), unreadable)
            });
            let weak = weak.clone();
            let revision = generation.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if id != revision.load(Ordering::Acquire) {
                    return;
                }
                let Some(ui) = weak.upgrade() else { return };
                ui.set_local_loading(false);
                match result {
                    Ok((base, entries, more, unreadable)) => {
                        let resolved = base.to_string_lossy();
                        ui.set_local_caption(if resolved.is_empty() {
                            "此电脑".into()
                        } else {
                            resolved.as_ref().into()
                        });
                        ui.set_local_path(resolved.as_ref().into());
                        ui.set_local_has_next(more);
                        ui.set_local_entries(ModelRc::new(VecModel::from(
                            entries
                                .into_iter()
                                .map(|entry| LocalEntryItem {
                                    name: entry.name.into(),
                                    path: entry.path.to_string_lossy().as_ref().into(),
                                    directory: entry.directory,
                                    size: if entry.directory {
                                        SharedString::default()
                                    } else {
                                        human_bytes(entry.bytes).into()
                                    },
                                })
                                .collect::<Vec<_>>(),
                        )));
                        if unreadable != 0 {
                            ui.set_local_notice(format!("有 {unreadable} 个条目无法读取。").into());
                        }
                    }
                    Err(error) => {
                        ui.set_local_has_next(false);
                        ui.set_local_notice(format!("无法读取本地目录：{error}").into());
                    }
                }
            });
        }
    });
    start(String::new(), false);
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
/// Persists a validated endpoint, including the bounded saved-server list.
fn commit_connection(
    ui: &slint::Weak<MainWindow>,
    controller: &Controller,
    pending: &Rc<RefCell<Option<SavePending>>>,
    next: Settings,
) {
    let mut next = next;
    if next.selected != ServerEndpoint::official() && !next.saved_servers.contains(&next.selected) {
        next.saved_servers.push(next.selected.clone());
    }
    save_tracked(ui, controller, pending, next);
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
    const RESPONSE: [&str; 3] = [
        "invalid service response",
        "service identity or protocol mismatch",
        "invalid device proof",
    ];
    if status.starts_with("连接失败") && NETWORK.iter().any(|marker| status.contains(marker)) {
        "无法连接服务器，请检查网络或服务器地址。".into()
    } else if RESPONSE.iter().any(|marker| status.contains(marker)) {
        format!("{status}（服务器响应无法识别，请确认地址指向 Foldvia 服务器且版本匹配）")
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
    ui.set_message_text(shown.clone().into());
    // 账号弹窗遮挡浮层提示；把同一状态写进表单错误，登录失败才看得见原因。
    if ui.get_account_open() {
        ui.set_form_error(shown.into());
    }
}
fn sync_settings(
    ui: &MainWindow,
    s: &Snapshot,
    previous: Option<&Settings>,
    displays: &mut Vec<DisplayChoice>,
) {
    if previous
        .is_none_or(|old| CaptureChoice::selected(old) != CaptureChoice::selected(&s.settings))
    {
        show_displays(ui, displays, CaptureChoice::selected(&s.settings));
    }
    if previous.is_none_or(|old| old.upload_limit_mbps != s.settings.upload_limit_mbps) {
        ui.set_upload_limit_text(s.settings.upload_limit_mbps.to_string().into());
    }
    let preset = match s.settings.video_preset {
        foldvia_core::VideoPreset::Smooth => 0,
        foldvia_core::VideoPreset::Balanced => 1,
        foldvia_core::VideoPreset::Clear => 2,
        foldvia_core::VideoPreset::Custom => 3,
    };
    ui.set_applied_video_preset(preset);
    if previous.is_none_or(|old| {
        old.video != s.settings.video || old.video_preset != s.settings.video_preset
    }) {
        ui.set_video_width(s.settings.video.max_width.to_string().into());
        ui.set_video_height(s.settings.video.max_height.to_string().into());
        ui.set_video_fps(s.settings.video.fps.to_string().into());
        ui.set_video_mbps(
            (s.settings.video.bitrate as f64 / 1_000_000.0)
                .to_string()
                .into(),
        );
        ui.set_video_custom(preset == 3);
    }
    if previous.is_none_or(|old| old.lan_only != s.settings.lan_only) {
        ui.set_lan_only(s.settings.lan_only);
    }
    ui.set_runtime_lan_only(s.settings.lan_only);
    ui.set_block_incoming(s.settings.block_incoming);
    ui.set_allow_incoming(!s.settings.block_incoming);
    ui.set_auto_confirm(s.settings.bound_without_confirmation);
    ui.set_request_clipboard(s.settings.request_clipboard);
    ui.set_allow_audio(s.settings.allow_audio);
    ui.set_reduce_motion(s.settings.reduce_motion);
    ui.set_close_to_tray(s.settings.close_to_tray);
    if previous.is_none_or(|old| old.selected != s.settings.selected) {
        ui.set_use_official(s.settings.selected == ServerEndpoint::official());
        if s.settings.selected != ServerEndpoint::official() {
            ui.set_server_input(s.settings.selected.as_str().into());
        }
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

fn update_activity_text(snapshot: &Snapshot) -> String {
    let sessions = snapshot.sessions.len();
    if sessions == 0 {
        return String::new();
    }
    let transfers = snapshot
        .sessions
        .iter()
        .filter(|session| session.transfer.is_some())
        .count();
    if transfers > 0 {
        format!(
            "当前有 {sessions} 个活动远程会话，其中 {transfers} 个正在传输文件。更新会结束这些连接。"
        )
    } else {
        format!("当前有 {sessions} 个活动远程会话。更新会结束这些会话。")
    }
}

/// A required local decision must remain reachable in tray/background mode.
fn restore_for_confirmation(ui: &MainWindow) {
    if !ui.window().is_visible() || ui.window().is_minimized() {
        ui.window().set_minimized(false);
        let _ = ui.show();
    }
}

/// Opens the install prompt once per downloaded version and keeps the activity
/// warning in sync with the current application snapshot.
fn sync_update_prompt(
    ui: &MainWindow,
    view: &UpdateView,
    snapshot: &Snapshot,
    prompted: &mut Option<String>,
) {
    let activity = update_activity_text(snapshot);
    ui.set_update_has_activity(!activity.is_empty());
    ui.set_update_activity_text(activity.into());
    if view.phase != Phase::Downloaded {
        ui.set_update_install_open(false);
        return;
    }
    let version = view
        .release
        .as_ref()
        .map(|release| release.version.clone())
        .unwrap_or_default();
    if !version.is_empty() && prompted.as_deref() != Some(version.as_str()) {
        *prompted = Some(version);
        restore_for_confirmation(ui);
        ui.set_update_install_status(SharedString::default());
        ui.set_update_install_open(true);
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
    ui.set_local_number(group_digits(&s.number).into());
    ui.set_local_pin(group_digits(&s.pin).into());
    ui.set_server_label(
        if s.settings.lan_only {
            "局域网"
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
            sync_settings(ui, s, previous.map(|p| &p.settings), displays);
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
        if s.pending.iter().any(|request| {
            previous.is_none_or(|old| !old.pending.iter().any(|p| p.session == request.session))
        }) {
            restore_for_confirmation(ui);
        }
        ui.set_pending(ModelRc::new(VecModel::from(
            s.pending
                .iter()
                .map(|p| PendingItem {
                    id: hex::encode(p.session.0).into(),
                    title: format!("{} · {}", p.requester, p.device).into(),
                    control: p.permissions.control,
                    files: p.permissions.files,
                    clipboard: p.permissions.clipboard,
                    audio: p.permissions.audio && s.settings.allow_audio && cfg!(windows),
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
            if previous.is_none_or(|old| {
                !old.sessions.iter().any(|session| {
                    session.session == pending.session
                        && session.clipboard_id == pending.clipboard_id
                        && session.clipboard_bytes > 0
                })
            }) {
                restore_for_confirmation(ui);
            }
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
                    audio_muted: p.audio_muted,
                    audio_requested: p.audio_requested,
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
    if let Some(connection) = files.waiting {
        if let Some(view) = s
            .sessions
            .iter()
            .find(|v| v.connection == connection && v.files && !v.incoming)
        {
            ui.set_selected_session(hex::encode(view.session.0).into());
            ui.set_page(2);
            files.waiting = None;
        } else if !s.busy {
            files.waiting = None;
        }
    }
    let active = |view: &&foldvia_core::application::SessionView| view.files && !view.incoming;
    let selected = session(ui.get_selected_session().as_str());
    let matching = s
        .sessions
        .iter()
        .filter(active)
        .find(|view| Some(view.session) == selected);
    let selected_view = matching.or_else(|| {
        s.sessions
            .iter()
            .filter(active)
            .find(|view| Some(view.connection) == files.selected_connection)
    });
    let selected = selected_view.map(|view| view.session);
    if let Some(view) = selected_view {
        files.selected_connection = Some(view.connection);
    }
    let selected_text = selected.map_or_else(String::new, |id| hex::encode(id.0));
    if ui.get_selected_session() != selected_text.as_str() {
        ui.set_selected_session(selected_text.into());
    }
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
                // Core's snapshot already includes all pages read so far.
                let rows = entries
                    .iter()
                    .map(|e| EntryItem {
                        name: e.name.clone().into(),
                        directory: e.directory,
                        size: if e.directory {
                            SharedString::default()
                        } else {
                            human_bytes(e.bytes).into()
                        },
                    })
                    .collect::<Vec<_>>();
                // The selected name may be gone after a delete or rename.
                let current = ui.get_remote_file();
                if !current.is_empty() && !rows.iter().any(|e| e.name == current) {
                    ui.set_remote_file("".into());
                }
                ui.set_remote_path(path.clone().into());
                ui.set_entries(ModelRc::new(VecModel::from(rows)));
                ui.set_has_next(cursor.is_some());
            }
            FileReply::Desktop { path } => ui.set_remote_path(path.clone().into()),
            _ => {}
        }
    }
}
#[cfg(windows)]
fn fit_main_window(ui: &MainWindow) {
    let Some(hwnd) = window_handle(ui) else {
        return;
    };
    if let Err(error) = foldvia_platform::window::install_custom_frame(hwnd) {
        eprintln!("Foldvia custom frame failed: {error}");
    }
    if let Err(error) = foldvia_platform::window::fit_to_work_area(hwnd) {
        eprintln!("Foldvia window placement failed: {error}");
    }
    ui.window().request_redraw();
}

/// 等 winit 在事件循环里真正创建窗口后，再替换框架并移入工作区。
#[cfg(windows)]
#[derive(Clone, Copy)]
enum InitialVisibility {
    Visible,
    Tray,
    Minimized,
}
#[cfg(windows)]
fn show_when_ready(ui: slint::Weak<MainWindow>, visibility: InitialVisibility) {
    show_when_ready_after(ui, 0, visibility);
}

#[cfg(windows)]
fn show_when_ready_after(ui: slint::Weak<MainWindow>, attempt: u32, visibility: InitialVisibility) {
    if let Some(window) = ui.upgrade()
        && window_handle(&window).is_some()
    {
        fit_main_window(&window);
        if window.get_pending().row_count() > 0
            || window.get_has_clipboard_notice()
            || window.get_update_install_open()
        {
            return;
        }
        match visibility {
            InitialVisibility::Visible => {}
            InitialVisibility::Tray => {
                let _ = window.hide();
            }
            InitialVisibility::Minimized => {
                if let Some(hwnd) = window_handle(&window) {
                    let _ = foldvia_platform::window::minimize(hwnd);
                }
            }
        }
        return;
    }
    if attempt < 400 {
        slint::Timer::single_shot(Duration::from_millis(5), move || {
            show_when_ready_after(ui, attempt + 1, visibility);
        });
    }
}

#[cfg(windows)]
fn window_handle(ui: &MainWindow) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = ui.window().window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(raw) => Some(raw.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn window_handle(_: &MainWindow) -> Option<isize> {
    None
}

#[cfg(not(windows))]
fn fit_main_window(_: &MainWindow) {}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    foldvia_platform::detach_console();
    let mut args = std::env::args().skip(1);
    let mut background = false;
    let mut directory = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                foldvia_platform::attach_parent_console();
                println!(
                    "Foldvia 折距 {}（线协议 {}）",
                    APP_VERSION,
                    foldvia_protocol::VERSION
                );
                return Ok(());
            }
            "--help" | "-h" => {
                foldvia_platform::attach_parent_console();
                println!(
                    "Foldvia 折距 {}\n\n用法: foldvia-client [--data-dir <绝对路径>] [--background] [--inspect-platform] [--version]",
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
            "--background" => background = true,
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
    // Held until the process exits so the update installer can wait for us.
    let _instance_mutex = match shell::hold_instance_mutex() {
        Ok(mutex) => Some(mutex),
        Err(error) => {
            eprintln!("Foldvia instance mutex unavailable: {error}");
            None
        }
    };
    let update_message = match update::reconcile_pending(&directory, APP_VERSION) {
        PendingOutcome::Updated { version } => Some(format!("已更新到 Foldvia {version}。")),
        PendingOutcome::Failed { version } => Some(format!(
            "上次更新到 {version} 未完成或已取消，安装包已保留，可重新检查更新后重试。"
        )),
        PendingOutcome::None => None,
    };
    let path = directory.join("settings.json");
    let settings = match load_settings::<Settings>(&path)
        .map_err(|error| error.to_string())
        .and_then(|stored| {
            let settings = stored.unwrap_or_default();
            settings.validate().map_err(|error| error.to_string())?;
            Ok(settings)
        }) {
        Ok(settings) => settings,
        Err(error) => {
            let Some(settings) = recover_settings(&path, error)? else {
                return Ok(());
            };
            settings
        }
    };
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
    let catalog = capture_choices();
    let displays = Rc::new(RefCell::new(
        catalog
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| display_choices(&[])),
    ));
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
            match (capture_choices(), selected) {
                (Ok(mut choices), Some(selected)) => {
                    show_displays(&ui, &mut choices, selected);
                    *displays.borrow_mut() = choices;
                }
                (Err(e), _) => ui.set_status_text(format!("共享画面列表刷新失败：{e}").into()),
                _ => ui.set_status_text("共享画面选择已失效，请重新打开设置。".into()),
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
    local_browser(&ui, &runtime);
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
            Ok(m) => format!("已识别 {} 个共享画面选项", m.len()),
            Err(e) => format!("共享画面枚举：{e}"),
        }
        .into(),
    );
    ui.set_version_text(format!("Foldvia 折距 · 版本 {APP_VERSION}").into());
    ui.set_protocol_text(format!("线协议 v{}", foldvia_protocol::VERSION).into());
    let latest = Rc::new(RefCell::new(views.borrow_and_update().clone()));
    let latest_update = Rc::new(RefCell::new(update_views.borrow().clone()));
    let files = Rc::new(RefCell::new(FileView::default()));
    let pending_save = Rc::new(RefCell::new(None::<SavePending>));
    let save_ok_until = Rc::new(RefCell::new(None::<Instant>));
    let message = Rc::new(RefCell::new(None::<(String, Instant)>));
    let last_status = Rc::new(RefCell::new(String::new()));
    let updating = Arc::new(AtomicBool::new(false));
    let update_prompted = Rc::new(RefCell::new(None::<String>));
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
    if let Some(text) = update_message {
        push_message(&ui, &text, &message, &last_status);
    }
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
        let update_prompted = update_prompted.clone();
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
                            sync_settings(
                                &ui,
                                &snapshot,
                                Some(&snapshot.settings),
                                &mut displays.borrow_mut(),
                            );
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
                    if latest_update.borrow().phase == Phase::Downloaded
                        && let Some(ui) = weak.upgrade()
                    {
                        let mut prompted = update_prompted.borrow_mut();
                        sync_update_prompt(
                            &ui,
                            &latest_update.borrow(),
                            &latest.borrow(),
                            &mut prompted,
                        );
                    }
                }
                if update_views.has_changed().unwrap_or(false) {
                    let next = update_views.borrow_and_update().clone();
                    if let Some(ui) = weak.upgrade() {
                        render_update(&ui, &next, latest.borrow().settings.check_updates_on_start);
                        let mut prompted = update_prompted.borrow_mut();
                        sync_update_prompt(&ui, &next, &latest.borrow(), &mut prompted);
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
        let w = ui.as_weak();
        ui.on_lan_login_hint(move || {
            if let Some(ui) = w.upgrade() {
                let text = "当前为局域网模式，请切换至服务器模式登录。";
                ui.set_status_text(text.into());
                ui.set_message_text(text.into());
            }
        });
    }
    #[cfg(windows)]
    {
        let w = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = w.upgrade()
                && let Some(hwnd) = window_handle(&ui)
            {
                let _ = foldvia_platform::window::minimize(hwnd);
            }
        });
        let w = ui.as_weak();
        ui.on_toggle_maximize(move || {
            if let Some(ui) = w.upgrade()
                && let Some(hwnd) = window_handle(&ui)
            {
                let _ = foldvia_platform::window::toggle_maximize(hwnd);
                if let Ok(maximized) = foldvia_platform::window::is_maximized(hwnd) {
                    ui.set_maximized(maximized);
                }
            }
        });
        // 标题按钮由客户区绘制；这里同步窗口真实的缩放状态，覆盖双击、
        // 窗口吸附和系统菜单等原生路径触发的最大化/还原。
        let restore_state = Rc::new(slint::Timer::default());
        {
            let w = ui.as_weak();
            let timer = restore_state.clone();
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(200),
                move || {
                    if let Some(ui) = w.upgrade()
                        && let Some(hwnd) = window_handle(&ui)
                    {
                        let maximized =
                            foldvia_platform::window::is_maximized(hwnd).unwrap_or(false);
                        if ui.get_maximized() != maximized {
                            ui.set_maximized(maximized);
                        }
                    }
                },
            );
        }
        let w = ui.as_weak();
        ui.on_close_window(move || {
            let _keep_timer_alive = &restore_state;
            if let Some(ui) = w.upgrade()
                && let Some(hwnd) = window_handle(&ui)
            {
                let _ = foldvia_platform::window::close(hwnd);
            }
        });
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
        ui.on_connect_code(move |number, pin| {
            let Some(ui) = w.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let pair = foldvia_protocol::pairing::PairCode::parse(&number)
                .or_else(|| foldvia_protocol::pairing::PairCode::new(&number, &pin));
            let Some(pair) = pair else {
                ui.set_connect_pending(false);
                ui.set_status_text("请输入有效控制码和验证码，或粘贴完整连接口令。".into());
                return;
            };
            let connection = foldvia_core::application::ConnectionId::new();
            match c.send(Command::ConnectFileCode {
                number: pair.number,
                pin: pair.pin,
                connection,
            }) {
                Ok(()) => files.borrow_mut().waiting = Some(connection),
                Err(err) => {
                    ui.set_connect_pending(false);
                    ui.set_status_text(err.to_string().into());
                }
            }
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
        ui.on_decide(move |id, allow, control, files, clipboard, audio| {
            if let Some(session) = session(&id) {
                let command = if allow {
                    Command::DecidePermissions {
                        session,
                        permissions: foldvia_protocol::Permissions {
                            control,
                            files,
                            clipboard,
                            audio,
                        },
                    }
                } else {
                    Command::Decide {
                        session,
                        allow: false,
                    }
                };
                send(&w, &c, command);
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_request_audio(move |id| {
            if let Some(session) = session(&id) {
                send(&w, &c, Command::RequestAudio(session));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_cancel_audio_request(move |id| {
            if let Some(session) = session(&id) {
                send(&w, &c, Command::CancelAudioRequest(session));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_revoke_audio(move |id| {
            if let Some(session) = session(&id) {
                send(&w, &c, Command::RevokeAudio(session));
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_mute_audio(move |id, muted| {
            if let Some(session) = session(&id) {
                send(&w, &c, Command::SetAudioMuted { session, muted });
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
                "allow-audio" => next.allow_audio = value,
                "reduce-motion" => next.reduce_motion = value,
                "close-to-tray" => next.close_to_tray = value,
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
            display.apply(&mut next);
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        let insecure = Rc::new(RefCell::new(None::<Settings>));
        let pending_insecure = insecure.clone();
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
                Ok(endpoint) if !lan && !endpoint.permits_service_requests() => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_message_text(
                            "远程服务器必须使用 HTTPS。请更新服务器地址后重试。".into(),
                        );
                    }
                }
                Ok(endpoint) => {
                    next.selected = endpoint;
                    next.lan_only = lan;
                    if !lan && next.selected.insecure() {
                        *pending_insecure.borrow_mut() = Some(next);
                        if let Some(ui) = w.upgrade() {
                            ui.set_insecure_address(address.clone());
                            ui.set_insecure_open(true);
                        }
                    } else {
                        commit_connection(&w, &c, &pending, next);
                    }
                }
                Err(e) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_status_text(e.to_string().into());
                        ui.set_message_text(e.to_string().into());
                    }
                }
            }
        });
        let c = controller.clone();
        let w = ui.as_weak();
        let pending = pending_save.clone();
        let cancel_insecure = insecure.clone();
        ui.on_confirm_insecure(move || {
            let Some(next) = insecure.borrow_mut().take() else {
                return;
            };
            commit_connection(&w, &c, &pending, next);
        });
        let w = ui.as_weak();
        ui.on_cancel_insecure(move || {
            cancel_insecure.borrow_mut().take();
            if let Some(ui) = w.upgrade() {
                ui.set_insecure_open(false);
            }
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        let latest = latest.clone();
        let pending = pending_save.clone();
        ui.on_apply_quality(move |width, height, fps, mbps| {
            let request = match video_request(
                width.trim().parse().unwrap_or(0),
                height.trim().parse().unwrap_or(0),
                fps.trim().parse().unwrap_or(0),
                mbps.as_str(),
            ) {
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
            next.video_preset = foldvia_core::VideoPreset::Custom;
            save_tracked(&w, &c, &pending, next);
        });
    }
    {
        let c = controller.clone();
        let w = ui.as_weak();
        ui.on_set_video_preset(move |index| {
            let preset = match index {
                0 => foldvia_core::VideoPreset::Smooth,
                1 => foldvia_core::VideoPreset::Balanced,
                2 => foldvia_core::VideoPreset::Clear,
                _ => foldvia_core::VideoPreset::Custom,
            };
            send(&w, &c, Command::SetVideoPreset(preset));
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
        let w = ui.as_weak();
        let latest_update = latest_update.clone();
        let root = directory.clone();
        let updating = updating.clone();
        ui.on_install_update(move || {
            let Some(ui) = w.upgrade() else {
                return;
            };
            if ui.get_update_install_busy() {
                return;
            }
            let (setup, version, sha256, phase) = {
                let view = latest_update.borrow();
                (
                    view.downloaded.clone(),
                    view.release
                        .as_ref()
                        .map(|release| release.version.clone())
                        .unwrap_or_default(),
                    view.sha256.clone(),
                    view.phase,
                )
            };
            if phase != Phase::Downloaded {
                ui.set_update_install_status("更新包尚未就绪，请先下载并完成校验。".into());
                return;
            }
            let Some(setup) = setup.filter(|path| path.is_file()) else {
                ui.set_update_install_status("更新包不存在，请重新检查更新。".into());
                return;
            };
            let Some(sha256) = sha256.filter(|value| !value.trim().is_empty()) else {
                ui.set_update_install_status("缺少更新包校验摘要，请重新检查更新。".into());
                return;
            };
            if version.is_empty() {
                ui.set_update_install_status("更新版本信息缺失，请重新检查更新。".into());
                return;
            }
            ui.set_update_install_busy(true);
            ui.set_update_install_status("正在等待 Windows 管理员授权…".into());
            let weak = ui.as_weak();
            let root = root.clone();
            let updating = updating.clone();
            std::thread::spawn(move || {
                let outcome = update_install::run(&InstallRequest {
                    root,
                    version,
                    current: APP_VERSION.to_string(),
                    setup,
                    sha256,
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    match outcome {
                        InstallOutcome::Approved => {
                            updating.store(true, Ordering::Relaxed);
                            ui.set_update_install_status("正在退出并安装更新…".into());
                            let _ = slint::quit_event_loop();
                        }
                        InstallOutcome::Cancelled => {
                            ui.set_update_install_busy(false);
                            ui.set_update_install_status(
                                "已取消管理员授权，客户端保持运行，更新包已保留。".into(),
                            );
                        }
                        InstallOutcome::Failed(message) => {
                            ui.set_update_install_busy(false);
                            ui.set_update_install_status(message.into());
                        }
                    }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        ui.on_dismiss_update(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_update_install_open(false);
            }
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
        ui.on_remote_child({
            let w = ui.as_weak();
            move |path, name| match foldvia_core::files::remote_child(&path, &name) {
                Ok(path) => path.into(),
                Err(error) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_status_text(error.to_string().into());
                    }
                    SharedString::default()
                }
            }
        });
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
    #[cfg(windows)]
    {
        // 先在屏幕外创建窗口，等句柄就绪后换上自定义框架并居中，再移入工作区。
        // 这样启动时不会闪现带原生标题栏、位于默认位置的首帧。
        ui.window()
            .set_position(slint::PhysicalPosition::new(-32000, -32000));
    }
    ui.show()?;
    ui.on_exit_application(|| {
        let _ = slint::quit_event_loop();
    });
    ui.set_background_supported(cfg!(windows));
    ui.set_startup_enabled(foldvia_platform::startup::enabled().unwrap_or(false));
    {
        let weak = ui.as_weak();
        ui.on_toggle_startup(move |enabled| {
            if let Err(error) = foldvia_platform::startup::set_enabled(enabled)
                && let Some(ui) = weak.upgrade()
            {
                ui.set_startup_enabled(foldvia_platform::startup::enabled().unwrap_or(false));
                ui.set_status_text(format!("无法更改启动设置：{error}").into());
            }
        });
    }
    #[cfg(not(windows))]
    ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    #[cfg(windows)]
    let tray_ready = Rc::new(std::cell::Cell::new(false));
    #[cfg(windows)]
    let tray = {
        use foldvia_platform::win32::tray::{Action, Tray};
        let weak = ui.as_weak();
        let ready = tray_ready.clone();
        let tray = Tray::open(move |action| {
            if let Some(ui) = weak.upgrade() {
                match action {
                    Action::Exit => {
                        let _ = slint::quit_event_loop();
                    }
                    Action::Open | Action::Unavailable => {
                        if matches!(action, Action::Unavailable) {
                            ready.set(false);
                            ui.set_status_text("托盘不可用，已恢复窗口。".into());
                        }
                        let _ = ui.show();
                        if let Some(hwnd) = window_handle(&ui) {
                            Tray::restore(hwnd);
                        }
                    }
                }
            }
        });
        tray_ready.set(tray.is_ok());
        if let Err(error) = &tray {
            eprintln!("Foldvia tray unavailable: {error}");
        }
        let weak = ui.as_weak();
        let ready = tray_ready.clone();
        let latest = latest.clone();
        ui.window().on_close_requested(move || {
            if ready.get() && latest.borrow().settings.close_to_tray {
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
            } else {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
        let visibility = if background && tray_ready.get() && settings.close_to_tray {
            InitialVisibility::Tray
        } else if background {
            InitialVisibility::Minimized
        } else {
            InitialVisibility::Visible
        };
        show_when_ready(ui.as_weak(), visibility);
        tray.ok()
    };
    #[cfg(not(windows))]
    let _ = background;
    let result = slint::run_event_loop_until_quit();
    #[cfg(windows)]
    drop(tray);
    timer.stop();
    drop(ui);
    let shutdown_budget = if updating.load(Ordering::Relaxed) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(3)
    };
    let _ = runtime.block_on(async {
        tokio::time::timeout(shutdown_budget, async {
            let _ = controller.shutdown().await;
            let _ = updater.shutdown().await;
        })
        .await
    });
    drop(controller);
    drop(updater);
    runtime.shutdown_timeout(if updating.load(Ordering::Relaxed) {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(2)
    });
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_choice_survives_unrelated_preferences_and_display_selection_clears_it() {
        let mut settings = Settings::default();
        CaptureChoice::Window(Default::default()).apply(&mut settings);
        settings.reduce_motion = true;
        assert!(matches!(
            CaptureChoice::selected(&settings),
            CaptureChoice::Window(_)
        ));
        CaptureChoice::Display(Some("selected-display".into())).apply(&mut settings);
        assert!(settings.capture_window.is_none());
        assert_eq!(
            settings.capture_display.as_deref(),
            Some("selected-display")
        );
    }
    #[test]
    fn directory_page_keeps_entries_beyond_the_first_two_thousand() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..2001 {
            std::fs::File::create(directory.path().join(format!("entry-{index:04}"))).unwrap();
        }
        let first = foldvia_platform::filesystem::list_page(directory.path(), None).unwrap();
        assert_eq!(first.entries.len(), 2000);
        assert_eq!(first.unreadable, 0);
        let cursor = first.next.unwrap();
        let last =
            foldvia_platform::filesystem::list_page(directory.path(), Some(&cursor)).unwrap();
        assert_eq!(last.entries.len(), 1);
        assert_eq!(last.entries[0].name, "entry-2000");
        assert!(last.next.is_none());
        assert!(
            foldvia_platform::filesystem::list_page(
                &directory.path().join("another"),
                Some(&cursor)
            )
            .is_err()
        );
    }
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
