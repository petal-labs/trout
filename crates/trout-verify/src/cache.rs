//! The obligations a proof disk cache entry keeps for a proven symbol.
//!
//! A cached symbol keeps every obligation, so a warm run reports the same obligations and
//! counts as the cold run that stored them. Only proven obligations are ever encoded: one that
//! carries a certificate must be a Tier 0 one, and one without is stored with tier `none` and
//! `-` for both the certificate hash and the cache key.

use crate::ObligationResult;
use std::collections::BTreeMap;
use std::sync::Mutex;
use trout_kernel::{ProofCert, ProofStatus, ProofTier};
use trout_syntax::span::Span;

/// Encodes the obligations of a proven report for the proof disk cache: one line per
/// obligation, fields separated by tabs. `None` when the report may not be cached: an
/// obligation is not proven, or is certified by anything other than Tier 0.
pub fn encode_obligations(obligations: &[ObligationResult]) -> Option<String> {
    let mut lines = Vec::with_capacity(obligations.len());
    for ob in obligations {
        if !ob.status.is_proven() || !is_code(ob.code) || !is_kind(ob.kind) {
            return None;
        }
        let (tier, cert_hash, cache_key) = match ob.status.cert() {
            None => ("none", "-", "-"),
            Some(ProofCert {
                hash,
                tier: ProofTier::Tier0Builtin,
                cache_key,
            }) if is_certified_field(hash) && is_certified_field(cache_key) => {
                ("tier0_builtin", hash.as_str(), cache_key.as_str())
            }
            Some(_) => return None,
        };
        let contract = ob
            .contract_span
            .map_or_else(|| "-".to_string(), |s| format!("{}..{}", s.start, s.end));
        lines.push(
            [
                ob.code.to_string(),
                ob.kind.to_string(),
                format!("{}..{}", ob.span.start, ob.span.end),
                contract,
                tier.to_string(),
                cert_hash.to_string(),
                cache_key.to_string(),
                escape(&ob.message),
            ]
            .join("\t"),
        );
    }
    Some(lines.join("\n"))
}

/// Decodes what [`encode_obligations`] wrote. `None` for anything it would not have written,
/// including an older encoding with an evidence column or a Tier 1 proof, so a damaged or
/// stale entry is a cache miss.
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
        message,
    ] = fields.as_slice()
    else {
        return None;
    };
    if !is_code(code) || !is_kind(kind) {
        return None;
    }
    let status = match (*tier, *cert_hash, *cache_key) {
        ("none", "-", "-") => ProofStatus::proven_without_certificate(),
        ("tier0_builtin", h, k) if is_certified_field(h) && is_certified_field(k) => {
            ProofStatus::proven(h.to_string(), ProofTier::Tier0Builtin, k.to_string())
        }
        _ => return None,
    };
    let contract_span = match *contract {
        "-" => None,
        s => Some(parse_span(s)?),
    };
    Some(ObligationResult {
        code: intern(code),
        kind: intern(kind),
        message: unescape(message)?,
        span: parse_span(span)?,
        contract_span,
        status,
    })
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

