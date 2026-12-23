//! Canonical registry package names and portable identity.

use crate::error::{ErrorKind, Result, err};
use std::fmt;

/// Names no publisher may ever own.
pub const BUILTIN_RESERVED: &[&str] = &["std", "core", "trout"];

pub const MAX_NAME_LEN: usize = 64;

/// A canonical package name: ASCII `[a-z][a-z0-9-]*`, 1–64 bytes, with no leading,
/// trailing or consecutive `-`. Other spellings are rejected, never folded, so each
/// package has exactly one name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageName(String);

impl PackageName {
    pub fn parse(text: &str) -> Result<Self> {
        let b = text.as_bytes();
        let why = if b.is_empty() || b.len() > MAX_NAME_LEN {
            Some("must be 1 to 64 characters")
        } else if !b[0].is_ascii_lowercase() {
            Some("must start with a lowercase ASCII letter")
        } else if !b
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        {
            Some("may contain only lowercase ASCII letters, digits and `-`")
        } else if b.ends_with(b"-") || text.contains("--") {
            Some("may not end with `-` or contain `--`")
        } else {
            None
        };
        match why {
            Some(w) => err(
                ErrorKind::Name,
                format!("invalid package name `{text}`: {w}"),
            ),
            None => Ok(Self(text.to_string())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The Trout import identifier: `-` becomes `_`. Injective because `_` is not
    /// allowed in package names.
    pub fn import_ident(&self) -> String {
        self.0.replace('-', "_")
    }

    /// The sparse index path for this package, following the cargo prefix layout.
    pub fn index_path(&self) -> String {
        let n = &self.0;
        let prefix = match n.len() {
            1 => "1".to_string(),
            2 => "2".to_string(),
            3 => format!("3/{}", &n[..1]),
            _ => format!("{}/{}", &n[..2], &n[2..4]),
        };
        format!("index/{prefix}/{n}.json")
    }

    pub fn release_path(&self, version: &str) -> String {
        format!("releases/{}/{version}.json", self.0)
    }

    pub fn bundle_path(&self, version: &str) -> String {
        format!("releases/{}/{version}.sigstore.json", self.0)
    }

    pub fn is_builtin_reserved(&self) -> bool {
        BUILTIN_RESERVED.contains(&self.0.as_str())
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The confusable skeleton of a name: lowercase it, drop every `-`, map `0`→`o`, `1`→`l`,
/// `i`→`l` and `5`→`s`, then replace each `rn` with `m` (left to right). Two names with
/// the same skeleton look alike, so registration refuses a name whose skeleton equals that
/// of a listed or pending name.
pub fn confusable_skeleton(name: &str) -> String {
    let mapped: String = name
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| *c != '-')
        .map(|c| match c {
            '0' => 'o',
            '1' | 'i' => 'l',
            '5' => 's',
            other => other,
        })
        .collect();
    mapped.replace("rn", "m")
}

/// Validates a registry ID: `<namespace>:<name>`, each part a canonical-name-shaped
/// lowercase token. The ID is logical and never a URL.
pub fn validate_registry_id(id: &str) -> Result<()> {
    let ok = id.split_once(':').is_some_and(|(a, b)| {
        !b.contains(':') && PackageName::parse(a).is_ok() && PackageName::parse(b).is_ok()
    });
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Name,
            format!("invalid registry id `{id}` (expected `<namespace>:<name>`, lowercase)"),
        )
    }
}

/// The portable identity of a package: registry ID plus canonical name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageId {
    pub registry_id: String,
    pub name: PackageName,
}

impl fmt::Display for PackageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry_id, self.name)
    }
}

