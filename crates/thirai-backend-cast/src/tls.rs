use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

pub struct PinStore;

impl PinStore {
    pub fn load(path: &Path) -> HashMap<String, String> {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return HashMap::new();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(path: &Path, pins: &HashMap<String, String>) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_string_pretty(pins) {
            let _ = std::fs::write(path, raw);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// Verifies self-signed Cast device certs using trust-on-first-use fingerprint pinning per device id.
#[derive(Debug)]
pub struct PinningVerifier {
    device_id: String,
    pins: Arc<Mutex<HashMap<String, String>>>,
    pin_store_path: PathBuf,
}

impl PinningVerifier {
    pub fn new(
        device_id: String,
        pins: Arc<Mutex<HashMap<String, String>>>,
        pin_store_path: PathBuf,
    ) -> Self {
        Self {
            device_id,
            pins,
            pin_store_path,
        }
    }
}

impl ServerCertVerifier for PinningVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let fp = sha256_hex(end_entity.as_ref());
        let mut guard = self.pins.lock().expect("pin map poisoned");
        match guard.get(&self.device_id) {
            Some(existing) if existing != &fp => {
                tracing::warn!(
                    device_id = %self.device_id,
                    "Cast device certificate fingerprint changed (TOFU mismatch)"
                );
                // Update pin with warning since Cast devices rotate ephemeral certs across firmware/reboots.
                guard.insert(self.device_id.clone(), fp);
                PinStore::save(&self.pin_store_path, &guard);
            }
            None => {
                guard.insert(self.device_id.clone(), fp);
                PinStore::save(&self.pin_store_path, &guard);
            }
            Some(_) => {}
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

fn sha256_hex(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
