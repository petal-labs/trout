//! Built-in offline compiler self-description (`trout describe [topic [item]] [--json]`).
//!
//! # Versioned JSON contract (`schema_version = 1`)
//!
//! In `--json` mode, `trout describe` always writes exactly one deterministic JSON object
//! to `stdout` (using [`trout_core::JsonVal`] with `BTreeMap` key ordering) and nothing to
//! `stderr`, with no mixed prose.
//!
//! Success envelope (exit status `0`):
//! ```json
//! {
//!   "schema_version": 1,
//!   "toolchain": "trout 0.2.0+<commit>",
//!   "kind": "index",
//!   "topic": null,
//!   "selector": null,
//!   "results": {
//!     "topics": []
//!   }
//! }
//! ```
//!
//! Error envelope (exit status `1`):
//! ```json
//! {
//!   "schema_version": 1,
//!   "toolchain": "trout 0.2.0+<commit>",
//!   "error": {
//!     "code": "unknown_topic",
//!     "message": "unknown describe topic `foo`",
//!     "topic": "foo",
//!     "selector": null,
//!     "available_topics": [],
//!     "candidates": []
//!   }
//! }
//! ```
//!
//! # Compatibility policy
//! - Additive fields may be added to `results` or `error` within `schema_version = 1`.
//! - Removing, renaming, or changing the type of any v1 field requires incrementing
//!   [`SCHEMA_VERSION`].
//!
//! # Isolation invariant
//! This module is strictly static/lazy and never reads manifests, `std/` sources,
//! environment tool paths, caches, linkers, proof engines, or network clients.

use std::collections::BTreeMap;
use std::process::ExitCode;
use trout_core::JsonVal;

use crate::publish_cmd;

/// Current JSON schema version emitted by `trout describe --json`.
pub(crate) const SCHEMA_VERSION: i128 = 1;

const USAGE: &str = "usage: trout describe [topic [item]] [--json]";

/// Metadata describing one registered `trout describe` topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopicSummary {
    pub(crate) id: &'static str,
    pub(crate) title: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) aliases: &'static [&'static str],
}

/// Rendered payload returned lazily by a registered topic handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopicContent {
    pub(crate) results_json: JsonVal,
    pub(crate) text_body: String,
}

/// Result of resolving an item selector within a registered topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ItemLookup {
    Found {
        canonical_id: String,
        content: TopicContent,
    },
    NotFound,
    Ambiguous {
        candidates: Vec<&'static str>,
    },
}

/// Registered handler for a `trout describe <topic>` entry.
///
/// Handlers are invoked lazily only when their topic is requested.
pub(crate) struct TopicHandler {
    pub(crate) meta: TopicSummary,
    pub(crate) list: fn() -> TopicContent,
    pub(crate) lookup: fn(&str) -> ItemLookup,
}

/// Outcome of resolving a query against canonical IDs and explicit aliases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AliasMatch<'a> {
    Exact(&'a str),
    Alias(&'a str),
    Ambiguous(Vec<&'a str>),
    NotFound,
}

/// Resolve `query` deterministically against canonical IDs and explicit aliases.
///
/// Rules:
/// 1. An exact match on a canonical ID always wins.
/// 2. Otherwise collect every canonical ID whose alias list contains `query`,
///    deduplicated and sorted lexicographically.
///    - 1 match -> `Alias(id)`
///    - >1 matches -> `Ambiguous(sorted_ids)`
///    - 0 matches -> `NotFound`
pub(crate) fn resolve_with_aliases<'a, T>(
    query: &str,
    entries: &'a [T],
    canonical_id: impl Fn(&'a T) -> &'a str,
    aliases: impl Fn(&'a T) -> &'a [&'a str],
) -> AliasMatch<'a> {
    for entry in entries {
        let id = canonical_id(entry);
        if id == query {
            return AliasMatch::Exact(id);
        }
    }

    let mut matched: Vec<&'a str> = Vec::new();
    for entry in entries {
        if aliases(entry).contains(&query) {
            matched.push(canonical_id(entry));
        }
    }
    matched.sort_unstable();
    matched.dedup();

    match matched.len() {
        0 => AliasMatch::NotFound,
        1 => AliasMatch::Alias(matched[0]),
        _ => AliasMatch::Ambiguous(matched),
    }
}

/// Machine-readable error codes emitted by `trout describe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DescribeErrorCode {
    UnknownFlag,
    UnexpectedArgument,
    UnknownTopic,
    UnknownItem,
    AmbiguousAlias,
}

impl DescribeErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnknownFlag => "unknown_flag",
            Self::UnexpectedArgument => "unexpected_argument",
            Self::UnknownTopic => "unknown_topic",
            Self::UnknownItem => "unknown_item",
            Self::AmbiguousAlias => "ambiguous_alias",
        }
    }
}

