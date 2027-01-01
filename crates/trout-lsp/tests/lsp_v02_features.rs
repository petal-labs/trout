use std::io::Cursor;
use std::path::Path;
use trout_check::paths::file_uri;
use trout_core::JsonVal;
use trout_lsp::json_rpc::{json_int, json_obj_get, json_str, read_lsp_message};
use trout_lsp::run_lsp;

fn frame(json: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{}", json.len(), json)
}

fn escape_json_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn run_session(frames: &[String]) -> Vec<JsonVal> {
    let input = frames.concat();
    let mut reader = Cursor::new(input.as_bytes());
    let mut out = Vec::new();
    run_lsp(&mut reader, &mut out).expect("run_lsp must succeed");

    let mut out_reader = Cursor::new(out);
    let mut msgs = Vec::new();
    while let Some(m) = read_lsp_message(&mut out_reader).expect("valid LSP output frame") {
        msgs.push(m);
    }
    msgs
}

fn response_by_id(msgs: &[JsonVal], id: i128) -> &JsonVal {
    msgs.iter()
        .find(|m| json_obj_get(m, "id").and_then(json_int) == Some(id))
        .unwrap_or_else(|| panic!("missing response for id {id}: {msgs:?}"))
}

#[test]
fn lsp_semantic_tokens_and_inlay_hints_cover_types_regions_frames_and_proof_badges() {
    let src = "\
// Verified pool + async showcase
pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    let limit = hi
    if x < lo { lo } else if x > limit { limit } else { x }
}

pub fn broken(x: i64) -> i64
  req x > 5 && x < 3
  ens ret == 0
{
    0
}

pub fn make_buf(mut p: @stack, n: usize) -> Slice[i64] @p ! Alloc(p) {
    pool scratch = StackPool::fixed(1024)
    let mut out = p.alloc_slice[i64](n, 0)
    out.freeze()
}

pub fn fetch_async(x: u64) -> u64 ! Async {
    let saved: u64 = x + 1
    let r: u64 = ping(x).await
    r + saved
}
";
    let uri = &file_uri(Path::new("/showcase.tr"));
    let esc = escape_json_str(src);
    let msgs = run_session(&[
        frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"trout","version":1,"text":"{esc}"}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/semanticTokens/full","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/inlayHint","params":{{"textDocument":{{"uri":"{uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":40,"character":0}}}}}}}}"#
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"trout/proofStatus","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        frame(r#"{"jsonrpc":"2.0","id":5,"method":"shutdown","params":null}"#),
        frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    ]);

    // 1. Capabilities advertised
    let init_res = json_obj_get(response_by_id(&msgs, 1), "result").unwrap();
    let caps = json_obj_get(init_res, "capabilities").unwrap();
    assert!(json_obj_get(caps, "semanticTokensProvider").is_some());
    assert_eq!(
        json_obj_get(caps, "inlayHintProvider"),
        Some(&JsonVal::Bool(true))
    );
    assert_eq!(
        json_obj_get(caps, "referencesProvider"),
        Some(&JsonVal::Bool(true))
    );
    assert!(json_obj_get(caps, "renameProvider").is_some());
    assert!(json_obj_get(caps, "codeActionProvider").is_some());

    // 2. Semantic tokens: delta-encoded 5-tuples covering comment, contract macro, decorator, function
    let tok_res = json_obj_get(response_by_id(&msgs, 2), "result").unwrap();
    let JsonVal::Array(data) = json_obj_get(tok_res, "data").unwrap() else {
        panic!("expected data array");
    };
    assert!(!data.is_empty());
    assert_eq!(data.len() % 5, 0);
    let mut token_types = Vec::new();
    for i in (0..data.len()).step_by(5) {
        let dl = json_int(&data[i]).unwrap();
        let ds = json_int(&data[i + 1]).unwrap();
        let len = json_int(&data[i + 2]).unwrap();
        let tt = json_int(&data[i + 3]).unwrap();
        assert!(dl >= 0 && ds >= 0 && len > 0);
        token_types.push(tt);
    }
    assert!(token_types.contains(&13), "comment semantic token expected");
    assert!(
        token_types.contains(&16),
        "contract keyword (macro) semantic token expected"
    );
    assert!(
        token_types.contains(&15),
        "@stack/@p decorator semantic token expected"
    );
    assert!(token_types.contains(&6), "function semantic token expected");

    // 3. Inlay hints: inferred types, @p region, @stack pool, FutureFrame size, proven & refuted badges
    let hints_res = json_obj_get(response_by_id(&msgs, 3), "result").unwrap();
    let JsonVal::Array(hints) = hints_res else {
        panic!("expected inlayHint array");
    };
    let labels: Vec<&str> = hints
        .iter()
        .filter_map(|h| json_obj_get(h, "label").and_then(json_str))
        .collect();
    assert!(
        labels.contains(&": i64"),
        "expected inferred `: i64` hint for `let limit = hi`, got {labels:?}"
    );
    assert!(
        labels.contains(&": @stack"),
        "expected `: @stack` hint on `pool scratch`, got {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("Slice[i64] @p")),
        "expected `@p` region inlay hint for `p.alloc_slice`, got {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with("[FutureFrame:")),
        "expected FutureFrame inlay hint on `! Async` function, got {labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.starts_with("[✓ proven (")),
        "expected proven (N) badge inlay hint, got {labels:?}"
    );
    assert!(
        labels.contains(&"[○ no obligations]"),
        "expected no-obligations badge inlay hint for contractless function, got {labels:?}"
    );
    assert!(
        labels.contains(&"[✗ refuted]"),
        "expected refuted badge inlay hint, got {labels:?}"
    );

    // 4. Custom `trout/proofStatus` returns structured entries for VS Code decorations
    let ps_res = json_obj_get(response_by_id(&msgs, 4), "result").unwrap();
    let JsonVal::Array(entries) = json_obj_get(ps_res, "entries").unwrap() else {
        panic!("expected proofStatus entries array");
    };
    assert!(
        entries.iter().any(|e| {
            json_obj_get(e, "symbol").and_then(json_str) == Some("clamp")
                && json_obj_get(e, "status").and_then(json_str) == Some("proven")
                && json_obj_get(e, "badge")
                    .and_then(json_str)
                    .is_some_and(|b| b.starts_with("✓ proven ("))
        }),
        "expected clamp=proven with count badge in trout/proofStatus: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| {
            json_obj_get(e, "symbol").and_then(json_str) == Some("fetch_async")
                && json_obj_get(e, "badge").and_then(json_str) == Some("○ no obligations")
                && json_obj_get(e, "obligationCount").and_then(json_int) == Some(0)
        }),
        "expected fetch_async=no obligations in trout/proofStatus: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| {
            json_obj_get(e, "symbol").and_then(json_str) == Some("broken")
                && json_obj_get(e, "status").and_then(json_str) == Some("refuted")
        }),
        "expected broken=refuted in trout/proofStatus: {entries:?}"
    );
}

