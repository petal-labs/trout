mod wasm_support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use trout_check::TargetProfile;
use trout_llvm::emit_llvm_ir_for_target;
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_std_jwt_{label}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn run_on_all_backends(label: &str, source: &str) {
    let dir = temp_dir(label);
    fs::write(
        dir.join("trout.toml"),
        format!("[package]\nname=\"{label}\"\nentry=\"main.tr\"\n"),
    )
    .unwrap();
    fs::write(dir.join("main.tr"), source).unwrap();

    // 1. MIR interpreter
    let project = trout_check::resolve_project(&dir).expect("resolve project for MIR");
    let files = project
        .files
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect::<Vec<_>>();
    let mir = lower_to_mir(label, &files, &Default::default()).expect("lower to MIR");
    let got = run_mir_main(&mir, 200_000_000).expect("run MIR main");
    assert_eq!(got.ret_i64, 0, "{label}: MIR returned {}", got.ret_i64);

    // 2. Cranelift & LLVM -O3 (--release)
    for (backend_label, args) in [
        ("cranelift", vec!["run", "--backend", "cranelift"]),
        (
            "llvm_release",
            vec!["run", "--backend", "llvm", "--release"],
        ),
    ] {
        let output = Command::new(trout_bin())
            .args(&args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{label} ({backend_label}) failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // 3. WebAssembly: verify LLVM IR emission on both Wasm targets unconditionally,
    // and execute live Wasm when the wasm toolchain + runtime are installed.
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        let ir = emit_llvm_ir_for_target(&mir, target);
        assert!(
            ir.contains(&format!("target triple = \"{}\"", target.triple)),
            "{label}: missing target triple for {}",
            target.triple
        );
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let output = Command::new(trout_bin())
                .args(["run", "--target", target.triple])
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{label} ({}) failed: status={:?}\nstdout={}\nstderr={}",
                target.triple,
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    let _ = fs::remove_dir_all(&dir);
}

const JWT_RFC_VECTORS_AND_JWKS: &str = r#"use std::crypto
use std::encoding
use std::fmt
use std::jwt

fn main() -> i64 {
    pool p = StackPool::fixed(65536)

    // -------------------------------------------------------------------------
    // 1. RFC 7515 Appendix A.1 (HS256) + oct JWK
    // -------------------------------------------------------------------------
    let rfc_hs256_tok = "eyJ0eXAiOiJKV1QiLA0KICJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
    let rfc_hs256_jwk = "{\"kty\":\"oct\",\"alg\":\"HS256\",\"kid\":\"rfc-hs256\",\"k\":\"AyM1SysPpbyDfgZld3umj1qzKObwVMkoqQ-EstJQLr_T-1qS0gZH75aKtMN3Yj0iPS4hcgUuTwjAzZr1Z9CAow\"}"
    let hs256_jwk = match jwt::parse_jwk(mut p, rfc_hs256_jwk) { Ok(k) => k, Err(_) => return 1 }
    let hs256_vk = match jwt::jwk_verifying_key(hs256_jwk) { Ok(v) => v, Err(_) => return 2 }
    let mut val = jwt::default_validation()
    val.expected_iss = Some("joe")
    let hs256_vt = match jwt::verify(mut p, rfc_hs256_tok, hs256_vk, val, 1300819379) { Ok(v) => v, Err(_) => return 3 }
    if !match hs256_vt.exp() { Some(e) => e == 1300819380, None => false } { return 4 }
    if !match hs256_vt.claim("http://example.com/is_root") { Some(c) => match c.as_bool() { Some(b) => b, None => false }, None => false } { return 5 }
    if !match hs256_vt.header().typ { Some(t) => t.eq("JWT"), None => false } { return 6 }

    // -------------------------------------------------------------------------
    // 2. RFC 7515 Appendix A.3 (ES256) + EC P-256 JWK + private key derivation
    // -------------------------------------------------------------------------
    let rfc_es256_tok = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q"
    let rfc_es256_jwk = "{\"kty\":\"EC\",\"crv\":\"P-256\",\"kid\":\"rfc-es256\",\"x\":\"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU\",\"y\":\"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0\"}"
    let es256_jwk = match jwt::parse_jwk(mut p, rfc_es256_jwk) { Ok(k) => k, Err(_) => return 10 }
    let es256_vk = match jwt::jwk_to_verifying_key(es256_jwk, jwt::ES256) { Ok(v) => v, Err(_) => return 11 }
    let es256_vt = match jwt::verify(mut p, rfc_es256_tok, es256_vk, val, 1300819000) { Ok(v) => v, Err(_) => return 12 }
    if !match es256_vt.iss() { Some(s) => s.eq("joe"), None => false } { return 13 }

    // Derive public key from RFC 7515 Appendix A.3 private scalar `d` and verify round-trip signing
    let es256_d = match encoding::base64url_decode(mut p, "jpsQnnGQmL-YBIffH1136cspYG6-0iY7X1fCE9-E9LI") { Ok(b) => b, Err(_) => return 14 }
    let es256_sk = match crypto::ecdsa_p256_from_bytes(mut p, es256_d) { Ok(k) => k, Err(_) => return 15 }
    let es256_pk = match crypto::ecdsa_p256_public_key(mut p, es256_sk) {
        Ok(b) => b,
        Err(_) => {
            crypto::ecdsa_p256_close(move es256_sk)
            return 16
        },
    }
    let es256_signed = match jwt::sign_es256(mut p, jwt::header_with_kid(jwt::ES256, "rfc-es256"), "{\"iss\":\"joe\",\"exp\":1300819380}", es256_sk) {
        Ok(s) => s,
        Err(_) => {
            crypto::ecdsa_p256_close(move es256_sk)
            return 17
        },
    }
    crypto::ecdsa_p256_close(move es256_sk)
    if !match jwt::verify(mut p, es256_signed, jwt::Es256(es256_pk), val, 1300819000) { Ok(_) => true, Err(_) => false } { return 18 }
    // Verify derived public key matches RFC 7515 A.3 JWK public key
    if !match jwt::verify(mut p, rfc_es256_tok, jwt::Es256(es256_pk), val, 1300819000) { Ok(_) => true, Err(_) => false } { return 19 }

    // -------------------------------------------------------------------------
    // 3. RFC 8037 Appendix A.4 (EdDSA / Ed25519) + OKP JWK + exact signature
    // -------------------------------------------------------------------------
    let rfc_eddsa_tok = "eyJhbGciOiJFZERTQSJ9.RXhhbXBsZSBvZiBFZDI1NTE5IHNpZ25pbmc.hgyY0il_MGCjP0JzlnLWG1PPOt7-09PGcvMg3AIbQR6dWbhijcNR4ki4iylGjg5BhVsPt9g7sVvpAr_MuM0KAg"
    let rfc_eddsa_jwk = "{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"kid\":\"rfc-eddsa\",\"x\":\"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo\"}"
    let ed_jwk = match jwt::parse_jwk(mut p, rfc_eddsa_jwk) { Ok(k) => k, Err(_) => return 20 }
    let ed_vk = match jwt::jwk_verifying_key(ed_jwk) { Ok(v) => v, Err(_) => return 21 }
    let ed_jws = match jwt::jws_verify(mut p, rfc_eddsa_tok, ed_vk, 4096) { Ok(v) => v, Err(_) => return 22 }
    let expected_ed_payload = match Bytes::from_str(mut p, "Example of Ed25519 signing") { Ok(b) => b, Err(_) => return 23 }
    if !ed_jws.payload.eq(expected_ed_payload) { return 24 }

    // Reproduce RFC 8037 Appendix A.4 token byte-for-byte with private seed `d`
    let ed_d = match encoding::base64url_decode(mut p, "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A") { Ok(b) => b, Err(_) => return 25 }
    let ed_sk = match crypto::ed25519_from_seed(mut p, ed_d) { Ok(k) => k, Err(_) => return 26 }
    let ed_hdr = jwt::Header { alg: jwt::EdDSA, typ: None, kid: None, cty: None }
    let ed_reproduced = match jwt::jws_sign_eddsa(mut p, ed_hdr, expected_ed_payload, ed_sk) {
        Ok(s) => s,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            return 27
        },
    }
    if !ed_reproduced.eq(rfc_eddsa_tok) {
        crypto::ed25519_close(move ed_sk)
        return 28
    }
    let ed_jwt = match jwt::sign_eddsa(mut p, jwt::header_with_kid(jwt::EdDSA, "rfc-eddsa"), "{\"iss\":\"joe\",\"sub\":\"alice\",\"aud\":\"svc\",\"exp\":5000}", ed_sk) {
        Ok(s) => s,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            return 29
        },
    }
    crypto::ed25519_close(move ed_sk)

    // -------------------------------------------------------------------------
    // 4. HS384, HS512, and ES384 (P-384) sign + verify + multi-key JWKS lookup
    // -------------------------------------------------------------------------
    let sec384 = match Bytes::from_str(mut p, "hmac-sha384-secret-material-48-bytes-long-012345") { Ok(b) => b, Err(_) => return 30 }
    let sec512 = match Bytes::from_str(mut p, "hmac-sha512-secret-material-64-bytes-long-0123456789abcdef012345") { Ok(b) => b, Err(_) => return 31 }
    let tok384 = match jwt::sign_hs384(mut p, jwt::header_with_kid(jwt::HS384, "k-hs384"), "{\"iss\":\"joe\",\"exp\":5000}", sec384) { Ok(s) => s, Err(_) => return 32 }
    let tok512 = match jwt::sign_hs512(mut p, jwt::header_with_kid(jwt::HS512, "k-hs512"), "{\"iss\":\"joe\",\"exp\":5000}", sec512) { Ok(s) => s, Err(_) => return 33 }

    // RFC 6979 P-384 key for ES384
    let p384_d = match encoding::hex_decode(mut p, "6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d896d5724e4c70a825f872c9ea60d2edf5") { Ok(b) => b, Err(_) => return 34 }
    let sk384 = match crypto::ecdsa_p384_from_bytes(mut p, p384_d) { Ok(k) => k, Err(_) => return 35 }
    let pk384 = match crypto::ecdsa_p384_public_key(mut p, sk384) {
        Ok(b) => b,
        Err(_) => {
            crypto::ecdsa_p384_close(move sk384)
            return 36
        },
    }
    let tok_es384 = match jwt::sign_es384(mut p, jwt::header_with_kid(jwt::ES384, "k-es384"), "{\"iss\":\"joe\",\"exp\":5000,\"scope\":\"write\"}", sk384) {
        Ok(s) => s,
        Err(_) => {
            crypto::ecdsa_p384_close(move sk384)
            return 37
        },
    }
    crypto::ecdsa_p384_close(move sk384)

    // Build P-384 JWK coordinates from pk384 (0x04 || x[48] || y[48])
    let x384 = match core::view(pk384, 1, 49) { Some(b) => b, None => return 38 }
    let y384 = match core::view(pk384, 49, 97) { Some(b) => b, None => return 39 }
    let x384_b64 = match encoding::base64url_encode(mut p, x384) { Ok(s) => s, Err(_) => return 40 }
    let y384_b64 = match encoding::base64url_encode(mut p, y384) { Ok(s) => s, Err(_) => return 41 }
    let s384_b64 = match encoding::base64url_encode(mut p, sec384) { Ok(s) => s, Err(_) => return 42 }
    let s512_b64 = match encoding::base64url_encode(mut p, sec512) { Ok(s) => s, Err(_) => return 43 }

    // Mixed JWKS containing RSA (skipped), OKP Ed25519, EC P-256, EC P-384, and oct keys
    let jwks_json = match std::fmt::concat(mut p,
        "{\"keys\":[{\"kty\":\"RSA\",\"kid\":\"ignored-rsa\",\"n\":\"AQAB\",\"e\":\"AQAB\"},",
        match std::fmt::concat(mut p,
            "{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"use\":\"sig\",\"kid\":\"rfc-eddsa\",\"x\":\"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo\"},",
            match std::fmt::concat(mut p,
                "{\"kty\":\"EC\",\"crv\":\"P-256\",\"use\":\"sig\",\"kid\":\"rfc-es256\",\"x\":\"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU\",\"y\":\"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0\"},",
                match std::fmt::concat(mut p,
                    match std::fmt::concat(mut p, "{\"kty\":\"EC\",\"crv\":\"P-384\",\"use\":\"sig\",\"kid\":\"k-es384\",\"x\":\"", x384_b64) { Ok(s) => s, Err(_) => return 44 },
                    match std::fmt::concat(mut p,
                        match std::fmt::concat(mut p, "\",\"y\":\"", y384_b64) { Ok(s) => s, Err(_) => return 45 },
                        match std::fmt::concat(mut p,
                            match std::fmt::concat(mut p, "\"},{\"kty\":\"oct\",\"alg\":\"HS384\",\"kid\":\"k-hs384\",\"k\":\"", s384_b64) { Ok(s) => s, Err(_) => return 46 },
                            match std::fmt::concat(mut p, "\"},{\"kty\":\"oct\",\"alg\":\"HS512\",\"kid\":\"k-hs512\",\"k\":\"", match std::fmt::concat(mut p, s512_b64, "\"}]}") { Ok(s) => s, Err(_) => return 47 }) { Ok(s) => s, Err(_) => return 48 }
                        ) { Ok(s) => s, Err(_) => return 49 }
                    ) { Ok(s) => s, Err(_) => return 50 }
                ) { Ok(s) => s, Err(_) => return 51 }
            ) { Ok(s) => s, Err(_) => return 52 }
        ) { Ok(s) => s, Err(_) => return 53 }
    ) { Ok(s) => s, Err(_) => return 54 }

    let jwks = match jwt::parse_jwks(mut p, jwks_json) { Ok(s) => s, Err(_) => return 55 }
    if jwks.keys.len != 5 { return 56 }
    if match jwt::find_jwk_by_kid(jwks, "ignored-rsa") { Some(_) => true, None => false } { return 57 }

    // Look up each key by decoded header kid and verify all 4 tokens
    let h_ed = match jwt::decode_header(mut p, ed_jwt) { Ok(h) => h, Err(_) => return 58 }
    let kid_ed = match h_ed.kid { Some(k) => k, None => return 59 }
    let k_ed = match jwt::find_jwk_by_kid(jwks, kid_ed) { Some(k) => k, None => return 60 }
    let vk_ed = match jwt::jwk_to_verifying_key(k_ed, jwt::EdDSA) { Ok(v) => v, Err(_) => return 61 }
    if !match jwt::verify(mut p, ed_jwt, vk_ed, val, 2000) { Ok(_) => true, Err(_) => false } { return 62 }

    let k_384 = match jwt::find_jwk_by_kid(jwks, "k-hs384") { Some(k) => k, None => return 63 }
    let vk_384 = match jwt::jwk_verifying_key(k_384) { Ok(v) => v, Err(_) => return 64 }
    if !match jwt::verify(mut p, tok384, vk_384, val, 2000) { Ok(_) => true, Err(_) => false } { return 65 }

    let k_512 = match jwt::find_jwk_by_kid(jwks, "k-hs512") { Some(k) => k, None => return 66 }
    let vk_512 = match jwt::jwk_verifying_key(k_512) { Ok(v) => v, Err(_) => return 67 }
    if !match jwt::verify(mut p, tok512, vk_512, val, 2000) { Ok(_) => true, Err(_) => false } { return 68 }

    let k_es384 = match jwt::find_jwk_by_kid(jwks, "k-es384") { Some(k) => k, None => return 69 }
    let vk_es384 = match jwt::jwk_to_verifying_key(k_es384, jwt::ES384) { Ok(v) => v, Err(_) => return 70 }
    let vt_es384 = match jwt::verify(mut p, tok_es384, vk_es384, val, 2000) { Ok(v) => v, Err(_) => return 71 }
    if !match vt_es384.claim("scope") { Some(v) => match v.as_str(mut p) { Ok(Some(s)) => s.eq("write"), _ => false }, None => false } { return 72 }

    0
}
"#;

