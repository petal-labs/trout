//! Strict SemVer 2.0 parsing, comparison, and Go-style minimum version requirements.

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
        if trimmed.is_empty() {
            return Err(format!("invalid SemVer `{raw}`"));
        }
        // Strip +build metadata for precedence per SemVer 2.0
        let without_build = match trimmed.split_once('+') {
            Some((core, build)) => {
                if build.is_empty()
                    || !build
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
                {
                    return Err(format!("invalid SemVer build metadata in `{raw}`"));
                }
                core
            }
            None => trimmed,
        };
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => {
                if p.is_empty()
                    || p.split('.').any(|seg| {
                        seg.is_empty()
                            || !seg
                                .chars()
                                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                    })
                {
                    return Err(format!("invalid SemVer pre-release in `{raw}`"));
                }
                (c, Some(p.to_string()))
            }
            None => (without_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(format!(
                "invalid SemVer `{raw}` (expected MAJOR.MINOR.PATCH)"
            ));
        }
        let parse_num = |s: &str| -> Result<u64, String> {
            if s.is_empty()
                || (s.len() > 1 && s.starts_with('0'))
                || !s.chars().all(|c| c.is_ascii_digit())
            {
                return Err(format!("invalid SemVer numeric component `{s}` in `{raw}`"));
            }
            s.parse::<u64>()
                .map_err(|_| format!("SemVer number overflow in `{raw}`"))
        };
        Ok(Self {
            major: parse_num(parts[0])?,
            minor: parse_num(parts[1])?,
            patch: parse_num(parts[2])?,
            pre,
        })
    }

    /// Checks Go-style MVS compatibility: `self >= min` and same major version.
    pub fn is_compatible_with(&self, min: &Self) -> bool {
        self >= min && self.major == min.major
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => cmp_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn cmp_prerelease(a: &str, b: &str) -> Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(sa), Some(sb)) => {
                let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => sa.cmp(sb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionReqKind {
    /// Minimum compatible SemVer (`1.2.0`, `^1.2.0`, `>=1.2.0`).
    CompatibleMin,
    /// Exact version pin (`=1.2.0`).
    Exact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReq {
    pub kind: VersionReqKind,
    pub min: SemVer,
}

impl VersionReq {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix('=') {
            Ok(Self {
                kind: VersionReqKind::Exact,
                min: SemVer::parse(rest.trim())?,
            })
        } else if let Some(rest) = trimmed
            .strip_prefix(">=")
            .or_else(|| trimmed.strip_prefix('^'))
        {
            Ok(Self {
                kind: VersionReqKind::CompatibleMin,
                min: SemVer::parse(rest.trim())?,
            })
        } else {
            Ok(Self {
                kind: VersionReqKind::CompatibleMin,
                min: SemVer::parse(trimmed)?,
            })
        }
    }

    pub fn matches(&self, candidate: &SemVer) -> bool {
        match self.kind {
            VersionReqKind::CompatibleMin => candidate.is_compatible_with(&self.min),
            VersionReqKind::Exact => candidate == &self.min,
        }
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            VersionReqKind::CompatibleMin => write!(f, "{}", self.min),
            VersionReqKind::Exact => write!(f, "={}", self.min),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_and_mvs_compatibility() {
        let v010 = SemVer::parse("0.1.0").unwrap();
        let v020 = SemVer::parse("v0.2.0").unwrap();
        let v100_alpha = SemVer::parse("1.0.0-alpha.1").unwrap();
        let v100_alpha2 = SemVer::parse("1.0.0-alpha.2").unwrap();
        let v100_beta = SemVer::parse("1.0.0-beta").unwrap();
        let v100 = SemVer::parse("1.0.0+build.42").unwrap();
        let v120 = SemVer::parse("1.2.0").unwrap();
        let v200 = SemVer::parse("2.0.0").unwrap();

        assert!(v010 < v020);
        assert!(v100_alpha < v100_alpha2);
        assert!(v100_alpha2 < v100_beta);
        assert!(v100_beta < v100);
        assert!(v100 < v120);
        assert!(v120 < v200);
        assert_eq!(v100.to_string(), "1.0.0");
        assert_eq!(v100_alpha.to_string(), "1.0.0-alpha.1");

        assert!(v020.is_compatible_with(&v010));
        assert!(v120.is_compatible_with(&v100));
        assert!(!v100.is_compatible_with(&v120));
        assert!(!v200.is_compatible_with(&v100));

        let req_min = VersionReq::parse("^1.0.0").unwrap();
        assert!(req_min.matches(&v120));
        assert!(!req_min.matches(&v200));
        assert_eq!(req_min.to_string(), "1.0.0");

        let req_ge = VersionReq::parse(">=1.2.0").unwrap();
        assert!(req_ge.matches(&v120));
        assert!(!req_ge.matches(&v100));

        let req_eq = VersionReq::parse("=1.0.0").unwrap();
        assert!(req_eq.matches(&v100));
        assert!(!req_eq.matches(&v120));
        assert_eq!(req_eq.to_string(), "=1.0.0");

        for bad in [
            "",
            "1.2",
            "01.0.0",
            "1.0.0-",
            "1.0.0+",
            "1.0.0+bad!",
            "a.b.c",
        ] {
            assert!(SemVer::parse(bad).is_err(), "expected error for `{bad}`");
        }
    }
}
