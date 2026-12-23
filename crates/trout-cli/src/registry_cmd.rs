//! `trout registry`: operator key and root tooling (`keygen`, `root new | sign | check`).
//!
//! Private keys are read only from key files, never from arguments, and are never printed.

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use trout_registry::RegistryError;
use trout_registry::admin;
use trout_registry::encoding::{b64_encode, format_time};
use trout_registry::model::{KeySet, RootDoc};
use trout_registry::sig::{SigFile, count_valid, key_id};

const USAGE: &str = "usage:\n\
    \x20 trout registry keygen --out FILE\n\
    \x20 trout registry root new --policy FILE [--sigstore-trusted-root FILE --rekor-origin TEXT] --out N.root.json\n\
    \x20 trout registry root sign --root N.root.json --key FILE\n\
    \x20 trout registry root check --root N.root.json [--prev M.root.json]";

/// An error line ready to print.
struct Failure(String);

impl From<RegistryError> for Failure {
    fn from(e: RegistryError) -> Self {
        Self(e.to_string())
    }
}

fn fail<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure(format!("error: {}", message.into())))
}

pub fn cmd_registry(args: &[String]) -> ExitCode {
    let sub = |i: usize| args.get(i).map(String::as_str);
    let result = match (sub(0), sub(1)) {
        (Some("keygen"), _) => keygen(&args[1..]),
        (Some("root"), Some("new")) => root_new(&args[2..]),
        (Some("root"), Some("sign")) => root_sign(&args[2..]),
        (Some("root"), Some("check")) => root_check(&args[2..]),
        (Some("root"), Some(other)) => fail(format!(
            "unknown subcommand `trout registry root {other}`\n{USAGE}"
        )),
        (Some(other), _) if other != "root" => fail(format!(
            "unknown subcommand `trout registry {other}`\n{USAGE}"
        )),
        _ => fail(format!("missing subcommand\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure(line)) => {
            eprintln!("{line}");
            ExitCode::FAILURE
        }
    }
}

/// Parses `--flag VALUE` pairs. Every flag takes a value and may appear once.
fn flags<'a>(
    args: &'a [String],
    command: &str,
    allowed: &[&str],
) -> Result<Vec<(&'a str, &'a str)>, Failure> {
    let mut out: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        if !allowed.contains(&flag) {
            return fail(format!(
                "unexpected argument `{flag}` for `trout registry {command}`\n{USAGE}"
            ));
        }
        let Some(value) = args.get(i + 1) else {
            return fail(format!("`{flag}` requires a value"));
        };
        if out.iter().any(|(f, _)| *f == flag) {
            return fail(format!("`{flag}` given more than once"));
        }
        out.push((flag, value));
        i += 2;
    }
    Ok(out)
}

fn get<'a>(flags: &[(&str, &'a str)], flag: &str) -> Option<&'a str> {
    flags.iter().find(|(f, _)| *f == flag).map(|(_, v)| *v)
}

fn require<'a>(flags: &[(&str, &'a str)], flag: &str, command: &str) -> Result<&'a str, Failure> {
    match get(flags, flag) {
        Some(v) => Ok(v),
        None => fail(format!("`trout registry {command}` requires `{flag}`")),
    }
}

fn read(path: &str) -> Result<Vec<u8>, Failure> {
    fs::read(path).or_else(|e| fail(format!("cannot read `{path}`: {e}")))
}

fn write(path: &str, bytes: &[u8]) -> Result<(), Failure> {
    fs::write(path, bytes).or_else(|e| fail(format!("cannot write `{path}`: {e}")))
}

/// Writes a new file, refusing to replace an existing one.
fn write_new(path: &str, bytes: &[u8]) -> Result<(), Failure> {
    use std::io::Write as _;
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return fail(format!("`{path}` already exists; refusing to overwrite it"));
        }
        Err(e) => return fail(format!("cannot create `{path}`: {e}")),
    };
    file.write_all(bytes)
        .or_else(|e| fail(format!("cannot write `{path}`: {e}")))
}

