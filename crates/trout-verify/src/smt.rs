//! `cvc5` discovery, for the tools that still report or require it.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn executable_works(bin: &std::path::Path) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Discovers a usable `cvc5` binary in priority order:
/// 1. `TROUT_CVC5` environment variable
/// 2. `~/.trout/bin/cvc5` (installed by `trout setup cvc5`)
/// 3. `cvc5` on `PATH`
/// 4. `/opt/homebrew/bin/cvc5` and `/usr/local/bin/cvc5`
pub fn discover_cvc5() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("TROUT_CVC5").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if executable_works(&p) {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let p = PathBuf::from(home).join(".trout/bin/cvc5");
        if p.is_file() && executable_works(&p) {
            return Some(p);
        }
    }
    let bare = PathBuf::from("cvc5");
    if executable_works(&bare) {
        return Some(bare);
    }
    for candidate in ["/opt/homebrew/bin/cvc5", "/usr/local/bin/cvc5"] {
        let p = PathBuf::from(candidate);
        if p.is_file() && executable_works(&p) {
            return Some(p);
        }
    }
    None
}

/// Checks whether a `cvc5` binary is available via `TROUT_CVC5`, `~/.trout/bin`, `PATH`, or Homebrew.
pub fn cvc5_available() -> bool {
    discover_cvc5().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_cvc5_is_consistent_with_cvc5_available() {
        assert_eq!(discover_cvc5().is_some(), cvc5_available());
    }
}
