//! Root chain: rotation, rollback protection and publisher authorization.

use crate::encoding::UnixTime;
use crate::error::{ErrorKind, Result, err};
use crate::model::{Authorization, IdentityKind, RootDoc};
use crate::sig::{SigFile, verify_threshold};
use crate::sigstore::SigstoreEvidence;

pub fn root_path(version: u64) -> String {
    format!("root/{version}.root.json")
}

/// Verifies a root the client already trusts out of band (the cold-start anchor):
/// it must be self-signed by a threshold of its own root keys.
pub fn verify_anchor(bytes: &[u8], sig: &[u8], registry_id: &str) -> Result<RootDoc> {
    let root = RootDoc::parse(bytes)?;
    if root.registry_id != registry_id {
        return err(
            ErrorKind::Substitution,
            format!(
                "root is for registry `{}`, expected `{registry_id}`",
                root.registry_id
            ),
        );
    }
    verify_threshold("root", bytes, &SigFile::parse(sig)?, &root.root_keys)?;
    Ok(root)
}

/// Verifies that `next` is the direct successor of `current`: same registry,
/// version + 1, signed by a threshold of both the current and the new root keys.
pub fn verify_successor(current: &RootDoc, bytes: &[u8], sig: &[u8]) -> Result<RootDoc> {
    let next = RootDoc::parse(bytes)?;
    if next.registry_id != current.registry_id {
        return err(
            ErrorKind::Substitution,
            format!(
                "root {} is for registry `{}`, expected `{}`",
                next.version, next.registry_id, current.registry_id
            ),
        );
    }
    if next.version != current.version + 1 {
        return err(
            ErrorKind::Root,
            format!(
                "expected root version {}, found {} (root rollback or skip)",
                current.version + 1,
                next.version
            ),
        );
    }
    let sigs = SigFile::parse(sig)?;
    verify_threshold("root (previous keys)", bytes, &sigs, &current.root_keys)?;
    verify_threshold("root (new keys)", bytes, &sigs, &next.root_keys)?;
    check_overrides_kept(current, &next)?;
    Ok(next)
}

/// Owner overrides are permanent: every package the previous root overrides must still be
/// overridden by its successor (its list may change). Otherwise a client that never
/// resolved the package while the override was in effect would accept the index owners
/// as a first claim.
pub fn check_overrides_kept(prev: &RootDoc, next: &RootDoc) -> Result<()> {
    match prev.owners.keys().find(|n| !next.owners.contains_key(*n)) {
        None => Ok(()),
        Some(name) => err(
            ErrorKind::Root,
            format!(
                "root {} drops the owner override for `{name}`; overrides are permanent",
                next.version
            ),
        ),
    }
}

/// Rejects an expired root.
pub fn check_fresh(root: &RootDoc, now: UnixTime) -> Result<()> {
    if now >= root.expires {
        return err(
            ErrorKind::Expired,
            format!(
                "root version {} expired; the registry must publish a new root",
                root.version
            ),
        );
    }
    Ok(())
}

/// Matches a Fulcio SAN URI against an authorization pattern. A single `*` is allowed
/// only after the last `@`, so the repository and workflow path always match exactly.
pub fn identity_matches(pattern: &str, san: &str) -> bool {
    match pattern.find('*') {
        None => pattern == san,
        Some(star) => {
            let at = pattern.rfind('@');
            if pattern.matches('*').count() != 1 || at.is_none_or(|a| star < a) {
                return false;
            }
            let (prefix, suffix) = (&pattern[..star], &pattern[star + 1..]);
            san.len() >= prefix.len() + suffix.len()
                && san.starts_with(prefix)
                && san.ends_with(suffix)
                && !san[prefix.len()..san.len() - suffix.len()].contains('@')
        }
    }
}

