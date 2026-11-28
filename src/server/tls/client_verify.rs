use super::*;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio_rustls::rustls::server::WebPkiClientVerifier;
use x509_cert::Certificate;
use x509_cert::certificate::Version;
use x509_cert::crl::CertificateList;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::{BasicConstraints, ExtendedKeyUsage, KeyUsage};
use x509_verify::VerifyingKey;

const CLIENT_AUTH_OID: &str = "1.3.6.1.5.5.7.3.2";
const ANY_EXTENDED_KEY_USAGE_OID: &str = "2.5.29.37.0";
const NAME_CONSTRAINTS_OID: &str = "2.5.29.30";
const BASIC_CONSTRAINTS_OID: &str = "2.5.29.19";
const KEY_USAGE_OID: &str = "2.5.29.15";
const EXTENDED_KEY_USAGE_OID: &str = "2.5.29.37";
const SUBJECT_ALT_NAME_OID: &str = "2.5.29.17";

pub(in crate::server) fn build_client_cert_verifier(
    verify: ClientCertificateVerify,
    verify_depth: u32,
    client_certificate: Option<&Path>,
    trusted_certificate: Option<&Path>,
    crl: Option<&Path>,
    provider: &Arc<tokio_rustls::rustls::crypto::CryptoProvider>,
) -> io::Result<Option<Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier>>> {
    let verifier: Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier> = match verify {
        ClientCertificateVerify::Off => return Ok(None),
        ClientCertificateVerify::OptionalNoCa => Arc::new(OptionalNoCaClientVerifier {
            root_hint_subjects: Vec::new(),
            supported_algs: provider.signature_verification_algorithms,
        }),
        ClientCertificateVerify::On | ClientCertificateVerify::Optional => {
            let certificate_path = client_certificate.or(trusted_certificate).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no ssl_client_certificate or ssl_trusted_certificate for ssl_verify_client",
                )
            })?;
            let trust = load_client_trust(&[certificate_path])?;
            let revocation = crl.map(load_client_revocation).transpose()?;
            let mut builder = WebPkiClientVerifier::builder_with_provider(
                Arc::new(trust.roots),
                provider.clone(),
            );
            if let Some(revocation) = &revocation {
                builder = builder
                    .with_crls(revocation.der.clone())
                    .enforce_revocation_expiration();
            }
            let builder = if matches!(verify, ClientCertificateVerify::Optional) {
                builder.allow_unauthenticated()
            } else {
                builder
            };
            let verifier = builder.build().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "cannot configure client certificate verification from {}: {error}",
                        certificate_path.display()
                    ),
                )
            })?;
            Arc::new(AcceptCaClientVerifier {
                inner: verifier,
                chain: ClientChainVerifier::new(
                    trust.certificates,
                    revocation
                        .map(|revocation| revocation.certificates)
                        .unwrap_or_default(),
                ),
            })
        }
    };

    Ok(Some(Arc::new(VerifyDepthClientVerifier {
        inner: verifier,
        max_depth: verify_depth as usize,
    })))
}

pub(in crate::server) fn build_mail_client_cert_verifier(
    verify: ClientCertificateVerify,
    client_certificate: Option<&Path>,
    provider: &Arc<tokio_rustls::rustls::crypto::CryptoProvider>,
) -> io::Result<Option<Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier>>> {
    if verify == ClientCertificateVerify::Off {
        return Ok(None);
    }

    let root_hint_subjects = match client_certificate {
        Some(path) => load_root_certificates(path)?.subjects(),
        None => Vec::new(),
    };
    Ok(Some(Arc::new(MailClientCertVerifier {
        root_hint_subjects,
        supported_algs: provider.signature_verification_algorithms,
    })))
}