/// Typed descriptor for a `trout describe` error, shared by text and JSON renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DescribeError {
    code: DescribeErrorCode,
    message: String,
    topic: Option<String>,
    selector: Option<String>,
    available_topics: Vec<&'static str>,
    candidates: Vec<&'static str>,
}

/// Typed descriptor for a successful `trout describe` response.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DescribeResponse {
    Index {
        help: bool,
        topics: Vec<TopicSummary>,
    },
    Topic {
        topic: &'static str,
        content: TopicContent,
    },
    Item {
        topic: &'static str,
        selector: String,
        content: TopicContent,
    },
}

/// Captured command output for deterministic testing and clean CLI dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// Registered topics exposed by `trout describe`.
///
/// Only implemented topics are listed here; subsequent epic issues (#272–#276) register
/// their handlers directly in this table.
const REGISTERED_TOPICS: &[TopicHandler] = &[
    crate::describe_builtins::TOPIC_HANDLER,
    crate::describe_diagnostics::TOPIC_HANDLER,
    crate::describe_features::TOPIC_HANDLER,
    crate::describe_syntax::TOPIC_HANDLER,
    crate::describe_types::TOPIC_HANDLER,
];

/// Sorted canonical IDs of every currently registered `trout describe` topic.
pub(crate) fn registered_topic_ids() -> Vec<&'static str> {
    sorted_topic_ids(REGISTERED_TOPICS)
}

fn sorted_topic_summaries(topics: &[TopicHandler]) -> Vec<TopicSummary> {
    let mut list: Vec<TopicSummary> = topics.iter().map(|h| h.meta).collect();
    list.sort_by_key(|t| t.id);
    list
}

fn sorted_topic_ids(topics: &[TopicHandler]) -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = topics.iter().map(|h| h.meta.id).collect();
    ids.sort_unstable();
    ids
}

fn opt_str_json(value: Option<&str>) -> JsonVal {
    match value {
        Some(s) => JsonVal::Str(s.to_string()),
        None => JsonVal::Null,
    }
}

fn str_slice_json(values: &[&str]) -> JsonVal {
    JsonVal::Array(
        values
            .iter()
            .map(|s| JsonVal::Str((*s).to_string()))
            .collect(),
    )
}

fn topic_summary_to_json(summary: &TopicSummary) -> JsonVal {
    let mut sorted_aliases: Vec<&str> = summary.aliases.to_vec();
    sorted_aliases.sort_unstable();
    sorted_aliases.dedup();

    let mut obj = BTreeMap::new();
    obj.insert("id".into(), JsonVal::Str(summary.id.into()));
    obj.insert("title".into(), JsonVal::Str(summary.title.into()));
    obj.insert("summary".into(), JsonVal::Str(summary.summary.into()));
    obj.insert("aliases".into(), str_slice_json(&sorted_aliases));
    JsonVal::Object(obj)
}

