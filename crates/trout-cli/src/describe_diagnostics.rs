//! `trout describe diagnostics [code]` — active E, V, and L diagnostic catalog,
//! obligation variants, conditional severity/status, corrective guidance, and checked fixes.
//!
//! Explanations stay completely out of ordinary diagnostic construction; this module is
//! invoked lazily only when `trout describe diagnostics` runs.
//!
//! Registry `E0500`–`E0521` codes are derived directly from
//! [`trout_registry::ErrorKind::ALL`] and [`trout_registry::ErrorKind::code`].

use std::collections::BTreeMap;
use trout_core::JsonVal;
use trout_registry::ErrorKind as RegistryErrorKind;

use crate::describe_cmd::{ItemLookup, TopicContent, TopicHandler, TopicSummary};

pub(crate) const TOPIC_HANDLER: TopicHandler = TopicHandler {
    meta: TopicSummary {
        id: "diagnostics",
        title: "Diagnostic Codes, Obligation Variants, and Corrective Guidance",
        summary: "All active E, V, and L diagnostic identifiers, multi-variant meanings, conditional verdicts, and fixes.",
        aliases: &["diagnostic", "errors", "codes"],
    },
    list: list_diagnostics,
    lookup: lookup_diagnostic,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiagnosticVariant {
    pub(crate) kind: &'static str,
    pub(crate) severity: &'static str,       // "error" | "info"
    pub(crate) status: Option<&'static str>, // Some("proven" | "refuted" | "unknown") for V-codes
    pub(crate) summary: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiagnosticFixExample {
    pub(crate) title: &'static str,
    pub(crate) failing: &'static str,
    pub(crate) corrected: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiagnosticEntry {
    pub(crate) code: &'static str,
    pub(crate) subsystem: &'static str,
    pub(crate) phase: &'static str,
    pub(crate) default_severity: &'static str, // "error" | "conditional"
    pub(crate) summary: &'static str,
    pub(crate) explanation: &'static str,
    pub(crate) guidance: &'static str,
    pub(crate) variants: &'static [DiagnosticVariant],
    pub(crate) related_codes: &'static [&'static str],
    pub(crate) example: Option<DiagnosticFixExample>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetiredExclusion {
    pub(crate) code: &'static str,
    pub(crate) status: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) replacement: Option<&'static str>,
}

/// Retired or reference-only identifiers excluded from active lookup.
pub(crate) const RETIRED_EXCLUSIONS: &[RetiredExclusion] = &[
    RetiredExclusion {
        code: "E0178",
        status: "retired",
        reason: "Removed in v0.3 (`docs/registry-v0.3.md`): every unproven obligation is refused directly with `E0177`.",
        replacement: Some("E0177"),
    },
    RetiredExclusion {
        code: "V0105",
        status: "retired",
        reason: "Removed in v0.3 when shipped package `proofs/` folders were retired; local Tier 0 verification is authoritative.",
        replacement: Some("V0104"),
    },
    RetiredExclusion {
        code: "V0106",
        status: "retired",
        reason: "Removed in v0.3 when shipped package `proofs/` folders were retired; local Tier 0 verification is authoritative.",
        replacement: Some("V0402"),
    },
];

const fn single_error_variant(kind: &'static str, summary: &'static str) -> DiagnosticVariant {
    DiagnosticVariant {
        kind,
        severity: "error",
        status: None,
        summary,
    }
}

#[allow(clippy::too_many_arguments)]
const fn simple_diag(
    code: &'static str,
    subsystem: &'static str,
    phase: &'static str,
    summary: &'static str,
    explanation: &'static str,
    guidance: &'static str,
    variants: &'static [DiagnosticVariant],
    related_codes: &'static [&'static str],
) -> DiagnosticEntry {
    DiagnosticEntry {
        code,
        subsystem,
        phase,
        default_severity: "error",
        summary,
        explanation,
        guidance,
        variants,
        related_codes,
        example: None,
    }
}

/// Non-registry active diagnostics (67 entries); combined with the 22 `ErrorKind::ALL`
/// registry diagnostics (`E0500`–`E0521`) to form all 99 audited active codes.
const CORE_DIAGNOSTICS: &[DiagnosticEntry] = &[
    // --- Lexer (E0001-E0003) ---
    simple_diag(
        "E0001",
        "lexer",
        "lex",
        "Unterminated string literal.",
        "A double-quoted string literal reached end-of-file before a closing `\"`.",
        "Close the string literal with `\"` and escape any embedded quotes as `\\\"`.",
        &[single_error_variant(
            "unterminated_string",
            "String literal reaches EOF without closing quote.",
        )],
        &["E0002", "E0003"],
    ),
    simple_diag(
        "E0002",
        "lexer",
        "lex",
        "Unknown string escape sequence.",
        "A backslash inside a string literal was followed by an unrecognized escape character, or by an invalid `\\u{...}` or `\\xNN` code point.",
        "Use a supported escape: `\\n`, `\\r`, `\\t`, `\\\\`, `\\\"`, `\\xNN` from 00 to 7F, or `\\u{...}` with one to six hexadecimal digits for any Unicode scalar value.",
        &[single_error_variant(
            "unknown_escape",
            "Unrecognized escape sequence inside string literal.",
        )],
        &["E0001"],
    ),
    simple_diag(
        "E0003",
        "lexer",
        "lex",
        "Unexpected character in source text.",
        "The lexer encountered a character that cannot start any valid Trout token.",
        "Remove or replace the invalid character; consult `trout describe syntax` for valid operators and punctuation.",
        &[single_error_variant(
            "unexpected_char",
            "Character is not valid in Trout source outside strings/comments.",
        )],
        &["E0001", "E0101"],
    ),
    // --- Parser (E0101-E0109) ---
    simple_diag(
        "E0101",
        "parser",
        "parse",
        "Expected a specific token or keyword.",
        "The parser expected a delimiter, punctuation token, or keyword, or wrapped a source parse failure during manifest/workspace resolution.",
        "Insert the missing delimiter or keyword at the reported span and run `trout fmt --check`.",
        &[
            single_error_variant(
                "expected_token",
                "Expected a specific delimiter, operator, or keyword.",
            ),
            single_error_variant(
                "wrapped_parse_error",
                "Manifest/workspace loader wrapped an underlying module parse error.",
            ),
        ],
        &["E0102", "E0103", "E0108"],
    ),
    simple_diag(
        "E0102",
        "parser",
        "parse",
        "Expected an identifier.",
        "A declaration, binding, field, or path position required a non-keyword identifier.",
        "Supply a valid identifier and avoid using one of the 40 reserved keywords (`trout describe syntax`).",
        &[single_error_variant(
            "expected_ident",
            "Token in identifier position was not an identifier.",
        )],
        &["E0101"],
    ),
    simple_diag(
        "E0103",
        "parser",
        "parse",
        "Unexpected token at top level.",
        "Only module declarations (`use`, `const`, `type`, `struct`, `enum`, `spec`, `impl`, `fn`, `trusted extern`, or attributes) may appear at top level.",
        "Move statements inside a `fn` body or fix a mismatched closing brace `}` above the reported location.",
        &[single_error_variant(
            "unexpected_top_item",
            "Invalid token at module top level.",
        )],
        &["E0101", "E0104", "E0105"],
    ),
    simple_diag(
        "E0104",
        "parser",
        "parse",
        "Unexpected token inside a `spec` block.",
        "A `spec` block accepts function/type declarations and contract clauses (`req`, `ens`).",
        "Remove executable statements or invalid items from the `spec` body.",
        &[single_error_variant(
            "unexpected_spec_member",
            "Invalid member token inside `spec { ... }`.",
        )],
        &["E0103", "E0105"],
    ),
    simple_diag(
        "E0105",
        "parser",
        "parse",
        "Unexpected token or duplicate generic parameter inside an `impl` block.",
        "An `impl` block encountered an invalid member token or a method re-declaring a generic parameter already bound by the enclosing `impl`.",
        "Check `impl` member syntax and rename shadowed method generic parameters.",
        &[
            single_error_variant(
                "unexpected_impl_member",
                "Invalid token inside `impl { ... }`.",
            ),
            single_error_variant(
                "shadowed_impl_generic",
                "Method generic parameter duplicates an enclosing `impl` generic parameter.",
            ),
        ],
        &["E0104", "E0319"],
    ),
    simple_diag(
        "E0106",
        "parser",
        "parse",
        "Expected ABI string literal after `extern`.",
        "`trusted extern` requires an explicit ABI string literal such as `\"C\"`.",
        "Write `trusted extern \"C\" { ... }`.",
        &[single_error_variant(
            "expected_abi_literal",
            "Missing string literal ABI after `extern`.",
        )],
        &["E0314"],
    ),
    simple_diag(
        "E0107",
        "parser",
        "parse",
        "Invalid `@` pool type annotation.",
        "In parameter type position, `@` introduces the contextual `@stack` pool type only.",
        "Write `mut p: @stack` for a bump stack pool parameter, or place `@p` after a view type (`Str @p`).",
        &[single_error_variant(
            "expected_at_stack",
            "Expected `@stack` after `@` in pool parameter position.",
        )],
        &["E0310", "E0311"],
    ),
    simple_diag(
        "E0108",
        "parser",
        "parse",
        "Expected an expression.",
        "An expression position encountered a token that cannot start a primary or prefix expression.",
        "Check for missing operands, stray closing delimiters, or incomplete `if`/`match` arms.",
        &[single_error_variant(
            "expected_expr",
            "Token cannot begin an expression.",
        )],
        &["E0101", "E0109"],
    ),
    simple_diag(
        "E0109",
        "parser",
        "parse",
        "Expected integer literal after `-` in pattern.",
        "Negative patterns in `match` arms only allow negative integer literals (for example `-1`), not arbitrary negated identifiers.",
        "Match an explicit integer literal (`-1`) or bind a variable (`n`) and branch on its sign inside the arm.",
        &[single_error_variant(
            "invalid_negated_pattern",
            "Non-literal followed `-` inside a `match` pattern.",
        )],
        &["E0108"],
    ),
    // --- Checker: syntax-semantic & disambiguation ---
    simple_diag(
        "E0118",
        "checker",
        "check",
        "Mixed type/effect arguments and value expressions inside `[...]`.",
        "Square brackets after a callable cannot mix type/effect specialization arguments (`[T]`, `[!E]`) with runtime value expressions.",
        "Keep type and effect arguments in `[...]` before `(...)` and pass runtime value arguments inside `(...)`.",
        &[single_error_variant(
            "mixed_bracket_args",
            "Bracket list mixes type/effect args with value expressions.",
        )],
        &["E0216"],
    ),
    // --- Manifests, Packages, MVS & Registry Acceptance (E0148-E0179) ---
    simple_diag(
        "E0148",
        "manifest",
        "resolve",
        "Failed to read or parse `trout.toml` manifest.",
        "The manifest file could not be read from disk or contained invalid TOML structure or missing required `[package]` fields.",
        "Verify the `trout.toml` path and TOML syntax; run `trout new` or consult `docs/cli.md` for valid manifest structure.",
        &[single_error_variant(
            "manifest_io_or_parse",
            "Manifest could not be read or parsed.",
        )],
        &["E0149", "E0150"],
    ),
    simple_diag(
        "E0149",
        "manifest",
        "resolve",
        "Unknown or invalid manifest section, key, or value.",
        "`trout.toml` strictly rejects unknown sections/keys and invalid field types or capability names.",
        "Remove typos or unsupported keys from `trout.toml` and verify allowed effect/section names.",
        &[single_error_variant(
            "unknown_manifest_key",
            "Unrecognized section, key, or invalid value in `trout.toml`.",
        )],
        &["E0148", "E0160", "E0163"],
    ),
    simple_diag(
        "E0150",
        "manifest",
        "resolve",
        "Missing or inaccessible declaration or module path.",
        "An entry file or module path could not be resolved, or a reference exceeds its declaration’s visibility.",
        "Check the module path. For visibility errors, compare the use and definition locations and the scope of the enclosing API.",
        &[single_error_variant(
            "unresolved_module",
            "Entry point or imported module file could not be resolved.",
        )],
        &["E0148", "E0151", "E0164"],
    ),
    simple_diag(
        "Q0401",
        "query",
        "select",
        "Invalid namespace query selector.",
        "The module or declaration selector is malformed or the filter does not apply to this query.",
        "Use a nonempty path with identifiers separated by :: and the documented filter.",
        &[single_error_variant(
            "invalid_selector",
            "Invalid selector or query argument.",
        )],
        &["Q0402"],
    ),
    simple_diag(
        "Q0402",
        "query",
        "select",
        "Ambiguous declaration selector.",
        "More than one visible declaration matches the requested name.",
        "Choose a qualified public path from the diagnostic.",
        &[single_error_variant(
            "ambiguous_selector",
            "Several declaration identities match.",
        )],
        &["Q0401"],
    ),
    simple_diag(
        "E0151",
        "manifest",
        "resolve",
        "Cyclic module import detected.",
        "A cycle exists in `use` module dependencies within a package.",
        "Break the cycle by extracting shared types or helpers into a leaf module imported by both sides.",
        &[single_error_variant(
            "cyclic_module_import",
            "Circular `use` dependency between modules.",
        )],
        &["E0150", "E0162"],
    ),
    simple_diag(
        "E0160",
        "manifest",
        "resolve",
        "Floating git dependency branch or unpinned revision.",
        "Git dependencies must pin a reproducible commit (`rev`) or immutable tag/version rather than a floating branch.",
        "Pin `rev = \"<40-hex-commit>\"` in `[dependencies]` and refresh `trout.lock`.",
        &[single_error_variant(
            "floating_git_branch",
            "Git dependency uses a disallowed floating branch.",
        )],
        &["E0149", "E0162"],
    ),
    simple_diag(
        "E0161",
        "packages",
        "resolve",
        "Registry dependency requires a configured registry client/backend.",
        "Dependency resolution reached a registry package when offline or without a configured registry backend.",
        "Fetch dependencies while online (`trout fetch`), vendor them (`trout vendor`), or configure the registry backend.",
        &[single_error_variant(
            "no_registry_backend",
            "Registry package could not be resolved without an active registry backend.",
        )],
        &["E0170", "E0173", "E0517"],
    ),
    simple_diag(
        "E0162",
        "packages",
        "resolve",
        "Dependency resolution or Minimal Version Selection (MVS) conflict.",
        "Version requirements, duplicate names, dependency cycles, or conflicting sources prevented a consistent package graph.",
        "Align incompatible version requirements or source declarations across workspace manifests and re-run `trout update`.",
        &[single_error_variant(
            "mvs_conflict",
            "Conflicting dependency constraints, sources, or cycle during MVS.",
        )],
        &["E0160", "E0173", "E0174"],
    ),
    simple_diag(
        "E0163",
        "manifest",
        "resolve",
        "Disallowed build script or arbitrary code execution hook in manifest.",
        "Trout forbids arbitrary compile-time build scripts in `trout.toml` by design.",
        "Remove the build-script key from `trout.toml`; use pure Trout code or audited root-trusted FFI.",
        &[single_error_variant(
            "forbidden_build_script",
            "Build scripts are forbidden in Trout manifests.",
        )],
        &["E0149", "E0317"],
    ),
    simple_diag(
        "E0164",
        "packages",
        "resolve",
        "Non-portable, escaping, or ambiguous package path.",
        "A manifest, vendored path, or module reference escaped the workspace root, used native-only prefixes/devices, or collided across case/symlink boundaries.",
        "Use clean relative forward-slash paths confined within the workspace without parent-directory escapes.",
        &[single_error_variant(
            "non_portable_path",
            "Path escapes root, is platform-specific, or is ambiguous.",
        )],
        &["E0150"],
    ),
    simple_diag(
        "E0170",
        "manifest",
        "resolve",
        "Unsupported package registry identifier.",
        "Trout v0.3 accepts only `trout:public` as a registry identifier.",
        "Omit `registry` or set `registry = \"trout:public\"` in `[dependencies]`.",
        &[single_error_variant(
            "unsupported_registry_id",
            "Dependency named a registry other than `trout:public`.",
        )],
        &["E0161", "E0504"],
    ),
    simple_diag(
        "E0171",
        "packages",
        "lock",
        "Malformed registry metadata or digest in `trout.lock`.",
        "A registry entry in `trout.lock` had a malformed `record_sha256`, `archive_sha256`, or registry field.",
        "Regenerate `trout.lock` with `trout fetch` or `trout update` from a clean source.",
        &[single_error_variant(
            "malformed_registry_lock",
            "Invalid registry digest or field in `trout.lock`.",
        )],
        &["L0201", "E0172", "E0175"],
    ),
    simple_diag(
        "E0172",
        "packages",
        "lock",
        "Unsupported `trout.lock` format version.",
        "The lockfile declares a format version newer than this `trout` binary supports (v1–v2).",
        "Upgrade `trout` to a version that understands this lockfile format.",
        &[single_error_variant(
            "unsupported_lock_version",
            "Lockfile version exceeds supported reader version.",
        )],
        &["E0171", "L0201"],
    ),
    simple_diag(
        "E0173",
        "packages",
        "resolve",
        "Only yanked registry versions satisfy the version requirement.",
        "New resolution refuses to select yanked releases even when their SemVer matches.",
        "Update the version constraint to a non-yanked release (existing locks continue to build pinned versions).",
        &[single_error_variant(
            "only_yanked_versions",
            "No non-yanked registry release satisfies the constraint.",
        )],
        &["E0162", "E0515"],
    ),
    simple_diag(
        "E0174",
        "packages",
        "resolve",
        "Registry and non-registry source conflict for the same package.",
        "Two dependency edges named the same package identity with incompatible sources (for example, registry vs path/git).",
        "Unify the package source across workspace manifests.",
        &[single_error_variant(
            "registry_source_conflict",
            "Package selected from both registry and another source.",
        )],
        &["E0162", "E0175"],
    ),
    simple_diag(
        "E0175",
        "packages",
        "lock",
        "Registry pin disagrees with `trout.lock`.",
        "A vendored or cached registry pin differs from the record or archive digest locked in `trout.lock`.",
        "Re-run `trout fetch` / `trout vendor` or inspect the mismatching digest for tampering.",
        &[single_error_variant(
            "registry_pin_mismatch",
            "Pinned registry release differs from `trout.lock`.",
        )],
        &["E0171", "E0176", "L0202"],
    ),
    simple_diag(
        "E0176",
        "registry",
        "accept",
        "Signed registry release record disagrees with locally verified source facts.",
        "The release record's source-tree hash, spec closure, effects, FFI, or `@unverified` list did not match the unpacked archive.",
        "Do not bypass this check; reject the tampered or mispublished release and report it to the package maintainer.",
        &[single_error_variant(
            "release_record_mismatch",
            "Local analysis of unpacked archive disagreed with signed release record.",
        )],
        &["E0177", "E0509", "E0510"],
    ),
    simple_diag(
        "E0177",
        "registry",
        "accept",
        "Registry package failed local formal verification.",
        "Every obligation in a verified registry package must be locally proved (`proven`); `unknown`, `refuted`, or unverified source gaps are refused.",
        "Audit the dependency's failing obligations locally; never rely on publisher-claimed proof counts.",
        &[single_error_variant(
            "registry_local_verify_failed",
            "Local Tier 0 verification did not prove every required obligation in the registry package.",
        )],
        &["E0176", "V0104", "V0402"],
    ),
    simple_diag(
        "E0179",
        "packages",
        "grant_review",
        "Missing root capability or trust grant for selected registry package.",
        "A registry package declares ambient effects, FFI, or `@unverified` items not yet explicitly granted in the root `trout.toml`.",
        "Review the listed effects/trust requirements carefully and re-run with the explicit `--allow`, `--trust-ffi`, or `--trust-unverified` flags only if least-privilege justifies them.",
        &[single_error_variant(
            "missing_root_grant",
            "Root manifest has not explicitly granted the dependency's declared effects or trust exemptions.",
        )],
        &["E0317", "L0102"],
    ),
    // --- Checker: types, operands, ownership, pools, effects, callables (E0180-E0320) ---
    simple_diag(
        "E0180",
        "checker",
        "check",
        "Ambiguous bare enum variant constructor.",
        "A bare variant name matched multiple enums or lacked an expected type to disambiguate it.",
        "Qualify the variant with its enum name (for example `MyEnum::Variant`) or annotate the binding type.",
        &[single_error_variant(
            "ambiguous_bare_variant",
            "Bare enum variant could not be resolved unambiguously.",
        )],
        &["E0319"],
    ),
    simple_diag(
        "E0181",
        "checker",
        "check",
        "Arithmetic or bitwise operator applied to a `unit` operand.",
        "`unit` carries no numeric value and cannot be used as an operand to unary `-`/`~` or binary arithmetic/bitwise operators.",
        "Ensure the subexpression evaluates to a numeric value rather than a `unit`-returning statement or call.",
        &[
            single_error_variant(
                "unary_unit_operand",
                "Unary `-` or `~` applied to a `unit` expression.",
            ),
            single_error_variant(
                "binary_unit_operand",
                "Binary arithmetic or bitwise operator applied to a `unit` operand.",
            ),
        ],
        &["E0182", "E0216"],
    ),
    DiagnosticEntry {
        code: "E0182",
        subsystem: "checker",
        phase: "check",
        default_severity: "error",
        summary: "Standalone unary negation on a new line discards the previous expression.",
        explanation: "Because `-` does not continue across newlines in Trout, writing `a` followed by `- b` on the next line parses as two expressions (`a` discarded, then unary `-b`).",
        guidance: "Put the binary `-` at the end of the previous line (`a -`) or wrap the subtraction in parentheses `(a - b)`.",
        variants: &[
            single_error_variant(
                "discarded_negation_stmt",
                "Standalone negated expression statement has no effect or discards its value.",
            ),
            single_error_variant(
                "split_line_subtraction",
                "Pure expression followed by leading `-` on the next line.",
            ),
        ],
        related_codes: &["E0181"],
        example: Some(DiagnosticFixExample {
            title: "Keep binary subtraction on the same line",
            failing: "pub fn diff(a: i64, b: i64) -> i64 {\n    a\n    - b\n}\n",
            corrected: "pub fn diff(a: i64, b: i64) -> i64 {\n    a - b\n}\n",
        }),
    },
    simple_diag(
        "E0215",
        "checker",
        "check",
        "Cross-pool handle or path-dependent pool index mismatch.",
        "An index, span, or generational handle produced by one pool instance (`a.nodes`) was passed to a different pool instance (`b.nodes`), violating region/ABA safety.",
        "Use handles only with the exact pool instance that minted them, or use checked `DetachedHandle` lookups when crossing boundaries.",
        &[single_error_variant(
            "cross_pool_handle",
            "Path-dependent pool handle used with a different pool instance.",
        )],
        &["E0304", "E0305"],
    ),
    simple_diag(
        "E0216",
        "checker",
        "check",
        "Invalid operator operand type or unresolved method call.",
        "A bitwise operator received a non-integer operand (`bool`, `f64`, `Str`, struct), or a method call named no method on the receiver type.",
        "Check the receiver/operand types (`trout describe types`) and use a supported method or integer operand.",
        &[
            single_error_variant(
                "non_integer_bitwise",
                "Bitwise operator (`&`, `|`, `^`, `~`, `<<`, `>>`) applied to a non-integer type.",
            ),
            single_error_variant(
                "unknown_method",
                "Method name does not exist on the inferred receiver type.",
            ),
        ],
        &["E0181", "E0319"],
    ),
    simple_diag(
        "E0304",
        "checker",
        "check",
        "Overlapping mutable projections (MVS aliasing violation).",
        "A call passed overlapping mutable paths (for example `swap(mut x, mut x)` or overlapping fields of the same root), violating Mutable Value Semantics exclusivity.",
        "Pass disjoint variables or split collections/pools into disjoint slices or subpools before mutating both.",
        &[single_error_variant(
            "overlapping_mut_paths",
            "Two arguments alias overlapping mutable paths at one call site.",
        )],
        &["E0305", "E0320"],
    ),
    DiagnosticEntry {
        code: "E0305",
        subsystem: "checker",
        phase: "check",
        default_severity: "error",
        summary: "Concurrent sibling tasks share one mutable `@stack` pool.",
        explanation: "Sibling tasks spawned inside `async scope(mut tasks) |s|` cannot share a single mutable `@stack` bump cursor because concurrent allocations would race on rollback and cursor state.",
        guidance: "Split the parent pool into disjoint subpools with `let (mut left, mut right) = p.try_split(n1, n2)?` and pass each sibling its own subpool.",
        variants: &[single_error_variant(
            "shared_mut_pool_in_async_scope",
            "Two concurrent `s.spawn(...)` tasks capture the same mutable `@stack` pool.",
        )],
        related_codes: &["E0304", "E0311", "E0315"],
        example: Some(DiagnosticFixExample {
            title: "Split `@stack` pool with `try_split` for concurrent siblings",
            failing: "fn work(mut p: @stack) -> Result[i64, PoolFull] ! Async, Alloc(p) { Ok(1) }\n\
pub fn bad_shared(mut tasks: TaskPool, mut p: @stack) -> Result[(i64, i64), PoolFull] ! Async, Alloc(p) {\n\
    async scope(mut tasks) |s| {\n\
        let a = s.spawn(work(mut p))\n\
        let b = s.spawn(work(mut p))\n\
        s.try_join(a, b).await\n\
    }\n\
}\n",
            corrected: "fn work(mut p: @stack) -> Result[i64, PoolFull] ! Async, Alloc(p) { Ok(1) }\n\
pub fn good_split(mut p: @stack) -> Result[(i64, i64), PoolFull] ! Async, Alloc(p) {\n\
    let mut tasks = TaskPool::fixed(2)\n\
    let (mut left, mut right) = p.try_split(128, 128)?\n\
    async scope(mut tasks) |s| {\n\
        let a = s.spawn(work(mut left))\n\
        let b = s.spawn(work(mut right))\n\
        s.try_join(a, b).await\n\
    }\n\
}\n",
        }),
    },
    simple_diag(
        "E0310",
        "checker",
        "check",
        "Pool region escape or invalid `@p` region tag.",
        "A pool-backed value escaped its owning local pool scope or referenced a region parameter not in scope.",
        "Accept a caller-supplied `mut p: @stack` parameter with `! Alloc(p)` and return `T @p`, or copy out fixed scalar results.",
        &[single_error_variant(
            "region_escape",
            "Returned or stored `@p` view outlives its owning pool.",
        )],
        &["E0311", "E0107"],
    ),
    simple_diag(
        "E0311",
        "checker",
        "check",
        "Missing `! Alloc(p)` effect for pool allocation.",
        "A function allocated into caller-supplied pool `p` without declaring `! Alloc(p)` in its signature.",
        "Add `! Alloc(p)` to the function signature (and callers that forward `mut p: @stack`) without adding unrelated effects.",
        &[single_error_variant(
            "missing_alloc_effect",
            "Allocation into pool `p` requires `! Alloc(p)`.",
        )],
        &["E0310", "E0312", "E0316"],
    ),
    simple_diag(
        "E0312",
        "checker",
        "check",
        "Missing `! Mem` effect for OS memory reservation.",
        "Calling virtual/dynamic memory reservation APIs (`StackPool::virtual`, `try_reserve`, `mmap_readonly`) requires explicit `! Mem` authority.",
        "Prefer fixed-capacity `StackPool::fixed(N)` when bounded, or declare `! Mem` (and grant it in root `trout.toml` if in a dependency).",
        &[single_error_variant(
            "missing_mem_effect",
            "OS memory reservation requires `! Mem`.",
        )],
        &["E0311", "E0317"],
    ),
    simple_diag(
        "E0313",
        "checker",
        "check",
        "Invalid effect polymorphism bound or `[!E: Sync]` instantiated with `Async`.",
        "An effect variable combined contradictory `Sync + Async` bounds or a `[!E: Sync]` parameter was instantiated with an `! Async` effect/callback.",
        "Use unbounded `[!E]` or `[!E: Async]` if suspending callbacks are intended, or pass a synchronous callback to `[!E: Sync]`.",
        &[
            single_error_variant(
                "contradictory_effect_bounds",
                "Effect variable declares both `Sync` and `Async` bounds.",
            ),
            single_error_variant(
                "sync_bound_async_instantiation",
                "`[!E: Sync]` was instantiated with `! Async` or a suspending callback.",
            ),
        ],
        &["E0315", "E0316"],
    ),
    simple_diag(
        "E0314",
        "checker",
        "check",
        "Missing `! FFI` effect or unauthorized `trusted extern \"C\"` usage.",
        "Calling a `trusted extern \"C\"` declaration requires `! FFI` in the function signature and root `[trust]` authorization.",
        "Quarantine C calls behind a narrow `! FFI` wrapper and authorize the module explicitly in the root `trout.toml` `[trust]` table.",
        &[single_error_variant(
            "missing_ffi_effect",
            "FFI call requires `! FFI` and explicit root `[trust]` authorization.",
        )],
        &["E0106", "E0317", "L0102"],
    ),
    simple_diag(
        "E0329",
        "checker",
        "check",
        "Invalid `trusted extern` declaration or target.",
        "A `trusted extern` block must use the `\"C\"` ABI and declare only non-generic, receiverless functions whose parameters (passed by value) and return type are C scalars (`bool`, `i8`-`i64`, `u8`-`u64`, `isize`, `usize`, `f32`, `f64`). Its `req`/`ens` guards may only name parameters, `ret` (in `ens`), consts and ghost names. Symbols may not use the reserved `trout_` prefix, two packages binding one C symbol must agree on its signature, and WebAssembly targets have no C ABI to import from. Wrong call arity or argument types are reported as `E0216`.",
        "Fix the declaration, or wrap richer values in a narrow Trout function that passes scalars to C.",
        &[
            single_error_variant("unsupported_abi", "ABI string other than \"C\"."),
            single_error_variant(
                "unsupported_signature",
                "Parameter or return type, mode, generic or receiver has no C ABI meaning.",
            ),
            single_error_variant(
                "reserved_or_conflicting_symbol",
                "Reserved `trout_` prefix, or one C symbol declared with conflicting signatures.",
            ),
            single_error_variant(
                "unsupported_target",
                "`trusted extern` on a WebAssembly target.",
            ),
        ],
        &["E0314", "E0216", "E0319"],
    ),
    simple_diag(
        "E0315",
        "checker",
        "check",
        "Missing `! Async` authority for `.await`, `async scope`, or `[!Async]` call.",
        "Suspending operations (`.await`, `async scope`, or calling an `! Async` / `[!E: Async]` function) require `! Async` (or `[!E: Async]`) in the enclosing signature.",
        "Declare `! Async` on the enclosing function or keep synchronous code non-suspending.",
        &[single_error_variant(
            "missing_async_effect",
            "Suspending expression requires `! Async` or `[!E: Async]`.",
        )],
        &["E0313", "E0316", "E0305"],
    ),
    DiagnosticEntry {
        code: "E0316",
        subsystem: "checker",
        phase: "check",
        default_severity: "error",
        summary: "Undeclared ambient effect or suspending callback in a synchronous context.",
        explanation: "`E0316` covers distinct effect-authority violations: (1) calling an operation that needs an ambient effect (`! IO`, `! FS`, `! Net`, `! Clock`, `! Rand`, `! Env`, `! Process`, `! Thread`, `! FFI`) not declared on the enclosing function; (2) passing a suspending `! Async` callback to a strictly synchronous callback parameter; or (3) using forbidden ambient effects inside a scoped thread worker.",
        guidance: "Declare only the minimal required effect on the function signature (least privilege), or make the callback synchronous / update the higher-order parameter to `[!E]` when async suspension is intended.",
        variants: &[
            single_error_variant(
                "undeclared_ambient_effect",
                "Function body calls an effectful API without declaring the required `! Effect`.",
            ),
            single_error_variant(
                "synchronous_callback_suspends",
                "A suspending `! Async` closure or function was passed to a synchronous `fn(...) -> ...` parameter.",
            ),
            single_error_variant(
                "disallowed_worker_effect",
                "A `std::thread::scope` worker attempted an ambient host effect or implicit capture.",
            ),
        ],
        related_codes: &["E0311", "E0313", "E0315", "E0317"],
        example: Some(DiagnosticFixExample {
            title: "Declare the minimal required `! IO` effect",
            failing: "pub fn greet() {\n    println(\"hi\")\n}\n",
            corrected: "pub fn greet() ! IO {\n    println(\"hi\")\n}\n",
        }),
    },
    simple_diag(
        "E0317",
        "checker",
        "check",
        "Capability sandboxing violation (ungranted dependency or `Process` effect).",
        "A dependency used an ambient effect not granted in the root `trout.toml` `allow_effects`, attempted transitive capability widening, or a package used `! Process` without a root `[capabilities]` grant.",
        "Grant only the exact needed effect to the exact package in the root `trout.toml` (never widen transitively), or replace the effectful call with a pure alternative.",
        &[
            single_error_variant(
                "ungranted_dependency_effect",
                "Dependency uses an ambient effect not listed in root `allow_effects`.",
            ),
            single_error_variant(
                "missing_process_capability",
                "`! Process` requires an explicit root `[capabilities]` grant.",
            ),
        ],
        &["E0179", "E0316", "L0204"],
    ),
    simple_diag(
        "E0318",
        "checker",
        "check",
        "Non-test code references an `@test` or `@sim_test` item.",
        "Test items are stripped from production builds and may only be referenced by other `@test` / `@sim_test` functions.",
        "Move shared helper logic into a regular non-test function.",
        &[single_error_variant(
            "test_ref_from_prod",
            "Production code calls or names an `@test`/`@sim_test` function.",
        )],
        &["E0319"],
    ),
    simple_diag(
        "E0319",
        "checker",
        "check",
        "Duplicate or colliding callable / symbol definition.",
        "Two top-level functions, impl methods, or spec members lowered to the same callable key or verification report symbol, or an ambiguous unqualified static name collided.",
        "Rename one definition or qualify static calls with their exact `Type::fn` path.",
        &[
            single_error_variant(
                "duplicate_callable_key",
                "Two definitions share the same MIR/verifier callable symbol.",
            ),
            single_error_variant(
                "ambiguous_static_call",
                "Unqualified call name matches multiple static definitions.",
            ),
        ],
        &["E0105", "E0180", "E0216"],
    ),
    simple_diag(
        "E0320",
        "checker",
        "check",
        "Linear handle, frozen buffer, or scoped borrow ownership violation.",
        "A linear handle (file, socket, child pipe, `Mmap`, or `into_str` buffer) was used after `move`, aliased across exclusive ownership, or leaked without consumption.",
        "Consume linear handles exactly once with explicit `move` (`close(move h)`), avoid aliasing `into_str` buffers, and keep `with_mapped_bytes` borrows non-escaping.",
        &[
            single_error_variant(
                "use_after_move",
                "Linear handle or moved buffer was accessed after ownership transfer.",
            ),
            single_error_variant(
                "aliasing_freeze_or_borrow",
                "Buffer freeze (`into_str`) or mapped-bytes borrow violated exclusivity or escaped.",
            ),
        ],
        &["E0304", "E0310", "E0321"],
    ),
    DiagnosticEntry {
        code: "E0321",
        subsystem: "checker",
        phase: "check",
        default_severity: "error",
        summary: "Disallowed ownership transfer or capture across a task-group or worker boundary.",
        explanation: "A `TaskGroup` context, input, result, or closure attempted to transfer a borrowed view (`Str`, `Bytes`, `Slice`, `@p` struct), a shared pool cursor or disjoint subpool (`StackPool`, `Chunk`), a scheduler-pinned resource (`TcpListener`, `File`, `Channel`), a linear handle hidden inside a record, an implicit outer capture, or a connection handle without `move`.",
        guidance: "Pass pure copied values or sealed sync handles across task boundaries, transfer accepted connection streams (`TcpStream`, `TlsStream`, `UnixStream`) directly with `move`, allocate disjoint local `StackPool::fixed(...)` pools inside each worker, and return pure copied results.",
        variants: &[
            single_error_variant(
                "borrowed_view_or_pool_crossing_task",
                "A borrowed view, region-bound struct, or pool cursor crossed a task-group input, context, or result boundary.",
            ),
            single_error_variant(
                "scheduler_pinned_or_hidden_handle",
                "A scheduler-pinned handle or linear handle hidden inside a record/container crossed a task boundary.",
            ),
            single_error_variant(
                "disallowed_task_closure_capture",
                "A task-group worker closure implicitly captured an outer binding or `self`.",
            ),
        ],
        related_codes: &["E0305", "E0310", "E0320"],
        example: Some(DiagnosticFixExample {
            title: "Pass copied values instead of borrowed `Str` across a task group",
            failing: "use std::task\n\
fn bad_worker(s: Str) -> Result[i64, i64] { Ok(s.len) }\n\
pub fn bad_group() -> i64 ! Async {\n\
    let mut tasks = TaskPool::fixed(2)\n\
    pool frames = StackPool::fixed(4096)\n\
    async scope(mut tasks) |s| {\n\
        let _ = s.group(mut frames, 2, bad_worker)\n\
        0\n\
    }\n\
}\n",
            corrected: "use std::task\n\
fn good_worker(n: i64) -> Result[i64, i64] { Ok(n + 1) }\n\
pub fn good_group() -> i64 ! Async {\n\
    let mut tasks = TaskPool::fixed(2)\n\
    pool frames = StackPool::fixed(4096)\n\
    async scope(mut tasks) |s| {\n\
        let mut g = match s.group(mut frames, 2, good_worker) {\n\
            Ok(gr) => gr,\n\
            Err(_) => return -1,\n\
        }\n\
        let _ = g.try_spawn(41)\n\
        let _ = g.drain().await\n\
        0\n\
    }\n\
}\n",
        }),
    },
    simple_diag(
        "E0322",
        "checker",
        "check",
        "A struct literal or field access doesn't match the struct's fields.",
        "A struct literal names a field that the struct doesn't have, leaves one out or sets one twice, or an expression reads a field that doesn't exist.",
        "Compare the field names with the struct's declaration. A struct literal sets every field exactly once.",
        &[
            single_error_variant("unknown_field", "The struct has no field with this name."),
            single_error_variant("missing_field", "The struct literal leaves out a field."),
            single_error_variant("repeated_field", "The struct literal sets a field twice."),
        ],
        &["E0324"],
    ),
    simple_diag(
        "E0323",
        "lowering",
        "check",
        "A pool-backed value outlives its pool.",
        "A `Str`, `Bytes`, slice or other view is returned, stored or kept by a call in a place that lives longer than the `StackPool` that holds its memory. The message names the value, its pool and what keeps it.",
        "Copy the value into the longer-lived pool first, for example with `Str::from_lit(mut p, s)`, or declare the pool in the scope that needs the value.",
        &[single_error_variant(
            "escaping_view",
            "A view is used after the scope of the pool it belongs to.",
        )],
        &["E0304", "E0310", "E0324"],
    ),
    simple_diag(
        "E0324",
        "lowering",
        "check",
        "A value has a different type than its context expects.",
        "An argument, return value, field, element, assignment, condition or branch has another type than the place it goes to, or a method called through `dyn` has other types than its `spec` declares.",
        "Change the value or the declared type. Use `as` between number types, and `Bytes::from_str` or `Str::from_bytes` between text and bytes.",
        &[single_error_variant(
            "type_mismatch",
            "The expected and found types differ.",
        )],
        &["E0216", "E0322"],
    ),
    simple_diag(
        "E0325",
        "lowering",
        "check",
        "The function can't be compiled.",
        "The checker's other rules accept the function, but the compiler can't generate code for it. Examples are a call to an unknown function, `?` on a value that isn't a `Result` or `Option`, and a feature that isn't supported yet.",
        "Follow the message, which describes the expression at the reported location.",
        &[single_error_variant(
            "not_compilable",
            "Code generation rejected an expression.",
        )],
        &["E0322", "E0323", "E0324", "E0326"],
    ),
    simple_diag(
        "E0326",
        "lowering",
        "check",
        "A `match` doesn't cover every value.",
        "Some value of the matched type reaches no arm. The message shows a pattern for it. Number patterns never cover every number.",
        "Add an arm for the missing pattern, or end with `_ =>`.",
        &[single_error_variant(
            "uncovered_pattern",
            "No arm matches the pattern in the message.",
        )],
        &["E0324"],
    ),
    simple_diag(
        "E0327",
        "checker",
        "check",
        "A function is stored instead of passed.",
        "A function or closure is an argument of a call, or a closure has a name in the function that declares it. It can't be a field, an element, an enum payload, a return value or a constant.",
        "Declare a `spec` with a method for the work, implement it once per variant, and store a `Box[dyn Spec]`.",
        &[single_error_variant(
            "stored_function",
            "A type or an expression stores a function.",
        )],
        &["E0325"],
    ),
    simple_diag(
        "E0328",
        "checker",
        "check",
        "A method changes a `self` that it can't change.",
        "A method that takes `self` works on a copy. It assigns to one of its own fields, or calls a `mut self` method on one, and the change would be lost. An implementation also can't take `mut self` where its `spec` declares `self`.",
        "Take `mut self` if the caller should see the change. Copy the field into a `let mut` variable to work on it locally. To share data between HTTP requests or tasks, use `std::state::State`.",
        &[
            single_error_variant(
                "read_only_self",
                "The change to a field of `self` would be lost.",
            ),
            single_error_variant(
                "receiver_mismatch",
                "The `spec` declares `self` and the implementation takes `mut self`.",
            ),
        ],
        &["E0304"],
    ),
    // --- Runtime inline code (E0412) ---
    simple_diag(
        "E0412",
        "runtime",
        "runtime",
        "Completion-before-reclaim invariant violated in `TaskPool`.",
        "An async scope or `TaskPool` attempted to reclaim task memory while in-flight I/O or child cancellation had not yet been acknowledged.",
        "Ensure structured cancellation awaits child acknowledgement (`try_join`/`race` teardown) before reclaiming pool storage; run `@sim_test --trace` to inspect the event log.",
        &[single_error_variant(
            "unacknowledged_io_on_reclaim",
            "Runtime `TaskPool` detected unacknowledged in-flight I/O during scope reclamation.",
        )],
        &["E0305", "E0315"],
    ),
    // --- Spec Lock & Package Lock Violations (L0101-L0204) ---
    simple_diag(
        "L0101",
        "spec_lock",
        "verify",
        "Transitive spec closure or verifier policy differs from approved baseline.",
        "A locked `spec` definition, its transitive dependency closure, or the `[verify]` policy changed relative to `trout.lock.spec` / `--lock-baseline`.",
        "Restore the approved contract/policy if the drift was unintended, or review and regenerate `trout.lock.spec` with `trout spec lock` after explicit contract approval.",
        &[
            single_error_variant(
                "spec_closure_mismatch",
                "Computed spec closure SHA-256 differs from approved baseline.",
            ),
            single_error_variant(
                "locked_spec_removed",
                "A spec present in the baseline was removed.",
            ),
            single_error_variant(
                "verifier_policy_changed",
                "Workspace `[verify]` policy differs from baseline.",
            ),
        ],
        &["L0102", "L0103", "L0203"],
    ),
    simple_diag(
        "L0102",
        "spec_lock",
        "check_and_verify",
        "Unapproved `@unverified` or FFI trust boundary expansion.",
        "A module uses `@unverified` or `trusted extern \"C\"` outside the approved `[trust]` baseline, or the trust list changed relative to the spec lock baseline.",
        "Remove the unapproved `@unverified` / FFI exemption so the function is formally verified, or explicitly approve the trust boundary change in `[trust]` and review the spec lock diff.",
        &[
            single_error_variant(
                "unapproved_trust_exemption",
                "Item uses `@unverified` or FFI without matching root `[trust]` entry.",
            ),
            single_error_variant(
                "trust_baseline_changed",
                "Approved trust set differs from `--lock-baseline`.",
            ),
        ],
        &["L0101", "L0103", "E0314", "V0301"],
    ),
    simple_diag(
        "L0103",
        "spec_lock",
        "verify",
        "Local `trout.lock.spec` differs from the CI-approved baseline.",
        "The working tree's `trout.lock.spec` file does not match the `--lock-baseline` file supplied to `trout verify`.",
        "Do not hand-edit `trout.lock.spec`; align local specs with the approved baseline or obtain review for an intentional spec update.",
        &[single_error_variant(
            "local_spec_lock_mismatch",
            "Local `trout.lock.spec` entries or root hash disagree with `--lock-baseline`.",
        )],
        &["L0101", "L0102"],
    ),
    simple_diag(
        "L0201",
        "package_lock",
        "resolve",
        "Malformed or tampered `trout.lock` file.",
        "`trout.lock` failed integrity-hash verification or syntax validation (including retired fields such as `proof_bundle_hash`).",
        "Regenerate `trout.lock` cleanly with `trout fetch` or `trout update`.",
        &[
            single_error_variant(
                "lockfile_hash_mismatch",
                "Computed `trout.lock` integrity hash does not match stored hash.",
            ),
            single_error_variant(
                "lockfile_parse_error",
                "Syntax or retired-field error in `trout.lock`.",
            ),
        ],
        &["E0171", "E0172", "L0202"],
    ),
    simple_diag(
        "L0202",
        "package_lock",
        "resolve",
        "Locked build (`--locked`) disagrees with `trout.lock`.",
        "`trout.lock` is missing, omits a resolved package, or pins a different version, git revision, or source-tree hash than the current workspace.",
        "Run `trout fetch` or `trout update` to refresh `trout.lock`, then commit the updated lockfile.",
        &[
            single_error_variant(
                "missing_lockfile",
                "`--locked` build found no `trout.lock`.",
            ),
            single_error_variant(
                "locked_package_drift",
                "Resolved package version, git rev, or source hash differs from `trout.lock`.",
            ),
        ],
        &["L0201", "L0203", "L0204", "E0175"],
    ),
    simple_diag(
        "L0203",
        "package_lock",
        "resolve",
        "Dependency spec closure hash differs from `trout.lock`.",
        "A resolved dependency's computed spec closure hash disagreed with the hash recorded in `trout.lock`.",
        "Inspect dependency contract changes before refreshing `trout.lock` with `trout update`.",
        &[single_error_variant(
            "locked_dep_spec_drift",
            "Dependency spec closure hash drifted from `trout.lock`.",
        )],
        &["L0101", "L0202"],
    ),
    simple_diag(
        "L0204",
        "package_lock",
        "resolve",
        "Granted dependency capability set differs from `trout.lock`.",
        "The root manifest's `allow_effects` or trust grants for a dependency no longer match the capabilities locked in `trout.lock`.",
        "Audit the capability change for least privilege and update `trout.lock` explicitly if intended.",
        &[single_error_variant(
            "locked_capability_drift",
            "Manifest capability/trust grants disagree with `trout.lock`.",
        )],
        &["E0317", "L0202"],
    ),
    // --- Verification & Proof Obligations (V0101-V0403) ---
    DiagnosticEntry {
        code: "V0101",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "conditional",
        summary: "Pool capacity, call precondition, or sequence bounds obligation.",
        explanation: "A `V0101` obligation may be `proven` (safe allocation/precondition) or `refuted`/`unknown` (insufficient pool capacity, unrepresentable layout, or failed call precondition). Always inspect the obligation's `status` and `kind`; a `V0101` code alone is not an error.",
        guidance: "When `refuted` or `unknown`, strengthen the caller's `req p.remaining() >= layout_of[T](n)` or precondition guards, or switch to fallible `try_alloc_slice` returning `Result[_, PoolFull]`.",
        variants: &[
            DiagnosticVariant {
                kind: "pool_capacity_proven",
                severity: "info",
                status: Some("proven"),
                summary: "Pool allocation capacity proved sufficient (`POOL_SLICE_OVERHEAD = 16` included).",
            },
            DiagnosticVariant {
                kind: "call_precondition",
                severity: "info",
                status: Some("proven"),
                summary: "Callee `req` precondition proved at call site (severity is `error` when `status` is `refuted`/`unknown`).",
            },
            DiagnosticVariant {
                kind: "pool_capacity_failed",
                severity: "error",
                status: Some("refuted"),
                summary: "Pool allocation can exceed remaining capacity or has an unrepresentable layout.",
            },
        ],
        related_codes: &["V0104", "V0108", "E0311"],
        example: None,
    },
    DiagnosticEntry {
        code: "V0104",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "conditional",
        summary: "Postcondition, index-bounds, arithmetic-range, or runtime-trap verification obligation.",
        explanation: "A `V0104` record appears on BOTH successful proofs (`status = \"proven\"`) and failed proofs (`status = \"refuted\"`). A code alone never determines the proof verdict—inspect `status` (`proven`, `refuted`, `unknown`) and `kind` (`postcondition_proven`, `index_bounds`, `index_bounds_runtime_checked`, `arithmetic_range`, `postcondition_failed`, `runtime_trap_in_verified_fn`).",
        guidance: "When `status` is `proven`, no fix is needed. When `refuted`, inspect the validated counterexample (`inputs`, `observed`, `expected`) and repair the implementation or strengthen loop invariants (`inv`) without weakening the intended `spec`.",
        variants: &[
            DiagnosticVariant {
                kind: "postcondition_proven",
                severity: "info",
                status: Some("proven"),
                summary: "Postcondition clauses proved and Alethe certificate checked locally by `trout-kernel`.",
            },
            DiagnosticVariant {
                kind: "index_bounds",
                severity: "info",
                status: Some("proven"),
                summary: "Slice/array index proved within `0 <= i && i < len` (error when `refuted`).",
            },
            DiagnosticVariant {
                kind: "index_bounds_runtime_checked",
                severity: "info",
                status: Some("proven"),
                summary: "Index bound the verifier could not prove in a contract-free function (no `req`/`ens`, no loop `inv`/`dec`); the generated code checks it at run time and traps with code 105. `trout run` and `trout build` proceed. Applies only to indexing a `Slice`, `MutSlice`, `Str` or `Bytes`; an index into a fixed-size array, or an index out of range on every path, stays `unknown`.",
            },
            DiagnosticVariant {
                kind: "arithmetic_range",
                severity: "info",
                status: Some("proven"),
                summary: "Arithmetic range obligation proved within bounds.",
            },
            DiagnosticVariant {
                kind: "postcondition_failed",
                severity: "error",
                status: Some("refuted"),
                summary: "Concrete validated counterexample violates an `ens` postcondition clause.",
            },
            DiagnosticVariant {
                kind: "runtime_trap_in_verified_fn",
                severity: "error",
                status: Some("refuted"),
                summary: "Verified function trapped on a concrete input satisfying its `req` preconditions.",
            },
        ],
        related_codes: &["V0101", "V0108", "V0201", "V0402"],
        example: Some(DiagnosticFixExample {
            title: "Fix off-by-one postcondition refutation (`V0104`)",
            failing: "pub fn spend(left: i64) -> i64\n  req left >= 1\n  ens ret >= 0\n{\n    left - 2\n}\n",
            corrected: "pub fn spend(left: i64) -> i64\n  req left >= 1\n  ens ret >= 0\n{\n    left - 1\n}\n",
        }),
    },
    DiagnosticEntry {
        code: "V0108",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "conditional",
        summary: "Fixed-width integer overflow check obligation.",
        explanation: "Tracks whether integer arithmetic stays within the target type's bounds (`i8`..`i128`, `u8`..`u128`, `usize`). May be `proven` (`overflow_proven`) or `refuted` (`integer_overflow`).",
        guidance: "When `refuted`, add tight input range `req` preconditions (for example `req cap <= usize::MAX / 4`), or use explicit wrapping (`+%`), saturating (`+|`), or checked (`+?`) operators if wrap/clamp/Option semantics are intended.",
        variants: &[
            DiagnosticVariant {
                kind: "overflow_proven",
                severity: "info",
                status: Some("proven"),
                summary: "Arithmetic operation proved within its integer type's representable range.",
            },
            DiagnosticVariant {
                kind: "integer_overflow",
                severity: "error",
                status: Some("refuted"),
                summary: "Arithmetic operation can overflow its fixed-width integer range on valid inputs.",
            },
        ],
        related_codes: &["V0104", "V0101"],
        example: None,
    },
    DiagnosticEntry {
        code: "V0201",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "error",
        summary: "Vacuous (unsatisfiable) `req` precondition.",
        explanation: "The conjunction of `req` clauses admits no valid input (for example `req x > 5 && x < 3`), which would otherwise make any postcondition trivially true.",
        guidance: "Repair the contradictory bounds in `req` so the precondition domain is non-empty.",
        variants: &[DiagnosticVariant {
            kind: "vacuous_precondition",
            severity: "error",
            status: Some("refuted"),
            summary: "Precondition intervals have an empty intersection.",
        }],
        related_codes: &["V0104"],
        example: Some(DiagnosticFixExample {
            title: "Make `req` interval satisfiable",
            failing: "pub fn clamp_bad(x: i64) -> i64\n  req x > 5 && x < 3\n  ens ret >= 0\n{\n    0\n}\n",
            corrected: "pub fn clamp_ok(x: i64) -> i64\n  req x >= 3 && x <= 5\n  ens ret >= 0\n{\n    x\n}\n",
        }),
    },
    simple_diag(
        "V0301",
        "checker",
        "check_and_verify",
        "Verified function calls an `@unverified` or FFI-tainted symbol.",
        "Calling an `@unverified` function or a `trusted extern \"C\"` binding from a verified function taints the trust boundary; callers of externs must therefore be `@unverified`, and `query trust-audit` lists the whole reverse-call chain.",
        "Remove `@unverified` from the callee and prove its contract, or explicitly quarantine the caller with `@unverified` and root `[trust]` if FFI is unavoidable.",
        &[single_error_variant(
            "unverified_call_from_verified",
            "Verified function calls an unverified or transitively tainted callee.",
        )],
        &["V0302", "L0102", "E0314"],
    ),
    simple_diag(
        "V0302",
        "checker",
        "check_and_verify",
        "Non-executable contract construct on an `@unverified` function.",
        "Contracts on `@unverified` functions and `trusted extern` guards are checked at runtime, so they cannot reference erased `ghost fn` helpers, mathematical `int`/`real` casts, `old(..)` or quantifiers.",
        "Prove the function without `@unverified`, or restrict its runtime-checked contract to executable finite expressions.",
        &[
            single_error_variant(
                "ghost_call_in_runtime_contract",
                "Runtime-checked contract calls erased `ghost fn`.",
            ),
            single_error_variant(
                "ghost_type_in_runtime_contract",
                "Runtime-checked contract casts to mathematical `int` or `real`.",
            ),
            single_error_variant(
                "unbounded_quantifier_in_runtime_contract",
                "Runtime-checked contract uses an unbounded `forall`/`exists` quantifier.",
            ),
        ],
        &["V0301", "L0102"],
    ),
    DiagnosticEntry {
        code: "V0401",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "error",
        summary: "Verification solver resource budget (`rlimit`) exhausted.",
        explanation: "The Tier 0 verifier reached the configured `--rlimit` / `[verify]` budget before finding a proof or counterexample, yielding an `unknown` verdict (which fails verification).",
        guidance: "Decompose complex functions with helper contracts and explicit loop `inv`/`dec` clauses, or increase `--rlimit` if the proof is simply larger than the current budget.",
        variants: &[DiagnosticVariant {
            kind: "solver_budget_exhausted",
            severity: "error",
            status: Some("unknown"),
            summary: "Prover reached resource limit before deciding the obligation.",
        }],
        related_codes: &["V0402", "V0403"],
        example: None,
    },
    DiagnosticEntry {
        code: "V0402",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "error",
        summary: "Obligation outside Tier 0 decidable fragment or invalid Alethe certificate.",
        explanation: "The built-in Tier 0 prover could not decide the predicate (unsupported theory or binary64 contract shape), or `trout-kernel` rejected a generated Alethe proof certificate.",
        guidance: "Express contracts in linear integer arithmetic, bounded slices/pools, and supported ghost predicates so Tier 0 can produce a kernel-checked Alethe certificate; never downgrade `unknown` verdicts.",
        variants: &[
            DiagnosticVariant {
                kind: "unsupported_theory_tier0",
                severity: "error",
                status: Some("unknown"),
                summary: "Predicate falls outside the Tier 0 built-in prover fragment.",
            },
            DiagnosticVariant {
                kind: "missing_measure",
                severity: "error",
                status: Some("unknown"),
                summary: "A recursive function with a contract has no `dec` clause.",
            },
            DiagnosticVariant {
                kind: "recursion_decrease",
                severity: "error",
                status: Some("unknown"),
                summary: "A recursive call is not shown to make `dec` smaller and keep it at least 0.",
            },
            DiagnosticVariant {
                kind: "unsupported_binary64_contract",
                severity: "error",
                status: Some("unknown"),
                summary: "Floating-point contract form is not decidable by Tier 0.",
            },
            DiagnosticVariant {
                kind: "certificate_invalid",
                severity: "error",
                status: Some("unknown"),
                summary: "Generated Alethe proof certificate failed local `trout-kernel` replay.",
            },
        ],
        related_codes: &["V0401", "V0403", "V0104"],
        example: None,
    },
    DiagnosticEntry {
        code: "V0403",
        subsystem: "verifier",
        phase: "verify",
        default_severity: "error",
        summary: "Specification gap (`spec` member missing implementation or contract coverage).",
        explanation: "A declared `spec` function has no matching verified `impl` member or leaves a verification gap in the workspace.",
        guidance: "Provide a complete `impl` for every `spec` member and verify it with `trout verify --strict`.",
        variants: &[DiagnosticVariant {
            kind: "spec_gap",
            severity: "error",
            status: Some("unknown"),
            summary: "Declared `spec` obligation lacks a matching verified implementation.",
        }],
        related_codes: &["V0402", "L0101"],
        example: None,
    },
];

fn registry_diag_entry(kind: RegistryErrorKind) -> DiagnosticEntry {
    macro_rules! reg {
        ($vkind:literal, $summary:literal, $explanation:literal, $guidance:literal, $related:expr) => {
            DiagnosticEntry {
                code: kind.code(),
                subsystem: "registry",
                phase: "registry",
                default_severity: "error",
                summary: $summary,
                explanation: $explanation,
                guidance: $guidance,
                variants: const { &[single_error_variant($vkind, $summary)] },
                related_codes: $related,
                example: None,
            }
        };
    }

    match kind {
        RegistryErrorKind::Json => reg!(
            "registry_json",
            "Malformed or non-canonical registry JSON.",
            "A registry document failed strict JSON parsing or canonical serialization checks.",
            "Verify the feed/record document is valid canonical UTF-8 JSON.",
            &["E0501"]
        ),
        RegistryErrorKind::Schema => reg!(
            "registry_schema",
            "Registry document missing required field or wrong field type.",
            "A root, index, release record, or registration JSON document violated the v0.3 registry schema.",
            "Validate the document against `docs/registry-v0.3.md` before republishing or admitting.",
            &["E0500", "E0502"]
        ),
        RegistryErrorKind::Unsupported => reg!(
            "registry_unsupported",
            "Unsupported registry document format version or critical field.",
            "The registry document requires a newer protocol version or unrecognized critical extension.",
            "Upgrade `trout` to a release supporting this registry format version.",
            &["E0501"]
        ),
        RegistryErrorKind::Name => reg!(
            "registry_invalid_name",
            "Invalid, reserved, or unowned registry package name.",
            "The package name violates Trout registry naming rules, is reserved, or is not registered to the repository.",
            "Choose a valid lowercase package name and register ownership before publishing.",
            &["E0512"]
        ),
        RegistryErrorKind::Substitution => reg!(
            "registry_substitution",
            "Document belongs to a different registry, package, version, or type.",
            "Cross-document identity fields disagreed, indicating a substitution or replay attempt.",
            "Reject the mismatched artifact and fetch fresh signed metadata for the intended registry/package/version.",
            &["E0509", "E0510"]
        ),
        RegistryErrorKind::Signature => reg!(
            "registry_signature",
            "Ed25519 threshold signature verification failed.",
            "The root or feed metadata lacked a valid threshold of authorized Ed25519 signatures.",
            "Verify signing keys and quorum policy; never bypass signature checks.",
            &["E0506", "E0521"]
        ),
        RegistryErrorKind::Root => reg!(
            "registry_root_chain",
            "Registry root chain could not advance or would roll back.",
            "The root metadata sequence number, previous-root link, or key rotation failed chain verification.",
            "Inspect the root progression with `trout registry root check`.",
            &["E0505", "E0508"]
        ),
        RegistryErrorKind::Expired => reg!(
            "registry_expired",
            "Signed registry metadata has expired.",
            "A root, registry snapshot, or release document is past its expiration timestamp.",
            "Refresh the registry feed metadata (`trout registry refresh`) or check system clock accuracy.",
            &["E0506", "E0508"]
        ),
        RegistryErrorKind::Rollback => reg!(
            "registry_rollback",
            "Registry generation rolled back or mutated at the same generation.",
            "The fetched registry feed has a lower generation than previously trusted state or changed content at the same generation.",
            "Treat as potential freeze/rollback tampering; investigate feed history before accepting.",
            &["E0507", "E0509"]
        ),
        RegistryErrorKind::Tampered => reg!(
            "registry_tampered",
            "Version list dropped or altered a previously seen release.",
            "Monotonic version history verification detected a removed or modified release entry.",
            "Reject the tampered feed; releases may only be yanked or revoked, never silently rewritten.",
            &["E0508", "E0510"]
        ),
        RegistryErrorKind::Digest => reg!(
            "registry_digest_mismatch",
            "Archive or record SHA-256 digest or byte size mismatch.",
            "Downloaded or staged bytes did not match the signed SHA-256 digest or declared size.",
            "Discard the corrupted artifact and re-fetch from the authoritative registry.",
            &["E0509", "E0176"]
        ),
        RegistryErrorKind::Certificate => reg!(
            "registry_sigstore_cert",
            "Sigstore Fulcio certificate chain, identity, or issuer failed verification.",
            "The release bundle's signing certificate did not chain to the trusted Sigstore root or mismatched the publisher workflow identity.",
            "Re-sign from the registered GitHub Actions workflow using the trusted Sigstore root.",
            &["E0512", "E0513"]
        ),
        RegistryErrorKind::Unauthorized => reg!(
            "registry_unauthorized",
            "Signer is not an authorized publisher for this package.",
            "The verified certificate identity does not match the package's registered owner repository/workflow at signing time.",
            "Publish from the registered repository and workflow or update package registration.",
            &["E0511", "E0503"]
        ),
        RegistryErrorKind::Transparency => reg!(
            "registry_rekor",
            "Sigstore Rekor transparency log evidence is missing or invalid.",
            "Inclusion proof, checkpoint signature, or log entry binding failed offline verification.",
            "Ensure the Sigstore bundle includes a valid Rekor inclusion proof matching the trusted root.",
            &["E0511"]
        ),
        RegistryErrorKind::Revoked => reg!(
            "registry_revoked",
            "Release has been revoked by the registry root.",
            "The package version is explicitly listed as revoked and cannot be resolved or admitted.",
            "Upgrade to a non-revoked release.",
            &["E0515", "E0506"]
        ),
        RegistryErrorKind::Yanked => reg!(
            "registry_yanked",
            "Release is yanked and excluded from new resolution.",
            "The publisher yanked this version; new dependency resolution skips it.",
            "Select a newer non-yanked version.",
            &["E0173", "E0514"]
        ),
        RegistryErrorKind::NotFound => reg!(
            "registry_not_found",
            "Package or version does not exist in the registry.",
            "No matching package or version entry was found in the sparse registry index.",
            "Check the package name and version constraint in `trout.toml`.",
            &["E0517", "E0162"]
        ),
        RegistryErrorKind::Transport => reg!(
            "registry_transport",
            "Registry HTTPS or local feed file access failed.",
            "A network request or local feed read returned an error or unreachable status.",
            "Check connectivity, feed path/URL, or run with `--offline` using cached/vendored packages.",
            &["E0516", "E0161"]
        ),
        RegistryErrorKind::State => reg!(
            "registry_client_state",
            "Local registry client state could not be read or written.",
            "The client cache/state directory had permission, lock, or corruption issues.",
            "Check permissions and disk space under the Trout cache directory.",
            &["E0517"]
        ),
        RegistryErrorKind::Archive => reg!(
            "registry_archive",
            "Package archive is malformed, non-canonical, oversized, or contains disallowed entries.",
            "Tar/gzip archive validation rejected symlinks, path traversal, non-canonical headers, or size-limit violations.",
            "Repackage using `trout publish --stage-only` so the archive satisfies canonical safety rules.",
            &["E0510", "E0520"]
        ),
        RegistryErrorKind::Publish => reg!(
            "registry_publish",
            "Package failed publish preconditions or signed record disagrees with local build.",
            "`trout publish` requires a clean git commit, passing static/test gates, and matching build metadata.",
            "Fix failing `fmt`/`check`/`verify`/`test` gates and re-run `trout publish --dry-run`.",
            &["E0519", "E0176"]
        ),
        RegistryErrorKind::Key => reg!(
            "registry_key",
            "Private signing key file or environment variable is missing, malformed, or overly permissive.",
            "Registry signing refused a missing, invalid, or group/world-readable private key.",
            "Restrict key file permissions (for example `chmod 600`) and verify the key format (`trout registry keygen`).",
            &["E0505"]
        ),
    }
}

pub(crate) fn all_diagnostics() -> Vec<DiagnosticEntry> {
    let mut all: Vec<DiagnosticEntry> = CORE_DIAGNOSTICS.to_vec();
    for kind in RegistryErrorKind::ALL {
        all.push(registry_diag_entry(kind));
    }
    all.sort_by_key(|d| d.code);
    all
}

fn find_diagnostic(code: &str) -> Option<DiagnosticEntry> {
    if let Some(entry) = CORE_DIAGNOSTICS.iter().find(|d| d.code == code) {
        return Some(*entry);
    }
    for kind in RegistryErrorKind::ALL {
        if kind.code() == code {
            return Some(registry_diag_entry(kind));
        }
    }
    None
}

fn str_array_json(items: &[&str]) -> JsonVal {
    JsonVal::Array(
        items
            .iter()
            .map(|s| JsonVal::Str((*s).to_string()))
            .collect(),
    )
}

fn opt_str_json(v: Option<&str>) -> JsonVal {
    match v {
        Some(s) => JsonVal::Str(s.to_string()),
        None => JsonVal::Null,
    }
}

fn variant_to_json(v: &DiagnosticVariant) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("kind".into(), JsonVal::Str(v.kind.into()));
    obj.insert("severity".into(), JsonVal::Str(v.severity.into()));
    obj.insert("status".into(), opt_str_json(v.status));
    obj.insert("summary".into(), JsonVal::Str(v.summary.into()));
    JsonVal::Object(obj)
}