pub(in crate::server) fn build_mail_client_certificate_verifier(
    verify: ClientCertificateVerify,
    verify_depth: u32,
    client_certificate: Option<&Path>,
    trusted_certificate: Option<&Path>,
    crl: Option<&Path>,
    provider: &Arc<tokio_rustls::rustls::crypto::CryptoProvider>,
) -> io::Result<Option<Arc<MailClientCertificateVerifier>>> {
    if verify == ClientCertificateVerify::Off {
        return Ok(None);
    }

    let paths = client_trust_paths(client_certificate, trusted_certificate);
    let trust = load_client_trust(&paths)?;
    let revocation = crl.map(load_client_revocation).transpose()?;
    let mut builder =
        WebPkiClientVerifier::builder_with_provider(Arc::new(trust.roots), provider.clone());
    if let Some(revocation) = &revocation {
        builder = builder
            .with_crls(revocation.der.clone())
            .enforce_revocation_expiration();
    }
    let inner = builder.build().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot configure mail client certificate verification: {error}"),
        )
    })?;
    Ok(Some(Arc::new(MailClientCertificateVerifier {
        max_depth: verify_depth as usize,
        inner,
        chain: ClientChainVerifier::new(
            trust.certificates,
            revocation
                .map(|revocation| revocation.certificates)
                .unwrap_or_default(),
        ),
    })))
}

fn client_trust_paths<'a>(
    client_certificate: Option<&'a Path>,
    trusted_certificate: Option<&'a Path>,
) -> Vec<&'a Path> {
    let mut paths = Vec::with_capacity(2);
    for path in [client_certificate, trusted_certificate]
        .into_iter()
        .flatten()
    {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::server) enum MailClientCertificateStatus {
    None,
    Success,
    Failed(String),
}

impl MailClientCertificateStatus {
    pub(in crate::server) fn as_auth_http_value(&self) -> String {
        match self {
            Self::None => "NONE".into(),
            Self::Success => "SUCCESS".into(),
            Self::Failed(error) => format!("FAILED:{error}"),
        }
    }
}

pub(in crate::server) struct MailClientCertificateVerifier {
    max_depth: usize,
    inner: Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier>,
    chain: ClientChainVerifier,
}

