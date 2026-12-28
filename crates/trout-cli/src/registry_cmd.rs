//! `trout registry`: operator key and root tooling (`keygen`, `root new | sign | check`),
//! release admission (`verify-release`, `register-check`, `admit`) and feed writing
//! (`init`, `apply`, `refresh`, `generation`).
//!
//! Private keys are read only from key files (`root sign`, `init`) or, for `apply` and
//! `refresh`, from the `TROUT_INDEX_KEY` environment variable; never from arguments, and
//! they are never printed.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use trout_core::{JsonVal, sha256_hex};
use trout_registry::RegistryError;
use trout_registry::admin;
use trout_registry::archive::{ArchiveLimits, extract_tar};
use trout_registry::encoding::{Clock, SystemClock, b64_encode, format_time};
use trout_registry::error::ErrorKind;
use trout_registry::feed;
use trout_registry::intake::{
    AdmitOutcome, Candidate, DEFAULT_WORKFLOW, Registration, YankFile, admit_signed,
    check_release_manifest, expired_claims, listed_names, load_feed_root, load_index,
    load_registration, register_check,
};
use trout_registry::model::{KeySet, ReleaseRecord, RootDoc};
use trout_registry::name::PackageName;
use trout_registry::publish::{compare_record, stage};
use trout_registry::root::check_fresh;
use trout_registry::sig::{SigFile, count_valid, key_id};
use trout_registry::sigstore::{SigstoreEvidence, verify_bundle};

use crate::publish_cmd::{DependencyOrigin, GateReport, Gates, TempDir, run_gates};

const USAGE: &str = "usage:\n\
    \x20 trout registry keygen --out FILE\n\
    \x20 trout registry root new --policy FILE [--sigstore-trusted-root FILE --rekor-origin TEXT] --out N.root.json\n\
    \x20 trout registry root sign --root N.root.json --key FILE\n\
    \x20 trout registry root check --root N.root.json [--prev M.root.json]\n\
    \x20 trout registry verify-release --record R --bundle B --root ROOT\n\
    \x20 trout registry verify-archive --archive A --bundle B --root ROOT [--identity ID]\n\
    \x20 trout registry register-check --feed DIR --registrations DIR --name N --repository OWNER/REPO [--workflow W]\n\
    \x20 trout registry admit --feed DIR --registrations DIR --record R --bundle B --archive A --tag T --gates static|test [--out DIR]\n\
    \x20 trout registry init --feed DIR --key FILE   (writes a new feed's first registry.json)\n\
    \x20 trout registry apply --feed DIR --registrations DIR --changes FILE --expected-generation N\n\
    \x20 trout registry refresh --feed DIR --expected-generation N [--expected-feed-digest D]\n\
    \x20 trout registry generation --feed DIR   (prints the generation, then `feed-digest D`)\n\
    \x20 trout registry expired-claims --feed DIR --registrations DIR   (prints a JSON list of names)\n\
    \x20 trout registry yanks --file PATH   (validates a .trout/yanks.toml, prints canonical JSON)\n\
    (apply and refresh sign with the index key in the TROUT_INDEX_KEY environment variable)";

/// The environment variable holding the index key for `apply` and `refresh`.
const INDEX_KEY_VAR: &str = "TROUT_INDEX_KEY";

/// An error line ready to print, and the exit status (1 unless stated).
struct Failure(String, u8);

/// Exit status of `trout registry admit` when it could not decide (verdict `status` is
/// `error`): the stale root, unreadable inputs or feed, or a build that cannot produce the
/// pinned toolchain values are not the release's fault, so the caller retries later
/// instead of rejecting it.
const EXIT_UNDECIDED: u8 = 3;

impl From<RegistryError> for Failure {
    fn from(e: RegistryError) -> Self {
        // Registry errors quote document and bundle text.
        Self(shown(&e.to_string()), 1)
    }
}

// Whether a character must not reach a terminal raw: the same set yank reasons may not contain.
use trout_registry::intake::is_display_unsafe as unsafe_char;

/// `text` (from a feed document, a release record or bundle, or an error quoting them)
/// made safe to print: every character [`unsafe_char`] names becomes a visible `\u{..}`
/// escape (lowercase hex), so it cannot move the cursor, clear the screen, start a new
/// line or reorder what the operator reads. The output contains no such character, so
/// applying it twice changes nothing.
pub(crate) fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if unsafe_char(c) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// JSON text with every [`unsafe_char`] that JSON writers pass through raw (DEL, C1 and
/// the Unicode separators and bidi controls; the kernel writer already escapes C0) written
/// as a JSON `\uXXXX` escape (a surrogate pair above U+FFFF). These characters can only occur inside string values, so the
/// parsed values stay exactly the same while the text is safe on a terminal or in a log.
/// The canonical serializer for signed documents is untouched.
pub(crate) fn json_terminal_safe(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if unsafe_char(c) && c as u32 >= 0x20 {
            // Characters above U+FFFF are written as a UTF-16 surrogate pair, as JSON requires.
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A failure whose message is escaped with [`shown`], so text quoted from untrusted input
/// can never start a new line (a log line, or a CI workflow command such as `::error::`).
fn fail<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure(format!("error: {}", shown(&message.into())), 1))
}

