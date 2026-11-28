use std::io;
use std::path::Path;

use sha1_oid::{Digest as _, Sha1};
use sha2::Sha256;
use x509_cert::der::{Decode, Encode};
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::{Certificate, ext::pkix::AuthorityInfoAccessSyntax};
use x509_ocsp::builder::OcspRequestBuilder;
use x509_ocsp::{CertId, Request};
use x509_verify::VerifyingKey;

use super::*;

const OCSP_ACCESS_METHOD: &str = "1.3.6.1.5.5.7.48.1";

pub(super) struct CertificateIdentity {
    pub(super) leaf: Certificate,
    pub(super) issuer: Certificate,
    pub(super) signer_certificates: Vec<Certificate>,
    pub(super) verify: bool,
}

impl CertificateIdentity {
    pub(super) fn load(
        certificate_chain: &[CertificateDer<'_>],
        trusted_certificate: Option<&Path>,
        verify: bool,
    ) -> io::Result<Option<Self>> {
        let Some(leaf) = certificate_chain
            .first()
            .map(|certificate| parse_certificate(certificate.as_ref()))
            .transpose()?
        else {
            return Ok(None);
        };
        let mut chain = Vec::new();
        for certificate in certificate_chain.iter().skip(1) {
            chain.push(parse_certificate(certificate.as_ref())?);
        }
        let trusted = trusted_certificate
            .map(load_trusted_certificates)
            .transpose()?
            .unwrap_or_default();
        Self::from_parts(leaf, chain, trusted, verify)
    }

    pub(super) fn from_parts(
        leaf: Certificate,
        certificates: Vec<Certificate>,
        trusted: Vec<Certificate>,
        verify: bool,
    ) -> io::Result<Option<Self>> {
        let issuer = certificates
            .iter()
            .chain(&trusted)
            .find(|candidate| candidate_issued(candidate, &leaf))
            .cloned();
        let Some(issuer) = issuer else {
            return Ok(None);
        };

        let mut signer_certificates = Vec::new();
        for certificate in certificates {
            // A self-issued root is not an authorized OCSP response signer unless
            // it is also the issuer of the certificate being checked.
            if !is_self_issued(&certificate) {
                signer_certificates.push(certificate);
            }
        }
        signer_certificates.push(issuer.clone());
        Ok(Some(Self {
            leaf,
            issuer,
            signer_certificates,
            verify,
        }))
    }

    pub(super) fn responder(&self) -> io::Result<Option<String>> {
        let Some(access) = self
            .leaf
            .tbs_certificate()
            .get_extension::<AuthorityInfoAccessSyntax>()
            .map_err(certificate_error)?
            .map(|(_, access)| access)
        else {
            return Ok(None);
        };
        let access_method = OCSP_ACCESS_METHOD
            .parse()
            .map_err(|_| invalid_data("invalid OCSP access method OID"))?;
        Ok(access
            .0
            .iter()
            .find(|description| {
                description.access_method == access_method
                    && matches!(
                        &description.access_location,
                        GeneralName::UniformResourceIdentifier(_)
                    )
            })
            .and_then(|description| match &description.access_location {
                GeneralName::UniformResourceIdentifier(uri) => Some(uri.as_str().to_string()),
                _ => None,
            }))
    }

    pub(super) fn request(&self) -> io::Result<Vec<u8>> {
        let request =
            Request::from_cert::<Sha1>(&self.issuer, &self.leaf).map_err(certificate_error)?;
        OcspRequestBuilder::default()
            .with_request(request)
            .build()
            .to_der()
            .map_err(certificate_error)
    }

    pub(super) fn certificate_id(&self) -> io::Result<CertId> {
        CertId::from_cert::<Sha1>(&self.issuer, &self.leaf).map_err(certificate_error)
    }

    pub(super) fn cache_key(&self, responder: &str) -> io::Result<Vec<u8>> {
        let leaf = self.leaf.to_der().map_err(certificate_error)?;
        let mut key = Sha256::digest(&leaf).to_vec();
        key.extend_from_slice(responder.as_bytes());
        Ok(key)
    }
}

pub(super) fn load_trusted_certificates(path: &Path) -> io::Result<Vec<Certificate>> {
    load_certificates(path)?
        .into_iter()
        .map(|certificate| parse_certificate(certificate.as_ref()))
        .collect()
}

pub(super) fn parse_certificate(der: &[u8]) -> io::Result<Certificate> {
    Certificate::from_der(der).map_err(certificate_error)
}

pub(super) fn is_self_issued(certificate: &Certificate) -> bool {
    certificate.tbs_certificate().issuer() == certificate.tbs_certificate().subject()
        && VerifyingKey::try_from(certificate)
            .and_then(|key| key.verify(certificate))
            .is_ok()
}

pub(super) fn candidate_issued(issuer: &Certificate, certificate: &Certificate) -> bool {
    issuer.tbs_certificate().subject() == certificate.tbs_certificate().issuer()
        && VerifyingKey::try_from(issuer)
            .and_then(|key| key.verify(certificate))
            .is_ok()
}

pub(super) fn certificate_error(error: impl std::fmt::Display) -> io::Error {
    invalid_data(error)
}

pub(super) fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