impl MailClientCertificateVerifier {
    pub(in crate::server) fn verify(
        &self,
        certificates: &[CertificateDer<'_>],
    ) -> MailClientCertificateStatus {
        let Some(end_entity) = certificates.first() else {
            return MailClientCertificateStatus::None;
        };
        if certificates.len().saturating_sub(1) >= self.max_depth {
            return MailClientCertificateStatus::Failed(format!(
                "certificate chain exceeds ssl_verify_depth {}",
                self.max_depth
            ));
        }

        let now = tokio_rustls::rustls::pki_types::UnixTime::now();
        match self
            .inner
            .verify_client_cert(end_entity, &certificates[1..], now)
        {
            Ok(_) => MailClientCertificateStatus::Success,
            Err(error) if is_unsupported_end_entity(&error) => {
                match self.chain.verify(end_entity, &certificates[1..], now) {
                    Ok(()) => MailClientCertificateStatus::Success,
                    Err(error) => MailClientCertificateStatus::Failed(error),
                }
            }
            Err(error) => MailClientCertificateStatus::Failed(client_certificate_error(&error)),
        }
    }
}

#[derive(Debug)]
struct MailClientCertVerifier {
    root_hint_subjects: Vec<tokio_rustls::rustls::DistinguishedName>,
    supported_algs: tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms,
}

impl tokio_rustls::rustls::server::danger::ClientCertVerifier for MailClientCertVerifier {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[tokio_rustls::rustls::DistinguishedName] {
        &self.root_hint_subjects
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::server::danger::ClientCertVerified, tokio_rustls::rustls::Error>
    {
        Ok(tokio_rustls::rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.supported_algs,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.supported_algs,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

#[derive(Debug)]
struct AcceptCaClientVerifier {
    inner: Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier>,
    chain: ClientChainVerifier,
}

impl tokio_rustls::rustls::server::danger::ClientCertVerifier for AcceptCaClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[tokio_rustls::rustls::DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::server::danger::ClientCertVerified, tokio_rustls::rustls::Error>
    {
        match self
            .inner
            .verify_client_cert(end_entity, intermediates, now)
        {
            Ok(verified) => Ok(verified),
            Err(error) if is_unsupported_end_entity(&error) => self
                .chain
                .verify(end_entity, intermediates, now)
                .map(|()| tokio_rustls::rustls::server::danger::ClientCertVerified::assertion())
                .map_err(|_| {
                    tokio_rustls::rustls::Error::InvalidCertificate(
                        tokio_rustls::rustls::CertificateError::ApplicationVerificationFailure,
                    )
                }),
            Err(error) => Err(error),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }
}

#[derive(Debug)]
struct ClientChainVerifier {
    roots: Vec<Certificate>,
    crls: Vec<CertificateList>,
}

impl ClientChainVerifier {
    fn new(roots: Vec<Certificate>, crls: Vec<CertificateList>) -> Self {
        Self { roots, crls }
    }

    fn verify(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<(), String> {
        if !self.crls.is_empty() {
            return Err("client certificate verification fallback does not support CRLs".into());
        }
        let end_entity = Certificate::from_der(end_entity.as_ref())
            .map_err(|_| "invalid client certificate".to_string())?;
        let intermediates = intermediates
            .iter()
            .map(|certificate| Certificate::from_der(certificate.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "invalid client certificate chain".to_string())?;
        let now = unix_time(now);
        let path = self.build_path(end_entity, &intermediates)?;
        self.validate_path(&path, now)
    }

    fn build_path(
        &self,
        end_entity: Certificate,
        intermediates: &[Certificate],
    ) -> Result<Vec<Certificate>, String> {
        let mut path = vec![end_entity.clone()];
        if self.is_trust_anchor(&end_entity) {
            return Ok(path);
        }
        let mut visited = HashSet::new();
        if self.build_path_inner(&end_entity, intermediates, &mut path, &mut visited) {
            Ok(path)
        } else {
            Err("unable to get local issuer certificate".into())
        }
    }

    fn build_path_inner(
        &self,
        certificate: &Certificate,
        intermediates: &[Certificate],
        path: &mut Vec<Certificate>,
        visited: &mut HashSet<Vec<u8>>,
    ) -> bool {
        for candidate in intermediates.iter().chain(&self.roots) {
            if !certificate_issued_by(certificate, candidate) {
                continue;
            }
            let Ok(der) = candidate.to_der() else {
                continue;
            };
            if !visited.insert(der) {
                continue;
            }
            path.push(candidate.clone());
            if self.is_trust_anchor(candidate)
                || self.build_path_inner(candidate, intermediates, path, visited)
            {
                return true;
            }
            path.pop();
        }
        false
    }

    fn validate_path(&self, path: &[Certificate], now: SystemTime) -> Result<(), String> {
        for certificate in path {
            validate_supported_extensions(certificate)?;
            validate_validity(certificate, now)?;
        }
        validate_client_usage(&path[0])?;
        for (index, certificate) in path.iter().enumerate().skip(1) {
            validate_ca(certificate, index == path.len() - 1)?;
        }
        for index in 1..path.len() {
            if let Some(path_len) = basic_constraints(&path[index])
                .and_then(|constraints| constraints.path_len_constraint)
            {
                let below = path[1..index]
                    .iter()
                    .filter(|certificate| !is_self_issued(certificate))
                    .count();
                if below > usize::from(path_len) {
                    return Err("invalid CA certificate".into());
                }
            }
        }
        if !self.crls.is_empty() {
            for index in 0..path.len().saturating_sub(1) {
                self.validate_revocation(&path[index], &path[index + 1], now)?;
            }
        }
        Ok(())
    }

    fn validate_revocation(
        &self,
        certificate: &Certificate,
        issuer: &Certificate,
        now: SystemTime,
    ) -> Result<(), String> {
        if issuer
            .tbs_certificate()
            .get_extension::<KeyUsage>()
            .ok()
            .flatten()
            .is_some_and(|(_, usage)| !usage.crl_sign())
        {
            return Err("issuer certificate does not allow CRL signing".into());
        }

        let serial = certificate.tbs_certificate().serial_number().as_bytes();
        let candidates = self
            .crls
            .iter()
            .filter(|crl| crl.tbs_cert_list.issuer == *issuer.tbs_certificate().subject())
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err("unable to get certificate CRL".into());
        }

        let mut saw_valid_crl = false;
        for crl in candidates {
            let signature_valid = VerifyingKey::try_from(issuer)
                .ok()
                .is_some_and(|key| key.verify(crl).is_ok());
            if !signature_valid || !crl_is_current(crl, now) {
                continue;
            }
            saw_valid_crl = true;
            if crl
                .tbs_cert_list
                .revoked_certificates
                .iter()
                .flatten()
                .any(|revoked| revoked.serial_number.as_bytes() == serial)
            {
                return Err("certificate revoked".into());
            }
        }
        if saw_valid_crl {
            Ok(())
        } else {
            Err("certificate revocation list has expired".into())
        }
    }

    fn is_trust_anchor(&self, certificate: &Certificate) -> bool {
        let Ok(der) = certificate.to_der() else {
            return false;
        };
        self.roots
            .iter()
            .any(|root| root.to_der().is_ok_and(|root| root == der))
    }
}

fn validate_supported_extensions(certificate: &Certificate) -> Result<(), String> {
    if certificate.tbs_certificate().version() != Version::V3 {
        return Err("unsupported certificate version".into());
    }
    for extension in certificate
        .tbs_certificate()
        .extensions()
        .into_iter()
        .flatten()
    {
        let oid = extension.extn_id.to_string();
        if oid == NAME_CONSTRAINTS_OID {
            return Err("name constraints are not supported by the fallback verifier".into());
        }
        if extension.critical
            && !matches!(
                oid.as_str(),
                BASIC_CONSTRAINTS_OID
                    | KEY_USAGE_OID
                    | EXTENDED_KEY_USAGE_OID
                    | SUBJECT_ALT_NAME_OID
            )
        {
            return Err("unhandled critical certificate extension".into());
        }
    }
    Ok(())
}

fn certificate_issued_by(certificate: &Certificate, issuer: &Certificate) -> bool {
    certificate.tbs_certificate().issuer() == issuer.tbs_certificate().subject()
        && certificate.tbs_certificate().signature() == certificate.signature_algorithm()
        && VerifyingKey::try_from(issuer)
            .ok()
            .is_some_and(|key| key.verify(certificate).is_ok())
}

fn validate_client_usage(certificate: &Certificate) -> Result<(), String> {
    if certificate
        .tbs_certificate()
        .get_extension::<KeyUsage>()
        .ok()
        .flatten()
        .is_some_and(|(_, usage)| !usage.digital_signature())
    {
        return Err("unsupported certificate purpose".into());
    }
    let Some((_, usages)) = certificate
        .tbs_certificate()
        .get_extension::<ExtendedKeyUsage>()
        .map_err(|_| "invalid client certificate extensions".to_string())?
    else {
        return Ok(());
    };
    let client_auth = CLIENT_AUTH_OID
        .parse()
        .expect("the client authentication OID is valid");
    let any_usage = ANY_EXTENDED_KEY_USAGE_OID
        .parse()
        .expect("the anyExtendedKeyUsage OID is valid");
    if usages.0.contains(&client_auth) || usages.0.contains(&any_usage) {
        Ok(())
    } else {
        Err("unsupported certificate purpose".into())
    }
}

fn validate_ca(certificate: &Certificate, trust_anchor: bool) -> Result<(), String> {
    let constraints = basic_constraints(certificate);
    if constraints
        .as_ref()
        .is_some_and(|constraints| !constraints.ca)
    {
        return Err("invalid CA certificate".into());
    }
    if constraints.is_none() && !trust_anchor {
        return Err("invalid CA certificate".into());
    }
    if certificate
        .tbs_certificate()
        .get_extension::<KeyUsage>()
        .ok()
        .flatten()
        .is_some_and(|(_, usage)| !usage.key_cert_sign())
    {
        return Err("invalid CA certificate".into());
    }
    Ok(())
}

fn basic_constraints(certificate: &Certificate) -> Option<BasicConstraints> {
    certificate
        .tbs_certificate()
        .get_extension::<BasicConstraints>()
        .ok()
        .flatten()
        .map(|(_, constraints)| constraints)
}

fn validate_validity(certificate: &Certificate, now: SystemTime) -> Result<(), String> {
    let validity = certificate.tbs_certificate().validity();
    if now < validity.not_before.to_system_time() {
        Err("certificate is not yet valid".into())
    } else if now > validity.not_after.to_system_time() {
        Err("certificate has expired".into())
    } else {
        Ok(())
    }
}

fn crl_is_current(crl: &CertificateList, now: SystemTime) -> bool {
    let this_update = crl.tbs_cert_list.this_update.to_system_time();
    let next_update = crl
        .tbs_cert_list
        .next_update
        .map(|next_update| next_update.to_system_time());
    this_update <= now && next_update.is_some_and(|next_update| now <= next_update)
}

fn is_self_issued(certificate: &Certificate) -> bool {
    certificate.tbs_certificate().issuer() == certificate.tbs_certificate().subject()
}

fn unix_time(time: tokio_rustls::rustls::pki_types::UnixTime) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(time.as_secs())
}

fn is_unsupported_end_entity(error: &tokio_rustls::rustls::Error) -> bool {
    matches!(
        error,
        tokio_rustls::rustls::Error::InvalidCertificate(
            tokio_rustls::rustls::CertificateError::Other(_)
        )
    )
}

fn client_certificate_error(error: &tokio_rustls::rustls::Error) -> String {
    use tokio_rustls::rustls::CertificateError;

    match error {
        tokio_rustls::rustls::Error::InvalidCertificate(error) => match error {
            CertificateError::BadEncoding => "invalid client certificate".into(),
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                "certificate has expired".into()
            }
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                "certificate is not yet valid".into()
            }
            CertificateError::Revoked => "certificate revoked".into(),
            CertificateError::UnhandledCriticalExtension => {
                "unhandled critical certificate extension".into()
            }
            CertificateError::UnknownIssuer => "unable to get local issuer certificate".into(),
            CertificateError::UnknownRevocationStatus => "unable to get certificate CRL".into(),
            CertificateError::ExpiredRevocationList
            | CertificateError::ExpiredRevocationListContext { .. } => {
                "certificate revocation list has expired".into()
            }
            CertificateError::BadSignature => "certificate signature failure".into(),
            #[allow(deprecated)]
            CertificateError::UnsupportedSignatureAlgorithm
            | CertificateError::UnsupportedSignatureAlgorithmContext { .. }
            | CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext { .. } => {
                "unsupported certificate signature algorithm".into()
            }
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                "certificate is not valid for the requested name".into()
            }
            CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => {
                "unsupported certificate purpose".into()
            }
            CertificateError::InvalidOcspResponse => "invalid OCSP response".into(),
            CertificateError::ApplicationVerificationFailure => {
                "client certificate verification failed".into()
            }
            CertificateError::Other(_) => error.to_string(),
            _ => error.to_string(),
        },
        _ => error.to_string(),
    }
}

fn load_client_trust(paths: &[&Path]) -> io::Result<ClientTrust> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    let mut certificates = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        for certificate in load_certificates(path)? {
            if !seen.insert(certificate.as_ref().to_vec()) {
                continue;
            }
            roots.add(certificate.clone()).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid trusted certificate in {}: {error}", path.display()),
                )
            })?;
            certificates.push(
                Certificate::from_der(certificate.as_ref()).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid trusted certificate in {}: {error}", path.display()),
                    )
                })?,
            );
        }
    }
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no PEM certificates for client certificate verification",
        ));
    }
    Ok(ClientTrust {
        roots,
        certificates,
    })
}

