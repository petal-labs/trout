//! Value types for the native compiled-scope interface.
use crate::CompiledScopeOutcome;
use std::alloc::Layout;

/// Layout of a mapping and its ownership header, including optional guard pages.
pub fn mapping_layout(bytes: i64, header: Layout, guard: usize) -> Option<Layout> {
    let inner = usize::try_from(bytes)
        .ok()?
        .checked_add(header.size())?
        .checked_next_multiple_of(guard.max(1))?;
    Layout::from_size_align(inner.checked_add(guard.checked_mul(2)?)?, header.align()).ok()
}

#[repr(C)]
pub struct ScopeResult {
    tag: i64,
    value: i64,
}

impl ScopeResult {
    pub const INVALID: Self = Self { tag: 2, value: 0 };
}

impl From<CompiledScopeOutcome> for ScopeResult {
    fn from(outcome: CompiledScopeOutcome) -> Self {
        match outcome.value {
            Ok(value) => Self { tag: 0, value },
            Err(value) => Self { tag: 1, value },
        }
    }
}

#[repr(C)]
pub struct Child {
    delay_ms: u32,
    value: i64,
    is_error: u32,
    cancel_ms: u32,
}

impl Child {
    pub fn spec(self) -> Option<(u64, Result<i64, i64>, u64)> {
        let value = match self.is_error {
            0 => Ok(self.value),
            1 => Err(self.value),
            _ => return None,
        };
        Some((self.delay_ms.into(), value, self.cancel_ms.into()))
    }
}

use std::io::{self, Write};

// The scalar C ABI can embed these helpers without loading a host-services object.
#[inline]
pub fn write_line(bytes: &[u8]) {
    #[cfg(unix)]
    if crate::sigpipe::catch_sigpipe().is_err() {
        std::process::exit(1);
    }
    let mut out = io::stdout().lock();
    if out
        .write_all(bytes)
        .and_then(|()| out.write_all(b"\n"))
        .is_err()
    {
        std::process::exit(1);
    }
}

#[inline]
pub fn print_i64(value: i64) {
    #[cfg(unix)]
    if crate::sigpipe::catch_sigpipe().is_err() {
        std::process::exit(1);
    }
    if writeln!(io::stdout().lock(), "{value}").is_err() {
        std::process::exit(1);
    }
}
/// Format with six significant digits, as in C's default `%g` conversion.
#[inline]
pub fn format_f64(value: f64) -> String {
    if value.is_nan() {
        return if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        }
        .into();
    }
    if value.is_infinite() {
        return value.to_string();
    }
    // Rounding can carry into the next exponent, changing the choice of notation.
    let rounded = format!("{value:.5e}");
    let (mantissa, exponent) = rounded.split_once('e').expect("finite scientific notation");
    let exponent: i32 = exponent.parse().expect("decimal exponent");
    if !(-4..6).contains(&exponent) {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{mantissa}e{exponent:+03}");
    }
    let precision = (5 - exponent) as usize;
    let fixed = format!("{value:.precision$}");
    if precision == 0 {
        fixed
    } else {
        fixed.trim_end_matches('0').trim_end_matches('.').into()
    }
}

#[inline]
pub fn print_f64(value: f64) {
    write_line(format_f64(value).as_bytes());
}

pub fn print_buffer(buf: &[u8], len: i32) {
    if let Some(bytes) = usize::try_from(len)
        .ok()
        .filter(|n| *n < buf.len())
        .and_then(|n| buf.get(..n))
    {
        write_line(bytes);
    } else {
        std::process::exit(1);
    }
}
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub fn trap(_code: i64) -> ! {
    core::arch::wasm32::unreachable()
}
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[inline]
pub fn trap(code: i64) -> ! {
    let reason = match code {
        100 => "assertion failed",
        101 => "FFI precondition (req) violated",
        102 => "FFI postcondition (ens) violated",
        103 => "invalid dyn Spec tag",
        104 => "stack pool exhausted (Box allocation)",
        _ => "runtime trap",
    };
    let _ = writeln!(io::stderr().lock(), "trout trap ({code}): {reason}");
    crate::tty::restore_on_exit();
    std::process::exit((code & 255) as i32);
}

