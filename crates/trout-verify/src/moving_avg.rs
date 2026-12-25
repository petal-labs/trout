//! Tier 0 rule for the bounded, directly recomputed binary64 windows of §10.2.
//! Rounding is bounded analytically in powers of two. All resulting linear
//! inequalities are checked by the same Alethe kernel as the integer VCs.
use super::*;
mod shape;

struct Bounds {
    max_window: u64,
    max_abs: Option<f64>,
    epsilon: f64,
    scale: f64,
}

impl Bounds {
    /// Choose an exact power of two S strictly above every input magnitude.
    /// Measure errors in units U=S/2^52, keeping both U and 2048*S normal.
    /// In particular the absolute bound also covers subnormal results.
    fn units(&self) -> Option<(u64, u64)> {
        let exp = (self.max_abs?.to_bits() >> 52) + 1;
        if !(53..=2035).contains(&exp) || self.max_window > 1024 {
            return None;
        }
        let unit = f64::from_bits((exp - 52) << 52);
        let round = self.max_window.next_power_of_two();
        // Enclose both source decimal constants and their binary64 values.
        // Divide by a power of two, then round the lower bound down to whole units.
        let lower = (self.epsilon.next_down() * self.scale.next_down()).next_down();
        let tolerance = (lower / unit).next_down() as u64;
        (self.epsilon > 0.0 && self.scale > 0.0 && tolerance > round).then_some((round, tolerance))
    }

    fn prove(
        &self,
        decl: &FnDecl,
        hash: &str,
        policy: &VerifierPolicy,
    ) -> Option<Vec<ObligationResult>> {
        shape::direct(&decl.body)?;
        let (r, tolerance) = self.units()?;
        let mut obs = Vec::new();
        // The bounds below are linear facts over these `Int` quantities.
        let sig = int_signature([
            "k",
            "w",
            "n",
            "j",
            "error",
            "exact_abs",
            "rounding",
            "divided_error",
            "final_round",
        ]);
        let mut check = |kind, message: &str, assumptions: &[String], weights: &str| {
            let mut cert = String::new();
            let mut ids = Vec::new();
            for (i, assumption) in assumptions.iter().enumerate() {
                ids.push(format!("h{i}"));
                cert.push_str(&format!("(assume h{i} {assumption})\n"));
            }
            cert.push_str(&format!(
                "(step done (cl) :rule la_generic :premises ({}) :args ({weights}))",
                ids.join(" ")
            ));
            let vc = format!("(vc moving_avg {kind} {})", assumptions.join(" "));
            let status = prove_via_alethe(&cert, &sig, &vc, hash, policy, ProofTier::Tier0Builtin);
            let ok = status.is_proven();
            obs.push(ObligationResult {
                code: if ok { "V0104" } else { "V0402" },
                kind: if ok { kind } else { "certificate_invalid" },
                message: if ok {
                    message.into()
                } else {
                    format!("Kernel rejected the {kind} proof.")
                },
                span: decl.sig.span,
                contract_span: None,
                evidence: crate::tier0_evidence(&status),
                status,
            });
        };
        // 1 <= w <= n implies 1 <= n-w+1 <= n. k < n-w+1 iff k+w <= n.
        // Thus the allocation fits the layout of xs and k+j never wraps.
        check(
            "window_index",
            "Every window is within the input slice.",
            &[
                "(<= (+ k w) n)".into(),
                "(< j w)".into(),
                "(>= (+ k j) n)".into(),
            ],
            "1 1 1",
        );

        // The exact partial sum has magnitude <= j*S. Induction invariant:
        // |computed_j - exact_j| <= j*R*U (zero at the start of each window).
        // Before rounding the next addition its magnitude is bounded by
        // (j+1)*S + j*R*U <= 2*R*S. Ties-to-even therefore adds <= R*U
        // (half an ulp at 2*R*S), and overflow is impossible.
        const S: u64 = 1 << 52;
        check(
            "finite_sum",
            "Every partial window sum stays finite.",
            &[
                format!("(<= j {})", self.max_window - 1),
                format!("(<= error (* j {r}))"),
                format!("(<= exact_abs (* (+ j 1) {S}))"),
                format!("(> (+ exact_abs error) {})", 2 * r * S),
            ],
            &format!("{} 1 1 1", S + r),
        );
        check(
            "sum_error_step",
            "Each addition preserves the absolute error bound.",
            &[
                format!("(<= error (* j {r}))"),
                format!("(<= rounding {r})"),
                format!("(> (+ error rounding) (* (+ j 1) {r}))"),
            ],
            "1 1 1",
        );

        // Conversion of w <= 1024 is exact. Dividing the sum by w >= 1
        // reduces its error to <= R*U. The quotient has magnitude at most
        // S+R*U < 2*S, so rounding the division adds at most one more U.
        check(
            "postcondition_proven",
            "Direct averages satisfy the binary64 tolerance. Allocation failure preserves the pool.",
            &[
                format!("(<= divided_error {r})"),
                "(<= final_round 1)".into(),
                "(>= w 1)".into(),
                format!("(> (+ divided_error final_round) (* w {tolerance}))"),
            ],
            &format!("1 1 {tolerance} 1"),
        );
        Some(obs)
    }
}

