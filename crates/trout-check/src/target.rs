//! Native object and arithmetic layouts. Only LP64 targets are enabled in v0.2.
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
        [Self::LINUX_X64, Self::MACOS_ARM64]
            .into_iter()
            .find(|profile| profile.triple == triple)
            .ok_or_else(|| {
                format!(
                    "unsupported target `{triple}` (supported: {}, {})",
                    Self::LINUX_X64.triple,
                    Self::MACOS_ARM64.triple
                )
            })
    }

    pub fn host() -> Result<Self, String> {
        match (std::env::consts::ARCH, std::env::consts::OS) {
            ("x86_64", "linux") if cfg!(target_env = "gnu") => Ok(Self::LINUX_X64),
            ("aarch64", "macos") => Ok(Self::MACOS_ARM64),
            (arch, os) => Err(format!("unsupported native host `{arch}-{os}`")),
        }
    }
}