struct ClientTrust {
    roots: tokio_rustls::rustls::RootCertStore,
    certificates: Vec<Certificate>,
}

struct ClientRevocation {
    der: Vec<CertificateRevocationListDer<'static>>,
    certificates: Vec<CertificateList>,
}

fn load_client_revocation(path: &Path) -> io::Result<ClientRevocation> {
    let der = load_revocation_lists(path)?;
    let certificates = der
        .iter()
        .map(|crl| {
            CertificateList::from_der(crl.as_ref()).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid CRL in {}: {error}", path.display()),
                )
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(ClientRevocation { der, certificates })
}

pub(in crate::server) fn load_root_certificates(
    path: &Path,
) -> io::Result<tokio_rustls::rustls::RootCertStore> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    let mut reader = StdBufReader::new(File::open(path)?);
    let certificates = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    for certificate in certificates {
        roots.add(certificate).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid trusted certificate in {}: {error}", path.display()),
            )
        })?;
    }
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no PEM certificates in {}", path.display()),
        ));
    }
    Ok(roots)
}

pub(in crate::server) fn load_revocation_lists(
    path: &Path,
) -> io::Result<Vec<CertificateRevocationListDer<'static>>> {
    let mut reader = StdBufReader::new(File::open(path)?);
    let crls = rustls_pemfile::crls(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot read CRL from {}: {error}", path.display()),
            )
        })?;
    if crls.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no PEM CRLs in {}", path.display()),
        ));
    }
    Ok(crls)
}

