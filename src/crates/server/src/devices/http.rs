use super::*;
use crate::{AppState, unix_time};
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use rusqlite::params;
use std::time::Duration;
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/remotelink/v4/device/challenge", post(challenge))
        .route("/remotelink/v4/device/register", post(register))
        .route("/remotelink/v4/device/bind", post(bind))
        .route("/remotelink/v4/device/poll", post(poll))
        .route("/remotelink/v4/device/unregister", post(unregister))
        .route("/remotelink/v4/device/configure", post(configure))
        .route("/remotelink/v4/device/rotate", post(rotate))
        .route("/remotelink/v4/account/devices", post(list))
        .route("/remotelink/v4/account/device/rename", post(rename))
        .route("/remotelink/v4/account/device/remove", post(remove))
        .route("/remotelink/v4/session/join", post(join))
        .route("/remotelink/v4/session/route", post(route))
        .route("/remotelink/v4/session/paths", post(paths))
        .route("/remotelink/v4/session/decision", post(decide))
        .route("/remotelink/v4/session/check", post(check))
        .route("/remotelink/v4/session/inspect", post(inspect))
        .route("/remotelink/v4/session/consume", post(consume))
        .route("/remotelink/v4/session/finish", post(finish))
        .route("/remotelink/v4/session/host/finish", post(host_finish))
}
async fn work<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}
async fn challenge(
    State(s): State<AppState>,
    Json(r): Json<ChallengeRequest>,
) -> Result<Json<Challenge>, ApiError> {
    Ok(Json(
        s.directory
            .lock()
            .map_err(|_| ApiError::Internal)?
            .challenge(s.store.server_id(), r, unix_time())?,
    ))
}
async fn register(
    State(s): State<AppState>,
    Json(r): Json<RegisterDevice>,
) -> Result<Json<Registration>, ApiError> {
    Ok(Json(
        work(move || {
            s.directory
                .lock()
                .map_err(|_| ApiError::Internal)?
                .register(s.store.server_id(), r, unix_time())
        })
        .await?,
    ))
}
async fn bind(
    State(s): State<AppState>,
    Json(r): Json<BindDevice>,
) -> Result<StatusCode, ApiError> {
    work(move || {
        let now = unix_time();
        let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
        let descriptor = d.peer(&r.lease, now)?.descriptor.clone();
        d.verify(
            s.store.server_id(),
            ProofPurpose::Bind,
            &descriptor,
            &r.proof,
            Some(&r.account_token),
            now,
        )?;
        s.store.bind(&r.account_token, &descriptor, now)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn poll(
    State(s): State<AppState>,
    Json(r): Json<PollRequest>,
) -> Result<Json<HostQueue>, ApiError> {
    let notify = s
        .directory
        .lock()
        .map_err(|_| ApiError::Internal)?
        .peer(&r.lease, unix_time())?
        .notify
        .clone();
    let waiting = notify.notified();
    tokio::pin!(waiting);
    waiting.as_mut().enable();
    let queue = s
        .directory
        .lock()
        .map_err(|_| ApiError::Internal)?
        .poll(&r.lease, unix_time())?;
    if !queue.offers.is_empty() || !queue.paths.is_empty() || r.wait_seconds == 0 {
        return Ok(Json(queue));
    }
    let _ = tokio::time::timeout(Duration::from_secs(r.wait_seconds.min(15) as u64), waiting).await;
    Ok(Json(
        s.directory
            .lock()
            .map_err(|_| ApiError::Internal)?
            .poll(&r.lease, unix_time())?,
    ))
}
async fn unregister(
    State(s): State<AppState>,
    Json(r): Json<DeviceLease>,
) -> Result<StatusCode, ApiError> {
    let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
    d.peer(&r, unix_time())?;
    d.sessions.retain(|_, session| {
        session.host_offer.host.identity != r.device
            && session.host_offer.controller.identity != r.device
    });
    d.peers.remove(&r.device);
    d.cleanup(unix_time());
    Ok(StatusCode::NO_CONTENT)
}
async fn rotate(
    State(s): State<AppState>,
    Json(r): Json<DeviceLease>,
) -> Result<Json<Registration>, ApiError> {
    let now = unix_time();
    let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
    let p = d.peer(&r, now)?;
    let pin = format!("{:06}", rand::rngs::OsRng.gen_range(0u32..1_000_000));
    let invitation = Secret::random();
    p.pin_salt = rand::random();
    p.pin_digest = pin_digest(&p.pin_salt, &pin);
    p.pin_expires = now + 600;
    p.invitation = invitation.digest();
    p.failures = 0;
    let result = Registration {
        lease: r.clone(),
        number: p.number.clone(),
        pin,
        invitation,
        expires: p.pin_expires,
    };
    d.sessions.retain(|_, s| {
        s.host_offer.host.identity != r.device
            || s.consumed
            || s.host_offer.authorization.grant.same_account_bound
    });
    Ok(Json(result))
}
async fn join(
    State(s): State<AppState>,
    Json(r): Json<JoinRequest>,
) -> Result<Json<SessionOffer>, ApiError> {
    Ok(Json(
        work(move || {
            s.directory
                .lock()
                .map_err(|_| ApiError::Internal)?
                .join(&s.store, r, unix_time())
        })
        .await?,
    ))
}
async fn decide(
    State(s): State<AppState>,
    Json(r): Json<HostDecision>,
) -> Result<StatusCode, ApiError> {
    s.directory
        .lock()
        .map_err(|_| ApiError::Internal)?
        .decide(r, unix_time())?;
    Ok(StatusCode::NO_CONTENT)
}
async fn check(
    State(s): State<AppState>,
    Json(r): Json<SessionCredential>,
) -> Result<Json<Admission>, ApiError> {
    Ok(Json(
        work(move || {
            s.directory
                .lock()
                .map_err(|_| ApiError::Internal)?
                .admission(&s.store, &r, unix_time())
        })
        .await?,
    ))
}
async fn consume(
    State(s): State<AppState>,
    Json(r): Json<HostSessionRequest>,
) -> Result<Json<Permissions>, ApiError> {
    Ok(Json(
        work(move || {
            let now = unix_time();
            let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
            d.consume(&s.store, &r, now)
        })
        .await?,
    ))
}
async fn inspect(
    State(s): State<AppState>,
    Json(r): Json<HostSessionRequest>,
) -> Result<Json<Admission>, ApiError> {
    Ok(Json(
        work(move || {
            let now = unix_time();
            let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
            let credential = d.host_credential(&r.lease, r.session, now)?;
            d.admission(&s.store, &credential, now)
        })
        .await?,
    ))
}
async fn configure(
    State(s): State<AppState>,
    Json(r): Json<ConfigureDevice>,
) -> Result<StatusCode, ApiError> {
    let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
    let p = d.peer(&r.lease, unix_time())?;
    p.allow_incoming = r.allow_incoming;
    p.account_control = r.account_control;
    d.sessions.retain(|_, session| {
        session.host_offer.host.identity != r.lease.device
            || r.allow_incoming
                && (r.account_control || !session.host_offer.authorization.grant.same_account_bound)
    });
    Ok(StatusCode::NO_CONTENT)
}
async fn finish(
    State(s): State<AppState>,
    Json(r): Json<SessionCredential>,
) -> Result<StatusCode, ApiError> {
    work(move || {
        let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
        d.finish(&s.store, &r, unix_time())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn host_finish(
    State(s): State<AppState>,
    Json(r): Json<HostSessionRequest>,
) -> Result<StatusCode, ApiError> {
    work(move || {
        let mut directory = s.directory.lock().map_err(|_| ApiError::Internal)?;
        let now = unix_time();
        let credential = directory.host_credential(&r.lease, r.session, now)?;
        directory.finish(&s.store, &credential, now)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn list(
    State(s): State<AppState>,
    Json(r): Json<DevicePageRequest>,
) -> Result<Json<DevicePage>, ApiError> {
    Ok(Json(
        work(move || {
            if r.limit==0 || r.limit>16{return Err(ApiError::Invalid);}
            let now = unix_time();
            let account = s
                .store
                .authenticate(&r.token, now)
                .map_err(internal)?
                .ok_or(ApiError::Unauthorized)?;
            let rows = {
                let db = s.store.db.lock().map_err(|_| ApiError::Internal)?;
                let mut q = db
                    .prepare("SELECT device,name FROM devices WHERE account=?1 AND (?2 IS NULL OR device>?2) ORDER BY device LIMIT ?3")
                    .map_err(internal)?;
                q.query_map(params![account,r.after.map(|id|id.0.to_vec()),r.limit as i64+1], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(internal)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(internal)?
            };
            let mut d = s.directory.lock().map_err(|_| ApiError::Internal)?;
            d.cleanup(now);
            let mut devices:Vec<ManagedDevice>=rows.into_iter()
                .map(|(id, name)| {
                    let device = DeviceId(id.try_into().map_err(|_| ApiError::Internal)?);
                    Ok(ManagedDevice {
                        device,
                        name,
                        online: d.peers.contains_key(&device),
                    })
                })
                .collect::<Result<_,ApiError>>()?;
            let next=if devices.len()>r.limit as usize{devices.truncate(r.limit as usize);devices.last().map(|d|d.device)}else{None};
            Ok(DevicePage {devices,next})
        })
        .await?,
    ))
}
async fn rename(
    State(s): State<AppState>,
    Json(r): Json<DeviceOperation>,
) -> Result<StatusCode, ApiError> {
    work(move || {
        let account = s
            .store
            .authenticate(&r.token, unix_time())
            .map_err(internal)?
            .ok_or(ApiError::Unauthorized)?;
        let name = r.name.ok_or(ApiError::Invalid)?;
        if name.trim().is_empty() || name.len() > 160 || name.chars().any(char::is_control) {
            return Err(ApiError::Invalid);
        }
        let n = s
            .store
            .db
            .lock()
            .map_err(|_| ApiError::Internal)?
            .execute(
                "UPDATE devices SET name=?1 WHERE device=?2 AND account=?3",
                params![name.trim(), r.device.0.as_slice(), account],
            )
            .map_err(internal)?;
        if n == 0 {
            return Err(ApiError::Unauthorized);
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn remove(
    State(s): State<AppState>,
    Json(r): Json<DeviceOperation>,
) -> Result<StatusCode, ApiError> {
    work(move || {
        let account = s
            .store
            .authenticate(&r.token, unix_time())
            .map_err(internal)?
            .ok_or(ApiError::Unauthorized)?;
        if s.store.login_owns_device(&r.token, r.device, account)? {
            return Err(ApiError::Invalid);
        }
        let mut db = s.store.db.lock().map_err(|_| ApiError::Internal)?;
        let tx = db.transaction().map_err(internal)?;
        let owns: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM devices WHERE device=?1 AND account=?2)",
                params![r.device.0.as_slice(), account],
                |r| r.get(0),
            )
            .map_err(internal)?;
        if !owns {
            return Err(ApiError::Unauthorized);
        }
        tx.execute(
            "DELETE FROM logins WHERE digest IN (SELECT digest FROM login_devices WHERE device=?1)",
            [r.device.0.as_slice()],
        )
        .map_err(internal)?;
        tx.execute(
            "DELETE FROM devices WHERE device=?1",
            [r.device.0.as_slice()],
        )
        .map_err(internal)?;
        tx.commit().map_err(internal)?;
        // Take the device out of the live directory in the same step as the
        // database row; otherwise it stays online, keeps its code and keeps
        // polling while the account no longer lists it.
        let mut directory = s.directory.lock().map_err(|_| ApiError::Internal)?;
        directory.forget(r.device);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn route(
    State(s): State<AppState>,
    Json(request): Json<foldvia_protocol::network::RouteRequest>,
) -> Result<Json<foldvia_protocol::network::PathPlan>, ApiError> {
    Ok(Json(
        work(move || {
            s.directory.lock().map_err(|_| ApiError::Internal)?.route(
                &s.store,
                &request,
                unix_time(),
            )
        })
        .await?,
    ))
}

async fn paths(
    State(s): State<AppState>,
    Json(r): Json<HostSessionRequest>,
) -> Result<Json<foldvia_protocol::network::PathPlan>, ApiError> {
    Ok(Json(
        work(move || {
            let now = unix_time();
            let mut directory = s.directory.lock().map_err(|_| ApiError::Internal)?;
            let credential = directory.host_credential(&r.lease, r.session, now)?;
            if !matches!(
                directory.admission(&s.store, &credential, now)?,
                Admission::Approved(_)
            ) {
                return Err(ApiError::Unauthorized);
            }
            directory.paths(r.session, now)
        })
        .await?,
    ))
}