#[test]
fn lsp_references_and_cross_file_rename_with_keyword_validation() {
    let lib_src = "\
// helper_add should not be matched in comments or \"helper_add\" strings
pub fn helper_add(a: i64, b: i64) -> i64 {
    let acc = a + b
    acc
}
";
    let main_src = "\
use helper_add
pub fn run_calc(x: i64) -> i64 {
    let acc = helper_add(x, 1)
    helper_add(acc, 2)
}
";
    let lib_uri = &file_uri(Path::new("/ws/lib.tr"));
    let main_uri = &file_uri(Path::new("/ws/main.tr"));
    let msgs = run_session(&[
        frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{lib_uri}","languageId":"trout","version":1,"text":"{}"}}}}}}"#,
            escape_json_str(lib_src)
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{main_uri}","languageId":"trout","version":1,"text":"{}"}}}}}}"#,
            escape_json_str(main_src)
        )),
        // References for `helper_add` including declaration (line 1, col 7 in lib.tr)
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/references","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":8}},"context":{{"includeDeclaration":true}}}}}}"#
        )),
        // References for `helper_add` excluding declaration
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/references","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":8}},"context":{{"includeDeclaration":false}}}}}}"#
        )),
        // prepareRename on `helper_add`
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/prepareRename","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":8}}}}}}"#
        )),
        // prepareRename on keyword `pub` -> must return null
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":5,"method":"textDocument/prepareRename","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":1}}}}}}"#
        )),
        // Cross-file rename `helper_add` -> `sum_pair`
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":6,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":8}},"newName":"sum_pair"}}}}"#
        )),
        // Local rename `acc` in lib.tr -> must ONLY edit lib.tr, NOT main.tr!
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":2,"character":9}},"newName":"total"}}}}"#
        )),
        // Reject rename to reserved keyword `req`
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":8,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{lib_uri}"}},"position":{{"line":1,"character":8}},"newName":"req"}}}}"#
        )),
        frame(r#"{"jsonrpc":"2.0","id":9,"method":"shutdown","params":null}"#),
        frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    ]);

    // References including declaration: 1 in lib.tr + one import and two calls in main.tr = 4 (comment/string ignored!)
    let JsonVal::Array(refs_all) = json_obj_get(response_by_id(&msgs, 2), "result").unwrap() else {
        panic!("expected array");
    };
    assert_eq!(refs_all.len(), 4, "expected 4 references: {refs_all:?}");

    // References excluding declaration: one import and two calls in main.tr
    let JsonVal::Array(refs_no_decl) = json_obj_get(response_by_id(&msgs, 3), "result").unwrap()
    else {
        panic!("expected array");
    };
    assert_eq!(
        refs_no_decl.len(),
        3,
        "expected 3 non-decl references: {refs_no_decl:?}"
    );

    // prepareRename
    let prep = json_obj_get(response_by_id(&msgs, 4), "result").unwrap();
    assert_eq!(
        json_obj_get(prep, "placeholder").and_then(json_str),
        Some("helper_add")
    );
    assert_eq!(
        json_obj_get(response_by_id(&msgs, 5), "result"),
        Some(&JsonVal::Null)
    );

    // Cross-file rename edits both lib.tr (1) and main.tr (3)
    let rename_ws = json_obj_get(response_by_id(&msgs, 6), "result").unwrap();
    let changes = json_obj_get(rename_ws, "changes").unwrap();
    let JsonVal::Array(lib_edits) = json_obj_get(changes, lib_uri).unwrap() else {
        panic!("expected lib edits");
    };
    let JsonVal::Array(main_edits) = json_obj_get(changes, main_uri).unwrap() else {
        panic!("expected main edits");
    };
    assert_eq!(lib_edits.len(), 1);
    assert_eq!(main_edits.len(), 3);

    // Local rename `acc` -> `total` affects ONLY lib.tr (2 edits), NOT main.tr
    let local_ws = json_obj_get(response_by_id(&msgs, 7), "result").unwrap();
    let local_changes = json_obj_get(local_ws, "changes").unwrap();
    assert!(json_obj_get(local_changes, lib_uri).is_some());
    assert!(json_obj_get(local_changes, main_uri).is_none());
    let JsonVal::Array(local_edits) = json_obj_get(local_changes, lib_uri).unwrap() else {
        panic!("expected local edits");
    };
    assert_eq!(local_edits.len(), 2);

    // Reserved keyword rename fails with JSON-RPC error -32602
    let err = json_obj_get(response_by_id(&msgs, 8), "error").unwrap();
    assert_eq!(json_obj_get(err, "code").and_then(json_int), Some(-32602));
}

