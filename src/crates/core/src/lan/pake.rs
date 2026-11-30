//! OPAQUE is used only for pairing. Noise and media retain their independent keys.
use crate::peer::PeerError;
use opaque_ke::{rand::rngs::OsRng, *};
use zeroize::Zeroize;

pub(super) struct Suite;
impl CipherSuite for Suite {
    type OprfCs = Ristretto255;
    type KeyExchange = TripleDh<Ristretto255, sha2::Sha512>;
    type Ksf = argon2::Argon2<'static>;
}
pub(super) struct Password {
    setup: ServerSetup<Suite>,
    record: ServerRegistration<Suite>,
}
fn auth<T>(value: Result<T, impl std::fmt::Debug>) -> Result<T, PeerError> {
    value.map_err(|_| PeerError::Authorization)
}
impl Password {
    pub fn new(pin: &[u8], id: &[u8]) -> Result<Self, PeerError> {
        let setup = ServerSetup::<Suite>::new(&mut OsRng);
        let start = auth(ClientRegistration::<Suite>::start(&mut OsRng, pin))?;
        let response = auth(ServerRegistration::<Suite>::start(
            &setup,
            start.message,
            id,
        ))?;
        let mut result = auth(start.state.finish(
            &mut OsRng,
            pin,
            response.message,
            Default::default(),
        ))?;
        result.export_key.zeroize();
        Ok(Self {
            setup,
            record: ServerRegistration::finish(result.message),
        })
    }
    pub fn start(
        &self,
        request: &[u8],
        id: &[u8],
        context: &[u8],
    ) -> Result<(ServerLogin<Suite>, Vec<u8>), PeerError> {
        let request = auth(CredentialRequest::deserialize(request))?;
        let result = auth(ServerLogin::start(
            &mut OsRng,
            &self.setup,
            Some(self.record.clone()),
            request,
            id,
            ServerLoginParameters {
                context: Some(context),
                ..Default::default()
            },
        ))?;
        Ok((result.state, result.message.serialize().to_vec()))
    }
}
pub(super) fn client_start(pin: &[u8]) -> Result<(ClientLogin<Suite>, Vec<u8>), PeerError> {
    let result = auth(ClientLogin::start(&mut OsRng, pin))?;
    Ok((result.state, result.message.serialize().to_vec()))
}
pub(super) fn client_finish(
    state: ClientLogin<Suite>,
    pin: &[u8],
    response: &[u8],
    context: &[u8],
) -> Result<Vec<u8>, PeerError> {
    let response = auth(CredentialResponse::deserialize(response))?;
    let mut result = auth(state.finish(
        &mut OsRng,
        pin,
        response,
        ClientLoginFinishParameters {
            context: Some(context),
            ..Default::default()
        },
    ))?;
    result.session_key.zeroize();
    result.export_key.zeroize();
    Ok(result.message.serialize().to_vec())
}
pub(super) fn server_finish(
    state: ServerLogin<Suite>,
    response: &[u8],
    context: &[u8],
) -> Result<(), PeerError> {
    let finalization = auth(CredentialFinalization::deserialize(response))?;
    let mut result = auth(state.finish(
        finalization,
        ServerLoginParameters {
            context: Some(context),
            ..Default::default()
        },
    ))?;
    result.session_key.zeroize();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pairing_is_bound_to_connection_and_identities() {
        let password = Password::new(b"123456", b"host").unwrap();
        let (client, request) = client_start(b"123456").unwrap();
        let (_, response) = password
            .start(
                &request,
                b"host",
                b"TLS exporter and both signed identities A",
            )
            .unwrap();
        assert!(
            client_finish(
                client,
                b"123456",
                &response,
                b"TLS exporter and both signed identities B"
            )
            .is_err()
        );
    }
}
