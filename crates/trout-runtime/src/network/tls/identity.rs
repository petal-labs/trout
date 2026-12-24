//! Load certificate chains, trust anchors, and signing keys for both TLS roles.
use super::{PendingListener, spiffe::SpiffeClientVerifier};
use crate::standard_io::Op;
use rustls::{
    RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ParsedCertificate, WebPkiClientVerifier},
};
use std::{
    borrow::Cow,
    fs,
    io::{self, ErrorKind, Read},
    sync::Arc,
};
use zeroize::Zeroizing;

fn path(input: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(input).map_err(|_| ErrorKind::InvalidInput.into())
}

pub(super) fn certificates(
    input: &[u8],
    from_file: bool,
) -> io::Result<Vec<CertificateDer<'static>>> {
    let bytes = if from_file {
        Cow::Owned(fs::read(path(input)?)?)
    } else {
        Cow::Borrowed(input)
    };
    // A DER certificate starts with an ASN.1 SEQUENCE. The PEM reader also
    // accepts a chain of CERTIFICATE blocks in leaf-first order.
    let chain = if bytes.first() == Some(&0x30) {
        vec![CertificateDer::from(bytes.into_owned())]
    } else {
        CertificateDer::pem_slice_iter(&bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ErrorKind::InvalidInput)?
    };
    if chain.is_empty() {
        return Err(ErrorKind::InvalidInput.into());
    }
    for cert in &chain {
        ParsedCertificate::try_from(cert).map_err(|_| ErrorKind::InvalidInput)?;
    }
    Ok(chain)
}

pub(super) fn roots(input: &[u8], from_file: bool) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for ca in certificates(input, from_file)? {
        roots.add(ca).map_err(|_| ErrorKind::InvalidInput)?;
    }
    Ok(roots)
}

pub(super) fn private_key(op: Op, input: &[u8]) -> io::Result<PrivateKeyDer<'static>> {
    // File contents are wiped here. AWS-LC zeroizes the owned DER when importing the key.
    let mut file = Zeroizing::new(Vec::new());
    let bytes = if op == Op::TlsKeyFile {
        fs::File::open(path(input)?)?.read_to_end(&mut file)?;
        file.as_slice()
    } else {
        input
    };
    match PrivateKeyDer::try_from(bytes) {
        Ok(der) => Ok(der.clone_key()),
        Err(_) => PrivateKeyDer::from_pem_slice(bytes).map_err(|_| ErrorKind::InvalidInput.into()),
    }
}

pub(super) fn server_config(
    pending: &mut PendingListener,
    key: PrivateKeyDer<'static>,
) -> io::Result<Arc<ServerConfig>> {
    let builder = ServerConfig::builder_with_provider(Arc::clone(&pending.provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| ErrorKind::InvalidInput)?;
    let builder = match &pending.client_roots {
        Some(roots) => {
            let verifier = WebPkiClientVerifier::builder_with_provider(
                Arc::clone(roots),
                Arc::clone(&pending.provider),
            )
            .build()
            .map_err(|_| ErrorKind::InvalidInput)?;
            let verifier = match &pending.allowed_spiffe_uris {
                Some(uris) => Arc::new(SpiffeClientVerifier {
                    verifier,
                    allowed_uris: Arc::clone(uris),
                }),
                None => verifier,
            };
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let mut config = builder
        .with_single_cert(std::mem::take(&mut pending.chain), key)
        .map_err(|_| ErrorKind::InvalidInput)?;
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Ok(Arc::new(config))
}
