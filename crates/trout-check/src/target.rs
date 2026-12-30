//! Object layouts for targets using Trout's frozen arithmetic profile.
use crate::layout::{TARGET_ARITH_PROFILE, TypeLayout};

/// Fixed-frame size at which both Darwin backends request the platform stack probe.
pub const DARWIN_LARGE_FRAME_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetLayout {
    pub triple: &'static str,
    pub llvm_datalayout: &'static str,
    pub pointer: TypeLayout,
    pub c_long: TypeLayout,
    pub stack_align: u64,
    pub object_extension: &'static str,
    pub executable_extension: &'static str,
    pub arithmetic: &'static str,
}

/// A validated layout and verification profile. Backend availability is separate.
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
        c_long: TypeLayout { size: 8, align: 8 },
        stack_align: 16,
        object_extension: "o",
        executable_extension: "",
        arithmetic: TARGET_ARITH_PROFILE,
    });
    pub const LINUX_ARM64: Self = Self(&TargetLayout {
        triple: "aarch64-unknown-linux-gnu",
        llvm_datalayout: "e-m:e-p270:32:32-p271:32:32-p272:64:64-i8:8:32-i16:16:32-i64:64-i128:128-n32:64-S128-Fn32",
        ..*Self::LINUX_X64.0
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
        c_long: TypeLayout { size: 4, align: 4 },
        executable_extension: "wasm",
        ..*Self::LINUX_X64.0
    });
    pub const WASM32_UNKNOWN: Self = Self(&TargetLayout {
        triple: "wasm32-unknown-unknown",
        ..*Self::WASM32_WASIP1.0
    });
    /// Windows x64 MSVC uses LLP64 at the C boundary.
    pub const WINDOWS_X64: Self = Self(&TargetLayout {
        triple: "x86_64-pc-windows-msvc",
        llvm_datalayout: "e-m:w-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
        c_long: TypeLayout { size: 4, align: 4 },
        object_extension: "obj",
        executable_extension: "exe",
        arithmetic: "llp64-ieee754-strict-v0.3",
        ..*Self::LINUX_X64.0
    });

    /// All target profiles recognized by the compiler, in deterministic order.
    pub const ALL: [Self; 6] = [
        Self::LINUX_X64,
        Self::LINUX_ARM64,
        Self::MACOS_ARM64,
        Self::WINDOWS_X64,
        Self::WASM32_WASIP1,
        Self::WASM32_UNKNOWN,
    ];

    pub fn for_triple(triple: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.triple == triple)
            .ok_or_else(|| {
                let triples = Self::ALL.map(|profile| profile.triple).join(", ");
                format!("unsupported target `{triple}` (supported: {triples})")
            })
    }

    /// Windows executables need the native MSVC runtime and SDK.
    pub fn require_linking(self) -> Result<(), String> {
        if self == Self::WINDOWS_X64 && Self::host().ok() != Some(self) {
            return Err(format!(
                "Windows executable linking for {} requires a native x64 MSVC host. Omit --bin for cross-object emission",
                self.triple
            ));
        }
        Ok(())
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

    pub fn is_linux(self) -> bool {
        self == Self::LINUX_X64 || self == Self::LINUX_ARM64
    }

    pub fn host() -> Result<Self, String> {
        Self::host_for(
            std::env::consts::ARCH,
            std::env::consts::OS,
            if cfg!(target_env = "gnu") {
                "gnu"
            } else if cfg!(target_env = "msvc") {
                "msvc"
            } else {
                ""
            },
        )
    }

    fn host_for(arch: &str, os: &str, env: &str) -> Result<Self, String> {
        match (arch, os) {
            ("x86_64", "linux") if env == "gnu" => Ok(Self::LINUX_X64),
            ("aarch64", "linux") if env == "gnu" => Ok(Self::LINUX_ARM64),
            ("aarch64", "macos") => Ok(Self::MACOS_ARM64),
            ("x86_64", "windows") if env == "msvc" => Ok(Self::WINDOWS_X64),
            (_, "windows") => Err(format!(
                "unsupported native host `{arch}-windows-{env}` (requires x86_64-pc-windows-msvc)"
            )),
            (arch, os) => Err(format!("unsupported native host `{arch}-{os}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_arm64_triple_resolves() {
        assert_eq!(
            TargetProfile::for_triple("aarch64-unknown-linux-gnu"),
            Ok(TargetProfile::LINUX_ARM64)
        );
    }

    #[test]
    fn all_targets_round_trip_with_unique_triples() {
        let mut seen = std::collections::BTreeSet::new();
        for profile in TargetProfile::ALL {
            assert!(seen.insert(profile.triple));
            assert_eq!(TargetProfile::for_triple(profile.triple), Ok(profile));
        }
        assert!(TargetProfile::for_triple("unknown-target-triple").is_err());
    }

    #[test]
    fn host_mapping_covers_supported_native_hosts() {
        assert_eq!(
            TargetProfile::host_for("aarch64", "linux", "gnu"),
            Ok(TargetProfile::LINUX_ARM64)
        );
        assert_eq!(
            TargetProfile::host_for("x86_64", "linux", "gnu"),
            Ok(TargetProfile::LINUX_X64)
        );
        assert_eq!(
            TargetProfile::host_for("aarch64", "macos", ""),
            Ok(TargetProfile::MACOS_ARM64)
        );
    }

    #[test]
    fn windows_requires_x64_msvc() {
        let target = TargetProfile::for_triple("x86_64-pc-windows-msvc").unwrap();
        assert_eq!(
            TargetProfile::host_for("x86_64", "windows", "msvc"),
            Ok(target)
        );
        for (arch, env) in [
            ("x86_64", "gnu"),
            ("aarch64", "msvc"),
            ("x86", "msvc"),
            ("x86_64", ""),
        ] {
            assert!(TargetProfile::host_for(arch, "windows", env).is_err());
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"))]
        assert_eq!(TargetProfile::host(), Ok(target));
    }

    #[test]
    fn unsupported_host_message_is_unchanged() {
        let err = TargetProfile::host_for("riscv64", "linux", "gnu").unwrap_err();
        assert!(
            err.contains("unsupported native host `riscv64-linux`"),
            "{err}"
        );
        assert!(TargetProfile::host_for("aarch64", "linux", "").is_err());
    }

    #[test]
    fn linux_arm64_shares_the_lp64_arithmetic_profile() {
        let (a, m) = (TargetProfile::LINUX_ARM64, TargetProfile::MACOS_ARM64);
        assert_eq!(a.pointer, m.pointer);
        assert_eq!(a.stack_align, m.stack_align);
        assert_eq!(a.arithmetic, m.arithmetic);
    }

    #[test]
    fn is_linux_only_for_linux_profiles() {
        assert!(TargetProfile::LINUX_X64.is_linux());
        assert!(TargetProfile::LINUX_ARM64.is_linux());
        assert!(!TargetProfile::MACOS_ARM64.is_linux());
        assert!(!TargetProfile::WASM32_WASIP1.is_linux());
        assert!(!TargetProfile::WASM32_UNKNOWN.is_linux());
    }
}
