//! Object layouts for targets using Trout's frozen arithmetic profile.
use crate::layout::{TARGET_ARITH_PROFILE, TypeLayout};

/// Fixed-frame size at which both Darwin backends request the platform stack probe.
pub const DARWIN_LARGE_FRAME_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetLayout {
    pub triple: &'static str,
    pub llvm_datalayout: &'static str,
    pub pointer: TypeLayout,
    pub stack_align: u64,
    pub object_extension: &'static str,
    pub executable_extension: &'static str,
    pub arithmetic: &'static str,
}

/// A code-generation target validated for the current language release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetProfile(&'static TargetLayout);

impl std::ops::Deref for TargetProfile {
    type Target = TargetLayout;
    fn deref(&self) -> &TargetLayout {
        self.0
    }
}

impl TargetProfile {
    pub const LINUX_X64: Self = Self(&TargetLayout {
        triple: "x86_64-unknown-linux-gnu",
        llvm_datalayout: "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
        pointer: TypeLayout { size: 8, align: 8 },
        stack_align: 16,
        object_extension: "o",
        executable_extension: "",
        arithmetic: TARGET_ARITH_PROFILE,
    });
    pub const MACOS_ARM64: Self = Self(&TargetLayout {
        triple: "aarch64-apple-darwin",
        llvm_datalayout: "e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-n32:64-S128-Fn32",
        ..*Self::LINUX_X64.0
    });
    pub const WASM32_WASIP1: Self = Self(&TargetLayout {
        triple: "wasm32-wasip1",
        llvm_datalayout: "e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-n32:64-S128-ni:1:10:20",
        pointer: TypeLayout { size: 4, align: 4 },
        executable_extension: "wasm",
        ..*Self::LINUX_X64.0
    });
    pub const WASM32_UNKNOWN: Self = Self(&TargetLayout {
        triple: "wasm32-unknown-unknown",
        ..*Self::WASM32_WASIP1.0
    });
    /// Reserved for v0.3. The verifier and native linker do not support LLP64 yet.
    pub const WINDOWS_X64: TargetLayout = TargetLayout {
        triple: "x86_64-pc-windows-msvc",
        llvm_datalayout: "e-m:w-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
        object_extension: "obj",
        executable_extension: "exe",
        arithmetic: "llp64-ieee754-strict-v0.3",
        ..*Self::LINUX_X64.0
    };

    pub fn for_triple(triple: &str) -> Result<Self, String> {
        let supported = [
            Self::LINUX_X64,
            Self::MACOS_ARM64,
            Self::WASM32_WASIP1,
            Self::WASM32_UNKNOWN,
        ];
        supported
            .into_iter()
            .find(|profile| profile.triple == triple)
            .ok_or_else(|| {
                let triples = supported.map(|profile| profile.triple).join(", ");
                format!("unsupported target `{triple}` (supported: {triples})")
            })
    }

    pub fn is_wasm(self) -> bool {
        self.is_wasi() || self.is_freestanding_wasm()
    }

    pub fn is_wasi(self) -> bool {
        self == Self::WASM32_WASIP1
    }

    pub fn is_freestanding_wasm(self) -> bool {
        self == Self::WASM32_UNKNOWN
    }

    pub fn host() -> Result<Self, String> {
        match (std::env::consts::ARCH, std::env::consts::OS) {
            ("x86_64", "linux") if cfg!(target_env = "gnu") => Ok(Self::LINUX_X64),
            ("aarch64", "macos") => Ok(Self::MACOS_ARM64),
            (arch, os) => Err(format!("unsupported native host `{arch}-{os}`")),
        }
    }
}
