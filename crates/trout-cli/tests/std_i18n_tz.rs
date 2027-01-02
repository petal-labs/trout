//! Integration tests for #303 (N03 · P0): opt-in IANA tzdb 2026e time-zone
//! provider (`std::i18n::tz` + `std::i18n::tz_data` + `ci/generate-tzdb-data.py`):
//! - Deterministic offline generation & minimal-subset zone exclusion
//! - Independent cross-check immediately before (`t-1`), at (`t`), and after (`t+1`)
//!   every selected transition (spring gaps, fall overlaps, half-hour Southern Hemisphere
//!   DST shifts in `Australia/Lord_Howe`, 45-minute offset & 1986 historical shift in
//!   `Asia/Kathmandu`, historical `Asia/Tokyo` DST, `/24` transitions in `Africa/Cairo`,
//!   and POSIX future rules in 2050) across Cranelift, LLVM release, host `TZ` overrides,
//!   and freestanding `wasm32-unknown-unknown`
//! - Chronologically ordered ambiguity candidates, all 5 explicit disambiguation modes,
//!   lossless explicit-offset round-trips with nanosecond preservation, and typed error
//!   handling (unknown zone, invalid syntax, missing/truncated/corrupted/unsorted/incompatible
//!   bundles, out-of-range year, invalid civil date/time, disabled provider)
//! - Zero retained tzdb payload in no-use binaries and completely untouched `std::time`
//!   UTC/civil/RFC 3339 tests.

#[allow(dead_code)]
mod wasm_support;