#[test]
fn lsp_code_actions_offer_quickfixes_for_missing_effects_mut_pool_and_formatting() {
    let bad_src = "\
fn bad_pool(p: @stack) -> Slice[i64] @p {
    let mut out = p.alloc_slice[i64](4, 0)
    out.freeze()
}

fn bad_async(x: i64) -> i64 ! IO {
    println(x)
    ping(x).await
}

fn bad_mem() -> Result[SlotPool[i64], PoolFull] {
    SlotPool::try_reserve(8)
}
";
    let uri = &file_uri(Path::new("/quickfix.tr"));
    let msgs = run_session(&[
        frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"trout","version":1,"text":"{}"}}}}}}"#,
            escape_json_str(bad_src)
        )),
        frame(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/codeAction","params":{{"textDocument":{{"uri":"{uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":15,"character":0}}}},"context":{{"diagnostics":[]}}}}}}"#
        )),
        frame(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    ]);

    let JsonVal::Array(actions) = json_obj_get(response_by_id(&msgs, 2), "result").unwrap() else {
        panic!("expected codeAction array");
    };
    let titles: Vec<&str> = actions
        .iter()
        .filter_map(|a| json_obj_get(a, "title").and_then(json_str))
        .collect();

    assert!(
        titles.iter().any(|t| t.contains("! Alloc(p)")),
        "expected `! Alloc(p)` quick-fix, got {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("mut") && t.contains('p')),
        "expected `mut p` pool quick-fix, got {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("! Async")),
        "expected `! Async` quick-fix, got {titles:?}"
    );
    assert!(
        titles.iter().any(|t| t.contains("! Mem")),
        "expected `! Mem` quick-fix, got {titles:?}"
    );

    // Verify `bad_async` already has `! IO`, so the edit inserts `, Async` (not `! Async`)!
    let async_action = actions
        .iter()
        .find(|a| {
            json_obj_get(a, "title")
                .and_then(json_str)
                .is_some_and(|t| t.contains("! Async"))
        })
        .unwrap();
    let edit_text = json_obj_get(async_action, "edit")
        .and_then(|e| json_obj_get(e, "changes"))
        .and_then(|c| json_obj_get(c, uri))
        .and_then(|arr| match arr {
            JsonVal::Array(v) => v.first(),
            _ => None,
        })
        .and_then(|e| json_obj_get(e, "newText"))
        .and_then(json_str);
    assert_eq!(edit_text, Some(", Async"));
}

