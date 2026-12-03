use foldvia_core::Settings;
use foldvia_protocol::video::VideoRequest;
#[test]
fn saved_window_selection_requires_explicit_reselection_after_restart() {
    let settings = Settings {
        capture_window: Some(Default::default()),
        capture_display: Some("previous-display".into()),
        ..Default::default()
    };
    let saved = serde_json::to_vec(&settings).unwrap();
    let loaded: Settings = serde_json::from_slice(&saved).unwrap();
    loaded.validate().unwrap();
    assert!(loaded.capture_window.is_some());
    assert!(matches!(
        foldvia_core::video::Source::from(&loaded),
        foldvia_core::video::Source::WindowRequired
    ));
    let old: Settings = serde_json::from_str(r#"{"lan_only":false,"selected":"https://remote.networkcore.top","saved_servers":[],"block_incoming":false,"bound_without_confirmation":true}"#).unwrap();
    assert!(old.capture_window.is_none());
}
#[test]
fn old_preferences_have_safe_defaults_and_custom_preferences_roundtrip() {
    let old = r#"{"lan_only":false,"selected":"https://remote.networkcore.top","saved_servers":[],"block_incoming":false,"bound_without_confirmation":true}"#;
    let mut settings: Settings = serde_json::from_str(old).unwrap();
    assert_eq!(settings.video, VideoRequest::default());
    assert_eq!(settings.capture_display, None);
    assert_eq!(
        settings.update_source,
        foldvia_core::update::UpdateSource::Auto
    );
    assert!(settings.check_updates_on_start);
    assert!(!settings.reduce_motion);
    assert!(!settings.close_to_tray);
    settings.close_to_tray = true;
    let unknown = r#"{"lan_only":false,"selected":"https://remote.networkcore.top","saved_servers":[],"block_incoming":false,"bound_without_confirmation":true,"update_source":"future-provider"}"#;
    let unknown_settings: Settings = serde_json::from_str(unknown).unwrap();
    assert_eq!(
        unknown_settings.update_source,
        foldvia_core::update::UpdateSource::Auto
    );
    for bitrate in [500_000, 4_000_000, 30_000_000, 40_000_000, 80_000_000] {
        settings.video = VideoRequest {
            max_width: 1280,
            max_height: 720,
            fps: 30,
            bitrate,
        };
        settings.capture_display = Some(r"\\.\DISPLAY2".into());
        settings.validate().unwrap();
        let saved = serde_json::to_vec(&settings).unwrap();
        assert_eq!(
            serde_json::from_slice::<Settings>(&saved).unwrap(),
            settings
        );
    }
    settings.video.bitrate = 80_000_001;
    assert!(settings.validate().is_err());
    settings.video = VideoRequest::default();
    settings.video.fps = 0;
    assert!(settings.validate().is_err());
    settings.video = VideoRequest::default();
    settings.capture_display = Some("a\0b".into());
    assert!(settings.validate().is_err());
}
#[test]
fn picked_local_directories_cannot_be_replaced_by_peer_paths() {
    use foldvia_core::files::{download_path, upload_path};
    use std::path::Path;
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap()
        .join("selected-folder");
    let source = directory.join("中文.bin");
    assert_eq!(
        upload_path("/srv/drop/", &source).unwrap(),
        "/srv/drop/中文.bin"
    );
    assert_eq!(upload_path("/", &source).unwrap(), "/中文.bin");
    assert_eq!(
        download_path(&directory, r"C:\remote\report.txt").unwrap(),
        directory.join("report.txt")
    );
    assert_eq!(
        download_path(&directory, "/srv/report.txt").unwrap(),
        directory.join("report.txt")
    );
    for remote in [
        "/srv/..",
        "/srv/.",
        "/srv/file:secret",
        "/srv/name\\other.txt",
        "/srv/trailing.",
        "/srv/a\0b",
    ] {
        assert!(
            download_path(&directory, remote).is_err(),
            "accepted {remote:?}"
        );
    }
    assert!(download_path(Path::new("relative"), "/srv/report.txt").is_err());
    assert!(upload_path("", &source).is_err());
}
