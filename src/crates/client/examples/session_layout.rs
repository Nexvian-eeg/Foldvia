//! Native widget layout fixture only. No service, session, filesystem or
//! clipboard implementation is substituted into the production application.
use slint::{ComponentHandle, ModelRc, VecModel};
slint::include_modules!();
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ui = MainWindow::new()?;
    ui.set_page(2);
    ui.set_status_text("界面布局检查：仅使用测试标签，不连接服务、不读取文件或剪贴板。".into());
    ui.set_sessions(ModelRc::new(VecModel::from(
        (0..8)
            .map(|i| SessionItem {
                connection: i.to_string().into(),
                id: i.to_string().into(),
                title: format!("设备 {i} · {}", "很长的已验证设备名称".repeat(7)).into(),
                incoming: i == 3,
                audio: i != 1 && i % 2 == 0,
                audio_muted: i == 5,
                audio_requested: i == 6,
                desktop: i != 1 && i % 3 != 0,
                files: i != 1,
                media: if i == 1 {
                    "连接中断，正在重新请求授权…"
                } else {
                    "1920×1080 · 输入受阻原因和较长媒体状态应自动换行"
                }
                .into(),
                clipboard: i != 1,
                clipboard_sending: false,
                clipboard_id: "1".into(),
                clipboard_size: if i == 0 { "65536".into() } else { "".into() },
                transfer_id: "7".into(),
                transfer_direction: if i == 7 {
                    "下载".into()
                } else {
                    "上传".into()
                },
                transfer_name: "示例.bin".into(),
                transfer_state: if i == 0 {
                    "传输中".into()
                } else if i == 7 {
                    "正在提交".into()
                } else {
                    "".into()
                },
                transfer_bytes: if i == 0 {
                    "1.0 MB / 8.0 MB".into()
                } else if i == 7 {
                    "8.0 MB / 8.0 MB".into()
                } else {
                    "".into()
                },
                transfer_error: "".into(),
                transfer_speed: if i == 0 { "2.4 MB/s".into() } else { "".into() },
                transfer_active: i == 0 || i == 7,
                transfer_cancellable: i == 0,
                transfer_ratio: if i == 0 { 0.125 } else { 1.0 },
                transfer_indeterminate: i == 7,
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_has_file_sessions(true);
    ui.set_has_transfers(true);
    ui.set_local_caption("此电脑".into());
    ui.set_local_path("".into());
    ui.set_local_entries(ModelRc::new(VecModel::from(vec![
        LocalEntryItem {
            name: "C:\\".into(),
            path: "C:\\".into(),
            directory: true,
            size: "".into(),
        },
        LocalEntryItem {
            name: "示例文件.txt".into(),
            path: "C:\\示例文件.txt".into(),
            directory: false,
            size: "12.4 KB".into(),
        },
    ])));
    ui.set_selected_session("0".into());
    ui.set_remote_path("C:\\Users\\示例".into());
    ui.set_entries(ModelRc::new(VecModel::from(vec![
        EntryItem {
            name: "文档".into(),
            directory: true,
            size: "".into(),
        },
        EntryItem {
            name: "报告.pdf".into(),
            directory: false,
            size: "1.2 MB".into(),
        },
    ])));
    ui.set_has_clipboard_notice(true);
    ui.set_clipboard_banner_session("0".into());
    ui.set_clipboard_banner_id("1".into());
    ui.set_clipboard_banner_title("设备 0 · 很长的已验证设备名称".into());
    ui.set_clipboard_banner_size("65536".into());
    ui.set_pending(ModelRc::new(VecModel::from(vec![PendingItem {
        id: "00000000000000000000000000000009".into(),
        title: "测试用户 · 工位电脑".into(),
        permissions: "桌面控制（含键鼠）、文件访问、文本剪贴板（接收需确认）".into(),
        control: true,
        files: true,
        clipboard: true,
        audio: false,
    }])));
    ui.set_account_name("wushanglin".into());
    ui.set_devices(ModelRc::new(VecModel::from(vec![
        DeviceItem {
            id: "00000000000000000000000000000001".into(),
            name: "LEGION".into(),
            online: true,
            local: true,
        },
        DeviceItem {
            id: "00000000000000000000000000000002".into(),
            name: "DESKTOP-AKKDJA7".into(),
            online: false,
            local: false,
        },
        DeviceItem {
            id: "00000000000000000000000000000003".into(),
            name: "工位电脑".into(),
            online: true,
            local: false,
        },
    ])));
    ui.run()?;
    Ok(())
}
