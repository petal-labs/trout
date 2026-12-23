//! Developer toolchain diagnostics (`trout doctor`) and SHA-256-verified solver setup
//! (`trout setup cvc5`).

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use trout_check::TargetProfile;
use trout_kernel::{JsonVal, KERNEL_VERSION, Sha256};
use trout_llvm::{NativeScratch, clang_binary};
use trout_verify::smt::discover_cvc5;

pub const PINNED_CVC5_VERSION: &str = "1.3.2";

#[derive(Debug, Clone, Copy)]
struct PinnedCvc5Asset {
    triple: &'static str,
    asset: &'static str,
    url: &'static str,
    sha256: &'static str,
}

const PINNED_CVC5_LINUX_X86_64: PinnedCvc5Asset = PinnedCvc5Asset {
    triple: "x86_64-unknown-linux-gnu",
    asset: "cvc5-Linux-x86_64-static",
    url: "https://github.com/cvc5/cvc5/releases/download/cvc5-1.3.2/cvc5-Linux-x86_64-static.zip",
    sha256: "1060daaf507edef9d0a68e399cfc0e9038150bccb9e2d34d081d50a7687544d2",
};

const PINNED_CVC5_MACOS_ARM64: PinnedCvc5Asset = PinnedCvc5Asset {
    triple: "aarch64-apple-darwin",
    asset: "cvc5-macOS-arm64-static",
    url: "https://github.com/cvc5/cvc5/releases/download/cvc5-1.3.2/cvc5-macOS-arm64-static.zip",
    sha256: "172b6ff70662184725aedf64b0189a870cc7562aca1bad9cd0ec92f682edb3af",
};

fn pinned_asset_for_host() -> Result<PinnedCvc5Asset, String> {
    let target = TargetProfile::host()?;
    if target == TargetProfile::LINUX_X64 {
        Ok(PINNED_CVC5_LINUX_X86_64)
    } else if target == TargetProfile::MACOS_ARM64 {
        Ok(PINNED_CVC5_MACOS_ARM64)
    } else {
        Err(format!(
            "unsupported host target `{}` for `trout setup cvc5`",
            target.triple
        ))
    }
}