fn render_response_json(response: &DescribeResponse, toolchain: &str) -> String {
    let (kind, topic, selector, results) = match response {
        DescribeResponse::Index { topics, .. } => {
            let mut results_obj = BTreeMap::new();
            results_obj.insert(
                "topics".into(),
                JsonVal::Array(topics.iter().map(topic_summary_to_json).collect()),
            );
            ("index", None, None, JsonVal::Object(results_obj))
        }
        DescribeResponse::Topic { topic, content } => {
            ("topic", Some(*topic), None, content.results_json.clone())
        }
        DescribeResponse::Item {
            topic,
            selector,
            content,
        } => (
            "item",
            Some(*topic),
            Some(selector.as_str()),
            content.results_json.clone(),
        ),
    };

    let mut root = BTreeMap::new();
    root.insert("schema_version".into(), JsonVal::Int(SCHEMA_VERSION));
    root.insert("toolchain".into(), JsonVal::Str(toolchain.into()));
    root.insert("kind".into(), JsonVal::Str(kind.into()));
    root.insert("topic".into(), opt_str_json(topic));
    root.insert("selector".into(), opt_str_json(selector));
    root.insert("results".into(), results);

    let mut out = JsonVal::Object(root).to_pretty_string();
    out.push('\n');
    out
}

fn render_response_text(response: &DescribeResponse, toolchain: &str) -> String {
    match response {
        DescribeResponse::Index { help, topics } => {
            let mut out = String::new();
            out.push_str(toolchain);
            out.push_str(" — Built-in Offline Compiler Reference\n\n");
            if *help {
                out.push_str("USAGE:\n  trout describe [topic [item]] [--json]\n\n");
            }
            out.push_str("TOPICS:\n");
            if topics.is_empty() {
                out.push_str("  (no topics registered yet)\n");
            } else {
                for t in topics {
                    out.push_str(&format!("  {:<14} {}\n", t.id, t.summary));
                }
            }
            out.push_str(
                "\nRun `trout describe <topic>` or `trout describe <topic> <item>` (add `--json` for structured output).\n",
            );
            out
        }
        DescribeResponse::Topic { content, .. } | DescribeResponse::Item { content, .. } => {
            let mut out = content.text_body.clone();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out
        }
    }
}

fn render_error_json(err: &DescribeError, toolchain: &str) -> String {
    let mut err_obj = BTreeMap::new();
    err_obj.insert("code".into(), JsonVal::Str(err.code.as_str().into()));
    err_obj.insert("message".into(), JsonVal::Str(err.message.clone()));
    err_obj.insert("topic".into(), opt_str_json(err.topic.as_deref()));
    err_obj.insert("selector".into(), opt_str_json(err.selector.as_deref()));
    err_obj.insert(
        "available_topics".into(),
        str_slice_json(&err.available_topics),
    );
    err_obj.insert("candidates".into(), str_slice_json(&err.candidates));

    let mut root = BTreeMap::new();
    root.insert("schema_version".into(), JsonVal::Int(SCHEMA_VERSION));
    root.insert("toolchain".into(), JsonVal::Str(toolchain.into()));
    root.insert("error".into(), JsonVal::Object(err_obj));

    let mut out = JsonVal::Object(root).to_pretty_string();
    out.push('\n');
    out
}

fn render_error_text(err: &DescribeError) -> String {
    let mut out = format!("error: {}\n", err.message);
    if !err.candidates.is_empty() {
        out.push_str(&format!("candidates: {}\n", err.candidates.join(", ")));
    }
    if matches!(err.code, DescribeErrorCode::UnknownTopic) {
        if err.available_topics.is_empty() {
            out.push_str("available topics: (none registered)\n");
        } else {
            out.push_str(&format!(
                "available topics: {}\n",
                err.available_topics.join(", ")
            ));
        }
    }
    if matches!(
        err.code,
        DescribeErrorCode::UnknownFlag | DescribeErrorCode::UnexpectedArgument
    ) {
        out.push_str(USAGE);
        out.push('\n');
    }
    out
}