use std::{fs, path::PathBuf, process::Command};
use trout_llvm::NativeScratch;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn tzdb_generator_is_byte_reproducible_and_excludes_unused_zones_in_minimal_build() {
    let root = repo_root();
    let generator = root.join("ci/generate-tzdb-data.py");

    // 1. Checked-in std/i18n/tz_data.tr and data/i18n/tzdb-2026e-manifest.json match --check.
    let check_out = Command::new("python3")
        .arg(&generator)
        .arg("--check")
        .output()
        .expect("run generate-tzdb-data.py --check");
    assert!(
        check_out.status.success(),
        "tzdb --check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );

    // 2. Two independent offline builds produce byte-identical .tr and .trtz outputs.
    let scratch = NativeScratch::create().expect("scratch");
    let run1_tr = scratch.join("tz1.tr");
    let run2_tr = scratch.join("tz2.tr");
    let run1_bin = scratch.join("tz1.trtz");
    let run2_bin = scratch.join("tz2.trtz");

    for (tr_out, bin_out) in [(&run1_tr, &run1_bin), (&run2_tr, &run2_bin)] {
        let out = Command::new("python3")
            .arg(&generator)
            .args(["--emit-trout"])
            .arg(tr_out)
            .args(["--emit-bundle"])
            .arg(bin_out)
            .output()
            .expect("run offline tzdb generator");
        assert!(
            out.status.success(),
            "tzdb generator failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        fs::read(&run1_tr).expect("read tz1.tr"),
        fs::read(&run2_tr).expect("read tz2.tr"),
        "two offline builds must emit byte-identical .tr modules"
    );
    assert_eq!(
        fs::read(&run1_bin).expect("read tz1.trtz"),
        fs::read(&run2_bin).expect("read tz2.trtz"),
        "two offline builds must emit byte-identical TRTZ1 bundles"
    );

    // 3. Minimal 2-zone subset completely omits unused zones and their aliases.
    let min_bin = scratch.join("min.trtz");
    let min_out = Command::new("python3")
        .arg(&generator)
        .args(["--zones", "UTC,Asia/Kathmandu", "--emit-bundle"])
        .arg(&min_bin)
        .output()
        .expect("generate minimal tzdb subset");
    assert!(min_out.status.success());
    let min_body = fs::read_to_string(&min_bin).expect("read min.trtz");
    assert!(min_body.contains("\nZ|UTC|"));
    assert!(min_body.contains("\nZ|Asia/Kathmandu|"));
    assert!(min_body.contains("\nA|Asia/Katmandu|Asia/Kathmandu"));
    assert!(min_body.contains("\nA|Etc/UTC|UTC"));
    assert!(!min_body.contains("America/Los_Angeles"));
    assert!(!min_body.contains("Europe/Paris"));
    assert!(!min_body.contains("Australia/Lord_Howe"));
    assert!(!min_body.contains("Asia/Tokyo"));
    assert!(!min_body.contains("US/Pacific"));
    assert!(!min_body.contains("Australia/LHI"));
    assert!(!min_body.contains("Japan"));
    assert!(
        min_body.len() < fs::read(&run1_bin).expect("read full").len() / 10,
        "minimal 2-zone bundle ({} bytes) must be far smaller than full 10-zone bundle",
        min_body.len()
    );
}

#[test]
fn pinned_tzdb_transitions_gaps_overlaps_aliases_and_roundtrips_pass_across_targets() {
    let root = repo_root();
    let source_path = root.join("data/i18n/tzdb-2026e-subset.json");
    let vectors_path = root.join("crates/trout-cli/tests/fixtures/i18n/tzdb-2026e-v1-vectors.json");

    // 1. Independently cross-check every vector in tzdb-2026e-v1-vectors.json against
    //    a standalone Python reader of the pinned `data/i18n/tzdb-2026e-subset.json` snapshot.
    let xcheck = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import bisect, calendar, datetime as dt, json, sys

src = json.load(open(sys.argv[1], encoding="utf-8"))
vec = json.load(open(sys.argv[2], encoding="utf-8"))

def posix_mrule_utc(year, rule, prev_off):
    m, w, wd, secs = rule["month"], rule["week"], rule["weekday"], rule["secs"]
    first_wd_mon0, dim = calendar.monthrange(year, m)
    dow1 = (first_wd_mon0 + 1) % 7  # Sun=0
    delta = (wd - dow1) % 7
    dom = 1 + delta + (w - 1) * 7
    if w == 5 and dom > dim:
        dom -= 7
    day_epoch = calendar.timegm((year, m, dom, 0, 0, 0, 0, 0, 0))
    return day_epoch + secs - prev_off

EPOCH_UTC = dt.datetime(1970, 1, 1, tzinfo=dt.timezone.utc)

def independent_lookup(zone_id, t_secs):
    canon = src["aliases"].get(zone_id, zone_id)
    z = src["zones"][canon]
    times = [row[0] for row in z["transitions"]]
    tidxs = [row[1] for row in z["transitions"]]
    types = z["types"]
    if not times or t_secs < times[0]:
        ty = types[0]
    else:
        i = bisect.bisect_right(times, t_secs) - 1
        if i + 1 < len(times) or not z["posix"]["has_dst"]:
            ty = types[tidxs[i]]
        else:
            pr = z["posix"]
            base_yr = (EPOCH_UTC + dt.timedelta(seconds=t_secs)).year
            last_t = times[-1]
            cands = [(last_t, types[tidxs[-1]])]
            for yr in (base_yr - 1, base_yr, base_yr + 1):
                ts = posix_mrule_utc(yr, pr["start"], pr["std_offset_secs"])
                te = posix_mrule_utc(yr, pr["end"], pr["dst_offset_secs"])
                if ts > last_t:
                    cands.append((ts, {"offset_secs": pr["dst_offset_secs"], "is_dst": True, "abbr": pr["dst_abbr"]}))
                if te > last_t:
                    cands.append((te, {"offset_secs": pr["std_offset_secs"], "is_dst": False, "abbr": pr["std_abbr"]}))
            cands.sort(key=lambda x: x[0])
            ty = cands[0][1]
            for ct, cty in cands:
                if ct <= t_secs:
                    ty = cty
    loc = EPOCH_UTC + dt.timedelta(seconds=t_secs + ty["offset_secs"])
    return {
        "year": loc.year, "month": loc.month, "day": loc.day,
        "hour": loc.hour, "minute": loc.minute, "second": loc.second,
        "offset_secs": ty["offset_secs"], "is_dst": ty["is_dst"], "abbr": ty["abbr"],
    }

for tc in vec["transition_cases"]:
    for key in ("before", "at", "after"):
        exp = tc[key]
        got = independent_lookup(tc["zone"], exp["secs"])
        for f in ("year", "month", "day", "hour", "minute", "second", "offset_secs", "is_dst", "abbr"):
            assert got[f] == exp[f], f"{tc['id']}.{key}.{f}: {got[f]!r} != {exp[f]!r}"

for sc in vec["steady_cases"]:
    got = independent_lookup(sc["zone"], sc["secs"])
    for f in ("year", "month", "day", "hour", "minute", "second", "offset_secs", "is_dst", "abbr"):
        assert got[f] == sc[f], f"{sc['id']}.{f}: {got[f]!r} != {sc[f]!r}"

for oc in vec["overlap_cases"]:
    for key in ("earlier", "later"):
        exp = oc[key]
        got = independent_lookup(oc["zone"], exp["secs"])
        for f in ("year", "month", "day", "hour", "minute", "second", "offset_secs", "is_dst", "abbr"):
            assert got[f] == exp[f], f"{oc['id']}.{key}.{f}: {got[f]!r} != {exp[f]!r}"
"#,
        )
        .arg(&source_path)
        .arg(&vectors_path)
        .output()
        .expect("run independent pinned tzdb cross-check");
    assert!(
        xcheck.status.success(),
        "independent pinned tzdb cross-check failed: {}",
        String::from_utf8_lossy(&xcheck.stderr)
    );

    // 2. Generate a Trout test driver from tzdb-2026e-v1-vectors.json covering all
    //    transitions (before/at/after), steady instants, overlaps, gaps, aliases,
    //    nanosecond precision, and explicit-offset round-trips.
    let scratch = NativeScratch::create().expect("scratch");
    let driver = scratch.join("test_tz_vectors.tr");
    let gen_out = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import json, sys

vec = json.load(open(sys.argv[1], encoding="utf-8"))
out_path = sys.argv[2]

def tr_str(s):
    return '"' + s.replace('\\', '\\\\').replace('"', '\\"') + '"'

def tr_bool(b):
    return "true" if b else "false"

lines = [
    "use std::i18n::tz",
    "use std::i18n::tz_data",
    "use std::time",
    "",
    "fn load_prov() -> tz::TzProvider {",
    "    let b = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {",
    "        Ok(v) => v,",
    "        Err(_) => { assert(false); return tz::tz_provider_disabled() },",
    "    }",
    "    tz::tz_provider(b)",
    "}",
    "",
    "fn check_instant_and_roundtrip(prov: tz::TzProvider, zone: Str, secs: i64, nanos: u32, y: i32, mo: u8, d: u8, h: u8, mi: u8, s: u8, off: i32, is_dst: bool, abbr: Str) {",
    "    let inst = time::SystemTime { secs: secs, nanos: nanos }",
    "    let zi = match tz::resolve_instant(prov, zone, inst) {",
    "        Ok(v) => v,",
    "        Err(_) => { assert(false); return },",
    "    }",
    "    assert_eq(zi.instant.secs, secs)",
    "    assert_eq(zi.instant.nanos as i64, nanos as i64)",
    "    assert_eq(zi.date.year as i64, y as i64)",
    "    assert_eq(zi.date.month as i64, mo as i64)",
    "    assert_eq(zi.date.day as i64, d as i64)",
    "    assert_eq(zi.time.hour as i64, h as i64)",
    "    assert_eq(zi.time.minute as i64, mi as i64)",
    "    assert_eq(zi.time.second as i64, s as i64)",
    "    assert_eq(zi.time.nanos as i64, nanos as i64)",
    "    assert_eq(zi.offset_secs as i64, off as i64)",
    "    assert_eq(zi.is_dst, is_dst)",
    "    assert_eq(zi.abbr, abbr)",
    "    // Lossless round-trip with explicit offset choice (works even inside overlaps!).",
    "    let loc = tz::LocalDateTime { date: zi.date, time: zi.time }",
    "    let rt = match tz::resolve_local_with_offset(prov, zone, loc, off) {",
    "        Ok(v) => v,",
    "        Err(_) => { assert(false); return },",
    "    }",
    "    assert_eq(rt.instant.secs, secs)",
    "    assert_eq(rt.instant.nanos as i64, nanos as i64)",
    "    assert_eq(rt.offset_secs as i64, off as i64)",
    "    // Wrong offset (+2h away, never valid in any 15m/30m/60m overlap) must be rejected with TzOffsetMismatch.",
    "    assert(match tz::resolve_local_with_offset(prov, zone, loc, off + 7200) {",
    "        Err(tz::TzOffsetMismatch) => true,",
    "        _ => false,",
    "    })",
    "    // Seamless std::time::to_unix round-trip via tz::to_datetime.",
    "    let dt_val = tz::to_datetime(zi)",
    "    let ux = match time::to_unix(dt_val) {",
    "        Some(v) => v,",
    "        None => { assert(false); return },",
    "    }",
    "    assert_eq(ux.secs, secs)",
    "    assert_eq(ux.nanos as i64, nanos as i64)",
    "}",
    "",
    "@test",
    "fn all_pinned_transitions_and_steady_instants_match_and_roundtrip() {",
    "    let prov = load_prov()",
]

for tc in vec["transition_cases"]:
    for key, ns in (("before", 987654321), ("at", 0), ("after", 123456789)):
        e = tc[key]
        lines.append(
            f"    check_instant_and_roundtrip(prov, {tr_str(tc['zone'])}, {e['secs']}, {ns} as u32, "
            f"{e['year']} as i32, {e['month']} as u8, {e['day']} as u8, "
            f"{e['hour']} as u8, {e['minute']} as u8, {e['second']} as u8, "
            f"{e['offset_secs']} as i32, {tr_bool(e['is_dst'])}, {tr_str(e['abbr'])})"
        )

for sc in vec["steady_cases"]:
    lines.append(
        f"    check_instant_and_roundtrip(prov, {tr_str(sc['zone'])}, {sc['secs']}, 500000000 as u32, "
        f"{sc['year']} as i32, {sc['month']} as u8, {sc['day']} as u8, "
        f"{sc['hour']} as u8, {sc['minute']} as u8, {sc['second']} as u8, "
        f"{sc['offset_secs']} as i32, {tr_bool(sc['is_dst'])}, {tr_str(sc['abbr'])})"
    )

lines.extend([
    "}",
    "",
    "@test",
    "fn all_pinned_overlaps_gaps_disambiguation_and_aliases_match() {",
    "    let prov = load_prov()",
])

for oc in vec["overlap_cases"]:
    loc = oc["local"]
    ea = oc["earlier"]
    la = oc["later"]
    lines.extend([
        "    {",
        f"        let ld = tz::LocalDateTime {{ date: time::Date {{ year: {loc['year']} as i32, month: {loc['month']} as u8, day: {loc['day']} as u8 }}, time: time::TimeOfDay {{ hour: {loc['hour']} as u8, minute: {loc['minute']} as u8, second: {loc['second']} as u8, nanos: 250000000 as u32 }} }}",
        f"        match tz::resolve_local(prov, {tr_str(oc['zone'])}, ld) {{",
        "            Ok(tz::LocalAmbiguous(early, late)) => {",
        "                assert(early.instant.secs < late.instant.secs)",
        f"                assert_eq(early.instant.secs, {ea['secs']})",
        f"                assert_eq(early.offset_secs as i64, {ea['offset_secs']})",
        f"                assert_eq(early.abbr, {tr_str(ea['abbr'])})",
        f"                assert_eq(late.instant.secs, {la['secs']})",
        f"                assert_eq(late.offset_secs as i64, {la['offset_secs']})",
        f"                assert_eq(late.abbr, {tr_str(la['abbr'])})",
        "                assert_eq(early.instant.nanos as i64, 250000000)",
        "                assert_eq(late.instant.nanos as i64, 250000000)",
        "            },",
        "            _ => assert(false),",
        "        }",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(oc['zone'])}, ld, tz::DisambiguateReject) {{ Err(tz::TzAmbiguousLocalTime) => true, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(oc['zone'])}, ld, tz::DisambiguateCompatible) {{ Ok(z) => z.instant.secs == {ea['secs']}, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(oc['zone'])}, ld, tz::DisambiguateEarlier) {{ Ok(z) => z.instant.secs == {ea['secs']}, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(oc['zone'])}, ld, tz::DisambiguateLater) {{ Ok(z) => z.instant.secs == {la['secs']}, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(oc['zone'])}, ld, tz::DisambiguateNextValid) {{ Ok(z) => z.instant.secs == {la['secs']}, _ => false }})",
        "    }",
    ])

