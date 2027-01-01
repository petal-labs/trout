//! Package module units and their stable internal linkage spelling.

use crate::manifest::ManifestError;
use std::collections::BTreeMap;
use trout_syntax::ast::*;

#[derive(Debug, Clone)]
pub struct BoundUnit {
    pub path: std::path::PathBuf,
    pub source: String,
    pub ast: SourceFile,
    /// Resolved package name followed by the canonical module segments.
    pub module_key: String,
    pub is_dependency: bool,
    pub dep_aliases: std::sync::Arc<BTreeMap<String, String>>,
}

pub(crate) fn encode_segment(s: &str) -> String {
    if s.starts_with(|c: char| c.is_ascii_digit())
        || s.contains("__")
        || s.starts_with('_')
        || s.ends_with('_')
        || s.chars().any(|c| !c.is_ascii_alphanumeric() && c != '_')
    {
        format!(
            "{}x{}",
            s.len(),
            s.as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    } else {
        s.to_owned()
    }
}

/// Encodes a package module + symbol into a deterministic internal identifier.
pub fn qualified_pkg_symbol(module_key: &str, name: &str) -> String {
    let mut parts = vec!["pkg".to_string()];
    for seg in module_key.split("::") {
        parts.push(encode_segment(seg));
    }
    parts.push(encode_segment(name));
    parts.join("__")
}

/// Decodes a `pkg__...` internal identifier back to a human-readable `pkg::symbol` display form
/// when possible (for diagnostics and `trust-audit`).
pub fn display_pkg_symbol(mangled: &str, fallback_pkg: Option<&str>) -> String {
    if let Some(rest) = mangled.strip_prefix("pkg__") {
        let parts: Vec<String> = rest.split("__").map(decode_segment).collect();
        return parts.join("::");
    }
    match fallback_pkg {
        Some(pkg) if !mangled.contains("::") => format!("{pkg}::{mangled}"),
        _ => mangled.to_string(),
    }
}

fn decode_segment(seg: &str) -> String {
    if let Some((len_s, hex)) = seg.split_once('x')
        && let Ok(expected_len) = len_s.parse::<usize>()
        && expected_len.checked_mul(2) == Some(hex.len())
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let mut bytes = Vec::with_capacity(expected_len);
        for pair in hex.as_bytes().as_chunks::<2>().0 {
            if let Ok(s) = std::str::from_utf8(pair)
                && let Ok(v) = u8::from_str_radix(s, 16)
            {
                bytes.push(v);
            }
        }
        if let Ok(decoded) = String::from_utf8(bytes) {
            return decoded;
        }
    }
    seg.to_string()
}