#[derive(Debug)]
pub(in crate::server) struct VerifyDepthClientVerifier {
    inner: Arc<dyn tokio_rustls::rustls::server::danger::ClientCertVerifier>,
    max_depth: usize,
}

impl tokio_rustls::rustls::server::danger::ClientCertVerifier for VerifyDepthClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[tokio_rustls::rustls::DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::server::danger::ClientCertVerified, tokio_rustls::rustls::Error>
    {
        if intermediates.len() >= self.max_depth {
            let error = io::Error::new(
                io::ErrorKind::InvalidData,
                "client certificate chain exceeds ssl_verify_depth",
            );
            return Err(tokio_rustls::rustls::Error::InvalidCertificate(
                tokio_rustls::rustls::CertificateError::Other(tokio_rustls::rustls::OtherError(
                    Arc::new(error),
                )),
            ));
        }
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }
}

#[derive(Debug)]
pub(in crate::server) struct OptionalNoCaClientVerifier {
    root_hint_subjects: Vec<tokio_rustls::rustls::DistinguishedName>,
    supported_algs: tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms,
}

impl tokio_rustls::rustls::server::danger::ClientCertVerifier for OptionalNoCaClientVerifier {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[tokio_rustls::rustls::DistinguishedName] {
        &self.root_hint_subjects
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: tokio_rustls::rustls::pki_types::UnixTime,
    ) -> Result<tokio_rustls::rustls::server::danger::ClientCertVerified, tokio_rustls::rustls::Error>
    {
        Ok(tokio_rustls::rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.supported_algs,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &tokio_rustls::rustls::DigitallySignedStruct,
    ) -> Result<
        tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
        tokio_rustls::rustls::Error,
    > {
        tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.supported_algs,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
        IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };

    fn client_certificate(
        configure_ca: impl FnOnce(&mut CertificateParams),
        configure_leaf: impl FnOnce(&mut CertificateParams),
    ) -> (Certificate, CertificateDer<'static>) {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.distinguished_name = DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Starling Client Test CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        configure_ca(&mut ca_params);
        let ca = ca_params.self_signed(&ca_key).unwrap();

        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(vec!["client.example".to_string()]).unwrap();
        leaf_params.distinguished_name = DistinguishedName::new();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "client.example");
        leaf_params.is_ca = IsCa::ExplicitNoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        configure_leaf(&mut leaf_params);
        let issuer = Issuer::from_params(&ca_params, &ca_key);
        let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        (
            Certificate::from_der(ca.der()).unwrap(),
            CertificateDer::from(leaf.der().to_vec()),
        )
    }

