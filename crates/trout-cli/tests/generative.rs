use std::{collections::BTreeMap, fs, process::Command};
use trout_kernel::{Signature, Sort, check_alethe_proof};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_runtime::SimRng;
use trout_syntax::parse_source;

#[path = "../../../ci/generative/cases.rs"]
mod cases;
#[path = "../../../ci/generative/program.rs"]
mod grammar;

/// The certificates below use Boolean `p`, `q` and integer `x`.
fn signature() -> Signature {
    let mut sig = Signature::default();
    sig.consts.insert("p".into(), Sort::Bool);
    sig.consts.insert("q".into(), Sort::Bool);
    sig.consts.insert("x".into(), Sort::Int);
    sig
}

// Try resolving the implication clause `(not p) ∨ q` with two unit assumptions.
// Enumerating the four Boolean valuations gives an independent satisfiability check.
fn propositional_case(rng: &mut SimRng) {
    let positive_p = rng.range_u64(0, 2) == 1;
    let positive_q = rng.range_u64(0, 2) == 1;
    let p = if positive_p { "p" } else { "(not p)" };
    let q = if positive_q { "q" } else { "(not q)" };
    // Binary resolution: `c` with `a` leaves `q` only when `a` is `p`; resolving that with `b`
    // closes the proof only when `b` is `(not q)`. Every other polarity pair is satisfiable and
    // one of the two steps finds no complementary pivot.
    let cert = format!(
        "(assume c (cl (not p) q)) (assume a {p}) (assume b {q})
        (step r1 (cl q) :rule resolution :premises (c a))
        (step done (cl) :rule resolution :premises (r1 b))"
    );
    let satisfiable = [false, true].iter().any(|&p| {
        [false, true]
            .iter()
            .any(|&q| (!p || q) && p == positive_p && q == positive_q)
    });
    assert_eq!(
        check_alethe_proof(&cert, &signature()).is_ok(),
        !satisfiable,
        "propositional_case proof check mismatch"
    );
}

#[test]
fn fuzz_alethe_certificates() {
    cases::cases(128, |rng| {
        propositional_case(rng);
        let upper = rng.range_u64(0, 32);
        let lower = rng.range_u64(0, 32);
        let weight = rng.range_u64(1, 16);
        let cert = format!(
            "(assume a (<= x {upper})) (assume b (>= x {lower}))
            (step s (cl) :rule la_generic :premises (a b) :args ({weight} {weight}))"
        );
        // Independent finite-domain oracle for this family of certificates.
        let satisfiable = (0..32).any(|x| x >= lower && x <= upper);
        assert_eq!(
            check_alethe_proof(&cert, &signature()).is_ok(),
            !satisfiable,
            "alethe certificate satisfiability mismatch"
        );

        let mut damaged = cert.into_bytes();
        for _ in 0..rng.range_u64(1, 6) {
            let at = rng.range_u64(0, damaged.len() as u64) as usize;
            damaged[at] = rng.next_u64() as u8;
        }
        let _ = check_alethe_proof(&String::from_utf8_lossy(&damaged), &signature());
    });
}

#[test]
fn fuzz_differential_backends() {
    let path = std::env::temp_dir().join(format!("trout_diff_fuzz_{}.tr", std::process::id()));
    cases::cases(4, |rng| {
        let source = grammar::program(rng);
        let ast = parse_source(&source).unwrap();
        let mir = lower_to_mir("generated", &[ast], &BTreeMap::new()).unwrap();
        let reference = run_mir_main(&mir, 100_000).unwrap();
        let expected = format!("{}\n", reference.stdout.join("\n"));
        fs::write(&path, &source).unwrap();
        for backend in ["cranelift", "llvm"] {
            let out = Command::new(env!("CARGO_BIN_EXE_trout"))
                .args(["run", "--backend", backend])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                out.stderr.is_empty(),
                "{source}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                out.status.code(),
                Some((reference.ret_i64 & 255) as i32),
                "{backend}: {source}"
            );
            assert_eq!(out.stdout, expected.as_bytes(), "{backend}: {source}");
        }
    });
    fs::remove_file(path).unwrap();
}
