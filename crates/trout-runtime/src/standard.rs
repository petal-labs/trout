//! IEEE square root and single-rounding fused multiply-add, shared by both execution paths.
pub fn float(op: i64, a: f64, b: f64, c: f64) -> f64 {
    match op {
        0 => a.sqrt(),
        1 => a.mul_add(b, c),
        _ => f64::NAN,
    }
}
