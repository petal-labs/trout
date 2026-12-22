//! Incremental content-addressed query engine (`trout-db`) — Spec v0.1 §9.1.
//!
//! Explicitly separates two invalidation graphs:
//! 1. **Proof Graph**: keyed solely on `(spec_closure_hash, own_body_hash, callee_spec_closure_hashes, target_arith, verifier_policy, KERNEL_VERSION)`.
//! 2. **Layout / Specialization / Codegen Graph**: keyed on concrete struct layouts and
//!    body-dependent `! Async` `FutureFrame` sizes so editing an async callee body
//!    rebuilds caller layouts WITHOUT invalidating valid caller proofs!

use std::collections::BTreeMap;
use trout_check::{
    AsyncFrameLayout, CheckOptions, CheckOutput, TARGET_ARITH_PROFILE, VerifierPolicy,
    check_workspace, compute_spec_lock,
};
use trout_kernel::{KERNEL_VERSION, ProofStatus, Sha256, sha256_prefixed};
use trout_syntax::{SourceFile, format_file, parse_source};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DbMetrics {
    pub proof_cache_hits: usize,
    pub proof_cache_misses: usize,
    pub layout_rebuilds: usize,
    pub layout_cache_hits: usize,
}

#[derive(Debug, Default)]
pub struct TroutDb {
    sources: BTreeMap<String, String>,
    parsed: BTreeMap<String, (String, SourceFile)>, // path -> (src_hash, ast)
    proof_cache: BTreeMap<String, ProofStatus>,     // proof_key -> status
    layout_cache: BTreeMap<String, (String, AsyncFrameLayout)>, // fn_name -> (layout_dep_hash, layout)
    pub policy: VerifierPolicy,
    pub trust_modules: Vec<String>,
    pub metrics: DbMetrics,
}

impl TroutDb {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_file(
        &mut self,
        path: impl Into<String>,
        src: impl Into<String>,
    ) -> Result<(), String> {
        let path = path.into();
        let src = src.into();
        let hash = sha256_prefixed(src.as_bytes());
        if let Some((old_hash, _)) = self.parsed.get(&path)
            && old_hash == &hash
        {
            return Ok(());
        }
        let ast =
            parse_source(&src).map_err(|e| format!("{}:{:?}: {}", path, e.span, e.message))?;
        self.sources.insert(path.clone(), src);
        self.parsed.insert(path, (hash, ast));
        Ok(())
    }

    pub fn files(&self) -> Vec<SourceFile> {
        self.parsed.values().map(|(_, f)| f.clone()).collect()
    }

    /// Returns `(path_or_uri, raw_source, parsed_ast)` for every file currently loaded in `TroutDb`.
    pub fn parsed_entries(&self) -> Vec<(&str, &str, &SourceFile)> {
        self.parsed
            .iter()
            .filter_map(|(k, (_, ast))| {
                let src = self.sources.get(k)?.as_str();
                Some((k.as_str(), src, ast))
            })
            .collect()
    }

    pub fn check(&self, opts: CheckOptions) -> CheckOutput {
        let files = self.files();
        check_workspace(&files, &self.trust_modules, opts)
    }

    /// Computes the Proof Graph key for `fn_symbol`.
    /// Depends ONLY on own body + own spec closure + callee spec closures (NEVER callee bodies!).
    pub fn proof_graph_key(
        &self,
        fn_symbol: &str,
        own_body_canonical: &str,
        callee_specs: &[String],
    ) -> String {
        let files = self.files();
        let lock = compute_spec_lock(&files, &self.trust_modules, &self.policy);
        let mut h = Sha256::new();
        h.update(b"trout-proof-graph-v1\0");
        h.update(KERNEL_VERSION.as_bytes());
        h.update(b"\0");
        h.update(TARGET_ARITH_PROFILE.as_bytes());
        h.update(b"\0");
        h.update(self.policy.canonical_str().as_bytes());
        h.update(b"\0");
        h.update(fn_symbol.as_bytes());
        h.update(b"\0");
        h.update(own_body_canonical.as_bytes());
        h.update(b"\0");
        for cs in callee_specs {
            if let Some(sh) = lock.spec_closures.get(cs) {
                h.update(cs.as_bytes());
                h.update(b"=");
                h.update(sh.as_bytes());
                h.update(b"\0");
            }
        }
        format!("sha256:{}", h.finalize_hex())
    }