use crate::{SimRuntime, StackPool, TaskPool};

/// PollCancelChild indexes the two runtime slots.
pub fn poll_result(out: [i64; 5]) -> [i64; 5] {
    if out[0] == 4 && !matches!(out[1], 0 | 1) {
        [2, -103, 0, 0, 0]
    } else {
        out
    }
}
pub fn sim_driver(
    pool_bytes: usize,
    seed: u64,
    first: Child,
    second: Child,
    step: Option<impl FnMut(i64, i64, i64) -> [i64; 5]>,
) -> ScopeResult {
    let (Some(step), Some(a), Some(b)) = (step, first.spec(), second.spec()) else {
        return ScopeResult::INVALID;
    };
    sim(pool_bytes, seed, a, b, step)
}
pub fn sim(
    pool_bytes: usize,
    seed: u64,
    a: (u64, Result<i64, i64>, u64),
    b: (u64, Result<i64, i64>, u64),
    step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    SimRuntime::seeded(seed)
        .drive_compiled_scope(
            &mut TaskPool::fixed(2),
            &mut StackPool::new(pool_bytes),
            [a, b],
            step,
        )
        .into()
}
#[cfg(not(target_family = "wasm"))]
pub fn os_addr(
    pool_bytes: usize,
    addr: std::net::SocketAddr,
    deadline_ms: u32,
    step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    use crate::OsRuntime;
    use std::time::Duration;
    OsRuntime::new(addr)
        .drive_compiled_scope_os(
            Duration::from_millis(deadline_ms.into()),
            &mut TaskPool::fixed(2),
            &mut StackPool::new(pool_bytes),
            step,
        )
        .into()
}

#[cfg(target_family = "wasm")]
pub fn os_addr(
    _pool_bytes: usize,
    _addr: std::net::SocketAddr,
    _deadline_ms: u32,
    _step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    ScopeResult::INVALID
}

pub fn os(
    pool_bytes: usize,
    ipv4: u32,
    port: u16,
    deadline_ms: u32,
    step: impl FnMut(i64, i64, i64) -> [i64; 5],
) -> ScopeResult {
    use std::net::{Ipv4Addr, SocketAddr};
    os_addr(
        pool_bytes,
        SocketAddr::from((Ipv4Addr::from(ipv4), port)),
        deadline_ms,
        step,
    )
}

#[cfg(test)]
mod tests {
    use super::{Layout, format_f64, mapping_layout};

    #[test]
    fn mappings_account_for_headers_alignment_guards_and_overflow() {
        let header = Layout::from_size_align(16, 8).unwrap();
        assert_eq!(mapping_layout(7, header, 0).unwrap().size(), 23);
        assert_eq!(mapping_layout(0, header, 4096).unwrap().size(), 3 * 4096);
        assert!(mapping_layout(-1, header, 0).is_none());
        assert!(mapping_layout(isize::MAX as i64, header, 0).is_none());
        assert!(mapping_layout(0, header, usize::MAX).is_none());
    }

    #[test]
    fn general_float_format_uses_the_rounded_exponent_and_preserves_signs() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.5, "1.5"),
            (1e-5, "1e-05"),
            (1e-4, "0.0001"),
            (1e6, "1e+06"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (123456.5, "123456"),
            (999999.5, "1e+06"),
            (0.00009999999, "0.0001"),
            (f64::from_bits(1), "4.94066e-324"),
            (f64::MAX, "1.79769e+308"),
            (f64::NAN, "nan"),
            (-f64::NAN, "-nan"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(format_f64(value), expected, "{value:?}");
        }
    }
}