/// The authorizations that govern `name`: the root's owners for the package when it names
/// any (an override, authoritative even when empty), otherwise the index-signed owners.
pub fn effective_owners<'a>(
    root: &'a RootDoc,
    name: &str,
    index_owners: &'a [Authorization],
) -> &'a [Authorization] {
    root.owners.get(name).map_or(index_owners, |o| o.as_slice())
}

/// True when `next` continues a remembered owner list `prev`: the same authorizations in
/// the same order, except that an open window (`not_after == None`) may be closed. A newly
/// set `not_after` must be later than `latest_signed_at`, the latest signing time of any
/// release the client has accepted for the package, so the index key cannot backdate a
/// closure and de-authorize accepted releases (only the root may, through an override).
pub fn owners_continue(
    prev: &[Authorization],
    next: &[Authorization],
    latest_signed_at: Option<UnixTime>,
) -> bool {
    prev.len() == next.len()
        && prev.iter().zip(next).all(|(p, n)| {
            let window_ok = match (p.not_after, n.not_after) {
                (a, b) if a == b => true,
                (None, Some(closed)) => latest_signed_at.is_none_or(|t| closed > t),
                _ => false,
            };
            p.kind == n.kind
                && p.identity == n.identity
                && p.issuer == n.issuer
                && p.not_before == n.not_before
                && window_ok
        })
}

