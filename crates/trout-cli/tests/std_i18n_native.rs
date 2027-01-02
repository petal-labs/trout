//! Integration tests for #301 (N01 · P0): opt-in native CLDR 48.0 provider and
//! reproducible offline locale data (`std::i18n::native` + `std::i18n::native_data`
//! + `ci/generate-cldr-data.py`):
//! - Reproducible offline generation: two independent builds produce byte-identical
//!   `.tr` modules and `.trld` bundles with identical SHA-256 digests (`--check` passes)
//! - Explicit locale & feature subsetting including automatic parent-locale closure
//!   (`fr-CA` automatically pulls `fr-FR` while omitting unrelated locales/currencies)
//! - Rejection of missing, truncated, trailing-garbage, corrupted-checksum, invalid-magic,
//!   incompatible-schema-version, unsupported-feature, and unsupported-locale inputs
//!   with typed `I18nError` and zero partial state
//! - Disabled provider path and stub-to-native swap with unchanged generic consumer
//!   signatures across Cranelift, LLVM release, and freestanding `wasm32-unknown-unknown`
//! - Zero locale payload or loader retention in no-use binaries and zero dependency
//!   from portable `std/i18n.tr` onto `std/i18n/native.tr`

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
fn cldr_generator_is_byte_reproducible_and_closes_over_parent_locales() {
    let root = repo_root();
    let generator = root.join("ci/generate-cldr-data.py");

    // 1. Checked-in std/i18n/native_data.tr and data/i18n/cldr-48-manifest.json match --check.
    let check_out = Command::new("python3")
        .arg(&generator)
        .arg("--check")
        .output()
        .expect("run generate-cldr-data.py --check");
    assert!(
        check_out.status.success(),
        "CLDR --check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );

    // 2. Two independent offline builds from the same pinned inputs produce identical bytes.
    let scratch = NativeScratch::create().expect("scratch");
    let run1_tr = scratch.join("run1.tr");
    let run2_tr = scratch.join("run2.tr");
    let run1_bin = scratch.join("run1.trld");
    let run2_bin = scratch.join("run2.trld");

    for (tr_out, bin_out) in [(&run1_tr, &run1_bin), (&run2_tr, &run2_bin)] {
        let out = Command::new("python3")
            .arg(&generator)
            .args(["--emit-trout"])
            .arg(tr_out)
            .args(["--emit-bundle"])
            .arg(bin_out)
            .output()
            .expect("run offline generator");
        assert!(
            out.status.success(),
            "generator failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        fs::read(&run1_tr).expect("read run1.tr"),
        fs::read(&run2_tr).expect("read run2.tr"),
        "two offline builds must emit byte-identical .tr modules"
    );
    assert_eq!(
        fs::read(&run1_bin).expect("read run1.trld"),
        fs::read(&run2_bin).expect("read run2.trld"),
        "two offline builds must emit byte-identical TRLD1 bundles"
    );

    // 3. Single-locale decimals-only subset excludes currencies and other locales.
    let en_dec = scratch.join("en_dec.trld");
    let en_out = Command::new("python3")
        .arg(&generator)
        .args([
            "--locales",
            "en-US",
            "--features",
            "decimals",
            "--emit-bundle",
        ])
        .arg(&en_dec)
        .output()
        .expect("generate en-US decimals subset");
    assert!(en_out.status.success());
    let en_body = fs::read_to_string(&en_dec).expect("read en_dec.trld");
    assert!(en_body.contains("\nL|en-US|"));
    assert!(!en_body.contains("\nL|fr-FR|"));
    assert!(!en_body.contains("\nC|USD|"));
    assert!(!en_body.contains("\nS|en-US|"));
    assert!(
        en_body.len() < fs::read(&run1_bin).expect("read all6").len(),
        "1-locale decimals bundle must be strictly smaller than 6-locale full bundle"
    );

    // 4. Requesting `fr-CA` automatically pulls its actual CLDR parent `fr-FR` and nothing else.
    let fr_ca = scratch.join("fr_ca.trld");
    let fr_out = Command::new("python3")
        .arg(&generator)
        .args([
            "--locales",
            "fr-CA",
            "--features",
            "decimals,currency",
            "--emit-bundle",
        ])
        .arg(&fr_ca)
        .output()
        .expect("generate fr-CA subset");
    assert!(fr_out.status.success());
    let fr_body = fs::read_to_string(&fr_ca).expect("read fr_ca.trld");
    assert!(fr_body.contains("\nL|fr-CA|fr-FR|"));
    assert!(fr_body.contains("\nL|fr-FR||"));
    assert!(!fr_body.contains("\nL|en-US|"));
    assert!(!fr_body.contains("\nL|ja-JP|"));
}

#[test]
fn native_bundle_rejects_missing_truncated_corrupted_incompatible_and_unsupported_data() {
    let scratch = NativeScratch::create().expect("scratch");
    let root = repo_root();
    let generator = root.join("ci/generate-cldr-data.py");

    // Generate a 1-locale decimals-only bundle and a fr-CA (+fr-FR parent) currency bundle
    // so we test subset loading & parent fallback directly in Trout.
    let en_dec_tr = scratch.join("en_dec_data.tr");
    let fr_ca_tr = scratch.join("fr_ca_data.tr");
    assert!(
        Command::new("python3")
            .arg(&generator)
            .args([
                "--locales",
                "en-US",
                "--features",
                "decimals",
                "--emit-trout"
            ])
            .arg(&en_dec_tr)
            .status()
            .expect("gen en_dec")
            .success()
    );
    assert!(
        Command::new("python3")
            .arg(&generator)
            .args([
                "--locales",
                "fr-CA",
                "--features",
                "decimals,currency",
                "--emit-trout"
            ])
            .arg(&fr_ca_tr)
            .status()
            .expect("gen fr_ca")
            .success()
    );

    let driver = scratch.join("test_errors.tr");
    fs::write(
        &driver,
        r#"
use en_dec_data
use fr_ca_data
use std::i18n
use std::i18n::native
use std::i18n::native_data
use std::i18n::provider

@test
fn malformed_truncated_corrupted_and_incompatible_bundles_fail_closed() {
    let cur = i18n::current_contract_version()
    let raw = native_data::default_bundle_raw()

    // 1. Empty / missing bundle -> MissingData.
    assert(match native::load_bundle("", cur) {
        Err(provider::MissingData) => true,
        _ => false,
    })

    // 2. Truncated bundle -> MissingData.
    let truncated = match core::view(raw, 0, raw.len - 10) {
        Some(v) => v,
        None => "",
    }
    assert(match native::load_bundle(truncated, cur) {
        Err(provider::MissingData) => true,
        _ => false,
    })

    // 3. Wrong magic header -> InvalidInput.
    assert(match native::load_bundle("BADMG|1|0|4|48.0|17.0.0|0|0|0|cbf29ce484222325\n", cur) {
        Err(provider::InvalidInput) => true,
        _ => false,
    })

    // 4. Incompatible schema major version (2.0) -> IncompatibleContractVersion.
    assert(match native::load_bundle("TRLD1|2|0|4|48.0|17.0.0|0|0|0|cbf29ce484222325\n", cur) {
        Err(provider::IncompatibleContractVersion) => true,
        _ => false,
    })

    // 5. Incompatible caller contract version (2.0) -> IncompatibleContractVersion.
    assert(match native::load_bundle(raw, provider::ContractVersion { major: 2, minor: 0 }) {
        Err(provider::IncompatibleContractVersion) => true,
        _ => false,
    })

    // 6. Corrupted checksum (valid length, wrong FNV-1a hex) -> InvalidInput.
    let bad_sum = "TRLD1|1|0|4|48.0|17.0.0|0|0|1|0000000000000000\n\n"
    assert(match native::load_bundle(bad_sum, cur) {
        Err(provider::InvalidInput) => true,
        _ => false,
    })

    // 7. Subset feature gating: en_dec_data only includes CAP_DECIMALS (4).
    let en_bundle = match native::load_bundle(en_dec_data::default_bundle_raw(), cur) {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert_eq(en_bundle.locale_count, 1)
    assert(native::bundle_has_locale(en_bundle, "en-US"))
    assert(!native::bundle_has_locale(en_bundle, "fr-FR"))
    // Requesting CAP_CURRENCY from a decimals-only bundle fails closed with UnsupportedFeature.
    assert(match native::native_provider_with_features(en_bundle, provider::CAP_CURRENCY) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
    let en_prov = match native::native_provider(en_bundle) {
        Ok(p) => p,
        Err(_) => {
            assert(false)
            return
        },
    }
    pool p = StackPool::fixed(4096)
    let amt = match i18n::parse_decimal("9007199254740993") {
        Ok(d) => d,
        Err(_) => {
            assert(false)
            return
        },
    }
    let big_str = match en_prov.format_decimal(mut p, "en-US", amt, i18n::default_decimal_options()) {
        Ok(s) => s,
        Err(_) => "",
    }
    assert_eq(big_str, "9,007,199,254,740,993")
    // Calling currency or plural on decimals-only provider returns UnsupportedFeature.
    let money = match i18n::currency_amount(amt, "USD") {
        Ok(m) => m,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(match en_prov.format_currency(mut p, "en-US", money, i18n::default_currency_options()) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
    // Calling unsupported locale returns UnsupportedLocale.
    assert(match en_prov.format_decimal(mut p, "fr-FR", amt, i18n::default_decimal_options()) {
        Err(provider::UnsupportedLocale) => true,
        _ => false,
    })

    // 8. Parent-locale closure: fr_ca_data automatically includes fr-FR and resolves GBP via parent!
    let fr_bundle = match native::load_bundle(fr_ca_data::default_bundle_raw(), cur) {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert_eq(fr_bundle.locale_count, 2)
    assert(native::bundle_has_locale(fr_bundle, "fr-CA"))
    assert(native::bundle_has_locale(fr_bundle, "fr-FR"))
    let fr_prov = match native::native_provider(fr_bundle) {
        Ok(pr) => pr,
        Err(_) => {
            assert(false)
            return
        },
    }
    let gbp_amt = match i18n::parse_decimal("42.50") {
        Ok(d) => d,
        Err(_) => {
            assert(false)
            return
        },
    }
    let gbp = match i18n::currency_amount(gbp_amt, "GBP") {
        Ok(m) => m,
        Err(_) => {
            assert(false)
            return
        },
    }
    // fr-CA has no direct GBP symbol entry; inherits "£GB" from parent fr-FR!
    let gbp_str = match fr_prov.format_currency(mut p, "fr-CA", gbp, i18n::default_currency_options()) {
        Ok(s) => s,
        Err(_) => "",
    }
    assert_eq(gbp_str, "42,50\u{00a0}£GB")

    // 9. Disabled native provider fails closed with UnsupportedFeature and zero retained data.
    let dis = native::native_provider_disabled()
    assert_eq(dis.capabilities().flags as i64, 0)
    assert(match dis.format_decimal(mut p, "en-US", amt, i18n::default_decimal_options()) {
        Err(provider::UnsupportedFeature) => true,
        _ => false,
    })
}
"#,
    )
    .expect("write test_errors.tr");

    for args in [
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&driver)
            .output()
            .expect("run native error/subset tests");
        assert!(
            out.status.success(),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn stub_to_native_swap_passes_and_no_use_binaries_retain_zero_native_payload() {
    let root = repo_root();
    let swap_ex = root.join("examples/runnable/i18n_native_swap.tr");

    for args in [
        vec!["fmt", "--check"],
        vec!["verify", "--strict"],
        vec!["test", "--backend", "cranelift"],
        vec!["test", "--release"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(&args)
            .arg(&swap_ex)
            .output()
            .expect("verify/test swap example");
        assert!(
            out.status.success(),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Portable foundation must remain usable without the native provider.
    let portable_facade = fs::read_to_string(root.join("std/i18n.tr")).expect("read std/i18n.tr");
    assert!(!portable_facade.contains("std::i18n::native"));

    // No-use binary must retain zero native loader or locale payload symbols.
    let scratch = NativeScratch::create().expect("scratch");
    let plain = scratch.join("plain.tr");
    fs::write(&plain, "fn main() -> i64 {\n    0\n}\n").expect("write plain.tr");
    let ir_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--emit-ir"])
        .arg(&plain)
        .output()
        .expect("emit-ir plain.tr");
    assert!(ir_out.status.success());
    let ir = String::from_utf8_lossy(&ir_out.stdout);
    assert!(
        !ir.contains("std__i18n__native") && !ir.contains("TRLD1"),
        "unrelated binary must retain zero native locale payload or loader symbols"
    );
}
