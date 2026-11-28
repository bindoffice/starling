use super::*;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::SecretKey;
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use p256::elliptic_curve::Generate;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Write;

pub(in crate::server) struct AccountKey {
    key: SigningKey,
    jwk: Value,
    thumbprint: String,
}

impl AccountKey {
    pub(in crate::server) fn load_or_create(cert_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(cert_dir)?;
        let path = cert_dir.join("acme-account.key");
        let key = match std::fs::read(&path) {
            Ok(pem) => {
                let pem = std::str::from_utf8(&pem).map_err(crypto_error)?;
                SecretKey::from_pem(pem).map_err(crypto_error)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let key = generate_key()?;
                write_private_key(&path, &key)?;
                key
            }
            Err(error) => return Err(error),
        };
        Self::from_key(key)
    }

    fn from_key(key: SecretKey) -> io::Result<Self> {
        let point = key.public_key().to_sec1_point(false);
        let point = point.as_bytes();
        if point.len() != 65 || point[0] != 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "P-256 public key is not an uncompressed SEC1 point",
            ));
        }
        let x = URL_SAFE_NO_PAD.encode(&point[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&point[33..65]);
        let jwk = json!({"crv": "P-256", "kty": "EC", "x": x, "y": y});
        let canonical = serde_json::to_vec(&jwk)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let thumbprint = URL_SAFE_NO_PAD.encode(<sha2::Sha256 as sha2::Digest>::digest(&canonical));
        Ok(Self {
            key: SigningKey::from(&key),
            jwk,
            thumbprint,
        })
    }

    pub(in crate::server) fn jwk(&self) -> &Value {
        &self.jwk
    }

    pub(in crate::server) fn thumbprint(&self) -> &str {
        &self.thumbprint
    }

    pub(in crate::server) fn sign_jws(
        &self,
        protected: Value,
        payload: &[u8],
    ) -> io::Result<Value> {
        let protected = serde_json::to_vec(&protected)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let protected = URL_SAFE_NO_PAD.encode(protected);
        let payload = URL_SAFE_NO_PAD.encode(payload);
        let signing_input = format!("{protected}.{payload}");
        let signature = sign_es256(&self.key, signing_input.as_bytes())?;
        Ok(json!({
            "protected": protected,
            "payload": payload,
            "signature": URL_SAFE_NO_PAD.encode(signature),
        }))
    }
}

fn generate_key() -> io::Result<SecretKey> {
    Ok(SecretKey::generate())
}

fn sign_es256(key: &SigningKey, message: &[u8]) -> io::Result<Vec<u8>> {
    let signature: p256::ecdsa::Signature = key.try_sign(message).map_err(crypto_error)?;
    Ok(signature.to_bytes().to_vec())
}

fn write_private_key(path: &Path, key: &SecretKey) -> io::Result<()> {
    let pem = key.to_pkcs8_pem(LineEnding::LF).map_err(crypto_error)?;
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        AUTO_HTTPS_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(pem.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn crypto_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::Signature;
    use p256::ecdsa::signature::Verifier;

    #[test]
    fn account_key_has_stable_jwk_and_signature_shape() {
        let directory = std::env::temp_dir().join(format!(
            "starling-acme-key-{}-{}",
            std::process::id(),
            AUTO_HTTPS_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let first = AccountKey::load_or_create(&directory).unwrap();
        let second = AccountKey::load_or_create(&directory).unwrap();
        assert_eq!(first.jwk(), second.jwk());
        assert_eq!(first.thumbprint(), second.thumbprint());
        let jws = first
            .sign_jws(json!({"alg": "ES256", "nonce": "n", "url": "u"}), b"{}")
            .unwrap();
        let protected = jws["protected"].as_str().unwrap();
        let payload = jws["payload"].as_str().unwrap();
        let signature = URL_SAFE_NO_PAD
            .decode(jws["signature"].as_str().unwrap())
            .unwrap();
        assert_eq!(signature.len(), 64);
        let signature = Signature::from_slice(&signature).unwrap();
        first
            .key
            .verifying_key()
            .verify(format!("{protected}.{payload}").as_bytes(), &signature)
            .unwrap();
        let _ = std::fs::remove_dir_all(directory);
    }
}