/// Link a set of package units using the same import graph as the project loader.
pub fn link_packages(mut units: Vec<BoundUnit>) -> Result<Vec<BoundUnit>, ManifestError> {
    crate::imports::workspace(&mut units)?;
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use trout_syntax::parse_source;

    #[test]
    fn binds_cross_package_calls_structs_aliases_and_rejects_private_access() {
        let dep_ast = parse_source(
            "pub const BASE: i64 = 10\n\
             pub type Score = i64\n\
             pub enum Kind { Small(i64), Large }\n\
             pub struct Pair { x: i64, y: i64 }\n\
             impl Pair {\n\
                 pub fn total(self) -> i64 { self.x + self.y }\n\
             }\n\
             pub ghost fn nonneg(x: i64) -> bool { x >= 0 }\n\
             pub spec calc.api {\n\
                 pub fn make_sum(a: i64, b: i64) -> i64 ens nonneg(ret)\n\
             }\n\
             fn secret() -> i64 { 7 }\n\
             pub fn make_sum(a: i64, b: i64) -> i64 {\n\
                 let f = |v| v + BASE\n\
                 let k = Small(a)\n\
                 let mut acc = match k {\n\
                     Small(n) => f(n),\n\
                     Large => 0,\n\
                 }\n\
                 for i in 0..2 { acc += i }\n\
                 while acc < 0 { acc += 1 }\n\
                 let arr: [i64; 2] = [acc, b]\n\
                 let (t0, _t1): (i64, i64) = (arr[0], b)\n\
                 let _c = (t0 as i64) + secret()\n\
                 if a > 0 { acc + b } else { b }\n\
             }\n",
        )
        .unwrap();
        let sub_ast = parse_source("pub fn sub_val() -> i64 { 42 }\n").unwrap();
        let app_ast = parse_source(
            "use my_calc as c\n\
             use my_calc::ops\n\
             use my_calc::make_sum as sum_fn\n\
             pub fn helper(cb: fn(i64) -> c::Score, d: dyn c::calc::api) -> (c::Pair, i64) {\n\
                 let p = c::Pair { x: 1, y: 2 }\n\
                 let k = c::Kind::Small(p.total())\n\
                 let v = match k {\n\
                     c::Kind::Small(n) => n,\n\
                     c::Kind::Large => 0,\n\
                 }\n\
                 let _ = cb(v)\n\
                 (p, sum_fn(p.x, ops::sub_val()))\n\
             }\n\
             pub fn async_check(mut tasks: TaskPool) ! Async {\n\
                 async scope(mut tasks) |s| {\n\
                     let _ = s.spawn(c::make_sum(1, 2))\n\
                     let _ = c::make_sum(1, 2).await\n\
                 }\n\
             }\n",
        )
        .unwrap();
        let linked = link_packages(vec![
            BoundUnit {
                path: PathBuf::from("my-calc/src/ops.tr"),
                source: String::new(),
                ast: sub_ast,
                module_key: "my-calc::ops".into(),
                is_dependency: true,
                dep_aliases: BTreeMap::new().into(),
            },
            BoundUnit {
                path: PathBuf::from("my-calc/src/lib.tr"),
                source: String::new(),
                ast: dep_ast,
                module_key: "my-calc".into(),
                is_dependency: true,
                dep_aliases: BTreeMap::new().into(),
            },
            BoundUnit {
                path: PathBuf::from("app/src/main.tr"),
                source: String::new(),
                ast: app_ast,
                module_key: "app".into(),
                is_dependency: false,
                dep_aliases: BTreeMap::from([("my_calc".into(), "my-calc".into())]).into(),
            },
        ])
        .unwrap();

        let formatted_dep = trout_syntax::format_file(&linked[1].ast);
        let formatted_app = trout_syntax::format_file(&linked[2].ast);
        let mangled_sum = qualified_pkg_symbol("my-calc", "make_sum");
        assert!(formatted_dep.contains(&mangled_sum));
        assert!(formatted_app.contains(&mangled_sum));
        assert_eq!(display_pkg_symbol(&mangled_sum, None), "my-calc::make_sum");
        assert_eq!(display_pkg_symbol("raw_fn", Some("dep")), "dep::raw_fn");

        // Private symbol access, reserved `pkg__` prefix, duplicate decl, and duplicate alias MUST fail
        let bad_cases = [
            (
                "fn secret() -> i64 { 1 }\n",
                "use calc\npub fn main() -> i64 { calc::secret() }\n",
            ),
            (
                "pub fn pkg__forged() -> i64 { 1 }\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "trusted extern \"C\" {\n    fn pkg__x__y() -> i64 ! FFI\n}\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "trusted extern \"C\" {\n    fn pkg__x__y() -> i64 ! FFI\n}\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\npub fn a() -> i64 { 2 }\n",
                "pub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "use calc as x\nuse calc as x\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "use calc::missing\npub fn main() -> i64 { 0 }\n",
            ),
            (
                "pub fn a() -> i64 { 1 }\n",
                "pub fn main() -> i64 { pkg__calc__a() }\n",
            ),
        ];
        for (dep_s, app_s) in bad_cases {
            let err = link_packages(vec![
                BoundUnit {
                    path: PathBuf::from("calc/src/lib.tr"),
                    source: String::new(),
                    ast: parse_source(dep_s).unwrap(),
                    module_key: "calc".into(),
                    is_dependency: true,
                    dep_aliases: BTreeMap::new().into(),
                },
                BoundUnit {
                    path: PathBuf::from("app/src/main.tr"),
                    source: String::new(),
                    ast: parse_source(app_s).unwrap(),
                    module_key: "app".into(),
                    is_dependency: false,
                    dep_aliases: BTreeMap::from([("calc".into(), "calc".into())]).into(),
                },
            ])
            .unwrap_err();
            assert_eq!(err.code, "E0150");
        }
    }
}