for gc in vec["gap_cases"]:
    loc = gc["local"]
    lines.extend([
        "    {",
        f"        let ld = tz::LocalDateTime {{ date: time::Date {{ year: {loc['year']} as i32, month: {loc['month']} as u8, day: {loc['day']} as u8 }}, time: time::TimeOfDay {{ hour: {loc['hour']} as u8, minute: {loc['minute']} as u8, second: {loc['second']} as u8, nanos: 111 as u32 }} }}",
        f"        match tz::resolve_local(prov, {tr_str(gc['zone'])}, ld) {{",
        "            Ok(tz::LocalNonexistent(gap)) => {",
        f"                assert_eq(gap.transition_instant.secs, {gc['transition_secs']})",
        f"                assert_eq(gap.before_offset_secs as i64, {gc['before_offset_secs']})",
        f"                assert_eq(gap.after_offset_secs as i64, {gc['after_offset_secs']})",
        f"                assert_eq(gap.gap_secs as i64, {gc['gap_secs']})",
        "            },",
        "            _ => assert(false),",
        "        }",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(gc['zone'])}, ld, tz::DisambiguateReject) {{ Err(tz::TzNonexistentLocalTime) => true, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(gc['zone'])}, ld, tz::DisambiguateCompatible) {{ Ok(z) => z.instant.secs == {gc['compatible_secs']} && z.instant.nanos == 111, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(gc['zone'])}, ld, tz::DisambiguateLater) {{ Ok(z) => z.instant.secs == {gc['compatible_secs']} && z.instant.nanos == 111, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(gc['zone'])}, ld, tz::DisambiguateEarlier) {{ Ok(z) => z.instant.secs == {gc['earlier_secs']} && z.instant.nanos == 111, _ => false }})",
        f"        assert(match tz::disambiguate_local(prov, {tr_str(gc['zone'])}, ld, tz::DisambiguateNextValid) {{ Ok(z) => z.instant.secs == {gc['transition_secs']} && z.instant.nanos == 0, _ => false }})",
        "    }",
    ])

