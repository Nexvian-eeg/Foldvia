//! Server-owned account state. All password work and SQLite access run off Tokio workers.
#![forbid(unsafe_code)]
mod devices;
mod limits;
pub mod network;
mod recovery;
use argon2::{
    Argon2, PasswordHasher, PasswordVerifier,
    password_hash::{PasswordHash, SaltString},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use foldvia_protocol::signaling::AccountLogin as LoginRequest;
pub use foldvia_protocol::signaling::{AccountSession as LoginResponse, ServerStatus as Status};
use foldvia_protocol::{ServerId, VERSION};
pub use limits::ServerLimits;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

mod store;
use store::VerifiedPassword;
pub use store::{Store, StoreError};

fn token_digest(token: &str) -> Result<[u8; 32], ApiError> {
    let bytes = hex::decode(token).map_err(|_| ApiError::Unauthorized)?;
    if bytes.len() != 32 {
        return Err(ApiError::Unauthorized);
    }
    Ok(Sha256::digest(bytes).into())
}
fn hash_password(password: &str) -> Result<String, ApiError> {
    let salt = SaltString::generate(&mut rand::rngs::OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|p| p.to_string())
        .map_err(internal)
}
fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "account operation failed");
    ApiError::Internal
}
pub fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before Unix epoch")
        .as_secs()
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    password_slots: Arc<Semaphore>,
    attempts: Arc<Mutex<HashMap<String, (u64, u32)>>>,
    directory: Arc<Mutex<devices::Directory>>,
    registration_epoch: [u8; 32],
    network: Option<foldvia_protocol::network::NetworkService>,
}
impl AppState {
    fn password_work(&self, name: &str) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
        let permit = self
            .password_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::Busy)?;
        let now = unix_time();
        let mut attempts = self.attempts.lock().map_err(|_| ApiError::Internal)?;
        attempts.retain(|_, (until, _)| *until > now);
        if !attempts.contains_key(name) && attempts.len() >= 10000 {
            return Err(ApiError::Busy);
        }
        let counter = attempts.entry(name.into()).or_insert((now + 60, 0));
        if counter.1 >= 10 {
            return Err(ApiError::Busy);
        }
        counter.1 += 1;
        Ok(permit)
    }
    fn password_succeeded(&self, name: &str) -> Result<(), ApiError> {
        self.attempts
            .lock()
            .map_err(|_| ApiError::Internal)?
            .remove(name);
        Ok(())
    }
    pub fn new(store: Store) -> Self {
        let password_workers = store.limits.password_workers;
        let directory = devices::Directory::new(store.limits.clone());
        Self {
            store: Arc::new(store),
            password_slots: Arc::new(Semaphore::new(password_workers)),
            attempts: Arc::new(Mutex::new(HashMap::new())),
            directory: Arc::new(Mutex::new(directory)),
            registration_epoch: rand::random(),
            network: None,
        }
    }
    pub fn online_devices(&self) -> Result<usize, StoreError> {
        self.directory
            .lock()
            .map(|mut d| d.online(unix_time()))
            .map_err(|_| StoreError::Lock)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    token: String,
}

#[derive(Debug)]
pub(crate) enum ApiError {
    Unauthorized,
    Unavailable,
    Invalid,
    Conflict,
    Busy,
    Internal,
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "authentication failed"),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "device is offline"),
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid account request"),
            Self::Conflict => (StatusCode::CONFLICT, "account unavailable"),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, "retry later"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "account store failure"),
        };
        (status, Json(serde_json::json!({"error":message}))).into_response()
    }
}
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/remotelink/server/status", post(status))
        .route("/remotelink/v4/account/create", post(create))
        .route("/remotelink/v4/account/login", post(login))
        .route("/remotelink/v4/account/logout", post(logout))
        .merge(recovery::routes())
        .merge(devices::routes())
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}
async fn status(State(state): State<AppState>) -> Json<Status> {
    Json(Status {
        protocol: VERSION,
        server: state.store.server_id(),
        registration_epoch: state.registration_epoch,
        signing_key: state.store.public_key().to_bytes(),
        network: state.network.clone(),
        capabilities: vec![
            "accounts-v3".into(),
            "devices-v3".into(),
            "sessions-v5".into(),
        ],
    })
}
async fn create(
    State(state): State<AppState>,
    Json(request): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    password_operation(state, request, true).await
}
async fn login(
    State(state): State<AppState>,
    Json(request): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ApiError> {
    password_operation(state, request, false).await
}
async fn password_operation(
    state: AppState,
    request: LoginRequest,
    create: bool,
) -> Result<Json<LoginResponse>, ApiError> {
    let password = Zeroizing::new(request.password);
    let name = password_identity(&request.name, &password)?;
    let now = unix_time();
    let permit = state.password_work(&name)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let id = if create {
            state.store.create(&name, &password)?
        } else {
            state.store.login(&name, &password)?
        };
        state.password_succeeded(&name)?;
        state.store.issue_login(id, name, now).map(Json)
    })
    .await
    .map_err(internal)?
}
fn password_identity(name: &str, password: &str) -> Result<String, ApiError> {
    let name = name.to_ascii_lowercase();
    if !(3..=40).contains(&name.len())
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || !(10..=128).contains(&password.len())
    {
        return Err(ApiError::Invalid);
    }
    Ok(name)
}
async fn logout(
    State(state): State<AppState>,
    Json(request): Json<Credential>,
) -> Result<StatusCode, ApiError> {
    tokio::task::spawn_blocking(move || state.store.logout(&request.token))
        .await
        .map_err(internal)??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn actual_http_login_logout_and_instance_isolation() {
        let state =
            AppState::new(Store::from_connection(Connection::open_in_memory().unwrap()).unwrap());
        let other = Store::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let credentials = serde_json::json!({"name":"test-user", "password":"long-test-password"});
        let session: LoginResponse = client
            .post(format!("{url}/remotelink/v4/account/create"))
            .json(&credentials)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            state
                .store
                .authenticate(&session.token, unix_time())
                .unwrap()
                .is_some()
        );
        assert!(
            other
                .authenticate(&session.token, unix_time())
                .unwrap()
                .is_none()
        );
        let failure = client
            .post(format!("{url}/remotelink/v4/account/login"))
            .json(&serde_json::json!({"name":"test-user", "password":"wrong-password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
        let logged: LoginResponse = client
            .post(format!("{url}/remotelink/v4/account/login"))
            .json(&credentials)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            client
                .post(format!("{url}/remotelink/v4/account/logout"))
                .json(&serde_json::json!({"token":logged.token}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(
            state
                .store
                .authenticate(&logged.token, unix_time())
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .store
                .authenticate(&session.token, session.expires)
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}
