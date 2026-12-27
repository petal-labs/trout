mod wasm_support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use trout_check::TargetProfile;
use trout_mir::{interp::run_mir_main, lower_to_mir};

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "trout_std_xml_yaml_md_{label}_{}_{}",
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

    // 3. WebAssembly (when toolchain + runtime are installed)
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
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

const XML_SUITE: &str = r#"use std::str
use std::xml

fn main() -> i64 {
    pool p = StackPool::fixed(131072)

    // 1. Valid XML 1.0 + Namespaces 1.0 + entities + CDATA + comments + PIs + CRLF normalization
    let mut bom_bytes = match Bytes::try_alloc(mut p, 7, 0) { Ok(b) => b, Err(_) => return 90 }
    bom_bytes[0] = 239 as u8
    bom_bytes[1] = 187 as u8
    bom_bytes[2] = 191 as u8
    bom_bytes[3] = 60 as u8
    bom_bytes[4] = 97 as u8
    bom_bytes[5] = 47 as u8
    bom_bytes[6] = 62 as u8
    let bom_str = match Bytes::into_str(move bom_bytes) { Ok(s) => s, Err(_) => return 91 }
    if !match xml::parse(mut p, bom_str) { Ok(d) => match d.tag_name(d.root()) { Some(n) => n.eq("a"), None => false }, Err(_) => false } { return 92 }

    let sample = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\"?>\r\n<!-- top comment -->\r\n<root xmlns=\"urn:default\" xmlns:ns=\"urn:ns1\" xml:lang=\"en\" attr=\"a\tb\nc&#10;d&amp;&lt;&gt;&quot;&apos;\">\r\n  <item id=\"1\">hello &amp; &#65;&#x42;&#x1F41F;</item>\r\n  <ns:node ns:k=\"v\" plain=\"p\"><![CDATA[<not a tag> &amp;]]><?target data?></ns:node>\r\n  <inner xmlns=\"urn:inner\" xmlns:ns=\"urn:ns2\"><ns:leaf/><unscoped xmlns=\"\">raw</unscoped></inner>\r\n</root>"

    let doc = match xml::parse(mut p, sample) {
        Ok(d) => d,
        Err(_) => return 1,
    }
    let decl = match doc.decl() {
        Some(d) => d,
        None => return 2,
    }
    if !decl.version.eq("1.0") { return 3 }
    if !match decl.standalone { Some(b) => !b, None => false } { return 4 }

    let root = doc.root()
    if !match doc.namespace_uri(root) { Some(u) => u.eq("urn:default"), None => false } { return 5 }
    if !match doc.attr_ns(root, "http://www.w3.org/XML/1998/namespace", "lang") { Some(v) => v.eq("en"), None => false } { return 6 }
    // XML 1.0 §3.3.3 attribute whitespace normalization: raw \t and \n -> space, &#10; stays \n
    if !match doc.attr(root, "attr") { Some(v) => v.eq("a b c\nd&<>\"'"), None => false } { return 7 }

    let item = match doc.find_child_ns(root, "urn:default", "item") { Some(id) => id, None => return 8 }
    let item_txt = match doc.text(mut p, item) { Ok(t) => t, Err(_) => return 9 }
    if !item_txt.eq("hello & AB🐟") { return 10 }

    let ns_node = match doc.find_child_ns(root, "urn:ns1", "node") { Some(id) => id, None => return 11 }
    if !match doc.attr_ns(ns_node, "urn:ns1", "k") { Some(v) => v.eq("v"), None => false } { return 12 }
    // Unprefixed attributes never inherit default namespace
    if !match doc.attr_ns(ns_node, "", "plain") { Some(v) => v.eq("p"), None => false } { return 13 }
    if !match doc.attr_ns(ns_node, "urn:default", "plain") { None => true, Some(_) => false } { return 14 }
    let cd_txt = match doc.text(mut p, ns_node) { Ok(t) => t, Err(_) => return 15 }
    if !cd_txt.eq("<not a tag> &amp;") { return 16 }

    // Nested prefix shadowing & default namespace unbinding
    let inner = match doc.find_child_ns(root, "urn:inner", "inner") { Some(id) => id, None => return 17 }
    let leaf = match doc.find_child_ns(inner, "urn:ns2", "leaf") { Some(id) => id, None => return 18 }
    if !match doc.local_name(leaf) { Some(n) => n.eq("leaf"), None => false } { return 19 }
    let unscoped = match doc.find_child(inner, "unscoped") { Some(id) => id, None => return 20 }
    if !match doc.namespace_uri(unscoped) { Some(u) => u.eq(""), None => false } { return 21 }

    // 2. Round-trip via XmlWriter (compact & indented) + programmatic XmlWriter API
    let compact = match xml::serialize(mut p, doc) { Ok(s) => s, Err(_) => return 22 }
    let doc_rt = match xml::parse(mut p, compact) { Ok(d) => d, Err(_) => return 23 }
    let item_rt = match doc_rt.find_child(doc_rt.root(), "item") { Some(id) => id, None => return 24 }
    let txt_rt = match doc_rt.text(mut p, item_rt) { Ok(t) => t, Err(_) => return 25 }
    if !txt_rt.eq("hello & AB🐟") { return 26 }

    let pretty = match xml::serialize_pretty(mut p, doc, 2) { Ok(s) => s, Err(_) => return 27 }
    if str::find(pretty, "\n  <item") < 0 { return 28 }

    let mut w = match xml::writer_indented(mut p, 4096, 2) { Ok(v) => v, Err(_) => return 29 }
    if !match w.write_decl("1.0", Some("UTF-8"), None) { Ok(b) => b, Err(_) => false } { return 30 }
    if !match w.start_element("doc") { Ok(b) => b, Err(_) => false } { return 31 }
    if !match w.attr("k", "a&b\"<c>\n") { Ok(b) => b, Err(_) => false } { return 32 }
    if !match w.start_element("msg") { Ok(b) => b, Err(_) => false } { return 33 }
    if !match w.write_text("1 < 2 & 3 > 0") { Ok(b) => b, Err(_) => false } { return 34 }
    if !match w.end_element() { Ok(b) => b, Err(_) => false } { return 35 }
    if !match w.empty_element("done") { Ok(b) => b, Err(_) => false } { return 36 }
    if !match w.end_element() { Ok(b) => b, Err(_) => false } { return 37 }
    // Extra end_element must fail
    if !match w.end_element() { Err(xml::InvalidWriterState) => true, _ => false } { return 38 }
    let built = match w.finish(mut p) { Ok(s) => s, Err(_) => return 39 }
    let doc_built = match xml::parse(mut p, built) { Ok(d) => d, Err(_) => return 40 }
    if !match doc_built.attr(doc_built.root(), "k") { Some(v) => v.eq("a&b\"<c>\n"), None => false } { return 41 }

    // 3. Security & malformed rejection vectors
    let xxe = "<!DOCTYPE r [<!ENTITY x SYSTEM \"file:///etc/passwd\">]><r>&x;</r>"
    if !match xml::parse(mut p, xxe) { Err(xml::DtdNotAllowed) => true, _ => false } { return 42 }
    let laughs = "<!DOCTYPE lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;\">]><lolz>&lol2;</lolz>"
    if !match xml::parse(mut p, laughs) { Err(xml::DtdNotAllowed) => true, _ => false } { return 43 }
    if !match xml::parse(mut p, "<a b=\"&unknown;\"/>") { Err(xml::InvalidEntity) => true, _ => false } { return 44 }
    if !match xml::parse(mut p, "<a>&#0;</a>") { Err(xml::InvalidEntity) => true, _ => false } { return 45 }
    if !match xml::parse(mut p, "<a>&#xD800;</a>") { Err(xml::InvalidEntity) => true, _ => false } { return 46 }
    if !match xml::parse(mut p, "<a>]]></a>") { Err(xml::InvalidSyntax) => true, _ => false } { return 47 }
    if !match xml::parse(mut p, "<!-- bad -- comment --><a/>") { Err(xml::InvalidComment) => true, _ => false } { return 48 }
    if !match xml::parse(mut p, "<a b=\"x<y\"/>") { Err(xml::InvalidAttribute) => true, _ => false } { return 49 }
    if !match xml::parse(mut p, "<a x=\"1\" x=\"2\"/>") { Err(xml::DuplicateAttribute) => true, _ => false } { return 50 }
    if !match xml::parse(mut p, "<a xmlns:p=\"urn:u\" xmlns:q=\"urn:u\" p:x=\"1\" q:x=\"2\"/>") { Err(xml::DuplicateAttribute) => true, _ => false } { return 51 }
    if !match xml::parse(mut p, "<a xmlns:p=\"\"/>") { Err(xml::InvalidNamespace) => true, _ => false } { return 52 }
    if !match xml::parse(mut p, "<a xmlns:xml=\"urn:wrong\"/>") { Err(xml::InvalidNamespace) => true, _ => false } { return 53 }
    if !match xml::parse(mut p, "<a:b:c/>") { Err(xml::InvalidNamespace) => true, _ => false } { return 54 }
    if !match xml::parse(mut p, "<p:a/>") { Err(xml::UnboundPrefix) => true, _ => false } { return 55 }
    if !match xml::parse(mut p, "<a></b>") { Err(xml::MismatchedTag) => true, _ => false } { return 56 }
    if !match xml::parse(mut p, "<a><b></a>") { Err(xml::MismatchedTag) => true, _ => false } { return 57 }
    if !match xml::parse(mut p, "<a>") { Err(xml::UnclosedTag) => true, _ => false } { return 58 }
    if !match xml::parse(mut p, "<a/><b/>") { Err(xml::MultipleRoots) => true, _ => false } { return 59 }
    if !match xml::parse(mut p, "<!-- only comment -->") { Err(xml::MissingRoot) => true, _ => false } { return 60 }

    let mut d_opts = xml::options()
    d_opts.max_depth = 2
    if !match xml::parse_with(mut p, "<a><b><c/></b></a>", d_opts) { Err(xml::MaxDepthExceeded) => true, _ => false } { return 61 }

    let mut a_opts = xml::options()
    a_opts.max_attributes = 2
    if !match xml::parse_with(mut p, "<a x=\"1\" y=\"2\" z=\"3\"/>", a_opts) { Err(xml::MaxAttributesExceeded) => true, _ => false } { return 62 }

    // 4. Clean PoolFull handling
    pool tiny = StackPool::fixed(24)
    if !match xml::parse(mut tiny, "<root><child>hello world</child></root>") { Err(xml::XmlPoolFull) => true, _ => false } { return 63 }

    0
}
"#;

