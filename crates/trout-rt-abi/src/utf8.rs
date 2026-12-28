//! UTF-8 validation. It lives in its own module, and so its own codegen unit: an ELF
//! linker extracts whole archive members, so sharing a unit with `trout_rt_print_f64`
//! would link the host services that function uses into every program that validates text.
//! The validator is written out instead of calling `core::str::from_utf8`, which sits in
//! the one `core` archive member whose panic paths reference std's panic and backtrace code.
use crate::scalar::byte_slice;

/// # Safety
/// The input follows the same readable byte-slice contract as trout_rt_print_bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trout_rt_utf8(data: *const u8, len: i64) -> i64 {
    // SAFETY: this call only reads the caller-owned slice.
    let bytes = unsafe { byte_slice(data, len) };
    is_utf8(bytes).into()
}

/// Whether `bytes` is well-formed UTF-8 (no overlong forms, surrogates or values above U+10FFFF).
fn is_utf8(bytes: &[u8]) -> bool {
    let at = |i: usize| bytes.get(i).copied();
    let cont = |i: usize, lo: u8, hi: u8| at(i).is_some_and(|b| (lo..=hi).contains(&b));
    let mut i = 0;
    while let Some(first) = at(i) {
        let len = match first {
            0x00..=0x7F => 1,
            0xC2..=0xDF if cont(i + 1, 0x80, 0xBF) => 2,
            0xE0 if cont(i + 1, 0xA0, 0xBF) && cont(i + 2, 0x80, 0xBF) => 3,
            0xE1..=0xEC | 0xEE..=0xEF if cont(i + 1, 0x80, 0xBF) && cont(i + 2, 0x80, 0xBF) => 3,
            0xED if cont(i + 1, 0x80, 0x9F) && cont(i + 2, 0x80, 0xBF) => 3,
            0xF0 if cont(i + 1, 0x90, 0xBF)
                && cont(i + 2, 0x80, 0xBF)
                && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            0xF1..=0xF3
                if cont(i + 1, 0x80, 0xBF)
                    && cont(i + 2, 0x80, 0xBF)
                    && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            0xF4 if cont(i + 1, 0x80, 0x8F)
                && cont(i + 2, 0x80, 0xBF)
                && cont(i + 3, 0x80, 0xBF) =>
            {
                4
            }
            _ => return false,
        };
        i += len;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::is_utf8;

    #[test]
    fn agrees_with_std_on_boundary_bytes() {
        const BYTES: [u8; 27] = [
            0x00, 0x41, 0x7F, 0x80, 0x8F, 0x90, 0x9F, 0xA0, 0xBF, 0xC0, 0xC1, 0xC2, 0xDF, 0xE0,
            0xE1, 0xEC, 0xED, 0xEE, 0xEF, 0xF0, 0xF1, 0xF3, 0xF4, 0xF5, 0xF8, 0xFE, 0xFF,
        ];
        let mut stack = vec![Vec::new()];
        while let Some(seq) = stack.pop() {
            assert_eq!(
                is_utf8(&seq),
                std::str::from_utf8(&seq).is_ok(),
                "{seq:02X?}"
            );
            if seq.len() < 4 {
                for b in BYTES {
                    let mut next = seq.clone();
                    next.push(b);
                    stack.push(next);
                }
            }
        }
    }
}