fn default_trout_bin_dir() -> Result<PathBuf, String> {
    if let Some(trout_home) = env::var_os("TROUT_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(trout_home).join("bin"));
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .ok_or_else(|| "cannot determine home directory (set HOME or pass --dir)".to_string())?;
    Ok(PathBuf::from(home).join(".trout").join("bin"))
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn discover_std_dir() -> Option<(String, PathBuf)> {
    if let Some(p) = env::var_os("TROUT_STD_PATH").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_dir() {
            return Some(("TROUT_STD_PATH".into(), pb));
        }
    }
    if let Ok(exe) = env::current_exe()
        && let Some(bin) = exe.parent()
    {
        for (label, cand) in [
            ("exe_dir/std", bin.join("std")),
            (
                "prefix/share/trout/std",
                bin.parent()
                    .map(|p| p.join("share/trout/std"))
                    .unwrap_or_default(),
            ),
            (
                "prefix/std",
                bin.parent().map(|p| p.join("std")).unwrap_or_default(),
            ),
        ] {
            if !cand.as_os_str().is_empty() && cand.is_dir() {
                return Some((label.into(), cand));
            }
        }
    }
    let cwd_std = PathBuf::from("std");
    if cwd_std.is_dir() {
        return Some(("workspace/std".into(), cwd_std));
    }
    None
}

fn discover_external_runtime_archive() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe()
        && let Some(bin) = exe.parent()
    {
        for cand in [
            bin.join("libtrout_rt.a"),
            bin.parent()
                .map(|p| p.join("lib/libtrout_rt.a"))
                .unwrap_or_default(),
            bin.parent()
                .map(|p| p.join("libtrout_rt.a"))
                .unwrap_or_default(),
        ] {
            if !cand.as_os_str().is_empty() && cand.is_file() {
                return Some(cand);
            }
        }
    }
    for rel in ["target/release/libtrout_rt.a", "target/debug/libtrout_rt.a"] {
        let p = PathBuf::from(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn probe_thin_lto(cc: &std::ffi::OsStr) -> (bool, String) {
    let Ok(scratch) = NativeScratch::create() else {
        return (false, "could not create temporary probe directory".into());
    };
    let c_path = scratch.join("probe.c");
    let obj_path = scratch.join("probe.o");
    let bin_path = scratch.join("probe_bin");
    if fs::write(&c_path, "int main(void) { return 0; }\n").is_err() {
        return (false, "could not write ThinLTO probe source".into());
    }
    let compile = Command::new(cc)
        .args(["-O3", "-flto=thin", "-c"])
        .arg(&c_path)
        .arg("-o")
        .arg(&obj_path)
        .output();
    match compile {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            return (
                false,
                format!("clang -flto=thin compile failed: {}", first_line(&o.stderr)),
            );
        }
        Err(e) => return (false, format!("failed invoking C compiler: {e}")),
    }

    let direct = Command::new(cc)
        .args(["-O3", "-flto=thin"])
        .arg(&obj_path)
        .arg("-o")
        .arg(&bin_path)
        .output();
    if let Ok(o) = direct
        && o.status.success()
    {
        let linker = if cfg!(target_os = "macos") {
            "Apple ld"
        } else {
            "default linker"
        };
        return (true, linker.into());
    }

    let with_lld = Command::new(cc)
        .args(["-O3", "-flto=thin", "-fuse-ld=lld"])
        .arg(&obj_path)
        .arg("-o")
        .arg(&bin_path)
        .output();
    if let Ok(o) = with_lld
        && o.status.success()
    {
        return (true, "lld".into());
    }

    (
        false,
        "ThinLTO linker plugin unavailable (install `lld` on Linux)".into(),
    )
}

pub(crate) fn cmd_doctor(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut require_cvc5 = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--require-cvc5" => require_cvc5 = true,
            other => {
                eprintln!("error: unknown `trout doctor` flag `{other}`");
                return ExitCode::FAILURE;
            }
        }
    }

    let version = env!("CARGO_PKG_VERSION");
    let host_res = TargetProfile::host();
    let host_triple = host_res.as_ref().map(|t| t.triple).unwrap_or("unsupported");
    let host_ok = host_res.is_ok();
    let exe_path = env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "trout".into());

    // 1. Standard library check (embedded always available + disk discovery)
    let disk_std = discover_std_dir();
    let std_ok = true;

    // 2. Native runtime archive check (embedded inside CLI + optional external libtrout_rt.a)
    let embedded_rt_bytes = include_bytes!(env!("TROUT_RUNTIME_ARCHIVE")).len();
    let external_rt = discover_external_runtime_archive();
    let rt_ok = embedded_rt_bytes > 0;

    // 3. C compiler (`TROUT_CC` or `clang`) & ThinLTO probe
    let cc_os = clang_binary();
    let cc_display = cc_os.to_string_lossy().to_string();
    let cc_source = if env::var_os("TROUT_CC").is_some_and(|v| !v.is_empty()) {
        "TROUT_CC"
    } else {
        "PATH"
    };
    let (cc_ok, cc_version) = match Command::new(&cc_os).arg("--version").output() {
        Ok(o) if o.status.success() => (true, first_line(&o.stdout)),
        Ok(o) => (false, first_line(&o.stderr)),
        Err(e) => (false, e.to_string()),
    };
    let (thin_lto_ok, thin_lto_detail) = if cc_ok {
        probe_thin_lto(&cc_os)
    } else {
        (false, "skipped (C compiler not found)".into())
    };

    // 4. Tier 1 cvc5 solver discovery (`TROUT_CVC5`, `~/.trout/bin/cvc5`, `PATH`, Homebrew)
    let cvc5_path = discover_cvc5();
    let (cvc5_ok, cvc5_version, cvc5_source) = if let Some(ref p) = cvc5_path {
        let ver = Command::new(p)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| first_line(&o.stdout))
            .unwrap_or_default();
        let src = if env::var_os("TROUT_CVC5").is_some_and(|v| !v.is_empty()) {
            "TROUT_CVC5"
        } else if p.to_string_lossy().contains(".trout/bin") {
            "~/.trout/bin"
        } else if p.starts_with("/opt/homebrew") || p.starts_with("/usr/local") {
            "homebrew"
        } else {
            "PATH"
        };
        (true, ver, src)
    } else {
        (false, String::new(), "not_found")
    };
    let cvc5_matches_pinned = cvc5_ok && cvc5_version.contains(PINNED_CVC5_VERSION);

    let overall_ok = host_ok && std_ok && rt_ok && cc_ok && (!require_cvc5 || cvc5_ok);

    if json {
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(overall_ok));
        root.insert("version".into(), JsonVal::Str(version.into()));
        root.insert("kernel_version".into(), JsonVal::Str(KERNEL_VERSION.into()));
        root.insert("host_target".into(), JsonVal::Str(host_triple.into()));
        root.insert("executable".into(), JsonVal::Str(exe_path));

        let mut std_obj = BTreeMap::new();
        std_obj.insert("ok".into(), JsonVal::Bool(std_ok));
        std_obj.insert("embedded".into(), JsonVal::Bool(true));
        if let Some((src, p)) = &disk_std {
            std_obj.insert("source".into(), JsonVal::Str(src.clone()));
            std_obj.insert("path".into(), JsonVal::Str(p.display().to_string()));
        } else {
            std_obj.insert("source".into(), JsonVal::Str("embedded".into()));
        }
        root.insert("stdlib".into(), JsonVal::Object(std_obj));

        let mut rt_obj = BTreeMap::new();
        rt_obj.insert("ok".into(), JsonVal::Bool(rt_ok));
        rt_obj.insert(
            "embedded_bytes".into(),
            JsonVal::Int(embedded_rt_bytes as i128),
        );
        if let Some(p) = &external_rt {
            rt_obj.insert(
                "external_path".into(),
                JsonVal::Str(p.display().to_string()),
            );
        }
        root.insert("runtime_archive".into(), JsonVal::Object(rt_obj));

        let mut cc_obj = BTreeMap::new();
        cc_obj.insert("ok".into(), JsonVal::Bool(cc_ok));
        cc_obj.insert("command".into(), JsonVal::Str(cc_display));
        cc_obj.insert("source".into(), JsonVal::Str(cc_source.into()));
        cc_obj.insert("version".into(), JsonVal::Str(cc_version));
        root.insert("c_compiler".into(), JsonVal::Object(cc_obj));

        let mut lto_obj = BTreeMap::new();
        lto_obj.insert("ok".into(), JsonVal::Bool(thin_lto_ok));
        lto_obj.insert("detail".into(), JsonVal::Str(thin_lto_detail));
        root.insert("thin_lto".into(), JsonVal::Object(lto_obj));

        let mut cvc5_obj = BTreeMap::new();
        cvc5_obj.insert("available".into(), JsonVal::Bool(cvc5_ok));
        cvc5_obj.insert("source".into(), JsonVal::Str(cvc5_source.into()));
        if let Some(p) = &cvc5_path {
            cvc5_obj.insert("path".into(), JsonVal::Str(p.display().to_string()));
        }
        cvc5_obj.insert("version".into(), JsonVal::Str(cvc5_version));
        cvc5_obj.insert(
            "pinned_version".into(),
            JsonVal::Str(PINNED_CVC5_VERSION.into()),
        );
        cvc5_obj.insert("matches_pinned".into(), JsonVal::Bool(cvc5_matches_pinned));
        if !cvc5_ok {
            cvc5_obj.insert(
                "hint".into(),
                JsonVal::Str(
                    "Run `trout setup cvc5` to install pinned cvc5 into ~/.trout/bin/".into(),
                ),
            );
        }
        root.insert("cvc5".into(), JsonVal::Object(cvc5_obj));

        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!("trout doctor — Trout {version} ({host_triple})");
        println!("  [ok] executable     : {exe_path}");
        println!("  [ok] proof kernel   : {KERNEL_VERSION}");
        match &disk_std {
            Some((src, p)) => {
                println!("  [ok] std/ library   : {} ({src} + embedded)", p.display())
            }
            None => println!("  [ok] std/ library   : embedded in binary"),
        }
        match &external_rt {
            Some(p) => println!(
                "  [ok] libtrout_rt.a  : {} (embedded: {} bytes)",
                p.display(),
                embedded_rt_bytes
            ),
            None => println!("  [ok] libtrout_rt.a  : embedded ({embedded_rt_bytes} bytes)"),
        }
        println!(
            "  [{}] c compiler     : {cc_display} ({cc_source}) — {cc_version}",
            if cc_ok { "ok" } else { "FAIL" }
        );
        println!(
            "  [{}] ThinLTO link   : {thin_lto_detail}",
            if thin_lto_ok { "ok" } else { "warn" }
        );
        if cvc5_ok {
            let p_str = cvc5_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            println!(
                "  [ok] cvc5 solver    : {p_str} ({cvc5_source}) — {cvc5_version}{}",
                if cvc5_matches_pinned {
                    ""
                } else {
                    " (note: pinned version is 1.3.2)"
                }
            );
        } else {
            println!(
                "  [warn] cvc5 solver  : not found (run `trout setup cvc5` to install pinned cvc5 {PINNED_CVC5_VERSION} into ~/.trout/bin/)"
            );
        }
    }

    if overall_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) fn cmd_setup(args: &[String]) -> ExitCode {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("usage: trout setup cvc5 [--dir DIR] [--archive PATH] [--force] [--json]");
        return ExitCode::FAILURE;
    };
    if sub != "cvc5" {
        eprintln!("error: unknown setup component `{sub}` (supported: `cvc5`)");
        return ExitCode::FAILURE;
    }

    let mut install_dir: Option<PathBuf> = None;
    let mut local_archive: Option<PathBuf> = env::var_os("TROUT_CVC5_ARCHIVE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut force = false;
    let mut json = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                let Some(d) = args.get(i) else {
                    eprintln!("error: `--dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                install_dir = Some(PathBuf::from(d));
            }
            "--archive" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    eprintln!("error: `--archive` requires a local zip archive path");
                    return ExitCode::FAILURE;
                };
                local_archive = Some(PathBuf::from(p));
            }
            "--force" => force = true,
            "--json" => json = true,
            other => {
                eprintln!("error: unknown `trout setup cvc5` flag `{other}`");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let asset = match pinned_asset_for_host() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let bin_dir = match install_dir.map_or_else(default_trout_bin_dir, Ok) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dest = bin_dir.join("cvc5");

    if !force
        && dest.is_file()
        && let Ok(o) = Command::new(&dest).arg("--version").output()
        && o.status.success()
    {
        let ver = first_line(&o.stdout);
        if ver.contains(PINNED_CVC5_VERSION) {
            return emit_setup_result(json, true, asset, &dest, &ver);
        }
    }

    let scratch = match NativeScratch::create() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error creating temporary setup directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let zip_path = scratch.join(format!("{}.zip", asset.asset));

    if let Some(src_archive) = &local_archive {
        if let Err(e) = fs::copy(src_archive, &zip_path) {
            eprintln!(
                "error reading local archive `{}`: {e}",
                src_archive.display()
            );
            return ExitCode::FAILURE;
        }
    } else {
        if !json {
            eprintln!(
                "downloading pinned cvc5 {PINNED_CVC5_VERSION} ({})...",
                asset.triple
            );
        }
        let status = Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--retry",
                "3",
                asset.url,
                "-o",
            ])
            .arg(&zip_path)
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => {
                eprintln!(
                    "error: failed downloading `{}` (curl exit {})",
                    asset.url,
                    s.code().unwrap_or(1)
                );
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("error: failed invoking `curl`: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Strict SHA-256 verification via zero-dependency trout-kernel::Sha256
    let zip_bytes = match fs::read(&zip_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error reading downloaded archive: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut hasher = Sha256::new();
    hasher.update(&zip_bytes);
    let actual_sha = hasher.finalize_hex();
    if actual_sha != asset.sha256 {
        eprintln!(
            "error: SHA-256 mismatch for {}.zip!\n  expected: {}\n  actual:   {}\nrefusing to install unverified solver binary.",
            asset.asset, asset.sha256, actual_sha
        );
        return ExitCode::FAILURE;
    }

    let member = format!("{}/bin/cvc5", asset.asset);
    let extracted = match extract_zip_member(&zip_path, &member) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("error extracting `{member}` from archive: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(e) = fs::create_dir_all(&bin_dir) {
        eprintln!("error creating `{}`: {e}", bin_dir.display());
        return ExitCode::FAILURE;
    }

    let tmp_dest = bin_dir.join(format!(".cvc5.tmp.{}", std::process::id()));
    if let Err(e) = fs::write(&tmp_dest, &extracted) {
        eprintln!("error writing `{}`: {e}", tmp_dest.display());
        return ExitCode::FAILURE;
    }
    if let Err(e) = make_executable(&tmp_dest) {
        let _ = fs::remove_file(&tmp_dest);
        eprintln!(
            "error setting executable mode on `{}`: {e}",
            tmp_dest.display()
        );
        return ExitCode::FAILURE;
    }

    // Verify extracted binary runs cleanly before atomic install
    let ver = match Command::new(&tmp_dest).arg("--version").output() {
        Ok(o) if o.status.success() => first_line(&o.stdout),
        Ok(o) => {
            let _ = fs::remove_file(&tmp_dest);
            eprintln!(
                "error: extracted cvc5 binary failed self-check: {}",
                first_line(&o.stderr)
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_dest);
            eprintln!("error executing extracted cvc5 binary: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(e) = fs::rename(&tmp_dest, &dest) {
        let _ = fs::remove_file(&tmp_dest);
        eprintln!("error installing `{}`: {e}", dest.display());
        return ExitCode::FAILURE;
    }

    emit_setup_result(json, false, asset, &dest, &ver)
}

fn emit_setup_result(
    json: bool,
    already_installed: bool,
    asset: PinnedCvc5Asset,
    dest: &Path,
    version_line: &str,
) -> ExitCode {
    if json {
        let mut o = BTreeMap::new();
        o.insert("ok".into(), JsonVal::Bool(true));
        o.insert("already_installed".into(), JsonVal::Bool(already_installed));
        o.insert("target".into(), JsonVal::Str(asset.triple.into()));
        o.insert(
            "pinned_version".into(),
            JsonVal::Str(PINNED_CVC5_VERSION.into()),
        );
        o.insert("version".into(), JsonVal::Str(version_line.into()));
        o.insert("sha256".into(), JsonVal::Str(asset.sha256.into()));
        o.insert(
            "installed_path".into(),
            JsonVal::Str(dest.display().to_string()),
        );
        println!("{}", JsonVal::Object(o).to_pretty_string());
    } else if already_installed {
        println!(
            "cvc5 {PINNED_CVC5_VERSION} is already installed at {} ({version_line})",
            dest.display()
        );
    } else {
        println!(
            "installed SHA-256-verified cvc5 {PINNED_CVC5_VERSION} to {} ({version_line})",
            dest.display()
        );
        println!("trout automatically detects ~/.trout/bin/cvc5 (no PATH change required).");
    }
    ExitCode::SUCCESS
}

fn extract_zip_member(zip_path: &Path, member: &str) -> Result<Vec<u8>, String> {
    if let Ok(out) = Command::new("unzip")
        .arg("-p")
        .arg(zip_path)
        .arg(member)
        .output()
        && out.status.success()
        && !out.stdout.is_empty()
    {
        return Ok(out.stdout);
    }

    // Fallback via Python stdlib `zipfile` if `unzip` is not installed
    let py = Command::new("python3")
        .args([
            "-c",
            "import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))",
        ])
        .arg(zip_path)
        .arg(member)
        .output()
        .map_err(|e| format!("neither `unzip` nor `python3` available to extract zip: {e}"))?;
    if py.status.success() && !py.stdout.is_empty() {
        Ok(py.stdout)
    } else {
        Err(format!(
            "zip extraction failed: {}",
            String::from_utf8_lossy(&py.stderr).trim()
        ))
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}
