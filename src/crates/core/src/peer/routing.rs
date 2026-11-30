//! One decision owner for both transport planes. Authentication failures never
//! become a reason to try another route or server.
use super::*;
use crate::{Decision, Failure, SessionMachine};
use foldvia_protocol::network::*;
impl PeerNode {
    pub async fn connect_auto(
        &self,
        offer: &SessionOffer,
        permissions: Permissions,
    ) -> Result<ConnectedPeer, PeerError> {
        let verified = offer
            .verify(self.api.signing_key(), self.api.server(), now())
            .map_err(|_| PeerError::Authorization)?;
        let mut state = SessionMachine::new(offer.host.identity);
        let generation = state
            .begin(Some(self.api.server()))
            .map_err(|_| PeerError::Authorization)?;
        state
            .authorized(generation, &verified)
            .map_err(|_| PeerError::Authorization)?;
        let credential = SessionCredential {
            session: verified.grant().session,
            role: SessionRole::Controller,
            secret: offer.relay_secret.clone(),
        };
        let mut route = Route::Lan;
        loop {
            let result = match route {
                Route::Lan => {
                    let candidates = self.lan_candidates(offer);
                    self.candidates(offer, permissions, candidates, route).await
                }
                Route::Peer => {
                    let observed = self.observed().await;
                    match observed {
                        Ok(_) => {
                            let plan = self.plan(&credential, Route::Peer).await?;
                            let mut candidates = plan
                                .host
                                .map(|p| PeerAddress {
                                    reliable: p.reliable,
                                    media: p.media,
                                })
                                .into_iter()
                                .collect::<Vec<_>>();
                            candidates.extend(
                                offer
                                    .host
                                    .direct
                                    .iter()
                                    .filter(|p| !private(p.reliable.ip()))
                                    .cloned(),
                            );
                            self.candidates(offer, permissions, candidates, route).await
                        }
                        Err(e) => Err(e),
                    }
                }
                Route::Relay => {
                    self.plan(&credential, Route::Relay).await?;
                    self.connect_relay(offer, permissions, SessionRole::Controller)
                        .await
                }
            };
            match result {
                Ok(peer) => {
                    state
                        .authenticated(generation)
                        .map_err(|_| PeerError::Authorization)?;
                    state
                        .consent(generation, Some(peer.permissions()))
                        .map_err(|_| PeerError::Authorization)?;
                    return Ok(peer);
                }
                Err(error) if error.path_unavailable() => {
                    match state
                        .failed(generation, Failure::Unreachable)
                        .map_err(|_| PeerError::Authorization)?
                    {
                        Decision::Dial(next) => route = next,
                        _ => return Err(PeerError::Unreachable),
                    }
                }
                Err(error) => {
                    let _ = state.failed(generation, Failure::Identity);
                    return Err(error);
                }
            }
        }
    }
    fn lan_candidates(&self, offer: &SessionOffer) -> Vec<PeerAddress> {
        let mut candidates = Vec::new();
        for peer in offer
            .host
            .direct
            .iter()
            .filter(|p| private(p.reliable.ip()))
        {
            if let SocketAddr::V6(remote) = peer.reliable
                && remote.ip().is_unicast_link_local()
            {
                // A peer's zone number identifies its interface, never ours.
                for local in &self.descriptor.direct {
                    if let SocketAddr::V6(local) = local.reliable
                        && local.ip().is_unicast_link_local()
                        && local.scope_id() != 0
                    {
                        let mut candidate = peer.clone();
                        if let SocketAddr::V6(address) = &mut candidate.reliable {
                            address.set_scope_id(local.scope_id());
                        }
                        if let SocketAddr::V6(address) = &mut candidate.media {
                            address.set_scope_id(local.scope_id());
                        }
                        if !candidates.contains(&candidate) {
                            candidates.push(candidate);
                        }
                    }
                }
            } else if !candidates.contains(peer) {
                candidates.push(peer.clone());
            }
        }
        candidates.sort_by_key(|p| match p.reliable.ip() {
            IpAddr::V4(_) => 0,
            IpAddr::V6(ip) if ip.is_unicast_link_local() => 2,
            IpAddr::V6(_) => 1,
        });
        candidates
    }
    async fn candidates(
        &self,
        offer: &SessionOffer,
        permissions: Permissions,
        candidates: Vec<PeerAddress>,
        route: Route,
    ) -> Result<ConnectedPeer, PeerError> {
        let grant = self.controller_grant(offer)?;
        tokio::time::timeout(Duration::from_secs(6), async {
            let mut candidates = candidates.into_iter().peekable();
            let mut dialing = tokio::task::JoinSet::new();
            let mut next = tokio::time::Instant::now();
            while candidates.peek().is_some() || !dialing.is_empty() {
                tokio::select! {
                    // Race only pinned QUIC setup, never consent/Noise/commit.
                    // Descriptor bounds cap candidates; returned/dropped guards
                    // close every losing or cancelled connection.
                    _ = tokio::time::sleep_until(next), if candidates.peek().is_some() => {
                        let candidate = candidates.next().ok_or(PeerError::Unreachable)?;
                        let io = self.io.clone();
                        let certificate = offer.host.certificate;
                        dialing.spawn(async move {
                            let connection = io.connect(candidate.reliable, certificate).await.map(|connection| PendingConnection(Some(connection)));
                            (candidate, connection)
                        });
                        next = tokio::time::Instant::now() + Duration::from_millis(250);
                    },
                    result = dialing.join_next(), if !dialing.is_empty() => {
                        let (candidate, connection) = result.ok_or(PeerError::Unreachable)?.map_err(|_| PeerError::Authorization)?;
                        let result = match connection {
                            Ok(connection) => self.connect_established(connection, offer, &grant, permissions, &candidate, route).await,
                            Err(error) => Err(error),
                        };
                        match result {
                            Ok(peer) => return Ok(peer),
                            Err(error) if error.path_unavailable() => { next = tokio::time::Instant::now(); },
                            Err(error) => return Err(error),
                        }
                    },
                }
            }
            Err(PeerError::Unreachable)
        })
        .await
        .unwrap_or(Err(PeerError::Deadline))
    }
    async fn plan(
        &self,
        credential: &SessionCredential,
        route: Route,
    ) -> Result<PathPlan, PeerError> {
        let request = RouteRequest {
            credential: credential.clone(),
            route,
        };
        let mut plan: PathPlan = self.api.post("session/route", &request).await?;
        if route == Route::Peer && plan.host.is_none() {
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(250)).await;
                plan = self.api.post("session/route", &request).await?;
                if plan.host.is_some() {
                    break;
                }
            }
        }
        Ok(plan)
    }
    pub async fn punch(&self, offer: &SessionOffer, path: &ObservedPath) -> Result<(), PeerError> {
        let grant = offer
            .verify(self.api.signing_key(), self.api.server(), now())
            .map_err(|_| PeerError::Authorization)?;
        if grant.grant().host != self.descriptor.identity
            || grant.grant().host_epoch != self.lease.epoch
        {
            return Err(PeerError::Authorization);
        }
        let connection = self
            .io
            .connect(path.reliable, offer.controller.certificate)
            .await?;
        let _pending = PendingConnection(Some(connection.clone()));
        let exchange = async {
            let (mut tx, mut rx) = connection
                .open_bi()
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?;
            let hello = self.profile.punch_hello(
                &connection,
                offer.authorization.clone(),
                self.descriptor.clone(),
            )?;
            transport::write_control(&mut tx, &ConnectHello::Punch(hello)).await?;
            let accepted: bool = transport::read_control(&mut rx).await?;
            if !accepted {
                return Err(PeerError::Authorization);
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(3), exchange)
            .await
            .map_err(|_| PeerError::Deadline)?
    }
    pub(super) fn verify_punch(
        &self,
        connection: &quinn::Connection,
        hello: &PunchHello,
    ) -> Result<(), PeerError> {
        let grant = hello
            .authorization
            .verify(
                self.api.signing_key(),
                self.api.server(),
                hello.authorization.grant.host,
                self.descriptor.identity,
                now(),
            )
            .map_err(|_| PeerError::Authorization)?;
        let grant = grant.grant();
        hello
            .peer
            .verify_server(self.api.server())
            .map_err(|_| PeerError::Authorization)?;
        if grant.controller_epoch != self.lease.epoch
            || grant.controller_noise != self.descriptor.noise
            || grant.host != hello.peer.identity
            || grant.host_noise != hello.peer.noise
        {
            return Err(PeerError::Authorization);
        }
        let mut exporter = [0; 32];
        connection
            .export_keying_material(&mut exporter, b"RemoteLink peer punch v4", b"")
            .map_err(|_| PeerError::Authorization)?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(&hello.peer.signing_key)
            .map_err(|_| PeerError::Authorization)?;
        key.verify_strict(
            &hello
                .signing_bytes(&exporter)
                .map_err(|_| PeerError::Authorization)?,
            &ed25519_dalek::Signature::from_slice(&hello.signature)
                .map_err(|_| PeerError::Authorization)?,
        )
        .map_err(|_| PeerError::Authorization)
    }
}
fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local(),
    }
}
