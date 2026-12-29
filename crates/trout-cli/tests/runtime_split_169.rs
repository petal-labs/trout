//! Link-content checks for the per-subsystem runtime entry points (#169): a program links a
//! subsystem's code only when it calls that subsystem.
//!
//! A symbol belongs to a family only when its own path starts with that family's crate.
//! Generic code from another crate that merely names the family's types, such as
//! `core::ptr::drop_glue::<…mio::…>` or `<alloc::vec::Vec<brotli::…>>::into_boxed_slice`,
//! does not count. aws-lc's C symbols carry the `aws_lc_` prefix.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const NM: &str = if cfg!(windows) { "llvm-nm" } else { "nm" };

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn has_nm() -> bool {
    if Command::new(NM).arg("--version").output().is_ok() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "nm is required in CI to check the linked symbols"
    );
    eprintln!("skipping: nm is not installed");
    false
}

/// Builds `source` with `--bin --release`, plus `--symbols` when asked, into `dir`.
fn build(dir: &Path, source: &Path, symbols: bool) -> PathBuf {
    let exe = dir
        .join(if symbols { "with_symbols" } else { "stripped" })
        .with_extension(std::env::consts::EXE_EXTENSION);
    let mut args = vec!["build", "--bin", "--release"];
    if symbols {
        args.push("--symbols");
    }
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(args)
        .arg("-o")
        .arg(&exe)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    exe
}

/// One defined symbol of a linked program, demangled.
struct Symbol {
    name: String,
    size: u64,
}

impl Symbol {
    /// The crate whose path the symbol's own item starts with, or `None` for a C symbol.
    fn krate(&self) -> Option<&str> {
        let name = self.name.as_str();
        if !name.contains("::") {
            return None;
        }
        // `<Self as Trait>::item` or `<Self>::item`: the item belongs to `Self`'s path.
        let path = match name.strip_prefix('<') {
            Some(inner) => {
                let mut depth = 0usize;
                let end = inner
                    .char_indices()
                    .find(|&(i, c)| match c {
                        '<' => {
                            depth += 1;
                            false
                        }
                        '>' if depth == 0 => true,
                        '>' => {
                            depth -= 1;
                            false
                        }
                        ' ' if depth == 0 => inner[i..].starts_with(" as "),
                        _ => false,
                    })
                    .map_or(inner.len(), |(i, _)| i);
                &inner[..end]
            }
            None => name,
        };
        // References, slices, tuples and pointers are built-in types.
        if !path.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return Some("core");
        }
        let end = path.find(['<', ':']).unwrap_or(path.len());
        Some(&path[..end])
    }

    fn in_family(&self, family: &str) -> bool {
        match self.krate() {
            Some(krate) => krate.starts_with(family),
            None => family == "aws_lc" && self.name.trim_start_matches('_').starts_with("aws_lc_"),
        }
    }
}

/// A linked program's demangled symbols.
struct Linked {
    program: String,
    symbols: Vec<Symbol>,
}

