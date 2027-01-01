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
