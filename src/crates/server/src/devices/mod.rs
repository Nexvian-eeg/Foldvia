mod bindings;
mod http;
use crate::{ApiError, ServerLimits, Store, internal, token_digest};
use ed25519_dalek::VerifyingKey;
use foldvia_protocol::{
    DeviceId, Grant, Permissions, ServerId, SessionId, SignedGrant, VERSION, signaling::*,
};
pub(crate) use http::routes;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::sync::Notify;

const LEASE_SECONDS: u64 = 45;
struct PendingChallenge {
    request: ChallengeRequest,
    expires: u64,
}
struct Presence {
    descriptor: DeviceDescriptor,
    observed: Option<(foldvia_protocol::network::ObservedPath, u64)>,
    lease_digest: [u8; 32],
    epoch: [u8; 32],
    expires: u64,
    number: String,
    pin_salt: [u8; 32],
    pin_digest: [u8; 32],
    pin_expires: u64,
    invitation: [u8; 32],
    failures: u8,
    failure_until: u64,
    notify: Arc<Notify>,
    allow_incoming: bool,
    account_control: bool,
    poll_after: Option<SessionId>,
    sessions: Vec<SessionId>,
}
struct Session {
    host_offer: SessionOffer,
    controller_secret: [u8; 32],
    login: [u8; 32],
    account: i64,
    managed: bool,
    admission: Admission,
    consumed: bool,
    tunnel: Option<SessionId>,
    route: Option<foldvia_protocol::Route>,
    until: u64,
}
pub(crate) struct Directory {
    challenges: HashMap<[u8; 32], PendingChallenge>,
    peers: HashMap<DeviceId, Presence>,
    numbers: HashMap<String, DeviceId>,
    sessions: HashMap<SessionId, Session>,
    limits: ServerLimits,
    last_cleanup: Option<u64>,
}
fn pin_digest(salt: &[u8; 32], pin: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(pin.as_bytes());
    h.finalize().into()
}
impl Directory {
    pub(crate) fn new(limits: ServerLimits) -> Self {
        Self {
            challenges: HashMap::new(),
            peers: HashMap::new(),
            numbers: HashMap::new(),
            sessions: HashMap::new(),
            limits,
            last_cleanup: None,
        }
    }
    pub(crate) fn online(&mut self, now: u64) -> usize {
        self.cleanup(now);
        self.peers.len()
    }
    /// A device unbound from its account must lose every piece of live directory
    /// state. Removing only the database row left it online: it kept polling,
    /// kept its number/PIN and still occupied an `online_devices` slot while the
    /// account's device list no longer showed it.
    pub(crate) fn forget(&mut self, device: DeviceId) {
        self.sessions.retain(|_, session| {
            session.host_offer.host.identity != device
                && session.host_offer.controller.identity != device
        });
        if let Some(presence) = self.peers.remove(&device) {
            self.numbers.remove(&presence.number);
            presence.notify.notify_waiters();
        }
        self.challenges
            .retain(|_, challenge| challenge.request.device != device);
    }
    fn cleanup(&mut self, now: u64) {
        // Every recorded deadline uses whole seconds. With a fixed clock
        // value none of these records can expire between directory calls.
        if self.last_cleanup == Some(now) {
            return;
        }
        self.last_cleanup = Some(now);
        self.challenges.retain(|_, c| c.expires > now);
        self.peers.retain(|_, p| p.expires > now);
        self.numbers.retain(|_, id| self.peers.contains_key(id));
        self.sessions.retain(|_, s| s.until > now);
        self.invalidate_old_registrations();
    }
    fn invalidate_old_registrations(&mut self) {
        for s in self.sessions.values_mut() {
            if matches!(s.admission, Admission::Approved(_) | Admission::Pending)
                && !(self
                    .peers
                    .get(&s.host_offer.host.identity)
                    .is_some_and(|p| p.epoch == s.host_offer.host_epoch)
                    && self
                        .peers
                        .get(&s.host_offer.controller.identity)
                        .is_some_and(|p| p.epoch == s.host_offer.controller_epoch))
            {
                // Keep the authenticated reason only until the existing lease
                // expires. It cannot renew, consume, relay or authorize traffic,
                // and still counts against the bounded global record quota.
                s.admission = Admission::RegistrationExpired;
            }
        }
    }
    fn challenge(
        &mut self,
        server: ServerId,
        request: ChallengeRequest,
        now: u64,
    ) -> Result<Challenge, ApiError> {
        self.cleanup(now);
        VerifyingKey::from_bytes(&request.signing_key).map_err(|_| ApiError::Invalid)?;
        if self.challenges.len() >= self.limits.pending_challenges {
            return Err(ApiError::Busy);
        }
        let nonce = rand::random();
        let expires = now + 60;
        self.challenges
            .insert(nonce, PendingChallenge { request, expires });
        Ok(Challenge {
            server,
            nonce,
            expires,
        })
    }
    fn verify(
        &mut self,
        server: ServerId,
        purpose: ProofPurpose,
        descriptor: &DeviceDescriptor,
        proof: &DeviceProof,
        token: Option<&str>,
        now: u64,
    ) -> Result<(), ApiError> {
        let challenge = self
            .challenges
            .remove(&proof.challenge.nonce)
            .ok_or(ApiError::Unauthorized)?;
        if challenge.expires != proof.challenge.expires
            || challenge.request.device != descriptor.identity
            || challenge.request.signing_key != descriptor.signing_key
            || challenge.request.purpose != purpose
        {
            return Err(ApiError::Unauthorized);
        }
        proof
            .verify(server, purpose, descriptor, token, now)
            .map_err(|_| ApiError::Unauthorized)
    }
    fn register(
        &mut self,
        server: ServerId,
        request: RegisterDevice,
        now: u64,
    ) -> Result<Registration, ApiError> {
        self.cleanup(now);
        self.verify(
            server,
            ProofPurpose::Register,
            &request.device,
            &request.proof,
            None,
            now,
        )?;
        if !self.peers.contains_key(&request.device.identity)
            && self.peers.len() >= self.limits.online_devices
        {
            return Err(ApiError::Busy);
        }
        if self
            .peers
            .get(&request.device.identity)
            .is_some_and(|p| p.descriptor.signing_key != request.device.signing_key)
        {
            return Err(ApiError::Unauthorized);
        }
        if let Some(previous) = self.peers.remove(&request.device.identity) {
            self.numbers.remove(&previous.number);
            previous.notify.notify_waiters();
            self.invalidate_old_registrations();
        }
        let number = loop {
            let n = rand::rngs::OsRng.gen_range(100_000_000u32..1_000_000_000);
            let n = n.to_string();
            if !self.numbers.contains_key(&n) {
                break n;
            }
        };
        let pin = format!("{:06}", rand::rngs::OsRng.gen_range(0u32..1_000_000));
        let secret = Secret::random();
        let epoch = rand::random();
        let invitation = Secret::random();
        let salt = rand::random();
        let registration = Registration {
            lease: DeviceLease {
                device: request.device.identity,
                secret: secret.clone(),
                epoch,
            },
            number: number.clone(),
            pin: pin.clone(),
            invitation: invitation.clone(),
            expires: now + 600,
        };
        self.numbers.insert(number.clone(), request.device.identity);
        self.peers.insert(
            request.device.identity,
            Presence {
                descriptor: request.device,
                observed: None,
                lease_digest: secret.digest(),
                epoch,
                expires: now + LEASE_SECONDS,
                number,
                pin_salt: salt,
                pin_digest: pin_digest(&salt, &pin),
                pin_expires: now + 600,
                invitation: invitation.digest(),
                failures: 0,
                failure_until: 0,
                notify: Arc::new(Notify::new()),
                allow_incoming: true,
                account_control: true,
                poll_after: None,
                sessions: Vec::new(),
            },
        );
        Ok(registration)
    }
    fn peer(&mut self, lease: &DeviceLease, now: u64) -> Result<&mut Presence, ApiError> {
        let peer = self
            .peers
            .get_mut(&lease.device)
            .ok_or(ApiError::Unauthorized)?;
        if peer.expires <= now
            || peer.epoch != lease.epoch
            || !bool::from(peer.lease_digest.ct_eq(&lease.secret.digest()))
        {
            return Err(ApiError::Unauthorized);
        }
        peer.expires = now + LEASE_SECONDS;
        Ok(peer)
    }
    fn join(
        &mut self,
        store: &Store,
        request: JoinRequest,
        now: u64,
    ) -> Result<SessionOffer, ApiError> {
        self.cleanup(now);
        let account = store
            .authenticate(&request.account_token, now)
            .map_err(internal)?
            .ok_or(ApiError::Unauthorized)?;
        let controller = self.peer(&request.controller, now)?.descriptor.clone();
        if !store.login_owns_device(&request.account_token, controller.identity, account)? {
            return Err(ApiError::Unauthorized);
        }
        if self.sessions.len() >= self.limits.remote_sessions {
            return Err(ApiError::Busy);
        }
        let (id, managed) = match &request.target {
            JoinTarget::Managed { device } | JoinTarget::ManagedConfirmed { device } => {
                (*device, true)
            }
            JoinTarget::Invitation { device, .. } => (*device, false),
            JoinTarget::Code { number, .. } => (
                self.numbers
                    .get(number)
                    .copied()
                    .ok_or(ApiError::Unauthorized)?,
                false,
            ),
        };
        if id == controller.identity {
            return Err(ApiError::Invalid);
        }
        // Only a verified owner may distinguish an offline managed device from
        // a rejected target. This permits bounded recovery across host startup.
        if managed && !store.binding_owned(id, account)? {
            return Err(ApiError::Unauthorized);
        }
        let host = self.peers.get_mut(&id).ok_or(if managed {
            ApiError::Unavailable
        } else {
            ApiError::Unauthorized
        })?;
        if !host.allow_incoming || managed && !host.account_control {
            return Err(ApiError::Unauthorized);
        }
        host.sessions.retain(|id| {
            self.sessions
                .get(id)
                .is_some_and(|session| !matches!(session.admission, Admission::RegistrationExpired))
        });
        if host.sessions.len() >= 8 {
            return Err(ApiError::Busy);
        }
        match &request.target {
            JoinTarget::Managed { .. } | JoinTarget::ManagedConfirmed { .. } => {}
            JoinTarget::Invitation { secret, .. } => {
                if !bool::from(host.invitation.ct_eq(&secret.digest())) {
                    return Err(ApiError::Unauthorized);
                }
            }
            JoinTarget::Code { pin, .. } => {
                if now >= host.failure_until {
                    host.failures = 0;
                    host.failure_until = now + 60;
                }
                if host.failures >= 8 || now >= host.pin_expires {
                    return Err(ApiError::Unauthorized);
                }
                if pin.len() != 6
                    || !bool::from(host.pin_digest.ct_eq(&pin_digest(&host.pin_salt, pin)))
                {
                    host.failures += 1;
                    return Err(ApiError::Unauthorized);
                }
            }
        }
        let grant = Grant {
            version: VERSION,
            scope: foldvia_protocol::GrantScope::Server(store.server_id()),
            session: SessionId::random(),
            host: id,
            controller: controller.identity,
            host_noise: host.descriptor.noise,
            controller_noise: controller.noise,
            host_epoch: host.epoch,
            controller_epoch: request.controller.epoch,
            permissions: request.permissions,
            issued_at: now,
            expires_at: now + foldvia_protocol::AUTHORIZATION_SECONDS,
            same_account_bound: matches!(&request.target, JoinTarget::Managed { .. }),
        };
        let requester = store.account_name(account)?;
        let host_secret = Secret::random();
        let controller_secret = Secret::random();
        let offer = SessionOffer {
            authorization: SignedGrant::sign(grant, &store.key).map_err(internal)?,
            host: host.descriptor.clone(),
            host_epoch: host.epoch,
            controller,
            controller_epoch: request.controller.epoch,
            requester,
            relay_secret: controller_secret.clone(),
        };
        let host_offer = SessionOffer {
            relay_secret: host_secret,
            ..offer.clone()
        };
        host.sessions.push(offer.authorization.grant.session);
        self.sessions.insert(
            offer.authorization.grant.session,
            Session {
                host_offer,
                controller_secret: controller_secret.digest(),
                login: token_digest(&request.account_token)?,
                account,
                managed,
                admission: Admission::Pending,
                consumed: false,
                tunnel: None,
                route: None,
                until: now + foldvia_protocol::AUTHORIZATION_SECONDS,
            },
        );
        host.notify.notify_waiters();
        Ok(offer)
    }
    fn poll(&mut self, lease: &DeviceLease, now: u64) -> Result<HostQueue, ApiError> {
        self.cleanup(now);
        let host = self.peer(lease, now)?;
        let after = host.poll_after;
        let pending = host.sessions.clone();
        let mut candidates: Vec<_> = pending
            .iter()
            .filter_map(|id| {
                self.sessions
                    .get(id)
                    .filter(|s| !s.consumed)
                    .map(|s| (id, s))
            })
            .collect();
        candidates.sort_unstable_by_key(|(id, _)| (after.is_some_and(|a| id.0 <= a.0), id.0));
        let mut queue = HostQueue {
            paths: Vec::new(),
            offers: Vec::new(),
        };
        let mut bytes = serde_json::to_vec(&queue).map_err(internal)?.len();
        let mut delivered = after;
        for (&id, s) in candidates {
            let added = match (&s.admission, s.route) {
                (Admission::Pending, _)
                    if s.until.saturating_sub(now) >= foldvia_protocol::SESSION_LEASE_SECONDS =>
                {
                    push_poll_item(&mut queue.offers, s.host_offer.clone(), &mut bytes)?
                }
                (Admission::Approved(_), Some(route)) => push_poll_item(
                    &mut queue.paths,
                    foldvia_protocol::network::PathRequest {
                        offer: s.host_offer.clone(),
                        route,
                        plan: self.paths(id, now)?,
                    },
                    &mut bytes,
                )?,
                _ => continue,
            };
            if !added {
                if queue.offers.is_empty() && queue.paths.is_empty() {
                    return Err(ApiError::Busy);
                }
                break;
            }
            delivered = Some(id);
        }
        self.peer(lease, now)?.poll_after = delivered;
        Ok(queue)
    }
    fn decide(&mut self, request: HostDecision, now: u64) -> Result<(), ApiError> {
        self.cleanup(now);
        self.peer(&request.lease, now)?;
        let session = self
            .sessions
            .get_mut(&request.session)
            .ok_or(ApiError::Unauthorized)?;
        if session.host_offer.host.identity != request.lease.device
            || !matches!(session.admission, Admission::Pending)
        {
            return Err(ApiError::Unauthorized);
        }
        // The signed grant expires on a fixed wall clock that approval cannot
        // extend. Approving near the deadline would succeed here and then fail
        // on the controller's own verification, so report retryable instead and
        // let it request a fresh authorization.
        if request.permissions.is_some()
            && session.until.saturating_sub(now) < foldvia_protocol::SESSION_LEASE_SECONDS
        {
            return Err(ApiError::Unavailable);
        }
        session.admission = match request.permissions {
            Some(p)
                if session
                    .host_offer
                    .authorization
                    .grant
                    .permissions
                    .contains(p) =>
            {
                Admission::Approved(p)
            }
            Some(_) => return Err(ApiError::Invalid),
            None => Admission::Denied,
        };
        Ok(())
    }
    pub(crate) fn admission(
        &mut self,
        store: &Store,
        credential: &SessionCredential,
        now: u64,
    ) -> Result<Admission, ApiError> {
        self.cleanup(now);
        let Some(s) = self.sessions.get_mut(&credential.session) else {
            return Ok(Admission::Expired);
        };
        let expected = match credential.role {
            SessionRole::Host => s.host_offer.relay_secret.digest(),
            SessionRole::Controller => s.controller_secret,
        };
        if !bool::from(expected.ct_eq(&credential.secret.digest())) {
            return Err(ApiError::Unauthorized);
        }
        if !store.login_active(&s.login, s.account, now)?
            || s.managed && !store.binding_owned(s.host_offer.host.identity, s.account)?
        {
            self.sessions.remove(&credential.session);
            return Ok(Admission::Expired);
        }
        let caller = match credential.role {
            SessionRole::Host => s.host_offer.host.identity,
            SessionRole::Controller => s.host_offer.controller.identity,
        };
        let admission = s.admission.clone();
        if matches!(admission, Admission::RegistrationExpired) {
            return Ok(admission);
        }
        if s.consumed {
            s.until = now + foldvia_protocol::SESSION_LEASE_SECONDS;
        }
        if let Some(peer) = self.peers.get_mut(&caller) {
            peer.expires = now + LEASE_SECONDS;
        }
        Ok(admission)
    }
    fn host_credential(
        &mut self,
        lease: &DeviceLease,
        session: SessionId,
        now: u64,
    ) -> Result<SessionCredential, ApiError> {
        self.peer(lease, now)?;
        let record = self.sessions.get(&session).ok_or(ApiError::Unauthorized)?;
        if record.host_offer.host.identity != lease.device
            || record.host_offer.host_epoch != lease.epoch
        {
            return Err(ApiError::Unauthorized);
        }
        Ok(SessionCredential {
            session,
            role: SessionRole::Host,
            secret: record.host_offer.relay_secret.clone(),
        })
    }
    pub(crate) fn finish(
        &mut self,
        store: &Store,
        credential: &SessionCredential,
        now: u64,
    ) -> Result<(), ApiError> {
        if !matches!(
            self.admission(store, credential, now)?,
            Admission::RegistrationExpired
        ) {
            self.sessions.remove(&credential.session);
        }
        // The peer and relay still need the authenticated retirement reason.
        // It cannot authorize traffic or renew its original deadline.
        Ok(())
    }
    fn consume(
        &mut self,
        store: &Store,
        request: &HostSessionRequest,
        now: u64,
    ) -> Result<Permissions, ApiError> {
        let credential = self.host_credential(&request.lease, request.session, now)?;
        let Admission::Approved(permissions) = self.admission(store, &credential, now)? else {
            return Err(ApiError::Unauthorized);
        };
        let record = self
            .sessions
            .get_mut(&request.session)
            .ok_or(ApiError::Unauthorized)?;
        if record.consumed {
            return Err(ApiError::Unauthorized);
        }
        record.consumed = true;
        record.until = now + foldvia_protocol::SESSION_LEASE_SECONDS;
        Ok(permissions)
    }
}

