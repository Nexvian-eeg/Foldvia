use super::*;
use rusqlite::{OptionalExtension, params};
impl Store {
    pub(super) fn login_active(
        &self,
        digest: &[u8; 32],
        account: i64,
        now: u64,
    ) -> Result<bool, ApiError> {
        self.db
            .lock()
            .map_err(|_| ApiError::Internal)?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM logins WHERE digest=?1 AND account=?2 AND expires>?3)",
                params![digest.as_slice(), account, now as i64],
                |r| r.get(0),
            )
            .map_err(internal)
    }
    pub(super) fn binding_owned(&self, device: DeviceId, account: i64) -> Result<bool, ApiError> {
        self.db
            .lock()
            .map_err(|_| ApiError::Internal)?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM devices WHERE device=?1 AND account=?2)",
                params![device.0.as_slice(), account],
                |r| r.get(0),
            )
            .map_err(internal)
    }
    pub(super) fn login_owns_device(
        &self,
        token: &str,
        device: DeviceId,
        account: i64,
    ) -> Result<bool, ApiError> {
        self.db.lock().map_err(|_|ApiError::Internal)?.query_row("SELECT EXISTS(SELECT 1 FROM login_devices l JOIN devices d ON d.device=l.device WHERE l.digest=?1 AND d.device=?2 AND d.account=?3)",params![token_digest(token)?.as_slice(),device.0.as_slice(),account],|r|r.get(0)).map_err(internal)
    }
    pub(super) fn bind(
        &self,
        token: &str,
        device: &DeviceDescriptor,
        now: u64,
    ) -> Result<(), ApiError> {
        let account = self
            .authenticate(token, now)
            .map_err(internal)?
            .ok_or(ApiError::Unauthorized)?;
        let mut db = self.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let existing: Option<(Vec<u8>, i64)> = tx
            .query_row(
                "SELECT signing,account FROM devices WHERE device=?1",
                [device.identity.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(internal)?;
        if let Some((key, owner)) = existing {
            if key != device.signing_key || owner != account {
                return Err(ApiError::Unauthorized);
            }
        } else {
            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM devices WHERE account=?1",
                    [account],
                    |r| r.get(0),
                )
                .map_err(internal)?;
            if count >= self.limits.devices_per_account as i64 {
                return Err(ApiError::Busy);
            }
            tx.execute(
                "INSERT INTO devices(device,signing,account,name) VALUES(?1,?2,?3,?4)",
                params![
                    device.identity.0.as_slice(),
                    device.signing_key.as_slice(),
                    account,
                    device.name
                ],
            )
            .map_err(|_| ApiError::Conflict)?;
        }
        let digest = token_digest(token)?;
        let bound: Option<Vec<u8>> = tx
            .query_row(
                "SELECT device FROM login_devices WHERE digest=?1",
                [digest.as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(internal)?;
        if bound.is_some_and(|id| id != device.identity.0) {
            return Err(ApiError::Unauthorized);
        }
        tx.execute(
            "INSERT OR IGNORE INTO login_devices(digest,device) VALUES(?1,?2)",
            params![digest.as_slice(), device.identity.0.as_slice()],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)
    }
}