/// Validates a version string as canonical SemVer (`MAJOR.MINOR.PATCH`), so it can be
/// used safely in paths and compared exactly.
pub fn validate_version(v: &str) -> Result<()> {
    let ok = trout_check::pkg::semver::SemVer::parse(v).is_ok_and(|p| p.to_string() == v);
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Schema,
            format!("invalid version `{v}` (expected canonical MAJOR.MINOR.PATCH)"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_names() {
        for n in ["a", "ab", "abc", "trout-http", "x9", "a1-b2-c3"] {
            assert!(PackageName::parse(n).is_ok(), "{n}");
        }
        assert_eq!(
            PackageName::parse("trout-http").unwrap().import_ident(),
            "trout_http"
        );
    }

    #[test]
    fn rejects_non_canonical_spellings() {
        for n in [
            "",
            "Trout-http",
            "trout_http",
            "trout--http",
            "-trout",
            "trout-",
            "9lives",
            "tröut",
            "trout.http",
            "trout http",
            &"a".repeat(65),
        ] {
            let e = PackageName::parse(n).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Name, "{n}");
        }
    }

    #[test]
    fn normalization_collisions_are_impossible() {
        // Every spelling that a folding scheme might merge with `trout-http` is rejected
        // outright, so only one name can ever exist for the package.
        for variant in ["TROUT-HTTP", "trout_http", "Trout_Http", "trout‐http"] {
            assert!(PackageName::parse(variant).is_err(), "{variant}");
        }
        // Import identifiers never collide for distinct valid names.
        let a = PackageName::parse("ab-c").unwrap();
        let b = PackageName::parse("a-bc").unwrap();
        assert_ne!(a.import_ident(), b.import_ident());
    }

    #[test]
    fn paths() {
        let p = |n: &str| PackageName::parse(n).unwrap().index_path();
        assert_eq!(p("a"), "index/1/a.json");
        assert_eq!(p("ab"), "index/2/ab.json");
        assert_eq!(p("abc"), "index/3/a/abc.json");
        assert_eq!(p("trout-http"), "index/tr/ou/trout-http.json");
        let n = PackageName::parse("trout-http").unwrap();
        assert_eq!(n.release_path("0.3.0"), "releases/trout-http/0.3.0.json");
        assert_eq!(
            n.bundle_path("0.3.0"),
            "releases/trout-http/0.3.0.sigstore.json"
        );
        assert!(PackageName::parse("std").unwrap().is_builtin_reserved());
        assert_eq!(n.to_string(), "trout-http");
        let id = PackageId {
            registry_id: "trout:public".into(),
            name: n,
        };
        assert_eq!(id.to_string(), "trout:public/trout-http");
    }

    #[test]
    fn confusable_skeletons() {
        let k = confusable_skeleton;
        assert_eq!(k("trout-json"), "troutjson");
        assert_eq!(k("tr0ut-json"), k("trout-json"));
        assert_ne!(k("trout-jsom"), k("trout-json"));
        assert_eq!(k("Trout-JSON"), "troutjson");
        assert_eq!(k("ab1c"), "ablc");
        assert_eq!(k("aic"), "alc");
        assert_eq!(k("a1c"), k("aic"));
        assert_eq!(k("ba5e"), "base");
        assert_eq!(k("0x"), "ox");
        assert_eq!(k("corn"), "com");
        assert_eq!(k("cor-n"), "com");
        assert_eq!(k("rnrn"), "mm");
        assert_eq!(k("rrn"), "rm");
        assert_eq!(k("a-b-c"), "abc");
    }

    #[test]
    fn registry_ids_and_versions() {
        assert!(validate_registry_id("trout:public").is_ok());
        assert!(validate_registry_id("trout:fixture").is_ok());
        for bad in ["trout", "https://x", "Trout:public", "a:b:c", ":x"] {
            assert!(validate_registry_id(bad).is_err(), "{bad}");
        }
        assert!(validate_version("0.3.0").is_ok());
        for bad in ["0.3", "v0.3.0", "00.3.0", "0.3.0/../x", ""] {
            assert!(validate_version(bad).is_err(), "{bad}");
        }
    }
}