fn example_to_json(ex: Option<DiagnosticFixExample>) -> JsonVal {
    match ex {
        Some(e) => {
            let mut obj = BTreeMap::new();
            obj.insert("corrected".into(), JsonVal::Str(e.corrected.into()));
            obj.insert("failing".into(), JsonVal::Str(e.failing.into()));
            obj.insert("title".into(), JsonVal::Str(e.title.into()));
            JsonVal::Object(obj)
        }
        None => JsonVal::Null,
    }
}

fn diag_to_json(d: &DiagnosticEntry) -> JsonVal {
    let mut related: Vec<&str> = d.related_codes.to_vec();
    related.sort_unstable();
    related.dedup();
    let mut obj = BTreeMap::new();
    obj.insert("code".into(), JsonVal::Str(d.code.into()));
    obj.insert(
        "default_severity".into(),
        JsonVal::Str(d.default_severity.into()),
    );
    obj.insert("example".into(), example_to_json(d.example));
    obj.insert("explanation".into(), JsonVal::Str(d.explanation.into()));
    obj.insert("guidance".into(), JsonVal::Str(d.guidance.into()));
    obj.insert("phase".into(), JsonVal::Str(d.phase.into()));
    obj.insert("related_codes".into(), str_array_json(&related));
    obj.insert("subsystem".into(), JsonVal::Str(d.subsystem.into()));
    obj.insert("summary".into(), JsonVal::Str(d.summary.into()));
    obj.insert(
        "variants".into(),
        JsonVal::Array(d.variants.iter().map(variant_to_json).collect()),
    );
    JsonVal::Object(obj)
}

