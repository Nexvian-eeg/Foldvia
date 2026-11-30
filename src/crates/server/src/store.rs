//! Persistent identity and account transactions. Called on blocking workers.
use super::*;

const LOGIN_SECONDS: u64 = 30 * 24 * 3600;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("account store lock poisoned")]
    Lock,
    #[error("invalid persisted server identity")]
    Identity,
}
pub struct Store {
    pub(super) db: Mutex<Connection>,
    pub(super) key: SigningKey,
    dummy_hash: String,
    pub(super) limits: ServerLimits,
}
#[derive(Clone, Copy)]
pub(super) struct VerifiedPassword {
    pub(super) account: i64,
    pub(super) revision: i64,
}
impl Store {
    pub(super) fn account_name(&self, account: i64) -> Result<String, ApiError> {
        self.db
            .lock()
            .map_err(|_| ApiError::Internal)?
            .query_row("SELECT name FROM accounts WHERE id=?1", [account], |r| {
                r.get(0)
            })
            .map_err(internal)
    }
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::from_connection(Connection::open(path)?)
    }
    pub fn from_connection(db: Connection) -> Result<Self, StoreError> {
        Self::with_limits(db, ServerLimits::default())
    }
    pub fn with_limits(db: Connection, limits: ServerLimits) -> Result<Self, StoreError> {
        let version: u32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > 2 {
            return Err(StoreError::Identity);
        }
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS identity (id INTEGER PRIMARY KEY CHECK(id=1), secret BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS accounts (id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, password TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS logins (digest BLOB PRIMARY KEY, account INTEGER NOT NULL REFERENCES accounts(id), expires INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS logins_account ON logins(account);
            CREATE TABLE IF NOT EXISTS devices (device BLOB PRIMARY KEY, signing BLOB UNIQUE NOT NULL, account INTEGER NOT NULL REFERENCES accounts(id), name TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS login_devices (digest BLOB PRIMARY KEY REFERENCES logins(digest) ON DELETE CASCADE, device BLOB NOT NULL REFERENCES devices(device) ON DELETE CASCADE);
            ")?;
        if version < 2 {
            db.execute_batch("BEGIN IMMEDIATE;
                ALTER TABLE accounts ADD COLUMN password_revision INTEGER NOT NULL DEFAULT 0;
                CREATE TABLE recovery (account INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE, digest BLOB NOT NULL);
                PRAGMA user_version=2;COMMIT;")?;
        }
        let secret: Option<Vec<u8>> = db
            .query_row("SELECT secret FROM identity WHERE id=1", [], |r| r.get(0))
            .optional()?;
        let key = match secret {
            Some(secret) => SigningKey::from_bytes(
                &Zeroizing::new(secret)
                    .as_slice()
                    .try_into()
                    .map_err(|_| StoreError::Identity)?,
            ),
            None => {
                let key = SigningKey::generate(&mut rand::rngs::OsRng);
                db.execute(
                    "INSERT INTO identity(id,secret) VALUES(1,?1)",
                    [key.as_bytes().as_slice()],
                )?;
                key
            }
        };
        let dummy_hash = hash_password(&hex::encode(rand::random::<[u8; 32]>()))
            .map_err(|_| StoreError::Identity)?;
        Ok(Self {
            db: Mutex::new(db),
            key,
            dummy_hash,
            limits,
        })
    }
    pub fn server_id(&self) -> ServerId {
        ServerId::of_key(&self.key.verifying_key())
    }
    pub fn public_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }
    pub(super) fn account(&self, name: &str) -> Result<Option<(i64, String, i64)>, StoreError> {
        Ok(self
            .db
            .lock()
            .map_err(|_| StoreError::Lock)?
            .query_row(
                "SELECT id,password,password_revision FROM accounts WHERE name=?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }
    pub(super) fn create(&self, name: &str, password: &str) -> Result<VerifiedPassword, ApiError> {
        let hash = hash_password(password)?;
        let mut db = self.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))
            .map_err(internal)?;
        if count >= self.limits.accounts as i64 {
            return Err(ApiError::Busy);
        }
        match tx.execute(
            "INSERT INTO accounts(name,password) VALUES(?1,?2)",
            params![name, hash],
        ) {
            Ok(_) => (),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                return Err(ApiError::Conflict);
            }
            Err(e) => return Err(internal(e)),
        }
        let id = tx.last_insert_rowid();
        tx.commit().map_err(internal)?;
        Ok(VerifiedPassword {
            account: id,
            revision: 0,
        })
    }
    pub(super) fn login(&self, name: &str, password: &str) -> Result<VerifiedPassword, ApiError> {
        let account = self.account(name).map_err(internal)?;
        let hash = account
            .as_ref()
            .map(|a| a.1.as_str())
            .unwrap_or(&self.dummy_hash);
        let hash = PasswordHash::new(hash).map_err(internal)?;
        let valid = Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok();
        if !valid {
            return Err(ApiError::Unauthorized);
        }
        account
            .map(|a| VerifiedPassword {
                account: a.0,
                revision: a.2,
            })
            .ok_or(ApiError::Unauthorized)
    }
    pub(super) fn issue_login(
        &self,
        verified: VerifiedPassword,
        name: String,
        now: u64,
    ) -> Result<LoginResponse, ApiError> {
        let token = rand::random::<[u8; 32]>();
        let digest = Sha256::digest(token);
        let expires = now + LOGIN_SECONDS;
        let mut db = self.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let account = verified.account;
        let revision: i64 = tx
            .query_row(
                "SELECT password_revision FROM accounts WHERE id=?1",
                [account],
                |r| r.get(0),
            )
            .map_err(internal)?;
        if revision != verified.revision {
            return Err(ApiError::Unauthorized);
        }
        tx.execute(
            "DELETE FROM logins WHERE expires<=?1",
            [i64::try_from(now).map_err(internal)?],
        )
        .map_err(internal)?;
        tx.execute("DELETE FROM logins WHERE account=?1 AND digest NOT IN (SELECT digest FROM logins WHERE account=?1 ORDER BY expires DESC, rowid DESC LIMIT ?2)", params![account,self.limits.logins_per_account.saturating_sub(1)]).map_err(internal)?;
        tx.execute(
            "INSERT INTO logins(digest,account,expires) VALUES(?1,?2,?3)",
            params![
                digest.as_slice(),
                account,
                i64::try_from(expires).map_err(internal)?
            ],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(LoginResponse {
            name,
            token: hex::encode(token),
            expires,
            server: self.server_id(),
        })
    }
    pub fn authenticate(&self, token: &str, now: u64) -> Result<Option<i64>, StoreError> {
        let Ok(digest) = token_digest(token) else {
            return Ok(None);
        };
        Ok(self
            .db
            .lock()
            .map_err(|_| StoreError::Lock)?
            .query_row(
                "SELECT account FROM logins WHERE digest=?1 AND expires>?2",
                params![digest.as_slice(), i64::try_from(now).unwrap_or(i64::MAX)],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub(super) fn logout(&self, token: &str) -> Result<(), ApiError> {
        let digest = token_digest(token)?;
        let n = self
            .db
            .lock()
            .map_err(|_| ApiError::Internal)?
            .execute("DELETE FROM logins WHERE digest=?1", [digest.as_slice()])
            .map_err(internal)?;
        if n == 0 {
            return Err(ApiError::Unauthorized);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_identity_hashed_tokens_and_session_bound() {
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/accounts");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "{}.sqlite3",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let store = Store::open(&path).unwrap();
        let server = store.server_id();
        let id = store
            .create("durable-user", "durable-test-password")
            .unwrap_or_else(|_| panic!("create account"));
        let mut last = None;
        for now in 10..90 {
            last = Some(
                store
                    .issue_login(id, "durable-user".into(), now)
                    .unwrap_or_else(|_| panic!("issue login")),
            );
        }
        let last = last.unwrap();
        let db = store.db.lock().unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM logins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 64);
        let digest: Vec<u8> = db
            .query_row(
                "SELECT digest FROM logins WHERE expires=?1",
                [last.expires as i64],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(digest, hex::decode(&last.token).unwrap());
        let password: String = db
            .query_row(
                "SELECT password FROM accounts WHERE id=?1",
                [id.account],
                |r| r.get(0),
            )
            .unwrap();
        assert!(password.starts_with("$argon2id$"));
        drop(db);
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.server_id(), server);
        assert_eq!(
            reopened.authenticate(&last.token, 90).unwrap(),
            Some(id.account)
        );
    }
}
