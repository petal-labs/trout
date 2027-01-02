use super::*;
use crate::format_file;
#[path = "../../../ci/generative/cases.rs"]
mod cases;
#[path = "../../../ci/generative/program.rs"]
mod grammar;

// Coordinates change with formatting. Clear token spans before parsing both
// sides so derived AST equality compares every syntactic field and comment.
fn structural_parse(source: &str) -> SourceFile {
    let mut tokens = crate::lexer::lex(source).unwrap();
    for token in &mut tokens {
        token.span = Span::default();
    }
    Parser::new(tokens.into_iter()).parse_file().unwrap()
}

fn round_trip(source: &str, ast: &SourceFile) {
    let formatted = format_file(ast);
    assert_eq!(
        structural_parse(source),
        structural_parse(&formatted),
        "{source}"
    );
    assert_eq!(format_file(&parse_source(&formatted).unwrap()), formatted);
}

fn fuzz_case(rng: &mut trout_runtime::SimRng) {
    let source = match rng.range_u64(0, 4) {
        0 => include_str!("../../../examples/prefix_sums/prefix.spec.tr").to_string(),
        1 => include_str!("../../../examples/runnable/generics_math.tr").to_string(),
        _ => grammar::program(rng),
    };
    round_trip(&source, &parse_source(&source).unwrap());
    let mut input = source.into_bytes();
    // Include damaged programs and arbitrary byte strings, decoded as UTF-8.
    if rng.next_u64().is_multiple_of(2) {
        input = (0..rng.range_u64(0, 128))
            .map(|_| rng.next_u64() as u8)
            .collect();
    } else {
        for _ in 0..rng.range_u64(1, 9) {
            let i = rng.range_u64(0, input.len() as u64) as usize;
            input[i] = rng.next_u64() as u8;
        }
    }
    let input = String::from_utf8_lossy(&input);
    if let Ok(ast) = parse_source(&input) {
        round_trip(&input, &ast);
    }
}

#[test]
fn fuzz_parser_and_formatter() {
    cases::cases(32, fuzz_case);
}

// Seed 52052965589 produced a block whose last expression statement lost its
// `;` in the formatter and then read a following `-` line as subtraction.
#[test]
fn fuzz_seed_52052965589_round_trips() {
    fuzz_case(&mut trout_runtime::SimRng::seeded(52052965589));
}

#[test]
fn lexical_diagnostics_still_take_precedence_after_an_early_syntax_error() {
    for source in [
        "fn } fn later() { ` }",
        "fn a() { f[T[U]](` }",
        r#"fn } "unterminated"#,
    ] {
        let lexical = crate::lexer::lex(source).unwrap_err();
        let parsed = parse_source(source).unwrap_err();
        assert_eq!(
            (parsed.code, parsed.span, parsed.message),
            (lexical.code, lexical.span, lexical.message)
        );
    }
}

/// Comments in the source, and the tree without them.
fn without_comments(source: &str) -> Result<(Vec<String>, SourceFile), ParseError> {
    let mut tokens = crate::lexer::lex(source).unwrap();
    let mut comments = Vec::new();
    for token in &mut tokens {
        token.span = Span::default();
        comments.append(&mut token.leading_comments);
    }
    comments.sort();
    Ok((comments, Parser::new(tokens.into_iter()).parse_file()?))
}

/// Puts a comment before every token in turn, wherever the program still means the same.
fn formatting_keeps_a_comment_anywhere(source: &str) {
    let (original, tree) = without_comments(source).unwrap();
    for token in crate::lexer::lex(source).unwrap() {
        let (before, after) = source.split_at(token.span.start);
        for comment in [" // NOTE\n", "\n// NOTE\n"] {
            let source = format!("{before}{comment}{after}");
            // A line break can end an expression early.
            if !without_comments(&source).is_ok_and(|(_, t)| t == tree) {
                continue;
            }
            let formatted = crate::format_source(&parse_source(&source).unwrap(), &source);
            let (kept, formatted_tree) = without_comments(&formatted).unwrap();
            assert_eq!(kept.len(), original.len() + 1, "{source}\n=>\n{formatted}");
            assert!(kept.iter().any(|c| c == "// NOTE"), "{formatted}");
            assert!(formatted_tree == tree, "{source}\n=>\n{formatted}");
            let again = crate::format_source(&parse_source(&formatted).unwrap(), &formatted);
            assert_eq!(again, formatted, "{source}");
        }
    }
}

/// #420
#[test]
fn formatting_never_drops_a_comment() {
    formatting_keeps_a_comment_anywhere(
        r#"use a::b
pub use c::{d, e as f}
@doc(1)
pub spec S[T: A + B] : Q {
    fn run(self, x: T) -> i64 ! IO, Alloc(p)
      req x > 0
      ens old(x) == x
    type Out
}
struct P[T] {
    pub x: i64,
    y: [T; 4],
    inv self.x > 0
}
enum E {
    A,
    B(i64, Str),
}
trusted extern "C" {
    fn c_call(x: i64) -> i64
    fn none()
}
const K: i64 = 1 + 2
impl S for P {
    use a::g
    fn run(mut self, x: i64) -> i64 {
        x
    }
}
fn empty() {
}
fn main(a: i64, mut b: fn(i64, i64) -> i64) -> (i64, Str) ! IO {
    let (x, _) = (1, [1, 2, 3])
    let p = P { x: 1, y: f(2, mut b, move a) }
    pool q = StackPool::fixed(64)
    x += g[i64](1)[0].h(2)?.await
    for i in 0..n
      inv i >= 0
    {
        f(|a, b| a + b);
    }
    while x < 1 {
        break
    }
    async scope(mut q) |s| {
        s.spawn(f(1))
    }
    if a {
        return 1
    } else if !b {
        continue
    } else {
        ()
    }
    match x {
        E::B(1, y) => {
        },
        _ => P { x: 1 },
    }
    (1 + -2) * 3 as i64
}
"#,
    );
    for source in [
        include_str!("../../../examples/prefix_sums/prefix.spec.tr"),
        include_str!("../../../examples/runnable/generics_math.tr"),
    ] {
        formatting_keeps_a_comment_anywhere(source);
    }
}

#[test]
fn comments_stay_next_to_their_code() {
    let source = "\
struct Point {
    // Across
    x: i64, // meters
    y: i64,
    // More to come
}

fn f(p: Point) -> i64 {
    let q = Point {
        x: 1, // one
        // two
        y: 2,
    }
    g(
        // first
        q.x,
        q.y,
    )
    if p.x > 0 {
        return 1 // early
        // unreachable
    } // done
    match p.y {
        // nothing
        0 => 1,
        _ => 2, // something
        // no more
    }
    // the result
    q.y
}
";
    let format = |source: &str| crate::format_source(&parse_source(source).unwrap(), source);
    assert_eq!(format(source), source);
    // A comment inside an expression moves above it.
    assert_eq!(
        format("fn f() -> i64 {\n    1 + // why\n      2\n}\n"),
        "fn f() -> i64 {\n    // why\n    1 + 2\n}\n"
    );
}