fn make_error_output(err: &DescribeError, json: bool, toolchain: &str) -> CommandOutput {
    if json {
        CommandOutput {
            ok: false,
            stdout: render_error_json(err, toolchain),
            stderr: String::new(),
        }
    } else {
        CommandOutput {
            ok: false,
            stdout: String::new(),
            stderr: render_error_text(err),
        }
    }
}

fn make_success_output(response: &DescribeResponse, json: bool, toolchain: &str) -> CommandOutput {
    let stdout = if json {
        render_response_json(response, toolchain)
    } else {
        render_response_text(response, toolchain)
    };
    CommandOutput {
        ok: true,
        stdout,
        stderr: String::new(),
    }
}

fn execute_describe(
    args: &[String],
    topics: &'static [TopicHandler],
    toolchain: &str,
) -> CommandOutput {
    let mut json = false;
    let mut help = false;
    let mut end_of_flags = false;
    let mut unknown_flag: Option<&str> = None;
    let mut positionals: Vec<&str> = Vec::new();

    for arg in args {
        if end_of_flags {
            positionals.push(arg.as_str());
            continue;
        }
        match arg.as_str() {
            "--" => end_of_flags = true,
            "--json" => json = true,
            "-h" | "--help" => help = true,
            other if other.starts_with('-') => {
                // Once a topic is present, operator spellings such as `-`, `-%`, `-|`, `-?`, `-=`
                // are positional selectors rather than CLI flags.
                let is_operator_selector = !positionals.is_empty()
                    && (other == "-"
                        || other
                            .as_bytes()
                            .get(1)
                            .is_some_and(|b| *b != b'-' && !b.is_ascii_alphabetic()));
                if is_operator_selector {
                    positionals.push(other);
                } else if unknown_flag.is_none() {
                    unknown_flag = Some(other);
                }
            }
            other => positionals.push(other),
        }
    }

    let available_topics = sorted_topic_ids(topics);

    if let Some(flag) = unknown_flag {
        let err = DescribeError {
            code: DescribeErrorCode::UnknownFlag,
            message: format!("unknown flag `{flag}` for `trout describe`"),
            topic: None,
            selector: Some(flag.to_string()),
            available_topics,
            candidates: Vec::new(),
        };
        return make_error_output(&err, json, toolchain);
    }

    if help || positionals.is_empty() {
        let resp = DescribeResponse::Index {
            help,
            topics: sorted_topic_summaries(topics),
        };
        return make_success_output(&resp, json, toolchain);
    }

    if positionals.len() > 2 {
        let extra = positionals[2];
        let err = DescribeError {
            code: DescribeErrorCode::UnexpectedArgument,
            message: format!("unexpected argument `{extra}` for `trout describe`"),
            topic: Some(positionals[0].to_string()),
            selector: Some(extra.to_string()),
            available_topics,
            candidates: Vec::new(),
        };
        return make_error_output(&err, json, toolchain);
    }

    let topic_query = positionals[0];
    let resolved_id =
        match resolve_with_aliases(topic_query, topics, |h| h.meta.id, |h| h.meta.aliases) {
            AliasMatch::Exact(id) | AliasMatch::Alias(id) => id,
            AliasMatch::Ambiguous(candidates) => {
                let err = DescribeError {
                    code: DescribeErrorCode::AmbiguousAlias,
                    message: format!(
                        "ambiguous describe topic alias `{topic_query}` (matches: {})",
                        candidates.join(", ")
                    ),
                    topic: Some(topic_query.to_string()),
                    selector: None,
                    available_topics,
                    candidates,
                };
                return make_error_output(&err, json, toolchain);
            }
            AliasMatch::NotFound => {
                let err = DescribeError {
                    code: DescribeErrorCode::UnknownTopic,
                    message: format!("unknown describe topic `{topic_query}`"),
                    topic: Some(topic_query.to_string()),
                    selector: None,
                    available_topics,
                    candidates: Vec::new(),
                };
                return make_error_output(&err, json, toolchain);
            }
        };

    let handler = topics
        .iter()
        .find(|h| h.meta.id == resolved_id)
        .expect("resolved topic ID must exist in handler table");

    if positionals.len() == 1 {
        let content = (handler.list)();
        let resp = DescribeResponse::Topic {
            topic: handler.meta.id,
            content,
        };
        return make_success_output(&resp, json, toolchain);
    }

    let item_query = positionals[1];
    match (handler.lookup)(item_query) {
        ItemLookup::Found {
            canonical_id,
            content,
        } => {
            let resp = DescribeResponse::Item {
                topic: handler.meta.id,
                selector: canonical_id,
                content,
            };
            make_success_output(&resp, json, toolchain)
        }
        ItemLookup::NotFound => {
            let err = DescribeError {
                code: DescribeErrorCode::UnknownItem,
                message: format!(
                    "unknown item `{item_query}` in describe topic `{}`",
                    handler.meta.id
                ),
                topic: Some(handler.meta.id.to_string()),
                selector: Some(item_query.to_string()),
                available_topics,
                candidates: Vec::new(),
            };
            make_error_output(&err, json, toolchain)
        }
        ItemLookup::Ambiguous { mut candidates } => {
            candidates.sort_unstable();
            candidates.dedup();
            let err = DescribeError {
                code: DescribeErrorCode::AmbiguousAlias,
                message: format!(
                    "ambiguous item alias `{item_query}` in describe topic `{}` (matches: {})",
                    handler.meta.id,
                    candidates.join(", ")
                ),
                topic: Some(handler.meta.id.to_string()),
                selector: Some(item_query.to_string()),
                available_topics,
                candidates,
            };
            make_error_output(&err, json, toolchain)
        }
    }
}

