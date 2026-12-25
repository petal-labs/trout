//! The obligations a proof disk cache entry keeps for a proven symbol.
//!
//! A cached symbol keeps every obligation with its evidence, so a warm run reports the same
//! obligations and counts as the cold run that stored them. Only obligations that are all
//! proven, and none of them by a Tier 1 certificate, are ever encoded: a bundled certificate
//! is checked against its regenerated VC on every run and never replayed from the cache, and
//! a local cvc5 proof is not replayed either, because the cache fingerprint does not include
//! whether cvc5 is available.

use crate::{ObligationResult, ProofEvidence};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use trout_kernel::{ProofStatus, ProofTier};
use trout_syntax::span::Span;

/// Encodes the obligations of a proven report for the proof disk cache: one line per
/// obligation, fields separated by tabs. `None` when the report may not be cached: an
/// obligation is not proven, or it carries [`ProofEvidence::Bundled`] or
/// [`ProofEvidence::LocalTier1`].
///
/// A `LocalTier1` proof depends on the cvc5 found at run time, which the cache fingerprint
/// does not cover, so replaying it could report a proof that a clean run without cvc5 would
/// not. Caching such proofs needs a fingerprint that includes the discovered cvc5 identity
/// (its path and `--version`) once Tier 1 proves real functions.
pub fn encode_obligations(obligations: &[ObligationResult]) -> Option<String> {
    let mut lines = Vec::with_capacity(obligations.len());
    for ob in obligations {
        let ProofStatus::Proven {
            cert_hash,
            tier,
            cache_key,
        } = &ob.status
        else {
            return None;
        };
        if ob.evidence.contains(&ProofEvidence::Bundled)
            || ob.evidence.contains(&ProofEvidence::LocalTier1)
            || !is_code(ob.code)
            || !is_kind(ob.kind)
            || !is_plain(cert_hash)
            || !is_plain(cache_key)
        {
            return None;
        }
        let contract = ob
            .contract_span
            .map_or_else(|| "-".to_string(), |s| format!("{}..{}", s.start, s.end));
        let evidence = if ob.evidence.is_empty() {
            "-".to_string()
        } else {
            ob.evidence
                .iter()
                .map(|e| evidence_name(*e))
                .collect::<Vec<_>>()
                .join(",")
        };
        lines.push(
            [
                ob.code.to_string(),
                ob.kind.to_string(),
                format!("{}..{}", ob.span.start, ob.span.end),
                contract,
                tier.as_str().to_string(),
                cert_hash.clone(),
                cache_key.clone(),
                evidence,
                escape(&ob.message),
            ]
            .join("\t"),
        );
    }
    Some(lines.join("\n"))
}

/// Decodes what [`encode_obligations`] wrote. `None` for anything it would not have written,
/// including Tier 1 evidence, so a damaged entry is a cache miss.
pub fn decode_obligations(text: &str) -> Option<Vec<ObligationResult>> {
    if text.is_empty() {
        return Some(Vec::new());
    }
    text.split('\n').map(decode_obligation).collect()
}

fn decode_obligation(line: &str) -> Option<ObligationResult> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [
        code,
        kind,
        span,
        contract,
        tier,
        cert_hash,
        cache_key,
        evidence,
        message,
    ] = fields.as_slice()
    else {
        return None;
    };
    if !is_code(code) || !is_kind(kind) || cert_hash.is_empty() || cache_key.is_empty() {
        return None;
    }
    let tier = match *tier {
        "tier0_builtin" => ProofTier::Tier0Builtin,
        "tier1_alethe_kernel" => ProofTier::Tier1AletheKernel,
        _ => return None,
    };
    let contract_span = match *contract {
        "-" => None,
        s => Some(parse_span(s)?),
    };
    let evidence = match *evidence {
        "-" => BTreeSet::new(),
        list => list
            .split(',')
            .map(|name| match name {
                "tier0" => Some(ProofEvidence::Tier0),
                _ => None,
            })
            .collect::<Option<BTreeSet<_>>>()?,
    };
    Some(ObligationResult {
        code: intern(code),
        kind: intern(kind),
        message: unescape(message)?,
        span: parse_span(span)?,
        contract_span,
        status: ProofStatus::Proven {
            cert_hash: (*cert_hash).to_string(),
            tier,
            cache_key: (*cache_key).to_string(),
        },
        evidence,
    })
}

fn evidence_name(e: ProofEvidence) -> &'static str {
    match e {
        ProofEvidence::Tier0 => "tier0",
        ProofEvidence::LocalTier1 => "local_tier1",
        ProofEvidence::Bundled => "bundled",
    }
}

