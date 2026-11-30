//! Recovery is a one-use, high-entropy capability; databases contain only its digest.
use super::*;
use foldvia_protocol::signaling::{PasswordReset, RecoveryCode, RecoveryRequest, Secret};
use subtle::ConstantTimeEq;
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/remotelink/v4/account/recovery", post(generate))
        .route("/remotelink/v4/account/reset", post(reset))
}
impl Store {
    fn generate_recovery(
        &self,
        token: &str,
        verified: VerifiedPassword,
        now: u64,
    ) -> Result<Secret, ApiError> {
        let digest = token_digest(token)?;
        let code = Secret::random();
        let mut db = self.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let account: i64 = tx
            .query_row(
                "SELECT l.account FROM logins l JOIN accounts a ON a.id=l.account WHERE l.digest=?1 AND l.expires>?2 AND a.id=?3 AND a.password_revision=?4",
                params![digest.as_slice(), now as i64,verified.account,verified.revision],
                |r| r.get(0),
            )
            .optional()
            .map_err(internal)?
            .ok_or(ApiError::Unauthorized)?;
        tx.execute("INSERT INTO recovery(account,digest) VALUES(?1,?2) ON CONFLICT(account) DO UPDATE SET digest=excluded.digest",params![account,code.digest().as_slice()]).map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(code)
    }
    fn reset_password(&self, name: &str, code: &Secret, password: &str) -> Result<(), ApiError> {
        let record:Option<(i64,Vec<u8>)>=self.db.lock().map_err(|_|ApiError::Internal)?.query_row("SELECT a.id,r.digest FROM accounts a JOIN recovery r ON r.account=a.id WHERE a.name=?1",[name],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(internal)?;
        let Some((account, stored)) = record else {
            return Err(ApiError::Unauthorized);
        };
        let digest = code.digest();
        if !bool::from(stored.as_slice().ct_eq(&digest)) {
            return Err(ApiError::Unauthorized);
        }
        let hash = hash_password(password)?;
        let mut db = self.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let removed = tx
            .execute(
                "DELETE FROM recovery WHERE account=?1 AND digest=?2",
                params![account, digest.as_slice()],
            )
            .map_err(internal)?;
        if removed != 1 {
            return Err(ApiError::Unauthorized);
        }
        tx.execute(
            "UPDATE accounts SET password=?1,password_revision=password_revision+1 WHERE id=?2",
            params![hash, account],
        )
        .map_err(internal)?;
        tx.execute("DELETE FROM logins WHERE account=?1", [account])
            .map_err(internal)?;
        tx.commit().map_err(internal)
    }
}
async fn generate(
    State(state): State<AppState>,
    Json(request): Json<RecoveryRequest>,
) -> Result<Json<RecoveryCode>, ApiError> {
    let password = Zeroizing::new(request.password);
    let store = state.store.clone();
    let token = request.token;
    let name = tokio::task::spawn_blocking({
        let store = store.clone();
        let token = token.clone();
        move || {
            let account = store
                .authenticate(&token, unix_time())
                .map_err(internal)?
                .ok_or(ApiError::Unauthorized)?;
            store.account_name(account)
        }
    })
    .await
    .map_err(internal)??;
    let name = password_identity(&name, &password)?;
    let permit = state.password_work(&name)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let verified = store.login(&name, &password)?;
        let code = store.generate_recovery(&token, verified, unix_time())?;
        state.password_succeeded(&name)?;
        Ok(Json(RecoveryCode { code }))
    })
    .await
    .map_err(internal)?
}
async fn reset(
    State(state): State<AppState>,
    Json(request): Json<PasswordReset>,
) -> Result<StatusCode, ApiError> {
    let password = Zeroizing::new(request.password);
    let name = password_identity(&request.name, &password)?;
    let permit = state.password_work(&name)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        state
            .store
            .reset_password(&name, &request.code, &password)?;
        state.password_succeeded(&name)?;
        Ok::<_, ApiError>(())
    })
    .await
    .map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_one_accounts_migrate_without_replacing_credentials_or_identity() {
        let db = Connection::open_in_memory().unwrap();
        let key = SigningKey::generate(&mut rand::rngs::OsRng);
        db.execute_batch(
            "CREATE TABLE identity(id INTEGER PRIMARY KEY CHECK(id=1),secret BLOB NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO identity(id,secret) VALUES(1,?1)",
            [key.as_bytes().as_slice()],
        )
        .unwrap();
        db.execute_batch("CREATE TABLE accounts(id INTEGER PRIMARY KEY,name TEXT UNIQUE NOT NULL,password TEXT NOT NULL);PRAGMA user_version=1;").unwrap();
        db.execute(
            "INSERT INTO accounts(id,name,password) VALUES(1,'migrated',?1)",
            [hash_password("persisted-old-password").unwrap()],
        )
        .unwrap();
        let store = Store::from_connection(db).unwrap();
        assert_eq!(store.server_id(), ServerId::of_key(&key.verifying_key()));
        let verified = store.login("migrated", "persisted-old-password").unwrap();
        assert_eq!(verified.account, 1);
        assert_eq!(verified.revision, 0);
        assert_eq!(
            store
                .db
                .lock()
                .unwrap()
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
    #[test]
    fn password_verified_before_reset_cannot_issue_a_later_login() {
        let store = Store::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let account = store
            .create("revision-user", "before-reset-password")
            .unwrap();
        let login = store
            .issue_login(account, "revision-user".into(), 10)
            .unwrap();
        let verified_before = store
            .login("revision-user", "before-reset-password")
            .unwrap();
        let code = store
            .generate_recovery(&login.token, verified_before, 10)
            .unwrap();
        store
            .reset_password("revision-user", &code, "after-reset-password")
            .unwrap();
        assert!(
            store
                .issue_login(verified_before, "revision-user".into(), 11)
                .is_err()
        );
        assert!(store.authenticate(&login.token, 11).unwrap().is_none());
        assert!(
            store
                .reset_password("revision-user", &code, "another-reset-password")
                .is_err()
        );
        assert!(
            store
                .login("revision-user", "before-reset-password")
                .is_err()
        );
        assert!(store.login("revision-user", "after-reset-password").is_ok());
    }
}
