//! Ordered E2E records over reliable QUIC. Each stream has independent Noise keys.
//! Control/input and bulk streams must never share a Noise nonce sequence.
use crate::{DeviceIdentity, EncryptedChannel, TransportError, finish_e2e};
use bytes::Bytes;
use foldvia_protocol::{
    MAX_CONTROL_BYTES, Permissions, VerifiedGrant,
    signaling::{SessionRole, StreamPurpose},
};
use std::sync::{Arc, Mutex};

pub struct SecureSender {
    stream: quinn::SendStream,
    cipher: Arc<Mutex<EncryptedChannel>>,
}
pub struct SecureReceiver {
    stream: quinn::RecvStream,
    cipher: Arc<Mutex<EncryptedChannel>>,
}
pub struct SecureStream {
    pub sender: SecureSender,
    pub receiver: SecureReceiver,
}
impl SecureStream {
    /// Discard this stream's buffered content without closing its connection.
    pub fn abort(&mut self) {
        let _ = self.sender.stream.reset(0u32.into());
        let _ = self.receiver.stream.stop(0u32.into());
    }
}

pub async fn handshake(
    mut tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
    identity: &DeviceIdentity,
    grant: &VerifiedGrant,
    role: SessionRole,
    approved: Permissions,
    purpose: StreamPurpose,
) -> Result<SecureStream, TransportError> {
    if !grant.grant().permissions.contains(approved) || !purpose.permitted(approved) {
        return Err(TransportError::Authentication);
    }
    tx.set_priority(if purpose == StreamPurpose::Control {
        crate::CONTROL_STREAM_PRIORITY
    } else {
        crate::BULK_STREAM_PRIORITY
    })
    .map_err(|e| TransportError::Connection(e.to_string()))?;
    let (local, remote) = match role {
        SessionRole::Host => (grant.grant().host_noise, grant.grant().controller_noise),
        SessionRole::Controller => (grant.grant().controller_noise, grant.grant().host_noise),
    };
    if identity.public != local {
        return Err(TransportError::Authentication);
    }
    use sha2::{Digest, Sha256};
    let mut context = Sha256::new();
    context.update(grant.transcript());
    context.update([match purpose {
        StreamPurpose::Control => 1,
        StreamPurpose::Files => 2,
        StreamPurpose::Clipboard => 3,
    }]);
    context.update([
        u8::from(approved.control),
        u8::from(approved.clipboard),
        u8::from(approved.files),
        u8::from(approved.audio),
    ]);
    let transcript = context.finalize().into();
    let mut noise = match role {
        SessionRole::Controller => identity.initiator(remote, &transcript)?,
        SessionRole::Host => identity.responder(&transcript)?,
    };
    let mut scratch = [0u8; 512];
    match role {
        SessionRole::Controller => {
            let n = noise
                .write_message(&[], &mut scratch)
                .map_err(|_| TransportError::Authentication)?;
            write_raw(&mut tx, &scratch[..n]).await?;
            let response = read_raw(&mut rx, 512).await?;
            if noise
                .read_message(&response, &mut scratch)
                .map_err(|_| TransportError::Authentication)?
                != 0
            {
                return Err(TransportError::Authentication);
            }
        }
        SessionRole::Host => {
            let request = read_raw(&mut rx, 512).await?;
            if noise
                .read_message(&request, &mut scratch)
                .map_err(|_| TransportError::Authentication)?
                != 0
            {
                return Err(TransportError::Authentication);
            }
            let n = noise
                .write_message(&[], &mut scratch)
                .map_err(|_| TransportError::Authentication)?;
            write_raw(&mut tx, &scratch[..n]).await?;
        }
    }
    let cipher = Arc::new(Mutex::new(finish_e2e(noise, remote)?));
    Ok(SecureStream {
        sender: SecureSender {
            stream: tx,
            cipher: cipher.clone(),
        },
        receiver: SecureReceiver { stream: rx, cipher },
    })
}
async fn write_raw(stream: &mut quinn::SendStream, bytes: &[u8]) -> Result<(), TransportError> {
    if bytes.is_empty() || bytes.len() > MAX_CONTROL_BYTES + 16 {
        return Err(foldvia_protocol::ProtocolError::Length.into());
    }
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))?;
    stream
        .write_all(bytes)
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))
}
async fn read_raw(stream: &mut quinn::RecvStream, maximum: usize) -> Result<Bytes, TransportError> {
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))?;
    let n = u32::from_be_bytes(header) as usize;
    if n == 0 || n > maximum {
        return Err(foldvia_protocol::ProtocolError::Length.into());
    }
    let mut data = vec![0; n];
    stream
        .read_exact(&mut data)
        .await
        .map_err(|e| TransportError::Connection(e.to_string()))?;
    Ok(Bytes::from(data))
}
impl SecureSender {
    /// Finish after a terminal encrypted response and wait for transport ACK.
    pub async fn finish_and_wait(&mut self) -> Result<(), TransportError> {
        self.finish()?;
        self.stream
            .stopped()
            .await
            .map_err(|e| TransportError::Connection(e.to_string()))?;
        Ok(())
    }
    pub async fn send(&mut self, plaintext: &[u8]) -> Result<(), TransportError> {
        let encrypted = self
            .cipher
            .lock()
            .map_err(|_| TransportError::State)?
            .encrypt(plaintext)?;
        write_raw(&mut self.stream, &encrypted).await
    }
    pub async fn send_json<T: serde::Serialize>(
        &mut self,
        value: &T,
    ) -> Result<(), TransportError> {
        let plain = serde_json::to_vec(value)
            .map_err(|_| TransportError::Protocol(foldvia_protocol::ProtocolError::Malformed))?;
        self.send(&plain).await
    }
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.stream
            .finish()
            .map_err(|e| TransportError::Connection(e.to_string()))
    }
}
impl SecureReceiver {
    pub async fn receive(&mut self) -> Result<Bytes, TransportError> {
        let encrypted = read_raw(&mut self.stream, MAX_CONTROL_BYTES + 16).await?;
        self.cipher
            .lock()
            .map_err(|_| TransportError::State)?
            .decrypt(&encrypted)
    }
    pub async fn receive_json<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> Result<T, TransportError> {
        serde_json::from_slice(&self.receive().await?)
            .map_err(|_| TransportError::Protocol(foldvia_protocol::ProtocolError::Malformed))
    }
}