/// Checks that the verified signer was authorized to publish `name` at its signing time:
/// identity kind, identity pattern and OIDC issuer must all match one effective
/// authorization (root override, else the index-signed owners).
pub fn check_authorized(
    root: &RootDoc,
    name: &str,
    index_owners: &[Authorization],
    signer: &SigstoreEvidence,
) -> Result<()> {
    let (san, signed_at) = (signer.identity.as_str(), signer.signed_at);
    if crate::name::BUILTIN_RESERVED.contains(&name) || root.reserved.iter().any(|r| r == name) {
        return err(
            ErrorKind::Name,
            format!("package name `{name}` is reserved"),
        );
    }
    let auths = effective_owners(root, name, index_owners);
    if auths.is_empty() {
        return err(
            ErrorKind::Unauthorized,
            format!("package `{name}` has no authorized publisher"),
        );
    }
    let ok = auths.iter().any(|a| {
        let identity_ok = match a.kind {
            IdentityKind::Uri => identity_matches(&a.identity, san),
            IdentityKind::Email => a.identity == san,
        };
        a.kind == signer.identity_kind
            && identity_ok
            && a.issuer == signer.issuer
            && signed_at >= a.not_before
            && a.not_after.is_none_or(|na| signed_at < na)
    });
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Unauthorized,
            format!(
                "signer `{san}` (issuer `{}`) was not authorized to publish `{name}` at the logged signing time",
                signer.issuer
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_patterns() {
        let p =
            "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v*";
        assert!(identity_matches(
            p,
            "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v0.3.0"
        ));
        assert!(!identity_matches(
            p,
            "https://github.com/evil/trout-http/.github/workflows/publish.yml@refs/tags/v0.3.0"
        ));
        assert!(!identity_matches(
            p,
            "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/heads/main"
        ));
        assert!(!identity_matches(
            p,
            "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/tags/v1@x"
        ));
        // Wildcards before the ref are refused.
        assert!(!identity_matches(
            "https://github.com/*/x@refs/tags/v1",
            "https://github.com/a/x@refs/tags/v1"
        ));
        assert!(!identity_matches("a@*@*", "a@b@c"));
        assert!(identity_matches("exact@refs/tags/v1", "exact@refs/tags/v1"));
        assert!(!identity_matches(
            "exact@refs/tags/v1",
            "exact@refs/tags/v2"
        ));
        assert!(!identity_matches("ab@c*cd", "ab@cd"));
        assert_eq!(root_path(3), "root/3.root.json");
    }

    fn root_with(owners: &[(&str, Vec<Authorization>)]) -> RootDoc {
        RootDoc {
            registry_id: "trout:test".into(),
            version: 1,
            expires: 1000,
            root_keys: crate::model::KeySet {
                threshold: 1,
                keys: vec![[1; 32]],
            },
            index_keys: crate::model::KeySet {
                threshold: 1,
                keys: vec![[2; 32]],
            },
            sigstore: crate::model::SigstoreTrust {
                fulcio_certs: vec![],
                rekor_logs: vec![],
                oidc_issuers: vec![],
            },
            owners: owners
                .iter()
                .map(|(n, a)| (n.to_string(), a.clone()))
                .collect(),
            reserved: vec![],
            revoked: vec![],
        }
    }

    #[test]
    fn owner_overrides_are_permanent() {
        let a = Authorization {
            kind: IdentityKind::Uri,
            identity: "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/v*".into(),
            issuer: "https://token.actions.githubusercontent.com".into(),
            not_before: 100,
            not_after: None,
        };
        let none = root_with(&[]);
        let x = root_with(&[("x", vec![a.clone()])]);
        let x_empty = root_with(&[("x", vec![])]);
        let xy = root_with(&[("x", vec![a.clone()]), ("y", vec![])]);
        // Adding overrides and changing an override's list are allowed.
        assert!(check_overrides_kept(&none, &x).is_ok());
        assert!(check_overrides_kept(&x, &x_empty).is_ok());
        assert!(check_overrides_kept(&x_empty, &x).is_ok());
        assert!(check_overrides_kept(&x, &xy).is_ok());
        // Dropping any overridden name is refused.
        assert_eq!(
            check_overrides_kept(&x, &none).unwrap_err().kind,
            ErrorKind::Root
        );
        assert_eq!(
            check_overrides_kept(&xy, &x).unwrap_err().kind,
            ErrorKind::Root
        );
    }

    #[test]
    fn owner_continuity() {
        let a = Authorization {
            kind: IdentityKind::Uri,
            identity: "https://github.com/o/r/.github/workflows/publish.yml@refs/tags/v*".into(),
            issuer: "https://token.actions.githubusercontent.com".into(),
            not_before: 100,
            not_after: None,
        };
        let closed = Authorization {
            not_after: Some(200),
            ..a.clone()
        };
        let other = Authorization {
            identity: "https://github.com/x/r/.github/workflows/publish.yml@refs/tags/v*".into(),
            ..a.clone()
        };
        let one = std::slice::from_ref(&a);
        let closed1 = std::slice::from_ref(&closed);
        assert!(owners_continue(one, one, None));
        assert!(owners_continue(one, closed1, None));
        assert!(owners_continue(closed1, closed1, None));
        // Reopening, moving or re-closing a window is a change.
        assert!(!owners_continue(closed1, one, None));
        let reclosed = Authorization {
            not_after: Some(300),
            ..a.clone()
        };
        assert!(!owners_continue(
            closed1,
            std::slice::from_ref(&reclosed),
            None
        ));
        let moved = Authorization {
            not_before: 50,
            ..a.clone()
        };
        assert!(!owners_continue(one, std::slice::from_ref(&moved), None));
        // Adding, removing, replacing or reordering owners is a change.
        let both = [a.clone(), other.clone()];
        let swapped = [other.clone(), a.clone()];
        assert!(!owners_continue(one, &both, None));
        assert!(!owners_continue(&both, one, None));
        assert!(!owners_continue(one, std::slice::from_ref(&other), None));
        assert!(!owners_continue(&both, &swapped, None));
        assert!(owners_continue(&[], &[], None));
        // A newly set `not_after` must be after the latest accepted signing time.
        assert!(owners_continue(one, closed1, Some(199)));
        assert!(!owners_continue(one, closed1, Some(200)));
        assert!(!owners_continue(one, closed1, Some(250)));
        // An unchanged closed window is not re-checked.
        assert!(owners_continue(closed1, closed1, Some(250)));
    }
}
