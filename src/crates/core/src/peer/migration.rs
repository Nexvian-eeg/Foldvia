//! One authorized logical connection retains its QUIC/Noise state while its
//! native UDP carrier validates, upgrades and retires physical paths.
use super::*;
use foldvia_protocol::network::*;
use foldvia_transport::paths::{Paths, Proxy};
use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize)]
struct Hello {
    adaptive: bool,
    tunnel: SessionId,
    master: Secret,
    certificate: [u8; 32],
    candidates: Vec<SocketAddr>,
}
pub(super) struct Migrating {
    runtime: tokio::runtime::Handle,
    pub(super) paths: Paths,
    _endpoint: quinn::Endpoint,
    standby: Option<quinn::Connection>,
    _streams: Option<(quinn::SendStream, quinn::RecvStream)>,
}
impl Drop for Migrating {
    fn drop(&mut self) {
        let mut completed = self.paths.completion();
        let standby = self.standby.take();
        let streams = self._streams.take();
        self.runtime.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                while !*completed.borrow_and_update() {
                    if completed.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            if let Some(standby) = standby {
                standby.close(0u32.into(), b"logical session released");
            }
            drop(streams);
        });
    }
}
impl PeerNode {
    pub(super) async fn migrate(
        &self,
        mut peer: ConnectedPeer,
        secret: Option<Secret>,
    ) -> Result<ConnectedPeer, PeerError> {
        if !self.api.has_network() {
            return Ok(peer);
        }
        let role = peer.role();
        let permissions = peer.permissions();
        let initial = peer.route();
        tracing::debug!(?role, "binding stable session carrier");
        let network = match self.observed().await {
            Ok(path) => Some(path),
            Err(error) if error.path_unavailable() => None,
            Err(error) => return Err(error),
        };
        let proxy = Proxy::bind()?;
        let endpoint = proxy.endpoint.clone();
        let mut control = peer.take_control()?;
        let mut local = self
            .descriptor
            .direct
            .iter()
            .map(|p| p.media)
            .collect::<Vec<_>>();
        if let Some(path) = network.as_ref().and_then(|network| network.local.as_ref())
            && !local.contains(&path.media)
        {
            local.push(path.media)
        }
        let mut hello = Hello {
            adaptive: network.is_some(),
            tunnel: SessionId::random(),
            master: Secret::random(),
            certificate: proxy.certificate,
            candidates: local,
        };
        let remote: Hello = if role == SessionRole::Controller {
            control.sender.send_json(&hello).await?;
            control.receiver.receive_json().await?
        } else {
            let remote: Hello = control.receiver.receive_json().await?;
            hello.tunnel = remote.tunnel;
            hello.master = remote.master.clone();
            control.sender.send_json(&hello).await?;
            remote
        };
        tracing::debug!(?role, "carrier bootstrap exchanged");
        if hello.tunnel != remote.tunnel
            || hello.master.0 != remote.master.0
            || remote.candidates.len() > 16
        {
            return Err(PeerError::Authorization);
        }
        // Both ends exchange this decision on the original authenticated control
        // stream. A blocked server UDP socket must not break an otherwise valid
        // direct or reliable-only connection, or leave a bootstrap message for
        // the application to mistake for a media command.
        if !hello.adaptive || !remote.adaptive {
            peer.control = Some(control);
            return Ok(peer);
        }
        let network = network.ok_or(PeerError::Unreachable)?;
        let mut candidates = Vec::new();
        for address in remote.candidates {
            let address = transport::canonical_address(address);
            if address.ip().is_unspecified() || address.ip().is_multicast() || address.port() == 0 {
                return Err(PeerError::Authorization);
            }
            // A peer's link-local scope is its interface index, not ours.
            let addresses = if let SocketAddr::V6(remote) = address
                && remote.ip().is_unicast_link_local()
            {
                self.descriptor
                    .direct
                    .iter()
                    .filter_map(|local| {
                        if let SocketAddr::V6(local) = local.media
                            && local.ip().is_unicast_link_local()
                            && local.scope_id() != 0
                        {
                            let mut scoped = remote;
                            scoped.set_scope_id(local.scope_id());
                            Some(SocketAddr::V6(scoped))
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![address]
            };
            for address in addresses {
                if candidates.len() < 15 && !candidates.iter().any(|(a, _)| *a == address) {
                    let private = match address.ip() {
                        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
                        IpAddr::V6(ip) => {
                            ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local()
                        }
                    };
                    candidates.push((address, if private { Route::Lan } else { Route::Peer }));
                }
            }
        }

        if initial != Route::Relay {
            let selected = peer
                .media
                .as_ref()
                .and_then(|link| link.current_destination().ok());
            if let Some((_, route)) = candidates.iter_mut().find(|(a, _)| {
                selected.map_or_else(
                    || {
                        a.ip()
                            == transport::canonical_address(peer.connection.remote_address()).ip()
                    },
                    |selected| *a == selected,
                )
            }) {
                *route = initial;
            }
        }
        candidates.sort_by_key(|(_, route)| if *route == Route::Lan { 0 } else { 1 });
        candidates.push((network.media, Route::Relay));
        let standby = self
            .io
            .connect(network.reliable, network.certificate)
            .await?;
        let pending = PendingConnection(Some(standby.clone()));
        let (mut tx, mut rx) = standby
            .open_bi()
            .await
            .map_err(|e| TransportError::Connection(e.to_string()))?;
        transport::write_control(
            &mut tx,
            &self.profile.network_hello(
                &standby,
                self.lease.clone(),
                NetworkAction::Tunnel {
                    session: peer.session,
                    role,
                    secret,
                    tunnel: hello.tunnel,
                },
            )?,
        )
        .await?;
        let ready: RelayReady = transport::read_control(&mut rx).await?;
        tracing::debug!(?role, "carrier standby authorized");
        if ready.session != hello.tunnel {
            return Err(PeerError::Authorization);
        }
        let link = Arc::new(
            self.media
                .attach(
                    hello.tunnel,
                    network.media,
                    Zeroizing::new(hello.master.0),
                    if role == SessionRole::Host {
                        Role::Host
                    } else {
                        Role::Controller
                    },
                )?
                .with_relay_auth(ready.send_key),
        );
        let incoming = link.take_receiver()?;
        let address = proxy.address()?;
        let termination = Arc::new(LocalTermination::default());
        let remote_end = termination.clone();
        let (paths, incoming) = proxy.start(
            link.clone(),
            incoming,
            candidates,
            initial,
            permissions,
            Arc::new(move |restore| remote_end.remote_end(restore)),
        )?;
        let connection = if role == SessionRole::Controller {
            endpoint
                .connect_with(
                    transport::client_config(remote.certificate)?,
                    address,
                    "remotelink",
                )
                .map_err(|e| TransportError::Connection(e.to_string()))?
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?
        } else {
            endpoint
                .accept()
                .await
                .ok_or(PeerError::Unreachable)?
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?
        };
        let (send, receive) = if role == SessionRole::Controller {
            connection
                .open_bi()
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?
        } else {
            connection
                .accept_bi()
                .await
                .map_err(|e| TransportError::Connection(e.to_string()))?
        };
        let grant = peer.streams.grant();
        let reliable = records::handshake(
            send,
            receive,
            self.profile.noise(),
            &grant,
            role,
            permissions,
            StreamPurpose::Control,
        )
        .await?;
        tracing::debug!(?role, "stable QUIC and Noise authenticated");
        link.bind_control(&connection)?;
        let remote_name = peer.remote_name.clone();
        let streams = crate::streams::ReliableStreams::new(
            connection.clone(),
            self.profile.clone(),
            self.descriptor.clone(),
            grant,
            role,
            permissions,
            termination.clone(),
        );
        pending.commit();
        let session = peer.session;
        drop(control);
        drop(peer);
        Ok(ConnectedPeer {
            connection,
            control: Some(reliable),
            media: permissions.needs_media().then_some(link.clone()),
            incoming: permissions.needs_media().then_some(incoming),
            session,
            streams,
            remote_name,
            supervisor: None,
            route: initial,
            termination,
            migration: Some(Migrating {
                runtime: tokio::runtime::Handle::current(),
                paths,
                _endpoint: endpoint,
                standby: Some(standby),
                _streams: Some((tx, rx)),
            }),
        })
    }
}
