//! Hop authorization authenticates opaque UDP ciphertext before the relay sends
//! anything. This independent key cannot decrypt the inner media envelope.
use crate::{
    TransportError,
    udp::{self, ReplayWindow},
};
use bytes::Bytes;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag, aead::AeadInPlace};
use foldvia_protocol::{SessionId, signaling::Secret};
pub const TAG_BYTES: usize = 16;
pub const MAX_WIRE_BYTES: usize = udp::MAX_WIRE_BYTES + TAG_BYTES;
const _: () = assert!(MAX_WIRE_BYTES <= 1280 - 40 - 8);
pub struct Sender {
    ciphers: [ChaCha20Poly1305; 7],
}
pub struct Receiver {
    ciphers: [ChaCha20Poly1305; 7],
    replay: [ReplayWindow; 7],
}
fn ciphers(key: Secret) -> [ChaCha20Poly1305; 7] {
    let kdf = hkdf::Hkdf::<sha2::Sha256>::new(Some(b"RemoteLink hop v5"), &key.0);
    std::array::from_fn(|i| {
        let mut subkey = zeroize::Zeroizing::new([0u8; 32]);
        kdf.expand(&[i as u8 + 1], subkey.as_mut())
            .expect("fixed HKDF output");
        ChaCha20Poly1305::new((&*subkey).into())
    })
}
pub fn session_id(wire: &[u8]) -> Result<SessionId, TransportError> {
    if wire.len() <= TAG_BYTES {
        return Err(TransportError::Authentication);
    }
    udp::session_id(&wire[..wire.len() - TAG_BYTES])
}
fn nonce(wire: &[u8]) -> Result<([u8; 12], u64), TransportError> {
    udp::session_id(wire)?;
    let sequence = u64::from_be_bytes(
        wire[34..42]
            .try_into()
            .map_err(|_| TransportError::Authentication)?,
    );
    if sequence == 0 {
        return Err(TransportError::Authentication);
    }
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(&sequence.to_be_bytes());
    Ok((nonce, sequence))
}
impl Sender {
    pub fn new(key: Secret) -> Self {
        Self {
            ciphers: ciphers(key),
        }
    }
    pub fn seal(&self, wire: Bytes) -> Result<Bytes, TransportError> {
        let (nonce, _) = nonce(&wire)?;
        let purpose = udp::Purpose::try_from(wire[1])?;
        let tag = self.ciphers[purpose as usize - 1]
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &wire, &mut [])
            .map_err(|_| TransportError::Authentication)?;
        // MediaSender returns a uniquely owned buffer. Move it rather than
        // cloning packet payloads merely to append the hop tag.
        let mut wire = wire.try_into_mut().map_err(|_| TransportError::State)?;
        wire.extend_from_slice(&tag);
        Ok(wire.freeze())
    }
}
impl Receiver {
    pub fn new(key: Secret) -> Self {
        Self {
            ciphers: ciphers(key),
            replay: std::array::from_fn(|_| ReplayWindow::new()),
        }
    }
    pub fn verify<'a>(&mut self, wire: &'a [u8]) -> Result<&'a [u8], TransportError> {
        session_id(wire)?;
        let (inner, tag) = wire.split_at(wire.len() - TAG_BYTES);
        let (nonce, sequence) = nonce(inner)?;
        let purpose = udp::Purpose::try_from(inner[1])?;
        if !self.replay[purpose as usize - 1].eligible(sequence) {
            return Err(TransportError::Authentication);
        }
        self.ciphers[purpose as usize - 1]
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                inner,
                &mut [],
                Tag::from_slice(tag),
            )
            .map_err(|_| TransportError::Authentication)?;
        self.replay[purpose as usize - 1].commit(sequence);
        Ok(inner)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn carrier_domains_do_not_create_media_loss_or_reuse_hop_keys() {
        let sender = Sender::new(Secret([17; 32]));
        let mut hop = Receiver::new(Secret([17; 32]));
        let session = SessionId::random();
        let (mut tx, _) =
            udp::session_crypto(zeroize::Zeroizing::new([31; 32]), session, udp::Role::Host);
        let (_, mut rx) = udp::session_crypto(
            zeroize::Zeroizing::new([31; 32]),
            session,
            udp::Role::Controller,
        );
        for (purpose, sequence) in [
            (udp::Purpose::Media, 1),
            (udp::Purpose::Reliable, 1),
            (udp::Purpose::Path, 1),
            (udp::Purpose::Media, 2),
        ] {
            let wire = sender.seal(tx.seal(purpose, b"payload").unwrap()).unwrap();
            let inner = hop.verify(&wire).unwrap();
            let received = rx.open_owned(inner.to_vec()).unwrap();
            assert_eq!(received.purpose, purpose);
            assert_eq!(received.sequence, sequence);
            assert!(hop.verify(&wire).is_err());
        }
        let keys = ciphers(Secret([17; 32]));
        let nonce = [0u8; 12];
        let mut empty = [];
        let first = keys[0]
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"same", &mut empty)
            .unwrap();
        let other = keys[5]
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"same", &mut empty)
            .unwrap();
        assert_ne!(first, other);
    }
    #[test]
    fn relay_does_not_expire_audio_replay_credit_during_a_video_burst() {
        let key = Secret::random();
        let sender = Sender::new(key.clone());
        let mut receiver = Receiver::new(key);
        let (mut media, _) = udp::session_crypto(
            zeroize::Zeroizing::new([23; 32]),
            SessionId::random(),
            udp::Role::Host,
        );
        let audio = sender
            .seal(media.seal(udp::Purpose::Audio, b"opus").unwrap())
            .unwrap();
        for _ in 0..2048 {
            let frame = sender
                .seal(media.seal(udp::Purpose::Media, b"picture").unwrap())
                .unwrap();
            receiver.verify(&frame).unwrap();
        }
        receiver.verify(&audio).unwrap();
        assert!(receiver.verify(&audio).is_err());
    }
    #[test]
    fn relay_rejects_forgery_replay_wrong_role_and_window_poisoning() {
        let key = Secret::random();
        let sender = Sender::new(key.clone());
        let mut receiver = Receiver::new(key);
        let (mut media, _) = udp::session_crypto(
            zeroize::Zeroizing::new([4; 32]),
            SessionId::random(),
            udp::Role::Host,
        );
        let wire = sender
            .seal(media.seal(udp::Purpose::Media, b"opaque media").unwrap())
            .unwrap();
        let mut forged = wire.to_vec();
        forged[34..42].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(receiver.verify(&forged).is_err());
        assert!(Receiver::new(Secret::random()).verify(&wire).is_err());
        assert_eq!(
            receiver.verify(&wire).unwrap().len() + TAG_BYTES,
            wire.len()
        );
        assert!(receiver.verify(&wire).is_err());
    }
}
