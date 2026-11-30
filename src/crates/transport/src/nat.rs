//! Short-lived, AEAD protected return-path proof for the native media socket.
use crate::TransportError;
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use foldvia_protocol::network::ProbeTicket;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use zeroize::Zeroizing;
const MAGIC: &[u8; 8] = b"RL4NAT!!";
pub const WIRE: usize = 512;
#[derive(Serialize, Deserialize)]
pub enum Packet {
    Request,
    Challenge {
        address: SocketAddr,
        cookie: [u8; 32],
    },
    Confirm {
        cookie: [u8; 32],
    },
    Verified {
        address: SocketAddr,
    },
}
pub fn ticket_id(bytes: &[u8]) -> Option<[u8; 32]> {
    if bytes.len() == WIRE && &bytes[..8] == MAGIC {
        bytes[8..40].try_into().ok()
    } else {
        None
    }
}
fn cipher(ticket: &ProbeTicket, server: bool) -> Result<ChaCha20Poly1305, TransportError> {
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<sha2::Sha256>::new(Some(&ticket.id), &ticket.key.0)
        .expand(
            if server {
                b"RL4 NAT server"
            } else {
                b"RL4 NAT client"
            },
            key.as_mut(),
        )
        .map_err(|_| TransportError::Authentication)?;
    ChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| TransportError::Authentication)
}
pub fn encode(
    ticket: &ProbeTicket,
    server: bool,
    packet: &Packet,
) -> Result<Vec<u8>, TransportError> {
    let value = serde_json::to_vec(packet).map_err(|_| TransportError::Authentication)?;
    if value.len() > WIRE - 70 {
        return Err(TransportError::Authentication);
    }
    let mut plain = vec![0; WIRE - 52 - 16];
    plain[..2].copy_from_slice(&(value.len() as u16).to_be_bytes());
    plain[2..2 + value.len()].copy_from_slice(&value);
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(&ticket.id);
    header.extend_from_slice(&rand::random::<[u8; 12]>());
    let encrypted = cipher(ticket, server)?
        .encrypt(
            (&header[40..52]).into(),
            Payload {
                msg: &plain,
                aad: &header[..40],
            },
        )
        .map_err(|_| TransportError::Authentication)?;
    header.extend_from_slice(&encrypted);
    Ok(header)
}
pub fn decode(ticket: &ProbeTicket, server: bool, bytes: &[u8]) -> Result<Packet, TransportError> {
    if ticket_id(bytes) != Some(ticket.id) {
        return Err(TransportError::Authentication);
    }
    let plain = cipher(ticket, server)?
        .decrypt(
            (&bytes[40..52]).into(),
            Payload {
                msg: &bytes[52..],
                aad: &bytes[..40],
            },
        )
        .map_err(|_| TransportError::Authentication)?;
    let size = u16::from_be_bytes([plain[0], plain[1]]) as usize;
    if size > plain.len() - 2 || plain[2 + size..].iter().any(|v| *v != 0) {
        return Err(TransportError::Authentication);
    }
    serde_json::from_slice(&plain[2..2 + size]).map_err(|_| TransportError::Authentication)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_authenticates_ticket_direction_and_every_wire_byte() {
        let ticket = ProbeTicket {
            id: rand::random(),
            key: foldvia_protocol::signaling::Secret::random(),
        };
        let bytes = encode(&ticket, false, &Packet::Request).unwrap();
        assert_eq!(bytes.len(), WIRE);
        assert!(matches!(
            decode(&ticket, false, &bytes),
            Ok(Packet::Request)
        ));
        assert!(decode(&ticket, true, &bytes).is_err());
        let other = ProbeTicket {
            id: rand::random(),
            key: ticket.key.clone(),
        };
        assert!(decode(&other, false, &bytes).is_err());
        for i in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[i] ^= 1;
            assert!(
                decode(&ticket, false, &changed).is_err(),
                "unauthenticated byte {i}"
            );
        }
    }
}
