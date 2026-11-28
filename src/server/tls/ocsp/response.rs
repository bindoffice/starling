use std::io;
use std::time::{Duration, SystemTime};

use sha1_oid::{Digest as _, Sha1};
use x509_cert::Certificate;
use x509_cert::der::Decode;
use x509_cert::der::asn1::ObjectIdentifier;
use x509_cert::ext::pkix::{ExtendedKeyUsage, KeyUsage};
use x509_ocsp::{
    BasicOcspResponse, CertStatus, OcspResponse, OcspResponseStatus, ResponderId, SingleResponse,
};
use x509_verify::VerifyingKey;

use super::certificate::{CertificateIdentity, candidate_issued, certificate_error, invalid_data};

const OCSP_BASIC_RESPONSE: &str = "1.3.6.1.5.5.7.48.1.1";
const OCSP_SIGNING: &str = "1.3.6.1.5.5.7.3.9";
const CLOCK_SKEW: Duration = Duration::from_secs(300);

pub(super) struct ValidatedResponse {
    pub(super) der: Vec<u8>,
    pub(super) next_update: Option<SystemTime>,
}

pub(super) fn validate_static(identity: &CertificateIdentity, response: &[u8]) -> io::Result<()> {
    if !identity.verify {
        let response = parse_response(response)?;
        parse_basic(&response)?;
        return Ok(());
    }
    validate(identity, response).map(|_| ())
}

pub(super) fn validate(
    identity: &CertificateIdentity,
    response: &[u8],
) -> io::Result<ValidatedResponse> {
    let der = response.to_vec();
    let parsed = parse_response(response)?;
    let basic = parse_basic(&parsed)?;
    // Unlike full signer-chain verification, disabling verification does not
    // make the response signature optional.
    verify_signature(identity, &basic)?;

    let certificate_id = identity.certificate_id()?;
    let status = basic
        .tbs_response_data
        .responses
        .iter()
        .find(|status| status.cert_id == certificate_id)
        .ok_or_else(|| invalid_data("OCSP status not found"))?;
    check_status(status)?;
    let next_update = check_validity(&basic, status)?;
    Ok(ValidatedResponse { der, next_update })
}

fn parse_response(response: &[u8]) -> io::Result<OcspResponse> {
    let response = OcspResponse::from_der(response).map_err(certificate_error)?;
    if response.response_status != OcspResponseStatus::Successful {
        return Err(invalid_data(format!(
            "OCSP response status {:?}",
            response.response_status
        )));
    }
    Ok(response)
}

fn parse_basic(response: &OcspResponse) -> io::Result<BasicOcspResponse> {
    let basic_oid: ObjectIdentifier = OCSP_BASIC_RESPONSE
        .parse()
        .map_err(|_| invalid_data("invalid OCSP basic response OID"))?;
    let response_bytes = response
        .response_bytes
        .as_ref()
        .ok_or_else(|| invalid_data("OCSP response has no response bytes"))?;
    if response_bytes.response_type != basic_oid {
        return Err(invalid_data("unsupported OCSP response type"));
    }
    BasicOcspResponse::from_der(response_bytes.response.as_bytes()).map_err(certificate_error)
}

fn verify_signature(identity: &CertificateIdentity, basic: &BasicOcspResponse) -> io::Result<()> {
    let now = SystemTime::now();
    let mut candidates = basic.certs.clone().unwrap_or_default();
    candidates.extend(identity.signer_certificates.iter().cloned());
    candidates.push(identity.issuer.clone());

    let mut seen = Vec::new();
    for candidate in candidates {
        if seen.contains(&candidate) {
            continue;
        }
        seen.push(candidate.clone());
        if !responder_matches(basic, &candidate)
            || !signer_is_valid(identity, &candidate, now)
            || !signer_is_authorized(identity, &candidate)
        {
            continue;
        }
        let key = VerifyingKey::try_from(&candidate).map_err(certificate_error)?;
        if key.verify(basic).is_ok() {
            return Ok(());
        }
    }
    Err(invalid_data("cannot verify OCSP response signature"))
}

fn responder_matches(basic: &BasicOcspResponse, certificate: &Certificate) -> bool {
    match &basic.tbs_response_data.responder_id {
        ResponderId::ByName(name) => name == certificate.tbs_certificate().subject(),
        ResponderId::ByKey(key) => {
            let public_key = certificate
                .tbs_certificate()
                .subject_public_key_info()
                .subject_public_key
                .raw_bytes();
            Sha1::digest(public_key).as_slice() == key.as_bytes()
        }
    }
}

fn signer_is_valid(identity: &CertificateIdentity, signer: &Certificate, now: SystemTime) -> bool {
    if identity.verify && !signer_validity_contains(signer, now) {
        return false;
    }
    if signer == &identity.issuer {
        return true;
    }
    if !candidate_issued(&identity.issuer, signer) {
        return false;
    }
    let digital_signature = signer
        .tbs_certificate()
        .get_extension::<KeyUsage>()
        .ok()
        .flatten()
        .is_some_and(|(_, usage)| usage.digital_signature());
    if !digital_signature {
        return false;
    }
    let ocsp_signing: ObjectIdentifier =
        OCSP_SIGNING.parse().expect("the OCSP signing OID is valid");
    signer
        .tbs_certificate()
        .get_extension::<ExtendedKeyUsage>()
        .ok()
        .flatten()
        .is_some_and(|(_, usage)| usage.0.contains(&ocsp_signing))
}