/// Drops signatures by this root's keys that do not verify over `bytes` (left from an
/// earlier draft of the root) and returns the remaining `.sig` file.
fn drop_stale(bytes: &[u8], sig: &[u8], root: &RootDoc) -> Result<Vec<u8>, Failure> {
    let mut sigs = SigFile::parse(sig)?;
    sigs.signatures.retain(|entry| {
        let Some(key) = root
            .root_keys
            .keys
            .iter()
            .find(|k| key_id(k) == entry.keyid)
        else {
            return true;
        };
        let one = SigFile {
            signatures: vec![entry.clone()],
        };
        let keys = KeySet {
            threshold: 1,
            keys: vec![*key],
        };
        let valid = count_valid(bytes, &one, &keys) == 1;
        if !valid {
            println!("dropped stale signature by key id {}", entry.keyid);
        }
        valid
    });
    Ok(sigs.to_bytes())
}

fn keygen(args: &[String]) -> Result<(), Failure> {
    let f = flags(args, "keygen", &["--out"])?;
    let out = require(&f, "--out", "keygen")?;
    let public = admin::generate_key_file(Path::new(out))?;
    println!("public key: {}", b64_encode(&public));
    println!("key id: {}", key_id(&public));
    Ok(())
}

fn root_new(args: &[String]) -> Result<(), Failure> {
    let cmd = "root new";
    let f = flags(
        args,
        cmd,
        &[
            "--policy",
            "--sigstore-trusted-root",
            "--rekor-origin",
            "--out",
        ],
    )?;
    let policy = read(require(&f, "--policy", cmd)?)?;
    let out = require(&f, "--out", cmd)?;
    let trust = match (
        get(&f, "--sigstore-trusted-root"),
        get(&f, "--rekor-origin"),
    ) {
        (Some(path), Some(origin)) => Some(admin::root_from_sigstore_trusted_root(
            &read(path)?,
            origin,
        )?),
        (None, None) => None,
        _ => {
            return fail("`--sigstore-trusted-root` and `--rekor-origin` must be given together");
        }
    };
    let root = admin::root_from_policy_with_sigstore(&policy, trust)?;
    write_new(out, &root.to_bytes())?;
    println!(
        "wrote root {} for registry `{}` to {out} (root keys: {} of {}, expires {})",
        root.version,
        root.registry_id,
        root.root_keys.threshold,
        root.root_keys.keys.len(),
        format_time(root.expires)
    );
    Ok(())
}

fn root_sign(args: &[String]) -> Result<(), Failure> {
    let cmd = "root sign";
    let f = flags(args, cmd, &["--root", "--key"])?;
    let root_path = require(&f, "--root", cmd)?;
    let key_path = require(&f, "--key", cmd)?;
    let bytes = read(root_path)?;
    let root = RootDoc::parse(&bytes)?;
    let key = admin::load_signing_key(Path::new(key_path))?;
    let sig_path = format!("{root_path}.sig");
    let existing = match fs::read(&sig_path) {
        Ok(b) => Some(drop_stale(&bytes, &b, &root)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return fail(format!("cannot read `{sig_path}`: {e}")),
    };
    let sig = admin::add_signature(&bytes, existing.as_deref(), &key)?;
    write(&sig_path, &sig)?;
    let public = key.verifying_key().to_bytes();
    let signed = count_valid(&bytes, &SigFile::parse(&sig)?, &root.root_keys);
    println!(
        "signed {root_path} with key id {} -> {sig_path} ({signed} of this root's keys signed, threshold {})",
        key_id(&public),
        root.root_keys.threshold
    );
    if !root.root_keys.keys.contains(&public) {
        println!(
            "note: this key is not one of root {}'s keys; it counts only as a previous root's key",
            root.version
        );
    }
    Ok(())
}

fn root_check(args: &[String]) -> Result<(), Failure> {
    let cmd = "root check";
    let f = flags(args, cmd, &["--root", "--prev"])?;
    let root_path = require(&f, "--root", cmd)?;
    let signed = |path: &str| -> Result<(Vec<u8>, Vec<u8>), Failure> {
        Ok((read(path)?, read(&format!("{path}.sig"))?))
    };
    let next = signed(root_path)?;
    let prev = get(&f, "--prev").map(signed).transpose()?;
    let root = admin::check_root(
        prev.as_ref().map(|(b, s)| (b.as_slice(), s.as_slice())),
        (&next.0, &next.1),
    )?;
    let how = match &prev {
        Some((b, _)) => format!("successor of root {}", RootDoc::parse(b)?.version),
        None => "anchor".to_string(),
    };
    println!(
        "ok: root {} for registry `{}` ({how}), expires {}",
        root.version,
        root.registry_id,
        format_time(root.expires)
    );
    Ok(())
}
