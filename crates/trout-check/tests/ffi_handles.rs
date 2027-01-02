//! `@linear` opaque foreign handles: one owner, explicit release, no double-release,
//! no use-after-release, no leaks — all at `trout check` time.

use trout_check::{CheckOptions, check_workspace};
use trout_syntax::parse_source;

const PRELUDE: &str = r#"
trusted extern "C" {
    fn db_open(id: i64) -> i64 ! FFI
    fn db_query(h: i64) -> i64 ! FFI
    fn db_close(h: i64) ! FFI
}

@linear
pub struct Db { raw: i64 }

@unverified pub fn open(id: i64) -> Db ! FFI { Db { raw: db_open(id) } }
@unverified pub fn query(db: Db) -> i64 ! FFI { db_query(db.raw) }
@unverified pub fn close(move db: Db) ! FFI { db_close(db.raw) }
"#;

fn diagnostics(body: &str) -> Vec<String> {
    let src = format!("{PRELUDE}\n{body}");
    check_workspace(&[parse_source(&src).unwrap()], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .filter(|d| d.code != "L0102")
        .map(|d| format!("{} {}", d.code, d.message))
        .collect()
}

#[test]
fn a_handle_released_once_passes() {
    let d = diagnostics(
        "@unverified pub fn good() -> i64 ! FFI {\n    let db = open(1)\n    let n = query(db)\n    close(move db)\n    n\n}\n",
    );
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn double_release_is_refused() {
    let d = diagnostics(
        "@unverified pub fn twice() ! FFI {\n    let db = open(1)\n    close(move db)\n    close(move db)\n}\n",
    );
    assert!(!d.is_empty());
}

#[test]
fn use_after_release_is_refused() {
    let d = diagnostics(
        "@unverified pub fn after() -> i64 ! FFI {\n    let db = open(1)\n    close(move db)\n    query(db)\n}\n",
    );
    assert!(!d.is_empty());
}

#[test]
fn a_leaked_handle_is_refused() {
    let d = diagnostics(
        "@unverified pub fn leak() ! FFI {\n    let db = open(1)\n    let n = query(db)\n}\n",
    );
    assert!(!d.is_empty());
}