fn signer_is_authorized(identity: &CertificateIdentity, signer: &Certificate) -> bool {
    signer == &identity.issuer || candidate_issued(&identity.issuer, signer)
}

fn signer_validity_contains(certificate: &Certificate, now: SystemTime) -> bool {
    let validity = certificate.tbs_certificate().validity();
    let not_before = validity.not_before.to_system_time();
    let not_after = validity.not_after.to_system_time();
    not_before <= now.checked_add(CLOCK_SKEW).unwrap_or(now)
        && not_after >= now.checked_sub(CLOCK_SKEW).unwrap_or(now)
}

fn check_status(status: &SingleResponse) -> io::Result<()> {
    match status.cert_status {
        CertStatus::Good(_) => Ok(()),
        CertStatus::Revoked(_) => Err(invalid_data("certificate revoked")),
        CertStatus::Unknown(_) => Err(invalid_data("certificate status unknown")),
    }
}

fn check_validity(
    basic: &BasicOcspResponse,
    status: &SingleResponse,
) -> io::Result<Option<SystemTime>> {
    let now = SystemTime::now();
    let this_update = status.this_update.0.to_system_time();
    let next_update = status
        .next_update
        .map(|next_update| next_update.0.to_system_time());
    if this_update > now.checked_add(CLOCK_SKEW).unwrap_or(now) {
        return Err(invalid_data("OCSP response thisUpdate is in the future"));
    }
    if basic.tbs_response_data.produced_at.0.to_system_time()
        > now.checked_add(CLOCK_SKEW).unwrap_or(now)
    {
        return Err(invalid_data("OCSP response producedAt is in the future"));
    }
    if let Some(next_update) = next_update {
        if next_update < now.checked_sub(CLOCK_SKEW).unwrap_or(now) {
            return Err(invalid_data("OCSP response has expired"));
        }
        if next_update < this_update {
            return Err(invalid_data("OCSP response nextUpdate precedes thisUpdate"));
        }
    }
    Ok(next_update)
}

pub(super) fn refresh_delay(now: SystemTime, next_update: Option<SystemTime>) -> Duration {
    let latest = next_update
        .and_then(|next_update| next_update.duration_since(now).ok())
        .unwrap_or(Duration::from_secs(24 * 60 * 60));
    latest
        .saturating_sub(Duration::from_secs(300))
        .clamp(Duration::from_secs(300), Duration::from_secs(3600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tls::load_certificates;
    use std::path::PathBuf;
    use x509_cert::der::Encode;

    #[test]
    fn refresh_window_matches_nginx() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            refresh_delay(now, Some(now + Duration::from_secs(200))),
            Duration::from_secs(300)
        );
        assert_eq!(
            refresh_delay(now, Some(now + Duration::from_secs(1200))),
            Duration::from_secs(900)
        );
        assert_eq!(
            refresh_delay(now, Some(now + Duration::from_secs(10_000))),
            Duration::from_secs(3600)
        );
        assert_eq!(refresh_delay(now, None), Duration::from_secs(3600));
    }

    #[test]
    fn static_validation_rejects_a_response_for_another_certificate() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocsp");
        let chain = load_certificates(&fixture.join("ca.crt")).unwrap();
        let identity = CertificateIdentity::load(&chain, Some(&fixture.join("ca.crt")), true)
            .unwrap()
            .unwrap();
        let response = std::fs::read(fixture.join("response.der")).unwrap();
        let error = validate_static(&identity, &response).unwrap_err();
        assert!(
            error.to_string().contains("OCSP status not found"),
            "{error}"
        );
    }

    #[test]
    fn static_validation_rejects_malformed_responses() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocsp");
        let chain = load_certificates(&fixture.join("server.crt")).unwrap();
        let identity = CertificateIdentity::load(&chain, Some(&fixture.join("ca.crt")), true)
            .unwrap()
            .unwrap();
        let response = std::fs::read(fixture.join("response.der")).unwrap();
        let error = validate_static(&identity, &response[..response.len() / 2]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn static_validation_without_signer_checks_requires_a_basic_response() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocsp");
        let chain = load_certificates(&fixture.join("server.crt")).unwrap();
        let identity = CertificateIdentity::load(&chain, Some(&fixture.join("ca.crt")), false)
            .unwrap()
            .unwrap();
        let response = OcspResponse {
            response_status: OcspResponseStatus::Successful,
            response_bytes: None,
        }
        .to_der()
        .unwrap();
        let error = validate_static(&identity, &response).unwrap_err();
        assert!(error.to_string().contains("no response bytes"), "{error}");
    }

    #[test]
    fn response_validation_without_signer_checks_still_verifies_the_signature() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocsp");
        let chain = load_certificates(&fixture.join("server.crt")).unwrap();
        let identity = CertificateIdentity::load(&chain, Some(&fixture.join("ca.crt")), false)
            .unwrap()
            .unwrap();
        let original = std::fs::read(fixture.join("response.der")).unwrap();
        let mut basic = parse_basic(&parse_response(&original).unwrap()).unwrap();
        let mut signature = basic.signature.raw_bytes().to_vec();
        signature[0] ^= 1;
        basic.signature = x509_cert::der::asn1::BitString::from_bytes(&signature).unwrap();
        let response = OcspResponse::successful(basic).unwrap().to_der().unwrap();
        let Err(error) = validate(&identity, &response) else {
            panic!("a modified OCSP response signature was accepted");
        };
        assert!(
            error
                .to_string()
                .contains("cannot verify OCSP response signature"),
            "{error}"
        );
    }
}