const YAML_SUITE: &str = r#"use std::json
use std::math
use std::str
use std::yaml

fn main() -> i64 {
    pool p = StackPool::fixed(524288)

    // 1. YAML 1.2 Core Schema types + no YAML 1.1 coercion footguns
    let core_src = "n1: ~\nn2: null\nn3: Null\nn4: NULL\nn5:\nb1: true\nb2: True\nb3: TRUE\nb4: false\nb5: False\nb6: FALSE\ny1: yes\ny2: no\ny3: Yes\ny4: No\ny5: on\ny6: off\ny7: y\ny8: n\nsexag: 12:34\nsexag2: 1:20:30\ndec_zero: 010\noct_val: 0o10\nhex_val: 0x1f\nneg_val: -42\nfl1: .5\nfl2: 1.\nfl3: -2.5e2\nfl_inf: .inf\nfl_ninf: -.INF\nfl_nan: .NaN\nq1: \"true\"\nq2: 'null'\nq3: \"123\"\ntagged_str: !!str 999\ntagged_int: !!int 77\n"
    let doc = match yaml::parse(mut p, core_src) { Ok(d) => d, Err(_) => return 1 }
    let r = doc.root()

    if !doc.is_null(match doc.field(r, "n1") { Some(v) => v, None => return 2 }) { return 3 }
    if !doc.is_null(match doc.field(r, "n5") { Some(v) => v, None => return 4 }) { return 5 }
    if !match doc.as_bool(match doc.field(r, "b2") { Some(v) => v, None => return 6 }) { Some(b) => b, None => false } { return 7 }
    if !match doc.as_bool(match doc.field(r, "b6") { Some(v) => v, None => return 8 }) { Some(b) => !b, None => false } { return 9 }

    // YAML 1.1 booleans & sexagesimals stay Strings!
    if !match doc.as_str(match doc.field(r, "y1") { Some(v) => v, None => return 10 }) { Some(s) => s.eq("yes"), None => false } { return 11 }
    if !match doc.as_str(match doc.field(r, "y2") { Some(v) => v, None => return 12 }) { Some(s) => s.eq("no"), None => false } { return 13 }
    if !match doc.as_str(match doc.field(r, "y5") { Some(v) => v, None => return 14 }) { Some(s) => s.eq("on"), None => false } { return 15 }
    if !match doc.as_str(match doc.field(r, "y6") { Some(v) => v, None => return 16 }) { Some(s) => s.eq("off"), None => false } { return 17 }
    if !match doc.as_str(match doc.field(r, "sexag") { Some(v) => v, None => return 18 }) { Some(s) => s.eq("12:34"), None => false } { return 19 }
    if !match doc.as_str(match doc.field(r, "sexag2") { Some(v) => v, None => return 20 }) { Some(s) => s.eq("1:20:30"), None => false } { return 21 }

    // Numeric Core Schema semantics
    if !match doc.as_i64(match doc.field(r, "dec_zero") { Some(v) => v, None => return 22 }) { Some(n) => n == 10, None => false } { return 23 }
    if !match doc.as_i64(match doc.field(r, "oct_val") { Some(v) => v, None => return 24 }) { Some(n) => n == 8, None => false } { return 25 }
    if !match doc.as_i64(match doc.field(r, "hex_val") { Some(v) => v, None => return 26 }) { Some(n) => n == 31, None => false } { return 27 }
    if !match doc.as_i64(match doc.field(r, "neg_val") { Some(v) => v, None => return 28 }) { Some(n) => n == -42, None => false } { return 29 }
    if !match doc.as_f64(match doc.field(r, "fl1") { Some(v) => v, None => return 30 }) { Some(x) => x == 0.5, None => false } { return 31 }
    if !match doc.as_f64(match doc.field(r, "fl2") { Some(v) => v, None => return 32 }) { Some(x) => x == 1.0, None => false } { return 33 }
    if !match doc.as_f64(match doc.field(r, "fl3") { Some(v) => v, None => return 34 }) { Some(x) => x == -250.0, None => false } { return 35 }
    if !match doc.as_f64(match doc.field(r, "fl_inf") { Some(v) => v, None => return 36 }) { Some(x) => math::is_infinite(x) && x > 0.0, None => false } { return 37 }
    if !match doc.as_f64(match doc.field(r, "fl_ninf") { Some(v) => v, None => return 38 }) { Some(x) => math::is_infinite(x) && x < 0.0, None => false } { return 39 }
    if !match doc.as_f64(match doc.field(r, "fl_nan") { Some(v) => v, None => return 40 }) { Some(x) => math::is_nan(x), None => false } { return 41 }
    if !match doc.as_str(match doc.field(r, "tagged_str") { Some(v) => v, None => return 42 }) { Some(s) => s.eq("999"), None => false } { return 43 }
    if !match doc.as_i64(match doc.field(r, "tagged_int") { Some(v) => v, None => return 44 }) { Some(n) => n == 77, None => false } { return 45 }

    // Non-finite floats cannot convert to JSON
    if !match yaml::to_json(mut p, doc) { Err(yaml::NonFiniteFloatForJson) => true, _ => false } { return 46 }

    // 2. Block scalars, collections, quotes, comments, anchors/aliases, to_json + std::json validation, and round-trip
    let rich = "title: \"Hello \\u00E9\\U0001F41F\"\nsingle: 'it''s fine'\nlit: |\n  a\n  b\nlit_strip: |-\n  trimmed\nlit_keep: |+\n  kept\n\nfolded: >\n  one\n  two\n\n  three\nitems:\n- name: alpha\n  nums: [1, 2, 3,]\n- name: beta\n  nums: {k: true, empty:}\nshared: &def\n  host: localhost\n  port: 8080\nservice: *def\n"
    let rdoc = match yaml::parse(mut p, rich) { Ok(d) => d, Err(_) => return 47 }
    let rr = rdoc.root()
    if !match rdoc.as_str(match rdoc.field(rr, "title") { Some(v) => v, None => return 48 }) { Some(s) => s.eq("Hello é🐟"), None => false } { return 49 }
    if !match rdoc.as_str(match rdoc.field(rr, "single") { Some(v) => v, None => return 50 }) { Some(s) => s.eq("it's fine"), None => false } { return 51 }
    if !match rdoc.as_str(match rdoc.field(rr, "lit") { Some(v) => v, None => return 52 }) { Some(s) => s.eq("a\nb\n"), None => false } { return 53 }
    if !match rdoc.as_str(match rdoc.field(rr, "lit_strip") { Some(v) => v, None => return 54 }) { Some(s) => s.eq("trimmed"), None => false } { return 55 }
    if !match rdoc.as_str(match rdoc.field(rr, "lit_keep") { Some(v) => v, None => return 56 }) { Some(s) => s.eq("kept\n\n"), None => false } { return 57 }
    if !match rdoc.as_str(match rdoc.field(rr, "folded") { Some(v) => v, None => return 58 }) { Some(s) => s.eq("one two\nthree\n"), None => false } { return 59 }

    let svc = match rdoc.field(rr, "service") { Some(v) => v, None => return 60 }
    if !match rdoc.as_i64(match rdoc.field(svc, "port") { Some(v) => v, None => return 61 }) { Some(n) => n == 8080, None => false } { return 62 }

    // to_json produces valid RFC 8259 JSON parseable by std::json
    let json_s = match yaml::to_json(mut p, rdoc) { Ok(s) => s, Err(_) => return 63 }
    let jval = match json::parse(mut p, json_s) { Ok(v) => v, Err(_) => return 64 }
    let jsvc = match jval.field("service") { Some(v) => v, None => return 65 }
    if !match jsvc.field("port") { Some(v) => match v.as_i64() { Some(n) => n == 8080, None => false }, None => false } { return 66 }

    // YamlWriter / serialize round-trip preserves types (including quoted "true"/"42")
    let rt_in = "s_bool: \"true\"\ns_num: \"42\"\ns_null: \"null\"\nreal_bool: true\nreal_num: 42\nlist: [1, \"two\", null]\n"
    let rt1 = match yaml::parse(mut p, rt_in) { Ok(d) => d, Err(_) => return 67 }
    let serialized = match yaml::serialize(mut p, rt1) { Ok(s) => s, Err(_) => return 68 }
    let rt2 = match yaml::parse(mut p, serialized) { Ok(d) => d, Err(_) => return 69 }
    if !match rt2.as_str(match rt2.field(rt2.root(), "s_bool") { Some(v) => v, None => return 70 }) { Some(s) => s.eq("true"), None => false } { return 71 }
    if !match rt2.as_bool(match rt2.field(rt2.root(), "real_bool") { Some(v) => v, None => return 72 }) { Some(b) => b, None => false } { return 73 }

    // 3. Multi-document streams
    let multi = "%YAML 1.2\n---\nfirst: 1\n...\n---\nsecond: [a, b]\n...\n---\nnull\n"
    if !match yaml::parse(mut p, multi) { Err(yaml::MultipleDocuments) => true, _ => false } { return 74 }
    let stream = match yaml::parse_all(mut p, multi) { Ok(d) => d, Err(_) => return 75 }
    if stream.doc_count() != 3 { return 76 }
    let d0 = match stream.doc_root(0) { Some(id) => id, None => return 77 }
    let d2 = match stream.doc_root(2) { Some(id) => id, None => return 78 }
    if !match stream.as_i64(match stream.field(d0, "first") { Some(v) => v, None => return 79 }) { Some(n) => n == 1, None => false } { return 80 }
    if !stream.is_null(d2) { return 81 }

    // 4. Security: cycles, billion-laughs bombs, nesting depth, tabs, PoolFull
    if !match yaml::parse(mut p, "a: &a\n  self: *a\n") { Err(yaml::AliasCycle) => true, _ => false } { return 82 }
    if !match yaml::parse(mut p, "&x [*x]") { Err(yaml::AliasCycle) => true, _ => false } { return 83 }
    if !match yaml::parse(mut p, "x: *nope\n") { Err(yaml::UndefinedAlias) => true, _ => false } { return 84 }
    let bomb = "a: &a [1,1,1,1]\nb: &b [*a,*a,*a,*a]\nc: &c [*b,*b,*b,*b]\nd: &d [*c,*c,*c,*c]\ne: &e [*d,*d,*d,*d]\nf: [*e,*e,*e,*e]\n"
    if !match yaml::parse(mut p, bomb) { Err(yaml::AliasBudgetExceeded) => true, _ => false } { return 85 }

    let mut d_opts = yaml::options()
    d_opts.max_depth = 3
    if !match yaml::parse_with(mut p, "[[[[0]]]]", d_opts) { Err(yaml::MaxDepthExceeded) => true, _ => false } { return 86 }
    if !match yaml::parse(mut p, "a:\n\tb: 1\n") { Err(yaml::InvalidIndentation) => true, _ => false } { return 87 }

    pool tiny = StackPool::fixed(32)
    if !match yaml::parse(mut tiny, "a: 1\nb: 2\nc: 3\n") { Err(yaml::YamlPoolFull) => true, _ => false } { return 88 }

    0
}
"#;

