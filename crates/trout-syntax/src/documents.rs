//! Reuse original syntax trees during a synchronous editor session. Linkers always
//! receive their own tree; resolution and trust metadata never enter the cache.
use crate::{ParseError, SourceFile, parse_source};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Default)]
struct Documents {
    files: HashMap<PathBuf, (String, Result<SourceFile, ParseError>)>,
    parses: usize,
}

thread_local! { static EDITOR: RefCell<Option<Documents>> = const { RefCell::new(None) }; }

pub fn with_editor_documents<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Documents>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EDITOR.replace(self.0.take());
        }
    }
    let _restore = Restore(EDITOR.replace(Some(Documents::default())));
    run()
}

pub fn parse_count() -> usize {
    EDITOR.with_borrow(|editor| editor.as_ref().map_or(0, |d| d.parses))
}

pub fn parse_document(path: &Path, text: &str) -> Result<SourceFile, ParseError> {
    EDITOR.with_borrow_mut(|editor| {
        let Some(docs) = editor else {
            return parse_source(text);
        };
        if let Some((old, ast)) = docs.files.get(path)
            && old == text
        {
            return ast.clone();
        }
        let ast = parse_source(text);
        docs.parses += 1;
        docs.files
            .insert(path.to_owned(), (text.to_owned(), ast.clone()));
        ast
    })
}
