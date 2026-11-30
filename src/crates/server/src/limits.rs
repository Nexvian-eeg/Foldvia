//! Independent resource limits; login sessions are never a server-wide user cap.
#[derive(Clone, Debug)]
pub struct ServerLimits {
    pub accounts: u32,
    pub online_devices: usize,
    pub remote_sessions: usize,
    pub pending_challenges: usize,
    pub devices_per_account: u32,
    pub logins_per_account: u32,
    pub password_workers: usize,
}
impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            accounts: 100_000,
            online_devices: 8192,
            remote_sessions: 4096,
            pending_challenges: 16384,
            devices_per_account: 64,
            logins_per_account: 64,
            password_workers: 8,
        }
    }
}
impl ServerLimits {
    pub fn from_env() -> Result<Self, String> {
        let mut limits = Self::default();
        fn read(name: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
            let legacy = name.replace("FOLDVIA_", "REMOTELINK_");
            let value = match std::env::var(name).or_else(|error| {
                if matches!(error, std::env::VarError::NotPresent) {
                    std::env::var(&legacy)
                } else {
                    Err(error)
                }
            }) {
                Ok(v) => v
                    .parse()
                    .map_err(|_| format!("{name} must be an integer"))?,
                Err(std::env::VarError::NotPresent) => default,
                Err(_) => return Err(format!("invalid {name}")),
            };
            if !(min..=max).contains(&value) {
                return Err(format!("{name} must be between {min} and {max}"));
            }
            Ok(value)
        }
        limits.accounts = read(
            "FOLDVIA_MAX_ACCOUNTS",
            limits.accounts as u64,
            2000,
            10_000_000,
        )? as u32;
        limits.online_devices = read(
            "FOLDVIA_MAX_ONLINE_DEVICES",
            limits.online_devices as u64,
            2000,
            1_000_000,
        )? as usize;
        limits.remote_sessions = read(
            "FOLDVIA_MAX_REMOTE_SESSIONS",
            limits.remote_sessions as u64,
            1,
            1_000_000,
        )? as usize;
        limits.pending_challenges = read(
            "FOLDVIA_MAX_PENDING_CHALLENGES",
            limits.pending_challenges as u64,
            2000,
            1_000_000,
        )? as usize;
        limits.devices_per_account = read(
            "FOLDVIA_DEVICES_PER_ACCOUNT",
            limits.devices_per_account as u64,
            1,
            10000,
        )? as u32;
        limits.logins_per_account = read(
            "FOLDVIA_LOGINS_PER_ACCOUNT",
            limits.logins_per_account as u64,
            1,
            10000,
        )? as u32;
        limits.password_workers = read(
            "FOLDVIA_PASSWORD_WORKERS",
            limits.password_workers as u64,
            1,
            64,
        )? as usize;
        Ok(limits)
    }
}
