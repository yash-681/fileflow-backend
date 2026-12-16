//! This computer's sharing identity: a self-signed certificate and its key,
//! created once. The device ID other computers pin is derived from the
//! certificate, so it can't be claimed by anyone without the key.
//!
//! The private key lives in the OS keychain (macOS Keychain, Windows
//! Credential Manager) when `KeyStore::Keychain` is used, which the app does
//! in release builds. Otherwise (debug builds, tests, Linux, or if the
//! keychain is unavailable) it is a file in the app data folder readable
//! only by the user (0600). A key file found when the keychain is in use is
//! moved into the keychain and deleted. The certificate is public and always
//! a file.

use std::io;
use std::path::Path;

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

const CERT_FILE: &str = "identity-cert.der";
const KEY_FILE: &str = "identity-key.der";

pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivatePkcs8KeyDer<'static>,
    pub device_id: String,
}

/// Where the private key is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStore {
    /// A 0600 file next to the certificate.
    File,
    /// The OS keychain, under this service name (one entry per data folder).
    Keychain { service: String },
}

fn keychain_entry(service: &str) -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(service, "device-identity-key")
}

impl Identity {
    /// Load the identity, creating it on first run, with the key where
    /// `store` says (falling back to a file if the keychain fails).
    pub fn load(dir: &Path, store: &KeyStore) -> io::Result<Self> {
        let KeyStore::Keychain { service } = store else {
            return Self::load_or_create(dir);
        };
        // Only macOS and Windows have a real keychain backend compiled in;
        // elsewhere the keyring crate would keep the key in memory only.
        if !cfg!(any(target_os = "macos", target_os = "windows")) {
            return Self::load_or_create(dir);
        }
        match Self::load_keychain(dir, service) {
            Ok(id) => Ok(id),
            Err(e) => {
                tracing::warn!(error = %e, "keychain unavailable; keeping the device key in a file");
                Self::load_or_create(dir)
            }
        }
    }

    fn load_keychain(dir: &Path, service: &str) -> Result<Self, String> {
        let entry = keychain_entry(service).map_err(|e| e.to_string())?;
        let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        let cert = std::fs::read(&cert_path).ok();
        match (entry.get_secret(), cert) {
            (Ok(key), Some(cert)) => {
                // A leftover file from before the move: remove it.
                let _ = std::fs::remove_file(&key_path);
                return Ok(Self::from_der(cert, key));
            }
            (Err(keyring::Error::NoEntry), Some(cert)) => {
                if let Ok(key) = std::fs::read(&key_path) {
                    entry.set_secret(&key).map_err(|e| e.to_string())?;
                    if entry.get_secret().ok().as_deref() == Some(&key[..]) {
                        let _ = std::fs::remove_file(&key_path);
                        tracing::info!("moved the device key into the keychain");
                    }
                    return Ok(Self::from_der(cert, key));
                }
            }
            (Err(keyring::Error::NoEntry), None) | (Ok(_), None) => {}
            (Err(e), _) => return Err(e.to_string()),
        }
        // First run (or the certificate is gone): new identity.
        let id = Self::generate();
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        entry
            .set_secret(id.key.secret_pkcs8_der())
            .map_err(|e| e.to_string())?;
        std::fs::write(&cert_path, id.cert.as_ref()).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&key_path);
        Ok(id)
    }

    /// Remove the keychain entry (tests, or resetting the device identity).
    pub fn forget_keychain(service: &str) {
        if let Ok(e) = keychain_entry(service) {
            let _ = e.delete_credential();
        }
    }

    /// Load the identity from `dir` (key in a file), creating it on first run.
    pub fn load_or_create(dir: &Path) -> io::Result<Self> {
        let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        if let (Ok(cert), Ok(key)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(Self::from_der(cert, key));
        }
        let id = Self::generate();
        std::fs::create_dir_all(dir)?;
        write_private(&key_path, id.key.secret_pkcs8_der())?;
        std::fs::write(&cert_path, id.cert.as_ref())?;
        Ok(id)
    }

    pub fn generate() -> Self {
        let key = rcgen::KeyPair::generate().expect("key generation");
        let mut params = rcgen::CertificateParams::new(vec!["fileporter.local".to_string()])
            .expect("certificate params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "FilePorter device");
        // Identity, not a CA: validity is long because pinning, not expiry,
        // is what makes it trustworthy.
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(2124, 1, 1);
        let cert = params.self_signed(&key).expect("self-signed certificate");
        Self::from_der(cert.der().to_vec(), key.serialize_der())
    }

    fn from_der(cert: Vec<u8>, key: Vec<u8>) -> Self {
        let device_id = device_id_of(&cert);
        Self {
            cert: CertificateDer::from(cert),
            key: PrivatePkcs8KeyDer::from(key),
            device_id,
        }
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        f.sync_all()
    }
    #[cfg(not(unix))]
    std::fs::write(path, bytes)
}

/// Device ID: first 16 bytes of the BLAKE3 hash of the certificate, as hex.
pub fn device_id_of(cert_der: &[u8]) -> String {
    hex(&blake3::hash(cert_der).as_bytes()[..16])
}

/// Short fingerprint for the device details panel: "3F9A 1C2B 77E0 4D11".
pub fn fingerprint_of(device_id: &str) -> String {
    device_id
        .chars()
        .take(16)
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>().to_uppercase())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses the real OS keychain; run by hand:
    /// `cargo test -p fp-net keychain -- --ignored`.
    #[test]
    #[ignore]
    fn keychain_store_migrates_and_reloads() {
        let d = tempfile::tempdir().unwrap();
        let service = format!("FilePorter test {}", std::process::id());
        let ks = KeyStore::Keychain {
            service: service.clone(),
        };
        // An identity created before the keychain was used.
        let old = Identity::load_or_create(d.path()).unwrap();
        assert!(d.path().join(KEY_FILE).exists());
        let moved = Identity::load(d.path(), &ks).unwrap();
        assert_eq!(
            moved.device_id, old.device_id,
            "same identity after the move"
        );
        assert!(
            !d.path().join(KEY_FILE).exists(),
            "key file removed once in the keychain"
        );
        let again = Identity::load(d.path(), &ks).unwrap();
        assert_eq!(again.device_id, old.device_id);
        assert_eq!(again.key.secret_pkcs8_der(), old.key.secret_pkcs8_der());
        Identity::forget_keychain(&service);
    }

    #[test]
    fn created_once_then_reloaded_with_private_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(dir.path()).unwrap();
        let b = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.device_id, b.device_id);
        assert_eq!(a.device_id.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_ne!(Identity::generate().device_id, a.device_id);
    }

    #[test]
    fn fingerprint_format() {
        assert_eq!(
            fingerprint_of("3f9a1c2b77e04d11ffff"),
            "3F9A 1C2B 77E0 4D11"
        );
    }
}