impl Linked {
    /// Builds `source` with symbols and lists them, and prints the stripped size.
    fn build(program: &str, source: &Path) -> Self {
        let dir =
            std::env::temp_dir().join(format!("trout_split_169_{}_{program}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = build(&dir, source, true);
        let mut nm = Command::new(NM);
        nm.args(["-C", "--defined-only"]);
        if cfg!(target_os = "linux") {
            nm.arg("-S");
        }
        let nm = nm.arg(&exe).output().unwrap();
        assert!(
            nm.status.success(),
            "{}",
            String::from_utf8_lossy(&nm.stderr)
        );
        let symbols = parse(&String::from_utf8_lossy(&nm.stdout));
        let stripped = fs::metadata(build(&dir, source, false)).unwrap().len();
        fs::remove_dir_all(&dir).ok();
        let linked = Self {
            program: program.to_owned(),
            symbols,
        };
        assert!(
            linked
                .symbols
                .iter()
                .any(|s| s.krate() == Some("trout_runtime")),
            "nm -C must demangle Rust symbols for the crate checks to mean anything"
        );
        let aws = linked.hits("aws_lc");
        eprintln!(
            "{program}: {stripped} bytes stripped (--bin --release); aws-lc residue {} symbols, {} bytes",
            aws.len(),
            aws.iter().map(|s| s.size).sum::<u64>()
        );
        linked
    }

    fn hits(&self, family: &str) -> Vec<&Symbol> {
        self.symbols
            .iter()
            .filter(|s| s.in_family(family))
            .collect()
    }

    fn has(&self, family: &str) -> bool {
        !self.hits(family).is_empty()
    }

    fn assert_absent(&self, families: &[&str]) {
        for family in families {
            let hits: Vec<_> = self.hits(family).iter().take(5).map(|s| &s.name).collect();
            assert!(
                hits.is_empty(),
                "{} must not link `{family}`; first hits: {hits:#?}",
                self.program
            );
        }
    }

    /// Linux keeps only aws-lc's tiny always-initialized state (locks, `OPENSSL_armcap_P`);
    /// anything larger means real aws-lc code was linked.
    #[cfg(target_os = "linux")]
    fn assert_aws_lc_residue_is_tiny(&self) {
        let hits = self.hits("aws_lc");
        let bytes: u64 = hits.iter().map(|s| s.size).sum();
        let names: Vec<_> = hits.iter().map(|s| (&s.name, s.size)).collect();
        assert!(
            bytes <= 4096,
            "{} links {bytes} bytes of aws-lc: {names:#?}",
            self.program
        );
    }
}

/// Parses `nm -C --defined-only` output, with `-S` sizes on Linux. Elsewhere a symbol's size
/// is the distance to the next symbol's address.
fn parse(listing: &str) -> Vec<Symbol> {
    let hex = |s: &str| u64::from_str_radix(s, 16).ok();
    let mut rows: Vec<(u64, Option<u64>, String)> = listing
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, ' ');
            let address = hex(parts.next()?)?;
            let second = parts.next()?;
            let third = parts.next()?;
            match (hex(second), parts.next()) {
                (Some(size), Some(name)) if second.len() > 1 && third.len() == 1 => {
                    Some((address, Some(size), name.to_owned()))
                }
                _ => Some((address, None, line.splitn(3, ' ').nth(2)?.to_owned())),
            }
        })
        .collect();
    rows.sort_by_key(|r| r.0);
    let next: Vec<u64> = rows.iter().skip(1).map(|r| r.0).chain([0]).collect();
    rows.into_iter()
        .zip(next)
        .map(|((address, size, name), next)| Symbol {
            name,
            size: size.unwrap_or(next.saturating_sub(address)),
        })
        .collect()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}.tr"))
}

/// The families a program without TLS, compression, AEAD, signatures or password hashing must not
/// link. On Linux this is the full list, with aws-lc checked by size.
#[cfg(target_os = "linux")]
const FORBIDDEN: &[&str] = &[
    "rustls",
    "webpki",
    "brotli",
    "ruzstd",
    "ml_dsa",
    "p256",
    "p384",
    "ed25519",
    "curve25519",
    "argon2",
    "chacha20",
    "aes_gcm",
];

/// On macOS, ld64 loads every archive member that a loaded member names, even from dead code,
/// so aws-lc's static constructors and assembly objects stay in every program that loads the
/// runtime members naming them, which is any program that calls a host-op pair; see the #169
/// follow-up, #216: "macOS ld64 keeps aws-lc via dead-atom member loading". The Rust crates are
/// still checked, and the aws-lc residue is printed instead of asserted.
#[cfg(any(target_os = "macos", windows))]
const FORBIDDEN: &[&str] = &[
    "rustls",
    "webpki",
    "brotli",
    "ruzstd",
    "ml_dsa",
    "ed25519",
    "curve25519",
    "argon2",
    "p256",
    "p384",
    "chacha20",
    "aes_gcm",
];

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
const FORBIDDEN: &[&str] = &[];

fn assert_aws_lc(linked: &Linked) {
    #[cfg(target_os = "linux")]
    linked.assert_aws_lc_residue_is_tiny();
    #[cfg(not(target_os = "linux"))]
    let _ = linked;
}

