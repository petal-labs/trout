//! Surgical `trout.toml` manifest editing helpers for `trout add`, `trout remove`, and the
//! grants `trout add` and `trout update` write (`[capabilities]`, `[trust]`).

use crate::manifest::{
    DependencySource, DependencySpec, ManifestError, TroutManifest, strip_toml_comment,
};

/// Formats a `DependencySpec` as a canonical single-line TOML inline table entry.
pub fn format_dep_entry(spec: &DependencySpec) -> String {
    let mut fields = Vec::new();
    if let Some(pkg) = &spec.package
        && pkg != &spec.alias
    {
        fields.push(format!("package = \"{}\"", escape(pkg)));
    }
    if let Some(ver) = &spec.version {
        fields.push(format!("version = \"{}\"", escape(ver)));
    }
    match &spec.source {
        DependencySource::Path(p) => fields.push(format!("path = \"{}\"", escape(p))),
        DependencySource::Git { url, rev, tag } => {
            fields.push(format!("git = \"{}\"", escape(url)));
            if let Some(r) = rev {
                fields.push(format!("rev = \"{}\"", escape(r)));
            }
            if let Some(t) = tag {
                fields.push(format!("tag = \"{}\"", escape(t)));
            }
        }
        DependencySource::Workspace => fields.push("workspace = true".to_string()),
        DependencySource::Registry { .. } => {} // public registry is implied
    }
    if !spec.allow_effects.is_empty() {
        let mut effs = spec.allow_effects.clone();
        effs.sort();
        effs.dedup();
        let arr: Vec<String> = effs.iter().map(|e| format!("\"{}\"", escape(e))).collect();
        fields.push(format!("allow_effects = [{}]", arr.join(", ")));
    }
    format!("{} = {{ {} }}", spec.alias, fields.join(", "))
}

/// Inserts or updates a dependency entry under `[dependencies]` or `[dev-dependencies]`.
pub fn upsert_dependency_in_toml(src: &str, section_name: &str, spec: &DependencySpec) -> String {
    let new_line = format_dep_entry(spec);
    // First remove any existing inline entry or subtable `[<section>.<alias>]`
    let cleaned = remove_section_dep(src, section_name, &spec.alias).0;
    let target_header = format!("[{section_name}]");

    let mut lines: Vec<String> = cleaned.lines().map(String::from).collect();
    if let Some(hdr_idx) = lines.iter().position(|l| l.trim() == target_header) {
        // Find end of this section (right before the next `[section]` header)
        let mut insert_at = hdr_idx + 1;
        while insert_at < lines.len() {
            let trimmed = lines[insert_at].trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                break;
            }
            insert_at += 1;
        }
        // Step back over trailing blank lines inside this section
        while insert_at > hdr_idx + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }
        lines.insert(insert_at, new_line);
        let mut out = lines.join("\n");
        out.push('\n');
        return out;
    }

    let mut out = cleaned;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(&target_header);
    out.push('\n');
    out.push_str(&new_line);
    out.push('\n');
    out
}

/// Removes a dependency by `alias` from `[dependencies]` and/or `[dev-dependencies]`.
pub fn remove_dependency_from_toml(
    src: &str,
    alias: &str,
    dev_only: bool,
) -> Result<(String, &'static str), ManifestError> {
    if dev_only {
        let (updated, removed) = remove_section_dep(src, "dev-dependencies", alias);
        if removed {
            return Ok((updated, "dev-dependencies"));
        }
        return Err(ManifestError {
            code: "E0150",
            message: format!("dependency `{alias}` not found in `[dev-dependencies]`"),
        });
    }
    let (updated, removed) = remove_section_dep(src, "dependencies", alias);
    if removed {
        return Ok((updated, "dependencies"));
    }
    let (updated_dev, removed_dev) = remove_section_dep(src, "dev-dependencies", alias);
    if removed_dev {
        return Ok((updated_dev, "dev-dependencies"));
    }
    Err(ManifestError {
        code: "E0150",
        message: format!(
            "dependency `{alias}` not found in `[dependencies]` or `[dev-dependencies]`"
        ),
    })
}

