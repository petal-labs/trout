# Plain check phases and loose-file loader memory

The comparison uses the pre-series compiler (`9d8b5a1`), the previous #394 build (`7611777`), and the follow-up (`8131a9e`). The phase and verification profiles use the same edited four-file fixture, standard library, runtime archive and lockfile in all three lanes. The loader matrix varies file count and directory depth. Each measured invocation runs in a fresh process on the same Linux x86-64 host.

## Plain check on the edited fixture

Across 600 interleaved rounds, the previous #394 release took 9.44% longer than pre-series at the median (95% paired interval +5.92% to +12.14%). The follow-up reduced that time by 8.47% compared with the previous build (−10.26% to −5.30%). Its median was within 0.17% of pre-series. The interval of −2.56% to +3.60% prompted a higher-count comparison.

A 2,400-pair repeat used the unmodified release executables with both output formats. Median plain `check` was 1.696 → 1.686 ms (−0.60%, 95% interval −2.03% to +0.45%). Median `check --json` was 1.606 → 1.582 ms (−1.50%, interval −2.84% to −0.36%). Both ruled out a 2% median slowdown. The p95 intervals were −1.82% to +13.98% for plain output and −10.55% to +5.68% for JSON, leaving the 5% tail-latency bound open. [Extended release CLI comparison](baselines/issue-394-check-wall.json.gz)

| Median, µs | Pre-series | Previous #394 | Follow-up |
| --- | ---: | ---: | ---: |
| Release CLI, `check --json`, launch to exit | 1,894 | 2,073 | 1,897 |
| Release CLI, `--version`, launch to exit | 1,303 | 1,348 | 1,355 |
| Instrumented CLI, load database | 272 | 173 | 156 |
| Instrumented CLI, semantic check including snapshot preparation | 181 | 130 | 135 |
| Instrumented CLI, time outside the two phases | 1,501 | 1,369 | 1,394 |
| Instrumented CLI, launch to exit | 2,033 | 1,714 | 1,712 |

Compared with the previous build, loading improved by 9.67% while the instrumented semantic phase grew by 4.6 µs (+3.58%). Both phases were faster than pre-series. Adding the timing markers changed the relative launch-to-exit timings, even reversing the pre-series to previous ordering. A phase delta from a rebuilt binary cannot explain the magnitude of the original release slowdown on its own. Each row gives an independent median. [Plain check trials, binary hashes and intervals](baselines/issue-394-check-phases.json.gz)

### Where the original release binaries spent the time

A second profile kept the original release executables intact. A glibc probe calibrated three allocation sites by unwinding the stack in six untimed runs per revision. It then checked the allocation ordinal, caller address and byte count at each timestamp, without unwinding in the timed runs. The markers approximate the first allocation in the loader, the first after the loader returns, and the first inside the semantic checker. The final marker is the first stdout write. The semantic interval includes cleanup and diagnostic formatting before that write.

| Median interval on the original executable, µs (240 rounds) | Pre-series | Previous #394 | Follow-up |
| --- | ---: | ---: | ---: |
| Load | 177.8 | 190.4 | 133.1 |
| Prepare checker inputs | 10.6 | 10.8 | 5.0 |
| Semantic checker to stdout | 108.6 | 135.5 | 124.7 |
| Load, executable pages touched before timing | 130.3 | 120.0 | 90.6 |
| Prepare inputs, pages touched | 9.1 | 7.9 | 1.4 |
| Semantic checker to stdout, pages touched | 100.4 | 103.2 | 103.5 |

The previous release spent about 13 µs more loading and 27 µs more from checker entry to output than pre-series. Touching the executable's readable code pages before timing reversed the loader gap and reduced the checker-to-output gap to 3 µs. This identifies first access to executable pages as a contributor to the fresh-process slowdown. The follow-up saved 57 µs of loading and 6 µs of input preparation relative to the previous build. Its remaining checker-to-output gap against pre-series was 16 µs on a normal launch and 3 µs with pages touched (paired interval for the latter −2.07% to +9.59%). These intervals exclude process launch and exit. [Release executable samples, markers and probe source](baselines/issue-394-check-release-profile.json.gz)

### Edited verification