#[test]
fn fs_program_links_no_crypto_tls_or_compression() {
    if !has_nm() {
        return;
    }
    let linked = Linked::build("runtime_split_fs", &fixture("runtime_split_fs"));
    assert!(
        linked
            .symbols
            .iter()
            .any(|s| s.name.ends_with("trout_rt_fs_input")),
        "the file program must call the Fs entry point"
    );
    linked.assert_absent(FORBIDDEN);
    assert_aws_lc(&linked);
}

#[test]
fn scoped_fs_program_links_no_net_or_tls() {
    if !has_nm() {
        return;
    }
    let linked = Linked::build(
        "runtime_split_scoped_fs",
        &fixture("runtime_split_scoped_fs"),
    );
    assert!(
        linked
            .symbols
            .iter()
            .any(|s| s.name.ends_with("trout_rt_fs_input")),
        "the scoped file program must call the Fs entry point"
    );
    linked.assert_absent(FORBIDDEN);
    linked.assert_absent(&["mio"]);
    assert_aws_lc(&linked);
}

#[test]
fn sha256_program_links_no_tls_compression_or_pq() {
    if !has_nm() {
        return;
    }
    let linked = Linked::build(
        "sha256_rt_4mb",
        &repo_root().join("benchmarks/trout/sha256_rt_4mb.tr"),
    );
    assert!(
        linked
            .symbols
            .iter()
            .any(|s| s.name.ends_with("trout_rt_crypto_hash_input")),
        "sha256_rt_4mb must call the CryptoHash entry point"
    );
    // A hash-only program must not reach AEAD, signature or password-hashing code either, so
    // it gets the full list; the explicit five also apply on OSes without a list.
    linked.assert_absent(FORBIDDEN);
    linked.assert_absent(&["brotli", "ruzstd", "ml_dsa", "rustls", "webpki"]);
    assert_aws_lc(&linked);
}

#[test]
fn tls_program_links_rustls() {
    if !has_nm() {
        return;
    }
    let linked = Linked::build("runtime_split_tls", &fixture("runtime_split_tls"));
    assert!(
        linked
            .symbols
            .iter()
            .any(|s| s.name.ends_with("trout_rt_tls_input"))
            && linked.has("rustls"),
        "a std::tls program must link rustls, or the negative checks prove nothing"
    );
}

#[test]
fn compression_program_links_brotli() {
    if !has_nm() {
        return;
    }
    let linked = Linked::build("compression_pipe", &fixture("compression_pipe"));
    assert!(
        linked.has("brotli"),
        "a std::compress program must link brotli, or the negative checks prove nothing"
    );
}

#[test]
fn symbols_belong_to_their_own_path() {
    let sym = |name: &str| Symbol {
        name: name.to_owned(),
        size: 0,
    };
    let merged = sym(
        "core::ptr::drop_glue::<core::io::write::default_write_fmt::Adapter<mio::net::tcp::stream::TcpStream>>",
    );
    assert_eq!(merged.krate(), Some("core"));
    assert!(!merged.in_family("mio"));
    let boxed = sym("<alloc::vec::Vec<brotli::enc::histogram::ContextType>>::into_boxed_slice");
    assert_eq!(boxed.krate(), Some("alloc"));
    let own = sym("<rustls::error::Error as core::fmt::Debug>::fmt");
    assert!(own.in_family("rustls"));
    assert!(sym("brotli_decompressor::state::BrotliState::new").in_family("brotli"));
    assert_eq!(
        sym("<&rustls::Error as core::fmt::Debug>::fmt").krate(),
        Some("core")
    );
    assert!(sym("_aws_lc_0_48_0_OPENSSL_cleanse").in_family("aws_lc"));
    assert!(sym("aws_lc_0_48_0_CRYPTO_once").in_family("aws_lc"));
    assert!(!sym("_curve25519_x25519base_byte_constant").in_family("curve25519"));
    assert!(!sym("_trout_rt_fs_input").in_family("aws_lc"));
}