fn retired_to_json(r: &RetiredExclusion) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("code".into(), JsonVal::Str(r.code.into()));
    obj.insert("reason".into(), JsonVal::Str(r.reason.into()));
    obj.insert("replacement".into(), opt_str_json(r.replacement));
    obj.insert("status".into(), JsonVal::Str(r.status.into()));
    JsonVal::Object(obj)
}

fn render_diagnostics_list_text(all: &[DiagnosticEntry]) -> String {
    let mut out = format!("ACTIVE DIAGNOSTIC CODES ({}):\n", all.len());
    for d in all {
        out.push_str(&format!(
            "  {:<6} [{:<12} / {:<11}] {}\n",
            d.code, d.subsystem, d.default_severity, d.summary
        ));
    }
    out.push_str("\nRETIRED / EXCLUDED CODES (not emitted):\n");
    for r in RETIRED_EXCLUSIONS {
        out.push_str(&format!("  {:<6} ({}) {}\n", r.code, r.status, r.reason));
    }
    out.push_str(
        "\nNote: verification codes (`V0101`, `V0104`, `V0108`) may carry `proven`, `refuted`, or `unknown` status; inspect `status` and `kind`.\n\
         Run `trout describe diagnostics <CODE>` (or add `--json`) for variants and corrective guidance.\n",
    );
    out
}

