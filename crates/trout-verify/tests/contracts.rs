use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::verify_workspace;

#[test]
fn verifies_affine_updates_and_replays_counterexamples_at_the_boundary() {
    let body = "let mut n = x\n n *= 3\n n += 2\n n -= x\n if n > 6 { return n }\n n";
    for (post, proven) in [
        ("ret == 2 * x + 2", true),
        ("ret < 2 || ret >= 2", true),
        ("!(ret != (2 * x + 2))", true),
        ("ret == 2 * x + 1", false),
        ("ret < 10 && ret > 2", false),
    ] {
        let src =
            format!("fn scaled(x: i64) -> i64 req (x >= 0 && x <= 4) ens {post} {{ {body} }}");
        let ast = parse_source(&src).unwrap();
        let reports = verify_workspace(&[ast], &[], &VerifierPolicy::default());
        match (&reports[0].overall, proven) {
            (ProofStatus::Proven { .. }, true) => {}
            (ProofStatus::Refuted { counterexample }, false) => {
                assert!(counterexample.validated);
                assert!(counterexample.inputs.contains_key("x"));
            }
            (other, _) => panic!("{post}: {other:?}"),
        }
    }
}
