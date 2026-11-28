use super::*;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData,
};
use std::net::IpAddr;
use std::time::{Duration, SystemTime};
use time::{Duration as TimeDuration, OffsetDateTime};
use x509_parser::prelude::FromDer;

mod fs;
pub(in crate::server) use fs::CertificateLock;
use fs::{atomic_write, restrict_directory};

const CERT_LIFETIME_DAYS: u32 = 90;
const CA_LIFETIME_DAYS: u32 = 3650;

struct LocalCa {
    certificate_der: Vec<u8>,
    key: KeyPair,
}

impl LocalCa {
    fn issuer(&self) -> io::Result<Issuer<'_, &KeyPair>> {
        Issuer::from_ca_cert_der(&self.certificate_der.as_slice().into(), &self.key)
            .map_err(rcgen_error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::server) enum CertificateSource {
    LocalCa,
    Acme,
}

impl CertificateSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::LocalCa => "local-placeholder",
            Self::Acme => "acme",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "local-placeholder" | "local" => Some(Self::LocalCa),
            "acme" => Some(Self::Acme),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(in crate::server) struct CertificatePaths {
    pub(in crate::server) cert: PathBuf,
    pub(in crate::server) key: PathBuf,
}

impl CertificatePaths {
    fn source_path(&self) -> PathBuf {
        self.cert.with_extension("source")
    }

    pub(in crate::server) fn source(&self) -> Option<CertificateSource> {
        std::fs::read_to_string(self.source_path())
            .ok()
            .and_then(|value| CertificateSource::parse(&value))
    }

    pub(in crate::server) fn is_fresh(&self, names: &[String], renew_before: Duration) -> bool {
        certificate_is_fresh(&self.cert, names, renew_before)
    }

    pub(in crate::server) fn is_usable(&self, names: &[String], renew_before: Duration) -> bool {
        certificate_matches_private_key(&self.cert, &self.key) && self.is_fresh(names, renew_before)
    }
}

pub(in crate::server) fn certificate_paths(cert_dir: &Path, names: &[String]) -> CertificatePaths {
    let mut hasher = Sha1::new();
    for name in names {
        hasher.update(name.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let stem = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let directory = cert_dir.join("certs");
    CertificatePaths {
        cert: directory.join(format!("{stem}.crt")),
        key: directory.join(format!("{stem}.key")),
    }
}

pub(in crate::server) fn ensure_local_certificate(
    cert_dir: &Path,
    names: &[String],
    renew_before: Duration,
) -> io::Result<CertificatePaths> {
    std::fs::create_dir_all(cert_dir.join("certs"))?;
    restrict_directory(cert_dir)?;
    let paths = certificate_paths(cert_dir, names);
    let local_ca_missing =
        paths.source() != Some(CertificateSource::Acme) && load_local_ca(cert_dir).is_none();
    if paths.is_usable(names, renew_before) && !local_ca_missing {
        return Ok(paths);
    }
    let _lock =
        match CertificateLock::acquire(&cert_dir.join(".auto-https.lock"), Duration::from_secs(10))
        {
            Ok(lock) => lock,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && !local_ca_missing
                    && paths.is_usable(names, Duration::ZERO) =>
            {
                // Another process is refreshing the certificate. Keep serving the
                // current still-valid certificate instead of failing startup.
                return Ok(paths);
            }
            Err(error) => return Err(error),
        };
    let local_ca_missing =
        paths.source() != Some(CertificateSource::Acme) && load_local_ca(cert_dir).is_none();
    if paths.is_usable(names, renew_before) && !local_ca_missing {
        return Ok(paths);
    }
    // Keep a still-current ACME certificate in service while the renewal
    // manager obtains a replacement. Replacing it with a local placeholder
    // would introduce a trust failure during every renewal window.
    if paths.source() == Some(CertificateSource::Acme) && paths.is_usable(names, Duration::ZERO) {
        return Ok(paths);
    }
    generate_local_certificate(cert_dir, &paths, names)?;
    Ok(paths)
}

fn generate_local_certificate(
    cert_dir: &Path,
    paths: &CertificatePaths,
    names: &[String],
) -> io::Result<()> {
    std::fs::create_dir_all(cert_dir.join("certs"))?;
    restrict_directory(cert_dir)?;
    let ca = load_or_create_local_ca(cert_dir)?;
    let leaf_key = generate_key_pair()?;
    let issuer = ca.issuer()?;
    let certificate = leaf_params(names)?
        .signed_by(&leaf_key, &issuer)
        .map_err(rcgen_error)?;

    atomic_write(&paths.cert, certificate.pem().as_bytes(), 0o644)?;
    atomic_write(&paths.key, leaf_key.serialize_pem().as_bytes(), 0o600)?;
    atomic_write(
        &paths.source_path(),
        CertificateSource::LocalCa.as_str().as_bytes(),
        0o644,
    )?;
    Ok(())
}

fn load_or_create_local_ca(cert_dir: &Path) -> io::Result<LocalCa> {
    let cert_path = cert_dir.join("local-ca.crt");
    let key_path = cert_dir.join("local-ca.key");
    if let Some(pair) = load_local_ca(cert_dir) {
        return Ok(pair);
    }

    let key = generate_key_pair()?;
    let certificate = local_ca_params().self_signed(&key).map_err(rcgen_error)?;
    atomic_write(&cert_path, certificate.pem().as_bytes(), 0o644)?;
    atomic_write(&key_path, key.serialize_pem().as_bytes(), 0o600)?;
    Ok(LocalCa {
        certificate_der: certificate.der().to_vec(),
        key,
    })
}

fn load_local_ca(cert_dir: &Path) -> Option<LocalCa> {
    let certificate_der = read_certificate_der(&cert_dir.join("local-ca.crt"))?;
    let key_pem = std::fs::read_to_string(cert_dir.join("local-ca.key")).ok()?;
    let key = KeyPair::from_pem(&key_pem).ok()?;
    let (_, certificate) =
        x509_parser::certificate::X509Certificate::from_der(&certificate_der).ok()?;
    let basic_constraints = certificate.basic_constraints().ok().flatten()?;
    if !basic_constraints.value.ca
        || certificate.tbs_certificate.subject.as_raw()
            != certificate.tbs_certificate.issuer.as_raw()
        || certificate.verify_signature(None).is_err()
        || certificate.tbs_certificate.subject_pki.raw != key.subject_public_key_info().as_slice()
        || !certificate_is_current(&certificate)
    {
        return None;
    }
    Some(LocalCa {
        certificate_der,
        key,
    })
}

fn local_ca_params() -> CertificateParams {
    let now = OffsetDateTime::now_utc();
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, "Starling Local CA");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "Starling Development");
    params.not_before = now;
    params.not_after = now + TimeDuration::days(i64::from(CA_LIFETIME_DAYS));
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params
}

fn leaf_params(names: &[String]) -> io::Result<CertificateParams> {
    let now = OffsetDateTime::now_utc();
    let mut params = CertificateParams::new(names.to_vec()).map_err(rcgen_error)?;
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, common_name(names));
    params.not_before = now;
    params.not_after = now + TimeDuration::days(i64::from(CERT_LIFETIME_DAYS));
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    Ok(params)
}