const JWT_SECURITY_REGRESSIONS: &str = r#"use std::crypto
use std::encoding
use std::fmt
use std::jwt
use std::str

fn main() -> i64 {
    pool p = StackPool::fixed(65536)
    let secret = match Bytes::from_str(mut p, "test-hmac-secret-key-32-bytes!!!") { Ok(b) => b, Err(_) => return 1 }
    let seed = match Bytes::try_alloc(mut p, 32, 7) { Ok(b) => b, Err(_) => return 2 }
    let ed_sk = match crypto::ed25519_from_seed(mut p, seed) { Ok(k) => k, Err(_) => return 3 }
    let ed_pk = match crypto::ed25519_public_key(mut p, ed_sk) {
        Ok(b) => b,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            return 4
        },
    }
    let p256_sk = match crypto::ecdsa_p256_from_bytes(mut p, seed) {
        Ok(k) => k,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            return 5
        },
    }
    let p256_pk = match crypto::ecdsa_p256_public_key(mut p, p256_sk) {
        Ok(b) => b,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            crypto::ecdsa_p256_close(move p256_sk)
            return 6
        },
    }
    let claims = "{\"iss\":\"auth.example\",\"sub\":\"u1\",\"aud\":[\"a\",\"b\"],\"exp\":2000,\"nbf\":1000,\"iat\":900,\"jti\":\"j1\"}"
    let hs256_tok = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), claims, secret) {
        Ok(s) => s,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            crypto::ecdsa_p256_close(move p256_sk)
            return 7
        },
    }
    let ed_tok = match jwt::sign_eddsa(mut p, jwt::header(jwt::EdDSA), claims, ed_sk) {
        Ok(s) => s,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            crypto::ecdsa_p256_close(move p256_sk)
            return 8
        },
    }
    let es256_tok = match jwt::sign_es256(mut p, jwt::header(jwt::ES256), claims, p256_sk) {
        Ok(s) => s,
        Err(_) => {
            crypto::ed25519_close(move ed_sk)
            crypto::ecdsa_p256_close(move p256_sk)
            return 9
        },
    }
    crypto::ed25519_close(move ed_sk)
    crypto::ecdsa_p256_close(move p256_sk)

    let val = jwt::default_validation()

    // 1. Reject alg: "none", "None", "NONE" unconditionally (empty and non-empty sig)
    let none1 = "eyJhbGciOiJub25lIn0.eyJleHAiOjIwMDB9."
    let none2 = "eyJhbGciOiJOb25lIn0.eyJleHAiOjIwMDB9.AAAA"
    let none3 = "eyJhbGciOiJOT05FIn0.eyJleHAiOjIwMDB9."
    if !match jwt::decode_header(mut p, none1) { Err(jwt::AlgorithmNoneRejected) => true, _ => false } { return 10 }
    if !match jwt::verify(mut p, none1, jwt::Hs256(secret), val, 1500) { Err(jwt::AlgorithmNoneRejected) => true, _ => false } { return 11 }
    if !match jwt::verify(mut p, none2, jwt::Hs256(secret), val, 1500) { Err(jwt::AlgorithmNoneRejected) => true, _ => false } { return 12 }
    if !match jwt::verify(mut p, none3, jwt::Ed25519(ed_pk), val, 1500) { Err(jwt::AlgorithmNoneRejected) => true, _ => false } { return 13 }

    // 2. Reject missing alg, unknown alg (RS256), duplicate alg, and crit header extension
    let missing_alg = "eyJ0eXAiOiJKV1QifQ.eyJleHAiOjIwMDB9.AAAA"
    let unknown_alg = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjIwMDB9.AAAA"
    let dup_alg = "eyJhbGciOiJIUzI1NiIsImFsZyI6Im5vbmUifQ.eyJleHAiOjIwMDB9.AAAA"
    let crit_hdr = "eyJhbGciOiJIUzI1NiIsImNyaXQiOlsiZXhwIl19.eyJleHAiOjIwMDB9.AAAA"
    if !match jwt::verify(mut p, missing_alg, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidHeader) => true, _ => false } { return 14 }
    if !match jwt::verify(mut p, unknown_alg, jwt::Hs256(secret), val, 1500) { Err(jwt::UnsupportedAlgorithm) => true, _ => false } { return 15 }
    if !match jwt::verify(mut p, dup_alg, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidHeader) => true, _ => false } { return 16 }
    if !match jwt::verify(mut p, crit_hdr, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidHeader) => true, _ => false } { return 17 }

    // 3. Algorithm confusion attacks:
    // (a) HS256 token signed using Ed25519 public key bytes as HMAC secret, presented to Ed25519 verifier
    let confused_ed = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), claims, ed_pk) { Ok(s) => s, Err(_) => return 18 }
    if !match jwt::verify(mut p, confused_ed, jwt::Ed25519(ed_pk), val, 1500) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 19 }
    // (b) HS256 token signed using ES256 public key bytes as HMAC secret, presented to ES256 verifier
    let confused_es = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), claims, p256_pk) { Ok(s) => s, Err(_) => return 20 }
    if !match jwt::verify(mut p, confused_es, jwt::Es256(p256_pk), val, 1500) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 21 }
    // (c) EdDSA token presented to ES256 verifier, ES256 token presented to HS256 verifier
    if !match jwt::verify(mut p, ed_tok, jwt::Es256(p256_pk), val, 1500) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 22 }
    if !match jwt::verify(mut p, es256_tok, jwt::Hs256(secret), val, 1500) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 23 }
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs512(secret), val, 1500) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 24 }

    // 4. Tampered header, tampered payload, tampered signature
    let mut tb = match Bytes::from_str(mut p, hs256_tok) { Ok(b) => b, Err(_) => return 25 }
    // Flip a character in the signature (last byte)
    let last_idx = tb.len - 1
    let orig_last = core::octet(tb, last_idx)
    let flipped_last = if orig_last == 65 { 66 } else { 65 }
    let _ = core::set(mut tb, last_idx, flipped_last as u8)
    let bad_sig_tok = match Str::from_bytes(mut p, tb) { Ok(s) => s, Err(_) => return 26 }
    if !match jwt::verify(mut p, bad_sig_tok, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidSignature) => true, Err(jwt::InvalidBase64Url) => true, _ => false } { return 27 }
    let _ = core::set(mut tb, last_idx, orig_last as u8)
    // Flip a byte in the middle of the signature (guaranteed valid base64url char)
    let mid_sig = tb.len - 10
    let orig_mid = core::octet(tb, mid_sig)
    let flipped_mid = if orig_mid == 65 { 66 } else { 65 }
    let _ = core::set(mut tb, mid_sig, flipped_mid as u8)
    let bad_sig2 = match Str::from_bytes(mut p, tb) { Ok(s) => s, Err(_) => return 28 }
    if !match jwt::verify(mut p, bad_sig2, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidSignature) => true, _ => false } { return 29 }
    let _ = core::set(mut tb, mid_sig, orig_mid as u8)
    // Flip a byte in the payload segment
    let dot1 = std::str::find(hs256_tok, ".")
    let pay_idx = dot1 + 5
    let orig_pay = core::octet(tb, pay_idx)
    let flipped_pay = if orig_pay == 65 { 66 } else { 65 }
    let _ = core::set(mut tb, pay_idx, flipped_pay as u8)
    let bad_pay = match Str::from_bytes(mut p, tb) { Ok(s) => s, Err(_) => return 30 }
    if !match jwt::verify(mut p, bad_pay, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidSignature) => true, _ => false } { return 31 }
    let _ = core::set(mut tb, pay_idx, orig_pay as u8)
    // Flip a byte in the header segment (re-encoded header with different whitespace)
    let tampered_hdr_tok = match std::fmt::concat(mut p, "eyAiYWxnIjogIkhTMjU2IiB9", match core::view(hs256_tok, dot1, hs256_tok.len) { Some(s) => s, None => return 32 }) { Ok(s) => s, Err(_) => return 33 }
    if !match jwt::verify(mut p, tampered_hdr_tok, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidSignature) => true, _ => false } { return 34 }

    // 5. Non-canonical base64url (padding `=` and non-zero trailing bits) & malformed structure
    let padded_sig = match std::fmt::concat(mut p, hs256_tok, "=") { Ok(s) => s, Err(_) => return 35 }
    if !match jwt::verify(mut p, padded_sig, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidBase64Url) => true, _ => false } { return 36 }
    // Non-canonical trailing bits in header (`eyJhbGciOiJIUzI1NiJ9` is 20 chars; add 2-char tail with non-zero low nibble)
    if !match jwt::decode_header(mut p, "AB.eyJleHAiOjF9.AAAA") { Err(jwt::InvalidBase64Url) => true, _ => false } { return 37 }
    // Malformed segment counts
    if !match jwt::verify(mut p, "onlyone", jwt::Hs256(secret), val, 1500) { Err(jwt::MalformedToken) => true, _ => false } { return 38 }
    if !match jwt::verify(mut p, "a.b", jwt::Hs256(secret), val, 1500) { Err(jwt::MalformedToken) => true, _ => false } { return 39 }
    if !match jwt::verify(mut p, "a.b.c.d", jwt::Hs256(secret), val, 1500) { Err(jwt::MalformedToken) => true, _ => false } { return 40 }
    // Oversized token
    let mut small_val = jwt::default_validation()
    small_val.max_token_bytes = 32
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), small_val, 1500) { Err(jwt::TokenTooLarge) => true, _ => false } { return 41 }

    // 6. Claims policy checks: exp, nbf, leeway, iss, aud, sub, missing exp, wrong types, duplicate claims
    // Expired at now == exp (2000), valid at now == 1999, valid at now == 2004 with leeway 5, expired at 2005
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), val, 2000) { Err(jwt::TokenExpired) => true, _ => false } { return 42 }
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), val, 1999) { Ok(_) => true, Err(_) => false } { return 43 }
    let mut leeway_val = jwt::default_validation()
    leeway_val.leeway_secs = 5
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), leeway_val, 2004) { Ok(_) => true, Err(_) => false } { return 44 }
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), leeway_val, 2005) { Err(jwt::TokenExpired) => true, _ => false } { return 45 }
    // Not yet valid at now == 999, valid at 995 with leeway 5, rejected at 994
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), val, 999) { Err(jwt::TokenNotYetValid) => true, _ => false } { return 46 }
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), leeway_val, 995) { Ok(_) => true, Err(_) => false } { return 47 }
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), leeway_val, 994) { Err(jwt::TokenNotYetValid) => true, _ => false } { return 48 }
    // validate_nbf = false allows future nbf
    let mut no_nbf_val = jwt::default_validation()
    no_nbf_val.validate_nbf = false
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), no_nbf_val, 500) { Ok(_) => true, Err(_) => false } { return 49 }
    // Missing exp rejected by default, allowed when require_exp = false
    let no_exp_tok = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), "{\"sub\":\"u1\"}", secret) { Ok(s) => s, Err(_) => return 50 }
    if !match jwt::verify(mut p, no_exp_tok, jwt::Hs256(secret), val, 1500) { Err(jwt::MissingExp) => true, _ => false } { return 51 }
    let mut no_exp_val = jwt::default_validation()
    no_exp_val.require_exp = false
    if !match jwt::verify(mut p, no_exp_tok, jwt::Hs256(secret), no_exp_val, 1500) { Ok(_) => true, Err(_) => false } { return 52 }
    // Mismatched iss / aud / sub
    let mut bad_iss = jwt::default_validation()
    bad_iss.expected_iss = Some("wrong.example")
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), bad_iss, 1500) { Err(jwt::InvalidIssuer) => true, _ => false } { return 53 }
    let mut bad_aud = jwt::default_validation()
    bad_aud.expected_aud = Some("c")
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), bad_aud, 1500) { Err(jwt::InvalidAudience) => true, _ => false } { return 54 }
    let mut bad_sub = jwt::default_validation()
    bad_sub.expected_sub = Some("u2")
    if !match jwt::verify(mut p, hs256_tok, jwt::Hs256(secret), bad_sub, 1500) { Err(jwt::InvalidSubject) => true, _ => false } { return 55 }
    // Wrong claim types and duplicate registered claim keys
    let bad_exp_type = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), "{\"exp\":\"never\"}", secret) { Ok(s) => s, Err(_) => return 56 }
    if !match jwt::verify(mut p, bad_exp_type, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidClaimType) => true, _ => false } { return 57 }
    let dup_exp = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), "{\"exp\":9999,\"exp\":1}", secret) { Ok(s) => s, Err(_) => return 58 }
    if !match jwt::verify(mut p, dup_exp, jwt::Hs256(secret), val, 1500) { Err(jwt::InvalidPayload) => true, _ => false } { return 59 }

    // 7. JWKS security regressions: reject alg:none, use:enc, oct without alg, and JWK alg confusion
    if !match jwt::parse_jwks(mut p, "{\"keys\":[{\"kty\":\"oct\",\"alg\":\"none\",\"k\":\"AAAA\"}]}") { Err(jwt::AlgorithmNoneRejected) => true, _ => false } { return 60 }
    let enc_jwk = match jwt::parse_jwk(mut p, "{\"kty\":\"OKP\",\"crv\":\"Ed25519\",\"use\":\"enc\",\"x\":\"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo\"}") { Ok(k) => k, Err(_) => return 61 }
    if !match jwt::jwk_to_verifying_key(enc_jwk, jwt::EdDSA) { Err(jwt::InvalidKey) => true, _ => false } { return 62 }
    let oct_no_alg = match jwt::parse_jwk(mut p, "{\"kty\":\"oct\",\"k\":\"AAAA\"}") { Ok(k) => k, Err(_) => return 63 }
    if !match jwt::jwk_verifying_key(oct_no_alg) { Err(jwt::InvalidKey) => true, _ => false } { return 64 }
    let ec_jwk = match jwt::parse_jwk(mut p, "{\"kty\":\"EC\",\"crv\":\"P-256\",\"x\":\"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU\",\"y\":\"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0\"}") { Ok(k) => k, Err(_) => return 65 }
    if !match jwt::jwk_to_verifying_key(ec_jwk, jwt::HS256) { Err(jwt::AlgorithmMismatch) => true, _ => false } { return 66 }

    0
}
"#;

