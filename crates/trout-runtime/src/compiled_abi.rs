//! Value types for the native compiled-scope interface.
use crate::CompiledScopeOutcome;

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
