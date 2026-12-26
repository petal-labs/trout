//! Deterministic IEEE-754 binary32 (`f32`) decimal parsing and formatting helpers.
//!
//! Mirrors the `f64` `ParseDecimal` / `WriteDecimal` / `WriteDecimalFixed` operations
//! in `standard_io.rs`. Hooked into `Op` discriminants `900..=902` by `standard_io.rs`.

use std::io::Write;

/// Canonical quiet NaN bit pattern for IEEE-754 binary32 (`0x7fc0_0000`).
pub const CANONICAL_F32_NAN_BITS: u32 = 0x7fc0_0000;

/// Sentinel returned by [`parse_decimal_f32`] when parsing fails (negative, outside `0..=u32::MAX`).
pub const PARSE_F32_ERR: i64 = -1;

/// Parses a UTF-8 decimal string into IEEE-754 binary32 bits zero-extended to `i64`.
/// Returns [`PARSE_F32_ERR`] (`-1`) on invalid syntax or overflow to infinity.
pub fn parse_decimal_f32(bytes: &[u8]) -> i64 {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return PARSE_F32_ERR;
    };
    let Ok(v) = s.parse::<f32>() else {
        return PARSE_F32_ERR;
    };
    if v.is_infinite() && !matches!(s, "inf" | "+inf" | "-inf") {
        return PARSE_F32_ERR;
    }
    let bits = if v.is_nan() {
        CANONICAL_F32_NAN_BITS
    } else {
        v.to_bits()
    };
    i64::from(bits)
}

/// Formats an IEEE-754 binary32 value (passed as low-32 bits in `bits`) into `dest`.
/// Returns the number of bytes written, or `-1` if `dest` is too small.
pub fn write_decimal_f32(dest: &mut [u8], bits: i64) -> i64 {
    let v = f32::from_bits(bits as u32);
    let mut scratch = [0u8; 64];
    let mut out = std::io::Cursor::new(&mut scratch[..]);
    let ok = if v != 0.0 && v.is_finite() && !(1e-6_f32..1e21_f32).contains(&v.abs()) {
        write!(out, "{v:e}").is_ok()
    } else {
        write!(out, "{v}").is_ok()
    };
    if !ok {
        return -1;
    }
    let len = out.position() as usize;
    let Some(dst) = dest.get_mut(..len) else {
        return -1;
    };
    dst.copy_from_slice(&scratch[..len]);
    i64::try_from(len).unwrap_or(-1)
}

/// Formats an IEEE-754 binary32 value with `prec` fixed fractional digits into `dest`.
/// Returns the number of bytes written, or `-1` if `dest` is too small.
pub fn write_decimal_fixed_f32(dest: &mut [u8], bits: i64, prec: usize) -> i64 {
    // A finite binary32 has at most 39 integer digits and 149 exact fractional digits.
    let value = f32::from_bits(bits as u32);
    let clamped = prec.min(149);
    let mut scratch = [0u8; 256];
    let mut out = std::io::Cursor::new(&mut scratch[..]);
    if write!(out, "{value:.clamped$}").is_err() {
        return -1;
    }
    let digits = out.position() as usize;
    let extra = if value.is_finite() { prec - clamped } else { 0 };
    let Some(total) = digits.checked_add(extra) else {
        return -1;
    };
    let Some(dst) = dest.get_mut(..total) else {
        return -1;
    };
    dst[..digits].copy_from_slice(&scratch[..digits]);
    dst[digits..].fill(b'0');
    i64::try_from(total).unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_f32_roundtrip_and_edges() {
        let b = parse_decimal_f32(b"3.5");
        assert_eq!(b, i64::from(3.5_f32.to_bits()));
        let mut buf = [0u8; 32];
        let n = write_decimal_f32(&mut buf, b);
        assert_eq!(&buf[..n as usize], b"3.5");

        let neg_zero = parse_decimal_f32(b"-0.0");
        assert_eq!(neg_zero, i64::from((-0.0_f32).to_bits()));
        let n = write_decimal_f32(&mut buf, neg_zero);
        assert_eq!(&buf[..n as usize], b"-0");

        let nan = parse_decimal_f32(b"NaN");
        assert_eq!(nan, i64::from(CANONICAL_F32_NAN_BITS));
        assert_eq!(
            parse_decimal_f32(b"inf"),
            i64::from(f32::INFINITY.to_bits())
        );
        assert_eq!(
            parse_decimal_f32(b"-inf"),
            i64::from(f32::NEG_INFINITY.to_bits())
        );
        // Overflow to infinity from decimal literal is rejected.
        assert_eq!(parse_decimal_f32(b"1e40"), PARSE_F32_ERR);
        assert_eq!(parse_decimal_f32(b"not-a-float"), PARSE_F32_ERR);
        assert_eq!(parse_decimal_f32(&[0xff]), PARSE_F32_ERR);

        let tiny = i64::from(1e-10_f32.to_bits());
        let n = write_decimal_f32(&mut buf, tiny);
        assert!(n > 0);
        assert!(
            std::str::from_utf8(&buf[..n as usize])
                .unwrap()
                .contains('e')
        );

        let mut small = [0u8; 1];
        assert_eq!(write_decimal_f32(&mut small, b), -1);
    }

    #[test]
    fn fixed_f32_formatting_handles_precision_and_bounds() {
        let b = i64::from(1.25_f32.to_bits());
        let mut buf = [0u8; 256];
        let n = write_decimal_fixed_f32(&mut buf, b, 4);
        assert_eq!(&buf[..n as usize], b"1.2500");

        let n2 = write_decimal_fixed_f32(&mut buf, b, 160);
        assert_eq!(n2, 162);
        assert!(buf[..n2 as usize].starts_with(b"1.2500"));

        let inf = i64::from(f32::INFINITY.to_bits());
        let ni = write_decimal_fixed_f32(&mut buf, inf, 5);
        assert_eq!(&buf[..ni as usize], b"inf");

        let mut tiny = [0u8; 2];
        assert_eq!(write_decimal_fixed_f32(&mut tiny, b, 4), -1);
    }
}