pub(super) fn verify(
    sig: &FnSig,
    decl: &FnDecl,
    files: &[SourceFile],
    hash: &str,
    policy: &VerifierPolicy,
    span: Span,
) -> Vec<ObligationResult> {
    if let Some(bounds) = shape::contract(sig, decl, files) {
        if let Some(mut proof) = bounds.prove(decl, hash, policy) {
            for o in &mut proof {
                o.contract_span = Some(span);
            }
            return proof;
        }
        if let Some(ce) = bounds.counterexample(decl, files, policy) {
            let (field, actual) = ce.observed.first_key_value().unwrap();
            return vec![ObligationResult {
                code: "V0104",
                kind: "postcondition_failed",
                message: format!(
                    "With window = {}, `{field}` was {actual}. Expected {}.",
                    ce.inputs["window"], ce.expected[field]
                ),
                span: decl.sig.span,
                contract_span: Some(span),
                evidence: BTreeSet::new(),
                status: ProofStatus::Refuted { counterexample: ce },
            }];
        }
    }
    let detail =
        "No supported direct-window proof or validated counterexample for this binary64 contract.";
    vec![ObligationResult {
        code: "V0402",
        kind: "unsupported_binary64_contract",
        message: detail.into(),
        span: decl.sig.span,
        contract_span: Some(span),
        evidence: BTreeSet::new(),
        status: ProofStatus::Unknown {
            reason: UnknownReason::UnsupportedTheory,
            detail: detail.into(),
        },
    }]
}

impl Bounds {
    fn counterexample(
        &self,
        decl: &FnDecl,
        files: &[SourceFile],
        policy: &VerifierPolicy,
    ) -> Option<ValidatedCounterexample> {
        let mut exec = ExecContext::from_files(files, policy.rlimit.min(500_000) as usize);
        // Replay the declaration under verification even if names overlap.
        exec.fns.insert(decl.sig.name.clone(), decl);
        let mut probe = |xs: &[f64], w: usize, expected: &[f64], description: Option<&str>| {
            if w == 0
                || w as u64 > self.max_window
                || w > xs.len()
                || xs
                    .iter()
                    .any(|x| !x.is_finite() || x.abs() > self.max_abs.unwrap_or(f64::MAX))
            {
                return None;
            }
            let len = xs.len() - w + 1;
            let cap = layout_of_slice("f64", len as u64)?;
            let mut pool = StackPoolRuntime::new(cap);
            let input = Val::Slice(xs.iter().copied().map(Val::Float).collect());
            let text = description
                .map(str::to_owned)
                .unwrap_or_else(|| input.display_compact());
            let Val::Result(result) = exec
                .call_fn(
                    &decl.sig.name,
                    vec![input, Val::Int(w as i64)],
                    Some(&mut pool),
                )
                .ok()?
            else {
                return None;
            };
            let witness =
                |field: String, observed: String, wanted: String| ValidatedCounterexample {
                    validated: true,
                    inputs: BTreeMap::from([
                        ("xs".into(), text.clone()),
                        ("window".into(), w.to_string()),
                        ("p.remaining()".into(), cap.to_string()),
                    ]),
                    observed: BTreeMap::from([(field.clone(), observed)]),
                    expected: BTreeMap::from([(field, wanted)]),
                };
            // The initial pool has exactly layout_of[f64](len) bytes. The
            // strict inequality required by the Err arm is therefore false.
            let result = match result {
                Ok(v) => v,
                Err(e) if *e == Val::PoolFull => {
                    return Some(witness(
                        "ret".into(),
                        "Err(PoolFull)".into(),
                        "Ok with an exact-fit pool".into(),
                    ));
                }
                Err(_) => return None,
            };
            let Val::Slice(values) = *result else {
                return None;
            };
            if values.len() != len {
                return Some(witness(
                    "out.len".into(),
                    values.len().to_string(),
                    len.to_string(),
                ));
            }
            // Only compare against exactly representable mathematical averages.
            // Round outwards so a borderline difference never becomes a refutation.
            let tolerance =
                ((w as f64 * self.epsilon.next_up()).next_up() * self.scale.next_up()).next_up();
            for (k, (v, &avg)) in values.iter().zip(expected).enumerate() {
                let Val::Float(actual) = v else { return None };
                if !actual.is_finite() || (*actual - avg).abs().next_down() > tolerance {
                    return Some(witness(
                        format!("out[{k}]"),
                        actual.to_string(),
                        format!("finite, {avg} ± {tolerance:e}"),
                    ));
                }
            }
            None
        };
        let a = self.max_abs.unwrap_or(f64::MAX);
        if let Some(ce) = probe(&[a, a, -a], 2, &[a, 0.0], None)
            .or_else(|| probe(&[a, -a], 2, &[0.0], None))
            .or_else(|| probe(&[a], 1, &[a], None))
            .or_else(|| probe(&[a, 3.0, -a], 3, &[1.0], None))
        {
            return Some(ce);
        }
        // The short cancellation example in §10.2 loses a unit, far inside
        // its ~2e88 tolerance. Repeated add/subtract can accumulate real drift.
        // For window=1 every exact answer is just the corresponding input.
        if shape::direct(&decl.body).is_some() {
            return None;
        }
        let xs = [5e99, 1e100, 6e99].repeat(3000);
        probe(&xs, 1, &xs, Some("[5e99, 1e100, 6e99] repeated 3000 times"))
    }
}