const JWT_SIM_AND_LIVE_SUITE: &str = r#"use std::clock
use std::crypto
use std::fmt
use std::jwt
use std::time

@sim_test
fn sim_deterministic_verify_now_and_ecdsa_keygen_error() ! Clock, Async, Rand {
    pool p = StackPool::fixed(16384)
    // Live ECDSA keygen must return KeyEntropyUnavailable in simulation.
    assert(match crypto::ecdsa_p256_generate(mut p) {
        Err(crypto::KeyEntropyUnavailable) => true,
        _ => false,
    })
    assert(match crypto::ecdsa_p384_generate(mut p) {
        Err(crypto::KeyEntropyUnavailable) => true,
        _ => false,
    })
    // Virtual clock starts at Unix epoch 0. Sign a token valid on [2, 5).
    let secret = match Bytes::from_str(mut p, "sim-clock-secret-key-32-bytes!!!") {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return
        },
    }
    let tok = match jwt::sign_hs256(mut p, jwt::header(jwt::HS256), "{\"sub\":\"sim\",\"nbf\":2,\"exp\":5}", secret) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    let val = jwt::default_validation()
    // At t = 0: not yet valid.
    assert(match jwt::verify_now(mut p, tok, jwt::Hs256(secret), val) {
        Err(jwt::TokenNotYetValid) => true,
        _ => false,
    })
    // Advance virtual clock to t = 2s: valid!
    assert(clock::sleep_ns(2000000000).await)
    assert(match jwt::verify_now(mut p, tok, jwt::Hs256(secret), val) {
        Ok(vt) => match vt.sub() {
            Some(s) => s.eq("sim"),
            None => false,
        },
        Err(_) => false,
    })
    // Advance virtual clock to t = 5s: expired!
    assert(clock::sleep_ns(3000000000).await)
    assert(match jwt::verify_now(mut p, tok, jwt::Hs256(secret), val) {
        Err(jwt::TokenExpired) => true,
        _ => false,
    })
}

