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
        "trout_std_encoding_cbor_{label}_{}_{}",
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

fn hex_encode_rust(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn escape_trout_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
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
    let got = run_mir_main(&mir, 250_000_000).expect("run MIR main");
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

#[test]
fn encoding_base32_pem_der_leb128_on_all_backends() {
    let ca_pem = escape_trout_str(include_str!("fixtures/tls/ca.pem"));
    let chain_pem = escape_trout_str(include_str!("fixtures/tls/client-chain.pem"));
    let server_der_hex = hex_encode_rust(include_bytes!("fixtures/tls/server.der"));

    let source = format!(
        r#"use std::bytes
use std::encoding

fn check_b32(mut p: @stack, plain: Str, std_pad: Str, std_nopad: Str, hex_pad: Str, hex_nopad: Str) -> bool ! Alloc(p) {{
    let raw = match Bytes::from_str(mut p, plain) {{ Ok(b) => b, Err(_) => return false }}
    let e1 = match encoding::base32_encode(mut p, raw) {{ Ok(s) => s, Err(_) => return false }}
    if !e1.eq(std_pad) {{ return false }}
    let e2 = match encoding::base32_encode_nopad(mut p, raw) {{ Ok(s) => s, Err(_) => return false }}
    if !e2.eq(std_nopad) {{ return false }}
    let e3 = match encoding::base32hex_encode(mut p, raw) {{ Ok(s) => s, Err(_) => return false }}
    if !e3.eq(hex_pad) {{ return false }}
    let e4 = match encoding::base32hex_encode_nopad(mut p, raw) {{ Ok(s) => s, Err(_) => return false }}
    if !e4.eq(hex_nopad) {{ return false }}
    let d1 = match encoding::base32_decode(mut p, std_pad) {{ Ok(b) => b, Err(_) => return false }}
    if !d1.eq(raw) {{ return false }}
    let d2 = match encoding::base32_decode_nopad(mut p, std_nopad) {{ Ok(b) => b, Err(_) => return false }}
    if !d2.eq(raw) {{ return false }}
    let d3 = match encoding::base32hex_decode(mut p, hex_pad) {{ Ok(b) => b, Err(_) => return false }}
    if !d3.eq(raw) {{ return false }}
    let d4 = match encoding::base32hex_decode_nopad(mut p, hex_nopad) {{ Ok(b) => b, Err(_) => return false }}
    d4.eq(raw)
}}

fn hex_b(mut p: @stack, h: Str, empty: Bytes) -> Bytes ! Alloc(p) {{
    match encoding::hex_decode(mut p, h) {{
        Ok(b) => b,
        Err(_) => empty,
    }}
}}

fn check_x509_der(mut p: @stack, cert_der: Bytes, expected_sig_oid: Str, expected_spki_oid: Str, expected_curve_oid: Str) -> bool ! Alloc(p) {{
    let mut outer = encoding::der_reader(cert_der)
    let mut cert = match outer.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    if !outer.is_empty() {{ return false }}
    // TBSCertificate
    let mut tbs = match cert.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    // signatureAlgorithm
    let mut sig_alg = match cert.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    let sig_oid = match sig_alg.read_oid(mut p) {{ Ok(s) => s, Err(_) => return false }}
    if !sig_oid.eq(expected_sig_oid) {{ return false }}
    // signatureValue BIT STRING
    let sig_bits = match cert.read_bit_string() {{ Ok(bs) => bs, Err(_) => return false }}
    if sig_bits.unused_bits != (0 as u8) || sig_bits.bytes.len < 64 {{ return false }}
    if !cert.is_empty() {{ return false }}

    // Inspect TBSCertificate fields
    // [0] EXPLICIT version (0xA0) -> INTEGER 2 (v3)
    let ver_wrap = match tbs.read_tagged(160 as u8) {{ Ok(b) => b, Err(_) => return false }}
    let mut ver_r = encoding::der_reader(ver_wrap)
    let ver = match ver_r.read_integer_i64() {{ Ok(v) => v, Err(_) => return false }}
    if ver != 2 {{ return false }}
    // serialNumber
    let serial = match tbs.read_integer() {{ Ok(b) => b, Err(_) => return false }}
    if serial.len == 0 {{ return false }}
    // signature SEQUENCE
    let _ = match tbs.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    // issuer SEQUENCE
    let _ = match tbs.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    // validity SEQUENCE
    let _ = match tbs.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    // subject SEQUENCE
    let _ = match tbs.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    // SubjectPublicKeyInfo SEQUENCE
    let mut spki = match tbs.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    let mut spki_alg = match spki.read_sequence() {{ Ok(r) => r, Err(_) => return false }}
    let pk_oid = match spki_alg.read_oid(mut p) {{ Ok(s) => s, Err(_) => return false }}
    if !pk_oid.eq(expected_spki_oid) {{ return false }}
    let curve_oid = match spki_alg.read_oid(mut p) {{ Ok(s) => s, Err(_) => return false }}
    if !curve_oid.eq(expected_curve_oid) {{ return false }}
    let pk_bits = match spki.read_bit_string() {{ Ok(bs) => bs, Err(_) => return false }}
    if pk_bits.unused_bits != (0 as u8) || pk_bits.bytes.len != 65 || core::octet(pk_bits.bytes, 0) != 4 {{
        return false
    }}
    spki.is_empty()
}}

fn main() -> i64 {{
    pool p = StackPool::fixed(131072)
    let empty = match Bytes::try_alloc(mut p, 0, 0) {{ Ok(b) => b, Err(_) => return 999 }}

    // -------------------------------------------------------------------------
    // 1. RFC 4648 Section 10 Base32 & Base32hex vectors
    // -------------------------------------------------------------------------
    if !check_b32(mut p, "", "", "", "", "") {{ return 1 }}
    if !check_b32(mut p, "f", "MY======", "MY", "CO======", "CO") {{ return 2 }}
    if !check_b32(mut p, "fo", "MZXQ====", "MZXQ", "CPNG====", "CPNG") {{ return 3 }}
    if !check_b32(mut p, "foo", "MZXW6===", "MZXW6", "CPNMU===", "CPNMU") {{ return 4 }}
    if !check_b32(mut p, "foob", "MZXW6YQ=", "MZXW6YQ", "CPNMUOG=", "CPNMUOG") {{ return 5 }}
    if !check_b32(mut p, "fooba", "MZXW6YTB", "MZXW6YTB", "CPNMUOJ1", "CPNMUOJ1") {{ return 6 }}
    if !check_b32(mut p, "foobar", "MZXW6YTBOI======", "MZXW6YTBOI", "CPNMUOJ1E8======", "CPNMUOJ1E8") {{ return 7 }}

    // Strict Base32 rejections: non-canonical trailing bits, bad padding, invalid chars
    match encoding::base32_decode(mut p, "MZ======") {{ Err(encoding::InvalidBase32) => (), _ => return 10 }}
    match encoding::base32_decode(mut p, "MZXR====") {{ Err(encoding::InvalidBase32) => (), _ => return 11 }}
    match encoding::base32_decode(mut p, "MZXW7===") {{ Err(encoding::InvalidBase32) => (), _ => return 12 }}
    match encoding::base32_decode(mut p, "MZXW6YR=") {{ Err(encoding::InvalidBase32) => (), _ => return 13 }}
    match encoding::base32_decode(mut p, "MY=====") {{ Err(encoding::InvalidBase32) => (), _ => return 14 }}
    match encoding::base32_decode(mut p, "M=======") {{ Err(encoding::InvalidBase32) => (), _ => return 15 }}
    match encoding::base32_decode(mut p, "MZX=====") {{ Err(encoding::InvalidBase32) => (), _ => return 16 }}
    match encoding::base32_decode(mut p, "MZXW6Y==") {{ Err(encoding::InvalidBase32) => (), _ => return 17 }}
    match encoding::base32_decode_nopad(mut p, "MY======") {{ Err(encoding::InvalidBase32) => (), _ => return 18 }}
    match encoding::base32_decode(mut p, "mzxw6ytb") {{ Err(encoding::InvalidBase32) => (), _ => return 19 }}
    match encoding::base32hex_decode(mut p, "MZXW6YTB") {{ Err(encoding::InvalidBase32) => (), _ => return 20 }}

    // -------------------------------------------------------------------------
    // 2. RFC 7468 PEM (real X.509 CA + multi-cert chain fixtures)
    // -------------------------------------------------------------------------
    let ca_pem_text = "{ca_pem}"
    let ca_block = match encoding::pem_decode(mut p, ca_pem_text) {{ Ok(b) => b, Err(_) => return 30 }}
    if !ca_block.label.eq("CERTIFICATE") {{ return 31 }}
    let ca_reencoded = match encoding::pem_encode(mut p, ca_block.label, ca_block.der) {{ Ok(s) => s, Err(_) => return 32 }}
    if !ca_reencoded.eq(ca_pem_text) {{ return 33 }}

    let chain_text = "{chain_pem}"
    let chain = match encoding::pem_decode_all(mut p, chain_text) {{ Ok(v) => v, Err(_) => return 34 }}
    if chain.len != 2 {{ return 35 }}
    let c0 = match core::get(chain, 0) {{ Some(b) => b, None => return 36 }}
    let c1 = match core::get(chain, 1) {{ Some(b) => b, None => return 37 }}
    if !c0.label.eq("CERTIFICATE") || !c1.label.eq("CERTIFICATE") {{ return 38 }}

    // Preamble/postamble + CRLF
    let crlf_pem = "Comment before block\r\n-----BEGIN PUBLIC KEY-----\r\nAQIDBA==\r\n-----END PUBLIC KEY-----\r\nTrailing text\r\n"
    let crlf_blk = match encoding::pem_decode(mut p, crlf_pem) {{ Ok(b) => b, Err(_) => return 39 }}
    if !crlf_blk.label.eq("PUBLIC KEY") || !crlf_blk.der.eq(hex_b(mut p, "01020304", empty)) {{ return 40 }}

    // Malformed PEM rejections
    match encoding::pem_decode(mut p, "no pem markers here") {{ Err(encoding::InvalidPem) => (), _ => return 41 }}
    match encoding::pem_decode(mut p, "-----BEGIN A-----\nAQ==\n-----END B-----\n") {{ Err(encoding::InvalidPem) => (), _ => return 42 }}
    match encoding::pem_decode(mut p, "-----BEGIN A-----\nAQ==\n") {{ Err(encoding::InvalidPem) => (), _ => return 43 }}
    match encoding::pem_decode(mut p, "-----BEGIN A-----\n!!!invalid!!!\n-----END A-----\n") {{ Err(encoding::InvalidPem) => (), _ => return 44 }}
    match encoding::pem_encode(mut p, "BAD--LABEL", hex_b(mut p, "01", empty)) {{ Err(encoding::InvalidPem) => (), _ => return 45 }}
    match encoding::pem_encode(mut p, "", hex_b(mut p, "01", empty)) {{ Err(encoding::InvalidPem) => (), _ => return 46 }}

    // -------------------------------------------------------------------------
    // 3. Canonical DER / ASN.1 on real X.509 fixtures + writer round-trips
    // -------------------------------------------------------------------------
    if !check_x509_der(mut p, ca_block.der, "1.2.840.10045.4.3.2", "1.2.840.10045.2.1", "1.2.840.10045.3.1.7") {{ return 50 }}
    if !check_x509_der(mut p, c0.der, "1.2.840.10045.4.3.2", "1.2.840.10045.2.1", "1.2.840.10045.3.1.7") {{ return 51 }}
    if !check_x509_der(mut p, c1.der, "1.2.840.10045.4.3.2", "1.2.840.10045.2.1", "1.2.840.10045.3.1.7") {{ return 52 }}
    let server_der = hex_b(mut p, "{server_der_hex}", empty)
    if !check_x509_der(mut p, server_der, "1.2.840.10045.4.3.2", "1.2.840.10045.2.1", "1.2.840.10045.3.1.7") {{ return 53 }}

    // DerWriter -> DerReader round-trip including long-form length (>= 128), boundary ints, OIDs, BIT STRING, UTF8String
    let mut inner_w = match encoding::der_writer(mut p, 1024) {{ Ok(w) => w, Err(_) => return 60 }}
    if !inner_w.write_integer_i64(0) {{ return 61 }}
    if !inner_w.write_integer_i64(127) {{ return 62 }}
    if !inner_w.write_integer_i64(128) {{ return 63 }}
    if !inner_w.write_integer_i64(-1) {{ return 64 }}
    if !inner_w.write_integer_i64(-128) {{ return 65 }}
    if !inner_w.write_integer_i64(-129) {{ return 66 }}
    if !inner_w.write_integer_i64(i64::MAX) {{ return 67 }}
    if !inner_w.write_integer_i64(i64::MIN) {{ return 68 }}
    if !inner_w.write_oid("1.2.840.10045.2.1") {{ return 69 }}
    if !inner_w.write_oid("2.999.3") {{ return 70 }}
    if !inner_w.write_oid("0.0") {{ return 71 }}
    if !inner_w.write_bit_string(3 as u8, hex_b(mut p, "f8", empty)) {{ return 72 }}
    if !inner_w.write_utf8_string("trout-der-utf8-✓") {{ return 73 }}
    if !inner_w.write_bool(true) {{ return 74 }}
    if !inner_w.write_bool(false) {{ return 75 }}
    if !inner_w.write_null() {{ return 76 }}
    let big_octets = match Bytes::try_alloc(mut p, 200, 65 as u8) {{ Ok(b) => b, Err(_) => return 77 }}
    if !inner_w.write_octet_string(big_octets) {{ return 78 }}
    let inner_bytes = match inner_w.finish(mut p) {{ Ok(b) => b, Err(_) => return 79 }}

    let mut outer_w = match encoding::der_writer(mut p, 1024) {{ Ok(w) => w, Err(_) => return 80 }}
    if !outer_w.write_sequence(inner_bytes) {{ return 81 }}
    let seq_der = match outer_w.finish(mut p) {{ Ok(b) => b, Err(_) => return 82 }}

    let mut r_outer = encoding::der_reader(seq_der)
    let mut r = match r_outer.read_sequence() {{ Ok(v) => v, Err(_) => return 83 }}
    if !r_outer.is_empty() {{ return 84 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != 0 {{ return 85 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != 127 {{ return 86 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != 128 {{ return 87 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != -1 {{ return 88 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != -128 {{ return 89 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 999 }} != -129 {{ return 90 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 0 }} != i64::MAX {{ return 91 }}
    if match r.read_integer_i64() {{ Ok(v) => v, Err(_) => 0 }} != i64::MIN {{ return 92 }}
    let oid1 = match r.read_oid(mut p) {{ Ok(s) => s, Err(_) => return 93 }}
    if !oid1.eq("1.2.840.10045.2.1") {{ return 94 }}
    let oid2 = match r.read_oid(mut p) {{ Ok(s) => s, Err(_) => return 95 }}
    if !oid2.eq("2.999.3") {{ return 96 }}
    let oid3 = match r.read_oid(mut p) {{ Ok(s) => s, Err(_) => return 97 }}
    if !oid3.eq("0.0") {{ return 98 }}
    let bs = match r.read_bit_string() {{ Ok(v) => v, Err(_) => return 99 }}
    if bs.unused_bits != (3 as u8) || !bs.bytes.eq(hex_b(mut p, "f8", empty)) {{ return 100 }}
    let u8s = match r.read_utf8_string(mut p) {{ Ok(s) => s, Err(_) => return 101 }}
    if !u8s.eq("trout-der-utf8-✓") {{ return 102 }}
    if !match r.read_bool() {{ Ok(b) => b, Err(_) => false }} {{ return 103 }}
    if match r.read_bool() {{ Ok(b) => b, Err(_) => true }} {{ return 104 }}
    match r.read_null() {{ Ok(_) => (), Err(_) => return 105 }}
    let oct = match r.read_octet_string() {{ Ok(b) => b, Err(_) => return 106 }}
    if oct.len != 200 || !r.is_empty() {{ return 107 }}

    // Strict canonical DER rejections
    let mut bad1 = encoding::der_reader(hex_b(mut p, "30800000", empty))
    match bad1.read_tlv() {{ Err(encoding::InvalidDer) => (), _ => return 110 }}
    let mut bad2 = encoding::der_reader(hex_b(mut p, "0481050102030405", empty))
    match bad2.read_tlv() {{ Err(encoding::InvalidDer) => (), _ => return 111 }}
    let mut bad3 = encoding::der_reader(hex_b(mut p, "04820080", empty))
    match bad3.read_tlv() {{ Err(encoding::InvalidDer) => (), _ => return 112 }}
    let mut bad4 = encoding::der_reader(hex_b(mut p, "02020001", empty))
    match bad4.read_integer() {{ Err(encoding::InvalidDer) => (), _ => return 113 }}
    let mut bad5 = encoding::der_reader(hex_b(mut p, "0202ff80", empty))
    match bad5.read_integer() {{ Err(encoding::InvalidDer) => (), _ => return 114 }}
    let mut bad6 = encoding::der_reader(hex_b(mut p, "030203ff", empty))
    match bad6.read_bit_string() {{ Err(encoding::InvalidDer) => (), _ => return 115 }}
    let mut bad7 = encoding::der_reader(hex_b(mut p, "030101", empty))
    match bad7.read_bit_string() {{ Err(encoding::InvalidDer) => (), _ => return 116 }}
    let mut bad8 = encoding::der_reader(hex_b(mut p, "010101", empty))
    match bad8.read_bool() {{ Err(encoding::InvalidDer) => (), _ => return 117 }}
    let mut bad9 = encoding::der_reader(hex_b(mut p, "050100", empty))
    match bad9.read_null() {{ Err(encoding::InvalidDer) => (), _ => return 118 }}
    let mut bad10 = encoding::der_reader(hex_b(mut p, "06028001", empty))
    match bad10.read_oid(mut p) {{ Err(encoding::InvalidDer) => (), _ => return 119 }}
    let mut bad11 = encoding::der_reader(hex_b(mut p, "0c02fffe", empty))
    match bad11.read_utf8_string(mut p) {{ Err(encoding::InvalidDer) => (), _ => return 120 }}

    // -------------------------------------------------------------------------
    // 4. LEB128 (ULEB128 / SLEB128) & ZigZag boundary tests
    // -------------------------------------------------------------------------
    let u_dwarf = match encoding::encode_uleb128(mut p, 624485 as u64) {{ Ok(b) => b, Err(_) => return 130 }}
    if !u_dwarf.eq(hex_b(mut p, "e58e26", empty)) {{ return 131 }}
    let (u_val, u_used) = match encoding::decode_uleb128(u_dwarf, 0) {{ Ok(v) => v, Err(_) => return 132 }}
    if u_val != (624485 as u64) || u_used != 3 {{ return 133 }}

    let umax: u64 = 18446744073709551615
    let u_max_b = match encoding::encode_uleb128(mut p, umax) {{ Ok(b) => b, Err(_) => return 134 }}
    if !u_max_b.eq(hex_b(mut p, "ffffffffffffffffff01", empty)) {{ return 135 }}
    let (umax_dec, umax_n) = match encoding::decode_uleb128(u_max_b, 0) {{ Ok(v) => v, Err(_) => return 136 }}
    if umax_dec != umax || umax_n != 10 {{ return 137 }}

    let s_dwarf = match encoding::encode_sleb128(mut p, -123456) {{ Ok(b) => b, Err(_) => return 138 }}
    if !s_dwarf.eq(hex_b(mut p, "c0bb78", empty)) {{ return 139 }}
    let (s_val, s_used) = match encoding::decode_sleb128(s_dwarf, 0) {{ Ok(v) => v, Err(_) => return 140 }}
    if s_val != -123456 || s_used != 3 {{ return 141 }}

    let s_max_b = match encoding::encode_sleb128(mut p, i64::MAX) {{ Ok(b) => b, Err(_) => return 142 }}
    if s_max_b.len != 10 {{ return 143 }}
    let (smax_dec, smax_n) = match encoding::decode_sleb128(s_max_b, 0) {{ Ok(v) => v, Err(_) => return 144 }}
    if smax_dec != i64::MAX || smax_n != 10 {{ return 145 }}

    let s_min_b = match encoding::encode_sleb128(mut p, i64::MIN) {{ Ok(b) => b, Err(_) => return 146 }}
    if s_min_b.len != 10 {{ return 147 }}
    let (smin_dec, smin_n) = match encoding::decode_sleb128(s_min_b, 0) {{ Ok(v) => v, Err(_) => return 148 }}
    if smin_dec != i64::MIN || smin_n != 10 {{ return 149 }}

    // ZigZag boundaries
    if encoding::zigzag_encode(0) != (0 as u64) || encoding::zigzag_decode(0 as u64) != 0 {{ return 150 }}
    if encoding::zigzag_encode(-1) != (1 as u64) || encoding::zigzag_decode(1 as u64) != -1 {{ return 151 }}
    if encoding::zigzag_encode(1) != (2 as u64) || encoding::zigzag_decode(2 as u64) != 1 {{ return 152 }}
    if encoding::zigzag_encode(-2) != (3 as u64) || encoding::zigzag_decode(3 as u64) != -2 {{ return 153 }}
    if encoding::zigzag_encode(i64::MAX) != umax - (1 as u64) || encoding::zigzag_decode(umax - (1 as u64)) != i64::MAX {{ return 154 }}
    if encoding::zigzag_encode(i64::MIN) != umax || encoding::zigzag_decode(umax) != i64::MIN {{ return 155 }}

    // Varint truncation & overflow rejections
    match encoding::decode_uleb128(hex_b(mut p, "80", empty), 0) {{ Err(encoding::InvalidVarint) => (), _ => return 160 }}
    match encoding::decode_uleb128(hex_b(mut p, "ffffffffffffffffff02", empty), 0) {{ Err(encoding::VarintOverflow) => (), _ => return 161 }}
    match encoding::decode_uleb128(hex_b(mut p, "ffffffffffffffffff8000", empty), 0) {{ Err(encoding::VarintOverflow) => (), _ => return 162 }}
    match encoding::decode_sleb128(hex_b(mut p, "80", empty), 0) {{ Err(encoding::InvalidVarint) => (), _ => return 163 }}
    match encoding::decode_sleb128(hex_b(mut p, "ffffffffffffffffff01", empty), 0) {{ Err(encoding::VarintOverflow) => (), _ => return 164 }}
    match encoding::decode_sleb128(hex_b(mut p, "ffffffffffffffffff7e", empty), 0) {{ Err(encoding::VarintOverflow) => (), _ => return 165 }}
    match encoding::decode_sleb128(hex_b(mut p, "ffffffffffffffffff8000", empty), 0) {{ Err(encoding::VarintOverflow) => (), _ => return 166 }}

    0
}}
"#
    );

    run_on_all_backends("encoding_rfc_x509", &source);
}

#[test]
fn cbor_rfc8949_appendix_a_and_deterministic_on_all_backends() {
    let source = r#"use std::bytes
use std::cbor
use std::encoding
use std::math

fn hex_b(mut p: @stack, h: Str, empty: Bytes) -> Bytes ! Alloc(p) {
    match encoding::hex_decode(mut p, h) {
        Ok(b) => b,
        Err(_) => empty,
    }
}

fn decode_hex(mut p: @stack, h: Str, empty: Bytes) -> Result[cbor::CborValue, cbor::CborError] @p ! Alloc(p) {
    cbor::decode(mut p, hex_b(mut p, h, empty))
}

fn dec_det(mut p: @stack, h: Str, empty: Bytes) -> Result[cbor::CborValue, cbor::CborError] @p ! Alloc(p) {
    cbor::decode_deterministic(mut p, hex_b(mut p, h, empty))
}

fn check_u64(mut p: @stack, h: Str, expected: u64, empty: Bytes) -> bool ! Alloc(p) {
    let v = match dec_det(mut p, h, empty) { Ok(x) => x, Err(_) => return false }
    let got = match v.as_u64() { Some(n) => n, None => return false }
    if got != expected { return false }
    let mut w = match cbor::writer(mut p, 16) { Ok(x) => x, Err(_) => return false }
    if !w.write_u64(expected) { return false }
    let out = w.as_bytes()
    out.eq(hex_b(mut p, h, empty))
}

fn check_neg(mut p: @stack, h: Str, expected: i128, empty: Bytes) -> bool ! Alloc(p) {
    let v = match dec_det(mut p, h, empty) { Ok(x) => x, Err(_) => return false }
    let got = match v.as_i128() { Some(n) => n, None => return false }
    if got != expected { return false }
    let mut w = match cbor::writer(mut p, 16) { Ok(x) => x, Err(_) => return false }
    if !w.write_i128(expected) { return false }
    let out = w.as_bytes()
    out.eq(hex_b(mut p, h, empty))
}

fn check_f64_det(mut p: @stack, h: Str, expected: f64, empty: Bytes) -> bool ! Alloc(p) {
    let v = match dec_det(mut p, h, empty) { Ok(x) => x, Err(_) => return false }
    let got = match v.as_f64() { Some(x) => x, None => return false }
    if core::bits(got) != core::bits(expected) { return false }
    let mut w = match cbor::writer(mut p, 16) { Ok(x) => x, Err(_) => return false }
    if !w.write_f64(expected) { return false }
    let out = w.as_bytes()
    out.eq(hex_b(mut p, h, empty))
}

fn main() -> i64 {
    pool p = StackPool::fixed(131072)
    let empty = match Bytes::try_alloc(mut p, 0, 0) { Ok(b) => b, Err(_) => return 999 }

    // -------------------------------------------------------------------------
    // 1. RFC 8949 Appendix A: Unsigned & Negative Integers
    // -------------------------------------------------------------------------
    if !check_u64(mut p, "00", 0 as u64, empty) { return 1 }
    if !check_u64(mut p, "01", 1 as u64, empty) { return 2 }
    if !check_u64(mut p, "0a", 10 as u64, empty) { return 3 }
    if !check_u64(mut p, "17", 23 as u64, empty) { return 4 }
    if !check_u64(mut p, "1818", 24 as u64, empty) { return 5 }
    if !check_u64(mut p, "1819", 25 as u64, empty) { return 6 }
    if !check_u64(mut p, "1864", 100 as u64, empty) { return 7 }
    if !check_u64(mut p, "1903e8", 1000 as u64, empty) { return 8 }
    if !check_u64(mut p, "1a000f4240", 1000000 as u64, empty) { return 9 }
    if !check_u64(mut p, "1b000000e8d4a51000", 1000000000000 as u64, empty) { return 10 }
    let umax: u64 = 18446744073709551615
    if !check_u64(mut p, "1bffffffffffffffff", umax, empty) { return 11 }

    if !check_neg(mut p, "20", -1 as i128, empty) { return 12 }
    if !check_neg(mut p, "29", -10 as i128, empty) { return 13 }
    if !check_neg(mut p, "3863", -100 as i128, empty) { return 14 }
    if !check_neg(mut p, "3903e7", -1000 as i128, empty) { return 15 }
    if !check_neg(mut p, "3b7fffffffffffffff", i64::MIN as i128, empty) { return 16 }
    let min_cbor: i128 = (-1 as i128) - (umax as i128)
    if !check_neg(mut p, "3bffffffffffffffff", min_cbor, empty) { return 17 }
    let min_v = match dec_det(mut p, "3bffffffffffffffff", empty) { Ok(v) => v, Err(_) => return 18 }
    match min_v.as_i64() { None => (), Some(_) => return 19 }

    // -------------------------------------------------------------------------
    // 2. RFC 8949 Appendix A: IEEE-754 half / single / double floats & specials
    // -------------------------------------------------------------------------
    if !check_f64_det(mut p, "f90000", 0.0, empty) { return 20 }
    if !check_f64_det(mut p, "f98000", core::from_bits(i64::MIN), empty) { return 21 }
    if !check_f64_det(mut p, "f93c00", 1.0, empty) { return 22 }
    if !check_f64_det(mut p, "fb3ff199999999999a", 1.1, empty) { return 23 }
    if !check_f64_det(mut p, "f93e00", 1.5, empty) { return 24 }
    if !check_f64_det(mut p, "f97bff", 65504.0, empty) { return 25 }
    if !check_f64_det(mut p, "fa47c35000", 100000.0, empty) { return 26 }
    if !check_f64_det(mut p, "fa7f7fffff", 3.4028234663852886e+38, empty) { return 27 }
    if !check_f64_det(mut p, "fb7e37e43c8800759c", 1.0e+300, empty) { return 28 }
    if !check_f64_det(mut p, "f90001", 5.960464477539063e-8, empty) { return 29 }
    if !check_f64_det(mut p, "f90400", 0.00006103515625, empty) { return 30 }
    if !check_f64_det(mut p, "f9c400", -4.0, empty) { return 31 }
    if !check_f64_det(mut p, "fbc010666666666666", -4.1, empty) { return 32 }
    if !check_f64_det(mut p, "f97c00", math::INFINITY, empty) { return 33 }
    if !check_f64_det(mut p, "f9fc00", math::NEG_INFINITY, empty) { return 34 }
    if !check_f64_det(mut p, "f97e00", math::NAN, empty) { return 35 }

    // Non-deterministic (wider) float representations decode in default mode:
    let f32_inf = match decode_hex(mut p, "fa7f800000", empty) { Ok(v) => v, Err(_) => return 36 }
    if core::bits(match f32_inf.as_f64() { Some(x) => x, None => 0.0 }) != core::bits(math::INFINITY) { return 37 }
    let f32_nan = match decode_hex(mut p, "fa7fc00000", empty) { Ok(v) => v, Err(_) => return 38 }
    if !math::is_nan(match f32_nan.as_f64() { Some(x) => x, None => 0.0 }) { return 39 }
    let f64_ninf = match decode_hex(mut p, "fbfff0000000000000", empty) { Ok(v) => v, Err(_) => return 40 }
    if core::bits(match f64_ninf.as_f64() { Some(x) => x, None => 0.0 }) != core::bits(math::NEG_INFINITY) { return 41 }

    // -------------------------------------------------------------------------
    // 3. Simple values & semantic tags
    // -------------------------------------------------------------------------
    let vf = match dec_det(mut p, "f4", empty) { Ok(v) => v, Err(_) => return 45 }
    if match vf.as_bool() { Some(b) => b, None => true } { return 46 }
    let vt = match dec_det(mut p, "f5", empty) { Ok(v) => v, Err(_) => return 47 }
    if !match vt.as_bool() { Some(b) => b, None => false } { return 48 }
    let vn = match dec_det(mut p, "f6", empty) { Ok(v) => v, Err(_) => return 49 }
    if !vn.is_null() { return 50 }
    let vu = match dec_det(mut p, "f7", empty) { Ok(v) => v, Err(_) => return 51 }
    if !vu.is_undefined() { return 52 }
    let vs16 = match dec_det(mut p, "f0", empty) { Ok(v) => v, Err(_) => return 53 }
    if match vs16.as_simple() { Some(c) => c, None => 0 as u8 } != (16 as u8) { return 54 }
    let vs255 = match dec_det(mut p, "f8ff", empty) { Ok(v) => v, Err(_) => return 55 }
    if match vs255.as_simple() { Some(c) => c, None => 0 as u8 } != (255 as u8) { return 56 }

    // Tag 0 datetime string
    let tag0 = match dec_det(mut p, "c074323031332d30332d32315432303a30343a30305a", empty) { Ok(v) => v, Err(_) => return 57 }
    if match tag0.tag_number() { Some(t) => t, None => 99 as u64 } != (0 as u64) { return 58 }
    let tag0_val = match tag0.tag_value() { Some(v) => v, None => return 59 }
    let tag0_str = match tag0_val.as_str(mut p) { Ok(Some(s)) => s, _ => return 60 }
    if !tag0_str.eq("2013-03-21T20:04:00Z") { return 61 }
    // Tag 32 URI
    let tag32 = match dec_det(mut p, "d82076687474703a2f2f7777772e6578616d706c652e636f6d", empty) { Ok(v) => v, Err(_) => return 62 }
    if match tag32.tag_number() { Some(t) => t, None => 0 as u64 } != (32 as u64) { return 63 }
    let tag32_val = match tag32.tag_value() { Some(v) => v, None => return 64 }
    let tag32_str = match tag32_val.as_str(mut p) { Ok(Some(s)) => s, _ => return 65 }
    if !tag32_str.eq("http://www.example.com") { return 66 }

    // -------------------------------------------------------------------------
    // 4. Byte strings, UTF-8 text strings, arrays, maps (definite & indefinite)
    // -------------------------------------------------------------------------
    let b_indef = match decode_hex(mut p, "5f42010243030405ff", empty) { Ok(v) => v, Err(_) => return 70 }
    let b_joined = match b_indef.as_bytes(mut p) { Ok(Some(b)) => b, _ => return 71 }
    if !b_joined.eq(hex_b(mut p, "0102030405", empty)) { return 72 }

    let s_ietf = match dec_det(mut p, "6449455446", empty) { Ok(v) => v, Err(_) => return 73 }
    let s_ietf_txt = match s_ietf.as_str(mut p) { Ok(Some(s)) => s, _ => return 74 }
    if !s_ietf_txt.eq("IETF") { return 75 }
    let s_u4 = match dec_det(mut p, "64f0908591", empty) { Ok(v) => v, Err(_) => return 76 }
    let s_u4_txt = match s_u4.as_str(mut p) { Ok(Some(s)) => s, _ => return 77 }
    if s_u4_txt.len != 4 { return 78 }
    let s_indef = match decode_hex(mut p, "7f657374726561646d696e67ff", empty) { Ok(v) => v, Err(_) => return 79 }
    let s_indef_txt = match s_indef.as_str(mut p) { Ok(Some(s)) => s, _ => return 80 }
    if !s_indef_txt.eq("streaming") { return 81 }

    // Nested definite & indefinite arrays
    let arr_nested = match dec_det(mut p, "8301820203820405", empty) { Ok(v) => v, Err(_) => return 82 }
    if match arr_nested.array_len() { Some(n) => n, None => -1 } != 3 { return 83 }
    let arr2 = match arr_nested.array_get(2) { Some(v) => v, None => return 84 }
    let elem5 = match arr2.array_get(1) { Some(v) => v, None => return 85 }
    if match elem5.as_u64() { Some(n) => n, None => 0 as u64 } != (5 as u64) { return 86 }

    let arr_indef = match decode_hex(mut p, "9f018202039f0405ffff", empty) { Ok(v) => v, Err(_) => return 87 }
    if match arr_indef.array_len() { Some(n) => n, None => -1 } != 3 { return 88 }
    let ind_sub = match arr_indef.array_get(2) { Some(v) => v, None => return 89 }
    if match ind_sub.array_len() { Some(n) => n, None => -1 } != 2 { return 90 }

    // Maps (int keys, string keys, indefinite map)
    let map_int = match dec_det(mut p, "a201020304", empty) { Ok(v) => v, Err(_) => return 91 }
    let mv3 = match map_int.map_get_u64(3 as u64) { Some(v) => v, None => return 92 }
    if match mv3.as_u64() { Some(n) => n, None => 0 as u64 } != (4 as u64) { return 93 }

    let map_indef = match decode_hex(mut p, "bf61610161629f0203ffff", empty) { Ok(v) => v, Err(_) => return 94 }
    if match map_indef.map_len() { Some(n) => n, None => -1 } != 2 { return 95 }
    let mv_b = match map_indef.map_get_str("b") { Some(v) => v, None => return 96 }
    if match mv_b.array_len() { Some(n) => n, None => -1 } != 2 { return 97 }

    // -------------------------------------------------------------------------
    // 5. JSON interop (from_json deterministic key sorting + to_json RFC 8949 §6.1)
    // -------------------------------------------------------------------------
    let fj = match cbor::from_json(mut p, "{\"bb\":4,\"a\":1,\"aa\":3,\"b\":2,\"arr\":[0,true,null,-100,1.5]}") { Ok(v) => v, Err(_) => return 100 }
    // Verify Core Deterministic CBOR key order: "a", "b", "aa", "bb", "arr"
    let tj = match cbor::to_json(mut p, fj) { Ok(s) => s, Err(_) => return 101 }
    if !tj.eq("{\"a\":1,\"b\":2,\"aa\":3,\"bb\":4,\"arr\":[0,true,null,-100,1.5]}") { return 102 }

    // Byte string JSON conversion with tags 21/22/23
    let mut bw = match cbor::writer(mut p, 128) { Ok(w) => w, Err(_) => return 103 }
    if !bw.write_array_header(3 as u64) { return 104 }
    if !bw.write_bytes(hex_b(mut p, "fbff", empty)) { return 105 }
    if !bw.write_tag(22 as u64) { return 106 }
    if !bw.write_bytes(hex_b(mut p, "fbff", empty)) { return 107 }
    if !bw.write_tag(23 as u64) { return 108 }
    if !bw.write_bytes(hex_b(mut p, "fbff", empty)) { return 109 }
    let b_arr = match cbor::decode_deterministic(mut p, bw.as_bytes()) { Ok(v) => v, Err(_) => return 110 }
    let b_json = match cbor::to_json(mut p, b_arr) { Ok(s) => s, Err(_) => return 111 }
    if !b_json.eq("[\"-_8\",\"+/8=\",\"fbff\"]") { return 112 }

    // NotJsonRepresentable rejections
    match cbor::to_json(mut p, vu) { Err(cbor::NotJsonRepresentable) => (), _ => return 113 }
    match cbor::to_json(mut p, vs16) { Err(cbor::NotJsonRepresentable) => (), _ => return 114 }
    match cbor::to_json(mut p, map_int) { Err(cbor::NotJsonRepresentable) => (), _ => return 115 }
    match cbor::to_json(mut p, f32_nan) { Err(cbor::NotJsonRepresentable) => (), _ => return 116 }
    match cbor::to_json(mut p, f32_inf) { Err(cbor::NotJsonRepresentable) => (), _ => return 117 }
    match cbor::from_json(mut p, "{invalid") { Err(cbor::InvalidJson) => (), _ => return 118 }

    // -------------------------------------------------------------------------
    // 6. Malformed, truncated, depth-exceeded, & non-deterministic rejections
    // -------------------------------------------------------------------------
    match decode_hex(mut p, "", empty) { Err(cbor::UnexpectedEof) => (), _ => return 120 }
    match decode_hex(mut p, "18", empty) { Err(cbor::UnexpectedEof) => (), _ => return 121 }
    match decode_hex(mut p, "1901", empty) { Err(cbor::UnexpectedEof) => (), _ => return 122 }
    match decode_hex(mut p, "1a010203", empty) { Err(cbor::UnexpectedEof) => (), _ => return 123 }
    match decode_hex(mut p, "440102", empty) { Err(cbor::UnexpectedEof) => (), _ => return 124 }
    match decode_hex(mut p, "636162", empty) { Err(cbor::UnexpectedEof) => (), _ => return 125 }
    match decode_hex(mut p, "8201", empty) { Err(cbor::UnexpectedEof) => (), _ => return 126 }
    match decode_hex(mut p, "a101", empty) { Err(cbor::UnexpectedEof) => (), _ => return 127 }
    match decode_hex(mut p, "9f01", empty) { Err(cbor::UnexpectedEof) => (), _ => return 128 }
    match decode_hex(mut p, "5f4101", empty) { Err(cbor::UnexpectedEof) => (), _ => return 129 }
    match decode_hex(mut p, "0000", empty) { Err(cbor::TrailingBytes) => (), _ => return 130 }
    match decode_hex(mut p, "1c", empty) { Err(cbor::InvalidAdditionalInfo) => (), _ => return 131 }
    match decode_hex(mut p, "1f", empty) { Err(cbor::InvalidAdditionalInfo) => (), _ => return 132 }
    match decode_hex(mut p, "ff", empty) { Err(cbor::InvalidAdditionalInfo) => (), _ => return 133 }
    match decode_hex(mut p, "f818", empty) { Err(cbor::InvalidSimpleValue) => (), _ => return 134 }
    match decode_hex(mut p, "f81f", empty) { Err(cbor::InvalidSimpleValue) => (), _ => return 135 }
    match decode_hex(mut p, "62fffe", empty) { Err(cbor::InvalidUtf8) => (), _ => return 136 }
    match decode_hex(mut p, "7f616162fffeff", empty) { Err(cbor::InvalidUtf8) => (), _ => return 137 }
    match decode_hex(mut p, "5f6161ff", empty) { Err(cbor::InvalidIndefiniteChunk) => (), _ => return 138 }
    match decode_hex(mut p, "5f5fffff", empty) { Err(cbor::InvalidIndefiniteChunk) => (), _ => return 139 }
    match decode_hex(mut p, "bf6161ff", empty) { Err(cbor::OddIndefiniteMap) => (), _ => return 140 }

    // Depth limit check (custom max_depth = 3, plus > 128 default)
    let mut small_opts = cbor::default_options()
    small_opts.max_depth = 3
    // 3 nested arrays -> ok; 4 nested arrays -> DepthLimitExceeded
    match cbor::decode_with_options(mut p, hex_b(mut p, "81818100", empty), small_opts) { Ok(_) => (), Err(_) => return 141 }
    match cbor::decode_with_options(mut p, hex_b(mut p, "8181818100", empty), small_opts) { Err(cbor::DepthLimitExceeded) => (), _ => return 142 }
    let mut deep_buf = match Bytes::try_alloc(mut p, 130, 129 as u8) { Ok(b) => b, Err(_) => return 143 }
    let _ = core::set(mut deep_buf, 129, 0 as u8)
    match cbor::decode(mut p, deep_buf) { Err(cbor::DepthLimitExceeded) => (), _ => return 144 }

    // Deterministic mode rejections (RFC 8949 §4.2)
    match dec_det(mut p, "1817", empty) { Err(cbor::NonDeterministic) => (), _ => return 150 }
    match dec_det(mut p, "1900ff", empty) { Err(cbor::NonDeterministic) => (), _ => return 151 }
    match dec_det(mut p, "1a0000ffff", empty) { Err(cbor::NonDeterministic) => (), _ => return 152 }
    match dec_det(mut p, "9fff", empty) { Err(cbor::NonDeterministic) => (), _ => return 153 }
    match dec_det(mut p, "bfff", empty) { Err(cbor::NonDeterministic) => (), _ => return 154 }
    match dec_det(mut p, "5fff", empty) { Err(cbor::NonDeterministic) => (), _ => return 155 }
    match dec_det(mut p, "7fff", empty) { Err(cbor::NonDeterministic) => (), _ => return 156 }
    // Non-shortest float (1.5 encoded as f32 or f64, 100000.0 as f64, non-canonical NaN)
    match dec_det(mut p, "fa3fc00000", empty) { Err(cbor::NonDeterministic) => (), _ => return 157 }
    match dec_det(mut p, "fb3ff8000000000000", empty) { Err(cbor::NonDeterministic) => (), _ => return 158 }
    match dec_det(mut p, "fb40f86a0000000000", empty) { Err(cbor::NonDeterministic) => (), _ => return 159 }
    match dec_det(mut p, "f97e01", empty) { Err(cbor::NonDeterministic) => (), _ => return 160 }
    match dec_det(mut p, "fa7fc00000", empty) { Err(cbor::NonDeterministic) => (), _ => return 161 }
    // Out-of-order and duplicate map keys
    match dec_det(mut p, "a2616201616102", empty) { Err(cbor::NonDeterministic) => (), _ => return 162 }
    match dec_det(mut p, "a262616101616202", empty) { Err(cbor::NonDeterministic) => (), _ => return 163 }
    match dec_det(mut p, "a2616101616102", empty) { Err(cbor::NonDeterministic) => (), _ => return 164 }

    0
}
"#;

    run_on_all_backends("cbor_rfc8949", source);
}