const MARKDOWN_SUITE: &str = r##"use std::markdown
use std::str

fn main() -> i64 {
    pool p = StackPool::fixed(262144)

    // 1. CommonMark 0.31.2 core spec features
    let cm = "# ATX 1\n## ATX 2 ##\n\nSetext 1\n========\n\nSetext 2\n--------\n\nPara with *em*, **strong**, _u_em_, __u_str__, foo_bar_baz, `code`, `` `nested` ``, \\*esc\\*, &amp; &copy; &#65; &#x42; &#0;.\nLine2  \nHardBreak\\\nAfterHard\n\n[inline](https://example.com/p(1) \"T\") ![alt](https://example.com/i.png) [ref][R1] [r1][] [R1] <https://auto.test> <a@b.org>\n\n> Quote\n> > Nested quote\n\n- tight 1\n- tight 2\n\n3. start three\n\n4. loose four\n\n    indented code\n\n~~~trout\nfn main() -> i64 { 0 }\n~~~\n\n***\n\n[r1]: https://ref.test \"Ref Title\"\n"

    let doc = match markdown::parse(mut p, cm) { Ok(d) => d, Err(_) => return 1 }
    let html = match markdown::to_html(mut p, doc) { Ok(h) => h, Err(_) => return 2 }

    if str::find(html, "<h1>ATX 1</h1>\n") < 0 { return 3 }
    if str::find(html, "<h2>ATX 2</h2>\n") < 0 { return 4 }
    if str::find(html, "<h1>Setext 1</h1>\n") < 0 { return 5 }
    if str::find(html, "<h2>Setext 2</h2>\n") < 0 { return 6 }
    if str::find(html, "<em>em</em>") < 0 { return 7 }
    if str::find(html, "<strong>strong</strong>") < 0 { return 8 }
    // Intraword underscores MUST NOT trigger emphasis
    if str::find(html, "foo_bar_baz") < 0 { return 9 }
    if str::find(html, "<code>`nested`</code>") < 0 { return 10 }
    if str::find(html, "*esc*") < 0 { return 11 }
    let mut fffd_b = match Bytes::try_alloc(mut p, 4, 0) { Ok(b) => b, Err(_) => return 90 }
    fffd_b[0] = 239 as u8
    fffd_b[1] = 191 as u8
    fffd_b[2] = 189 as u8
    fffd_b[3] = 46 as u8
    let fffd_dot = match Bytes::into_str(move fffd_b) { Ok(s) => s, Err(_) => return 91 }
    if str::find(html, "&amp; © A B ") < 0 || str::find(html, fffd_dot) < 0 { return 12 }
    if str::find(html, "Line2<br />\nHardBreak<br />\nAfterHard") < 0 { return 13 }
    if str::find(html, "<a href=\"https://example.com/p(1)\" title=\"T\">inline</a>") < 0 { return 14 }
    if str::find(html, "<img src=\"https://example.com/i.png\" alt=\"alt\" />") < 0 { return 15 }
    if str::find(html, "<a href=\"https://ref.test\" title=\"Ref Title\">ref</a>") < 0 { return 16 }
    if str::find(html, "<a href=\"https://auto.test\">https://auto.test</a>") < 0 { return 17 }
    if str::find(html, "<a href=\"mailto:a@b.org\">a@b.org</a>") < 0 { return 18 }
    if str::find(html, "<blockquote>\n<p>Quote</p>\n<blockquote>\n<p>Nested quote</p>\n</blockquote>\n</blockquote>\n") < 0 { return 19 }
    if str::find(html, "<ul>\n<li>tight 1</li>\n<li>tight 2</li>\n</ul>\n") < 0 { return 20 }
    if str::find(html, "<ol start=\"3\">\n<li>\n<p>start three</p>\n</li>\n") < 0 { return 21 }
    if str::find(html, "<pre><code class=\"language-trout\">fn main() -&gt; i64 { 0 }\n</code></pre>\n") < 0 { return 22 }
    if str::find(html, "<hr />\n") < 0 { return 23 }

    // Flat arena slices accessible directly
    if doc.blocks.len < 10 || doc.inlines.len < 10 { return 24 }
    let plain = match markdown::to_plain_text(mut p, doc) { Ok(s) => s, Err(_) => return 25 }
    if str::find(plain, "ATX 1\n") < 0 { return 26 }

    // 2. GFM extensions (tables, strikethrough, task lists, autolinks)
    let gfm_src = "| Left | Center | Right |\n| :--- | :---: | ---: |\n| a\\|b | ~~del~~ | *ok* |\n| short |\n\n- [x] Done\n- [X] Also done\n- [ ] Open\n\nSee www.trout.dev/guide. and https://example.com/x(1)!\n"

    // Pure CommonMark leaves GFM features disabled
    let cm_only = match markdown::parse(mut p, gfm_src) { Ok(d) => d, Err(_) => return 27 }
    let cm_html = match markdown::to_html(mut p, cm_only) { Ok(h) => h, Err(_) => return 28 }
    if str::find(cm_html, "<table>") >= 0 { return 29 }
    if str::find(cm_html, "<del>") >= 0 { return 30 }
    if str::find(cm_html, "checkbox") >= 0 { return 31 }

    // GFM options enable all four extensions
    let gdoc = match markdown::parse_with(mut p, gfm_src, markdown::gfm_options()) { Ok(d) => d, Err(_) => return 32 }
    let ghtml = match markdown::to_html(mut p, gdoc) { Ok(h) => h, Err(_) => return 33 }
    if str::find(ghtml, "<th align=\"left\">Left</th>\n<th align=\"center\">Center</th>\n<th align=\"right\">Right</th>\n") < 0 { return 34 }
    if str::find(ghtml, "<td align=\"left\">a|b</td>\n") < 0 { return 35 }
    if str::find(ghtml, "<td align=\"center\"><del>del</del></td>\n") < 0 { return 36 }
    if str::find(ghtml, "<td align=\"right\"><em>ok</em></td>\n") < 0 { return 37 }
    if str::find(ghtml, "<input checked=\"\" disabled=\"\" type=\"checkbox\" /> Done") < 0 { return 38 }
    if str::find(ghtml, "<input checked=\"\" disabled=\"\" type=\"checkbox\" /> Also done") < 0 { return 39 }
    if str::find(ghtml, "<input disabled=\"\" type=\"checkbox\" /> Open") < 0 { return 40 }
    if str::find(ghtml, "<a href=\"http://www.trout.dev/guide\">www.trout.dev/guide</a>.") < 0 { return 41 }
    if str::find(ghtml, "<a href=\"https://example.com/x(1)\">https://example.com/x(1)</a>!") < 0 { return 42 }

    // 3. Safe-by-default HTML neutralization (raw HTML + dangerous schemes + entity-obfuscated schemes)
    let xss = "<script>evil()</script>\n\n<img src=x onerror=alert(1)> [a](javascript:alert(1)) [b](&#106;avascript:alert(2)) [c](VbScRiPt:x) [d](data:text/html,<svg>) ![ok](data:image/png;base64,AA==) [rel](/safe/path)\n"
    let xdoc = match markdown::parse(mut p, xss) { Ok(d) => d, Err(_) => return 43 }
    let safe_h = match markdown::to_html(mut p, xdoc) { Ok(h) => h, Err(_) => return 44 }
    if str::find(safe_h, "<script>") >= 0 { return 45 }
    if str::find(safe_h, "&lt;script&gt;evil()&lt;/script&gt;") < 0 { return 46 }
    if str::find(safe_h, "&lt;img src=x onerror=alert(1)&gt;") < 0 { return 47 }
    if str::find(safe_h, "javascript:") >= 0 { return 48 }
    if str::find(safe_h, "VbScRiPt:") >= 0 { return 49 }
    if str::find(safe_h, "data:text/html") >= 0 { return 50 }
    if str::find(safe_h, "<a href=\"\">a</a>") < 0 { return 51 }
    if str::find(safe_h, "<a href=\"\">b</a>") < 0 { return 52 }
    if str::find(safe_h, "<img src=\"data:image/png;base64,AA==\" alt=\"ok\" />") < 0 { return 53 }
    if str::find(safe_h, "<a href=\"/safe/path\">rel</a>") < 0 { return 54 }

    // Opt-in unsafe raw HTML rendering
    let mut uopts = markdown::html_options()
    uopts.safe_html = false
    let raw_h = match markdown::to_html_with(mut p, xdoc, uopts) { Ok(h) => h, Err(_) => return 55 }
    if str::find(raw_h, "<script>evil()</script>") < 0 { return 56 }

    // 4. Nesting depth cap & clean PoolFull
    let mut dopts = markdown::options()
    dopts.max_depth = 2
    if !match markdown::parse_with(mut p, "> > > too deep", dopts) { Err(markdown::MaxDepthExceeded) => true, _ => false } { return 57 }

    pool tiny = StackPool::fixed(32)
    if !match markdown::parse(mut tiny, "# Title\n\nParagraph text here.") { Err(markdown::MarkdownPoolFull) => true, _ => false } { return 58 }

    0
}
"##;

#[test]
fn std_xml_cross_backend() {
    run_on_all_backends("std_xml_suite", XML_SUITE);
}

#[test]
fn std_yaml_cross_backend() {
    run_on_all_backends("std_yaml_suite", YAML_SUITE);
}

#[test]
fn std_markdown_cross_backend() {
    run_on_all_backends("std_markdown_suite", MARKDOWN_SUITE);
}
