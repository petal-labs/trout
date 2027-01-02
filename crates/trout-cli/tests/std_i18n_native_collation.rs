//! Integration tests for #305 (N05 · P1): explicit locale-aware case conversion
//! and Unicode/CLDR 48.0 collation (`std::i18n::collation` & `std::i18n::native`):
//! - Pinned ICU 78.3 / CLDR 48.0 golden vectors (`native-collation-v1-vectors.json`)
//!   covering Turkish dotted/dotless `I`/`i`/`İ`/`ı` (composed & decomposed), German
//!   `ß` expansion, ligature `ﬁ` expansion, Greek `Final_Sigma`, canonical equivalence
//!   via `#296` NFD (`é` vs `e\u{0301}`, reordered marks), accent/case strengths,
//!   `CaseFirst`, `numeric`, `AlternateShifted`/`ignore_punctuation`, `fr-FR` vs `fr-CA`
//!   backward secondary accents, and CLDR tailored ordering for `en-US`, `fr-FR`,
//!   `fr-CA`, `tr-TR`, `pl-PL`, `ar-EG`, and `ja-JP`.
//! - Exhaustive algebraic order law verification (reflexivity, symmetry of equality,
//!   antisymmetry, transitivity), 100% direct-vs-sort-key agreement, and deterministic
//!   tie-breaking without altering locale equivalence.
//! - Fail-closed rejection of incompatible sort keys (locale, options, data version),
//!   malformed key identity, unsupported `-u-co-` tailorings, unsupported locales
//!   (no silent fallback to machine `LC_ALL`), missing capabilities, short caller
//!   buffers (`BufferTooSmall` leaving `dst` untouched), and tight pools (`PoolExhausted`).
//! - Unchanged core `Str` equality, `<`/`>` byte ordering, `HashMap` hashing,
//!   locale-independent `std::unicode`, and zero retention in no-use binaries.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use trout_llvm::NativeScratch;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn node_available() -> bool {
    Command::new("node")
        .arg("-v")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn generate_cldr_bundle(
    root: &Path,
    scratch: &NativeScratch,
    name: &str,
    locales: &str,
    features: &str,
) -> String {
    let out_path = scratch.join(name);
    let out = Command::new("python3")
        .arg(root.join("ci/generate-cldr-data.py"))
        .args([
            "--locales",
            locales,
            "--features",
            features,
            "--emit-bundle",
        ])
        .arg(&out_path)
        .output()
        .expect("run generate-cldr-data.py");
    assert!(
        out.status.success(),
        "generate-cldr-data.py failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    fs::read_to_string(&out_path).expect("read generated bundle")
}

fn escape_trout_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[test]
fn golden_cldr_casing_and_collation_vectors_match_icu_across_targets_and_host_locale() {
    let root = repo_root();
    let vectors_path =
        root.join("crates/trout-cli/tests/fixtures/i18n/native-collation-v1-vectors.json");

    // 1. Cross-verify all ICU-verifiable vectors against Node 22 ICU 78.3 when available.
    if node_available() {
        let out = Command::new("node")
            .arg("-e")
            .arg(
                r#"
const fs = require("fs");
const f = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
for (const c of f.casing_cases) {
  const actual = c.direction === "upper"
    ? c.input.toLocaleUpperCase(c.locale)
    : c.input.toLocaleLowerCase(c.locale);
  if (actual !== c.expected) {
    console.error("CASING MISMATCH", c.id, JSON.stringify(actual), "!==", JSON.stringify(c.expected));
    process.exit(1);
  }
}
const sMap = { primary: "base", secondary: "accent", tertiary: "variant" };
for (const p of f.collation_pair_cases) {
  if (!p.icu_check) continue;
  const opts = { sensitivity: sMap[p.strength], numeric: p.numeric, ignorePunctuation: p.ignore_punctuation };
  if (p.case_first === "upper" || p.case_first === "lower") opts.caseFirst = p.case_first;
  const cmp = Math.sign(new Intl.Collator(p.locale, opts).compare(p.left, p.right));
  if (cmp !== p.expected) {
    console.error("PAIR MISMATCH", p.id, cmp, "!==", p.expected);
    process.exit(1);
  }
}
for (const l of f.collation_sort_lists) {
  const opts = { sensitivity: sMap[l.strength], numeric: l.numeric, ignorePunctuation: l.ignore_punctuation };
  if (l.case_first === "upper" || l.case_first === "lower") opts.caseFirst = l.case_first;
  const coll = new Intl.Collator(l.locale, opts);
  const sorted = [...l.expected_order].reverse().sort((a, b) => coll.compare(a, b));
  if (JSON.stringify(sorted) !== JSON.stringify(l.expected_order)) {
    console.error("LIST MISMATCH", l.id, JSON.stringify(sorted), "!==", JSON.stringify(l.expected_order));
    process.exit(1);
  }
}
"#,
            )
            .arg(&vectors_path)
            .output()
            .expect("node ICU collation fixture check");
        assert!(
            out.status.success(),
            "ICU 78.3 collation/casing fixture cross-check failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Generate an opt-in fr-CA (+parent fr-FR) collation bundle alongside the checked-in
    //    6-locale default bundle (`native_data::default_bundle_raw()`).
    let scratch = NativeScratch::create().expect("scratch");
    let fr_ca_bundle =
        generate_cldr_bundle(&root, &scratch, "fr_ca.trld", "fr-CA", "collation,casing");
    let fr_ca_bundle_path = scratch.join("fr_ca_escaped.txt");
    fs::write(&fr_ca_bundle_path, &fr_ca_bundle).expect("write fr_ca bundle");

    let driver = scratch.join("test_collation_vectors.tr");
    let gen_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys

vec = json.load(open(sys.argv[1], encoding="utf-8"))
fr_ca_raw = open(sys.argv[2], encoding="utf-8").read()
out_path = sys.argv[3]

def tr_str(s):
    out = ['"']
    for ch in s:
        cp = ord(ch)
        if ch == '\\':
            out.append('\\\\')
        elif ch == '"':
            out.append('\\"')
        elif ch == '\n':
            out.append('\\n')
        elif 0x20 <= cp <= 0x7E:
            out.append(ch)
        else:
            out.append(f'\\u{{{cp:04x}}}')
    out.append('"')
    return ''.join(out)

str_map = {
    "primary": "provider::StrengthPrimary",
    "secondary": "provider::StrengthSecondary",
    "tertiary": "provider::StrengthTertiary",
    "quaternary": "provider::StrengthQuaternary",
    "identical": "provider::StrengthIdentical",
}
cf_map = {
    "default": "provider::CaseFirstDefault",
    "upper": "provider::CaseFirstUpper",
    "lower": "provider::CaseFirstLower",
    "off": "provider::CaseFirstOff",
}
ord_map = {
    -1: "slice::Less",
    0: "slice::Equal",
    1: "slice::Greater",
}

def prov_expr(loc):
    return "fr_prov" if loc == "fr-CA" else "prov"

lines = [
    "use std::i18n::collation",
    "use std::i18n::native",
    "use std::i18n::native_data",
    "use std::i18n::provider",
    "use std::slice",
    "",
    "fn load_default_prov() -> Result[native::NativeProvider, provider::I18nError] {",
    "    let b = native::load_bundle(native_data::default_bundle_raw(), provider::current_contract_version())?",
    "    native::native_provider(b)",
    "}",
    "",
    "fn load_fr_ca_prov() -> Result[native::NativeProvider, provider::I18nError] {",
    f"    let b = native::load_bundle({tr_str(fr_ca_raw)}, provider::current_contract_version())?",
    "    native::native_provider(b)",
    "}",
    "",
    "fn ord_code(o: slice::Ordering) -> i64 {",
    "    match o {",
    "        slice::Less => -1,",
    "        slice::Equal => 0,",
    "        slice::Greater => 1,",
    "    }",
    "}",
    "",
    "fn ord_eq(a: slice::Ordering, b: slice::Ordering) -> bool {",
    "    ord_code(a) == ord_code(b)",
    "}",
    "",
    "fn mk_opts(s: provider::CollationStrength, num: bool, cf: provider::CaseFirst, ign: bool) -> provider::CollationOptions {",
    "    let mut o = provider::default_collation_options()",
    "    o.strength = s",
    "    o.numeric = num",
    "    o.case_first = cf",
    "    o.ignore_punctuation = ign",
    "    if ign {",
    "        o.alternate = provider::AlternateShifted",
    "    }",
    "    o",
    "}",
    "",
    "@test",
    "fn golden_casing_vectors() {",
    "    let prov = match load_default_prov() { Ok(p) => p, Err(_) => { assert(false); return } }",
]

for c in vec["casing_cases"]:
    loc = tr_str(c["locale"])
    inp = tr_str(c["input"])
    exp = tr_str(c["expected"])
    if c["direction"] == "upper":
        fn_alloc = "to_uppercase_locale"
        fn_meas = "measure_uppercase_locale"
        fn_into = "to_uppercase_locale_into"
    else:
        fn_alloc = "to_lowercase_locale"
        fn_meas = "measure_lowercase_locale"
        fn_into = "to_lowercase_locale_into"
    lines.append("    if true {")
    lines.append("        pool p = StackPool::fixed(4096)")
    lines.append(f"        let got = match native::{fn_alloc}(prov, mut p, {loc}, {inp}) {{ Ok(v) => v, Err(_) => \"\" }}")
    lines.append(f"        assert(got == {exp})")
    lines.append(f"        let needed = match native::{fn_meas}(prov, {loc}, {inp}) {{ Ok(n) => n, Err(_) => -1 }}")
    lines.append(f"        assert(needed == got.len)")
    lines.append("        let mut exact = match Bytes::try_alloc(mut p, needed, 0) { Ok(b) => b, Err(_) => { assert(false); return } }")
    lines.append(f"        let written = match native::{fn_into}(prov, {loc}, {inp}, mut exact) {{ Ok(n) => n, Err(_) => -1 }}")
    lines.append("        assert(written == needed)")
    lines.append("        let as_str = match Bytes::into_str_prefix(move exact, written) { Ok(s) => s, Err(_) => \"\" }")
    lines.append(f"        assert(as_str == {exp})")
    lines.append("    }")

lines.append("}")
lines.append("")
lines.append("@test")
lines.append("fn golden_collation_pair_vectors() {")
lines.append("    let prov = match load_default_prov() { Ok(p) => p, Err(_) => { assert(false); return } }")
lines.append("    let fr_prov = match load_fr_ca_prov() { Ok(p) => p, Err(_) => { assert(false); return } }")

for p in vec["collation_pair_cases"]:
    pe = prov_expr(p["locale"])
    loc = tr_str(p["locale"])
    s = str_map[p["strength"]]
    num = "true" if p["numeric"] else "false"
    cf = cf_map[p["case_first"]]
    ign = "true" if p["ignore_punctuation"] else "false"
    l = tr_str(p["left"])
    r = tr_str(p["right"])
    exp = ord_map[p["expected"]]
    eq_exp = "true" if p["expected"] == 0 else "false"
    lines.append("    if true {")
    lines.append(f"        let opts = mk_opts({s}, {num}, {cf}, {ign})")
    lines.append(f"        let direct = match {pe}.compare_strings({loc}, {l}, {r}, opts) {{ Ok(o) => o, Err(_) => {{ assert(false); return }} }}")
    lines.append(f"        assert(ord_eq(direct, {exp}))")
    lines.append(f"        let eqv = match native::equals_under_collation({pe}, {loc}, {l}, {r}, opts) {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}")
    lines.append(f"        assert(eqv == {eq_exp})")
    lines.append("        pool kp = StackPool::fixed(4096)")
    lines.append(f"        let kl = match native::build_sort_key({pe}, mut kp, {loc}, {l}, opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}")
    lines.append(f"        let kr = match native::build_sort_key({pe}, mut kp, {loc}, {r}, opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}")
    lines.append("        let keyed = match collation::compare_sort_keys(kl, kr) { Ok(o) => o, Err(_) => { assert(false); return } }")
    lines.append("        assert(ord_eq(keyed, direct))")
    lines.append("    }")

lines.append("}")
lines.append("")
lines.append("@test")
lines.append("fn golden_collation_sort_lists() {")
lines.append("    let prov = match load_default_prov() { Ok(p) => p, Err(_) => { assert(false); return } }")
lines.append("    let fr_prov = match load_fr_ca_prov() { Ok(p) => p, Err(_) => { assert(false); return } }")

for lst in vec["collation_sort_lists"]:
    pe = prov_expr(lst["locale"])
    loc = tr_str(lst["locale"])
    s = str_map[lst["strength"]]
    num = "true" if lst["numeric"] else "false"
    cf = cf_map[lst["case_first"]]
    ign = "true" if lst["ignore_punctuation"] else "false"
    items = lst["expected_order"]
    lines.append("    if true {")
    lines.append(f"        let opts = mk_opts({s}, {num}, {cf}, {ign})")
    for i in range(len(items) - 1):
        a = tr_str(items[i])
        b = tr_str(items[i + 1])
        lines.append("        if true {")
        lines.append(f"            let d = match {pe}.compare_strings({loc}, {a}, {b}, opts) {{ Ok(o) => o, Err(_) => {{ assert(false); return }} }}")
        lines.append("            assert(ord_eq(d, slice::Less))")
        lines.append("            pool kp = StackPool::fixed(4096)")
        lines.append(f"            let ka = match native::build_sort_key({pe}, mut kp, {loc}, {a}, opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}")
        lines.append(f"            let kb = match native::build_sort_key({pe}, mut kp, {loc}, {b}, opts) {{ Ok(k) => k, Err(_) => {{ assert(false); return }} }}")
        lines.append("            let ko = match collation::compare_sort_keys(ka, kb) { Ok(o) => o, Err(_) => { assert(false); return } }")
        lines.append("            assert(ord_eq(ko, slice::Less))")
        lines.append("        }")
    lines.append("    }")

lines.append("}")

with open(out_path, "w", encoding="utf-8") as fh:
    fh.write("\n".join(lines) + "\n")
"#,
        )
        .arg(&vectors_path)
        .arg(&fr_ca_bundle_path)
        .arg(&driver)
        .output()
        .expect("generate collation driver");
    assert!(
        gen_out.status.success(),
        "driver generation failed: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    // 3. Run on Cranelift under conflicting host locale/TZ env vars.
    let bin = env!("CARGO_BIN_EXE_trout");
    let cranelift = Command::new(bin)
        .args(["test", "--backend", "cranelift"])
        .arg(&driver)
        .env("LC_ALL", "de_DE.UTF-8")
        .env("LANG", "tr_TR.UTF-8")
        .env("TZ", "Pacific/Auckland")
        .output()
        .expect("run cranelift golden collation vectors");
    assert!(
        cranelift.status.success(),
        "Cranelift golden collation vectors failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );

    // 4. Run on LLVM --release to prove identical results across backends.
    let llvm_rel = Command::new(bin)
        .args(["test", "--release"])
        .arg(&driver)
        .env("LC_ALL", "fr_CA.UTF-8")
        .env("TZ", "America/New_York")
        .output()
        .expect("run llvm release golden collation vectors");
    assert!(
        llvm_rel.status.success(),
        "LLVM release golden collation vectors failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&llvm_rel.stdout),
        String::from_utf8_lossy(&llvm_rel.stderr)
    );
}

#[test]
fn algebraic_order_laws_key_agreement_and_deterministic_tie_breaking() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let fr_ca_escaped = escape_trout_str(&generate_cldr_bundle(
        &root,
        &scratch,
        "fr_ca_laws.trld",
        "fr-CA",
        "collation,casing",
    ));
    let driver = scratch.join("test_order_laws.tr");

    let src = format!(
        r#"
use std::i18n::collation
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::slice

fn load_default_prov() -> Result[native::NativeProvider, provider::I18nError] {{
    let b = native::load_bundle(native_data::default_bundle_raw(), provider::current_contract_version())?
    native::native_provider(b)
}}

fn load_fr_ca_prov() -> Result[native::NativeProvider, provider::I18nError] {{
    let b = native::load_bundle("{fr_ca_escaped}", provider::current_contract_version())?
    native::native_provider(b)
}}

fn ord_code(o: slice::Ordering) -> i64 {{
    match o {{
        slice::Less => -1,
        slice::Equal => 0,
        slice::Greater => 1,
    }}
}}

fn sample(i: i64) -> Str {{
    if i == 0 {{
        "a"
    }} else if i == 1 {{
        "A"
    }} else if i == 2 {{
        "á"
    }} else if i == 3 {{
        "a\u{{0301}}"
    }} else if i == 4 {{
        "cafe"
    }} else if i == 5 {{
        "café"
    }} else if i == 6 {{
        "cafe\u{{0301}}"
    }} else if i == 7 {{
        "CAFE"
    }} else if i == 8 {{
        "ss"
    }} else if i == 9 {{
        "SS"
    }} else if i == 10 {{
        "ß"
    }} else if i == 11 {{
        "ı"
    }} else if i == 12 {{
        "I"
    }} else if i == 13 {{
        "i"
    }} else if i == 14 {{
        "İ"
    }} else if i == 15 {{
        "I\u{{0307}}"
    }} else if i == 16 {{
        "a-b"
    }} else if i == 17 {{
        "ab"
    }} else if i == 18 {{
        "file2"
    }} else if i == 19 {{
        "file02"
    }} else {{
        "file10"
    }}
}}

fn check_laws(prov: native::NativeProvider, locale: Str, opts: provider::CollationOptions, n: i64) {{
    pool mp = StackPool::fixed(16384)
    let mut mat = match mp.try_alloc_slice[i64](n * n, 0) {{
        Ok(s) => s,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    for i in 0..n {{
        let si = sample(i)
        for j in 0..n {{
            let sj = sample(j)
            let direct = match prov.compare_strings(locale, si, sj, opts) {{
                Ok(o) => ord_code(o),
                Err(_) => {{
                    assert(false)
                    return
                }},
            }}
            pool kp = StackPool::fixed(4096)
            let ki = match native::build_sort_key(prov, mut kp, locale, si, opts) {{
                Ok(k) => k,
                Err(_) => {{
                    assert(false)
                    return
                }},
            }}
            let kj = match native::build_sort_key(prov, mut kp, locale, sj, opts) {{
                Ok(k) => k,
                Err(_) => {{
                    assert(false)
                    return
                }},
            }}
            let keyed = match collation::compare_sort_keys(ki, kj) {{
                Ok(o) => ord_code(o),
                Err(_) => {{
                    assert(false)
                    return
                }},
            }}
            assert(direct == keyed)
            mat[i * n + j] = direct
        }}
    }}
    // 1. Reflexivity & 2. Antisymmetry + Symmetry of equality
    for i in 0..n {{
        assert(mat[i * n + i] == 0)
        for j in 0..n {{
            let ij = mat[i * n + j]
            let ji = mat[j * n + i]
            assert(ij == -ji)
            assert((ij == 0) == (ji == 0))
        }}
    }}
    // 3. Transitivity (strict and non-strict)
    for i in 0..n {{
        for j in 0..n {{
            let ij = mat[i * n + j]
            if ij <= 0 {{
                for k in 0..n {{
                    let jk = mat[j * n + k]
                    if jk <= 0 {{
                        let ik = mat[i * n + k]
                        assert(ik <= 0)
                        if ij < 0 || jk < 0 {{
                            assert(ik < 0)
                        }}
                    }}
                }}
            }}
        }}
    }}
}}

@test
fn exhaustive_order_laws_across_locales_and_strengths() {{
    let prov = match load_default_prov() {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let fr_prov = match load_fr_ca_prov() {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let n: i64 = 21

    let mut o1 = provider::default_collation_options()
    o1.strength = provider::StrengthPrimary
    check_laws(prov, "en-US", o1, n)

    let mut o2 = provider::default_collation_options()
    o2.strength = provider::StrengthSecondary
    check_laws(prov, "en-US", o2, n)

    let o3 = provider::default_collation_options()
    check_laws(prov, "en-US", o3, n)

    let mut o5 = provider::default_collation_options()
    o5.strength = provider::StrengthIdentical
    check_laws(prov, "en-US", o5, n)

    let mut onum = provider::default_collation_options()
    onum.numeric = true
    onum.ignore_punctuation = true
    onum.alternate = provider::AlternateShifted
    check_laws(prov, "en-US", onum, n)

    check_laws(fr_prov, "fr-CA", o3, n)
    check_laws(prov, "tr-TR", o3, n)
}}

@test
fn deterministic_tie_breaking_preserves_locale_equivalence() {{
    let prov = match load_default_prov() {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let mut prim = provider::default_collation_options()
    prim.strength = provider::StrengthPrimary

    // Under StrengthPrimary, "cafe" and "café" are collation-equal.
    let eqv = match native::equals_under_collation(prov, "en-US", "cafe", "café", prim) {{
        Ok(v) => v,
        Err(_) => false,
    }}
    assert(eqv)

    // Deterministic tie-breaking orders them strictly and anti-symmetrically via UTF-8 tiebreak.
    let d_ab = match native::compare_strings_deterministic(prov, "en-US", "cafe", "café", prim) {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    let d_ba = match native::compare_strings_deterministic(prov, "en-US", "café", "cafe", prim) {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    assert(d_ab != 0)
    assert(d_ab == -d_ba)

    // Key-based deterministic tie-breaking agrees 100% with direct deterministic comparison.
    pool kp = StackPool::fixed(4096)
    let ka = match native::build_sort_key(prov, mut kp, "en-US", "cafe", prim) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let kb = match native::build_sort_key(prov, mut kp, "en-US", "café", prim) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let k_ab = match collation::compare_sort_keys_deterministic(ka, kb, "cafe", "café") {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    let k_ba = match collation::compare_sort_keys_deterministic(kb, ka, "café", "cafe") {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    assert(k_ab == d_ab)
    assert(k_ba == d_ba)

    // Same for numeric-equal "file02" vs "file2".
    let mut num_opts = provider::default_collation_options()
    num_opts.numeric = true
    let num_eq = match native::equals_under_collation(prov, "en-US", "file02", "file2", num_opts) {{
        Ok(v) => v,
        Err(_) => false,
    }}
    assert(num_eq)
    let nd = match native::compare_strings_deterministic(prov, "en-US", "file02", "file2", num_opts) {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    let nd_rev = match native::compare_strings_deterministic(prov, "en-US", "file2", "file02", num_opts) {{
        Ok(o) => ord_code(o),
        Err(_) => 99,
    }}
    assert(nd == -1)
    assert(nd_rev == 1)
}}
"#
    );
    fs::write(&driver, src).expect("write order laws driver");

    let bin = env!("CARGO_BIN_EXE_trout");
    let out = Command::new(bin)
        .args(["test", "--backend", "cranelift"])
        .arg(&driver)
        .output()
        .expect("run algebraic order laws test");
    assert!(
        out.status.success(),
        "algebraic order laws test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fail_closed_errors_bounded_buffers_zero_retention_and_core_text_unchanged() {
    let root = repo_root();
    let scratch = NativeScratch::create().expect("scratch");
    let min_escaped = escape_trout_str(&generate_cldr_bundle(
        &root,
        &scratch,
        "decimals_only.trld",
        "en-US",
        "decimals",
    ));

    let driver = scratch.join("test_errors_and_core_text.tr");
    let src = format!(
        r#"
use std::collections
use std::i18n::collation
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider
use std::slice
use std::unicode

fn load_default_prov() -> Result[native::NativeProvider, provider::I18nError] {{
    let b = native::load_bundle(native_data::default_bundle_raw(), provider::current_contract_version())?
    native::native_provider(b)
}}

fn is_incompatible(r: Result[slice::Ordering, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::IncompatibleContractVersion) => true,
        _ => false,
    }}
}}

fn is_invalid(r: Result[slice::Ordering, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::InvalidInput) => true,
        _ => false,
    }}
}}

fn is_unsupported_feature_ord(r: Result[slice::Ordering, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    }}
}}

fn is_unsupported_locale_ord(r: Result[slice::Ordering, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::UnsupportedLocale) => true,
        _ => false,
    }}
}}

fn is_unsupported_feature_str(r: Result[Str, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    }}
}}

fn is_unsupported_locale_str(r: Result[Str, provider::I18nError]) -> bool {{
    match r {{
        Err(provider::UnsupportedLocale) => true,
        _ => false,
    }}
}}

@test
fn incompatible_keys_malformed_data_unsupported_tailoring_and_locale_fail_closed() {{
    let prov = match load_default_prov() {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let opts = provider::default_collation_options()
    pool kp = StackPool::fixed(8192)

    let k_en = match native::build_sort_key(prov, mut kp, "en-US", "istanbul", opts) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let k_tr = match native::build_sort_key(prov, mut kp, "tr-TR", "istanbul", opts) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(is_incompatible(collation::compare_sort_keys(k_en, k_tr)))

    let mut prim = provider::default_collation_options()
    prim.strength = provider::StrengthPrimary
    let k_prim = match native::build_sort_key(prov, mut kp, "en-US", "istanbul", prim) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(is_incompatible(collation::compare_sort_keys(k_en, k_prim)))

    let mut num = provider::default_collation_options()
    num.numeric = true
    let k_num = match native::build_sort_key(prov, mut kp, "en-US", "istanbul", num) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(is_incompatible(collation::compare_sort_keys(k_en, k_num)))

    let mut cfu = provider::default_collation_options()
    cfu.case_first = provider::CaseFirstUpper
    let k_cfu = match native::build_sort_key(prov, mut kp, "en-US", "istanbul", cfu) {{
        Ok(k) => k,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(is_incompatible(collation::compare_sort_keys(k_en, k_cfu)))

    // Mismatched CLDR data version -> IncompatibleContractVersion
    let mut tampered = k_en
    tampered.identity.cldr_version = "47.0"
    assert(is_incompatible(collation::compare_sort_keys(k_en, tampered)))

    // Malformed empty identity -> InvalidInput
    let mut malformed = k_en
    malformed.identity.cldr_version = ""
    assert(is_invalid(collation::compare_sort_keys(k_en, malformed)))

    // Unsupported -u-co- tailorings fail closed with UnsupportedFeature
    let mut phonebk = provider::default_collation_options()
    phonebk.collation_type = "phonebk"
    assert(is_unsupported_feature_ord(prov.compare_strings("en-US", "a", "b", phonebk)))

    let mut pinyin = provider::default_collation_options()
    pinyin.collation_type = "pinyin"
    assert(is_unsupported_feature_ord(prov.compare_strings("en-US", "a", "b", pinyin)))

    // Unsupported locale ("de-DE") fails closed even when host LC_ALL=de_DE.UTF-8!
    assert(is_unsupported_locale_ord(prov.compare_strings("de-DE", "a", "b", opts)))
    assert(is_unsupported_locale_str(native::to_uppercase_locale(prov, mut kp, "de-DE", "straße")))
    assert(is_unsupported_locale_str(native::to_lowercase_locale(prov, mut kp, "de-DE", "STRASSE")))

    // Decimals-only bundle (no CAP_COLLATION / CAP_CASE_MAPPING) fails closed with UnsupportedFeature.
    let min_b = match native::load_bundle("{min_escaped}", provider::current_contract_version()) {{
        Ok(b) => b,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let min_prov = match native::native_provider(min_b) {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    assert(is_unsupported_feature_ord(min_prov.compare_strings("en-US", "a", "b", opts)))
    assert(is_unsupported_feature_str(native::to_uppercase_locale(min_prov, mut kp, "en-US", "abc")))
    assert(is_unsupported_feature_str(native::to_lowercase_locale(min_prov, mut kp, "en-US", "ABC")))
}}

@test
fn bounded_buffers_leave_dst_untouched_and_tight_pools_exhaust_cleanly() {{
    let prov = match load_default_prov() {{
        Ok(p) => p,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    pool p = StackPool::fixed(4096)

    // 1. to_uppercase_locale_into ("istanbul" in tr-TR -> "İSTANBUL" = 9 bytes)
    let up_need = match native::measure_uppercase_locale(prov, "tr-TR", "istanbul") {{
        Ok(n) => n,
        Err(_) => -1,
    }}
    assert(up_need == 9)
    let mut up_short = match Bytes::try_alloc(mut p, up_need - 1, 165) {{
        Ok(b) => b,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let up_err = match native::to_uppercase_locale_into(prov, "tr-TR", "istanbul", mut up_short) {{
        Err(provider::BufferTooSmall) => true,
        _ => false,
    }}
    assert(up_err)
    for i in 0..up_short.len {{
        assert(core::octet(up_short, i) == 165)
    }}

    // 2. to_lowercase_locale_into ("ISPARTA" in tr-TR -> "ısparta" = 8 bytes)
    let lo_need = match native::measure_lowercase_locale(prov, "tr-TR", "ISPARTA") {{
        Ok(n) => n,
        Err(_) => -1,
    }}
    assert(lo_need == 8)
    let mut lo_short = match Bytes::try_alloc(mut p, lo_need - 1, 165) {{
        Ok(b) => b,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let lo_err = match native::to_lowercase_locale_into(prov, "tr-TR", "ISPARTA", mut lo_short) {{
        Err(provider::BufferTooSmall) => true,
        _ => false,
    }}
    assert(lo_err)
    for i in 0..lo_short.len {{
        assert(core::octet(lo_short, i) == 165)
    }}

    // 3. write_sort_key_into exact-fit vs needed - 1 untouched
    let opts = provider::default_collation_options()
    let key_need = match native::measure_sort_key(prov, "tr-TR", "istanbul", opts) {{
        Ok(n) => n,
        Err(_) => -1,
    }}
    assert(key_need > 0)
    let mut key_short = match Bytes::try_alloc(mut p, key_need - 1, 165) {{
        Ok(b) => b,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let key_err = match native::write_sort_key_into(prov, "tr-TR", "istanbul", opts, mut key_short) {{
        Err(provider::BufferTooSmall) => true,
        _ => false,
    }}
    assert(key_err)
    for i in 0..key_short.len {{
        assert(core::octet(key_short, i) == 165)
    }}
    let mut key_exact = match Bytes::try_alloc(mut p, key_need, 0) {{
        Ok(b) => b,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let key_ok = match native::write_sort_key_into(prov, "tr-TR", "istanbul", opts, mut key_exact) {{
        Ok((_, written)) => written == key_need,
        Err(_) => false,
    }}
    assert(key_ok)

    // 4. Tight caller StackPool -> PoolExhausted
    pool tiny = StackPool::fixed(4)
    let pe_up = match native::to_uppercase_locale(prov, mut tiny, "tr-TR", "istanbul") {{
        Err(provider::PoolExhausted) => true,
        _ => false,
    }}
    assert(pe_up)
    let pe_key = match native::build_sort_key(prov, mut tiny, "tr-TR", "istanbul", opts) {{
        Err(provider::PoolExhausted) => true,
        _ => false,
    }}
    assert(pe_key)
}}

@test
fn core_str_equality_ordering_hashmap_and_unicode_case_folding_unchanged() {{
    // Ordinary Str equality remains exact UTF-8 byte identity (not canonical/collation equivalence).
    assert("café" != "cafe\u{{0301}}")
    assert("cafe" != "CAFE")
    assert("ss" != "ß")
    // Ordinary Str ordering remains lexicographic byte order ('B'=66 < 'a'=97).
    assert(match "B".cmp("a") {{
        slice::Less => true,
        _ => false,
    }})
    // Hash values and HashMap identity remain exact byte-level (NFC != NFD, distinct case).
    assert("café".hash() != "cafe\u{{0301}}".hash())
    pool mp = StackPool::fixed(8192)
    let mut map = match collections::hash_map[Str, i64](mut mp, 16) {{
        Ok(m) => m,
        Err(_) => {{
            assert(false)
            return
        }},
    }}
    let _ = map.insert("café", 1)
    let _ = map.insert("cafe\u{{0301}}", 2)
    let _ = map.insert("CAFE", 3)
    assert(map.len() == 3)
    assert(match map.get("café") {{ Some(v) => v == 1, None => false }})
    assert(match map.get("cafe\u{{0301}}") {{ Some(v) => v == 2, None => false }})
    assert(match map.get("CAFE") {{ Some(v) => v == 3, None => false }})
    // Locale-independent std::unicode stays completely independent of NativeProvider or LC_ALL.
    let u_ist = match unicode::to_uppercase(mut mp, "istanbul") {{ Ok(s) => s, Err(_) => "" }}
    assert(u_ist == "ISTANBUL")
    let u_ss = match unicode::to_uppercase(mut mp, "straße") {{ Ok(s) => s, Err(_) => "" }}
    assert(u_ss == "STRASSE")
    let l_idot = match unicode::to_lowercase(mut mp, "İ") {{ Ok(s) => s, Err(_) => "" }}
    assert(l_idot == "i\u{{0307}}")
    assert(unicode::eq_fold("straße", "STRASSE"))
    assert(!unicode::eq_fold("ı", "I"))
}}
"#
    );
    fs::write(&driver, src).expect("write error/core-text driver");

    let bin = env!("CARGO_BIN_EXE_trout");
    let out = Command::new(bin)
        .args(["test", "--backend", "cranelift"])
        .arg(&driver)
        .env("LC_ALL", "de_DE.UTF-8")
        .env("LANG", "tr_TR.UTF-8")
        .output()
        .expect("run error & core text tests");
    assert!(
        out.status.success(),
        "fail-closed error / core-text test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Zero-retention proof: a program using locale-independent std::unicode retains ZERO
    //    std__i18n__collation, std__i18n__native, or TRLD1 payload symbols.
    let plain_prog = scratch.join("plain_unicode_no_i18n.tr");
    fs::write(
        &plain_prog,
        r#"
use std::unicode

fn main() -> i64 {
    pool p = StackPool::fixed(512)
    let up = match unicode::to_uppercase(mut p, "istanbul") {
        Ok(s) => s,
        Err(_) => "",
    }
    if up == "ISTANBUL" {
        0
    } else {
        1
    }
}
"#,
    )
    .expect("write plain unicode prog");
    let ir_out = Command::new(bin)
        .args(["build", "--emit-ir"])
        .arg(&plain_prog)
        .output()
        .expect("emit-ir for plain unicode program");
    assert!(
        ir_out.status.success(),
        "emit-ir failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir.contains("std__i18n__collation"),
        "plain std::unicode program must not retain std::i18n::collation"
    );
    assert!(
        !ir.contains("std__i18n__native"),
        "plain std::unicode program must not retain std::i18n::native"
    );
    assert!(
        !ir.contains("TRLD1"),
        "plain std::unicode program must not retain TRLD1 CLDR payload"
    );
}