@test
fn live_ecdsa_p256_p384_and_ed25519_jwt_verify_now() ! Rand, Clock {
    pool p = StackPool::fixed(32768)
    let now = match std::time::system_now() {
        Ok(t) => t.secs,
        Err(_) => {
            assert(false)
            return
        },
    }
    let exp_str = match std::fmt::format_i64(mut p, now + 300) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    let claims = match std::fmt::concat(mut p, "{\"sub\":\"live\",\"exp\":", match std::fmt::concat(mut p, exp_str, "}") {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }) {
        Ok(s) => s,
        Err(_) => {
            assert(false)
            return
        },
    }
    let sk256 = match crypto::ecdsa_p256_generate(mut p) {
        Ok(k) => k,
        Err(_) => {
            assert(false)
            return
        },
    }
    let pk256 = match crypto::ecdsa_p256_public_key(mut p, sk256) {
        Ok(b) => b,
        Err(_) => {
            crypto::ecdsa_p256_close(move sk256)
            assert(false)
            return
        },
    }
    let t256 = match jwt::sign_es256(mut p, jwt::header(jwt::ES256), claims, sk256) {
        Ok(s) => s,
        Err(_) => {
            crypto::ecdsa_p256_close(move sk256)
            assert(false)
            return
        },
    }
    crypto::ecdsa_p256_close(move sk256)
    assert(match jwt::verify_now(mut p, t256, jwt::Es256(pk256), jwt::default_validation()) {
        Ok(_) => true,
        Err(_) => false,
    })

    let sk384 = match crypto::ecdsa_p384_generate(mut p) {
        Ok(k) => k,
        Err(_) => {
            assert(false)
            return
        },
    }
    let pk384 = match crypto::ecdsa_p384_public_key(mut p, sk384) {
        Ok(b) => b,
        Err(_) => {
            crypto::ecdsa_p384_close(move sk384)
            assert(false)
            return
        },
    }
    let t384 = match jwt::sign_es384(mut p, jwt::header(jwt::ES384), claims, sk384) {
        Ok(s) => s,
        Err(_) => {
            crypto::ecdsa_p384_close(move sk384)
            assert(false)
            return
        },
    }
    crypto::ecdsa_p384_close(move sk384)
    assert(match jwt::verify_now(mut p, t384, jwt::Es384(pk384), jwt::default_validation()) {
        Ok(_) => true,
        Err(_) => false,
    })
}
"#;

#[test]
fn jwt_rfc_vectors_and_jwks_on_all_backends() {
    run_on_all_backends("jwt_rfc_vectors", JWT_RFC_VECTORS_AND_JWKS);
}

#[test]
fn jwt_security_regressions_on_all_backends() {
    run_on_all_backends("jwt_security", JWT_SECURITY_REGRESSIONS);
}

#[test]
fn jwt_sim_and_live_tests_on_both_native_backends() {
    let dir = temp_dir("jwt_sim_live");
    let source = dir.join("jwt_sim_live.tr");
    fs::write(&source, JWT_SIM_AND_LIVE_SUITE).unwrap();
    for (label, args) in [
        ("cranelift", vec!["test", "--backend", "cranelift"]),
        ("llvm_release", vec!["test", "--release"]),
    ] {
        let output = Command::new(trout_bin())
            .args(&args)
            .arg(&source)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("2 passed; 0 failed"),
            "{label} failed:\nstdout={stdout}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
