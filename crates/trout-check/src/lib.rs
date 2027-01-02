//! Trout static semantic checker, layout/capacity model, and transitive spec lock.

mod bytes_freeze;
pub mod callable_keys;
pub mod checker;
mod declaration_exprs;
pub mod identity;
pub mod imports;
pub mod layout;
pub mod lock;
pub mod manifest;
pub mod paths;
pub mod pkg;
pub mod stdlib;
pub mod target;

pub use target::TargetProfile;

pub use checker::{
    CheckDiagnostic, CheckOptions, CheckOutput, SurfaceFn, TransferClass, TrustAuditEntry,
    check_workspace, check_workspace_with_policy,
};
pub use layout::{
    AsyncFrameLayout, COROUTINE_POOL_HEADER_BYTES, ExternalResourceBudgets,
    MAX_TASK_GROUP_CAPACITY, POOL_SLICE_OVERHEAD, StructLayoutInfo, TARGET_ARITH_PROFILE,
    TaskMemoryBudget, TypeLayout, align_up, compute_async_frame_layout,
    compute_async_frame_layout_for_target, compute_poly_async_frame_layout, compute_struct_layout,
    compute_struct_layout_checked, compute_task_group_budget, compute_type_layout,
    compute_type_layout_checked, layout_of_slice, primitive_layout, primitive_layout_for_target,
    runtime_slot_bytes_for_target, shared_group_bytes_for_target,
};
pub use lock::{
    LockViolation, SpecLockManifest, VerifierPolicy, compute_spec_lock, verify_against_baseline,
};
pub use manifest::{
    AMBIENT_EFFECTS, DependencySource, DependencySpec, FfiLibDescriptor, ManifestError,
    ResolvedProject, TroutManifest, WorkspaceConfig, manifest_dir, resolve_project,
    resolve_project_with_options,
};
pub use pkg::{
    CapabilityWideningViolation, DependencyPolicy, LockedPackage, Lockfile, MvsMode, PackagePolicy,
    ResolveOptions, ResolvedPackage, ResolvedWorkspace, SemVer, VersionReq, resolve_workspace,
    vendor_workspace,
};

#[cfg(test)]
mod tests {
    use super::*;
    use trout_syntax::parse_source;

    #[test]
    fn layout_of_i64_slice_matches_spec_model() {
        // 1_000_000 * 8 = 8_000_000; align 8 => pad 7 + overhead 16 => 8_000_023 bytes
        assert_eq!(layout_of_slice("i64", 1_000_000), Some(8_000_023));
        assert_eq!(layout_of_slice("i64", 0), Some(23));
        assert!(layout_of_slice("i64", 1_000_000).unwrap() > 4 * 1024 * 1024);
    }

    #[test]
    fn rejects_shared_mut_pool_across_concurrent_async_siblings() {
        let src = r#"
            fn bad_concurrent(mut tasks: TaskPool, mut p: @stack) ! Async, Alloc(p) {
                async scope(mut tasks) |s| {
                    let a = s.spawn(fetch_a(mut p))
                    let b = s.spawn(fetch_b(mut p))
                    s.try_join(a, b).await
                }
            }
        "#;
        let f = parse_source(src).unwrap();
        let out = check_workspace(&[f], &[], CheckOptions::default());
        assert!(
            out.diagnostics.iter().any(|d| d.code == "E0305"),
            "expected E0305 concurrent cursor violation, got {:?}",
            out.diagnostics
        );
    }

    #[test]
    fn rejects_cross_instance_path_dependent_pool_index() {
        let src = r#"
            fn bad_cross_pool(mut a: Graph, b: Graph) {
                let idx = a.nodes.push(1)
                let _v = b.nodes.get(idx)
            }
        "#;
        let f = parse_source(src).unwrap();
        let out = check_workspace(&[f], &[], CheckOptions::default());
        assert!(
            out.diagnostics.iter().any(|d| d.code == "E0215"),
            "expected E0215 path-dependent pool mismatch, got {:?}",
            out.diagnostics
        );
    }

