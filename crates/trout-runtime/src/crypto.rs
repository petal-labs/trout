//! Streaming digests, keyed operations, digital signatures, key agreement,
//! password hashing, and zeroizing secret storage built on RustCrypto.
//! Each multi-buffer operation borrows one Trout byte view at a time. Lowering
//! emits the whole sequence synchronously on the same thread-local runtime table.
use crate::standard_io::Op;
use aes_gcm::Aes256Gcm;
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, Nonce};
use curve25519_dalek::MontgomeryPoint;
use ed25519_dalek::{Signature as Ed25519Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use ml_dsa::{
    EncodedVerifyingKey, MlDsa65, MlDsa87, MlDsaParams, Seed as MlDsaSeed,
    Signature as MlDsaSignature, SigningKey as MlDsaSigningKey, VerifyingKey as MlDsaVerifyingKey,
};
use p256::ecdsa::{
    Signature as P256Signature, SigningKey as P256SigningKey, VerifyingKey as P256VerifyingKey,
    signature::Verifier as _,
};
use p384::ecdsa::{
    Signature as P384Signature, SigningKey as P384SigningKey, VerifyingKey as P384VerifyingKey,
};
use sha2::{Sha256, Sha384, Sha512};
use std::{any::Any, fmt, mem};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub(crate) const ED25519_KEY_LEN: usize = 32;
pub(crate) const ED25519_SIG_LEN: usize = 64;
pub(crate) const ECDSA_P256_SCALAR_LEN: usize = 32;
pub(crate) const ECDSA_P256_PK_LEN: usize = 65;
pub(crate) const ECDSA_P256_COMPRESSED_PK_LEN: usize = 33;
pub(crate) const ECDSA_P256_SIG_LEN: usize = 64;
pub(crate) const ECDSA_P384_SCALAR_LEN: usize = 48;
pub(crate) const ECDSA_P384_PK_LEN: usize = 97;
pub(crate) const ECDSA_P384_COMPRESSED_PK_LEN: usize = 49;
pub(crate) const ECDSA_P384_SIG_LEN: usize = 96;
pub(crate) const X25519_KEY_LEN: usize = 32;
pub(crate) const ML_DSA_SEED_LEN: usize = 32;
pub(crate) const ML_DSA_65_PK_LEN: usize = 1952;
pub(crate) const ML_DSA_87_PK_LEN: usize = 2592;
pub(crate) const SECRET_MAX_LEN: usize = 64 * 1024 * 1024;

const TAG_LEN: usize = 16;
// The provider's IETF stream starts payload encryption at counter 1 and
// supports (2^32 - 2) more 64-byte blocks from that position.
const MAX_PAYLOAD: u64 = (u32::MAX as u64 - 1) * 64;
// NIST SP 800-38D limits AES-GCM plaintext to (2^32 - 2) 16-byte blocks.
const AES_GCM_MAX_PAYLOAD: u64 = (u32::MAX as u64 - 1) * 16;
const ARGON2_MAX_OUTPUT_LEN: usize = 1024;

type AesGcmNonce = aes_gcm::aead::Nonce<Aes256Gcm>;

#[derive(Debug, Default)]
pub(crate) struct Sha256Stream {
    digest: Sha256,
    bytes: u64,
}

impl Sha256Stream {
    pub(crate) fn update(&mut self, chunk: &[u8]) -> bool {
        // FIPS 180-4 encodes the total message length in bits in a u64.
        let n = chunk.len() as u64;
        if n > u64::MAX / 8 - self.bytes {
            return false;
        }
        sha2::Digest::update(&mut self.digest, chunk);
        self.bytes += n;
        true
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        sha2::Digest::finalize(self.digest).into()
    }
}

#[derive(Default)]
pub(crate) struct Sha512Stream {
    digest: Sha512,
    bytes: u128,
}

impl fmt::Debug for Sha512Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sha512Stream { .. }")
    }
}

impl Sha512Stream {
    pub(crate) fn update(&mut self, chunk: &[u8]) -> bool {
        // FIPS 180-4 encodes the total message length in bits in a u128.
        let n = chunk.len() as u128;
        if n > u128::MAX / 8 - self.bytes {
            return false;
        }
        sha2::Digest::update(&mut self.digest, chunk);
        self.bytes += n;
        true
    }

    pub(crate) fn finalize(self) -> [u8; 64] {
        sha2::Digest::finalize(self.digest).into()
    }
}

#[derive(Default)]
pub(crate) struct Sha384Stream {
    digest: Sha384,
    bytes: u128,
}

impl fmt::Debug for Sha384Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sha384Stream { .. }")
    }
}

impl Sha384Stream {
    pub(crate) fn update(&mut self, chunk: &[u8]) -> bool {
        // FIPS 180-4 encodes the total message length in bits in a u128.
        let n = chunk.len() as u128;
        if n > u128::MAX / 8 - self.bytes {
            return false;
        }
        sha2::Digest::update(&mut self.digest, chunk);
        self.bytes += n;
        true
    }

    pub(crate) fn finalize(self) -> [u8; 48] {
        sha2::Digest::finalize(self.digest).into()
    }
}

/// Pool-owned CryptoHash handle. Secrets zeroize their bytes on drop.
pub(crate) enum HashHandle {
    Sha384(Sha384Stream),
    Sha512(Sha512Stream),
    Secret(Zeroizing<Vec<u8>>),
}

impl fmt::Debug for HashHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Sha384(_) => "Sha384",
            Self::Sha512(_) => "Sha512",
            Self::Secret(_) => "Secret",
        };
        write!(f, "CryptoHandle::{kind} {{ .. }}")
    }
}

/// Pool-owned CryptoSig key. Every variant zeroizes its key material on drop.
pub(crate) enum SigHandle {
    Ed25519(SigningKey),
    EcdsaP256(Box<P256SigningKey>),
    EcdsaP384(Box<P384SigningKey>),
    X25519(Zeroizing<[u8; 32]>),
    MlDsa65(Box<MlDsaSigningKey<MlDsa65>>),
    MlDsa87(Box<MlDsaSigningKey<MlDsa87>>),
}

impl fmt::Debug for SigHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Ed25519(_) => "Ed25519",
            Self::EcdsaP256(_) => "EcdsaP256",
            Self::EcdsaP384(_) => "EcdsaP384",
            Self::X25519(_) => "X25519",
            Self::MlDsa65(_) => "MlDsa65",
            Self::MlDsa87(_) => "MlDsa87",
        };
        write!(f, "CryptoHandle::{kind} {{ .. }}")
    }
}

pub(crate) fn ed25519_from_seed(seed: &[u8; ED25519_KEY_LEN]) -> SigningKey {
    SigningKey::from_bytes(seed)
}

pub(crate) fn ed25519_sign(sk: &SigningKey, message: &[u8]) -> [u8; ED25519_SIG_LEN] {
    sk.sign(message).to_bytes()
}