fn remove_section_dep(src: &str, section_name: &str, alias: &str) -> (String, bool) {
    let target_section = format!("[{section_name}]");
    let target_subtable = format!("[{section_name}.{alias}]");
    let mut out_lines: Vec<String> = Vec::new();
    let mut current_section = String::new();
    let mut skipping_subtable = false;
    let mut removed = false;

    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed == target_subtable {
                skipping_subtable = true;
                removed = true;
                current_section = trimmed.to_string();
                continue;
            }
            skipping_subtable = false;
            current_section = trimmed.to_string();
            out_lines.push(line.to_string());
            continue;
        }
        if skipping_subtable {
            continue;
        }
        if current_section == target_section
            && let Some((lhs, _)) = trimmed.split_once('=')
            && lhs.trim() == alias
        {
            removed = true;
            continue;
        }
        out_lines.push(line.to_string());
    }

    let mut out = out_lines.join("\n");
    if src.ends_with('\n') || !out.is_empty() {
        out.push('\n');
    }
    (out, removed)
}

/// Adds `effects` to `[capabilities] <pkg>`, keeping the effects it already lists.
pub fn grant_capabilities_in_toml(
    src: &str,
    pkg: &str,
    effects: &[String],
) -> Result<String, ManifestError> {
    let manifest = TroutManifest::parse_toml(src)?;
    // The parser reads `"pkg"`, `'pkg'` and `pkg` as one key; this is its single entry.
    let current = manifest.capabilities.get(pkg).cloned().unwrap_or_default();
    set_table_key(
        src,
        "capabilities",
        pkg,
        &string_array(current.iter().chain(effects)),
    )
}

/// Adds `pkgs` to `[trust].ffi` (`unverified == false`) or `[trust].unverified`, keeping
/// the packages it already lists.
pub fn grant_trust_in_toml(
    src: &str,
    unverified: bool,
    pkgs: &[String],
) -> Result<String, ManifestError> {
    let manifest = TroutManifest::parse_toml(src)?;
    let (key, current) = if unverified {
        ("unverified", &manifest.trust_unverified)
    } else {
        ("ffi", &manifest.trust_ffi)
    };
    set_table_key(src, "trust", key, &string_array(current.iter().chain(pkgs)))
}

/// A sorted, deduplicated TOML string array.
fn string_array<'a>(items: impl Iterator<Item = &'a String>) -> String {
    let mut items: Vec<&String> = items.collect();
    items.sort();
    items.dedup();
    let quoted: Vec<String> = items.iter().map(|i| format!("\"{}\"", escape(i))).collect();
    format!("[{}]", quoted.join(", "))
}

/// The table a header line names (`[name]`, comments and spacing allowed), if it is one.
fn header_name(line: &str) -> Option<&str> {
    let code = strip_toml_comment(line).trim();
    code.strip_prefix('[')?
        .strip_suffix(']')
        .map(str::trim)
        .filter(|h| !h.starts_with('['))
}

/// The key of a `key = value` line, without quotes, and its value without the comment.
fn key_value(line: &str) -> Option<(&str, &str)> {
    let (lhs, value) = strip_toml_comment(line).split_once('=')?;
    let key = lhs.trim();
    let key = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .or_else(|| key.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')))
        .unwrap_or(key);
    Some((key, value.trim()))
}

/// Whether an array value opens more brackets than it closes on its line (strings
/// skipped): it continues on the next lines.
fn continues(value: &str) -> bool {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for ch in value.chars() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if in_str => escaped = true,
            '"' => in_str = !in_str,
            '[' if !in_str => depth += 1,
            ']' if !in_str => depth -= 1,
            _ => {}
        }
    }
    depth > 0 || value.starts_with("\"\"\"") || value.starts_with("'''")
}