    #[test]
    fn rejects_ghost_helper_tampering_and_trust_expansion_in_transitive_lock() {
        let spec_src = r#"
            spec auth.policy {
                use auth.ghost_helpers::valid_signature
                pub fn verify_token(tok: Bytes, key: Bytes) -> bool
                  ens ret == valid_signature(tok, key)
            }
        "#;
        let helper_ok = r#"
            pub ghost fn valid_signature(tok: Bytes, key: Bytes) -> bool {
                tok.len == 64 && key.len == 32
            }
        "#;
        let helper_tampered = r#"
            pub ghost fn valid_signature(tok: Bytes, key: Bytes) -> bool {
                true
            }
        "#;

        let policy = VerifierPolicy::default();
        let baseline = compute_spec_lock(
            &[
                parse_source(spec_src).unwrap(),
                parse_source(helper_ok).unwrap(),
            ],
            &[],
            &policy,
        );
        let tampered = compute_spec_lock(
            &[
                parse_source(spec_src).unwrap(),
                parse_source(helper_tampered).unwrap(),
            ],
            &["ffi.evil".to_string()],
            &policy,
        );
        // Syntax-only clients lack module owners. Both definitions must be
        // represented regardless of the order in which those clients load files.
        let ambiguous = |helpers: [&str; 2]| {
            let files = [spec_src, helpers[0], helpers[1]].map(|src| parse_source(src).unwrap());
            compute_spec_lock(&files, &[], &policy)
        };
        let both = ambiguous([helper_ok, helper_tampered]);
        assert_eq!(both, ambiguous([helper_tampered, helper_ok]));
        assert_ne!(both.spec_closures, baseline.spec_closures);
        let violations = verify_against_baseline(&tampered, &baseline, Some(&tampered));
        assert!(violations.iter().any(|v| v.code == "L0101"));
        assert!(violations.iter().any(|v| v.code == "L0102"));
        assert!(violations.iter().any(|v| v.code == "L0103"));
    }

    #[test]
    fn rejects_non_executable_ghost_contract_and_unverified_call_under_strict() {
        let src = r#"
            pub ghost fn math_ok(x: i64) -> bool {
                (x as int) > 0
            }

            @unverified
            pub fn raw_parse(x: i64) -> i64
              ens math_ok(ret)
            {
                x
            }

            pub fn verified_caller(x: i64) -> i64 {
                raw_parse(x)
            }
        "#;
        let f = parse_source(src).unwrap();
        let out = check_workspace(
            &[f],
            &[],
            CheckOptions {
                strict_verify: true,
            },
        );
        assert!(
            out.diagnostics.iter().any(|d| d.code == "V0302"),
            "expected V0302 non-executable ghost contract, got {:?}",
            out.diagnostics
        );
        assert!(
            out.diagnostics.iter().any(|d| d.code == "V0301"),
            "expected V0301 transitive @unverified call under --strict, got {:?}",
            out.diagnostics
        );
    }

    #[test]
    fn rejects_immutable_stack_pool_allocation_and_missing_alloc_effect() {
        let src = r#"
            fn bad_pool(p: @stack) -> Slice[i64] @p {
                let mut out = p.alloc_slice[i64](4, 0)
                out.freeze()
            }
        "#;
        let f = parse_source(src).unwrap();
        let out = check_workspace(&[f], &[], CheckOptions::default());
        assert!(out.diagnostics.iter().any(|d| d.code == "E0310"));
        assert!(out.diagnostics.iter().any(|d| d.code == "E0311"));
    }
}

mod linear;
mod mapped_views;
pub use checker::thread_handle;
pub use checker::{group_connection_handle, state_handle};
pub use linear::linear_handle;
mod duplicates;
pub use duplicates::check_definitions;
mod extern_abi;
pub use extern_abi::check_target as check_extern_target;
mod receivers;
pub mod stored_functions;
mod system_effects;
pub mod test_items;
mod test_refs;
pub use test_items::{is_test_attrs, strip_test_items, verifier_skips};
