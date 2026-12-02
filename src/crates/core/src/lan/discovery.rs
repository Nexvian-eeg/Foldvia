//! Bounded multicast discovery. Replies disclose only a certificate pin and ports;
//! the PIN never leaves OPAQUE and the response source supplies the actual address.
use super::*;
use foldvia_protocol::{DeviceId, signaling::PeerAddress};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6};
use tokio::net::UdpSocket;
const MAGIC: &[u8; 8] = b"RL4DISC?";
const GROUP4: Ipv4Addr = Ipv4Addr::new(239, 255, 82, 76);
const GROUP6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x524c);
#[derive(Clone, Debug)]
pub struct Candidate {
    pub identity: DeviceId,
    pub certificate: [u8; 32],
    pub address: PeerAddress,
}
#[derive(Serialize, Deserialize)]
struct Reply {
    nonce: [u8; 16],
    identity: DeviceId,
    certificate: [u8; 32],
    reliable: u16,
    media: u16,
}
fn socket(address: SocketAddr, reuse: bool) -> Result<Socket, PeerError> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    socket.set_reuse_address(reuse)?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
        socket.set_multicast_hops_v6(1)?;
    } else {
        socket.set_multicast_ttl_v4(1)?;
        socket.set_multicast_loop_v4(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    Ok(socket)
}
pub(super) fn listen(
    io: &LocalEndpoint,
    number: &str,
    bind: SocketAddr,
    port: u16,
) -> Result<Vec<tokio::task::JoinHandle<()>>, PeerError> {
    let interfaces = if_addrs::get_if_addrs()?;
    let mut sockets = Vec::new();
    match (|| -> Result<_, PeerError> {
        let v4 = socket(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port), true)?;
        let mut joined = false;
        for interface in &interfaces {
            if let IpAddr::V4(ip) = interface.ip()
                && (!ip.is_loopback() || bind.ip().is_loopback())
            {
                match v4.join_multicast_v4(&GROUP4, &ip) {
                    Ok(()) => joined = true,
                    Err(e) => tracing::debug!(%ip,%e,"LAN multicast join failed"),
                }
            }
        }
        Ok(joined.then(|| UdpSocket::from_std(v4.into())).transpose()?)
    })() {
        Ok(Some(socket)) => sockets.push(socket),
        Ok(None) => {}
        Err(error) => tracing::debug!(%error, "LAN IPv4 listener unavailable"),
    }
    if bind.is_ipv6() {
        match (|| -> Result<_, PeerError> {
            let v6 = socket(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port), true)?;
            let mut joined = false;
            let mut indices = Vec::new();
            for interface in &interfaces {
                if interface.ip().is_ipv6()
                    && let Some(index) = interface.index
                    && !indices.contains(&index)
                {
                    indices.push(index);
                    match v6.join_multicast_v6(&GROUP6, index) {
                        Ok(()) => joined = true,
                        Err(e) => tracing::debug!(index,%e,"LAN IPv6 multicast join failed"),
                    }
                }
            }
            Ok(joined.then(|| UdpSocket::from_std(v6.into())).transpose()?)
        })() {
            Ok(Some(socket)) => sockets.push(socket),
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "LAN IPv6 listener unavailable"),
        }
    }
    if sockets.is_empty() {
        return Err(PeerError::Unreachable);
    }
    let mut tasks = Vec::new();
    for socket in sockets {
        let number = number.to_owned();
        let descriptor = io.descriptor.clone();
        let reliable = io.endpoint.local_addr()?.port();
        let media = io.media.local_addr()?.port();
        tasks.push(tokio::spawn(async move {
            let mut buffer = [0; transport::UDP_RECEIVE_BYTES];
            let mut window = Instant::now();
            let mut replies = 0;
            while let Ok((n, source)) = transport::recv_udp(&socket, &mut buffer).await {
                if n != 512
                    || &buffer[..8] != MAGIC
                    || buffer[24..33] != *number.as_bytes()
                    || buffer[33..512].iter().any(|b| *b != 0)
                {
                    continue;
                }
                if window.elapsed() >= Duration::from_secs(1) {
                    window = Instant::now();
                    replies = 0;
                }
                if replies >= 32 {
                    continue;
                }
                replies += 1;
                let Ok(nonce) = buffer[8..24].try_into() else {
                    continue;
                };
                let response = Reply {
                    nonce,
                    identity: descriptor.identity,
                    certificate: descriptor.certificate,
                    reliable,
                    media,
                };
                if let Ok(bytes) = serde_json::to_vec(&response)
                    && bytes.len() <= 512
                {
                    let _ = socket.send_to(&bytes, source).await;
                }
            }
        }));
    }
    Ok(tasks)
}
pub(super) async fn find(number: &str, port: u16) -> Result<Vec<Candidate>, PeerError> {
    let mut query = [0; 512];
    query[..8].copy_from_slice(MAGIC);
    let nonce: [u8; 16] = rand::random();
    query[8..24].copy_from_slice(&nonce);
    query[24..33].copy_from_slice(number.as_bytes());
    let mut jobs = tokio::task::JoinSet::new();
    let mut seen = Vec::new();
    for interface in if_addrs::get_if_addrs()? {
        let ip = interface.ip();
        let source = match ip {
            IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                SocketAddrV6::new(ip, 0, 0, interface.index.unwrap_or(0)).into()
            }
            _ => SocketAddr::new(ip, 0),
        };
        if ip.is_unspecified() || ip.is_multicast() || seen.contains(&source) {
            continue;
        }
        seen.push(source);
        let destination = match ip {
            IpAddr::V4(_) => SocketAddr::new(GROUP4.into(), port),
            IpAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(
                GROUP6,
                port,
                0,
                interface.index.unwrap_or(0),
            )),
        };
        jobs.spawn(async move {
            let socket = socket(source, false)?;
            if let IpAddr::V4(ip) = ip {
                socket.set_multicast_if_v4(&ip)?;
            } else {
                socket.set_multicast_if_v6(interface.index.unwrap_or(0))?;
            }
            let socket = UdpSocket::from_std(socket.into())?;
            socket.send_to(&query, destination).await?;
            let mut candidates = Vec::new();
            let mut buffer = [0; transport::UDP_RECEIVE_BYTES];
            let collect = async {
                loop {
                    let (n, mut source) = transport::recv_udp(&socket, &mut buffer).await?;
                    if n > 512 {
                        continue;
                    }
                    let Ok(reply) = serde_json::from_slice::<Reply>(&buffer[..n]) else {
                        continue;
                    };
                    if reply.nonce != nonce || reply.reliable == 0 || reply.media == 0 {
                        continue;
                    }
                    source.set_port(reply.reliable);
                    let mut media = source;
                    media.set_port(reply.media);
                    candidates.push(Candidate {
                        identity: reply.identity,
                        certificate: reply.certificate,
                        address: PeerAddress {
                            reliable: source,
                            media,
                        },
                    });
                    if candidates.len() >= 32 {
                        break;
                    }
                }
                Ok::<_, std::io::Error>(())
            };
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(700), collect).await {
                result?;
            }
            Ok::<_, PeerError>(candidates)
        });
    }
    let mut candidates = Vec::new();
    let mut last_error = None;
    while let Some(result) = jobs.join_next().await {
        match result {
            Ok(Ok(found)) => {
                for c in found {
                    if !candidates.iter().any(|p: &Candidate| {
                        p.address == c.address
                            && p.certificate == c.certificate
                            && p.identity == c.identity
                    }) {
                        candidates.push(c)
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::debug!(%e, "LAN discovery interface unavailable");
                last_error = Some(e);
            }
            Err(_) => last_error = Some(PeerError::Unreachable),
        }
    }
    if candidates.is_empty() {
        return Err(last_error.unwrap_or(PeerError::Unreachable));
    }
    let first = &candidates[0];
    if candidates
        .iter()
        .any(|c| c.identity != first.identity || c.certificate != first.certificate)
    {
        return Err(PeerError::Authorization);
    }
    Ok(candidates)
}