/// Sets `key = value` in `[table]`: replaces the key's line in place, or appends it to the
/// table, or appends the table. Every other line is kept as it is. A value spanning
/// several lines is refused rather than half-replaced.
fn set_table_key(src: &str, table: &str, key: &str, value: &str) -> Result<String, ManifestError> {
    let entry = format!("{key} = {value}");
    let mut lines: Vec<String> = src.lines().map(String::from).collect();
    let Some(hdr_idx) = lines.iter().position(|l| header_name(l) == Some(table)) else {
        let mut out = src.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&format!("[{table}]\n{entry}\n"));
        return Ok(out);
    };
    let mut end = hdr_idx + 1;
    while end < lines.len() && header_name(&lines[end]).is_none() {
        end += 1;
    }
    let existing =
        (hdr_idx + 1..end).find(|&i| key_value(&lines[i]).is_some_and(|(k, _)| k == key));
    match existing {
        Some(i) => {
            if key_value(&lines[i]).is_some_and(|(_, v)| continues(v)) {
                return Err(ManifestError {
                    code: "E0149",
                    message: format!(
                        "cannot edit multi-line value `{key}` in [{table}]; edit trout.toml by hand"
                    ),
                });
            }
            lines[i] = entry;
        }
        None => {
            let mut at = end;
            while at > hdr_idx + 1 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, entry);
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_extend_capabilities_and_trust_and_keep_other_lines() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n# grants\n[capabilities]\nb = [\"FS\"] # kept\n\n[trust]\nffi = [\"z\"]\n\n[verify]\nstrict = true\n";
        let caps = grant_capabilities_in_toml(base, "c", &["Net".into()]).unwrap();
        assert!(
            caps.contains("[capabilities]\nb = [\"FS\"] # kept\nc = [\"Net\"]\n\n[trust]"),
            "{caps}"
        );
        let caps = grant_capabilities_in_toml(&caps, "b", &["Net".into(), "FS".into()]).unwrap();
        assert!(
            caps.contains("b = [\"FS\", \"Net\"]\nc = [\"Net\"]"),
            "{caps}"
        );
        let m = TroutManifest::parse_toml(&caps).unwrap();
        assert_eq!(m.capabilities["b"], vec!["FS", "Net"]);

        let trust = grant_trust_in_toml(&caps, false, &["a".into()]).unwrap();
        assert!(trust.contains("[trust]\nffi = [\"a\", \"z\"]\n"), "{trust}");
        let trust = grant_trust_in_toml(&trust, true, &["a".into()]).unwrap();
        assert!(
            trust.contains("ffi = [\"a\", \"z\"]\nunverified = [\"a\"]\n\n[verify]"),
            "{trust}"
        );
        assert!(trust.starts_with("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n# grants\n"));
        let m = TroutManifest::parse_toml(&trust).unwrap();
        assert_eq!(m.trust_ffi, vec!["a", "z"]);
        assert_eq!(m.trust_unverified, vec!["a"]);

        // Missing tables are appended.
        let plain = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
        let out = grant_capabilities_in_toml(plain, "c", &["Net".into()]).unwrap();
        assert_eq!(out, format!("{plain}\n[capabilities]\nc = [\"Net\"]\n"));
        let out = grant_trust_in_toml(plain, true, &["c".into()]).unwrap();
        assert_eq!(out, format!("{plain}\n[trust]\nunverified = [\"c\"]\n"));
    }

    #[test]
    fn grants_find_a_header_with_a_trailing_comment() {
        let src = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[trust] # reviewed\nffi = [\"z\"]\n\n[verify]  # strict\nstrict = true\n";
        let out = grant_trust_in_toml(src, true, &["a".into()]).unwrap();
        assert_eq!(
            out,
            src.replace("ffi = [\"z\"]\n", "ffi = [\"z\"]\nunverified = [\"a\"]\n")
        );
        assert_eq!(out.matches("[trust]").count(), 1, "{out}");
        TroutManifest::parse_toml(&out).unwrap();
    }

    #[test]
    fn grants_replace_a_quoted_key_instead_of_duplicating_it() {
        let src =
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[capabilities]\n\"c\" = [\"FS\"]\n";
        let out = grant_capabilities_in_toml(src, "c", &["Net".into()]).unwrap();
        assert!(
            out.ends_with("[capabilities]\nc = [\"FS\", \"Net\"]\n"),
            "{out}"
        );
        let m = TroutManifest::parse_toml(&out).unwrap();
        assert_eq!(m.capabilities["c"], vec!["FS", "Net"]);
        let src = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[trust]\n'ffi' = [\"z\"]\n";
        let out = grant_trust_in_toml(src, false, &["a".into()]).unwrap();
        assert!(out.ends_with("[trust]\nffi = [\"a\", \"z\"]\n"), "{out}");
    }

    /// A flag edit writes exactly what is in force plus what is flagged: the result never
    /// grants an effect that was neither.
    #[test]
    fn grant_edits_add_only_flagged_effects_to_what_is_in_force() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n";
        for caps in [
            "[capabilities]\n\"c\" = [\"FS\"]\nd = [\"IO\"]\n",
            "[capabilities]\n'c' = [\"FS\"] # note\n",
            "[capabilities] # grants\nc = [\"FS\"]\n",
            "",
        ] {
            let src = format!("{base}{caps}");
            let before = TroutManifest::parse_toml(&src).unwrap();
            let out = grant_capabilities_in_toml(&src, "c", &["Net".into()]).unwrap();
            let after = TroutManifest::parse_toml(&out).unwrap();
            let mut want: Vec<String> = before.capabilities.get("c").cloned().unwrap_or_default();
            want.push("Net".into());
            want.sort();
            assert_eq!(after.capabilities["c"], want, "{caps}");
            for (pkg, effs) in &before.capabilities {
                if pkg != "c" {
                    assert_eq!(&after.capabilities[pkg], effs, "{caps}");
                }
            }
            assert_eq!(
                after.capabilities.len(),
                before.capabilities.len().max(1),
                "{caps}"
            );
        }
    }

    #[test]
    fn grants_refuse_to_edit_a_multi_line_value() {
        let src =
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[trust]\nffi = [\n  \"z\",\n]\n";
        TroutManifest::parse_toml(src).unwrap();
        let err = grant_trust_in_toml(src, false, &["a".into()]).unwrap_err();
        assert_eq!(
            err.message,
            "cannot edit multi-line value `ffi` in [trust]; edit trout.toml by hand"
        );
        // Another key of the same table is still added.
        let out = grant_trust_in_toml(src, true, &["a".into()]).unwrap();
        assert!(
            out.ends_with("ffi = [\n  \"z\",\n]\nunverified = [\"a\"]\n"),
            "{out}"
        );
        let src = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[capabilities]\nc = [ # list\n  \"FS\" ]\n";
        TroutManifest::parse_toml(src).unwrap();
        let err = grant_capabilities_in_toml(src, "c", &["Net".into()]).unwrap_err();
        assert!(
            err.message
                .contains("multi-line value `c` in [capabilities]"),
            "{err}"
        );
    }

    #[test]
    fn upsert_and_remove_dependencies_preserve_manifest() {
        let base = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[verify]\nstrict = true\n";
        let spec = DependencySpec {
            alias: "calc".into(),
            package: None,
            version: Some("0.1.0".into()),
            source: DependencySource::Path("../calc".into()),
            allow_effects: vec!["Net".into()],
            line: 0,
        };
        let added = upsert_dependency_in_toml(base, "dependencies", &spec);
        assert!(added.contains("[dependencies]"));
        assert!(added.contains(
            "calc = { version = \"0.1.0\", path = \"../calc\", allow_effects = [\"Net\"] }"
        ));

        // Updating replaces in place
        let spec2 = DependencySpec {
            allow_effects: vec![],
            ..spec
        };
        let updated = upsert_dependency_in_toml(&added, "dependencies", &spec2);
        assert!(!updated.contains("allow_effects"));
        assert_eq!(updated.matches("calc =").count(), 1);

        // Removing deletes entry
        let (removed, sec) = remove_dependency_from_toml(&updated, "calc", false).unwrap();
        assert_eq!(sec, "dependencies");
        assert!(!removed.contains("calc ="));
        assert!(removed.contains("[verify]"));

        // Removing missing dep returns E0150
        assert_eq!(
            remove_dependency_from_toml(&removed, "calc", false)
                .unwrap_err()
                .code,
            "E0150"
        );

        // Formatting git/rev/tag/package/workspace entries & removing subtable / dev-dependencies
        let git_spec = DependencySpec {
            alias: "net".into(),
            package: Some("trout_net".into()),
            version: Some("1.0.0".into()),
            source: DependencySource::Git {
                url: "https://example.com/net".into(),
                rev: Some("deadbeef".into()),
                tag: Some("v1.0.0".into()),
            },
            allow_effects: vec!["Net".into()],
            line: 0,
        };
        let git_line = format_dep_entry(&git_spec);
        assert!(
            git_line.contains("package = \"trout_net\"")
                && git_line.contains("rev = \"deadbeef\"")
                && git_line.contains("tag = \"v1.0.0\"")
        );
        let ws_spec = DependencySpec {
            alias: "w".into(),
            package: None,
            version: None,
            source: DependencySource::Workspace,
            allow_effects: vec![],
            line: 0,
        };
        assert_eq!(format_dep_entry(&ws_spec), "w = { workspace = true }");

        let subtable_toml = "[package]\nname = \"a\"\n\n[dev-dependencies.mock]\npath = \"../mock\"\n\n[verify]\nstrict = true\n";
        let (rem_dev, sec_dev) = remove_dependency_from_toml(subtable_toml, "mock", true).unwrap();
        assert_eq!(sec_dev, "dev-dependencies");
        assert!(!rem_dev.contains("[dev-dependencies.mock]") && rem_dev.contains("[verify]"));
        assert_eq!(
            remove_dependency_from_toml(subtable_toml, "absent", true)
                .unwrap_err()
                .code,
            "E0150"
        );
        let (_, sec_auto) = remove_dependency_from_toml(subtable_toml, "mock", false).unwrap();
        assert_eq!(sec_auto, "dev-dependencies");
    }
}