/// A certificate hash or cache key of a certified obligation: plain text, and not the `-`
/// that stands for an absent one.
fn is_certified_field(s: &str) -> bool {
    s != "-" && !s.is_empty() && !s.contains(['\t', '\n', '\r'])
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

    fn proven(message: &str) -> ObligationResult {
        ObligationResult {
            code: "V0104",
            kind: "postcondition_proven",
            message: message.to_string(),
            span: Span::new(3, 17),
            contract_span: Some(Span::new(5, 9)),
            status: ProofStatus::proven("sha256:cert", ProofTier::Tier0Builtin, "sha256:key"),
        }
    }

    #[test]
    fn proven_obligations_round_trip() {
        let mut overflow = proven("no overflow");
        overflow.code = "V0108";
        overflow.kind = "overflow_proven";
        overflow.contract_span = None;
        overflow.status = ProofStatus::proven("sha256:c2", ProofTier::Tier0Builtin, "sha256:k2");
        let obs = vec![proven("ret `a\tb`\nline \\ two\r"), overflow, proven("")];
        let text = encode_obligations(&obs).unwrap();
        assert_eq!(decode_obligations(&text), Some(obs));
        assert_eq!(decode_obligations(""), Some(Vec::new()));
        assert_eq!(encode_obligations(&[]).as_deref(), Some(""));
    }

    #[test]
    fn certless_obligation_round_trips_as_tier_none() {
        let mut ob = proven("x");
        ob.status = ProofStatus::proven_without_certificate();
        let text = encode_obligations(std::slice::from_ref(&ob)).unwrap();
        assert!(text.contains("\tnone\t-\t-\t"));
        assert_eq!(decode_obligations(&text), Some(vec![ob]));
    }

    #[test]
    fn mixed_certified_and_certless_obligations_round_trip() {
        let mut certless = proven("y");
        certless.status = ProofStatus::proven_without_certificate();
        let obs = vec![proven("x"), certless];
        let text = encode_obligations(&obs).unwrap();
        assert_eq!(decode_obligations(&text), Some(obs));
    }

    #[test]
    fn cross_shaped_tier_and_hashes_never_decode() {
        let line = |tier: &str, hash: &str, key: &str| {
            format!("V0104\tpostcondition_proven\t3..17\t5..9\t{tier}\t{hash}\t{key}\tm")
        };
        assert!(decode_obligations(&line("none", "-", "-")).is_some());
        assert!(decode_obligations(&line("tier0_builtin", "sha256:c", "sha256:k")).is_some());
        for (tier, hash, key) in [
            ("none", "sha256:c", "sha256:k"),
            ("none", "sha256:c", "-"),
            ("none", "-", "sha256:k"),
            ("tier0_builtin", "-", "-"),
            ("tier0_builtin", "sha256:c", "-"),
            ("tier0_builtin", "-", "sha256:k"),
            ("tier0_builtin", "", "sha256:k"),
        ] {
            let l = line(tier, hash, key);
            assert_eq!(decode_obligations(&l), None, "{l}");
        }
    }

    #[test]
    fn unproven_obligations_are_never_encoded() {
        let mut unknown = proven("m");
        unknown.status = ProofStatus::Unknown {
            reason: trout_kernel::UnknownReason::RlimitExceeded,
            detail: String::new(),
        };
        assert_eq!(encode_obligations(&[proven("ok"), unknown]), None);
    }

    #[test]
    fn old_evidence_encodings_never_decode() {
        let fields = |tier: &str| {
            [
                "V0104",
                "postcondition_proven",
                "3..17",
                "5..9",
                tier,
                "sha256:cert",
                "sha256:key",
            ]
            .join("\t")
        };
        for evidence in ["tier0", "bundled", "local_tier1", "-"] {
            let v8 = format!("{}\t{evidence}\tm", fields("tier0_builtin"));
            assert_eq!(decode_obligations(&v8), None, "{v8}");
        }
        let tier1 = format!("{}\tm", fields("tier1_alethe_kernel"));
        assert_eq!(decode_obligations(&tier1), None, "{tier1}");
    }

    #[test]
    fn damaged_entries_never_decode() {
        let line = encode_obligations(&[proven("m")]).unwrap();
        assert!(decode_obligations(&line).is_some());
        for damaged in [
            line.replace("V0104", "X0104"),
            line.replace("postcondition_proven", "Post"),
            line.replace("tier0_builtin", "tier9"),
            line.replace("3..17", "3-17"),
            format!("{line}\textra"),
            line.replace("\tm", "\tm\\q"),
        ] {
            assert_ne!(damaged, line);
            assert_eq!(decode_obligations(&damaged), None, "{damaged}");
        }
    }
}