    /// Memoized proof query using the Proof Graph.
    pub fn query_proof<F>(
        &mut self,
        fn_symbol: &str,
        own_body_canonical: &str,
        callee_specs: &[String],
        compute: F,
    ) -> ProofStatus
    where
        F: FnOnce() -> ProofStatus,
    {
        let key = self.proof_graph_key(fn_symbol, own_body_canonical, callee_specs);
        if let Some(cached) = self.proof_cache.get(&key) {
            self.metrics.proof_cache_hits += 1;
            return cached.clone();
        }
        self.metrics.proof_cache_misses += 1;
        let status = compute();
        self.proof_cache.insert(key, status.clone());
        status
    }

    /// Queries the Layout / Codegen Graph for an `! Async` function's `FutureFrame` layout.
    /// Automatically invalidates and rebuilds whenever own body OR any callee's `FutureFrame` changes!
    pub fn query_async_frame_layout(&mut self, fn_name: &str) -> Option<AsyncFrameLayout> {
        let out = self.check(CheckOptions {
            strict_verify: false,
        });
        let computed = out.async_frames.get(fn_name)?.clone();
        let dep_hash = {
            let mut h = Sha256::new();
            h.update(b"trout-layout-graph-v1\0");
            h.update(fn_name.as_bytes());
            h.update(b"\0");
            h.update(&computed.total_size.to_le_bytes());
            for (k, sz) in &computed.captured_locals {
                h.update(k.as_bytes());
                h.update(&sz.to_le_bytes());
            }
            // Include formatted files so body layout diffs are captured cleanly
            for (path, (_, ast)) in &self.parsed {
                h.update(path.as_bytes());
                h.update(format_file(ast).as_bytes());
            }
            format!("sha256:{}", h.finalize_hex())
        };

        if let Some((old_hash, old_layout)) = self.layout_cache.get(fn_name)
            && old_hash == &dep_hash
            && old_layout == &computed
        {
            self.metrics.layout_cache_hits += 1;
            return Some(old_layout.clone());
        }

        self.metrics.layout_rebuilds += 1;
        self.layout_cache
            .insert(fn_name.to_string(), (dep_hash, computed.clone()));
        Some(computed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_kernel::ProofTier;

    /// Verifies Codex review §Incremental builds:
    /// Keeping an extra value live across an `.await` in an async callee MUST rebuild the
    /// caller's `FutureFrame` layout while keeping the caller's cached proof 100% valid!
    #[test]
    fn async_callee_body_edit_rebuilds_caller_layout_without_invalidating_caller_proof() {
        let mut db = TroutDb::new();
        let spec_src = r#"
            spec net.svc {
                pub fn child_op(x: u64) -> u64 ! Async
                  ens ret >= x
            }
        "#;
        let callee_v1 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let y: u64 = ping(x).await
                    y
                }
            }
        "#;
        let caller_src = r#"
            pub fn parent_op(x: u64) -> u64 ! Async {
                let r: u64 = child_op(x).await
                r
            }
        "#;

        db.set_file("svc.spec.tr", spec_src).unwrap();
        db.set_file("callee.tr", callee_v1).unwrap();
        db.set_file("caller.tr", caller_src).unwrap();

        // Initial proof & layout queries for parent_op
        let p1 = db.query_proof("parent_op", caller_src, &["net.svc".into()], || {
            ProofStatus::Proven {
                cert_hash: "sha256:initial".into(),
                tier: ProofTier::Tier0Builtin,
                cache_key: "sha256:k1".into(),
            }
        });
        assert!(p1.is_proven());
        let l1 = db.query_async_frame_layout("parent_op").unwrap();
        assert_eq!(db.metrics.proof_cache_misses, 1);
        assert_eq!(db.metrics.layout_rebuilds, 1);

        // Edit callee body ONLY: keep an extra `u64` local live across `.await`!
        let callee_v2 = r#"
            impl net.svc {
                pub fn child_op(x: u64) -> u64 ! Async {
                    let extra_live: u64 = x + 1
                    let y: u64 = ping(x).await
                    y + extra_live
                }
            }
        "#;
        db.set_file("callee.tr", callee_v2).unwrap();

        // Caller proof MUST be a cache HIT (0 re-verifications!)
        let p2 = db.query_proof("parent_op", caller_src, &["net.svc".into()], || {
            panic!("caller proof must remain cached when only callee body changes!")
        });
        assert_eq!(p1, p2);
        assert_eq!(db.metrics.proof_cache_hits, 1);
        assert_eq!(db.metrics.proof_cache_misses, 1);

        // Caller FutureFrame layout MUST rebuild and reflect the extra 8 bytes!
        let l2 = db.query_async_frame_layout("parent_op").unwrap();
        assert!(
            l2.total_size > l1.total_size,
            "caller FutureFrame must grow when callee keeps extra local across await ({} -> {})",
            l1.total_size,
            l2.total_size
        );
        assert_eq!(db.metrics.layout_rebuilds, 2);
    }
}
