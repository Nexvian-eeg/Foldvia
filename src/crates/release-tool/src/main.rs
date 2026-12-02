//! Release signing tool for the Windows installer.
//!
//! It is only used by the release workflow and local packaging checks; the
//! client never contains the private key. Signatures bind the release version
//! and installer digest: `b"foldvia-update-v1\0" || version || 0 || SHA-256(file)`.
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

const DOMAIN: &[u8] = b"foldvia-update-v1\0";
const KEY_ENV: &str = "FOLDVIA_UPDATE_SIGNING_KEY";

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(usage().into());
    };
    match command {
        "keygen" => keygen(args.get(1).map(Path::new)),
        "sign" => {
            let file = args.get(1).ok_or("sign needs a file path")?;
            let version = args.get(2).ok_or("sign needs a release version")?;
            let key_file = args
                .iter()
                .position(|arg| arg == "--key-file")
                .and_then(|index| args.get(index + 1))
                .map(Path::new);
            sign(Path::new(file), version, key_file)
        }
        "verify" => {
            let file = args.get(1).ok_or("verify needs a file path")?;
            let sig = args.get(2).ok_or("verify needs a signature path")?;
            let version = args.get(3).ok_or("verify needs a release version")?;
            let key = args.get(4).ok_or("verify needs a public key")?;
            verify(Path::new(file), Path::new(sig), version, key)
        }
        "verify-release" => {
            let file = args.get(1).ok_or("verify-release needs a file path")?;
            let sig = args.get(2).ok_or("verify-release needs a signature path")?;
            let version = args
                .get(3)
                .ok_or("verify-release needs a release version")?;
            let digest = file_digest(Path::new(file))?;
            let signature = fs::read(sig)?;
            foldvia_core::update::verify_release_digest(version, &digest, &signature)?;
            println!("installer signature matches the updater trust roots");
            Ok(())
        }
        "--help" | "-h" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown command: {other}\n{}", usage()).into()),
    }
}

fn usage() -> &'static str {
    "Foldvia release tool\n\
     \n\
     keygen <seed-file>                              generate an Ed25519 seed file and print the public key\n\
     sign <file> <version> [--key-file <f>]          sign a file; key from the file or FOLDVIA_UPDATE_SIGNING_KEY\n\
     verify <file> <sig> <version> <pubkey>          verify a detached signature"
}

fn keygen(path: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let path = path.ok_or("keygen needs an output seed path")?;
    let signing = SigningKey::generate(&mut rand::rngs::OsRng);
    if path.exists() {
        return Err(format!("refusing to overwrite {}", path.display()).into());
    }
    write_private(path, &hex::encode(signing.to_bytes()))?;
    println!("{}", hex::encode(signing.verifying_key().to_bytes()));
    Ok(())
}

fn sign(
    path: &Path,
    version: &str,
    key_file: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let seed = match key_file {
        Some(path) => fs::read_to_string(path)?,
        None => env::var(KEY_ENV).map_err(|_| format!("{KEY_ENV} is not set"))?,
    };
    let signing = signing_key(seed.trim())?;
    let digest = file_digest(path)?;
    let signature = signing.sign(&message(version, &digest));
    let output = signature_path(path);
    fs::write(&output, format!("{}\n", hex::encode(signature.to_bytes())))?;
    println!("{}", output.display());
    Ok(())
}

fn verify(
    path: &Path,
    signature: &Path,
    version: &str,
    public_key: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let key: [u8; 32] = parse_hex::<32>(public_key.trim()).map_err(|_| "invalid public key")?;
    let verifying = VerifyingKey::from_bytes(&key).map_err(|_| "invalid public key")?;
    let text = fs::read_to_string(signature)?;
    let bytes: [u8; 64] = parse_hex::<64>(text.trim()).map_err(|_| "invalid signature")?;
    let signature = Signature::from_bytes(&bytes);
    let digest = file_digest(path)?;
    verifying
        .verify_strict(&message(version, &digest), &signature)
        .map_err(|_| "signature does not match")?;
    println!("ok");
    Ok(())
}

fn signing_key(seed: &str) -> Result<SigningKey, Box<dyn std::error::Error>> {
    let bytes: [u8; 32] = parse_hex::<32>(seed).map_err(|_| "invalid signing key")?;
    Ok(SigningKey::from_bytes(&bytes))
}

fn message(version: &str, digest: &[u8; 32]) -> Vec<u8> {
    let mut message = Vec::with_capacity(DOMAIN.len() + version.len() + 1 + digest.len());
    message.extend_from_slice(DOMAIN);
    message.extend_from_slice(version.as_bytes());
    message.push(0);
    message.extend_from_slice(digest);
    message
}

fn signature_path(path: &Path) -> PathBuf {
    let mut output = path.as_os_str().to_os_string();
    output.push(".sig");
    PathBuf::from(output)
}

fn file_digest(path: &Path) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut file = BufReader::new(fs::File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn parse_hex<const N: usize>(value: &str) -> Result<[u8; N], ()> {
    if value.len() != N * 2 {
        return Err(());
    }
    let bytes = hex::decode(value).map_err(|_| ())?;
    bytes.try_into().map_err(|_| ())
}

fn write_private(path: &Path, contents: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    writeln!(file, "{contents}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_round_trip_rejects_tampering() {
        let directory = tempfile::tempdir().unwrap();
        let payload = directory.path().join("setup.exe");
        fs::write(&payload, b"MZ installer bytes").unwrap();
        let seed = directory.path().join("seed.hex");
        keygen(Some(&seed)).unwrap();
        sign(&payload, "1.2.3", Some(&seed)).unwrap();
        let public = hex::encode(
            signing_key(fs::read_to_string(&seed).unwrap().trim())
                .unwrap()
                .verifying_key()
                .to_bytes(),
        );
        verify(&payload, &signature_path(&payload), "1.2.3", &public).unwrap();
        assert!(verify(&payload, &signature_path(&payload), "1.2.4", &public).is_err());

        fs::write(&payload, b"MZ tampered").unwrap();
        assert!(verify(&payload, &signature_path(&payload), "1.2.3", &public).is_err());
        assert!(verify(&payload, &signature_path(&payload), "1.2.3", "zz").is_err());
    }

    #[test]
    fn refuses_to_overwrite_an_existing_seed() {
        let directory = tempfile::tempdir().unwrap();
        let seed = directory.path().join("seed.hex");
        fs::write(&seed, "existing").unwrap();
        assert!(keygen(Some(&seed)).is_err());
    }
}