fn render_diagnostic_item_text(d: &DiagnosticEntry) -> String {
    let mut out = format!("Diagnostic: {}\n", d.code);
    out.push_str(&format!(
        "Subsystem: {} (phase: {}, default_severity: {})\n",
        d.subsystem, d.phase, d.default_severity
    ));
    out.push_str(&format!("Summary: {}\n", d.summary));
    out.push_str(&format!("Explanation: {}\n", d.explanation));
    out.push_str(&format!("Guidance: {}\n", d.guidance));
    out.push_str("Variants:\n");
    for v in d.variants {
        match v.status {
            Some(st) => out.push_str(&format!(
                "  - {} [severity={}, status={}]: {}\n",
                v.kind, v.severity, st, v.summary
            )),
            None => out.push_str(&format!(
                "  - {} [severity={}]: {}\n",
                v.kind, v.severity, v.summary
            )),
        }
    }
    if !d.related_codes.is_empty() {
        out.push_str(&format!("Related: {}\n", d.related_codes.join(", ")));
    }
    if let Some(ex) = d.example {
        out.push_str(&format!(
            "\nExample ({}):\n--- failing ---\n{}--- corrected ---\n{}",
            ex.title, ex.failing, ex.corrected
        ));
    }
    out
}

fn list_diagnostics() -> TopicContent {
    let all = all_diagnostics();
    let mut results = BTreeMap::new();
    results.insert(
        "diagnostics".into(),
        JsonVal::Array(all.iter().map(diag_to_json).collect()),
    );
    results.insert(
        "retired_exclusions".into(),
        JsonVal::Array(RETIRED_EXCLUSIONS.iter().map(retired_to_json).collect()),
    );
    TopicContent {
        results_json: JsonVal::Object(results),
        text_body: render_diagnostics_list_text(&all),
    }
}

