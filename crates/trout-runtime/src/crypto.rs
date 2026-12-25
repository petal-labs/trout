//! Streaming digests and keyed operations built on RustCrypto.
//! Each keyed operation borrows one Trout byte view at a time. Lowering emits
//! the whole sequence synchronously on the same thread-local runtime table.
use crate::standard_io::Op;
use chacha20poly1305::{AeadInOut, ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::{fmt, mem};
use zeroize::Zeroizing;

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

const TAG_LEN: usize = 16;
// The provider's IETF stream starts payload encryption at counter 1 and
// supports (2^32 - 2) more 64-byte blocks from that position.
const MAX_PAYLOAD: u64 = (u32::MAX as u64 - 1) * 64;

fn aead_record_capacity(input_len: usize, seal: bool) -> Option<usize> {
    let size = if seal {
        input_len.checked_add(TAG_LEN)?
    } else {
        input_len
    };
    let payload_len = size.checked_sub(TAG_LEN)?;
    (payload_len as u64 <= MAX_PAYLOAD).then_some(size)
}

pub(crate) fn operation(code: i64) -> Option<Op> {
    let index = usize::try_from(code.checked_sub(Op::HmacKey as i64)?).ok()?;
    [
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
}

#[derive(Default)]
pub(crate) enum Pending {
    #[default]
    Empty,
    Mac(Hmac<Sha256>),
    Kdf(Hkdf<Sha256>),
    Output(Zeroizing<Vec<u8>>),
    AeadKey(ChaCha20Poly1305),
    AeadNonce(ChaCha20Poly1305, Nonce),
    AeadRecord {
        cipher: ChaCha20Poly1305,
        nonce: Nonce,
        record: Zeroizing<Vec<u8>>,
        seal: bool,
    },
    AeadOutput(Zeroizing<Vec<u8>>),
    AuthenticationFailed,
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pending { .. }")
    }
}

impl Pending {
    pub(crate) fn input(&mut self, op: Op, bytes: &[u8], output_len: i64) -> i64 {
        // Consume the previous state even on errors or a failed verification.
        *self = match (op, mem::take(self)) {
            (Op::HmacKey, _) => {
                Self::Mac(Hmac::new_from_slice(bytes).expect("HMAC accepts any key length"))
            }
            (Op::HmacMessage, Self::Mac(mut mac)) => {
                mac.update(bytes);
                Self::Mac(mac)
            }
            (Op::HmacVerify, Self::Mac(mac)) => return mac.verify_slice(bytes).is_ok().into(),
            (Op::HkdfIkm, Self::Mac(mut extract)) => {
                // RFC 5869 section 2.2: PRK = HMAC(salt, IKM).
                extract.update(bytes);
                let prk = extract.finalize();
                Self::Kdf(Hkdf::from_prk(prk.as_bytes()).expect("SHA-256 produces a 32-byte PRK"))
            }
            (Op::HkdfPrk, _) => match Hkdf::from_prk(bytes) {
                Ok(kdf) => Self::Kdf(kdf),
                Err(_) => return -1,
            },
            (Op::HkdfInfo, Self::Kdf(kdf)) if (0..=255 * 32).contains(&output_len) => {
                let len = output_len as usize;
                let mut output = Zeroizing::new(Vec::new());
                if output.try_reserve_exact(len).is_err() {
                    return -1;
                }
                output.resize(len, 0);
                if kdf.expand(bytes, &mut output).is_err() {
                    return -1;
                }
                Self::Output(output)
            }
            (Op::AeadKey, _) => match ChaCha20Poly1305::new_from_slice(bytes) {
                Ok(cipher) => Self::AeadKey(cipher),
                Err(_) => return -1,
            },
            (Op::AeadNonce, Self::AeadKey(cipher)) => match Nonce::try_from(bytes) {
                Ok(nonce) => Self::AeadNonce(cipher, nonce),
                Err(_) => return -1,
            },
            (Op::AeadPlaintext | Op::AeadCiphertext, Self::AeadNonce(cipher, nonce)) => {
                let seal = op == Op::AeadPlaintext;
                let Some(record_len) = aead_record_capacity(bytes.len(), seal) else {
                    return -1;
                };
                let mut record = Zeroizing::new(Vec::new());
                // Reserve the full record up front so appending a tag never moves the buffer.
                if record.try_reserve_exact(record_len).is_err() {
                    return -1;
                }
                record.extend_from_slice(bytes);
                Self::AeadRecord {
                    cipher,
                    nonce,
                    record,
                    seal,
                }
            }
            (
                Op::AeadAad,
                Self::AeadRecord {
                    cipher,
                    nonce,
                    mut record,
                    seal,
                },
            ) => {
                if seal {
                    if cipher
                        .encrypt_in_place(&nonce, bytes, &mut *record)
                        .is_err()
                    {
                        return -1;
                    }
                    Self::AeadOutput(record)
                } else if cipher.decrypt_in_place(&nonce, bytes, &mut *record).is_ok() {
                    Self::AeadOutput(record)
                } else {
                    Self::AuthenticationFailed
                }
            }
            _ => return -1,
        };
        0
    }

    pub(crate) fn output(&mut self, op: Op, dest: &mut [u8]) -> i64 {
        match (op, mem::take(self)) {
            (Op::HmacTag, Self::Mac(mac)) if dest.len() == 32 => {
                dest.copy_from_slice(mac.finalize().as_bytes());
            }
            (Op::HkdfOutput, Self::Output(bytes)) | (Op::AeadOutput, Self::AeadOutput(bytes))
                if dest.len() == bytes.len() =>
            {
                dest.copy_from_slice(&bytes);
            }
            (Op::AeadOutput, Self::AuthenticationFailed) => return -2,
            _ => return -1,
        }
        dest.len() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn aead_length_limits_include_the_full_tag() {
        assert_eq!(aead_record_capacity(0, true), Some(TAG_LEN));
        assert_eq!(aead_record_capacity(TAG_LEN, false), Some(TAG_LEN));
        assert_eq!(aead_record_capacity(TAG_LEN - 1, false), None);
        assert_eq!(aead_record_capacity(usize::MAX, true), None);
        if let Ok(max) = usize::try_from(MAX_PAYLOAD) {
            assert_eq!(aead_record_capacity(max, true), Some(max + TAG_LEN));
            assert_eq!(
                aead_record_capacity(max + TAG_LEN, false),
                Some(max + TAG_LEN)
            );
            assert_eq!(aead_record_capacity(max + 1, true), None);
            assert_eq!(aead_record_capacity(max + TAG_LEN + 1, false), None);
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
    }
}
