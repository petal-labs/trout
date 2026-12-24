//! Match a trusted client leaf against the listener's exact SPIFFE URI allowlist.
use super::peer;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    pki_types::{CertificateDer, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use std::{collections::BTreeSet, io, sync::Arc};

/// Canonical URI bytes allow direct comparisons with DER GeneralName values.
pub(super) type AllowedUris = BTreeSet<Box<[u8]>>;

/// Validate the configured SPIFFE ID once, before binding the listener.
pub(super) fn parse_uri(input: &[u8]) -> io::Result<Box<[u8]>> {
    let invalid = io::ErrorKind::InvalidInput;
    let uri = std::str::from_utf8(input).map_err(|_| invalid)?;
    let mut parts = uri.strip_prefix("spiffe://").ok_or(invalid)?.split('/');
    let domain = parts.next().unwrap_or_default();
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
    if domain.is_empty()
        || domain.len() > 255
        || !domain
            .bytes()
            .all(|b| allowed(b) && !b.is_ascii_uppercase())
        || !parts.all(|part| !matches!(part, "" | "." | "..") && part.bytes().all(allowed))
    {
        return Err(invalid.into());
    }
    Ok(input.into())
}

#[derive(Debug)]
pub(super) struct SpiffeClientVerifier {
    pub(super) verifier: Arc<dyn ClientCertVerifier>,
    pub(super) allowed_uris: Arc<AllowedUris>,
}

impl ClientCertVerifier for SpiffeClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.verifier.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        let verified = self.verifier.verify_client_cert(leaf, intermediates, now)?;
        match peer::leaf_has_allowed_uri(leaf, &self.allowed_uris) {
            Ok(true) => Ok(verified),
            Ok(false) => Err(CertificateError::ApplicationVerificationFailure.into()),
            Err(_) => Err(CertificateError::BadEncoding.into()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verifier
            .verify_tls12_signature(message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verifier
            .verify_tls13_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_spiffe_ids() {
        for uri in ["spiffe://trout.test", "spiffe://a_b-0.test/A.b_2-c/d"] {
            assert_eq!(parse_uri(uri.as_bytes()).unwrap().as_ref(), uri.as_bytes());
        }
        let domain = "a".repeat(255);
        let uri = format!("spiffe://{domain}/{}", "Z".repeat(1783));
        assert!(parse_uri(uri.as_bytes()).is_ok());
        assert!(parse_uri(format!("spiffe://{domain}a").as_bytes()).is_err());
        for invalid in [
            "",
            "spiffe://",
            "spiffe:///worker",
            "https://td/worker",
            "SPIFFE://td/worker",
            "spiffe://Td/worker",
            "spiffe://a@td/worker",
            "spiffe://td:1/worker",
            "spiffe://td/",
            "spiffe://td/a//b",
            "spiffe://td/a/.",
            "spiffe://td/../b",
            "spiffe://td/a%2Fb",
            "spiffe://td/a?b",
            "spiffe://td/a#b",
            "spiffe://td/*",
            "spiffe://td/é",
        ] {
            assert_eq!(
                parse_uri(invalid.as_bytes()).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{invalid}"
            );
        }
    }
}
