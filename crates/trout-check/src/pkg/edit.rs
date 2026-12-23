//! Surgical `trout.toml` manifest editing helpers for `trout add` and `trout remove`.

use crate::manifest::{DependencySource, DependencySpec, ManifestError};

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

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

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