#[test]
fn close_discards_unsaved_symbols_and_rename_moves_the_overlay() {
    let msgs = run_session(&[
        frame(
            r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"untitled:a","text":"fn marker() {}"}}}"#,
        ),
        frame(
            r#"{"jsonrpc":"2.0","method":"workspace/didRenameFiles","params":{"files":[{"oldUri":"untitled:a","newUri":"untitled:b"}]}}"#,
        ),
        frame(
            r#"{"jsonrpc":"2.0","id":1,"method":"workspace/symbol","params":{"query":"marker"}}"#,
        ),
        frame(
            r#"{"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":"untitled:b"}}}"#,
        ),
        frame(
            r#"{"jsonrpc":"2.0","id":2,"method":"workspace/symbol","params":{"query":"marker"}}"#,
        ),
        frame(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown"}"#),
        frame(
            r#"{"jsonrpc":"2.0","id":4,"method":"workspace/symbol","params":{"query":"marker"}}"#,
        ),
        frame(r#"{"jsonrpc":"2.0","method":"exit"}"#),
    ]);
    let Some(JsonVal::Array(symbols)) = json_obj_get(response_by_id(&msgs, 1), "result") else {
        panic!("missing symbols")
    };
    assert_eq!(symbols.len(), 1);
    let loc = json_obj_get(&symbols[0], "location").unwrap();
    assert_eq!(
        json_obj_get(loc, "uri").and_then(json_str),
        Some("untitled:b")
    );
    assert_eq!(
        json_obj_get(response_by_id(&msgs, 2), "result"),
        Some(&JsonVal::Array(vec![]))
    );
    assert!(json_obj_get(response_by_id(&msgs, 4), "error").is_some());
}

#[test]
fn diagnostics_use_the_source_and_range_of_the_defining_document() {
    let msgs = run_session(&[
        frame(
            r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"untitled:a","text":"fn broken() -> i64 ens ret == 1 { 0 }"}}}"#,
        ),
        frame(
            r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"untitled:b","text":"fn clean() {}"}}}"#,
        ),
    ]);
    let diagnostics = |i: usize| {
        let params = json_obj_get(&msgs[i], "params").unwrap();
        let Some(JsonVal::Array(d)) = json_obj_get(params, "diagnostics") else {
            panic!("missing diagnostics")
        };
        (json_obj_get(params, "uri").and_then(json_str).unwrap(), d)
    };
    assert_eq!(diagnostics(0).1.len(), 1);
    assert_eq!(diagnostics(1).0, "untitled:b");
    assert!(diagnostics(1).1.is_empty());
    assert_eq!(diagnostics(2), diagnostics(0));
}

#[test]
fn grouped_import_diagnostic_clears_after_fixing_the_member() {
    let uri = file_uri(Path::new("/groups/main.tr"));
    let malformed = "use std::bytes::codec::{signed16, bad as }";
    let missing = "use std::bytes::codec::{signed16, bad as second}";
    let fixed = missing.replace("bad", "signed16");
    let change = |src: &str| {
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didChange","params":{{"textDocument":{{"uri":"{uri}"}},"contentChanges":[{{"text":"{src}"}}]}}}}"#
        ))
    };
    let msgs = run_session(&[
        frame(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","text":"{malformed}"}}}}}}"#
        )),
        change(missing),
        change(&fixed),
    ]);
    let diagnostics: Vec<_> = msgs
        .iter()
        .filter_map(|m| {
            let params = json_obj_get(m, "params")?;
            let JsonVal::Array(d) = json_obj_get(params, "diagnostics")? else {
                return None;
            };
            Some(d)
        })
        .collect();
    assert_eq!(diagnostics.len(), 3);
    for (i, src, token) in [(0, malformed, "}"), (1, missing, "bad as second")] {
        let range = json_obj_get(&diagnostics[i][0], "range").unwrap();
        let start = src.find(token).unwrap();
        for (which, offset) in [("start", start), ("end", start + token.len())] {
            assert_eq!(
                json_obj_get(json_obj_get(range, which).unwrap(), "character").and_then(json_int),
                Some(offset as i128),
                "{diagnostics:?}"
            );
        }
    }
    assert!(diagnostics[2].is_empty(), "{diagnostics:?}");
}
