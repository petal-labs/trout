//! Pool-copyable identity of the remote endpoint of one completed handshake.
use rustls::{
    Connection, RootCertStore,
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, UnixTime},
    time_provider::TimeProvider,
};
use std::{
    borrow::Cow,
    io::{self, ErrorKind},
    net::IpAddr,
    sync::{Arc, Mutex},
};
use webpki::{EndEntityCert, KeyUsage};
use x509_cert::{
    Certificate,
    der::{
        Decode, Encode, Tag, TagNumber, Tagged,
        asn1::{AnyRef, Ia5StringRef, ObjectIdentifier},
        oid::AssociatedOid,
    },
    ext::pkix::SubjectAltName,
};

#[derive(Debug, Default)]
pub(super) struct Peer {
    verification: Option<Verification>,
    complete: bool,
    identity: Option<Vec<u8>>,
}

#[derive(Debug)]
struct Verification {
    roots: Arc<RootCertStore>,
    algorithms: WebPkiSupportedAlgorithms,
    clock: Arc<HandshakeClock>,
    at: Option<UnixTime>,
}

impl Peer {
    pub(super) fn with_trust(
        roots: Arc<RootCertStore>,
        algorithms: WebPkiSupportedAlgorithms,
        source: &mut Arc<dyn TimeProvider>,
    ) -> Self {
        let clock = Arc::new(HandshakeClock {
            source: Arc::clone(source),
            state: Mutex::new(ClockState::Live),
        });
        *source = clock.clone();
        Self {
            verification: Some(Verification {
                roots,
                algorithms,
                clock,
                at: None,
            }),
            ..Self::default()
        }
    }

    pub(super) fn process_packets(&mut self, conn: &mut Connection) -> Result<(), rustls::Error> {
        if conn.peer_certificates().is_none()
            && let Some(verification) = &mut self.verification
        {
            let (result, sample) = verification.clock.observe(|| conn.process_new_packets());
            result?;
            // Certificate and CertificateVerify can arrive in separate reads.
            // Retain the time used by rustls until it publishes the peer chain.
            if sample.is_some() {
                verification.at = sample;
            }
        } else {
            conn.process_new_packets()?;
        }
        Ok(())
    }

    pub(super) fn complete_handshake(&mut self) {
        self.complete = true;
    }

    pub(super) fn encoded(&mut self, conn: &Connection) -> io::Result<&[u8]> {
        if !self.complete {
            return Err(ErrorKind::NotConnected.into());
        }
        let Some(chain) = conn.peer_certificates() else {
            return Ok(&[]);
        };
        if self.identity.is_none() {
            let verification = self.verification.as_ref().ok_or(ErrorKind::InvalidData)?;
            let at = verification.at.ok_or(ErrorKind::InvalidData)?;
            let usage = match conn {
                Connection::Server(_) => KeyUsage::client_auth(),
                Connection::Client(_) => KeyUsage::server_auth(),
            };
            self.identity = Some(encode_path(
                chain,
                &verification.roots,
                verification.algorithms,
                usage,
                at,
            )?);
        }
        Ok(self.identity.as_deref().expect("initialized peer identity"))
    }
}

// rustls takes its verification time from this connection's normal time source.
// All queries in one synchronous packet-processing call see the same sample.
// A suspended handshake always samples the live clock again on the next read.
#[derive(Debug)]
struct HandshakeClock {
    source: Arc<dyn TimeProvider>,
    state: Mutex<ClockState>,
}

#[derive(Debug)]
enum ClockState {
    Live,
    Observing(Option<UnixTime>),
}

impl HandshakeClock {
    fn observe<T>(&self, process: impl FnOnce() -> T) -> (T, Option<UnixTime>) {
        *self.state.lock().unwrap() = ClockState::Observing(None);
        let result = process();
        let ClockState::Observing(sample) =
            std::mem::replace(&mut *self.state.lock().unwrap(), ClockState::Live)
        else {
            unreachable!()
        };
        (result, sample)
    }
}

impl TimeProvider for HandshakeClock {
    fn current_time(&self) -> Option<UnixTime> {
        match &mut *self.state.lock().unwrap() {
            ClockState::Live => self.source.current_time(),
            ClockState::Observing(sample) => {
                if sample.is_none() {
                    *sample = self.source.current_time();
                }
                *sample
            }
        }
    }
}