fn push_poll_item<T: serde::Serialize>(
    items: &mut Vec<T>,
    item: T,
    bytes: &mut usize,
) -> Result<bool, ApiError> {
    // Axum's Json uses the same compact encoding. The empty envelope already
    // accounts for the brackets; each subsequent item adds one comma.
    let len = serde_json::to_vec(&item).map_err(internal)?.len() + usize::from(!items.is_empty());
    if *bytes + len > foldvia_protocol::MAX_CONTROL_BYTES {
        return Ok(false);
    }
    *bytes += len;
    items.push(item);
    Ok(true)
}

impl Directory {
    pub(crate) fn network_identity(
        &mut self,
        lease: &DeviceLease,
        now: u64,
    ) -> Result<DeviceDescriptor, ApiError> {
        Ok(self.peer(lease, now)?.descriptor.clone())
    }
    pub(crate) fn observed(
        &mut self,
        lease: &DeviceLease,
        path: foldvia_protocol::network::ObservedPath,
        now: u64,
    ) -> Result<(), ApiError> {
        self.peer(lease, now)?.observed = Some((path, now + 60));
        Ok(())
    }
    fn paths(
        &self,
        session: SessionId,
        now: u64,
    ) -> Result<foldvia_protocol::network::PathPlan, ApiError> {
        let session = self.sessions.get(&session).ok_or(ApiError::Unauthorized)?;
        let observed = |id| {
            self.peers
                .get(&id)
                .and_then(|p| p.observed.as_ref())
                .filter(|(_, expires)| *expires > now)
                .map(|(p, _)| p.clone())
        };
        Ok(foldvia_protocol::network::PathPlan {
            host: observed(session.host_offer.host.identity),
            controller: observed(session.host_offer.controller.identity),
        })
    }
    pub(crate) fn route(
        &mut self,
        store: &Store,
        request: &foldvia_protocol::network::RouteRequest,
        now: u64,
    ) -> Result<foldvia_protocol::network::PathPlan, ApiError> {
        if request.credential.role != SessionRole::Controller
            || !matches!(
                self.admission(store, &request.credential, now)?,
                Admission::Approved(_)
            )
        {
            return Err(ApiError::Unauthorized);
        }
        let session = self
            .sessions
            .get_mut(&request.credential.session)
            .ok_or(ApiError::Unauthorized)?;
        if session.consumed || request.route == foldvia_protocol::Route::Lan {
            return Err(ApiError::Unauthorized);
        }
        session.route = Some(request.route);
        if let Some(host) = self.peers.get(&session.host_offer.host.identity) {
            host.notify.notify_waiters();
        }
        self.paths(request.credential.session, now)
    }
    pub(crate) fn relay_authority(
        &mut self,
        store: &Store,
        hello: &foldvia_protocol::network::NetworkHello,
        now: u64,
    ) -> Result<
        (
            SessionCredential,
            Permissions,
            Option<foldvia_protocol::network::ObservedPath>,
        ),
        ApiError,
    > {
        self.peer(&hello.lease, now)?;
        let (offer, role, tunnel) = match &hello.action {
            foldvia_protocol::network::NetworkAction::Relay { offer, role } => {
                (offer.clone(), *role, None)
            }
            foldvia_protocol::network::NetworkAction::Tunnel {
                session,
                role,
                secret,
                tunnel,
            } => {
                let record = self.sessions.get(session).ok_or(ApiError::Unauthorized)?;
                let mut offer = record.host_offer.clone();
                if *role == SessionRole::Controller {
                    offer.relay_secret = secret.clone().ok_or(ApiError::Unauthorized)?;
                }
                (Box::new(offer), *role, Some(*tunnel))
            }
            _ => return Err(ApiError::Invalid),
        };
        let credential = SessionCredential {
            session: offer.authorization.grant.session,
            role,
            secret: offer.relay_secret.clone(),
        };
        let admission = self.admission(store, &credential, now)?;
        let s = self
            .sessions
            .get(&credential.session)
            .ok_or(ApiError::Unauthorized)?;
        let (id, epoch) = match role {
            SessionRole::Host => (s.host_offer.host.identity, s.host_offer.host_epoch),
            SessionRole::Controller => (
                s.host_offer.controller.identity,
                s.host_offer.controller_epoch,
            ),
        };
        if (if tunnel.is_some() {
            !s.consumed
        } else {
            s.consumed || s.route != Some(foldvia_protocol::Route::Relay)
        }) || hello.lease.device != id
            || hello.lease.epoch != epoch
            || offer.authorization != s.host_offer.authorization
        {
            return Err(ApiError::Unauthorized);
        }
        let Admission::Approved(permissions) = admission else {
            return Err(ApiError::Unauthorized);
        };
        let media = self
            .peers
            .get(&id)
            .and_then(|p| p.observed.as_ref())
            .filter(|(_, expires)| *expires > now)
            .map(|(p, _)| p.clone());
        if (permissions.needs_media() || tunnel.is_some()) && media.is_none() {
            return Err(ApiError::Unauthorized);
        }
        if let Some(tunnel) = tunnel {
            let record = self
                .sessions
                .get_mut(&credential.session)
                .ok_or(ApiError::Unauthorized)?;
            if record.tunnel.is_some_and(|existing| existing != tunnel) {
                return Err(ApiError::Unauthorized);
            }
            record.tunnel = Some(tunnel);
        }
        Ok((credential, permissions, media))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    fn register(
        directory: &mut Directory,
        store: &Store,
        name: &str,
    ) -> (DeviceDescriptor, Registration) {
        let key = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let identity = foldvia_transport::DeviceIdentity::generate().unwrap();
        let device = DeviceDescriptor {
            server: Some(store.server_id()),
            identity: DeviceId::of_key(&key.verifying_key()),
            signing_key: key.verifying_key().to_bytes(),
            noise: identity.public,
            name: name.into(),
            certificate: rand::random(),
            direct: Vec::new(),
            signature: Vec::new(),
        }
        .sign(&key)
        .unwrap();
        let challenge = directory
            .challenge(
                store.server_id(),
                ChallengeRequest {
                    device: device.identity,
                    signing_key: device.signing_key,
                    purpose: ProofPurpose::Register,
                },
                100,
            )
            .unwrap();
        let proof =
            DeviceProof::sign(challenge, ProofPurpose::Register, &device, None, &key).unwrap();
        let registration = directory
            .register(
                store.server_id(),
                RegisterDevice {
                    device: device.clone(),
                    proof,
                },
                100,
            )
            .unwrap();
        (device, registration)
    }
    #[test]
    fn only_managed_device_owner_can_observe_temporary_absence() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let account = store
            .create("offline-test", "offline-test-password")
            .unwrap();
        let login = store
            .issue_login(account, "offline-test".into(), 100)
            .unwrap();
        let mut directory = Directory::new(ServerLimits::default());
        let (host, _) = register(&mut directory, &store, "Host");
        let (controller, registration) = register(&mut directory, &store, "Controller");
        store.bind(&login.token, &controller, 100).unwrap();
        let mut request = JoinRequest {
            controller: registration.lease,
            account_token: login.token.clone(),
            target: JoinTarget::Managed {
                device: host.identity,
            },
            permissions: Permissions {
                files: true,
                ..Default::default()
            },
        };
        // Online existence is not disclosed to a non-owner.
        assert!(matches!(
            directory.join(&store, request.clone(), 100),
            Err(ApiError::Unauthorized)
        ));
        let host_login = store
            .issue_login(account, "offline-test".into(), 100)
            .unwrap();
        store.bind(&host_login.token, &host, 100).unwrap();
        directory.peers.remove(&host.identity);
        assert!(matches!(
            directory.join(&store, request.clone(), 100),
            Err(ApiError::Unavailable)
        ));
        request.target = JoinTarget::Managed {
            device: DeviceId::of_key(
                &ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng).verifying_key(),
            ),
        };
        assert!(matches!(
            directory.join(&store, request, 100),
            Err(ApiError::Unauthorized)
        ));
    }
    #[test]
    fn retired_registration_cannot_renew_and_account_revocation_takes_precedence() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let account = store
            .create("retired-test", "retired-test-password")
            .unwrap();
        let login = store
            .issue_login(account, "retired-test".into(), 100)
            .unwrap();
        let mut directory = Directory::new(ServerLimits {
            remote_sessions: 1,
            ..Default::default()
        });
        let (host_device, host) = register(&mut directory, &store, "Host");
        let (controller, registration) = register(&mut directory, &store, "Controller");
        store.bind(&login.token, &controller, 100).unwrap();
        let request = JoinRequest {
            controller: registration.lease,
            account_token: login.token.clone(),
            target: JoinTarget::Code {
                number: host.number,
                pin: host.pin,
            },
            permissions: Permissions {
                files: true,
                ..Default::default()
            },
        };
        let offer = directory.join(&store, request.clone(), 100).unwrap();
        let session = offer.authorization.grant.session;
        let credential = SessionCredential {
            session,
            role: SessionRole::Controller,
            secret: offer.relay_secret,
        };
        let deadline = directory.sessions[&session].until;
        // Exercise directory retirement independently of the signed-register
        // integration tests: only the current host generation is replaced.
        directory
            .peers
            .get_mut(&host_device.identity)
            .unwrap()
            .epoch = rand::random();
        assert!(matches!(
            directory.admission(&store, &credential, 101).unwrap(),
            Admission::RegistrationExpired
        ));
        assert!(matches!(
            directory.admission(&store, &credential, 102).unwrap(),
            Admission::RegistrationExpired
        ));
        assert_eq!(directory.sessions[&session].until, deadline);
        assert!(
            directory
                .consume(
                    &store,
                    &HostSessionRequest {
                        lease: host.lease,
                        session
                    },
                    102
                )
                .is_err()
        );
        assert!(
            matches!(directory.join(&store, request, 102), Err(ApiError::Busy)),
            "retired reasons remain globally bounded"
        );
        directory.finish(&store, &credential, 102).unwrap();
        assert!(
            matches!(
                directory.admission(&store, &credential, 103).unwrap(),
                Admission::RegistrationExpired
            ),
            "one endpoint finishing must not erase the other endpoint's authenticated registration-loss reason"
        );
        assert_eq!(directory.sessions[&session].until, deadline);
        store.logout(&login.token).unwrap();
        assert!(matches!(
            directory.admission(&store, &credential, 103).unwrap(),
            Admission::Expired
        ));
        assert!(directory.sessions.is_empty());
    }
    #[test]
    fn active_session_lease_renews_without_preserving_abandoned_sessions() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let verified = store.create("lease-test", "lease-test-password").unwrap();
        let login = store
            .issue_login(verified, "lease-test".into(), 100)
            .unwrap();
        let mut directory = Directory::new(ServerLimits::default());
        let (_, host) = register(&mut directory, &store, "Host");
        let (controller, registration) = register(&mut directory, &store, "Controller");
        store.bind(&login.token, &controller, 100).unwrap();
        let permissions = Permissions {
            files: true,
            ..Default::default()
        };
        let offer = directory
            .join(
                &store,
                JoinRequest {
                    controller: registration.lease.clone(),
                    account_token: login.token,
                    target: JoinTarget::Code {
                        number: host.number,
                        pin: host.pin,
                    },
                    permissions,
                },
                100,
            )
            .unwrap();
        let session = offer.authorization.grant.session;
        directory
            .decide(
                HostDecision {
                    lease: host.lease.clone(),
                    session,
                    permissions: Some(permissions),
                },
                100,
            )
            .unwrap();
        let request = HostSessionRequest {
            lease: host.lease.clone(),
            session,
        };
        use foldvia_protocol::network::{NetworkAction, NetworkHello, ObservedPath};
        for lease in [&host.lease, &registration.lease] {
            directory
                .observed(
                    lease,
                    ObservedPath {
                        reliable: "127.0.0.1:1234".parse().unwrap(),
                        media: "127.0.0.1:1235".parse().unwrap(),
                    },
                    100,
                )
                .unwrap();
        }
        let tunnel = SessionId::random();
        let mut attach = NetworkHello {
            lease: registration.lease.clone(),
            action: NetworkAction::Tunnel {
                session,
                role: SessionRole::Controller,
                secret: Some(offer.relay_secret.clone()),
                tunnel,
            },
            signature: vec![],
        };
        assert!(
            directory.relay_authority(&store, &attach, 100).is_err(),
            "standby cannot admit an unconsumed grant"
        );
        directory.consume(&store, &request, 100).unwrap();
        directory.relay_authority(&store, &attach, 100).unwrap();
        attach.lease = host.lease.clone();
        assert!(
            directory.relay_authority(&store, &attach, 100).is_err(),
            "role is bound to the current device lease"
        );
        attach.action = NetworkAction::Tunnel {
            session,
            role: SessionRole::Host,
            secret: None,
            tunnel,
        };
        directory.relay_authority(&store, &attach, 100).unwrap();
        attach.action = NetworkAction::Tunnel {
            session,
            role: SessionRole::Host,
            secret: None,
            tunnel: SessionId::random(),
        };
        assert!(
            directory.relay_authority(&store, &attach, 100).is_err(),
            "one logical grant owns one path set"
        );
        attach.lease = registration.lease.clone();
        attach.action = NetworkAction::Tunnel {
            session,
            role: SessionRole::Controller,
            secret: Some(Secret::random()),
            tunnel,
        };
        assert!(
            directory.relay_authority(&store, &attach, 100).is_err(),
            "a token digest is not the original capability"
        );
        assert!(
            directory.consume(&store, &request, 100).is_err(),
            "consumed grants remain single-use"
        );
        let credential = SessionCredential {
            session,
            role: SessionRole::Controller,
            secret: offer.relay_secret,
        };
        for now in [130, 160, 190, 220, 250] {
            directory.poll(&host.lease, now).unwrap();
            directory.poll(&registration.lease, now).unwrap();
            assert!(matches!(
                directory.admission(&store, &credential, now).unwrap(),
                Admission::Approved(_)
            ));
        }
        // Device presence continues; session-specific heartbeats have stopped.
        directory.poll(&host.lease, 280).unwrap();
        directory.poll(&registration.lease, 280).unwrap();
        assert!(matches!(
            directory.admission(&store, &credential, 296).unwrap(),
            Admission::Expired
        ));
        assert_eq!(directory.online(296), 2);
    }
    /// A host waiting on many controllers must see every request eventually. The
    /// poll reply is bounded by `MAX_CONTROL_BYTES` (and by the per-host session
    /// limit), but the bound must only delay the rest, never drop them.
    #[test]
    fn pending_offers_are_bounded_without_losing_any_request() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let mut directory = Directory::new(ServerLimits::default());
        let (_, host) = register(&mut directory, &store, "Host");
        let permissions = Permissions {
            files: true,
            ..Default::default()
        };
        // All eight legal requests must be delivered across bounded polls.
        const PENDING: usize = 8;
        let mut expected = HashSet::new();
        for index in 0..PENDING {
            // A login token belongs to exactly one device, so each requester is
            // its own account.
            let account = store
                .create(&format!("acct{index}"), "offer-batch-password")
                .unwrap();
            let login = store
                .issue_login(account, format!("acct{index}"), 100)
                .unwrap();
            let (controller, registration) = register(&mut directory, &store, &format!("c{index}"));
            store
                .bind(&login.token, &controller, 100)
                .unwrap_or_else(|error| panic!("bind {index} failed: {error:?}"));
            let offer = directory
                .join(
                    &store,
                    JoinRequest {
                        controller: registration.lease.clone(),
                        account_token: login.token.clone(),
                        target: JoinTarget::Code {
                            number: host.number.clone(),
                            pin: host.pin.clone(),
                        },
                        permissions,
                    },
                    100,
                )
                .unwrap_or_else(|error| panic!("join {index} failed: {error:?}"));
            expected.insert(offer.authorization.grant.session);
        }
        let mut seen = HashSet::new();
        for _ in 0..PENDING {
            let page = directory.poll(&host.lease, 100).unwrap();
            let wire = serde_json::to_vec(&page).unwrap();
            assert!(wire.len() <= foldvia_protocol::MAX_CONTROL_BYTES);
            let page: HostQueue = serde_json::from_slice(&wire).unwrap();
            assert!(!page.offers.is_empty());
            seen.extend(page.offers.iter().map(|o| o.authorization.grant.session));
            if seen.len() == PENDING {
                break;
            }
        }
        assert_eq!(seen, expected);
    }
    /// Approving at the end of the authorization window produced a 204 that the
    /// controller could never use: the signed grant already expired.
    #[test]
    fn approval_inside_the_last_lease_second_is_retryable_not_successful() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let verified = store.create("late-approval", "late-approval-pass").unwrap();
        let login = store
            .issue_login(verified, "late-approval".into(), 100)
            .unwrap();
        let mut directory = Directory::new(ServerLimits::default());
        let (_, host) = register(&mut directory, &store, "Host");
        let (controller, registration) = register(&mut directory, &store, "Controller");
        store.bind(&login.token, &controller, 100).unwrap();
        let permissions = Permissions {
            files: true,
            ..Default::default()
        };
        let offer = directory
            .join(
                &store,
                JoinRequest {
                    controller: registration.lease.clone(),
                    account_token: login.token,
                    target: JoinTarget::Code {
                        number: host.number.clone(),
                        pin: host.pin.clone(),
                    },
                    permissions,
                },
                100,
            )
            .unwrap();
        let session = offer.authorization.grant.session;
        let late = 100 + foldvia_protocol::AUTHORIZATION_SECONDS
            - foldvia_protocol::SESSION_LEASE_SECONDS
            + 1;
        // Keep both leases alive while the authorization window runs down.
        directory.poll(&host.lease, 140).unwrap();
        directory.poll(&registration.lease, 140).unwrap();
        assert!(
            directory.poll(&host.lease, late).unwrap().offers.is_empty(),
            "a request that cannot open a session is not offered"
        );
        let decision = directory.decide(
            HostDecision {
                lease: host.lease.clone(),
                session,
                permissions: Some(permissions),
            },
            late,
        );
        assert!(
            matches!(decision, Err(ApiError::Unavailable)),
            "late approval must ask the controller to try again: {decision:?}"
        );
    }
    /// Unbinding a device from its account used to leave it online: it kept its
    /// code, kept polling and kept occupying an `online_devices` slot.
    #[test]
    fn removed_device_leaves_no_live_directory_state() {
        let store =
            Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        let verified = store.create("unbind", "unbind-password").unwrap();
        let login = store.issue_login(verified, "unbind".into(), 100).unwrap();
        let mut directory = Directory::new(ServerLimits::default());
        let (host, registration) = register(&mut directory, &store, "Host");
        let (controller, controller_registration) = register(&mut directory, &store, "Controller");
        store.bind(&login.token, &controller, 100).unwrap();
        let permissions = Permissions {
            files: true,
            ..Default::default()
        };
        directory
            .join(
                &store,
                JoinRequest {
                    controller: controller_registration.lease.clone(),
                    account_token: login.token,
                    target: JoinTarget::Code {
                        number: registration.number.clone(),
                        pin: registration.pin.clone(),
                    },
                    permissions,
                },
                100,
            )
            .unwrap();
        assert_eq!(directory.online(100), 2);
        directory.forget(controller.identity);
        assert_eq!(directory.online(100), 1, "presence is released");
        assert!(
            directory.sessions.is_empty(),
            "sessions naming the removed device are dropped"
        );
        assert!(
            directory.poll(&controller_registration.lease, 100).is_err(),
            "a removed device can no longer poll"
        );
        assert!(directory.poll(&registration.lease, 100).is_ok());
        assert!(directory.peers.contains_key(&host.identity));
    }
}
