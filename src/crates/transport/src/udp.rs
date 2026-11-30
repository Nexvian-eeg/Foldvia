//! Session-scoped native UDP. QUIC is never used as a media carrier.
use crate::TransportError;
use bytes::Bytes;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag, aead::AeadInPlace};
use foldvia_protocol::{MAX_DATAGRAM_BYTES, SessionId, VERSION};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

const HEADER: usize = 42;
pub const MAX_WIRE_BYTES: usize = MAX_DATAGRAM_BYTES + HEADER + 16;
const REPLAY_BITS: usize = 1024;
pub fn session_id(wire: &[u8]) -> Result<SessionId, TransportError> {
    if wire.len() <= HEADER + 16 || wire.len() > MAX_WIRE_BYTES || wire[0] != VERSION as u8 {
        return Err(TransportError::Authentication);
    }
    Ok(SessionId(
        wire[2..34]
            .try_into()
            .map_err(|_| TransportError::Authentication)?,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Host,
    Controller,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Media = 1,
    Feedback = 2,
    Probe = 3,
    Fec = 4,
    Audio = 5,
    Reliable = 6,
    Path = 7,
}
impl TryFrom<u8> for Purpose {
    type Error = TransportError;
    fn try_from(value: u8) -> Result<Self, TransportError> {
        match value {
            1 => Ok(Self::Media),
            2 => Ok(Self::Feedback),
            3 => Ok(Self::Probe),
            4 => Ok(Self::Fec),
            5 => Ok(Self::Audio),
            6 => Ok(Self::Reliable),
            7 => Ok(Self::Path),
            _ => Err(TransportError::Authentication),
        }
    }
}
impl Purpose {
    pub fn permitted(self, permissions: foldvia_protocol::Permissions) -> bool {
        match self {
            Self::Reliable | Self::Path => {
                permissions.control
                    || permissions.files
                    || permissions.clipboard
                    || permissions.audio
            }
            Self::Audio => permissions.audio,
            Self::Media | Self::Fec => permissions.control,
            Self::Feedback | Self::Probe => permissions.needs_media(),
        }
    }
}

pub(crate) struct ReplayWindow {
    highest: u64,
    slots: [u64; REPLAY_BITS],
}
impl ReplayWindow {
    pub(crate) fn new() -> Self {
        Self {
            highest: 0,
            slots: [0; REPLAY_BITS],
        }
    }
    pub(crate) fn eligible(&self, n: u64) -> bool {
        n > 0
            && self.highest.saturating_sub(n) < REPLAY_BITS as u64
            && self.slots[n as usize % REPLAY_BITS] != n
    }
    pub(crate) fn commit(&mut self, n: u64) {
        self.highest = self.highest.max(n);
        self.slots[n as usize % REPLAY_BITS] = n;
    }
}
fn ciphers(master: &[u8; 32], session: SessionId, sending: Role) -> [ChaCha20Poly1305; 7] {
    let kdf = Hkdf::<Sha256>::new(Some(&session.0), master);
    std::array::from_fn(|index| {
        let mut context = b"RemoteLink native UDP v3".to_vec();
        context.push(if sending == Role::Host { 1 } else { 2 });
        context.push(index as u8 + 1);
        let mut key = Zeroizing::new([0u8; 32]);
        kdf.expand(&context, key.as_mut())
            .expect("fixed HKDF output length");
        ChaCha20Poly1305::new_from_slice(key.as_ref()).expect("32-byte key")
    })
}
pub struct MediaSender {
    session: SessionId,
    keys: [ChaCha20Poly1305; 7],
    next: [u64; 7],
}
pub struct MediaReceiver {
    session: SessionId,
    keys: [ChaCha20Poly1305; 7],
    replay: [ReplayWindow; 7],
}
pub struct ReceivedDatagram {
    pub source: Option<std::net::SocketAddr>,
    pub purpose: Purpose,
    pub data: Bytes,
    pub sequence: u64,
    pub wire_bytes: usize,
}
/// Master key must arrive inside the authenticated Noise channel. Never store it
/// in grants, signaling messages, logs, server databases or reconnection history.
pub fn session_crypto(
    master: Zeroizing<[u8; 32]>,
    session: SessionId,
    local: Role,
) -> (MediaSender, MediaReceiver) {
    let remote = if local == Role::Host {
        Role::Controller
    } else {
        Role::Host
    };
    (
        MediaSender {
            session,
            keys: ciphers(&master, session, local),
            next: [0; 7],
        },
        MediaReceiver {
            session,
            keys: ciphers(&master, session, remote),
            replay: std::array::from_fn(|_| ReplayWindow::new()),
        },
    )
}
impl MediaSender {
    pub fn seal(&mut self, purpose: Purpose, plaintext: &[u8]) -> Result<Bytes, TransportError> {
        self.seal_parts(purpose, &[], plaintext)
    }
    pub fn seal_timed(
        &mut self,
        purpose: Purpose,
        sent_us: u64,
        plaintext: &[u8],
    ) -> Result<Bytes, TransportError> {
        if !matches!(purpose, Purpose::Media | Purpose::Fec) {
            return Err(TransportError::Authentication);
        }
        self.seal_parts(purpose, &sent_us.to_be_bytes(), plaintext)
    }
    fn seal_parts(
        &mut self,
        purpose: Purpose,
        prefix: &[u8],
        plaintext: &[u8],
    ) -> Result<Bytes, TransportError> {
        if plaintext.is_empty() || prefix.len().saturating_add(plaintext.len()) > MAX_DATAGRAM_BYTES
        {
            return Err(foldvia_protocol::ProtocolError::Length.into());
        }
        // Real-time delivery statistics see the native media domain only.
        // Reliable and path traffic must not create fictitious media loss gaps.
        let domain = purpose as usize - 1;
        self.next[domain] = self.next[domain]
            .checked_add(1)
            .ok_or(TransportError::Authentication)?;
        let sequence = self.next[domain];
        let mut header = [0u8; HEADER];
        header[0] = VERSION as u8;
        header[1] = purpose as u8;
        header[2..34].copy_from_slice(&self.session.0);
        header[34..].copy_from_slice(&sequence.to_be_bytes());
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&sequence.to_be_bytes());
        // Retain 16 bytes for an optional relay authorization tag without a second allocation.
        let mut output = Vec::with_capacity(HEADER + prefix.len() + plaintext.len() + 32);
        output.extend_from_slice(&header);
        output.extend_from_slice(prefix);
        output.extend_from_slice(plaintext);
        let tag = self.keys[purpose as usize - 1]
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &header, &mut output[HEADER..])
            .map_err(|_| TransportError::Authentication)?;
        output.extend_from_slice(&tag);
        Ok(Bytes::from(output))
    }
}
impl MediaReceiver {
    pub fn highest_sequence(&self) -> u64 {
        self.replay.iter().map(|r| r.highest).max().unwrap_or(0)
    }
    pub fn open(&mut self, wire: &[u8]) -> Result<(Purpose, Bytes), TransportError> {
        self.open_owned(wire.to_vec())
            .map(|packet| (packet.purpose, packet.data))
    }
    /// Move a received datagram into AEAD instead of copying its payload again.
    pub fn open_owned(&mut self, mut wire: Vec<u8>) -> Result<ReceivedDatagram, TransportError> {
        let wire_bytes = wire.len();
        if wire.len() <= HEADER + 16
            || wire.len() > MAX_WIRE_BYTES
            || wire[0] != VERSION as u8
            || wire[2..34] != self.session.0
        {
            return Err(TransportError::Authentication);
        }
        let purpose = Purpose::try_from(wire[1])?;
        let sequence = u64::from_be_bytes(wire[34..42].try_into().expect("checked header"));
        if !self.replay[purpose as usize - 1].eligible(sequence) {
            return Err(TransportError::Authentication);
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&sequence.to_be_bytes());
        let split = wire.len() - 16;
        let (authenticated, tag) = wire.split_at_mut(split);
        let (header, plaintext) = authenticated.split_at_mut(HEADER);
        self.keys[purpose as usize - 1]
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                header,
                plaintext,
                Tag::from_slice(tag),
            )
            .map_err(|_| TransportError::Authentication)?;
        // Unauthenticated high sequence numbers must never advance the window.
        self.replay[purpose as usize - 1].commit(sequence);
        wire.truncate(split);
        Ok(ReceivedDatagram {
            source: None,
            purpose,
            data: Bytes::from(wire).slice(HEADER..),
            sequence,
            wire_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn audio_has_its_own_key_and_replay_window_despite_a_video_burst() {
        let session = SessionId::random();
        let master = [17; 32];
        let (mut host, _) = session_crypto(Zeroizing::new(master), session, Role::Host);
        let (_, mut viewer) = session_crypto(Zeroizing::new(master), session, Role::Controller);
        let sound = host.seal(Purpose::Audio, b"opus packet").unwrap();
        let mut changed = sound.to_vec();
        changed[1] = Purpose::Media as u8;
        assert!(viewer.open(&changed).is_err());
        for _ in 0..2048 {
            let picture = host.seal(Purpose::Media, b"video burst").unwrap();
            assert!(viewer.open(&picture).is_ok());
        }
        let fresh = host.seal(Purpose::Audio, b"new audio").unwrap();
        assert!(viewer.open(&fresh).is_ok());
        assert_eq!(viewer.open(&sound).unwrap().0, Purpose::Audio);
        assert!(viewer.open(&sound).is_err());
        assert_eq!(viewer.highest_sequence(), 2048);
    }
    #[test]
    fn replay_tamper_direction_scope_and_window_poisoning() {
        let session = SessionId::random();
        let master = [7; 32];
        let (mut host, _) = session_crypto(Zeroizing::new(master), session, Role::Host);
        let (_, mut controller) = session_crypto(Zeroizing::new(master), session, Role::Controller);
        let one = host.seal(Purpose::Media, b"frame").unwrap();
        let two = host.seal(Purpose::Feedback, b"report").unwrap();
        let mut bad = two.to_vec();
        bad[34..42].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(controller.open(&bad).is_err());
        assert!(controller.open(&two).is_ok());
        assert!(controller.open(&one).is_ok());
        assert!(controller.open(&one).is_err());
        let (_, mut wrong_role) = session_crypto(Zeroizing::new(master), session, Role::Host);
        assert!(wrong_role.open(&one).is_err());
        let (_, mut wrong_session) = session_crypto(
            Zeroizing::new(master),
            SessionId::random(),
            Role::Controller,
        );
        assert!(wrong_session.open(&one).is_err());
        let mut tampered = one.to_vec();
        tampered[1] = Purpose::Probe as u8;
        assert!(wrong_role.open(&tampered).is_err());
    }
}