// rustls retains the peer's wire list. WebPKI may have ignored unrelated
// certificates in it. Reconstruct the validated path with the session's own
// trust anchors, provider, role, and handshake time, even for a late query.
fn encode_path(
    chain: &[CertificateDer<'_>],
    roots: &RootCertStore,
    algorithms: WebPkiSupportedAlgorithms,
    usage: KeyUsage,
    at: UnixTime,
) -> io::Result<Vec<u8>> {
    let (leaf, candidates) = chain.split_first().ok_or(ErrorKind::InvalidData)?;
    let cert = EndEntityCert::try_from(leaf).map_err(|_| ErrorKind::InvalidData)?;
    let path = cert
        .verify_for_usage(
            algorithms.all,
            &roots.roots,
            candidates,
            at,
            usage,
            None,
            None,
        )
        .map_err(|error| {
            io::Error::new(
                ErrorKind::InvalidData,
                rustls::Error::InvalidCertificate(rustls::CertificateError::Other(
                    rustls::OtherError(Arc::new(error)),
                )),
            )
        })?;
    let leaf_x509 = Certificate::from_der(leaf.as_ref()).map_err(|_| ErrorKind::InvalidData)?;
    let names = alternative_names(&leaf_x509)?;

    // Private runtime ABI: two u32 counts, then length-prefixed DERs and
    // (kind, length-prefixed value) pairs. All u32 fields are big-endian.
    let mut out = Vec::new();
    put_size(&mut out, 1 + path.intermediate_certificates().count())?;
    put_size(&mut out, names.len())?;
    put_value(&mut out, leaf.as_ref())?;
    for intermediate in path.intermediate_certificates() {
        put_value(&mut out, intermediate.der().as_ref())?;
    }
    for name in names {
        let (kind, value) = name_value(name)?;
        out.push(kind);
        put_value(&mut out, &value)?;
    }
    Ok(out)
}

fn put_size(out: &mut Vec<u8>, n: usize) -> io::Result<()> {
    out.extend_from_slice(
        &u32::try_from(n)
            .map_err(|_| ErrorKind::InvalidData)?
            .to_be_bytes(),
    );
    Ok(())
}

fn put_value(out: &mut Vec<u8>, value: &[u8]) -> io::Result<()> {
    put_size(out, value.len())?;
    out.extend_from_slice(value);
    Ok(())
}

fn alternative_names(cert: &Certificate) -> io::Result<Vec<AnyRef<'_>>> {
    let mut extensions = cert
        .tbs_certificate()
        .extensions()
        .into_iter()
        .flatten()
        .filter(|ext| ext.extn_id == SubjectAltName::OID);
    let Some(ext) = extensions.next() else {
        return Ok(Vec::new());
    };
    if extensions.next().is_some() {
        return Err(ErrorKind::InvalidData.into());
    }
    Vec::from_der(ext.extn_value.as_bytes()).map_err(|_| ErrorKind::InvalidData.into())
}

/// RFC 5280 uniformResourceIdentifier is the primitive context-specific tag 6.
pub(super) fn leaf_has_allowed_uri(
    leaf: &CertificateDer<'_>,
    allowed: &super::spiffe::AllowedUris,
) -> io::Result<bool> {
    let cert = Certificate::from_der(leaf.as_ref()).map_err(|_| ErrorKind::InvalidData)?;
    let uri_tag = Tag::ContextSpecific {
        constructed: false,
        number: TagNumber(6),
    };
    Ok(alternative_names(&cert)?
        .iter()
        .any(|name| name.tag() == uri_tag && allowed.contains(name.value())))
}

fn name_value(name: AnyRef<'_>) -> io::Result<(u8, Cow<'_, [u8]>)> {
    let Tag::ContextSpecific {
        constructed,
        number: TagNumber(kind),
    } = name.tag()
    else {
        return Err(ErrorKind::InvalidData.into());
    };
    let value = name.value();
    match (kind, constructed) {
        (1 | 2 | 6, false) => {
            Ia5StringRef::new(value).map_err(|_| ErrorKind::InvalidData)?;
            Ok((kind as u8, Cow::Borrowed(value)))
        }
        (7, false) => {
            let ip = match value.len() {
                4 => IpAddr::from(<[u8; 4]>::try_from(value).unwrap()),
                16 => IpAddr::from(<[u8; 16]>::try_from(value).unwrap()),
                _ => return Err(ErrorKind::InvalidData.into()),
            };
            Ok((7, Cow::Owned(ip.to_string().into_bytes())))
        }
        (8, false) => {
            let oid = ObjectIdentifier::from_bytes(value).map_err(|_| ErrorKind::InvalidData)?;
            Ok((8, Cow::Owned(oid.to_string().into_bytes())))
        }
        // OtherName, x400Address, directoryName and ediPartyName retain their
        // complete DER GeneralName, including the identifying tag.
        (0 | 3 | 4 | 5, true) => Ok((
            0,
            Cow::Owned(name.to_der().map_err(|_| ErrorKind::InvalidData)?),
        )),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    #[derive(Debug)]
    struct Ticks(AtomicU64);

    impl TimeProvider for Ticks {
        fn current_time(&self) -> Option<UnixTime> {
            Some(UnixTime::since_unix_epoch(Duration::from_secs(
                self.0.fetch_add(1, Ordering::Relaxed),
            )))
        }
    }

    #[test]
    fn records_the_verifiers_clock_sample_across_fragmented_handshakes() {
        let clock = HandshakeClock {
            source: Arc::new(Ticks(AtomicU64::new(7))),
            state: Mutex::new(ClockState::Live),
        };
        let (_, idle) = clock.observe(|| {});
        assert_eq!(idle, None);
        let (read, sampled) = clock.observe(|| {
            let first = clock.current_time();
            assert_eq!(clock.current_time(), first);
            first
        });
        assert_eq!(sampled, read);
        assert_eq!(sampled.unwrap().as_secs(), 7);
        let (_, next) = clock.observe(|| clock.current_time());
        assert_eq!(next.unwrap().as_secs(), 8);
        assert_eq!(clock.current_time().unwrap().as_secs(), 9);
    }
}
