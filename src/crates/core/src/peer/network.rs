use super::*;
use foldvia_protocol::network::*;
use tokio::sync::watch;
#[derive(Clone)]
pub(super) struct NetworkPath {
    pub local: Option<ObservedPath>,
    pub reliable: SocketAddr,
    pub media: SocketAddr,
    pub certificate: [u8; 32],
}
pub(super) struct NetworkLink {
    state: watch::Receiver<Option<Result<NetworkPath, ObservationFailure>>>,
    worker: tokio::task::JoinHandle<()>,
}
#[derive(Clone)]
enum ObservationFailure {
    Unavailable,
    Rejected(String),
}
impl ObservationFailure {
    fn into_peer(self) -> PeerError {
        match self {
            Self::Unavailable => PeerError::Unreachable,
            Self::Rejected(message) => PeerError::NetworkRejected(message),
        }
    }
}
impl NetworkLink {
    pub fn shutdown(&self) {
        self.worker.abort();
    }
    pub fn start(io: Arc<LocalEndpoint>, api: ServiceClient, lease: DeviceLease) -> Self {
        let (tx, state) = watch::channel(None);
        let worker = tokio::spawn(async move {
            loop {
                let result: Result<(), PeerError> = async {
                    let mut last = PeerError::Unreachable;
                    let mut server = None;
                    for (reliable, media, certificate) in api.network_addresses().await? {
                        match io.connect(reliable, certificate).await {
                            Ok(connection) => {
                                server = Some((connection, reliable, media, certificate));
                                break;
                            }
                            Err(error) if error.path_unavailable() => last = error,
                            Err(error) => return Err(error),
                        }
                    }
                    let (connection, reliable, media, certificate) = server.ok_or(last)?;
                    let _pending = PendingConnection(Some(connection.clone()));
                    let exchange: Result<(), PeerError> = async {
                        let (mut send, mut receive) = connection.open_bi().await
                            .map_err(|e| TransportError::Connection(e.to_string()))?;
                        transport::write_control(&mut send, &io.profile.network_hello(
                            &connection, lease.clone(), NetworkAction::Observe,
                        )?).await?;
                        loop {
                            let observation: Observation = tokio::time::timeout(
                                Duration::from_secs(5), transport::read_control(&mut receive),
                            ).await.map_err(|_| PeerError::Deadline)??;
                            let local = match io.media.observe(media, &observation.ticket).await {
                                Ok(observed) => Some(ObservedPath { reliable: observation.reliable, media: observed }),
                                Err(error) => {
                                    tracing::warn!(%error, "Native UDP observation failed; media routes are unavailable");
                                    None
                                }
                            };
                            tx.send_replace(Some(Ok(NetworkPath {local, reliable, media, certificate})));
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs(20)) => {},
                                _ = connection.closed() => return Err(PeerError::Authorization),
                            }
                            transport::write_control(&mut send, &true).await?;
                        }
                    }.await;
                    // Stream errors retain no Quinn close code. Inspect the
                    // original connection before its guard closes it, so a real
                    // timeout remains retryable whichever select branch won.
                    if connection.close_reason().as_ref().is_some_and(transport::network_interruption) {
                        Err(PeerError::Unreachable)
                    } else {
                        exchange
                    }
                }.await;
                let error = result.unwrap_err();
                tracing::warn!(%error,"NAT observation unavailable");
                let unavailable = error.path_unavailable()
                    || matches!(&error,PeerError::Service(error) if error.unavailable());
                let failure = if unavailable {
                    ObservationFailure::Unavailable
                } else {
                    ObservationFailure::Rejected(error.to_string())
                };
                tx.send_replace(Some(Err(failure)));
                if !unavailable {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
        Self { state, worker }
    }
    pub async fn path(&self) -> Result<NetworkPath, PeerError> {
        let mut state = self.state.clone();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Some(value) = state.borrow_and_update().clone() {
                    return value.map_err(ObservationFailure::into_peer);
                }
                state.changed().await.map_err(|_| PeerError::Unreachable)?;
            }
        })
        .await
        .map_err(|_| PeerError::Deadline)?
    }
}
impl Drop for NetworkLink {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
impl PeerNode {
    pub(super) async fn observed(&self) -> Result<NetworkPath, PeerError> {
        let path = self
            .network
            .as_ref()
            .ok_or(PeerError::Unreachable)?
            .path()
            .await?;
        if path.local.is_none() {
            return Err(PeerError::Unreachable);
        }
        Ok(path)
    }
    pub async fn connect_relay(
        &self,
        offer: &SessionOffer,
        permissions: Permissions,
        role: SessionRole,
    ) -> Result<ConnectedPeer, PeerError> {
        let grant = offer
            .verify(self.api.signing_key(), self.api.server(), now())
            .map_err(|_| PeerError::Authorization)?;
        let expected = match role {
            SessionRole::Host => (
                grant.grant().host,
                grant.grant().host_epoch,
                grant.grant().host_noise,
            ),
            SessionRole::Controller => (
                grant.grant().controller,
                grant.grant().controller_epoch,
                grant.grant().controller_noise,
            ),
        };
        if expected
            != (
                self.descriptor.identity,
                self.lease.epoch,
                self.profile.noise_key(),
            )
        {
            return Err(PeerError::Authorization);
        }
        let network = self
            .network
            .as_ref()
            .ok_or(PeerError::Unreachable)?
            .path()
            .await?;
        if permissions.needs_media() && network.local.is_none() {
            return Err(PeerError::Unreachable);
        }
        let connection = self
            .io
            .connect(network.reliable, network.certificate)
            .await?;
        let pending = PendingConnection(Some(connection.clone()));
        let handshake = async {
            let (mut tx, mut rx) = connection
                .open_bi()
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?;
            transport::write_control(
                &mut tx,
                &self.profile.network_hello(
                    &connection,
                    self.lease.clone(),
                    NetworkAction::Relay {
                        offer: Box::new(offer.clone()),
                        role,
                    },
                )?,
            )
            .await?;
            let ready: RelayReady = transport::read_control(&mut rx).await?;
            if ready.session != grant.grant().session {
                return Err(PeerError::Authorization);
            }
            let id = grant.grant().session;
            let peer = match role {
                SessionRole::Controller => {
                    self.io
                        .controller_session(
                            connection.clone(),
                            (tx, rx),
                            SessionContext {
                                grant,
                                permissions,
                                remote: offer.host.clone(),
                            },
                            Route::Relay,
                            permissions.needs_media().then_some(MediaPath {
                                local: network.media,
                                remote: network.media,
                            }),
                            Some(ready.send_key),
                        )
                        .await?
                }
                SessionRole::Host => {
                    if !matches!(self.api.host_admission(&self.lease,id).await?,Admission::Approved(p) if p==permissions)
                    {
                        return Err(PeerError::Authorization);
                    }
                    self.io
                        .host_session(
                            connection.clone(),
                            (tx, rx),
                            SessionContext {
                                grant,
                                permissions,
                                remote: offer.controller.clone(),
                            },
                            Some(ready.send_key),
                            |route, _| async move {
                                if route != Route::Relay {
                                    return Err(PeerError::Authorization);
                                }
                                Ok(permissions.needs_media().then_some(MediaPath {
                                    local: network.media,
                                    remote: network.media,
                                }))
                            },
                            || async {
                                if self.api.consume(&self.lease, id).await? != permissions {
                                    return Err(PeerError::Authorization);
                                }
                                Ok(())
                            },
                        )
                        .await?
                }
            };
            Ok::<_, PeerError>(peer)
        };
        let peer = tokio::time::timeout(Duration::from_secs(15), handshake)
            .await
            .map_err(|_| PeerError::Deadline)??;
        let mut peer = tokio::time::timeout(
            Duration::from_secs(15),
            self.migrate(
                peer,
                (role == SessionRole::Controller).then(|| offer.relay_secret.clone()),
            ),
        )
        .await
        .map_err(|_| PeerError::Deadline)??;
        peer.supervisor = Some(self.supervise(
            &peer,
            (role == SessionRole::Controller).then(|| offer.relay_secret.clone()),
        ));
        pending.commit();
        Ok(peer)
    }
}