fn lookup_diagnostic(selector: &str) -> ItemLookup {
    if let Some(entry) = find_diagnostic(selector) {
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("diagnostic".into()));
        results.insert("diagnostic".into(), diag_to_json(&entry));
        return ItemLookup::Found {
            canonical_id: entry.code.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_diagnostic_item_text(&entry),
            },
        };
    }
    ItemLookup::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use trout_check::{
        CheckOptions, VerifierPolicy, check_workspace, compute_spec_lock, verify_against_baseline,
    };
    use trout_registry::RegistryError;
    use trout_syntax::parse_source;
    use trout_verify::verify_workspace;

    #[test]
    fn all_active_diagnostics_are_unique_cross_linked_and_exclude_retired_codes() {
        let all = all_diagnostics();
        assert_eq!(all.len(), 99);

        let codes: BTreeSet<&str> = all.iter().map(|d| d.code).collect();
        assert_eq!(codes.len(), all.len(), "duplicate diagnostic code");

        // Every registry ErrorKind code must resolve cleanly.
        for kind in RegistryErrorKind::ALL {
            assert!(
                matches!(lookup_diagnostic(kind.code()), ItemLookup::Found { .. }),
                "missing registry code {}",
                kind.code()
            );
        }

        // Every related_code must point to an active diagnostic code (zero dangling cross-links).
        for d in &all {
            assert!(!d.variants.is_empty(), "{} has no variants", d.code);
            for rel in d.related_codes {
                assert!(
                    codes.contains(rel),
                    "dangling related code `{rel}` referenced by `{}`",
                    d.code
                );
            }
            assert!(matches!(
                lookup_diagnostic(d.code),
                ItemLookup::Found { .. }
            ));
        }

        // Retired, malformed, and unknown codes must NOT resolve as active diagnostics.
        for retired in RETIRED_EXCLUSIONS {
            assert!(!codes.contains(retired.code));
            assert_eq!(lookup_diagnostic(retired.code), ItemLookup::NotFound);
        }
        assert_eq!(lookup_diagnostic("E9999"), ItemLookup::NotFound);
        assert_eq!(lookup_diagnostic("not-a-code"), ItemLookup::NotFound);
        assert_eq!(lookup_diagnostic("e0305"), ItemLookup::NotFound);
    }

    #[test]
    fn live_compiler_emissions_and_remediation_examples_match_catalog() {
        // 1. Lexer/parser error: E0001 and E0109.
        let lex_err = trout_syntax::lex("\"unterminated").unwrap_err();
        assert_eq!(lex_err.code, "E0001");
        assert!(matches!(
            lookup_diagnostic(lex_err.code),
            ItemLookup::Found { .. }
        ));

        let parse_err =
            parse_source("fn f(x: i64) -> i64 { match x { -y => 0, _ => 1 } }").unwrap_err();
        assert_eq!(parse_err.code, "E0109");
        assert!(matches!(
            lookup_diagnostic(parse_err.code),
            ItemLookup::Found { .. }
        ));

        // 2. E0305 failing and corrected shared-pool examples.
        let e0305 = find_diagnostic("E0305").unwrap();
        let ex_305 = e0305.example.unwrap();
        let bad_305 = check_workspace(
            &[parse_source(ex_305.failing).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(
            bad_305.diagnostics.iter().any(|d| d.code == "E0305"),
            "expected E0305, got {:?}",
            bad_305.diagnostics
        );
        let good_305 = check_workspace(
            &[parse_source(ex_305.corrected).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(
            good_305.diagnostics.is_empty(),
            "corrected E0305 example should check cleanly, got {:?}",
            good_305.diagnostics
        );

        // 3. E0316 failing and corrected ambient-effect examples.
        let e0316 = find_diagnostic("E0316").unwrap();
        assert!(e0316.variants.len() >= 3);
        let ex_316 = e0316.example.unwrap();
        let bad_316 = check_workspace(
            &[parse_source(ex_316.failing).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(bad_316.diagnostics.iter().any(|d| d.code == "E0316"));
        let good_316 = check_workspace(
            &[parse_source(ex_316.corrected).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(good_316.diagnostics.is_empty());

        // 4. E0182 failing and corrected newline-minus examples.
        let ex_182 = find_diagnostic("E0182").unwrap().example.unwrap();
        let bad_182 = check_workspace(
            &[parse_source(ex_182.failing).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(bad_182.diagnostics.iter().any(|d| d.code == "E0182"));
        let good_182 = check_workspace(
            &[parse_source(ex_182.corrected).unwrap()],
            &[],
            CheckOptions::default(),
        );
        assert!(good_182.diagnostics.is_empty());

        // 5. V0104: real proven AND refuted emissions, plus catalog distinguishes proven vs failed.
        let v0104 = find_diagnostic("V0104").unwrap();
        assert_eq!(v0104.default_severity, "conditional");
        assert!(
            v0104
                .variants
                .iter()
                .any(|v| v.kind == "postcondition_proven"
                    && v.status == Some("proven")
                    && v.severity == "info")
        );
        assert!(
            v0104
                .variants
                .iter()
                .any(|v| v.kind == "postcondition_failed"
                    && v.status == Some("refuted")
                    && v.severity == "error")
        );
        assert!(
            v0104
                .variants
                .iter()
                .any(|v| v.kind == "runtime_trap_in_verified_fn" && v.status == Some("refuted"))
        );

        let ex_v104 = v0104.example.unwrap();
        let bad_v = verify_workspace(
            &[parse_source(ex_v104.failing).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(bad_v[0].obligations.iter().any(|o| o.code == "V0104"
            && o.kind == "postcondition_failed"
            && !o.status.is_proven()));
        let good_v = verify_workspace(
            &[parse_source(ex_v104.corrected).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(good_v[0].overall.is_proven());
        assert!(good_v[0].obligations.iter().any(|o| o.code == "V0104"
            && o.kind == "postcondition_proven"
            && o.status.is_proven()));

        // 6. V0201 failing and corrected examples.
        let ex_v201 = find_diagnostic("V0201").unwrap().example.unwrap();
        let bad_v201 = verify_workspace(
            &[parse_source(ex_v201.failing).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(bad_v201[0].obligations.iter().any(|o| o.code == "V0201"));
        let good_v201 = verify_workspace(
            &[parse_source(ex_v201.corrected).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(good_v201[0].overall.is_proven());

        // 7. Registry error code (E0514).
        let reg_err = RegistryError::new(RegistryErrorKind::Revoked, "revoked release");
        assert_eq!(reg_err.code(), "E0514");
        assert!(matches!(
            lookup_diagnostic(reg_err.code()),
            ItemLookup::Found { .. }
        ));

        // 8. Lock violation (L0101).
        let spec_v1 = parse_source("spec S { pub fn f(x: i64) -> i64 req x >= 0 ens ret >= 0 }\nimpl S { pub fn f(x: i64) -> i64 { x } }\n").unwrap();
        let spec_v2 = parse_source("spec S { pub fn f(x: i64) -> i64 req x >= 10 ens ret >= 0 }\nimpl S { pub fn f(x: i64) -> i64 { x } }\n").unwrap();
        let baseline = compute_spec_lock(&[spec_v1], &[], &VerifierPolicy::default());
        let current = compute_spec_lock(&[spec_v2], &[], &VerifierPolicy::default());
        let violations = verify_against_baseline(&current, &baseline, None);
        assert!(violations.iter().any(|v| v.code == "L0101"));
        assert!(matches!(
            lookup_diagnostic("L0101"),
            ItemLookup::Found { .. }
        ));

        // 9. Runtime inline code E0412 resolves in catalog.
        let e0412 = find_diagnostic("E0412").unwrap();
        assert_eq!(e0412.subsystem, "runtime");

        // 10. E0321 failing and corrected task-group ownership-transfer examples.
        let e0321 = find_diagnostic("E0321").unwrap();
        assert!(e0321.variants.len() >= 3);
        let ex_321 = e0321.example.unwrap();
        let bad_321_ast = parse_source(ex_321.failing).unwrap();
        let bad_321_linked: Vec<_> = trout_check::stdlib::link(vec![(
            "e0321_bad.tr".into(),
            ex_321.failing.into(),
            bad_321_ast,
        )])
        .unwrap()
        .into_iter()
        .map(|(_, _, f)| f)
        .collect();
        let bad_321 = check_workspace(&bad_321_linked, &[], CheckOptions::default());
        assert!(
            bad_321.diagnostics.iter().any(|d| d.code == "E0321"),
            "expected E0321, got {:?}",
            bad_321.diagnostics
        );
        let good_321_ast = parse_source(ex_321.corrected).unwrap();
        let good_321_linked: Vec<_> = trout_check::stdlib::link(vec![(
            "e0321_good.tr".into(),
            ex_321.corrected.into(),
            good_321_ast,
        )])
        .unwrap()
        .into_iter()
        .map(|(_, _, f)| f)
        .collect();
        let good_321 = check_workspace(&good_321_linked, &[], CheckOptions::default());
        assert!(
            good_321.diagnostics.is_empty(),
            "corrected E0321 example should check cleanly, got {:?}",
            good_321.diagnostics
        );
    }
}
