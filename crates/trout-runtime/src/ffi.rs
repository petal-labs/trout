//! Quarantined C ABI FFI executable boundary contract guard (Spec v0.1 §8.2).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfiBoundaryViolation {
    pub symbol: String,
    pub clause: &'static str, // "req" | "ens"
    pub detail: String,
}

/// Wraps a quarantined `trusted extern "C"` invocation with executable-subset boundary checks.
pub fn call_quarantined_ffi<In, Out, Pre, Post, F>(
    symbol: &str,
    input: In,
    req_check: Pre,
    ens_check: Post,
    ffi_fn: F,
) -> Result<Out, FfiBoundaryViolation>
where
    Pre: FnOnce(&In) -> Result<(), String>,
    Post: FnOnce(&In, &Out) -> Result<(), String>,
    F: FnOnce(&In) -> Out,
{
    if let Err(detail) = req_check(&input) {
        return Err(FfiBoundaryViolation {
            symbol: symbol.to_string(),
            clause: "req",
            detail,
        });
    }
    let out = ffi_fn(&input);
    if let Err(detail) = ens_check(&input, &out) {
        return Err(FfiBoundaryViolation {
            symbol: symbol.to_string(),
            clause: "ens",
            detail,
        });
    }
    Ok(out)
}