Strict verification after the leaf-body edit took 2.285 ms on pre-series, 2.411 ms on the previous build and 2.275 ms on the follow-up. The follow-up improved by 5.64% against the previous build (−7.50% to −3.52%). Against pre-series, the median interval was −2.58% to +2.11% and the p95 interval was −14.63% to +18.05%. Each of the 1,800 fresh invocations proved the edited fixture with zero disk hits and five writes. In a separate shared-cache replay, the follow-up reused all five pre-series proofs, recomputed all five on the edit, and pre-series then reused all five edited proofs. [Strict verification trials](baselines/issue-394-check-verify.json.gz) · [Cross-revision cache replay](baselines/issue-394-check-heap.json)

## Loader changes

The parser now reads tokens as it consumes them. It buffers lookahead through a matching bracket when deciding whether an expression is a specialized call. If parsing stops on a syntax error, the lexer still checks the rest of the source so an invalid token retains its original diagnostic and span. Callers of `lex` can still collect the full token list.

The database stores the source text, AST and per-source digest together. It computes the digest on the first fingerprint query against those bytes. Replacing a source also replaces its cached digest. A one-shot `check` moves ASTs into checker order and passes the workspace's trust and package policies to the same semantic checker.

| glibc peak live heap (bytes) | Pre-series | Previous #394 | Deferred hashes and one source map | Streaming tokens alone | Combined |
| --- | ---: | ---: | ---: | ---: | ---: |
| 11 files, depth 4 | 267,452 | 265,688 | 265,688 | 187,460 | 186,138 |
| 101 files, depth 1 | 2,342,968 | 2,325,754 | 2,325,754 | 1,726,006 | 1,714,529 |
| 1,001 files, depth 16 | 31,047,572 | 30,744,858 | 30,744,858 | 21,064,708 | 20,826,433 |

Collecting the complete token vector was the largest measured contributor to peak heap on both small fixtures. Deferring hashes and combining the source maps alone left the peak unchanged at this point in parsing. On the edited four-file CLI fixture, plain `check` went from 609 allocations and 33,882 peak live bytes on the previous build to 534 allocations and 25,989 peak live bytes on the follow-up. The allocation probes used a common `TROUT_STD_PATH` for each fixture. Process RSS also includes resident executable and library pages. The paired loader reports measure that separately. [Allocation measurements](baselines/issue-394-check-heap.json)

## Peak RSS on the two previously flagged fixtures

| Fixture | Median pre-series → follow-up, KiB | p95 pre-series → follow-up, KiB |
| --- | ---: | ---: |
| 11 files, depth 4 | 1,868 → 1,752 (−6.21%) | 1,956 → 1,820 (−6.95%) |
| 101 files, depth 1 | 4,004 → 3,416 (−14.69%) | 4,120 → 3,484 (−15.44%) |

Both former regressions passed the gate over 120 alternating pairs. The 95% interval for the previously flagged 11-file median was −7.21% to −5.81%. For the previously flagged 101-file p95 it was −15.60% to −15.44%. All four small-fixture RSS comparisons passed in both the A/B run and the same-binary A/A control. [Small-loader comparison](baselines/issue-394-check-small.json.gz) · [A/A calibration](baselines/issue-394-check-small-aa.json.gz)

## Full pre-series comparison

At 1,001 files and depth 16, median loader RSS fell from 30,624 to 21,914 KiB (−28.44%, 95% interval −28.52% to −28.24%). In the 30-pair matrix, 11 of 12 loader RSS comparisons passed. The two-file, depth-1 case flagged median RSS at 1,602 → 1,652 KiB. Across loader wall time, internal load time and RSS, the matrix had 16 passes, 19 inconclusive comparisons and this one flag. [Full loader matrix](baselines/issue-394-check-load.json.gz)

A 240-pair repeat on the two-file cases cleared the depth-1 flag. Median RSS there was 1,612 → 1,624 KiB (95% interval −0.25% to +1.00%). Depth 16 flagged 1,608 → 1,624 KiB (+1.00%, interval +0.74% to +1.25%) even though p95 fell from 1,700 to 1,692 KiB. All three same-binary RSS controls passed. This leaves a two-file median RSS difference open at depth 16. [Two-file repeat](baselines/issue-394-check-tiny.json.gz) · [Two-file A/A](baselines/issue-394-check-tiny-aa.json.gz)