/// A diagnostic code such as `V0104`.
fn is_code(s: &str) -> bool {
    s.len() == 5 && s.starts_with('V') && s[1..].bytes().all(|b| b.is_ascii_digit())
}

/// An obligation kind such as `postcondition_proven`.
fn is_kind(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_plain(s: &str) -> bool {
    !s.is_empty() && !s.contains(['\t', '\n', '\r'])
}

fn parse_span(s: &str) -> Option<Span> {
    let (start, end) = s.split_once("..")?;
    Some(Span::new(start.parse().ok()?, end.parse().ok()?))
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next()? {
            '\\' => '\\',
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            _ => return None,
        });
    }
    Some(out)
}

/// `ObligationResult` names its code and kind with `&'static str`. A decoded name is
/// allocated once per distinct value for the life of the process; [`is_code`] and
/// [`is_kind`] bound each one.
fn intern(s: &str) -> &'static str {
    static NAMES: Mutex<BTreeMap<String, &'static str>> = Mutex::new(BTreeMap::new());
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(name) = names.get(s) {
        return name;
    }
    let name: &'static str = Box::leak(s.to_owned().into_boxed_str());
    names.insert(s.to_owned(), name);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proven(evidence: &[ProofEvidence], message: &str) -> ObligationResult {
        ObligationResult {
            code: "V0104",
            kind: "postcondition_proven",
            message: message.to_string(),
            span: Span::new(3, 17),
            contract_span: Some(Span::new(5, 9)),
            status: ProofStatus::Proven {
                cert_hash: "sha256:cert".into(),
                tier: ProofTier::Tier1AletheKernel,
                cache_key: "sha256:key".into(),
            },
            evidence: evidence.iter().copied().collect(),
        }
    }

    #[test]
    fn proven_obligations_round_trip_with_evidence() {
        let mut overflow = proven(&[ProofEvidence::Tier0], "no overflow");
        overflow.code = "V0108";
        overflow.kind = "overflow_proven";
        overflow.contract_span = None;
        overflow.status = ProofStatus::Proven {
            cert_hash: "sha256:c2".into(),
            tier: ProofTier::Tier0Builtin,
            cache_key: "sha256:k2".into(),
        };
        let obs = vec![
            proven(&[ProofEvidence::Tier0], "ret `a\tb`\nline \\ two\r"),
            overflow,
            proven(&[], ""),
        ];
        let text = encode_obligations(&obs).unwrap();
        assert_eq!(decode_obligations(&text), Some(obs));
        assert_eq!(decode_obligations(""), Some(Vec::new()));
        assert_eq!(encode_obligations(&[]).as_deref(), Some(""));
    }

    #[test]
    fn bundled_or_unproven_obligations_are_never_encoded() {
        let bundled = proven(&[ProofEvidence::Tier0, ProofEvidence::Bundled], "m");
        assert_eq!(encode_obligations(&[bundled]), None);
        let mut unknown = proven(&[], "m");
        unknown.status = ProofStatus::Unknown {
            reason: trout_kernel::UnknownReason::RlimitExceeded,
            detail: String::new(),
        };
        assert_eq!(encode_obligations(&[proven(&[], "ok"), unknown]), None);
    }

    #[test]
    fn local_tier1_obligations_are_never_encoded() {
        for evidence in [
            &[ProofEvidence::LocalTier1][..],
            &[ProofEvidence::Tier0, ProofEvidence::LocalTier1][..],
        ] {
            assert_eq!(encode_obligations(&[proven(evidence, "m")]), None);
        }
        let symbol = [
            proven(&[ProofEvidence::Tier0], "a"),
            proven(&[ProofEvidence::LocalTier1], "b"),
        ];
        assert_eq!(encode_obligations(&symbol), None);
    }

    #[test]
    fn tier1_or_damaged_entries_never_decode() {
        let line = encode_obligations(&[proven(&[ProofEvidence::Tier0], "m")]).unwrap();
        assert!(decode_obligations(&line).is_some());
        for tier1 in ["bundled", "local_tier1", "tier0,local_tier1"] {
            let entry = line.replace("\ttier0\t", &format!("\t{tier1}\t"));
            assert_ne!(entry, line);
            assert_eq!(decode_obligations(&entry), None, "{entry}");
        }
        for damaged in [
            line.replace("V0104", "X0104"),
            line.replace("postcondition_proven", "Post"),
            line.replace("tier1_alethe_kernel", "tier9"),
            line.replace("3..17", "3-17"),
            format!("{line}\textra"),
            line.replace("\tm", "\tm\\q"),
        ] {
            assert_eq!(decode_obligations(&damaged), None, "{damaged}");
        }
    }
}
