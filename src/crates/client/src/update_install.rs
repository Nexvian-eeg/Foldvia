//! Coordinates a single silent upgrade through the official Inno Setup package.
//!
//! The client launches Setup with normal user rights and lets Setup raise its
//! own UAC prompt. Setup signals approval by creating a flag file next to the
//! package, and the client then exits so its executable can be replaced.
use foldvia_core::update::{self, PendingUpdate};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Child,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const UAC_FLAG: &str = "uac-ready.flag";
pub const INSTALL_LOG: &str = "install.log";

/// A per-attempt token written by Setup together with the readiness flag, so a
/// stale or pre-created flag cannot be mistaken for an approved UAC prompt.
fn acknowledgement() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("{:x}{nanos:x}", std::process::id())
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    /// UAC was approved and Setup is running. The caller must exit normally.
    Approved,
    /// The user dismissed UAC or Setup never started; the package is kept.
    Cancelled,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct InstallRequest {
    pub root: PathBuf,
    pub version: String,
    pub current: String,
    pub setup: PathBuf,
    pub sha256: String,
}

pub fn run(request: &InstallRequest) -> InstallOutcome {
    if !update::is_newer_version(&request.version, &request.current) {
        return InstallOutcome::Failed("目标版本不高于当前版本，已拒绝安装。".into());
    }
    if request.sha256.trim().is_empty() {
        return InstallOutcome::Failed("缺少更新包校验摘要，已拒绝安装。".into());
    }
    let Some(directory) = request.setup.parent() else {
        return InstallOutcome::Failed("更新包路径无效。".into());
    };
    // Prevent replacement between verification and process creation.
    let lock = match foldvia_platform::shell::lock_package(&request.setup) {
        Ok(lock) => lock,
        Err(error) => {
            return InstallOutcome::Failed(format!("无法锁定更新包：{error}"));
        }
    };
    if let Err(error) = update::verify_sha256(&request.setup, &request.sha256) {
        return InstallOutcome::Failed(format!("更新包校验失败：{error}"));
    }
    let flag = directory.join(UAC_FLAG);
    let log = directory.join(INSTALL_LOG);
    let ack = acknowledgement();
    let _ = fs::remove_file(&flag);
    let _ = fs::remove_file(&log);
    let pending = PendingUpdate {
        version: request.version.clone(),
        setup: request.setup.clone(),
        log: log.clone(),
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0),
    };
    if let Err(error) = update::write_pending(&request.root, &pending) {
        return InstallOutcome::Failed(format!("无法记录更新状态：{error}"));
    }
    let mut child =
        match foldvia_platform::shell::launch_installer(&request.setup, &flag, &log, &ack) {
            Ok(child) => child,
            Err(error) => {
                update::clear_pending(&request.root);
                return InstallOutcome::Failed(format!("无法启动安装程序：{error}"));
            }
        };
    // Setup has the image open; this guard is no longer needed.
    drop(lock);
    let outcome = wait_for_approval(
        &flag,
        &ack,
        &mut child,
        Duration::from_secs(10),
        Duration::from_secs(600),
    );
    if outcome == InstallOutcome::Cancelled {
        update::clear_pending(&request.root);
        let _ = fs::remove_file(&flag);
    }
    // A timeout keeps pending.json: Setup may still finish after the UI gave up.
    outcome
}

/// Waits until Setup reports that elevation succeeded. A quick Setup exit
/// without the flag means the UAC prompt was cancelled or elevation failed.
fn wait_for_approval(
    flag: &Path,
    acknowledgement: &str,
    child: &mut Child,
    exit_grace: Duration,
    timeout: Duration,
) -> InstallOutcome {
    let started = Instant::now();
    let mut exited_at = None;
    loop {
        if fs::read(flag)
            .ok()
            .and_then(|data| String::from_utf8(data).ok())
            .is_some_and(|data| data.trim() == acknowledgement)
        {
            return InstallOutcome::Approved;
        }
        if let Ok(Some(_)) = child.try_wait() {
            let exited = *exited_at.get_or_insert_with(Instant::now);
            if exited.elapsed() >= exit_grace {
                return InstallOutcome::Cancelled;
            }
        }
        if started.elapsed() >= timeout {
            return InstallOutcome::Failed("等待管理员授权超时，更新包已保留。".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn sleeper() -> Child {
        Command::new("cmd")
            .args(["/C", "ping -n 3 127.0.0.1 > nul"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper")
    }

    #[test]
    fn approval_flag_wins_after_the_launcher_exits() {
        let directory = tempfile::tempdir().unwrap();
        let flag = directory.path().join(UAC_FLAG);
        let path = flag.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            fs::write(&path, b"attempt-1").unwrap();
        });
        let mut child = sleeper();
        let outcome = wait_for_approval(
            &flag,
            "attempt-1",
            &mut child,
            Duration::from_secs(3),
            Duration::from_secs(10),
        );
        writer.join().unwrap();
        let _ = child.kill();
        assert_eq!(outcome, InstallOutcome::Approved);
    }

    #[test]
    fn stale_flag_is_not_treated_as_approval() {
        let directory = tempfile::tempdir().unwrap();
        let flag = directory.path().join(UAC_FLAG);
        fs::write(&flag, b"stale").unwrap();
        let mut child = Command::new("cmd")
            .args(["/C", "exit 1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn exit");
        let outcome = wait_for_approval(
            &flag,
            "current",
            &mut child,
            Duration::from_millis(200),
            Duration::from_secs(10),
        );
        assert_eq!(outcome, InstallOutcome::Cancelled);
    }

    #[cfg(windows)]
    #[test]
    fn locked_package_rejects_writes_but_can_still_be_launched() {
        let directory = tempfile::tempdir().unwrap();
        let package = directory.path().join("setup.exe");
        fs::copy(std::env::var_os("COMSPEC").expect("COMSPEC"), &package).unwrap();
        let lock = foldvia_platform::shell::lock_package(&package).unwrap();
        assert!(fs::read(&package).is_ok());
        assert!(fs::OpenOptions::new().write(true).open(&package).is_err());
        let status = std::process::Command::new(&package)
            .args(["/C", "exit 0"])
            .status()
            .unwrap();
        assert!(status.success());
        drop(lock);
        assert!(fs::OpenOptions::new().write(true).open(&package).is_ok());
    }

    #[test]
    fn refuses_downgrade_before_touching_the_package() {
        let directory = tempfile::tempdir().unwrap();
        let setup = directory.path().join("Foldvia-Setup-0.1.0-x64.exe");
        fs::write(&setup, b"MZ").unwrap();
        let request = InstallRequest {
            root: directory.path().to_path_buf(),
            version: "0.1.0".into(),
            current: "0.1.0".into(),
            setup,
            sha256: "0".repeat(64),
        };
        assert!(matches!(run(&request), InstallOutcome::Failed(_)));
        assert!(!directory.path().join("updates/pending.json").exists());
    }

    #[test]
    fn exit_without_the_flag_is_treated_as_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let flag = directory.path().join(UAC_FLAG);
        let mut child = Command::new("cmd")
            .args(["/C", "exit 1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn exit");
        let outcome = wait_for_approval(
            &flag,
            "attempt-1",
            &mut child,
            Duration::from_millis(200),
            Duration::from_secs(10),
        );
        assert_eq!(outcome, InstallOutcome::Cancelled);
    }
}