pub(crate) fn ed25519_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(pk_arr) = <[u8; ED25519_KEY_LEN]>::try_from(public_key) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk_arr) else {
        return false;
    };
    let Ok(sig) = Ed25519Signature::from_slice(signature) else {
        return false;
    };
    vk.verify_strict(message, &sig).is_ok()
}

pub(crate) fn ecdsa_p256_from_bytes(
    secret: &[u8; ECDSA_P256_SCALAR_LEN],
) -> Option<Box<P256SigningKey>> {
    P256SigningKey::from_slice(secret).ok().map(Box::new)
}

pub(crate) fn ecdsa_p256_public_key(sk: &P256SigningKey) -> [u8; ECDSA_P256_PK_LEN] {
    let point = sk.verifying_key().to_sec1_point(false);
    let mut out = [0u8; ECDSA_P256_PK_LEN];
    out.copy_from_slice(point.as_bytes());
    out
}

pub(crate) fn ecdsa_p256_sign(sk: &P256SigningKey, message: &[u8]) -> [u8; ECDSA_P256_SIG_LEN] {
    let sig: P256Signature = sk.sign(message);
    sig.to_bytes().into()
}

pub(crate) fn ecdsa_p256_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if public_key.len() != ECDSA_P256_PK_LEN && public_key.len() != ECDSA_P256_COMPRESSED_PK_LEN {
        return false;
    }
    let Ok(vk) = P256VerifyingKey::from_sec1_bytes(public_key) else {
        return false;
    };
    let Ok(sig) = P256Signature::from_slice(signature) else {
        return false;
    };
    vk.verify(message, &sig).is_ok()
}

pub(crate) fn ecdsa_p384_from_bytes(
    secret: &[u8; ECDSA_P384_SCALAR_LEN],
) -> Option<Box<P384SigningKey>> {
    P384SigningKey::from_slice(secret).ok().map(Box::new)
}

pub(crate) fn ecdsa_p384_public_key(sk: &P384SigningKey) -> [u8; ECDSA_P384_PK_LEN] {
    let point = sk.verifying_key().to_sec1_point(false);
    let mut out = [0u8; ECDSA_P384_PK_LEN];
    out.copy_from_slice(point.as_bytes());
    out
}

pub(crate) fn ecdsa_p384_sign(sk: &P384SigningKey, message: &[u8]) -> [u8; ECDSA_P384_SIG_LEN] {
    let sig: P384Signature = sk.sign(message);
    sig.to_bytes().into()
}

pub(crate) fn ecdsa_p384_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if public_key.len() != ECDSA_P384_PK_LEN && public_key.len() != ECDSA_P384_COMPRESSED_PK_LEN {
        return false;
    }
    let Ok(vk) = P384VerifyingKey::from_sec1_bytes(public_key) else {
        return false;
    };
    let Ok(sig) = P384Signature::from_slice(signature) else {
        return false;
    };
    vk.verify(message, &sig).is_ok()
}

pub(crate) fn x25519_public_key(secret: &[u8; X25519_KEY_LEN]) -> [u8; X25519_KEY_LEN] {
    MontgomeryPoint::mul_base_clamped(*secret).to_bytes()
}

/// RFC 7748 X25519 Diffie-Hellman. Rejects all-zero shared secrets in constant time.
pub(crate) fn x25519_dh(
    secret: &[u8; X25519_KEY_LEN],
    peer_public: &[u8; X25519_KEY_LEN],
) -> Option<Zeroizing<[u8; X25519_KEY_LEN]>> {
    let shared = Zeroizing::new(
        MontgomeryPoint(*peer_public)
            .mul_clamped(*secret)
            .to_bytes(),
    );
    if bool::from(shared[..].ct_eq(&[0u8; X25519_KEY_LEN][..])) {
        None
    } else {
        Some(shared)
    }
}

pub(crate) fn ml_dsa_from_seed<P: MlDsaParams>(
    seed: &[u8; ML_DSA_SEED_LEN],
) -> Box<MlDsaSigningKey<P>> {
    let seed_arr = Zeroizing::new(MlDsaSeed::from(*seed));
    Box::new(MlDsaSigningKey::<P>::from_seed(&seed_arr))
}

pub(crate) fn ml_dsa_public_key<P: MlDsaParams>(sk: &MlDsaSigningKey<P>) -> Vec<u8> {
    let vk: &MlDsaVerifyingKey<P> = sk.as_ref();
    vk.encode().to_vec()
}

pub(crate) fn ml_dsa_sign<P: MlDsaParams>(
    sk: &MlDsaSigningKey<P>,
    message: &[u8],
) -> Option<Vec<u8>> {
    let sig = sk.expanded_key().sign_deterministic(message, b"").ok()?;
    Some(sig.encode().to_vec())
}

pub(crate) fn ml_dsa_verify<P: MlDsaParams>(
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let Ok(enc_pk) = EncodedVerifyingKey::<P>::try_from(public_key) else {
        return false;
    };
    let vk = MlDsaVerifyingKey::<P>::decode(&enc_pk);
    let Ok(sig) = MlDsaSignature::<P>::try_from(signature) else {
        return false;
    };
    vk.verify_with_context(message, b"", &sig)
}

fn aead_record_capacity(input_len: usize, seal: bool, max_payload: u64) -> Option<usize> {
    let size = if seal {
        input_len.checked_add(TAG_LEN)?
    } else {
        input_len
    };
    let payload_len = size.checked_sub(TAG_LEN)?;
    (payload_len as u64 <= max_payload).then_some(size)
}

