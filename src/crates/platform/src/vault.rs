//! Private material is protected by the current OS user. No machine-wide DPAPI.
use crate::{PlatformError, load_settings, save_settings};
use serde::{Deserialize, Serialize};
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u16,
    protection: String,
    data: Vec<u8>,
}

pub fn load(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, PlatformError> {
    let Some(envelope) = load_settings::<Envelope>(path)? else {
        return Ok(None);
    };
    if envelope.version != 1 {
        return Err(PlatformError::Native("unsupported vault version".into()));
    }
    #[cfg(windows)]
    {
        if envelope.protection != "windows-dpapi-user" {
            return Err(PlatformError::Native(
                "vault belongs to another platform".into(),
            ));
        }
        Ok(Some(Zeroizing::new(dpapi(&envelope.data, false)?)))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if envelope.protection != "unix-private-file"
            || std::fs::metadata(path)?.permissions().mode() & 0o077 != 0
        {
            return Err(PlatformError::Native(
                "vault requires a private 0600 file".into(),
            ));
        }
        Ok(Some(Zeroizing::new(envelope.data)))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(PlatformError::Unsupported)
    }
}
pub fn save(path: &Path, plaintext: &[u8]) -> Result<(), PlatformError> {
    if plaintext.is_empty() || plaintext.len() > 8192 {
        return Err(PlatformError::Native("invalid vault payload length".into()));
    }
    #[cfg(windows)]
    let envelope = Envelope {
        version: 1,
        protection: "windows-dpapi-user".into(),
        data: dpapi(plaintext, true)?,
    };
    #[cfg(unix)]
    let envelope = Envelope {
        version: 1,
        protection: "unix-private-file".into(),
        data: plaintext.to_vec(),
    };
    #[cfg(not(any(windows, unix)))]
    {
        return Err(PlatformError::Unsupported);
    }
    save_settings(path, &envelope)
}
#[cfg(windows)]
fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>, PlatformError> {
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
        },
        core::PCWSTR,
    };
    use zeroize::Zeroize;
    let input = CRYPT_INTEGER_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| PlatformError::Native("vault too large".into()))?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // All pointers live throughout the call. The API allocates output with LocalAlloc.
    let result = unsafe {
        if protect {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    result.map_err(|e| PlatformError::Native(format!("OS vault protection failed: {e}")))?;
    // Successful DPAPI guarantees cbData bytes at pbData; copy once, scrub decrypted
    // unmanaged memory, and release exactly once with its documented allocator.
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let value = bytes.to_vec();
    if !protect {
        bytes.zeroize();
    }
    unsafe { LocalFree(Some(HLOCAL(output.pbData.cast()))) };
    Ok(value)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_os_vault_roundtrip_and_corruption_is_not_reset() {
        let directory =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/vault");
        let path = directory.join(format!("{}.json", std::process::id()));
        let private = Zeroizing::new(vec![0x47u8; 64]);
        save(&path, &private).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().as_slice(), private.as_slice());
        let mut envelope: Envelope = load_settings(&path).unwrap().unwrap();
        #[cfg(windows)]
        assert_ne!(envelope.data, private.as_slice());
        envelope.version = 99;
        save_settings(&path, &envelope).unwrap();
        assert!(load(&path).is_err());
    }
}
