//! Shared physical endpoint and approved-session handshake. Authority/consent
//! stay with the server or LAN owner; media/control never choose their own path.
use super::*;
use foldvia_protocol::Route;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::future::Future;

pub struct LocalEndpoint {
    pub descriptor: DeviceDescriptor,
    pub(crate) profile: Arc<DeviceProfile>,
    pub(crate) endpoint: quinn::Endpoint,
    pub(crate) media: MediaHub,
    advertised_media: Option<SocketAddr>,
}
pub(crate) struct SessionContext {
    pub grant: VerifiedGrant,
    pub permissions: Permissions,
    pub remote: DeviceDescriptor,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct MediaPath {
    pub local: SocketAddr,
    pub remote: SocketAddr,
}
#[derive(Serialize, Deserialize)]
struct Setup {
    route: Route,
    media: Option<MediaSetup>,
}
#[derive(Serialize, Deserialize)]
enum SetupResult {
    Ready(Route),
    Unavailable,
}
#[derive(Serialize, Deserialize)]
struct MediaSetup {
    target: MediaTarget,
    master: Secret,
}
#[derive(Serialize, Deserialize)]
enum MediaTarget {
    Direct(MediaPath),
    Relay,
}
impl LocalEndpoint {
    pub(crate) fn bind(
        profile: DeviceProfile,
        name: String,
        bind: SocketAddr,
    ) -> Result<Arc<Self>, PeerError> {
        Self::bind_advertised(profile, name, bind, None)
    }
    /// `advertised_media` separates the media socket published in the device
    /// descriptor from the local one. A port forwarder or test shaping proxy
    /// must deliver that published address to the local media socket.
    pub(crate) fn bind_advertised(
        profile: DeviceProfile,
        name: String,
        bind: SocketAddr,
        advertised_media: Option<SocketAddr>,
    ) -> Result<Arc<Self>, PeerError> {
        let identity = QuicIdentity::generate()?;
        let fingerprint = identity.fingerprint();
        let endpoint = transport::listen(bind, identity)?;
        let media = MediaHub::bind(SocketAddr::new(bind.ip(), 0))?;
        let reliable_port = endpoint.local_addr()?.port();
        let media_port = media.local_addr()?.port();
        let advertised_media = advertised_media.map(transport::canonical_address);
        let mut direct = if bind.ip().is_loopback() {
            vec![PeerAddress {
                reliable: SocketAddr::new(bind.ip(), reliable_port),
                media: SocketAddr::new(bind.ip(), media_port),
            }]
        } else {
            let mut peers = Vec::new();
            for interface in if_addrs::get_if_addrs()? {
                let ip = interface.ip();
                if ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || bind.is_ipv4() && ip.is_ipv6()
                {
                    continue;
                }
                let address = |port| match ip {
                    IpAddr::V6(v6) if v6.is_unicast_link_local() => {
                        SocketAddr::V6(SocketAddrV6::new(v6, port, 0, interface.index.unwrap_or(0)))
                    }
                    _ => SocketAddr::new(ip, port),
                };
                let peer = PeerAddress {
                    reliable: address(reliable_port),
                    media: address(media_port),
                };
                if !peers.contains(&peer) {
                    peers.push(peer);
                }
                if peers.len() == 8 {
                    break;
                }
            }
            peers
        };
        if let Some(media) = advertised_media {
            for peer in &mut direct {
                peer.media = media;
            }
        }
        let descriptor = profile.descriptor(name, fingerprint, direct)?;
        Ok(Arc::new(Self {
            descriptor,
            profile: Arc::new(profile),
            endpoint,
            media,
            advertised_media,
        }))
    }
    /// Local native-UDP socket that actually sends and receives media packets.
    /// With an advertised address, a forwarder must map it to this socket.
    pub fn media_address(&self) -> Result<SocketAddr, TransportError> {
        self.media.local_addr()
    }
    pub(crate) fn local_media(
        &self,
        connection: &quinn::Connection,
    ) -> Result<SocketAddr, PeerError> {
        if let Some(media) = self.advertised_media {
            return Ok(media);
        }
        // Quinn exposes dst_ip for incoming connections only. For an outgoing
        // wildcard endpoint, ask the OS routing table without sending a packet.
        let bound = self.endpoint.local_addr()?;
        let ip = match connection.local_ip() {
            Some(ip) => ip,
            None if !bound.ip().is_unspecified() => bound.ip(),
            None => {
                let remote = transport::canonical_address(connection.remote_address());
                let bind: SocketAddr = if remote.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                }
                .parse()
                .map_err(|_| PeerError::Unreachable)?;
                let socket = std::net::UdpSocket::bind(bind).map_err(|_| PeerError::Unreachable)?;
                socket.connect(remote).map_err(|_| PeerError::Unreachable)?;
                socket.local_addr()?.ip()
            }
        };
        Ok(transport::canonical_address(SocketAddr::new(
            ip,
            self.media.local_addr()?.port(),
        )))
    }
    pub(crate) fn direct_media(
        &self,
        connection: &quinn::Connection,
        remote_port: u16,
    ) -> Result<MediaPath, PeerError> {
        let mut remote = connection.remote_address();
        remote.set_port(remote_port);
        Ok(MediaPath {
            local: self.local_media(connection)?,
            remote: transport::canonical_address(remote),
        })
    }
    pub(crate) fn shutdown(&self) {
        self.endpoint.close(0u32.into(), b"scope closed");
        self.media.shutdown();
    }
    pub(crate) async fn connect(
        &self,
        address: SocketAddr,
        certificate: [u8; 32],
    ) -> Result<quinn::Connection, PeerError> {
        let local = self.endpoint.local_addr()?;
        let address = transport::canonical_address(address);
        if local.is_ipv4() && address.is_ipv6()
            || local.is_ipv6() && !local.ip().is_unspecified() && address.is_ipv4()
        {
            return Err(PeerError::Unreachable);
        }
        let config = transport::client_config(certificate)?;
        let remote = transport::socket_destination(local, address);
        let connecting = self
            .endpoint
            .connect_with(config, remote, "remotelink")
            .map_err(|e| TransportError::Connection(e.to_string()))?;
        tokio::time::timeout(Duration::from_secs(3), connecting)
            .await
            .map_err(|_| PeerError::Unreachable)?
            .map_err(|e| match e {
                quinn::ConnectionError::TimedOut | quinn::ConnectionError::Reset => {
                    PeerError::Unreachable
                }
                _ => PeerError::Transport(TransportError::Authentication),
            })
    }
    fn peer(
        &self,
        connection: quinn::Connection,
        control: SecureStream,
        media: Option<(Arc<MediaLink>, MediaInbox)>,
        context: SessionContext,
        role: SessionRole,
        route: Route,
    ) -> Result<ConnectedPeer, PeerError> {
        let session = context.grant.grant().session;
        let (media, incoming) = media.unzip();
        if let Some(link) = &media {
            link.bind_control(&connection)?;
        }
        let termination = Arc::new(super::LocalTermination::default());
        Ok(ConnectedPeer {
            migration: None,
            streams: crate::streams::ReliableStreams::new(
                connection.clone(),
                self.profile.clone(),
                self.descriptor.clone(),
                context.grant,
                role,
                context.permissions,
                termination.clone(),
            ),
            connection,
            control: Some(control),
            media,
            incoming,
            session,
            remote_name: context.remote.name,
            supervisor: None,
            route,
            termination,
        })
    }
    pub(crate) async fn controller_session(
        &self,
        connection: quinn::Connection,
        stream: (quinn::SendStream, quinn::RecvStream),
        context: SessionContext,
        route: Route,
        path: Option<MediaPath>,
        relay_auth: Option<Secret>,
    ) -> Result<ConnectedPeer, PeerError> {
        if (route == Route::Relay) != relay_auth.is_some() {
            return Err(PeerError::Authorization);
        }
        let id = context.grant.grant().session;
        let mut control = records::handshake(
            stream.0,
            stream.1,
            self.profile.noise(),
            &context.grant,
            SessionRole::Controller,
            context.permissions,
            StreamPurpose::Control,
        )
        .await?;
        let setup = Setup {
            route,
            media: path.map(|path| MediaSetup {
                target: if route == Route::Relay {
                    MediaTarget::Relay
                } else {
                    MediaTarget::Direct(path)
                },
                master: Secret::random(),
            }),
        };
        if setup.media.is_some() != context.permissions.needs_media() {
            return Err(PeerError::Authorization);
        }
        control.sender.send_json(&setup).await?;
        let (media, mut incoming) = match &setup.media {
            Some(s) => {
                let path = path.ok_or(PeerError::Authorization)?;
                let media = self.media.attach(
                    id,
                    path.remote,
                    Zeroizing::new(s.master.0),
                    Role::Controller,
                )?;
                let media = Arc::new(match relay_auth {
                    Some(key) => media.with_relay_auth(key),
                    None => media,
                });
                let incoming = media.take_receiver()?;
                (Some(media), Some(incoming))
            }
            None => (None, None),
        };
        match control.receiver.receive_json::<SetupResult>().await? {
            SetupResult::Ready(accepted) if accepted == route => {}
            SetupResult::Unavailable => return Err(PeerError::Unreachable),
            _ => return Err(PeerError::Authorization),
        }
        let probe = if let (Some(media), Some(incoming)) = (&media, &mut incoming) {
            Some(Probe::validate(media, incoming, &connection).await?)
        } else {
            None
        };
        control
            .sender
            .send_json(&SessionReady::PathsValidated(id))
            .await?;
        let committed = if let (Some(p), Some(m), Some(i)) = (&probe, &media, &mut incoming) {
            p.message::<SessionReady>(&mut control, m, i, &connection)
                .await?
        } else {
            control.receiver.receive_json().await?
        };
        if committed != SessionReady::Committed(id) {
            return Err(PeerError::Authorization);
        }
        self.peer(
            connection,
            control,
            media.zip(incoming),
            context,
            SessionRole::Controller,
            route,
        )
    }
    pub(crate) async fn host_session<R, F, C, G>(
        &self,
        connection: quinn::Connection,
        stream: (quinn::SendStream, quinn::RecvStream),
        context: SessionContext,
        relay_auth: Option<Secret>,
        resolve: R,
        commit: C,
    ) -> Result<ConnectedPeer, PeerError>
    where
        R: FnOnce(Route, Option<MediaPath>) -> F,
        F: Future<Output = Result<Option<MediaPath>, PeerError>>,
        C: FnOnce() -> G,
        G: Future<Output = Result<(), PeerError>>,
    {
        let id = context.grant.grant().session;
        let mut control = records::handshake(
            stream.0,
            stream.1,
            self.profile.noise(),
            &context.grant,
            SessionRole::Host,
            context.permissions,
            StreamPurpose::Control,
        )
        .await?;
        let setup: Setup = control.receiver.receive_json().await?;
        if (setup.route == Route::Relay) != relay_auth.is_some() {
            return Err(PeerError::Authorization);
        }
        if setup.media.is_some() != context.permissions.needs_media() {
            return Err(PeerError::Authorization);
        }
        if setup.media.as_ref().is_some_and(|s| {
            matches!(s.target, MediaTarget::Relay) != (setup.route == Route::Relay)
        }) {
            return Err(PeerError::Authorization);
        }
        let proposed = setup.media.as_ref().and_then(|s| match s.target {
            MediaTarget::Direct(path) => Some(path),
            MediaTarget::Relay => None,
        });
        let path = match resolve(setup.route, proposed).await {
            Ok(path) => path,
            Err(error) if error.path_unavailable() => {
                control.sender.send_json(&SetupResult::Unavailable).await?;
                let _ = control.sender.finish_and_wait().await;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let (media, mut incoming) = match (setup.media, path) {
            (Some(s), Some(expected))
                if match s.target {
                    MediaTarget::Direct(path) => {
                        same_endpoint(path.local, expected.remote)
                            && same_endpoint(path.remote, expected.local)
                    }
                    MediaTarget::Relay => setup.route == Route::Relay,
                } =>
            {
                let media = self.media.attach(
                    id,
                    expected.remote,
                    Zeroizing::new(s.master.0),
                    Role::Host,
                )?;
                let media = Arc::new(match relay_auth {
                    Some(key) => media.with_relay_auth(key),
                    None => media,
                });
                let incoming = media.take_receiver()?;
                (Some(media), Some(incoming))
            }
            (None, None) => (None, None),
            _ => return Err(PeerError::Authorization),
        };
        control
            .sender
            .send_json(&SetupResult::Ready(setup.route))
            .await?;
        let validated = if let (Some(m), Some(i)) = (&media, &mut incoming) {
            let probe = Probe::validate(m, i, &connection).await?;
            probe
                .message::<SessionReady>(&mut control, m, i, &connection)
                .await?
        } else {
            control.receiver.receive_json().await?
        };
        if validated != SessionReady::PathsValidated(id) {
            return Err(PeerError::Authorization);
        }
        tokio::select! {result=commit()=>result?,_=connection.closed()=>return Err(PeerError::Unreachable)};
        control
            .sender
            .send_json(&SessionReady::Committed(id))
            .await?;
        self.peer(
            connection,
            control,
            media.zip(incoming),
            context,
            SessionRole::Host,
            setup.route,
        )
    }
}
struct Probe([u8; 32]);
impl Probe {
    async fn send(media: &MediaLink, kind: u8, nonce: &[u8]) -> Result<(), PeerError> {
        let mut bytes = [0u8; 33];
        bytes[0] = kind;
        bytes[1..].copy_from_slice(nonce);
        media.send(Purpose::Probe, &bytes).await?;
        Ok(())
    }
    async fn reply(
        &self,
        media: &MediaLink,
        packet: foldvia_transport::udp::ReceivedDatagram,
    ) -> Result<bool, PeerError> {
        if packet.purpose != Purpose::Probe || packet.data.len() != 33 {
            return Err(PeerError::Authorization);
        }
        match packet.data[0] {
            0 => {
                Self::send(media, 1, &packet.data[1..]).await?;
                Ok(false)
            }
            1 if packet.data[1..] == self.0 => Ok(true),
            _ => Err(PeerError::Authorization),
        }
    }
    async fn validate(
        media: &MediaLink,
        incoming: &mut MediaInbox,
        connection: &quinn::Connection,
    ) -> Result<Self, PeerError> {
        let probe = Self(rand::random());
        let mut retry = tokio::time::interval(Duration::from_millis(100));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _=retry.tick()=>Self::send(media,0,&probe.0).await?,
                packet=incoming.receive()=>if probe.reply(media,packet?).await? {return Ok(probe);},
                _=connection.closed()=>return Err(PeerError::Unreachable),
            }
        }
    }
    async fn message<T: DeserializeOwned>(
        &self,
        control: &mut SecureStream,
        media: &MediaLink,
        incoming: &mut MediaInbox,
        connection: &quinn::Connection,
    ) -> Result<T, PeerError> {
        let ready = control.receiver.receive_json();
        tokio::pin!(ready);
        loop {
            tokio::select! {result=&mut ready=>return Ok(result?),packet=incoming.receive()=>{self.reply(media,packet?).await?;},_=connection.closed()=>return Err(PeerError::Unreachable)}
        }
    }
}

fn same_endpoint(a: SocketAddr, b: SocketAddr) -> bool {
    let (a, b) = (
        transport::canonical_address(a),
        transport::canonical_address(b),
    );
    a.ip() == b.ip() && a.port() == b.port()
}