fn common_name(names: &[String]) -> String {
    names
        .first()
        .map(String::as_str)
        .unwrap_or("localhost")
        .trim_start_matches("*.")
        .chars()
        .take(64)
        .collect()
}

fn generate_key_pair() -> io::Result<KeyPair> {
    KeyPair::generate().map_err(rcgen_error)
}

pub(in crate::server) fn certificate_is_fresh(
    cert_path: &Path,
    names: &[String],
    renew_before: Duration,
) -> bool {
    let Some(der) = read_certificate_der(cert_path) else {
        return false;
    };
    let Ok((_, parsed)) = x509_parser::certificate::X509Certificate::from_der(&der) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let not_before = parsed.validity().not_before.timestamp();
    let not_after = parsed.validity().not_after.timestamp();
    if not_before > now + 300 || not_after <= now + renew_before.as_secs() as i64 {
        return false;
    }
    let Some(san) = parsed.subject_alternative_name().ok().flatten() else {
        return false;
    };
    let mut present_dns = std::collections::HashSet::new();
    let mut present_ips = std::collections::HashSet::new();
    for name in &san.value.general_names {
        match name {
            x509_parser::extensions::GeneralName::DNSName(name) => {
                present_dns.insert(name.to_ascii_lowercase());
            }
            x509_parser::extensions::GeneralName::IPAddress(bytes) => {
                if let Ok(octets) = <[u8; 4]>::try_from(*bytes) {
                    present_ips.insert(IpAddr::from(octets));
                } else if let Ok(octets) = <[u8; 16]>::try_from(*bytes) {
                    present_ips.insert(IpAddr::from(octets));
                }
            }
            _ => {}
        }
    }
    names.iter().all(|name| {
        name.parse::<IpAddr>().map_or_else(
            |_| present_dns.contains(&name.to_ascii_lowercase()),
            |address| present_ips.contains(&address),
        )
    })
}

fn certificate_matches_private_key(cert_path: &Path, key_path: &Path) -> bool {
    let Some(certificate_der) = read_certificate_der(cert_path) else {
        return false;
    };
    let Ok(key_pem) = std::fs::read_to_string(key_path) else {
        return false;
    };
    let Ok(key) = KeyPair::from_pem(&key_pem) else {
        return false;
    };
    let Ok((_, certificate)) =
        x509_parser::certificate::X509Certificate::from_der(&certificate_der)
    else {
        return false;
    };
    certificate.tbs_certificate.subject_pki.raw == key.subject_public_key_info().as_slice()
}

fn certificate_is_current(certificate: &x509_parser::certificate::X509Certificate<'_>) -> bool {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let not_before = certificate.validity().not_before.timestamp();
    let not_after = certificate.validity().not_after.timestamp();
    not_before <= now + 300 && not_after > now
}

fn read_certificate_der(path: &Path) -> Option<Vec<u8>> {
    let pem = std::fs::read(path).ok()?;
    let mut reader = std::io::BufReader::new(pem.as_slice());
    rustls_pemfile::certs(&mut reader)
        .next()?
        .ok()
        .map(|certificate| certificate.as_ref().to_vec())
}

pub(in crate::server) fn write_acme_certificate(
    paths: &CertificatePaths,
    certificate_pem: &[u8],
    private_key_pem: &[u8],
) -> io::Result<()> {
    if let Some(parent) = paths.cert.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(&paths.cert, certificate_pem, 0o644)?;
    atomic_write(&paths.key, private_key_pem, 0o600)?;
    atomic_write(
        &paths.source_path(),
        CertificateSource::Acme.as_str().as_bytes(),
        0o644,
    )?;
    Ok(())
}

fn rcgen_error(error: rcgen::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests;
