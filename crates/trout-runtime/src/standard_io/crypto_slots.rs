//! CryptoHash and CryptoSig handle tables, each in its own lazily created slot. CryptoAead
//! owns no handles: its only state is the shared staging cell in core (`crypto::Pending`).
//! Neither table names the other's types, so hashing never links a signature scheme.
use super::slots::{Slots, admit};
use super::{CoreCtx, FileTable, Op, Subsystem, SubsystemState, UNKNOWN_OP, last_owned};
use crate::crypto::{self, HashHandle, Sha256Stream, SigHandle};
use std::collections::BTreeMap;

/// SHA-256 streams plus the SHA-384/512 streams and secrets.
#[derive(Debug, Default)]
pub(super) struct HashSlot {
    digests: BTreeMap<i64, (usize, Sha256Stream)>,
    handles: BTreeMap<i64, (usize, HashHandle)>,
}

impl SubsystemState for HashSlot {
    fn subsystem(&self) -> Subsystem {
        Subsystem::CryptoHash
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        last_owned(&self.handles, start, extent).max(last_owned(&self.digests, start, extent))
    }
    // Keyed handles close before digests, as they did in the shared table.
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool {
        let closed = self.handles.remove(&id).is_some() || self.digests.remove(&id).is_some();
        if closed {
            core.released(id);
        }
        closed
    }
    fn active(&self) -> usize {
        self.handles.len() + self.digests.len()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Signature and key-agreement keys.
#[derive(Debug, Default)]
pub(super) struct SigSlot {
    handles: BTreeMap<i64, (usize, SigHandle)>,
}

impl SubsystemState for SigSlot {
    fn subsystem(&self) -> Subsystem {
        Subsystem::CryptoSig
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        last_owned(&self.handles, start, extent)
    }
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool {
        let closed = self.handles.remove(&id).is_some();
        if closed {
            core.released(id);
        }
        closed
    }
    fn active(&self) -> usize {
        self.handles.len()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl Slots {
    fn hash(&mut self) -> &mut HashSlot {
        self.get_or_insert()
    }
    fn sig(&mut self) -> &mut SigSlot {
        self.get_or_insert()
    }
}

impl FileTable {
    pub(super) fn crypto_hash_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !admit(Subsystem::CryptoHash, op) {
            return UNKNOWN_OP;
        }
        if let Some(op) = crypto::operation(op) {
            return crypto::hash_input(&mut self.crypto, op, buf, arg);
        }
        if let Some(result) = self.hash_handle_input(op, buf, arg, owner) {
            return result;
        }
        match op {
            x if x == Op::Sha256Init as i64 => self.new_digest(owner).unwrap_or(-1),
            x if x == Op::Sha256Update as i64 => {
                let Some((_, state)) = self.slots.hash().digests.get_mut(&arg) else {
                    return -1;
                };
                if state.update(buf) { 0 } else { -2 }
            }
            x if x == Op::Sha256Discard as i64 => {
                if self.take_digest(arg).is_some() {
                    0
                } else {
                    -1
                }
            }
            _ => UNKNOWN_OP,
        }
    }

    pub(super) fn crypto_hash_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !admit(Subsystem::CryptoHash, op) {
            return UNKNOWN_OP;
        }
        if op == Op::Sha256Finalize as i64 {
            let Some(digest) = self.take_digest(arg) else {
                return -1;
            };
            if buf.len() != 32 {
                return -1;
            }
            buf.copy_from_slice(&digest.finalize());
            return 32;
        }
        if let Some(result) = self.hash_handle_output(op, buf, arg) {
            return result;
        }
        match crypto::operation(op) {
            Some(op) => crypto::hash_output(&mut self.crypto, op, buf),
            None => UNKNOWN_OP,
        }
    }

    pub(super) fn crypto_aead_input(
        &mut self,
        op: i64,
        buf: &[u8],
        _arg: i64,
        _owner: usize,
    ) -> i64 {
        if !admit(Subsystem::CryptoAead, op) {
            return UNKNOWN_OP;
        }
        match crypto::operation(op) {
            Some(op) => crypto::aead_input(&mut self.crypto, op, buf),
            None => UNKNOWN_OP,
        }
    }

    pub(super) fn crypto_aead_output(&mut self, op: i64, buf: &mut [u8], _arg: i64) -> i64 {
        if !admit(Subsystem::CryptoAead, op) {
            return UNKNOWN_OP;
        }
        match crypto::operation(op) {
            Some(op) => crypto::aead_output(&mut self.crypto, op, buf),
            None => UNKNOWN_OP,
        }
    }

    pub(super) fn crypto_sig_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> i64 {
        if !admit(Subsystem::CryptoSig, op) {
            return UNKNOWN_OP;
        }
        if let Some(op) = crypto::operation(op) {
            return crypto::sig_input(&mut self.crypto, op, buf, arg);
        }
        self.sig_handle_input(op, buf, arg, owner)
            .unwrap_or(UNKNOWN_OP)
    }

    pub(super) fn crypto_sig_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !admit(Subsystem::CryptoSig, op) {
            return UNKNOWN_OP;
        }
        if let Some(result) = self.sig_handle_output(op, buf, arg) {
            return result;
        }
        match crypto::operation(op) {
            Some(op) => crypto::sig_output(&mut self.crypto, op, buf),
            None => UNKNOWN_OP,
        }
    }

    fn new_digest(&mut self, owner: usize) -> Option<i64> {
        let id = self.services.new_id()?;
        self.slots
            .hash()
            .digests
            .insert(id, (owner, Sha256Stream::default()));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Some(id)
    }

    fn take_digest(&mut self, id: i64) -> Option<Sha256Stream> {
        let (_, digest) = self.slots.hash().digests.remove(&id)?;
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        Some(digest)
    }

    fn new_hash_handle(&mut self, owner: usize, handle: HashHandle) -> Option<i64> {
        let id = self.services.new_id()?;
        self.slots.hash().handles.insert(id, (owner, handle));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Some(id)
    }

    fn take_hash_handle(&mut self, id: i64) -> Option<HashHandle> {
        let (_, handle) = self.slots.hash().handles.remove(&id)?;
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        Some(handle)
    }

    fn close_hash_handle(&mut self, id: i64, expected: impl FnOnce(&HashHandle) -> bool) -> bool {
        if self
            .slots
            .hash()
            .handles
            .get(&id)
            .is_some_and(|(_, h)| expected(h))
        {
            self.take_hash_handle(id).is_some()
        } else {
            false
        }
    }

    fn new_sig_handle(&mut self, owner: usize, handle: SigHandle) -> Option<i64> {
        let id = self.services.new_id()?;
        self.slots.sig().handles.insert(id, (owner, handle));
        if let Some(scope) = &mut self.services.scope {
            scope.acquired(id);
        }
        Some(id)
    }

    fn close_sig_handle(&mut self, id: i64, expected: impl FnOnce(&SigHandle) -> bool) -> bool {
        let handles = &mut self.slots.sig().handles;
        if !handles.get(&id).is_some_and(|(_, h)| expected(h)) {
            return false;
        }
        handles.remove(&id);
        if let Some(scope) = &mut self.services.scope {
            scope.released(id);
        }
        true
    }

    fn hash_handle_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> Option<i64> {
        use crate::crypto::{Sha384Stream, Sha512Stream};
        use zeroize::Zeroizing;

        Some(match op {
            x if x == Op::Sha384Init as i64 => self
                .new_hash_handle(owner, HashHandle::Sha384(Sha384Stream::default()))
                .unwrap_or(-1),
            x if x == Op::Sha384Update as i64 => {
                let Some((_, HashHandle::Sha384(state))) = self.slots.hash().handles.get_mut(&arg)
                else {
                    return Some(-1);
                };
                if state.update(buf) { 0 } else { -2 }
            }
            x if x == Op::Sha384Discard as i64 => {
                if self.close_hash_handle(arg, |h| matches!(h, HashHandle::Sha384(_))) {
                    0
                } else {
                    -1
                }
            }
            x if x == Op::Sha512Init as i64 => self
                .new_hash_handle(owner, HashHandle::Sha512(Sha512Stream::default()))
                .unwrap_or(-1),
            x if x == Op::Sha512Update as i64 => {
                let Some((_, HashHandle::Sha512(state))) = self.slots.hash().handles.get_mut(&arg)
                else {
                    return Some(-1);
                };
                if state.update(buf) { 0 } else { -2 }
            }
            x if x == Op::Sha512Discard as i64 => {
                if self.close_hash_handle(arg, |h| matches!(h, HashHandle::Sha512(_))) {
                    0
                } else {
                    -1
                }
            }
            x if x == Op::SecretFromBytes as i64 => {
                if buf.len() > crypto::SECRET_MAX_LEN {
                    return Some(-3);
                }
                let mut data = Zeroizing::new(Vec::new());
                if data.try_reserve_exact(buf.len()).is_err() {
                    return Some(-1);
                }
                data.extend_from_slice(buf);
                self.new_hash_handle(owner, HashHandle::Secret(data))
                    .unwrap_or(-1)
            }
            x if x == Op::SecretGenerate as i64 => {
                let Ok(len) = usize::try_from(arg) else {
                    return Some(-3);
                };
                if len > crypto::SECRET_MAX_LEN {
                    return Some(-3);
                }
                let mut data = Zeroizing::new(Vec::new());
                if data.try_reserve_exact(len).is_err() {
                    return Some(-1);
                }
                data.resize(len, 0);
                if self.services.secure_random(data.as_mut_slice()) != len as i64 {
                    return Some(-2);
                }
                self.new_hash_handle(owner, HashHandle::Secret(data))
                    .unwrap_or(-1)
            }
            x if x == Op::SecretEq as i64 => {
                let Ok(other_bytes) = <[u8; 8]>::try_from(buf) else {
                    return Some(-1);
                };
                let other = i64::from_le_bytes(other_bytes);
                let handles = &self.slots.hash().handles;
                let Some((_, HashHandle::Secret(a))) = handles.get(&arg) else {
                    return Some(-6);
                };
                let Some((_, HashHandle::Secret(b))) = handles.get(&other) else {
                    return Some(-6);
                };
                i64::from(super::ct_eq(a.as_slice(), b.as_slice()))
            }
            x if x == Op::SecretClose as i64 => {
                if self.close_hash_handle(arg, |h| matches!(h, HashHandle::Secret(_))) {
                    0
                } else {
                    -6
                }
            }
            _ => return None,
        })
    }

    fn hash_handle_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> Option<i64> {
        Some(match op {
            x if x == Op::Sha384Finalize as i64 => {
                if buf.len() != 48 {
                    return Some(-1);
                }
                if !self
                    .slots
                    .hash()
                    .handles
                    .get(&arg)
                    .is_some_and(|(_, h)| matches!(h, HashHandle::Sha384(_)))
                {
                    return Some(-1);
                }
                let Some(HashHandle::Sha384(stream)) = self.take_hash_handle(arg) else {
                    return Some(-1);
                };
                buf.copy_from_slice(&stream.finalize());
                48
            }
            x if x == Op::Sha512Finalize as i64 => {
                if buf.len() != 64 {
                    return Some(-1);
                }
                if !self
                    .slots
                    .hash()
                    .handles
                    .get(&arg)
                    .is_some_and(|(_, h)| matches!(h, HashHandle::Sha512(_)))
                {
                    return Some(-1);
                }
                let Some(HashHandle::Sha512(stream)) = self.take_hash_handle(arg) else {
                    return Some(-1);
                };
                buf.copy_from_slice(&stream.finalize());
                64
            }
            x if x == Op::SecretExpose as i64 => {
                let Some((_, HashHandle::Secret(data))) = self.slots.hash().handles.get(&arg)
                else {
                    return Some(-6);
                };
                if buf.len() != data.len() {
                    return Some(-1);
                }
                buf.copy_from_slice(data);
                i64::try_from(buf.len()).unwrap_or(-1)
            }
            _ => return None,
        })
    }

    fn sig_handle_input(&mut self, op: i64, buf: &[u8], arg: i64, owner: usize) -> Option<i64> {
        use ml_dsa::{MlDsa65, MlDsa87};
        use zeroize::Zeroizing;

        Some(match op {
            x if x == Op::Ed25519Generate as i64 => {
                let mut seed = Zeroizing::new([0u8; crypto::ED25519_KEY_LEN]);
                if self.services.secure_random(seed.as_mut()) != crypto::ED25519_KEY_LEN as i64 {
                    return Some(-2);
                }
                let sk = crypto::ed25519_from_seed(&seed);
                self.new_sig_handle(owner, SigHandle::Ed25519(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::Ed25519FromSeed as i64 => {
                let Ok(seed) = <[u8; crypto::ED25519_KEY_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                let seed = Zeroizing::new(seed);
                let sk = crypto::ed25519_from_seed(&seed);
                self.new_sig_handle(owner, SigHandle::Ed25519(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::Ed25519SignMsg as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::Ed25519(sk))) = self.slots.sig().handles.get(&arg) else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let sig = crypto::ed25519_sign(sk, buf);
                self.crypto.set_output(sig.to_vec());
                0
            }
            x if x == Op::Ed25519Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::Ed25519(_))) {
                    0
                } else {
                    -6
                }
            }
            x if x == Op::EcdsaP256Generate as i64 => {
                let mut scalar = Zeroizing::new([0u8; crypto::ECDSA_P256_SCALAR_LEN]);
                let mut sk = None;
                for _ in 0..64 {
                    if self.services.secure_random(scalar.as_mut())
                        != crypto::ECDSA_P256_SCALAR_LEN as i64
                    {
                        return Some(-2);
                    }
                    if let Some(key) = crypto::ecdsa_p256_from_bytes(&scalar) {
                        sk = Some(key);
                        break;
                    }
                }
                let Some(sk) = sk else {
                    return Some(-1);
                };
                self.new_sig_handle(owner, SigHandle::EcdsaP256(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::EcdsaP256FromBytes as i64 => {
                let Ok(secret) = <[u8; crypto::ECDSA_P256_SCALAR_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                let secret = Zeroizing::new(secret);
                let Some(sk) = crypto::ecdsa_p256_from_bytes(&secret) else {
                    return Some(-7);
                };
                self.new_sig_handle(owner, SigHandle::EcdsaP256(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::EcdsaP256SignMsg as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::EcdsaP256(sk))) = self.slots.sig().handles.get(&arg) else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let sig = crypto::ecdsa_p256_sign(sk, buf);
                self.crypto.set_output(sig.to_vec());
                0
            }
            x if x == Op::EcdsaP256Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::EcdsaP256(_))) {
                    0
                } else {
                    -6
                }
            }
            x if x == Op::EcdsaP384Generate as i64 => {
                let mut scalar = Zeroizing::new([0u8; crypto::ECDSA_P384_SCALAR_LEN]);
                let mut sk = None;
                for _ in 0..64 {
                    if self.services.secure_random(scalar.as_mut())
                        != crypto::ECDSA_P384_SCALAR_LEN as i64
                    {
                        return Some(-2);
                    }
                    if let Some(key) = crypto::ecdsa_p384_from_bytes(&scalar) {
                        sk = Some(key);
                        break;
                    }
                }
                let Some(sk) = sk else {
                    return Some(-1);
                };
                self.new_sig_handle(owner, SigHandle::EcdsaP384(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::EcdsaP384FromBytes as i64 => {
                let Ok(secret) = <[u8; crypto::ECDSA_P384_SCALAR_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                let secret = Zeroizing::new(secret);
                let Some(sk) = crypto::ecdsa_p384_from_bytes(&secret) else {
                    return Some(-7);
                };
                self.new_sig_handle(owner, SigHandle::EcdsaP384(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::EcdsaP384SignMsg as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::EcdsaP384(sk))) = self.slots.sig().handles.get(&arg) else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let sig = crypto::ecdsa_p384_sign(sk, buf);
                self.crypto.set_output(sig.to_vec());
                0
            }
            x if x == Op::EcdsaP384Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::EcdsaP384(_))) {
                    0
                } else {
                    -6
                }
            }
            x if x == Op::X25519Generate as i64 => {
                let mut secret = Zeroizing::new([0u8; crypto::X25519_KEY_LEN]);
                if self.services.secure_random(secret.as_mut()) != crypto::X25519_KEY_LEN as i64 {
                    return Some(-2);
                }
                self.new_sig_handle(owner, SigHandle::X25519(secret))
                    .unwrap_or(-1)
            }
            x if x == Op::X25519FromBytes as i64 => {
                let Ok(secret) = <[u8; crypto::X25519_KEY_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                self.new_sig_handle(owner, SigHandle::X25519(Zeroizing::new(secret)))
                    .unwrap_or(-1)
            }
            x if x == Op::X25519DhPeer as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::X25519(secret))) = self.slots.sig().handles.get(&arg)
                else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let Ok(peer) = <[u8; crypto::X25519_KEY_LEN]>::try_from(buf) else {
                    self.crypto.set_key_error(-3);
                    return Some(-3);
                };
                match crypto::x25519_dh(secret, &peer) {
                    Some(shared) => {
                        self.crypto.set_output(shared.to_vec());
                        0
                    }
                    None => {
                        self.crypto.set_key_error(-4);
                        -4
                    }
                }
            }
            x if x == Op::X25519Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::X25519(_))) {
                    0
                } else {
                    -6
                }
            }
            x if x == Op::MlDsa65Generate as i64 => {
                let mut seed = Zeroizing::new([0u8; crypto::ML_DSA_SEED_LEN]);
                if self.services.secure_random(seed.as_mut()) != crypto::ML_DSA_SEED_LEN as i64 {
                    return Some(-2);
                }
                let sk = crypto::ml_dsa_from_seed::<MlDsa65>(&seed);
                self.new_sig_handle(owner, SigHandle::MlDsa65(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::MlDsa65FromSeed as i64 => {
                let Ok(seed) = <[u8; crypto::ML_DSA_SEED_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                let seed = Zeroizing::new(seed);
                let sk = crypto::ml_dsa_from_seed::<MlDsa65>(&seed);
                self.new_sig_handle(owner, SigHandle::MlDsa65(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::MlDsa65SignMsg as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::MlDsa65(sk))) = self.slots.sig().handles.get(&arg) else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let Some(sig) = crypto::ml_dsa_sign(sk, buf) else {
                    return Some(-1);
                };
                self.crypto.set_output(sig);
                0
            }
            x if x == Op::MlDsa65Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::MlDsa65(_))) {
                    0
                } else {
                    -6
                }
            }
            x if x == Op::MlDsa87Generate as i64 => {
                let mut seed = Zeroizing::new([0u8; crypto::ML_DSA_SEED_LEN]);
                if self.services.secure_random(seed.as_mut()) != crypto::ML_DSA_SEED_LEN as i64 {
                    return Some(-2);
                }
                let sk = crypto::ml_dsa_from_seed::<MlDsa87>(&seed);
                self.new_sig_handle(owner, SigHandle::MlDsa87(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::MlDsa87FromSeed as i64 => {
                let Ok(seed) = <[u8; crypto::ML_DSA_SEED_LEN]>::try_from(buf) else {
                    return Some(-3);
                };
                let seed = Zeroizing::new(seed);
                let sk = crypto::ml_dsa_from_seed::<MlDsa87>(&seed);
                self.new_sig_handle(owner, SigHandle::MlDsa87(sk))
                    .unwrap_or(-1)
            }
            x if x == Op::MlDsa87SignMsg as i64 => {
                self.crypto.clear();
                let Some((_, SigHandle::MlDsa87(sk))) = self.slots.sig().handles.get(&arg) else {
                    self.crypto.set_key_error(-6);
                    return Some(-6);
                };
                let Some(sig) = crypto::ml_dsa_sign(sk, buf) else {
                    return Some(-1);
                };
                self.crypto.set_output(sig);
                0
            }
            x if x == Op::MlDsa87Close as i64 => {
                if self.close_sig_handle(arg, |h| matches!(h, SigHandle::MlDsa87(_))) {
                    0
                } else {
                    -6
                }
            }
            _ => return None,
        })
    }

    fn sig_handle_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> Option<i64> {
        Some(match op {
            x if x == Op::Ed25519PublicKey as i64 => {
                if buf.len() != crypto::ED25519_KEY_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::Ed25519(sk))) = self.slots.sig().handles.get(&arg) else {
                    return Some(-6);
                };
                buf.copy_from_slice(&sk.verifying_key().to_bytes());
                crypto::ED25519_KEY_LEN as i64
            }
            x if x == Op::EcdsaP256PublicKey as i64 => {
                if buf.len() != crypto::ECDSA_P256_PK_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::EcdsaP256(sk))) = self.slots.sig().handles.get(&arg) else {
                    return Some(-6);
                };
                buf.copy_from_slice(&crypto::ecdsa_p256_public_key(sk));
                crypto::ECDSA_P256_PK_LEN as i64
            }
            x if x == Op::EcdsaP384PublicKey as i64 => {
                if buf.len() != crypto::ECDSA_P384_PK_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::EcdsaP384(sk))) = self.slots.sig().handles.get(&arg) else {
                    return Some(-6);
                };
                buf.copy_from_slice(&crypto::ecdsa_p384_public_key(sk));
                crypto::ECDSA_P384_PK_LEN as i64
            }
            x if x == Op::X25519PublicKey as i64 => {
                if buf.len() != crypto::X25519_KEY_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::X25519(secret))) = self.slots.sig().handles.get(&arg)
                else {
                    return Some(-6);
                };
                buf.copy_from_slice(&crypto::x25519_public_key(secret));
                crypto::X25519_KEY_LEN as i64
            }
            x if x == Op::MlDsa65PublicKey as i64 => {
                if buf.len() != crypto::ML_DSA_65_PK_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::MlDsa65(sk))) = self.slots.sig().handles.get(&arg) else {
                    return Some(-6);
                };
                let pk = crypto::ml_dsa_public_key(sk);
                if pk.len() != buf.len() {
                    return Some(-1);
                }
                buf.copy_from_slice(&pk);
                crypto::ML_DSA_65_PK_LEN as i64
            }
            x if x == Op::MlDsa87PublicKey as i64 => {
                if buf.len() != crypto::ML_DSA_87_PK_LEN {
                    return Some(-1);
                }
                let Some((_, SigHandle::MlDsa87(sk))) = self.slots.sig().handles.get(&arg) else {
                    return Some(-6);
                };
                let pk = crypto::ml_dsa_public_key(sk);
                if pk.len() != buf.len() {
                    return Some(-1);
                }
                buf.copy_from_slice(&pk);
                crypto::ML_DSA_87_PK_LEN as i64
            }
            _ => return None,
        })
    }
}
