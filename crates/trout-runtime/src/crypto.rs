//! Each keyed operation borrows one Trout byte view at a time. Lowering emits
//! the whole sequence synchronously on the same thread-local runtime table.
use crate::standard_io::Op;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::{fmt, mem};
use zeroize::Zeroizing;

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
            _ => return -1,
        };
        0
    }

    pub(crate) fn output(&mut self, op: Op, dest: &mut [u8]) -> i64 {
        match (op, mem::take(self)) {
            (Op::HmacTag, Self::Mac(mac)) if dest.len() == 32 => {
                dest.copy_from_slice(mac.finalize().as_bytes());
            }
            (Op::HkdfOutput, Self::Output(key)) if dest.len() == key.len() => {
                dest.copy_from_slice(&key);
            }
            _ => return -1,
        }
        dest.len() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