/// [`fail`], followed by the usage text on its own lines.
fn fail_usage<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure(
        format!("error: {}\n{USAGE}", shown(&message.into())),
        1,
    ))
}

pub fn cmd_registry(args: &[String]) -> ExitCode {
    let sub = |i: usize| args.get(i).map(String::as_str);
    let result = match (sub(0), sub(1)) {
        (Some("keygen"), _) => keygen(&args[1..]),
        (Some("root"), Some("new")) => root_new(&args[2..]),
        (Some("root"), Some("sign")) => root_sign(&args[2..]),
        (Some("root"), Some("check")) => root_check(&args[2..]),
        (Some("verify-release"), _) => verify_release(&args[1..]),
        (Some("verify-archive"), _) => verify_archive(&args[1..]),
        (Some("register-check"), _) => register_check_cmd(&args[1..]),
        (Some("admit"), _) => admit(&args[1..]),
        (Some("init"), _) => init_cmd(&args[1..]),
        (Some("apply"), _) => apply_cmd(&args[1..]),
        (Some("refresh"), _) => refresh_cmd(&args[1..]),
        (Some("generation"), _) => generation_cmd(&args[1..]),
        (Some("expired-claims"), _) => expired_claims_cmd(&args[1..]),
        (Some("yanks"), _) => yanks_cmd(&args[1..]),
        (Some("root"), Some(other)) => {
            fail_usage(format!("unknown subcommand `trout registry root {other}`"))
        }
        (Some(other), _) if other != "root" => {
            fail_usage(format!("unknown subcommand `trout registry {other}`"))
        }
        _ => fail_usage("missing subcommand"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // Every `Failure` is built escaped (`fail`, `fail_usage`, `From<RegistryError>`).
        Err(Failure(line, code)) => {
            eprintln!("{line}");
            ExitCode::from(code)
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
            return fail_usage(format!(
                "unexpected argument `{flag}` for `trout registry {command}`"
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
        shown(&root.registry_id),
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
        shown(&root.registry_id),
        format_time(root.expires)
    );
    Ok(())
}

/// The record bytes must be exactly what `trout publish` writes for the parsed record: a
/// record with fields the format does not define is refused, never passed on.
fn parse_canonical_record(bytes: &[u8]) -> Result<ReleaseRecord, RegistryError> {
    let record = ReleaseRecord::parse(bytes)?;
    if record.to_bytes() != bytes {
        return Err(RegistryError::new(
            ErrorKind::Schema,
            "the release record carries fields the release format does not define; \
             publish it with `trout publish`",
        ));
    }
    Ok(record)
}

/// Verifies a release record's Sigstore bundle against a root's trust material. This is
/// the publisher's own pre-check: authorization is not checked (admission does that).
fn verify_release(args: &[String]) -> Result<(), Failure> {
    let cmd = "verify-release";
    let f = flags(args, cmd, &["--record", "--bundle", "--root"])?;
    let record_bytes = read(require(&f, "--record", cmd)?)?;
    let bundle = read(require(&f, "--bundle", cmd)?)?;
    let root = RootDoc::parse(&read(require(&f, "--root", cmd)?)?)?;
    let record = parse_canonical_record(&record_bytes)?;
    if record.registry_id != root.registry_id {
        return Err(RegistryError::new(
            ErrorKind::Substitution,
            format!(
                "release record is for registry `{}`, the root is for `{}`",
                record.registry_id, root.registry_id
            ),
        )
        .into());
    }
    let ev = verify_bundle(&bundle, &record_bytes, &root.sigstore)?;
    println!(
        "ok: {} {} signature verifies (authorization is checked at admission)",
        shown(&record.name),
        shown(&record.version)
    );
    println!("  signer   {}", shown(&ev.identity));
    println!("  issuer   {}", shown(&ev.issuer));
    println!(
        "  logged   {} (log index {}, {})",
        format_time(ev.signed_at),
        ev.log_index,
        shown(&ev.log_origin)
    );
    Ok(())
}

/// Verifies a Sigstore bundle over a prebuilt FFI archive (for example the
/// `libtrout_ui_native.a.sigstore` written by `native/build.sh`). The signature only
/// authenticates the bytes: it grants no capability, FFI trust or proof verdict, and the
/// manifest's `sha256` pin is still checked before every link.
fn verify_archive(args: &[String]) -> Result<(), Failure> {
    let cmd = "verify-archive";
    let f = flags(
        args,
        cmd,
        &["--archive", "--bundle", "--root", "--identity"],
    )?;
    let archive = read(require(&f, "--archive", cmd)?)?;
    let bundle = read(require(&f, "--bundle", cmd)?)?;
    let root = RootDoc::parse(&read(require(&f, "--root", cmd)?)?)?;
    let ev = verify_bundle(&bundle, &archive, &root.sigstore)?;
    if let Some(want) = get(&f, "--identity")
        && want != ev.identity
    {
        return Err(RegistryError::new(
            ErrorKind::Certificate,
            format!(
                "archive is signed by `{}`, expected `{}`",
                shown(&ev.identity),
                shown(want)
            ),
        )
        .into());
    }
    println!(
        "ok: archive sha256 {} signature verifies",
        sha256_hex(&archive)
    );
    println!("  signer   {}", shown(&ev.identity));
    println!("  issuer   {}", shown(&ev.issuer));
    println!(
        "  logged   {} (log index {}, {})",
        format_time(ev.signed_at),
        ev.log_index,
        shown(&ev.log_origin)
    );
    println!("  (authenticates bytes only; grants nothing)");
    Ok(())
}

/// Checks a name claim against the feed and the pending claims, and prints the claim file
/// to commit as `registrations/<name>.json`.
fn register_check_cmd(args: &[String]) -> Result<(), Failure> {
    let cmd = "register-check";
    let f = flags(
        args,
        cmd,
        &[
            "--feed",
            "--registrations",
            "--name",
            "--repository",
            "--workflow",
        ],
    )?;
    let feed = Path::new(require(&f, "--feed", cmd)?);
    let registrations = Path::new(require(&f, "--registrations", cmd)?);
    let now = SystemClock.now();
    let req = Registration {
        name: require(&f, "--name", cmd)?.to_string(),
        repository: require(&f, "--repository", cmd)?.to_string(),
        workflow: get(&f, "--workflow")
            .unwrap_or(DEFAULT_WORKFLOW)
            .to_string(),
        registered_at: now,
    };
    let root = load_feed_root(feed)?;
    check_fresh(&root, now)?;
    register_check(feed, registrations, &root, &req, now)?;
    print!("{}", String::from_utf8_lossy(&req.to_bytes()));
    Ok(())
}

/// The admission result printed as JSON.
struct Verdict {
    gates: Gates,
    status: &'static str,
    name: Option<String>,
    version: Option<String>,
    /// `None` when the record file could not be read.
    record_sha256: Option<String>,
    signer: Option<SigstoreEvidence>,
    gate_results: Option<GateReport>,
    errors: Vec<String>,
}

impl Verdict {
    /// Records a rejection. Messages quote record, bundle and gate text, so they are
    /// escaped here, where they enter: no later use can turn them into new lines.
    fn reject(&mut self, message: impl Into<String>) {
        self.status = "rejected";
        self.errors.push(shown(&message.into()));
    }

    /// Records that admission could not decide (`status: error`, exit 3); escaped like
    /// [`Verdict::reject`].
    fn undecided(&mut self, message: impl Into<String>) {
        self.status = "error";
        self.errors.push(shown(&message.into()));
    }

    /// Records why admission stopped.
    fn stop(&mut self, stop: Stop) {
        match stop {
            Stop::Reject(e) => self.reject(e),
            Stop::Undecided(e) => self.undecided(e),
        }
    }

    /// The verdict as JSON. Values are exact (errors were escaped when recorded); the text
    /// goes through [`json_terminal_safe`], because the verdict is read on terminals and in
    /// CI logs and the kernel writer escapes only C0 controls.
    fn to_json(&self) -> String {
        let text = |v: &Option<String>| v.clone().map_or(JsonVal::Null, JsonVal::Str);
        let mut o = BTreeMap::new();
        o.insert(
            "ok".into(),
            JsonVal::Bool(matches!(self.status, "admitted" | "already_listed")),
        );
        o.insert("status".into(), JsonVal::Str(self.status.into()));
        o.insert(
            "gates".into(),
            JsonVal::Str(
                if self.gates == Gates::Test {
                    "test"
                } else {
                    "static"
                }
                .into(),
            ),
        );
        o.insert("name".into(), text(&self.name));
        o.insert("version".into(), text(&self.version));
        o.insert("record_sha256".into(), text(&self.record_sha256));
        o.insert(
            "signer".into(),
            self.signer.as_ref().map_or(JsonVal::Null, |ev| {
                let mut s = BTreeMap::new();
                s.insert("identity".into(), JsonVal::Str(ev.identity.clone()));
                s.insert("issuer".into(), JsonVal::Str(ev.issuer.clone()));
                s.insert("signed_at".into(), JsonVal::Str(format_time(ev.signed_at)));
                s.insert("log_index".into(), JsonVal::Int(i128::from(ev.log_index)));
                s.insert("log_origin".into(), JsonVal::Str(ev.log_origin.clone()));
                JsonVal::Object(s)
            }),
        );
        o.insert(
            "gate_results".into(),
            self.gate_results.as_ref().map_or(JsonVal::Null, |g| {
                let gate = |v: Option<bool>| v.map_or(JsonVal::Null, JsonVal::Bool);
                let mut r = BTreeMap::new();
                r.insert("fmt".into(), gate(g.fmt));
                r.insert("check".into(), gate(g.check));
                r.insert("verify".into(), gate(g.verify));
                r.insert("test".into(), gate(g.test));
                JsonVal::Object(r)
            }),
        );
        o.insert(
            "errors".into(),
            JsonVal::Array(self.errors.iter().cloned().map(JsonVal::Str).collect()),
        );
        format!(
            "{}\n",
            json_terminal_safe(&JsonVal::Object(o).to_pretty_string())
        )
    }
}

/// Why admission stopped before admitting.
enum Stop {
    /// The release failed a check (`status: rejected`, exit 1).
    Reject(String),
    /// Admission could not decide for reasons that are not the release's fault
    /// (`status: error`, exit 3).
    Undecided(String),
}

impl Stop {
    /// A registry error about the release is a rejection; a file access or local state
    /// failure is not the release's fault.
    fn from_release(e: RegistryError) -> Self {
        match e.kind {
            ErrorKind::Transport | ErrorKind::State => Self::Undecided(e.to_string()),
            _ => Self::Reject(e.to_string()),
        }
    }

    /// A failure reading the index's own feed or registrations: only an invalid package
    /// name (taken from the release record) is the release's fault.
    fn from_index(e: RegistryError) -> Self {
        match e.kind {
            ErrorKind::Name => Self::Reject(e.to_string()),
            _ => Self::Undecided(e.to_string()),
        }
    }
}

/// Runs the signature and authorization checks, then the requested gates on a fresh
/// extraction of the archive. Nothing is extracted or run unless the checks pass.
fn admit_checks(
    feed: &Path,
    registrations: &Path,
    c: &Candidate,
    verdict: &mut Verdict,
) -> Result<(), Stop> {
    let parsed = ReleaseRecord::parse(&c.record).ok();
    if let Some(r) = &parsed {
        verdict.name = Some(r.name.clone());
        verdict.version = Some(r.version.clone());
    }
    let root = load_feed_root(feed).map_err(|e| Stop::Undecided(e.to_string()))?;
    // A stale root is the index's problem: refresh the feed, then retry.
    let now = SystemClock.now();
    check_fresh(&root, now).map_err(|e| Stop::Undecided(e.to_string()))?;
    let (index, registration) = match &parsed {
        Some(r) => (
            load_index(feed, &root, &r.name).map_err(Stop::from_index)?,
            load_registration(registrations, &r.name).map_err(Stop::from_index)?,
        ),
        None => (None, None),
    };
    // `admit_signed` checks root freshness and claim expiry against this clock.
    let outcome = admit_signed(&root, index.as_ref(), registration.as_ref(), c, now)
        .map_err(Stop::from_release)?;
    let (record, evidence) = match outcome {
        AdmitOutcome::AlreadyListed { .. } => {
            verdict.status = "already_listed";
            return Ok(());
        }
        AdmitOutcome::New { record, evidence } => (record, evidence),
    };
    verdict.signer = Some(evidence);

    // This build must be able to produce the pinned toolchain and verifier values before
    // the gates can judge the release against them.
    check_gate_environment(verdict.gates).map_err(Stop::Undecided)?;
    let tmp = TempDir::new().map_err(Stop::Undecided)?;
    let extracted = tmp.0.join("pkg");
    fs::create_dir(&extracted)
        .map_err(|e| Stop::Undecided(format!("cannot create `{}`: {e}", extracted.display())))?;
    let archive_root = format!("{}-{}", record.name, record.version);
    extract_tar(
        &c.archive,
        &archive_root,
        &ArchiveLimits::DEFAULT,
        &extracted,
    )
    .map_err(Stop::from_release)?;
    // The record's name, version and dependency edges must be the archive manifest's, as
    // a consumer checks them; the gates resolve the manifest's edges.
    check_release_manifest(&extracted, &record).map_err(Stop::from_release)?;
    // Re-stage the pristine extraction before any gate writes into it: the staged
    // archive and dependencies are what `trout publish` would produce from these files.
    let staged = match verdict.gates {
        Gates::Static => Some(stage(&extracted).map_err(Stop::from_release)?),
        _ => None,
    };
    // Registry dependencies resolve from the index's own feed, never the network. The
    // gate commands run in the extraction, so they get the feed's absolute path.
    let feed_dir = fs::canonicalize(feed)
        .map_err(|e| Stop::Undecided(format!("cannot open `{}`: {e}", feed.display())))?;
    let origin = DependencyOrigin::Feed(feed_dir);
    let report = run_gates(&extracted, verdict.gates, &origin);
    let passed = report.passed(verdict.gates);
    let gate_errors = report.errors();
    let summary = report.summary.clone();
    let undecided = report.undecided.clone();
    verdict.gate_results = Some(report);
    if let Some(why) = undecided {
        return Err(Stop::Undecided(why));
    }
    if !passed {
        if gate_errors.is_empty() {
            return Err(Stop::Reject("gates did not pass".into()));
        }
        verdict.status = "rejected";
        verdict.errors.extend(gate_errors.iter().map(|e| shown(e)));
        return Ok(());
    }
    // Static admission is only as good as the comparison: without both derived values it
    // fails rather than reporting "admitted".
    match (verdict.gates, staged, summary) {
        (Gates::Static, Some(staged), Some(summary)) => {
            compare_record(&record, &staged, &summary).map_err(Stop::from_release)?;
        }
        (Gates::Static, _, _) => {
            return Err(Stop::Reject(
                "the static gates passed without the staged archive and derived summary to \
                 compare with the record"
                    .to_string(),
            ));
        }
        _ => {}
    }
    verdict.status = "admitted";
    Ok(())
}

/// Checks what the gates need from this machine rather than from the release: the trout
/// binary itself and, for the static gates, the pinned toolchain (a known build commit).
fn check_gate_environment(gates: Gates) -> Result<(), String> {
    std::env::current_exe().map_err(|e| format!("cannot locate the trout binary: {e}"))?;
    if gates == Gates::Static {
        crate::publish_cmd::check_pin_available()?;
    }
    Ok(())
}

/// Admission of one release: structural checks, Sigstore, authorization, then either the
/// static gates with the full comparison of every record field against values derived
/// here (`--gates static`, runs no package code), or `trout test` (`--gates test`).
///
/// Exits 0 for `admitted` and `already_listed`, 1 for `rejected` (and for usage errors),
/// and [`EXIT_UNDECIDED`] (3) for `error`: admission could not decide.
fn admit(args: &[String]) -> Result<(), Failure> {
    let cmd = "admit";
    let f = flags(
        args,
        cmd,
        &[
            "--feed",
            "--registrations",
            "--record",
            "--bundle",
            "--archive",
            "--tag",
            "--gates",
            "--out",
        ],
    )?;
    let feed = Path::new(require(&f, "--feed", cmd)?);
    let registrations = Path::new(require(&f, "--registrations", cmd)?);
    let gates = match require(&f, "--gates", cmd)? {
        "static" => Gates::Static,
        "test" => Gates::Test,
        other => {
            return fail(format!(
                "`--gates` must be `static` or `test`, not `{other}`"
            ));
        }
    };
    let paths = [
        require(&f, "--record", cmd)?,
        require(&f, "--bundle", cmd)?,
        require(&f, "--archive", cmd)?,
    ];
    let tag = require(&f, "--tag", cmd)?.to_string();
    let out = get(&f, "--out").map(Path::new);
    let mut verdict = Verdict {
        gates,
        status: "rejected",
        name: None,
        version: None,
        record_sha256: None,
        signer: None,
        gate_results: None,
        errors: Vec::new(),
    };
    // Unreadable inputs are an IO failure on this machine, not a rejection.
    let mut inputs = Vec::with_capacity(paths.len());
    for path in paths {
        match fs::read(path) {
            Ok(bytes) => inputs.push(bytes),
            Err(e) => {
                verdict.undecided(format!("cannot read `{path}`: {e}"));
                break;
            }
        }
    }
    if let Some(record) = inputs.first() {
        verdict.record_sha256 = Some(sha256_hex(record));
    }
    if let Ok([record, bundle, archive]) = <[Vec<u8>; 3]>::try_from(inputs) {
        let candidate = Candidate {
            record,
            bundle,
            archive,
            tag,
        };
        if let Err(stop) = admit_checks(feed, registrations, &candidate, &mut verdict) {
            verdict.stop(stop);
        }
    }
    let json = verdict.to_json();
    print!("{json}");
    if let Some(dir) = out {
        let log = verdict.gate_results.as_ref().map_or("", |g| g.log.as_str());
        let written = fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create `{}`: {e}", dir.display()))
            .and_then(|()| {
                for (name, bytes) in [
                    ("verdict.json", json.as_bytes()),
                    ("gates.log", log.as_bytes()),
                ] {
                    let path = dir.join(name);
                    fs::write(&path, bytes)
                        .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
                }
                Ok(())
            });
        if let Err(e) = written {
            return Err(Failure(
                format!("error: admission could not decide: {}", shown(&e)),
                EXIT_UNDECIDED,
            ));
        }
    }
    let what = match (&verdict.name, &verdict.version) {
        (Some(n), Some(v)) => format!("`{}` {}", shown(n), shown(v)),
        _ => "the release".to_string(),
    };
    match verdict.status {
        "rejected" => fail(format!(
            "admission rejected {what}: {}",
            verdict.errors.join("; ")
        )),
        "error" => Err(Failure(
            format!(
                "error: admission could not decide on {what} (not the release's fault; retry \
                 later): {}",
                shown(&verdict.errors.join("; "))
            ),
            EXIT_UNDECIDED,
        )),
        _ => Ok(()),
    }
}

fn expected_generation(f: &[(&str, &str)], command: &str) -> Result<u64, Failure> {
    let text = require(f, "--expected-generation", command)?;
    match text.parse::<u64>() {
        Ok(n) if text.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => fail(format!(
            "`--expected-generation` must be a non-negative integer, not `{text}`"
        )),
    }
}

/// Removes `<registrations>/<name>.json` once the name is listed: only a regular file
/// (never a symlink) whose resolved directory is the registrations directory.
fn remove_claim(registrations: &Path, name: &str) -> Result<bool, String> {
    let name = PackageName::parse(name).map_err(|e| e.to_string())?;
    let path = registrations.join(format!("{name}.json"));
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot inspect `{}`: {e}", path.display())),
    };
    if !meta.file_type().is_file() {
        return Err(format!(
            "`{}` is not a regular file; left in place",
            path.display()
        ));
    }
    let dir = fs::canonicalize(registrations)
        .map_err(|e| format!("cannot resolve `{}`: {e}", registrations.display()))?;
    let resolved =
        fs::canonicalize(&path).map_err(|e| format!("cannot resolve `{}`: {e}", path.display()))?;
    if resolved.parent() != Some(dir.as_path()) {
        return Err(format!(
            "`{}` is outside `{}`; left in place",
            path.display(),
            registrations.display()
        ));
    }
    fs::remove_file(&resolved).map_err(|e| format!("cannot remove `{}`: {e}", path.display()))?;
    Ok(true)
}

/// Writes a new feed's first `registry.json` (generation 1, no packages) with the index
/// key in `--key`, then prints what `generation` prints for the result.
fn init_cmd(args: &[String]) -> Result<(), Failure> {
    let cmd = "init";
    let f = flags(args, cmd, &["--feed", "--key"])?;
    let feed_dir = Path::new(require(&f, "--feed", cmd)?);
    let key = admin::load_signing_key(Path::new(require(&f, "--key", cmd)?))?;
    println!("{}", feed::init(feed_dir, &key, SystemClock.now())?);
    println!("feed-digest {}", feed::feed_digest(feed_dir)?);
    Ok(())
}

/// Applies a changes file to the feed (see `trout_registry::feed::load_changes` for the
/// format), then removes the pending claims of names this apply listed for the first time.
fn apply_cmd(args: &[String]) -> Result<(), Failure> {
    let cmd = "apply";
    let f = flags(
        args,
        cmd,
        &[
            "--feed",
            "--registrations",
            "--changes",
            "--expected-generation",
        ],
    )?;
    let feed_dir = Path::new(require(&f, "--feed", cmd)?);
    let registrations = Path::new(require(&f, "--registrations", cmd)?);
    let changes_path = Path::new(require(&f, "--changes", cmd)?);
    let expected = expected_generation(&f, cmd)?;
    let key = admin::signing_key_from_env(INDEX_KEY_VAR)?;
    let changes = feed::load_changes(changes_path, registrations)?;
    let before = listed_names(feed_dir)?;
    let report = feed::apply(feed_dir, &changes, &key, expected, SystemClock.now())?;
    for (name, version) in &report.listed {
        println!("listed {} {}", shown(name), shown(version));
    }
    for (name, version) in &report.yanks {
        println!("updated yank of {} {}", shown(name), shown(version));
    }
    for (name, version) in &report.noops {
        println!("unchanged {} {}", shown(name), shown(version));
    }
    println!("generation {}", report.generation);
    let first: std::collections::BTreeSet<&str> = report
        .listed
        .iter()
        .map(|(n, _)| n.as_str())
        .filter(|n| !before.contains(*n))
        .collect();
    for name in first {
        match remove_claim(registrations, name) {
            Ok(true) => println!("removed registration {}.json (now listed)", shown(name)),
            Ok(false) => {}
            Err(e) => eprintln!("warning: {}", shown(&e)),
        }
    }
    Ok(())
}

/// Re-signs feed documents that are within half their lifetime of expiry, or, after an
/// index key rotation, every document (bound to `--expected-feed-digest`).
fn refresh_cmd(args: &[String]) -> Result<(), Failure> {
    let cmd = "refresh";
    let f = flags(
        args,
        cmd,
        &["--feed", "--expected-generation", "--expected-feed-digest"],
    )?;
    let feed_dir = Path::new(require(&f, "--feed", cmd)?);
    let expected = expected_generation(&f, cmd)?;
    let digest = get(&f, "--expected-feed-digest");
    let key = admin::signing_key_from_env(INDEX_KEY_VAR)?;
    let report = feed::refresh_with_digest(feed_dir, &key, expected, digest, SystemClock.now())?;
    if let Some(summary) = &report.rotation {
        eprint!("{}", rotation_summary(summary));
    }
    if report.written {
        println!("refreshed; generation {}", report.generation);
    } else {
        println!("nothing to refresh; generation {expected}");
    }
    Ok(())
}

/// The content a rotation re-sign put under the new index key, for review before the feed
/// is published. Every document-derived string goes through [`shown`]: whoever held the
/// old key wrote these documents.
fn rotation_summary(summary: &feed::RotationSummary) -> String {
    let mut out = format!(
        "re-signed with the index key of root version {} (was root version {}); review \
         before publishing:\n",
        summary.root, summary.previous_root
    );
    for list in &summary.lists {
        out.push_str(&format!("package {}\n", shown(&list.name)));
        for o in &list.owners {
            let until = o.not_after.map_or("open".to_string(), format_time);
            out.push_str(&format!(
                "  owner {} {} (issuer {}, from {} until {until})\n",
                match o.kind {
                    trout_registry::model::IdentityKind::Uri => "uri",
                    trout_registry::model::IdentityKind::Email => "email",
                },
                shown(&o.identity),
                shown(&o.issuer),
                format_time(o.not_before)
            ));
        }
        for v in &list.versions {
            let yank = match (&v.yanked, &v.yank_reason) {
                (true, Some(r)) => format!(" yanked: {}", shown(r)),
                (true, None) => " yanked".to_string(),
                _ => String::new(),
            };
            out.push_str(&format!(
                "  version {} record sha256:{}{yank}\n",
                shown(&v.version),
                shown(&v.record_sha256)
            ));
        }
    }
    if summary.blob_routes.is_empty() {
        out.push_str("blob_routes: none\n");
    }
    for (prefix, url) in &summary.blob_routes {
        out.push_str(&format!("blob_route {} -> {}\n", shown(prefix), shown(url)));
    }
    out
}

/// Prints the generation of the feed's verified `registry.json`, then its feed digest
/// (`trout_registry::feed::feed_digest`) as `feed-digest sha256:<hex>`.
fn generation_cmd(args: &[String]) -> Result<(), Failure> {
    let f = flags(args, "generation", &["--feed"])?;
    let feed_dir = Path::new(require(&f, "--feed", "generation")?);
    println!("{}", feed::current_generation(feed_dir)?);
    println!("feed-digest {}", feed::feed_digest(feed_dir)?);
    Ok(())
}

/// Prints, as a canonical JSON array, the pending claims in `--registrations` that are
/// not listed in the feed and are at least 30 days old
/// (`trout_registry::intake::expired_claims`).
fn expired_claims_cmd(args: &[String]) -> Result<(), Failure> {
    let cmd = "expired-claims";
    let f = flags(args, cmd, &["--feed", "--registrations"])?;
    let feed_dir = Path::new(require(&f, "--feed", cmd)?);
    let registrations = Path::new(require(&f, "--registrations", cmd)?);
    let names = expired_claims(feed_dir, registrations, SystemClock.now())?;
    let list = trout_registry::json::Value::Array(
        names.into_iter().map(trout_registry::json::s).collect(),
    );
    print!("{}", String::from_utf8_lossy(&list.to_document_bytes()));
    Ok(())
}

/// The largest `.trout/yanks.toml` that `trout registry yanks` reads.
const MAX_YANKS_BYTES: u64 = 64 * 1024;

/// Parses and validates a `.trout/yanks.toml` (`trout_registry::intake::YankFile`) and
/// prints its entries as a canonical JSON array of `{"reason","version"}` objects, sorted
/// by version.
fn yanks_cmd(args: &[String]) -> Result<(), Failure> {
    use std::io::Read as _;
    let cmd = "yanks";
    let f = flags(args, cmd, &["--file"])?;
    let path = require(&f, "--file", cmd)?;
    let file = fs::File::open(path).or_else(|e| fail(format!("cannot read `{path}`: {e}")))?;
    let mut bytes = Vec::new();
    file.take(MAX_YANKS_BYTES + 1)
        .read_to_end(&mut bytes)
        .or_else(|e| fail(format!("cannot read `{path}`: {e}")))?;
    if bytes.len() as u64 > MAX_YANKS_BYTES {
        return fail(format!("`{path}` is larger than {MAX_YANKS_BYTES} bytes"));
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return fail(format!("`{path}` is not valid UTF-8"));
    };
    let parsed = YankFile::parse(&text)?;
    let list = trout_registry::json::Value::Array(
        parsed
            .yanked
            .iter()
            .map(|e| {
                let mut m = BTreeMap::new();
                m.insert(
                    "version".to_string(),
                    trout_registry::json::s(e.version.as_str()),
                );
                m.insert(
                    "reason".to_string(),
                    trout_registry::json::s(e.reason.as_str()),
                );
                trout_registry::json::Value::Object(m)
            })
            .collect(),
    );
    // Reasons are validated (no control, separator or bidi characters), so the canonical
    // bytes are safe to print as they are.
    print!("{}", String::from_utf8_lossy(&list.to_document_bytes()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_escapes_every_terminal_hazard() {
        let hazards = [
            '\u{0}',
            '\u{7}',
            '\u{8}',
            '\t',
            '\n',
            '\r',
            '\u{1b}',
            '\u{7f}',
            '\u{85}',
            '\u{9b}',
            '\u{2028}',
            '\u{2029}',
            '\u{200e}',
            '\u{200f}',
            '\u{061c}',
            '\u{202a}',
            '\u{202b}',
            '\u{202c}',
            '\u{202d}',
            '\u{202e}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            // Other format (Cf) characters render invisibly.
            '\u{ad}',
            '\u{200b}',
            '\u{200d}',
            '\u{2060}',
            '\u{206a}',
            '\u{feff}',
            '\u{e0041}',
        ];
        for c in hazards {
            let out = shown(&format!("a{c}b"));
            assert_eq!(out, format!("a\\u{{{:x}}}b", c as u32), "{:x}", c as u32);
            assert!(!out.chars().any(unsafe_char));
            assert_eq!(shown(&out), out, "idempotent");
        }
        assert_eq!(shown("\u{1b}[2J"), "\\u{1b}[2J");
        // Ordinary text, including non-ASCII letters and neighbouring code points, is kept.
        for text in [
            "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/v*",
            "caf\u{e9} \u{4e2d}\u{6587}",
            "\u{2027}\u{202f}\u{2065}\u{2070}\u{200a}",
        ] {
            assert_eq!(shown(text), text);
        }
        // A failure message cannot start a new line; the usage text keeps its own.
        let Err(Failure(line, _)) = fail::<()>("bad `x\n::error::y`") else {
            unreachable!()
        };
        assert_eq!(line, "error: bad `x\\u{a}::error::y`");
        let Err(Failure(line, _)) = fail_usage::<()>("unknown `a\r\n::warning::b`") else {
            unreachable!()
        };
        assert!(line.starts_with("error: unknown `a\\u{d}\\u{a}::warning::b`\nusage:\n"));
        assert!(line.lines().all(|l| !l.starts_with("::")));
    }

    #[test]
    fn json_terminal_safe_keeps_values_exact() {
        let hostile = "a\u{7f}\u{85}\u{9b}\u{2028}\u{2029}\u{200e}\u{200f}\u{61c}\u{202a}\u{202e}\u{2066}\u{2069}\u{e9}\u{4e2d}\u{1b}\u{e0041}\u{1d173}\u{feff}\nz";
        let mut o = BTreeMap::new();
        o.insert("v".to_string(), JsonVal::Str(hostile.to_string()));
        let json = json_terminal_safe(&JsonVal::Object(o).to_pretty_string());
        // Only the pretty printer's own line breaks remain; the hostile ones are escaped.
        assert!(
            !json.chars().any(|c| c != '\n' && unsafe_char(c)),
            "{json:?}"
        );
        assert_eq!(json.lines().count(), 3, "{json}");
        assert!(
            json.contains("\\u007f")
                && json.contains("\\u202e")
                && json.contains("\\udb40\\udc41")
                && json.contains("\\ud834\\udd73"),
            "{json}"
        );
        let parsed = trout_lsp::json_rpc::parse_json(&json).unwrap();
        assert_eq!(
            trout_lsp::json_rpc::json_obj_get(&parsed, "v").and_then(trout_lsp::json_rpc::json_str),
            Some(hostile)
        );
    }
}