The 30-pair Cranelift workflow had 12 passes, 19 inconclusive comparisons and four RSS flags. These were cold verification p95 (+1.10%), clean build median (+0.27%), verification after an import edit p95 (+0.43%) and testing after a contract edit p95 (+0.15%). The benchmark flags positive lower confidence bounds even for small increases. Every unchanged rebuild hit the authenticated object cache, and every edited verification had zero disk hits and five writes. Median edit-to-first-test time after a body change was 414 → 389 ms, above #224's 100 ms objective. The #394 results were accepted for this alpha round so #395 can proceed. The RSS flags, p95 uncertainty and controlled Linux x86-64 and macOS ARM64 qualification remain recorded for later performance work. [Full workflow](baselines/issue-394-check-workflow.json.gz)

## Reproduction

Use a separate Cargo target directory for each checkout. Build the release CLI, runtime and matching loader example using the [namespace benchmark instructions](README.md#paired-namespace-measurements). For the phase measurements, build a second CLI from each revision with the timing patch from this report. Run the following in each disposable checkout with `PATCH` set to the absolute path of the [timing patch](namespace-check-timing.patch).

```sh
mv target/release/trout target/release/trout-plain
git apply --unidiff-zero "$PATCH"
cargo build --locked --release -p trout-cli
mv target/release/trout target/release/trout-check-timed
git apply --unidiff-zero --reverse "$PATCH"
mv target/release/trout-plain target/release/trout
```

The timing run checks that both CLIs identify the checkout and return empty diagnostic arrays for the fixture. It measures ordinary command wall time using the unmodified CLI. The second CLI times loading, then the database check call including snapshot preparation. Time outside those two phases is computed per invocation from the instrumented process and includes process startup, argument handling, output and teardown. The driver rotates through all six lane orderings. Select an available CPU for `taskset`.

```sh
taskset -c 0 python3 benchmarks/namespace_check.py --root base "$PRE_SERIES" --root previous "$PREVIOUS" --root candidate . --out target/check-phases.json
taskset -c 0 python3 benchmarks/namespace_check.py --wall-only --root base "$PRE_SERIES" --root candidate . --rounds 2400 --out target/check-wall.json
taskset -c 0 python3 benchmarks/namespace_verify_edit.py --root base "$PRE_SERIES" --root previous "$PREVIOUS" --root candidate . --out target/verify-edit.json
python3 benchmarks/namespace_bench.py ab --base-root "$PRE_SERIES" --candidate-root . --load-only --modules 10 100 --depths 1 4 --pairs 120 --out target/small.json
python3 benchmarks/namespace_bench.py ab --aa --base-root . --candidate-root . --load-only --modules 10 100 --depths 1 4 --pairs 120 --out target/small-aa.json
python3 benchmarks/namespace_bench.py ab --base-root "$PRE_SERIES" --candidate-root . --load-only --modules 1 --depths 1 4 16 --pairs 240 --out target/tiny.json
python3 benchmarks/namespace_bench.py ab --aa --base-root . --candidate-root . --load-only --modules 1 --depths 1 4 16 --pairs 240 --out target/tiny-aa.json
python3 benchmarks/namespace_bench.py ab --base-root "$PRE_SERIES" --candidate-root . --load-only --out target/load.json
python3 benchmarks/namespace_bench.py ab --base-root "$PRE_SERIES" --candidate-root . --out target/workflow.json
```

The release executable probe requires Linux with glibc, GNU `nm` and unstripped release CLIs. The capture includes the exact probe and driver. The driver expects the pre-series and previous checkouts at `target/namespace-tools/pre-series` and `target/394-check/previous` respectively. Adjust those two paths or link the checkouts there. From the follow-up checkout, extract the probe, then run it on a single available CPU.

```sh
python3 - <<'PYTHON'
import gzip, json
from pathlib import Path
dest = Path("target/394-check")
dest.mkdir(parents=True, exist_ok=True)
with gzip.open("benchmarks/baselines/issue-394-check-release-profile.json.gz", "rt") as f:
    sources = json.load(f)["sources"]
for name in ("alloc-phases.c", "prefault-text.c", "alloc-phases.py"):
    (dest / name).write_text(sources[name])
PYTHON
cc -O2 -shared -fPIC target/394-check/alloc-phases.c -o target/394-check/alloc-phases.so
cc -O2 -shared -fPIC target/394-check/prefault-text.c -o target/394-check/prefault-text.so
taskset -c 0 python3 target/394-check/alloc-phases.py
```
