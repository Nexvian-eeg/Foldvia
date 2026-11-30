//! The selected server authenticates endpoint observations and pairs opaque
//! streams. It never receives Noise or media content keys.
use crate::{Route, SessionId, signaling::*};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NetworkService {
    pub reliable_port: u16,
    pub media_port: u16,
    pub certificate: [u8; 32],
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum NetworkAction {
    Observe,
    Tunnel {
        session: SessionId,
        role: SessionRole,
        secret: Option<Secret>,
        tunnel: SessionId,
    },
    Relay {
        offer: Box<SessionOffer>,
        role: SessionRole,
    },
}
#[derive(Serialize, Deserialize)]
pub struct NetworkHello {
    pub lease: DeviceLease,
    pub action: NetworkAction,
    pub signature: Vec<u8>,
}
impl NetworkHello {
    pub fn signing_bytes(&self, exporter: &[u8; 32]) -> Result<Vec<u8>, serde_json::Error> {
        let mut bytes = b"RemoteLink server network proof v4\0".to_vec();
        bytes.extend_from_slice(exporter);
        bytes.extend_from_slice(&serde_json::to_vec(&(&self.lease, &self.action))?);
        Ok(bytes)
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ProbeTicket {
    pub id: [u8; 32],
    pub key: Secret,
}
#[derive(Serialize, Deserialize)]
pub struct Observation {
    pub reliable: SocketAddr,
    pub ticket: ProbeTicket,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObservedPath {
    pub reliable: SocketAddr,
    pub media: SocketAddr,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct RouteRequest {
    pub credential: SessionCredential,
    pub route: Route,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PathRequest {
    pub offer: SessionOffer,
    pub route: Route,
    pub plan: PathPlan,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PathPlan {
    pub host: Option<ObservedPath>,
    pub controller: Option<ObservedPath>,
}
#[derive(Serialize, Deserialize)]
pub struct RelayReady {
    pub session: SessionId,
    pub send_key: Secret,
}
#[derive(Serialize, Deserialize)]
pub enum ConnectHello {
    Session(SessionHello),
    Punch(PunchHello),
}
#[derive(Serialize, Deserialize)]
pub struct PunchHello {
    pub authorization: crate::SignedGrant,
    pub peer: DeviceDescriptor,
    pub signature: Vec<u8>,
}
impl PunchHello {
    pub fn signing_bytes(&self, exporter: &[u8; 32]) -> Result<Vec<u8>, serde_json::Error> {
        let mut bytes = b"RemoteLink peer punch v4\0".to_vec();
        bytes.extend_from_slice(exporter);
        bytes.extend_from_slice(&serde_json::to_vec(&(&self.authorization, &self.peer))?);
        Ok(bytes)
    }
}