for ac in vec["alias_cases"]:
    lines.extend([
        "    {",
        f"        let info = match tz::resolve_zone_id(prov, {tr_str(ac['alias'])}) {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}",
        f"        assert_eq(info.canonical_id, {tr_str(ac['canonical'])})",
        "        assert(info.is_alias)",
        f"        let z_alias = match tz::resolve_instant(prov, {tr_str(ac['alias'])}, time::SystemTime {{ secs: 1741514400, nanos: 0 }}) {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}",
        f"        let z_canon = match tz::resolve_instant(prov, {tr_str(ac['canonical'])}, time::SystemTime {{ secs: 1741514400, nanos: 0 }}) {{ Ok(v) => v, Err(_) => {{ assert(false); return }} }}",
        "        assert_eq(z_alias.canonical_zone, z_canon.canonical_zone)",
        "        assert_eq(z_alias.offset_secs as i64, z_canon.offset_secs as i64)",
        "        assert_eq(z_alias.abbr, z_canon.abbr)",
        "    }",
    ])

lines.append("}")
open(out_path, "w", encoding="utf-8").write("\n".join(lines) + "\n")
"#,
        )
        .arg(&vectors_path)
        .arg(&driver)
        .output()
        .expect("generate tz vector driver");
    assert!(
        gen_out.status.success(),
        "failed to generate tz driver: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    // 3. Execute on Cranelift under conflicting host TZ values and on LLVM release.
    for (args, host_tz) in [
        (vec!["test", "--backend", "cranelift"], "UTC"),
        (vec!["test", "--backend", "cranelift"], "America/New_York"),
        (vec!["test", "--backend", "cranelift"], "Asia/Tokyo"),
        (vec!["test", "--release"], "Pacific/Auckland"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TZ", host_tz)
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run tz vector test");
        assert!(
            out.status.success(),
            "tz vector test failed ({args:?}, TZ={host_tz}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn tz_errors_minimal_subset_wasm_and_no_use_zero_retention_plus_std_time_unchanged() {
    let root = repo_root();
    let generator = root.join("ci/generate-tzdb-data.py");
    let scratch = NativeScratch::create().expect("scratch");

    // Generate a minimal 2-zone Trout module (UTC + Asia/Kathmandu only).
    let min_mod = scratch.join("min_tz_data.tr");
    let gen_min = Command::new("python3")
        .arg(&generator)
        .args(["--zones", "UTC,Asia/Kathmandu", "--emit-trout"])
        .arg(&min_mod)
        .output()
        .expect("gen minimal tz_data");
    assert!(gen_min.status.success());

    let driver = scratch.join("test_tz_errors.tr");
    fs::write(
        &driver,
        r#"
use min_tz_data
use std::i18n::tz
use std::i18n::tz_data
use std::time

@test
fn malformed_truncated_incompatible_out_of_range_and_minimal_subset_fail_closed() {
    let raw = tz_data::default_tz_bundle_raw()

    // 1. Empty / missing bundle -> TzMissingData.
    assert(match tz::load_bundle("") { Err(tz::TzMissingData) => true, _ => false })

    // 2. Truncated bundle -> TzMissingData.
    let trunc = match core::view(raw, 0, raw.len - 12) { Some(v) => v, None => "" }
    assert(match tz::load_bundle(trunc) { Err(tz::TzMissingData) => true, _ => false })

    // 3. Wrong magic -> TzMalformedData.
    assert(match tz::load_bundle("BADTZ|1|0|2026e|1900|2100|0|0|0|0|cbf29ce484222325\n") {
        Err(tz::TzMalformedData) => true,
        _ => false,
    })

    // 4. Incompatible schema major -> TzIncompatibleSchema.
    assert(match tz::load_bundle("TRTZ1|2|0|2026e|1900|2100|0|0|0|0|cbf29ce484222325\n") {
        Err(tz::TzIncompatibleSchema) => true,
        _ => false,
    })

    // 5. Corrupted checksum -> TzMalformedData.
    assert(match tz::load_bundle("TRTZ1|1|0|2026e|1900|2100|0|0|0|1|0000000000000000\n\n") {
        Err(tz::TzMalformedData) => true,
        _ => false,
    })

    // 6. Disabled provider fails closed.
    let dis = tz::tz_provider_disabled()
    assert(match tz::resolve_instant(dis, "UTC", time::SystemTime { secs: 0, nanos: 0 }) {
        Err(tz::TzDisabled) => true,
        _ => false,
    })

    // 7. Unknown zone, invalid zone syntax, out-of-range year, invalid civil date/time.
    let bundle = match tz::load_bundle(raw) { Ok(b) => b, Err(_) => { assert(false); return } }
    let prov = tz::tz_provider(bundle)
    assert(match tz::resolve_zone_id(prov, "Mars/Olympus_Mons") { Err(tz::TzUnknownZone) => true, _ => false })
    assert(match tz::resolve_zone_id(prov, "") { Err(tz::TzInvalidZoneId) => true, _ => false })
    assert(match tz::resolve_zone_id(prov, "../etc/passwd") { Err(tz::TzInvalidZoneId) => true, _ => false })

    // Out-of-range UTC instants (before 1900-01-01 and after 2100-12-31).
    assert(match tz::resolve_instant(prov, "UTC", time::SystemTime { secs: -2208988801, nanos: 0 }) {
        Err(tz::TzOutOfRange) => true,
        _ => false,
    })
    assert(match tz::resolve_instant(prov, "UTC", time::SystemTime { secs: 4133980800, nanos: 0 }) {
        Err(tz::TzOutOfRange) => true,
        _ => false,
    })

    // Out-of-range local years (1899 and 2101).
    let loc_1899 = tz::LocalDateTime { date: time::Date { year: 1899 as i32, month: 12 as u8, day: 31 as u8 }, time: time::TimeOfDay { hour: 23 as u8, minute: 0 as u8, second: 0 as u8, nanos: 0 as u32 } }
    assert(match tz::resolve_local(prov, "UTC", loc_1899) { Ok(tz::LocalOutOfRange) => true, _ => false })
    assert(match tz::disambiguate_local(prov, "UTC", loc_1899, tz::DisambiguateCompatible) { Err(tz::TzOutOfRange) => true, _ => false })
    let loc_2101 = tz::LocalDateTime { date: time::Date { year: 2101 as i32, month: 1 as u8, day: 1 as u8 }, time: time::TimeOfDay { hour: 0 as u8, minute: 0 as u8, second: 0 as u8, nanos: 0 as u32 } }
    assert(match tz::resolve_local(prov, "UTC", loc_2101) { Ok(tz::LocalOutOfRange) => true, _ => false })

    // Invalid civil date (2025-02-29) and invalid hour/second/nanos -> TzInvalidDateTime.
    let bad_feb = tz::LocalDateTime { date: time::Date { year: 2025 as i32, month: 2 as u8, day: 29 as u8 }, time: time::TimeOfDay { hour: 12 as u8, minute: 0 as u8, second: 0 as u8, nanos: 0 as u32 } }
    assert(match tz::resolve_local(prov, "UTC", bad_feb) { Err(tz::TzInvalidDateTime) => true, _ => false })
    let bad_hr = tz::LocalDateTime { date: time::Date { year: 2025 as i32, month: 3 as u8, day: 1 as u8 }, time: time::TimeOfDay { hour: 24 as u8, minute: 0 as u8, second: 0 as u8, nanos: 0 as u32 } }
    assert(match tz::resolve_local(prov, "UTC", bad_hr) { Err(tz::TzInvalidDateTime) => true, _ => false })
    let bad_ns = tz::LocalDateTime { date: time::Date { year: 2025 as i32, month: 3 as u8, day: 1 as u8 }, time: time::TimeOfDay { hour: 12 as u8, minute: 0 as u8, second: 0 as u8, nanos: 1000000000 as u32 } }
    assert(match tz::resolve_local(prov, "UTC", bad_ns) { Err(tz::TzInvalidDateTime) => true, _ => false })

    // 8. Minimal 2-zone subset loads cleanly and excludes unused zones.
    let min_b = match tz::load_bundle(min_tz_data::default_tz_bundle_raw()) { Ok(b) => b, Err(_) => { assert(false); return } }
    assert_eq(min_b.zone_count, 2)
    let min_p = tz::tz_provider(min_b)
    assert(tz::has_zone(min_p, "UTC"))
    assert(tz::has_zone(min_p, "Etc/UTC"))
    assert(tz::has_zone(min_p, "Asia/Kathmandu"))
    assert(tz::has_zone(min_p, "Asia/Katmandu"))
    assert(!tz::has_zone(min_p, "America/Los_Angeles"))
    assert(!tz::has_zone(min_p, "US/Pacific"))
    assert(match tz::resolve_instant(min_p, "America/Los_Angeles", time::SystemTime { secs: 1741514400, nanos: 0 }) {
        Err(tz::TzUnknownZone) => true,
        _ => false,
    })

    // 9. RFC 3339 interoperability via tz::to_datetime.
    pool p = StackPool::fixed(4096)
    let kt = match tz::resolve_instant(prov, "Asia/Kathmandu", time::SystemTime { secs: 1740000000, nanos: 0 }) {
        Ok(z) => z,
        Err(_) => { assert(false); return },
    }
    let rfc = match time::format_rfc3339(mut p, tz::to_datetime(kt)) {
        Ok(s) => s,
        Err(_) => { assert(false); return },
    }
    assert_eq(rfc, "2025-02-20T03:05:00+05:45")
}
"#,
    )
    .expect("write test_tz_errors.tr");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run tz error test");
        assert!(
            out.status.success(),
            "tz error test failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Verify existing std/time.tr civil time, UTC conversions, and RFC 3339 tests pass unchanged.
    let std_time = root.join("std/time.tr");
    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&std_time)
            .output()
            .expect("run std/time.tr tests");
        assert!(
            out.status.success(),
            "std/time.tr failed ({args:?}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Verify zero retained tzdb symbols/payload in a no-use binary importing std::time + std::i18n.
    let no_use_tr = scratch.join("no_use_tz.tr");
    let no_use_bin = scratch.join("no_use_tz");
    fs::write(
        &no_use_tr,
        r#"
use std::i18n
use std::time

fn main() -> i64 {
    let dt = match time::from_unix_utc(time::SystemTime { secs: 0, nanos: 0 }) {
        Some(d) => d,
        None => return 1,
    }
    let parsed = match i18n::parse_tag("en-US") {
        Ok(t) => t,
        Err(_) => return 2,
    }
    if dt.date.year == 1970 && parsed.language == "en" {
        0
    } else {
        3
    }
}
"#,
    )
    .expect("write no_use_tz.tr");

    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--emit-ir", "-o"])
        .arg(&no_use_bin)
        .arg(&no_use_tr)
        .output()
        .expect("build no_use_tz --emit-ir");
    assert!(
        ir_out.status.success(),
        "no_use_tz build failed: {}",
        String::from_utf8_lossy(&ir_out.stderr)
    );
    let ir_text = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir_text.contains("std__i18n__tz") && !ir_text.contains("TRTZ1"),
        "no-use binary must retain zero std::i18n::tz or TRTZ1 symbols"
    );

    // Verify freestanding wasm32-unknown-unknown compiles and runs pure std::i18n::tz!
    if wasm_support::available(trout_check::TargetProfile::WASM32_UNKNOWN) {
        let wasm_tr = scratch.join("tz_wasm.tr");
        fs::write(
            &wasm_tr,
            r#"
use std::i18n::tz
use std::i18n::tz_data
use std::time

fn main() -> i64 {
    let b = match tz::load_bundle(tz_data::default_tz_bundle_raw()) {
        Ok(v) => v,
        Err(_) => return 1,
    }
    let p = tz::tz_provider(b)
    // Australia/Lord_Howe 2025-04-06 01:45 half-hour overlap -> 2 candidates (+11:00 then +10:30)
    let loc = tz::LocalDateTime { date: time::Date { year: 2025 as i32, month: 4 as u8, day: 6 as u8 }, time: time::TimeOfDay { hour: 1 as u8, minute: 45 as u8, second: 0 as u8, nanos: 0 as u32 } }
    match tz::resolve_local(p, "Australia/LHI", loc) {
        Ok(tz::LocalAmbiguous(e, l)) => {
            if e.offset_secs == 39600 && l.offset_secs == 37800 && e.instant.secs + 1800 == l.instant.secs {
                0
            } else {
                2
            }
        },
        _ => 3,
    }
}
"#,
        )
        .expect("write tz_wasm.tr");

        let run_wasm = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["run", "--target", "wasm32-unknown-unknown", "--json"])
            .arg(&wasm_tr)
            .output()
            .expect("run freestanding wasm32 tz_wasm");
        assert!(
            run_wasm.status.success(),
            "freestanding wasm32 tz_wasm failed: stdout={} stderr={}",
            String::from_utf8_lossy(&run_wasm.stdout),
            String::from_utf8_lossy(&run_wasm.stderr)
        );
        let out_json = String::from_utf8_lossy(&run_wasm.stdout);
        assert!(
            out_json.contains("\"exit_code\": 0") || out_json.contains("\"exit_code\":0"),
            "expected exit_code 0 from freestanding wasm32 tz_wasm, got: {out_json}"
        );
    }
}