pub(crate) fn cmd_describe(args: &[String]) -> ExitCode {
    let toolchain = publish_cmd::toolchain_string();
    let out = execute_describe(args, REGISTERED_TOPICS, &toolchain);
    if !out.stdout.is_empty() {
        print!("{}", out.stdout);
    }
    if !out.stderr.is_empty() {
        eprint!("{}", out.stderr);
    }
    if out.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_lsp::json_rpc::{json_obj_get, json_str, parse_json};

    fn svec(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    fn mock_list_alpha() -> TopicContent {
        let mut results = BTreeMap::new();
        results.insert(
            "items".into(),
            JsonVal::Array(vec![JsonVal::Str("one".into()), JsonVal::Str("two".into())]),
        );
        TopicContent {
            results_json: JsonVal::Object(results),
            text_body: "alpha items: one, two".into(),
        }
    }

    fn mock_lookup_alpha(selector: &str) -> ItemLookup {
        const ITEMS: &[(&str, &[&str])] = &[
            ("one", &["first", "shared"]),
            ("two", &["second", "shared"]),
        ];
        match resolve_with_aliases(selector, ITEMS, |e| e.0, |e| e.1) {
            AliasMatch::Exact(id) | AliasMatch::Alias(id) => {
                let mut results = BTreeMap::new();
                results.insert("id".into(), JsonVal::Str(id.into()));
                ItemLookup::Found {
                    canonical_id: id.to_string(),
                    content: TopicContent {
                        results_json: JsonVal::Object(results),
                        text_body: format!("alpha item {id}"),
                    },
                }
            }
            AliasMatch::Ambiguous(candidates) => ItemLookup::Ambiguous { candidates },
            AliasMatch::NotFound => ItemLookup::NotFound,
        }
    }

    fn mock_list_beta() -> TopicContent {
        TopicContent {
            results_json: JsonVal::Object(BTreeMap::new()),
            text_body: "beta".into(),
        }
    }

    fn mock_lookup_beta(_: &str) -> ItemLookup {
        ItemLookup::NotFound
    }

    const MOCK_TOPICS: &[TopicHandler] = &[
        TopicHandler {
            meta: TopicSummary {
                id: "beta",
                title: "Beta Topic",
                summary: "Second topic (unsorted input order).",
                aliases: &["b", "common"],
            },
            list: mock_list_beta,
            lookup: mock_lookup_beta,
        },
        TopicHandler {
            meta: TopicSummary {
                id: "alpha",
                title: "Alpha Topic",
                summary: "First topic.",
                aliases: &["a", "common"],
            },
            list: mock_list_alpha,
            lookup: mock_lookup_alpha,
        },
    ];

    #[test]
    fn empty_index_and_help_follow_v1_contract() {
        let tc = "trout 0.2.0+test";
        let idx = execute_describe(&svec(&["--json"]), REGISTERED_TOPICS, tc);
        assert!(idx.ok);
        assert!(idx.stderr.is_empty());
        let parsed = parse_json(&idx.stdout).expect("valid JSON");
        assert_eq!(
            json_obj_get(&parsed, "schema_version"),
            Some(&JsonVal::Int(1))
        );
        assert_eq!(
            json_obj_get(&parsed, "toolchain").and_then(json_str),
            Some(tc)
        );
        assert_eq!(
            json_obj_get(&parsed, "kind").and_then(json_str),
            Some("index")
        );
        assert_eq!(json_obj_get(&parsed, "topic"), Some(&JsonVal::Null));
        assert_eq!(json_obj_get(&parsed, "selector"), Some(&JsonVal::Null));

        // Both flag orders for `--help` + `--json` produce identical valid JSON.
        let h1 = execute_describe(&svec(&["--help", "--json"]), REGISTERED_TOPICS, tc);
        let h2 = execute_describe(&svec(&["--json", "-h"]), REGISTERED_TOPICS, tc);
        assert!(h1.ok);
        assert_eq!(h1.stdout, h2.stdout);
        assert_eq!(h1.stdout, idx.stdout);
    }

    #[test]
    fn index_sorts_topics_and_resolves_exact_alias_and_ambiguous_lookups() {
        let tc = "trout 0.2.0+test";

        // Index sorts `alpha` before `beta` even though MOCK_TOPICS declares `beta` first.
        let idx = execute_describe(&svec(&["--json"]), MOCK_TOPICS, tc);
        assert!(idx.ok);
        let parsed = parse_json(&idx.stdout).unwrap();
        let results = json_obj_get(&parsed, "results").unwrap();
        let JsonVal::Array(topics) = json_obj_get(results, "topics").unwrap() else {
            panic!("expected topics array");
        };
        let ids: Vec<&str> = topics
            .iter()
            .filter_map(|t| json_obj_get(t, "id").and_then(json_str))
            .collect();
        assert_eq!(ids, vec!["alpha", "beta"]);

        // Exact topic and alias topic both resolve to canonical `alpha`.
        let exact = execute_describe(&svec(&["alpha", "--json"]), MOCK_TOPICS, tc);
        let alias = execute_describe(&svec(&["--json", "a"]), MOCK_TOPICS, tc);
        assert!(exact.ok);
        assert_eq!(exact.stdout, alias.stdout);
        let parsed_topic = parse_json(&exact.stdout).unwrap();
        assert_eq!(
            json_obj_get(&parsed_topic, "topic").and_then(json_str),
            Some("alpha")
        );

        // Item alias resolves to canonical selector.
        let item = execute_describe(&svec(&["a", "first", "--json"]), MOCK_TOPICS, tc);
        assert!(item.ok);
        let parsed_item = parse_json(&item.stdout).unwrap();
        assert_eq!(
            json_obj_get(&parsed_item, "kind").and_then(json_str),
            Some("item")
        );
        assert_eq!(
            json_obj_get(&parsed_item, "selector").and_then(json_str),
            Some("one")
        );

        // Ambiguous topic alias fails deterministically with sorted candidates.
        let amb_topic = execute_describe(&svec(&["common", "--json"]), MOCK_TOPICS, tc);
        assert!(!amb_topic.ok);
        assert!(amb_topic.stderr.is_empty());
        let parsed_amb = parse_json(&amb_topic.stdout).unwrap();
        let err = json_obj_get(&parsed_amb, "error").unwrap();
        assert_eq!(
            json_obj_get(err, "code").and_then(json_str),
            Some("ambiguous_alias")
        );
        assert_eq!(
            json_obj_get(err, "candidates"),
            Some(&JsonVal::Array(vec![
                JsonVal::Str("alpha".into()),
                JsonVal::Str("beta".into()),
            ]))
        );

        // Ambiguous item alias fails deterministically with sorted candidates.
        let amb_item = execute_describe(&svec(&["alpha", "shared", "--json"]), MOCK_TOPICS, tc);
        assert!(!amb_item.ok);
        let parsed_amb_item = parse_json(&amb_item.stdout).unwrap();
        let err_item = json_obj_get(&parsed_amb_item, "error").unwrap();
        assert_eq!(
            json_obj_get(err_item, "code").and_then(json_str),
            Some("ambiguous_alias")
        );
        assert_eq!(
            json_obj_get(err_item, "candidates"),
            Some(&JsonVal::Array(vec![
                JsonVal::Str("one".into()),
                JsonVal::Str("two".into()),
            ]))
        );

        // Unknown item fails with `unknown_item`.
        let unk_item = execute_describe(&svec(&["alpha", "missing", "--json"]), MOCK_TOPICS, tc);
        assert!(!unk_item.ok);
        let parsed_unk = parse_json(&unk_item.stdout).unwrap();
        let err_unk = json_obj_get(&parsed_unk, "error").unwrap();
        assert_eq!(
            json_obj_get(err_unk, "code").and_then(json_str),
            Some("unknown_item")
        );
    }

    #[test]
    fn errors_escape_json_and_honor_flag_order() {
        let tc = "trout 0.2.0+test";
        let weird = "bad\"name\\\n\t";
        let out = execute_describe(&svec(&[weird, "--json"]), REGISTERED_TOPICS, tc);
        assert!(!out.ok);
        assert!(out.stderr.is_empty());
        let parsed = parse_json(&out.stdout).expect("escaped JSON must parse");
        let err = json_obj_get(&parsed, "error").unwrap();
        assert_eq!(
            json_obj_get(err, "code").and_then(json_str),
            Some("unknown_topic")
        );
        assert_eq!(json_obj_get(err, "topic").and_then(json_str), Some(weird));

        // Unknown flag works regardless of whether `--json` comes before or after.
        let f1 = execute_describe(&svec(&["--bogus", "--json"]), REGISTERED_TOPICS, tc);
        let f2 = execute_describe(&svec(&["--json", "--bogus"]), REGISTERED_TOPICS, tc);
        assert!(!f1.ok);
        assert_eq!(f1.stdout, f2.stdout);
        let parsed_flag = parse_json(&f1.stdout).unwrap();
        let err_flag = json_obj_get(&parsed_flag, "error").unwrap();
        assert_eq!(
            json_obj_get(err_flag, "code").and_then(json_str),
            Some("unknown_flag")
        );

        // Extra argument fails deterministically.
        let extra = execute_describe(&svec(&["a", "b", "c", "--json"]), REGISTERED_TOPICS, tc);
        assert!(!extra.ok);
        let parsed_extra = parse_json(&extra.stdout).unwrap();
        let err_extra = json_obj_get(&parsed_extra, "error").unwrap();
        assert_eq!(
            json_obj_get(err_extra, "code").and_then(json_str),
            Some("unexpected_argument")
        );
        assert_eq!(
            json_obj_get(err_extra, "selector").and_then(json_str),
            Some("c")
        );
    }
}