    #[test]
    fn fallback_accepts_a_basic_client_certificate_chain() {
        let (root, leaf) = client_certificate(|_| {}, |_| {});
        let verifier = ClientChainVerifier::new(vec![root], Vec::new());
        verifier
            .verify(&leaf, &[], tokio_rustls::rustls::pki_types::UnixTime::now())
            .unwrap();
    }

    #[test]
    fn fallback_rejects_unknown_critical_extensions() {
        let (root, leaf) = client_certificate(
            |_| {},
            |params| {
                let mut extension =
                    rcgen::CustomExtension::from_oid_content(&[1, 2, 3, 4], vec![5, 0]);
                extension.set_criticality(true);
                params.custom_extensions.push(extension);
            },
        );
        let verifier = ClientChainVerifier::new(vec![root], Vec::new());
        let error = verifier
            .verify(&leaf, &[], tokio_rustls::rustls::pki_types::UnixTime::now())
            .unwrap_err();
        assert!(error.contains("critical certificate extension"), "{error}");
    }

    #[test]
    fn fallback_rejects_name_constraints_it_cannot_enforce() {
        let (root, leaf) = client_certificate(
            |params| {
                params.name_constraints = Some(rcgen::NameConstraints {
                    permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName(".example".into())],
                    excluded_subtrees: Vec::new(),
                });
            },
            |_| {},
        );
        let verifier = ClientChainVerifier::new(vec![root], Vec::new());
        let error = verifier
            .verify(&leaf, &[], tokio_rustls::rustls::pki_types::UnixTime::now())
            .unwrap_err();
        assert!(error.contains("name constraints"), "{error}");
    }
}