pub(crate) fn operation(code: i64) -> Option<Op> {
    if let Some(index) = code
        .checked_sub(Op::HmacKey as i64)
        .and_then(|d| usize::try_from(d).ok())
        && let Some(op) = [
            Op::HmacKey,
            Op::HmacMessage,
            Op::HmacTag,
            Op::HmacVerify,
            Op::HkdfIkm,
            Op::HkdfPrk,
            Op::HkdfInfo,
            Op::HkdfOutput,
            Op::AeadKey,
            Op::AeadNonce,
            Op::AeadPlaintext,
            Op::AeadCiphertext,
            Op::AeadAad,
            Op::AeadOutput,
        ]
        .get(index)
        .copied()
    {
        return Some(op);
    }
    if let Some(index) = code
        .checked_sub(Op::Hmac512Key as i64)
        .and_then(|d| usize::try_from(d).ok())
        && let Some(op) = [
            Op::Hmac512Key,
            Op::Hmac512Message,
            Op::Hmac512Tag,
            Op::Hmac512Verify,
            Op::Hkdf512Ikm,
            Op::Hkdf512Prk,
            Op::Hkdf512Info,
            Op::Hkdf512Output,
            Op::AesGcmKey,
            Op::AesGcmNonce,
            Op::AesGcmPlaintext,
            Op::AesGcmCiphertext,
            Op::AesGcmAad,
            Op::AesGcmOutput,
            Op::Argon2Password,
            Op::Argon2Salt,
            Op::Argon2Params,
            Op::Argon2Output,
        ]
        .get(index)
        .copied()
    {
        return Some(op);
    }
    match code {
        x if x == Op::Hmac384Key as i64 => Some(Op::Hmac384Key),
        x if x == Op::Hmac384Message as i64 => Some(Op::Hmac384Message),
        x if x == Op::Hmac384Tag as i64 => Some(Op::Hmac384Tag),
        x if x == Op::Hmac384Verify as i64 => Some(Op::Hmac384Verify),
        x if x == Op::Ed25519SignOut as i64 => Some(Op::Ed25519SignOut),
        x if x == Op::Ed25519VerifyKey as i64 => Some(Op::Ed25519VerifyKey),
        x if x == Op::Ed25519VerifyMsg as i64 => Some(Op::Ed25519VerifyMsg),
        x if x == Op::Ed25519VerifySig as i64 => Some(Op::Ed25519VerifySig),
        x if x == Op::EcdsaP256SignOut as i64 => Some(Op::EcdsaP256SignOut),
        x if x == Op::EcdsaP256VerifyKey as i64 => Some(Op::EcdsaP256VerifyKey),
        x if x == Op::EcdsaP256VerifyMsg as i64 => Some(Op::EcdsaP256VerifyMsg),
        x if x == Op::EcdsaP256VerifySig as i64 => Some(Op::EcdsaP256VerifySig),
        x if x == Op::EcdsaP384SignOut as i64 => Some(Op::EcdsaP384SignOut),
        x if x == Op::EcdsaP384VerifyKey as i64 => Some(Op::EcdsaP384VerifyKey),
        x if x == Op::EcdsaP384VerifyMsg as i64 => Some(Op::EcdsaP384VerifyMsg),
        x if x == Op::EcdsaP384VerifySig as i64 => Some(Op::EcdsaP384VerifySig),
        x if x == Op::X25519DhOut as i64 => Some(Op::X25519DhOut),
        x if x == Op::MlDsa65SignOut as i64 => Some(Op::MlDsa65SignOut),
        x if x == Op::MlDsa65VerifyKey as i64 => Some(Op::MlDsa65VerifyKey),
        x if x == Op::MlDsa65VerifyMsg as i64 => Some(Op::MlDsa65VerifyMsg),
        x if x == Op::MlDsa65VerifySig as i64 => Some(Op::MlDsa65VerifySig),
        x if x == Op::MlDsa87SignOut as i64 => Some(Op::MlDsa87SignOut),
        x if x == Op::MlDsa87VerifyKey as i64 => Some(Op::MlDsa87VerifyKey),
        x if x == Op::MlDsa87VerifyMsg as i64 => Some(Op::MlDsa87VerifyMsg),
        x if x == Op::MlDsa87VerifySig as i64 => Some(Op::MlDsa87VerifySig),
        x if x == Op::CryptoClearPending as i64 => Some(Op::CryptoClearPending),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerifyScheme {
    Ed25519,
    EcdsaP256,
    EcdsaP384,
    MlDsa65,
    MlDsa87,
}

impl VerifyScheme {
    fn valid_public_key_len(self, len: usize) -> bool {
        match self {
            Self::Ed25519 => len == ED25519_KEY_LEN,
            Self::EcdsaP256 => len == ECDSA_P256_PK_LEN || len == ECDSA_P256_COMPRESSED_PK_LEN,
            Self::EcdsaP384 => len == ECDSA_P384_PK_LEN || len == ECDSA_P384_COMPRESSED_PK_LEN,
            Self::MlDsa65 => len == ML_DSA_65_PK_LEN,
            Self::MlDsa87 => len == ML_DSA_87_PK_LEN,
        }
    }
}

/// The multi-buffer staging cell, kept in core state. HMAC/HKDF, the AEADs, Argon2 and the
/// signature ops all stage through this one cell, and every op consumes what any other op
/// left there, so splitting it per family would change behaviour. It names no crypto type:
/// shared results are plain bytes or a status, and each family stages its own state behind
/// `Family`, which only that family's code ever creates or downcasts.
#[derive(Default)]
pub(crate) enum Pending {
    #[default]
    Empty,
    Output(Zeroizing<Vec<u8>>),
    KeyError(i64),
    Family(Box<dyn Any>),
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pending { .. }")
    }
}

impl Pending {
    pub(crate) fn clear(&mut self) {
        *self = Self::Empty;
    }

    pub(crate) fn set_output(&mut self, bytes: Vec<u8>) {
        *self = Self::Output(Zeroizing::new(bytes));
    }

    pub(crate) fn set_key_error(&mut self, code: i64) {
        *self = Self::KeyError(code);
    }

    /// Takes the staged state, as seen by the family whose own state type is `S`.
    fn take_as<S: Any>(&mut self) -> View<S> {
        match mem::take(self) {
            Self::Empty => View::Empty,
            Self::Output(bytes) => View::Output(bytes),
            Self::KeyError(code) => View::KeyError(code),
            Self::Family(state) => state
                .downcast::<S>()
                .map_or(View::Foreign, |s| View::Own(*s)),
        }
    }

    /// The family's own staged state, borrowed in place.
    fn own_mut<S: Any>(&mut self) -> Option<&mut S> {
        match self {
            Self::Family(state) => state.downcast_mut::<S>(),
            _ => None,
        }
    }

    /// Routes `op` to its family, for tests that drive the cell directly.
    #[cfg(test)]
    pub(crate) fn input(&mut self, op: Op, bytes: &[u8], output_len: i64) -> i64 {
        use crate::standard_io::Subsystem;
        match op.subsystem() {
            Subsystem::CryptoHash => hash_input(self, op, bytes, output_len),
            Subsystem::CryptoAead => aead_input(self, op, bytes),
            _ => sig_input(self, op, bytes, output_len),
        }
    }

    #[cfg(test)]
    pub(crate) fn output(&mut self, op: Op, dest: &mut [u8]) -> i64 {
        use crate::standard_io::Subsystem;
        match op.subsystem() {
            Subsystem::CryptoHash => hash_output(self, op, dest),
            Subsystem::CryptoAead => aead_output(self, op, dest),
            _ => sig_output(self, op, dest),
        }
    }
}

/// Staged state as one family sees it. `Foreign` is another family's state: it matches none
/// of this family's arms, exactly as the other family's variants did in the shared enum.
enum View<S> {
    Empty,
    Output(Zeroizing<Vec<u8>>),
    KeyError(i64),
    Own(S),
    Foreign,
}

fn stage<S: Any>(state: S) -> Pending {
    Pending::Family(Box::new(state))
}

/// One staging step for the family whose state type is `S`. When the cell already holds an
/// `S`, the step runs on it in place and reuses its allocation; `vacant` fills the slot while
/// the step owns the previous state. A failed step (`None`) leaves the cell empty, exactly as
/// taking the state out and not restaging it would.
fn restage<S: Any>(p: &mut Pending, vacant: S, step: impl FnOnce(View<S>) -> Option<S>) -> bool {
    if let Some(own) = p.own_mut::<S>() {
        let previous = mem::replace(own, vacant);
        return match step(View::Own(previous)) {
            Some(next) => {
                *p.own_mut::<S>()
                    .expect("the staged family state is still in place") = next;
                true
            }
            None => {
                p.clear();
                false
            }
        };
    }
    match step(p.take_as::<S>()) {
        Some(next) => {
            *p = stage(next);
            true
        }
        None => false,
    }
}

fn copy_zeroizing(bytes: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let mut buf = Zeroizing::new(Vec::new());
    buf.try_reserve_exact(bytes.len()).ok()?;
    buf.extend_from_slice(bytes);
    Some(buf)
}

fn copy_public(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(bytes.len()).ok()?;
    buf.extend_from_slice(bytes);
    Some(buf)
}

fn parse_i64_le(bytes: &[u8], start: usize) -> Option<i64> {
    let slice = bytes.get(start..start.checked_add(8)?)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(i64::from_le_bytes(arr))
}

/// HMAC and HKDF state (CryptoHash).
enum HashState {
    Mac(Hmac<Sha256>),
    Kdf(Hkdf<Sha256>),
    Mac384(Hmac<Sha384>),
    Mac512(Hmac<Sha512>),
    Kdf512(Hkdf<Sha512>),
}

/// HKDF-Expand into a fresh zeroizing buffer of `output_len` bytes.
fn expand_into(
    info: &[u8],
    output_len: i64,
    expand: impl FnOnce(&[u8], &mut [u8]) -> bool,
) -> Option<Pending> {
    let len = output_len as usize;
    let mut output = Zeroizing::new(Vec::new());
    output.try_reserve_exact(len).ok()?;
    output.resize(len, 0);
    expand(info, &mut output).then_some(Pending::Output(output))
}

pub(crate) fn hash_input(p: &mut Pending, op: Op, bytes: &[u8], output_len: i64) -> i64 {
    use HashState::*;
    // A message chunk updates the staged MAC in place; any other state is consumed below.
    match (op, p.own_mut::<HashState>()) {
        (Op::HmacMessage, Some(Mac(mac))) => {
            mac.update(bytes);
            return 0;
        }
        (Op::Hmac384Message, Some(Mac384(mac))) => {
            mac.update(bytes);
            return 0;
        }
        (Op::Hmac512Message, Some(Mac512(mac))) => {
            mac.update(bytes);
            return 0;
        }
        _ => {}
    }
    // Consume the previous state even on errors or a failed verification.
    *p = match (op, p.take_as::<HashState>()) {
        (Op::HmacKey, _) => match Hmac::<Sha256>::new_from_slice(bytes) {
            Ok(mac) => stage(Mac(mac)),
            Err(_) => return -1,
        },
        (Op::HmacVerify, View::Own(Mac(mac))) => return mac.verify_slice(bytes).is_ok().into(),
        (Op::HkdfIkm, View::Own(Mac(mut extract))) => {
            // RFC 5869 section 2.2: PRK = HMAC(salt, IKM).
            extract.update(bytes);
            let prk = extract.finalize();
            match Hkdf::<Sha256>::from_prk(prk.as_bytes()) {
                Ok(kdf) => stage(Kdf(kdf)),
                Err(_) => return -1,
            }
        }
        (Op::HkdfPrk, _) => match Hkdf::<Sha256>::from_prk(bytes) {
            Ok(kdf) => stage(Kdf(kdf)),
            Err(_) => return -1,
        },
        (Op::HkdfInfo, View::Own(Kdf(kdf))) if (0..=255 * 32).contains(&output_len) => {
            match expand_into(bytes, output_len, |info, out| kdf.expand(info, out).is_ok()) {
                Some(output) => output,
                None => return -1,
            }
        }
        (Op::Hmac384Key, _) => match Hmac::<Sha384>::new_from_slice(bytes) {
            Ok(mac) => stage(Mac384(mac)),
            Err(_) => return -1,
        },
        (Op::Hmac384Verify, View::Own(Mac384(mac))) => {
            return mac.verify_slice(bytes).is_ok().into();
        }
        (Op::Hmac512Key, _) => match Hmac::<Sha512>::new_from_slice(bytes) {
            Ok(mac) => stage(Mac512(mac)),
            Err(_) => return -1,
        },
        (Op::Hmac512Verify, View::Own(Mac512(mac))) => {
            return mac.verify_slice(bytes).is_ok().into();
        }
        (Op::Hkdf512Ikm, View::Own(Mac512(mut extract))) => {
            extract.update(bytes);
            let prk = extract.finalize();
            match Hkdf::<Sha512>::from_prk(prk.as_bytes()) {
                Ok(kdf) => stage(Kdf512(kdf)),
                Err(_) => return -1,
            }
        }
        (Op::Hkdf512Prk, _) => match Hkdf::<Sha512>::from_prk(bytes) {
            Ok(kdf) => stage(Kdf512(kdf)),
            Err(_) => return -1,
        },
        (Op::Hkdf512Info, View::Own(Kdf512(kdf))) if (0..=255 * 64).contains(&output_len) => {
            match expand_into(bytes, output_len, |info, out| kdf.expand(info, out).is_ok()) {
                Some(output) => output,
                None => return -1,
            }
        }
        _ => return -1,
    };
    0
}

pub(crate) fn hash_output(p: &mut Pending, op: Op, dest: &mut [u8]) -> i64 {
    use HashState::*;
    match (op, p.take_as::<HashState>()) {
        (Op::HmacTag, View::Own(Mac(mac))) if dest.len() == 32 => {
            dest.copy_from_slice(mac.finalize().as_bytes());
        }
        (Op::Hmac384Tag, View::Own(Mac384(mac))) if dest.len() == 48 => {
            dest.copy_from_slice(mac.finalize().as_bytes());
        }
        (Op::Hmac512Tag, View::Own(Mac512(mac))) if dest.len() == 64 => {
            dest.copy_from_slice(mac.finalize().as_bytes());
        }
        (Op::HkdfOutput | Op::Hkdf512Output, View::Output(bytes)) if dest.len() == bytes.len() => {
            dest.copy_from_slice(&bytes);
        }
        _ => return -1,
    }
    dest.len() as i64
}

/// ChaCha20-Poly1305 and AES-256-GCM state (CryptoAead).
enum AeadState {
    Key(ChaCha20Poly1305),
    KeyNonce(ChaCha20Poly1305, Nonce),
    Record {
        cipher: ChaCha20Poly1305,
        nonce: Nonce,
        record: Zeroizing<Vec<u8>>,
        seal: bool,
    },
    // AES-256-GCM's expanded key is about a kilobyte. Boxing it keeps every state small, so
    // each staging step moves tens of bytes instead of the largest variant.
    GcmKey(Box<Aes256Gcm>),
    GcmNonce(Box<Aes256Gcm>, AesGcmNonce),
    GcmRecord {
        cipher: Box<Aes256Gcm>,
        nonce: AesGcmNonce,
        record: Zeroizing<Vec<u8>>,
        seal: bool,
    },
    Output(Zeroizing<Vec<u8>>),
    AuthenticationFailed,
}

/// Copies one record, reserving room for the tag up front so sealing never moves the buffer.
fn stage_record(bytes: &[u8], seal: bool, max_payload: u64) -> Option<Zeroizing<Vec<u8>>> {
    let record_len = aead_record_capacity(bytes.len(), seal, max_payload)?;
    let mut record = Zeroizing::new(Vec::new());
    record.try_reserve_exact(record_len).ok()?;
    record.extend_from_slice(bytes);
    Some(record)
}

fn finish_record<C: AeadInOut>(
    cipher: &C,
    nonce: &aes_gcm::aead::Nonce<C>,
    aad: &[u8],
    mut record: Zeroizing<Vec<u8>>,
    seal: bool,
) -> Option<AeadState> {
    if seal {
        cipher.encrypt_in_place(nonce, aad, &mut *record).ok()?;
        Some(AeadState::Output(record))
    } else if cipher.decrypt_in_place(nonce, aad, &mut *record).is_ok() {
        Some(AeadState::Output(record))
    } else {
        Some(AeadState::AuthenticationFailed)
    }
}

pub(crate) fn aead_input(p: &mut Pending, op: Op, bytes: &[u8]) -> i64 {
    use AeadState::*;
    // Consume the previous state even on errors or a failed verification.
    let staged = restage(p, AuthenticationFailed, |previous| {
        Some(match (op, previous) {
            (Op::AeadKey, _) => match ChaCha20Poly1305::new_from_slice(bytes) {
                Ok(cipher) => Key(cipher),
                Err(_) => return None,
            },
            (Op::AeadNonce, View::Own(Key(cipher))) => match Nonce::try_from(bytes) {
                Ok(nonce) => KeyNonce(cipher, nonce),
                Err(_) => return None,
            },
            (Op::AeadPlaintext | Op::AeadCiphertext, View::Own(KeyNonce(cipher, nonce))) => {
                let seal = op == Op::AeadPlaintext;
                let record = stage_record(bytes, seal, MAX_PAYLOAD)?;
                Record {
                    cipher,
                    nonce,
                    record,
                    seal,
                }
            }
            (
                Op::AeadAad,
                View::Own(Record {
                    cipher,
                    nonce,
                    record,
                    seal,
                }),
            ) => match finish_record(&cipher, &nonce, bytes, record, seal) {
                Some(state) => state,
                None => return None,
            },
            (Op::AesGcmKey, _) => match Aes256Gcm::new_from_slice(bytes) {
                Ok(cipher) => GcmKey(Box::new(cipher)),
                Err(_) => return None,
            },
            (Op::AesGcmNonce, View::Own(GcmKey(cipher))) => match AesGcmNonce::try_from(bytes) {
                Ok(nonce) => GcmNonce(cipher, nonce),
                Err(_) => return None,
            },
            (Op::AesGcmPlaintext | Op::AesGcmCiphertext, View::Own(GcmNonce(cipher, nonce))) => {
                let seal = op == Op::AesGcmPlaintext;
                let record = stage_record(bytes, seal, AES_GCM_MAX_PAYLOAD)?;
                GcmRecord {
                    cipher,
                    nonce,
                    record,
                    seal,
                }
            }
            (
                Op::AesGcmAad,
                View::Own(GcmRecord {
                    cipher,
                    nonce,
                    record,
                    seal,
                }),
            ) => match finish_record(&*cipher, &nonce, bytes, record, seal) {
                Some(state) => state,
                None => return None,
            },
            _ => return None,
        })
    });
    if staged { 0 } else { -1 }
}

pub(crate) fn aead_output(p: &mut Pending, op: Op, dest: &mut [u8]) -> i64 {
    match (op, p.take_as::<AeadState>()) {
        (Op::AeadOutput | Op::AesGcmOutput, View::Own(AeadState::Output(bytes)))
            if dest.len() == bytes.len() =>
        {
            dest.copy_from_slice(&bytes);
        }
        (Op::AeadOutput | Op::AesGcmOutput, View::Own(AeadState::AuthenticationFailed)) => {
            return -2;
        }
        _ => return -1,
    }
    dest.len() as i64
}

/// Argon2 and signature-verification state (CryptoSig).
enum SigState {
    Argon2Password(Zeroizing<Vec<u8>>),
    Argon2Inputs {
        password: Zeroizing<Vec<u8>>,
        salt: Zeroizing<Vec<u8>>,
    },
    Argon2InvalidParams,
    VerifyKey {
        scheme: VerifyScheme,
        key: Vec<u8>,
    },
    VerifyMessage {
        scheme: VerifyScheme,
        key: Vec<u8>,
        message: Vec<u8>,
    },
}

/// Argon2id over the staged password and salt. `Err(-2)` stages `Argon2InvalidParams`.
fn argon2(password: &[u8], salt: &[u8], bytes: &[u8], output_len: i64) -> Result<Pending, i64> {
    if bytes.len() != 24 {
        return Err(-2);
    }
    let (Some(mem), Some(iters), Some(par)) = (
        parse_i64_le(bytes, 0),
        parse_i64_le(bytes, 8),
        parse_i64_le(bytes, 16),
    ) else {
        return Err(-2);
    };
    let (Ok(m_cost), Ok(t_cost), Ok(p_cost), Ok(out_len)) = (
        u32::try_from(mem),
        u32::try_from(iters),
        u32::try_from(par),
        usize::try_from(output_len),
    ) else {
        return Err(-2);
    };
    if salt.len() < argon2::MIN_SALT_LEN
        || !(Params::MIN_OUTPUT_LEN..=ARGON2_MAX_OUTPUT_LEN).contains(&out_len)
    {
        return Err(-2);
    }
    let Ok(params) = Params::new(m_cost, t_cost, p_cost, Some(out_len)) else {
        return Err(-2);
    };
    let mut output = Zeroizing::new(Vec::new());
    if output.try_reserve_exact(out_len).is_err() {
        return Err(-1);
    }
    output.resize(out_len, 0);
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    if argon2
        .hash_password_into(password, salt, &mut output)
        .is_err()
    {
        return Err(-1);
    }
    Ok(Pending::Output(output))
}

pub(crate) fn sig_input(p: &mut Pending, op: Op, bytes: &[u8], output_len: i64) -> i64 {
    use SigState::*;
    if op == Op::CryptoClearPending {
        *p = Pending::Empty;
        return 0;
    }
    // Consume the previous state even on errors or a failed verification.
    *p = match (op, p.take_as::<SigState>()) {
        (Op::Argon2Password, _) => {
            let Some(password) = copy_zeroizing(bytes) else {
                return -1;
            };
            stage(Argon2Password(password))
        }
        (Op::Argon2Salt, View::Own(Argon2Password(password))) => {
            let Some(salt) = copy_zeroizing(bytes) else {
                return -1;
            };
            stage(Argon2Inputs { password, salt })
        }
        (Op::Argon2Params, View::Own(Argon2Inputs { password, salt })) => {
            match argon2(&password, &salt, bytes, output_len) {
                Ok(output) => output,
                Err(-2) => {
                    *p = stage(Argon2InvalidParams);
                    return -2;
                }
                Err(code) => return code,
            }
        }
        (
            Op::Ed25519VerifyKey
            | Op::EcdsaP256VerifyKey
            | Op::EcdsaP384VerifyKey
            | Op::MlDsa65VerifyKey
            | Op::MlDsa87VerifyKey,
            _,
        ) => {
            let scheme = match op {
                Op::Ed25519VerifyKey => VerifyScheme::Ed25519,
                Op::EcdsaP256VerifyKey => VerifyScheme::EcdsaP256,
                Op::EcdsaP384VerifyKey => VerifyScheme::EcdsaP384,
                Op::MlDsa65VerifyKey => VerifyScheme::MlDsa65,
                _ => VerifyScheme::MlDsa87,
            };
            if !scheme.valid_public_key_len(bytes.len()) {
                return 0;
            }
            let Some(key) = copy_public(bytes) else {
                return -1;
            };
            stage(VerifyKey { scheme, key })
        }
        (
            Op::Ed25519VerifyMsg
            | Op::EcdsaP256VerifyMsg
            | Op::EcdsaP384VerifyMsg
            | Op::MlDsa65VerifyMsg
            | Op::MlDsa87VerifyMsg,
            View::Own(VerifyKey { scheme, key }),
        ) => {
            let expected = match op {
                Op::Ed25519VerifyMsg => VerifyScheme::Ed25519,
                Op::EcdsaP256VerifyMsg => VerifyScheme::EcdsaP256,
                Op::EcdsaP384VerifyMsg => VerifyScheme::EcdsaP384,
                Op::MlDsa65VerifyMsg => VerifyScheme::MlDsa65,
                _ => VerifyScheme::MlDsa87,
            };
            if scheme != expected {
                return 0;
            }
            let Some(message) = copy_public(bytes) else {
                return -1;
            };
            stage(VerifyMessage {
                scheme,
                key,
                message,
            })
        }
        (
            Op::Ed25519VerifySig
            | Op::EcdsaP256VerifySig
            | Op::EcdsaP384VerifySig
            | Op::MlDsa65VerifySig
            | Op::MlDsa87VerifySig,
            View::Own(VerifyMessage {
                scheme,
                key,
                message,
            }),
        ) => {
            let ok = match (op, scheme) {
                (Op::Ed25519VerifySig, VerifyScheme::Ed25519) => {
                    ed25519_verify(&key, &message, bytes)
                }
                (Op::EcdsaP256VerifySig, VerifyScheme::EcdsaP256) => {
                    ecdsa_p256_verify(&key, &message, bytes)
                }
                (Op::EcdsaP384VerifySig, VerifyScheme::EcdsaP384) => {
                    ecdsa_p384_verify(&key, &message, bytes)
                }
                (Op::MlDsa65VerifySig, VerifyScheme::MlDsa65) => {
                    ml_dsa_verify::<MlDsa65>(&key, &message, bytes)
                }
                (Op::MlDsa87VerifySig, VerifyScheme::MlDsa87) => {
                    ml_dsa_verify::<MlDsa87>(&key, &message, bytes)
                }
                _ => false,
            };
            return i64::from(ok);
        }
        (
            Op::Ed25519VerifySig
            | Op::EcdsaP256VerifySig
            | Op::EcdsaP384VerifySig
            | Op::MlDsa65VerifySig
            | Op::MlDsa87VerifySig,
            _,
        ) => return 0,
        _ => return -1,
    };
    0
}

pub(crate) fn sig_output(p: &mut Pending, op: Op, dest: &mut [u8]) -> i64 {
    match (op, p.take_as::<SigState>()) {
        (
            Op::Argon2Output
            | Op::Ed25519SignOut
            | Op::EcdsaP256SignOut
            | Op::EcdsaP384SignOut
            | Op::X25519DhOut
            | Op::MlDsa65SignOut
            | Op::MlDsa87SignOut,
            View::Output(bytes),
        ) if dest.len() == bytes.len() => {
            dest.copy_from_slice(&bytes);
        }
        (Op::Argon2Output, View::Own(SigState::Argon2InvalidParams)) => return -2,
        (
            Op::Ed25519SignOut
            | Op::EcdsaP256SignOut
            | Op::EcdsaP384SignOut
            | Op::X25519DhOut
            | Op::MlDsa65SignOut
            | Op::MlDsa87SignOut,
            View::KeyError(code),
        ) => return code,
        _ => return -1,
    }
    dest.len() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_decode(s: &str) -> Vec<u8> {
        let bytes = s.as_bytes();
        assert_eq!(bytes.len() % 2, 0);
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.as_chunks::<2>().0 {
            let hi = (chunk[0] as char).to_digit(16).unwrap() as u8;
            let lo = (chunk[1] as char).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
        }
        out
    }

    fn hex_encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    #[test]
    fn sha256_rejects_a_length_overflow_before_absorbing_any_bytes() {
        let mut stream = Sha256Stream {
            bytes: u64::MAX / 8 - 1,
            ..Sha256Stream::default()
        };
        assert!(!stream.update(b"ab"));
        assert!(stream.update(b"a"));
        assert!(stream.update(b""));
        assert!(!stream.update(b"b"));
        let expected = <Sha256 as sha2::Digest>::digest(b"a");
        assert_eq!(stream.finalize().as_slice(), expected.as_slice());
    }

    #[test]
    fn sha512_rejects_a_length_overflow_before_absorbing_any_bytes() {
        let mut stream = Sha512Stream {
            bytes: u128::MAX / 8 - 1,
            ..Sha512Stream::default()
        };
        assert!(!stream.update(b"ab"));
        assert!(stream.update(b"a"));
        assert!(stream.update(b""));
        assert!(!stream.update(b"b"));
        let expected = <Sha512 as sha2::Digest>::digest(b"a");
        assert_eq!(stream.finalize().as_slice(), expected.as_slice());
    }

    #[test]
    fn aead_length_limits_include_the_full_tag() {
        for max_payload in [MAX_PAYLOAD, AES_GCM_MAX_PAYLOAD] {
            assert_eq!(aead_record_capacity(0, true, max_payload), Some(TAG_LEN));
            assert_eq!(
                aead_record_capacity(TAG_LEN, false, max_payload),
                Some(TAG_LEN)
            );
            assert_eq!(aead_record_capacity(TAG_LEN - 1, false, max_payload), None);
            assert_eq!(aead_record_capacity(usize::MAX, true, max_payload), None);
            if let Ok(max) = usize::try_from(max_payload) {
                assert_eq!(
                    aead_record_capacity(max, true, max_payload),
                    Some(max + TAG_LEN)
                );
                assert_eq!(
                    aead_record_capacity(max + TAG_LEN, false, max_payload),
                    Some(max + TAG_LEN)
                );
                assert_eq!(aead_record_capacity(max + 1, true, max_payload), None);
                assert_eq!(
                    aead_record_capacity(max + TAG_LEN + 1, false, max_payload),
                    None
                );
            }
        }
    }

    #[test]
    fn aead_failures_leave_destination_untouched_and_discard_staged_state() {
        let mut state = Pending::default();
        let mut dest = [0xa5; 32];
        for op in [Op::AeadPlaintext, Op::AeadCiphertext] {
            assert_eq!(state.input(Op::AeadKey, &[0; 32], 0), 0);
            assert_eq!(state.input(Op::AeadNonce, &[0; 12], 0), 0);
            assert_eq!(state.input(op, &[0; 48], 0), 0);
            assert_eq!(state.input(Op::AeadAad, b"header", 0), 0);
            // Seal has a short destination. Open has an unauthentic record.
            let error = if op == Op::AeadPlaintext { -1 } else { -2 };
            assert_eq!(state.output(Op::AeadOutput, &mut dest), error);
            assert_eq!(state.output(Op::AeadOutput, &mut dest), -1);
            assert_eq!(dest, [0xa5; 32]);
        }
        for op in [Op::AesGcmPlaintext, Op::AesGcmCiphertext] {
            assert_eq!(state.input(Op::AesGcmKey, &[0; 32], 0), 0);
            assert_eq!(state.input(Op::AesGcmNonce, &[0; 12], 0), 0);
            assert_eq!(state.input(op, &[0; 48], 0), 0);
            assert_eq!(state.input(Op::AesGcmAad, b"header", 0), 0);
            let error = if op == Op::AesGcmPlaintext { -1 } else { -2 };
            assert_eq!(state.output(Op::AesGcmOutput, &mut dest), error);
            assert_eq!(state.output(Op::AesGcmOutput, &mut dest), -1);
            assert_eq!(dest, [0xa5; 32]);
        }
    }

    #[test]
    fn failures_discard_staged_keys_and_leave_the_destination_untouched() {
        let mut state = Pending::default();
        let mut dest = [0xa5; 32];
        assert_eq!(state.input(Op::HmacKey, b"key", 0), 0);
        assert_eq!(state.input(Op::HmacMessage, b"message", 0), 0);
        assert_eq!(state.input(Op::HmacVerify, &dest, 0), 0);
        assert_eq!(state.output(Op::HmacTag, &mut dest), -1);

        assert_eq!(state.input(Op::HkdfPrk, &[0x55; 32], 0), 0);
        assert_eq!(state.input(Op::HkdfInfo, b"context", 32), 0);
        assert_eq!(state.output(Op::HkdfOutput, &mut dest[..31]), -1);
        assert_eq!(state.output(Op::HkdfOutput, &mut dest), -1);
        assert_eq!(dest, [0xa5; 32]);

        let mut dest64 = [0xa5; 64];
        assert_eq!(state.input(Op::Hmac512Key, b"key", 0), 0);
        assert_eq!(state.input(Op::Hmac512Message, b"message", 0), 0);
        assert_eq!(state.input(Op::Hmac512Verify, &dest64, 0), 0);
        assert_eq!(state.output(Op::Hmac512Tag, &mut dest64), -1);
        assert_eq!(dest64, [0xa5; 64]);
    }

    #[test]
    fn ed25519_rfc8032_and_strict_verification() {
        let seed: [u8; 32] =
            hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
                .try_into()
                .unwrap();
        let sk = ed25519_from_seed(&seed);
        let pk = sk.verifying_key().to_bytes();
        assert_eq!(
            hex_encode(&pk),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
        let mut sig = ed25519_sign(&sk, b"");
        assert_eq!(
            hex_encode(&sig),
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        );
        assert!(ed25519_verify(&pk, b"", &sig));
        assert!(!ed25519_verify(&pk, b"x", &sig));
        sig[0] ^= 1;
        assert!(!ed25519_verify(&pk, b"", &sig));
        // Small-order identity public key is rejected by verify_strict.
        assert!(!ed25519_verify(&[0u8; 32], b"", &[0u8; 64]));
    }

    #[test]
    fn x25519_rfc7748_and_low_order_rejection() {
        let alice: [u8; 32] =
            hex_decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
                .try_into()
                .unwrap();
        let bob: [u8; 32] =
            hex_decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")
                .try_into()
                .unwrap();
        let apub = x25519_public_key(&alice);
        let bpub = x25519_public_key(&bob);
        assert_eq!(
            hex_encode(&apub),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
        assert_eq!(
            hex_encode(&bpub),
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
        );
        let shared = x25519_dh(&alice, &bpub).unwrap();
        assert_eq!(
            hex_encode(&shared[..]),
            "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
        );
        assert_eq!(&x25519_dh(&bob, &apub).unwrap()[..], &shared[..]);
        // Low-order point (all zeroes) must be rejected.
        assert!(x25519_dh(&alice, &[0u8; 32]).is_none());
    }

    #[test]
    fn ml_dsa_65_and_87_fips204_lamps_vectors_and_tamper_rejection() {
        let seed: [u8; 32] = (0u8..32).collect::<Vec<_>>().try_into().unwrap();
        let sk65 = ml_dsa_from_seed::<MlDsa65>(&seed);
        let pk65 = ml_dsa_public_key(&sk65);
        assert_eq!(pk65.len(), ML_DSA_65_PK_LEN);
        assert_eq!(
            hex_encode(&<Sha256 as sha2::Digest>::digest(&pk65)),
            "d666806e11cee19a7c989f7445f90dd419cf4d2d51db8c0fdb4c0f0a542238c9"
        );
        let mut sig65 = ml_dsa_sign(&sk65, b"trout fips 204").unwrap();
        assert_eq!(sig65.len(), 3309);
        assert!(ml_dsa_verify::<MlDsa65>(&pk65, b"trout fips 204", &sig65));
        assert!(!ml_dsa_verify::<MlDsa65>(&pk65, b"tampered", &sig65));
        sig65[0] ^= 0x80;
        assert!(!ml_dsa_verify::<MlDsa65>(&pk65, b"trout fips 204", &sig65));

        let sk87 = ml_dsa_from_seed::<MlDsa87>(&seed);
        let pk87 = ml_dsa_public_key(&sk87);
        assert_eq!(pk87.len(), ML_DSA_87_PK_LEN);
        assert_eq!(
            hex_encode(&<Sha256 as sha2::Digest>::digest(&pk87)),
            "91dc389cfaa01470b7f66eee45a4ae9026d154817c754dfe22298b3fa241ffcd"
        );
        let mut sig87 = ml_dsa_sign(&sk87, b"trout fips 204").unwrap();
        assert_eq!(sig87.len(), 4627);
        assert!(ml_dsa_verify::<MlDsa87>(&pk87, b"trout fips 204", &sig87));
        assert!(!ml_dsa_verify::<MlDsa87>(&pk87, b"tampered", &sig87));
        sig87[0] ^= 0x80;
        assert!(!ml_dsa_verify::<MlDsa87>(&pk87, b"trout fips 204", &sig87));
    }

    #[test]
    fn argon2id_reference_vector_and_invalid_params() {
        let mut state = Pending::default();
        let mut params = [0u8; 24];
        params[0..8].copy_from_slice(&256i64.to_le_bytes());
        params[8..16].copy_from_slice(&2i64.to_le_bytes());
        params[16..24].copy_from_slice(&1i64.to_le_bytes());
        assert_eq!(state.input(Op::Argon2Password, b"password", 0), 0);
        assert_eq!(state.input(Op::Argon2Salt, b"somesalt", 0), 0);
        assert_eq!(state.input(Op::Argon2Params, &params, 32), 0);
        let mut out = [0u8; 32];
        assert_eq!(state.output(Op::Argon2Output, &mut out), 32);
        assert_eq!(
            hex_encode(&out),
            "9dfeb910e80bad0311fee20f9c0e2b12c17987b4cac90c2ef54d5b3021c68bfe"
        );

        // Short salt rejected without touching destination.
        let mut untouched = [0xa5; 32];
        assert_eq!(state.input(Op::Argon2Password, b"password", 0), 0);
        assert_eq!(state.input(Op::Argon2Salt, b"short", 0), 0);
        assert_eq!(state.input(Op::Argon2Params, &params, 32), -2);
        assert_eq!(state.output(Op::Argon2Output, &mut untouched), -2);
        assert_eq!(untouched, [0xa5; 32]);
    }

    #[test]
    fn sha384_rejects_a_length_overflow_before_absorbing_any_bytes() {
        let mut stream = Sha384Stream {
            bytes: u128::MAX / 8 - 1,
            ..Sha384Stream::default()
        };
        assert!(!stream.update(b"ab"));
        assert!(stream.update(b"a"));
        assert!(stream.update(b""));
        assert!(!stream.update(b"b"));
        let expected = <Sha384 as sha2::Digest>::digest(b"a");
        assert_eq!(stream.finalize().as_slice(), expected.as_slice());
    }

    #[test]
    fn hmac_sha384_and_ecdsa_p256_p384_round_trip_and_tamper_rejection() {
        let mut state = Pending::default();
        let mut dest48 = [0xa5; 48];
        assert_eq!(state.input(Op::Hmac384Key, b"Jefe", 0), 0);
        assert_eq!(
            state.input(Op::Hmac384Message, b"what do ya want for nothing?", 0),
            0
        );
        assert_eq!(state.output(Op::Hmac384Tag, &mut dest48), 48);
        assert_eq!(
            hex_encode(&dest48),
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649"
        );
        assert_eq!(state.input(Op::Hmac384Key, b"Jefe", 0), 0);
        assert_eq!(
            state.input(Op::Hmac384Message, b"what do ya want for nothing?", 0),
            0
        );
        assert_eq!(state.input(Op::Hmac384Verify, &dest48, 0), 1);
        assert_eq!(state.output(Op::Hmac384Tag, &mut dest48), -1);

        // Zero scalars are invalid for P-256 and P-384.
        assert!(ecdsa_p256_from_bytes(&[0u8; ECDSA_P256_SCALAR_LEN]).is_none());
        assert!(ecdsa_p384_from_bytes(&[0u8; ECDSA_P384_SCALAR_LEN]).is_none());

        // P-256 sign/verify with uncompressed & compressed SEC1 keys + tamper checks.
        let p256_d: [u8; 32] =
            hex_decode("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721")
                .try_into()
                .unwrap();
        let sk256 = ecdsa_p256_from_bytes(&p256_d).unwrap();
        let pk256 = ecdsa_p256_public_key(&sk256);
        assert_eq!(pk256[0], 0x04);
        let compressed256 = sk256.verifying_key().to_sec1_point(true);
        let mut sig256 = ecdsa_p256_sign(&sk256, b"sample");
        assert!(ecdsa_p256_verify(&pk256, b"sample", &sig256));
        assert!(ecdsa_p256_verify(
            compressed256.as_bytes(),
            b"sample",
            &sig256
        ));
        assert!(!ecdsa_p256_verify(&pk256, b"tampered", &sig256));
        sig256[0] ^= 1;
        assert!(!ecdsa_p256_verify(&pk256, b"sample", &sig256));
        assert!(!ecdsa_p256_verify(&[0u8; 65], b"sample", &sig256));

        // P-384 sign/verify with uncompressed & compressed SEC1 keys + tamper checks.
        let p384_d: [u8; 48] = hex_decode(
            "6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d896d5724e4c70a825f872c9ea60d2edf5",
        )
        .try_into()
        .unwrap();
        let sk384 = ecdsa_p384_from_bytes(&p384_d).unwrap();
        let pk384 = ecdsa_p384_public_key(&sk384);
        assert_eq!(pk384[0], 0x04);
        let compressed384 = sk384.verifying_key().to_sec1_point(true);
        let mut sig384 = ecdsa_p384_sign(&sk384, b"sample");
        assert!(ecdsa_p384_verify(&pk384, b"sample", &sig384));
        assert!(ecdsa_p384_verify(
            compressed384.as_bytes(),
            b"sample",
            &sig384
        ));
        assert!(!ecdsa_p384_verify(&pk384, b"tampered", &sig384));
        sig384[0] ^= 1;
        assert!(!ecdsa_p384_verify(&pk384, b"sample", &sig384));
        assert!(!ecdsa_p384_verify(&[0u8; 97], b"sample", &sig384));
    }
}
