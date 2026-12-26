//! Three-way differential parity (MIR interp == Cranelift == LLVM -O3) and verification tests
//! for Issue #119: deterministic transcendental `std::math`, constants, `f32`, `i128`, `u128`,
//! `std::bytes`, and `std::fmt`.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "trout_issue_119_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"issue119\"\nentry = \"src/main.tr\"\n",
        )
        .unwrap();
        Self(dir)
    }

    fn write(&self, path: &str, src: &str) {
        let p = self.0.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, src).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&self.0)
            .args(args)
            .env_remove("TROUT_STD_PATH")
            .output()
            .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn run_three_way(source: &str, step_limit: usize) -> String {
    let p = Project::new();
    p.write("src/main.tr", source);

    let mut native_outputs = Vec::new();
    for (label, args) in [
        (
            "cranelift",
            vec![
                "build",
                "--bin",
                "--backend",
                "cranelift",
                "-o",
                "app_cl",
                "src/main.tr",
            ],
        ),
        (
            "llvm-O3",
            vec!["build", "--bin", "--release", "-o", "app_ll", "src/main.tr"],
        ),
    ] {
        let build_out = success(p.cmd(&args));
        let bin = if label == "cranelift" {
            "app_cl"
        } else {
            "app_ll"
        };
        let run = Command::new(p.0.join(bin))
            .current_dir(&p.0)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{label}: {build_out}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        native_outputs.push((label, String::from_utf8(run.stdout).unwrap()));
    }

    let project = trout_check::resolve_project(&p.0).unwrap();
    let files: Vec<_> = project.files.into_iter().map(|(_, _, ast)| ast).collect();
    let mir = trout_mir::lower_to_mir("issue119", &files, &Default::default()).unwrap();
    let mut runtime = trout_runtime::SimRuntime::seeded(119);
    let output = trout_mir::interp::run_mir_fn_with_files(
        &mir,
        "trout_main",
        &[],
        step_limit,
        runtime.files_mut(),
    )
    .unwrap();
    assert_eq!(output.ret_i64, 0);
    assert_eq!(runtime.files_mut().active(), 0);
    let mir_stdout = String::from_utf8(output.stdout_bytes).unwrap();

    for (label, out) in &native_outputs {
        assert_eq!(
            out, &mir_stdout,
            "three-way parity mismatch between MIR interpreter and {label}"
        );
    }
    mir_stdout
}

fn ulp_diff(a: f64, b: f64) -> u64 {
    if a.is_nan() && b.is_nan() {
        return 0;
    }
    if a == b {
        return 0;
    }
    if a.is_infinite() || b.is_infinite() || a.is_nan() || b.is_nan() {
        return u64::MAX;
    }
    let map = |x: f64| -> u64 {
        let bits = x.to_bits();
        if (bits & (1u64 << 63)) != 0 {
            !bits
        } else {
            bits | (1u64 << 63)
        }
    };
    map(a).abs_diff(map(b))
}

#[test]
fn transcendental_math_three_way_parity_and_accuracy() {
    let src = r#"use std::math

fn emit(v: f64) ! IO {
    println(core::bits(v))
}

fn main() -> i64 ! IO {
    // 1. Constants (12 values)
    emit(math::PI)
    emit(math::TAU)
    emit(math::FRAC_PI_2)
    emit(math::FRAC_PI_4)
    emit(math::E)
    emit(math::LN_2)
    emit(math::LN_10)
    emit(math::SQRT_2)
    emit(math::INFINITY)
    emit(math::NEG_INFINITY)
    emit(math::NAN)
    emit(math::EPSILON)

    // 2. Classification + copysign + cbrt + hypot
    let nz = core::from_bits(i64::MIN)
    let sub = core::from_bits(1)
    let non_canon_nan = core::from_bits(9218868437227405313)
    println(math::is_infinite(math::INFINITY))
    println(math::is_infinite(math::NEG_INFINITY))
    println(math::is_infinite(1.0))
    println(math::is_normal(1.0))
    println(math::is_normal(sub))
    println(math::is_subnormal(sub))
    println(math::is_subnormal(-sub))
    println(math::is_subnormal(0.0))
    emit(math::copysign(3.5, -1.0))
    emit(math::copysign(0.0, -1.0))
    emit(math::copysign(non_canon_nan, -1.0))
    emit(math::cbrt(27.0))
    emit(math::cbrt(-8.0))
    emit(math::cbrt(1e-315))
    emit(math::cbrt(nz))
    emit(math::hypot(3.0, 4.0))
    emit(math::hypot(1e300, 1e300))
    emit(math::hypot(1e-300, 1e-300))
    emit(math::hypot(math::INFINITY, non_canon_nan))
    emit(math::hypot(non_canon_nan, math::NEG_INFINITY))

    // 3. Trig (normal, large Cody-Waite, huge Payne-Hanek, specials)
    emit(math::sin(0.0))
    emit(math::sin(nz))
    emit(math::sin(0.5))
    emit(math::sin(math::FRAC_PI_2))
    emit(math::sin(1e10))
    emit(math::sin(1e20))
    emit(math::sin(math::INFINITY))
    emit(math::cos(0.0))
    emit(math::cos(1.0))
    emit(math::cos(math::PI))
    emit(math::cos(1e20))
    emit(math::cos(math::NEG_INFINITY))
    emit(math::tan(0.0))
    emit(math::tan(math::FRAC_PI_4))
    emit(math::tan(1.2))
    emit(math::tan(1e20))
    emit(math::tan(non_canon_nan))

    // 4. Inverse trig
    emit(math::asin(0.5))
    emit(math::asin(-0.99))
    emit(math::asin(2.0))
    emit(math::acos(0.5))
    emit(math::acos(-0.5))
    emit(math::acos(-2.0))
    emit(math::atan(0.0))
    emit(math::atan(1.0))
    emit(math::atan(-10.0))
    emit(math::atan(math::INFINITY))
    emit(math::atan2(1.0, 1.0))
    emit(math::atan2(-1.0, -1.0))
    emit(math::atan2(nz, -0.0))
    emit(math::atan2(math::INFINITY, math::NEG_INFINITY))

    // 5. Hyperbolic
    emit(math::sinh(0.5))
    emit(math::sinh(-25.0))
    emit(math::sinh(710.0))
    emit(math::cosh(0.5))
    emit(math::cosh(25.0))
    emit(math::cosh(710.0))
    emit(math::tanh(0.5))
    emit(math::tanh(-2.5))
    emit(math::tanh(50.0))

    // 6. Exp & Log & Pow
    emit(math::exp(0.0))
    emit(math::exp(1.0))
    emit(math::exp(-10.0))
    emit(math::exp(709.0))
    emit(math::exp(800.0))
    emit(math::exp(-800.0))
    emit(math::exp2(10.0))
    emit(math::exp2(0.5))
    emit(math::expm1(1e-10))
    emit(math::expm1(10.0))
    emit(math::expm1(-1.0))
    emit(math::ln(1.0))
    emit(math::ln(math::E))
    emit(math::ln(sub))
    emit(math::ln(0.0))
    emit(math::ln(-1.0))
    emit(math::log2(1024.0))
    emit(math::log2(3.5))
    emit(math::log10(1000.0))
    emit(math::log10(2.5))
    emit(math::ln_1p(1e-10))
    emit(math::ln_1p(1.0))
    emit(math::ln_1p(-1.0))
    emit(math::ln_1p(-2.0))
    emit(math::powf(2.0, 10.0))
    emit(math::powf(3.0, 4.5))
    emit(math::powf(-2.0, 3.0))
    emit(math::powf(-2.0, 4.0))
    emit(math::powf(-2.0, 0.5))
    emit(math::powf(non_canon_nan, 0.0))
    emit(math::powf(1.0, non_canon_nan))
    emit(math::powi(2.0, 10))
    emit(math::powi(2.0, -3))
    emit(math::powi(non_canon_nan, 0))
    emit(math::powi(2.0, i64::MIN))
    0
}
"#;
    let out = run_three_way(src, 2_000_000);
    let lines: Vec<&str> = out.lines().collect();
    let canon_nan: i64 = 0x7ff8_0000_0000_0000_u64 as i64;
    let parse_f64 = |idx: usize| -> f64 {
        let bits: i64 = lines[idx].parse().unwrap();
        f64::from_bits(bits as u64)
    };
    let check_ulp = |idx: usize, expected: f64, name: &str| {
        let got = parse_f64(idx);
        assert!(
            ulp_diff(got, expected) <= 1,
            "{name}: got={got:?} (0x{:016x}) expected={expected:?} (0x{:016x}) ulp={}",
            got.to_bits(),
            expected.to_bits(),
            ulp_diff(got, expected)
        );
    };

    // Constants
    assert_eq!(parse_f64(0).to_bits(), std::f64::consts::PI.to_bits());
    assert_eq!(parse_f64(1).to_bits(), std::f64::consts::TAU.to_bits());
    assert_eq!(
        parse_f64(2).to_bits(),
        std::f64::consts::FRAC_PI_2.to_bits()
    );
    assert_eq!(
        parse_f64(3).to_bits(),
        std::f64::consts::FRAC_PI_4.to_bits()
    );
    assert_eq!(parse_f64(4).to_bits(), std::f64::consts::E.to_bits());
    assert_eq!(parse_f64(5).to_bits(), std::f64::consts::LN_2.to_bits());
    assert_eq!(parse_f64(6).to_bits(), std::f64::consts::LN_10.to_bits());
    assert_eq!(parse_f64(7).to_bits(), std::f64::consts::SQRT_2.to_bits());
    assert_eq!(parse_f64(8).to_bits(), f64::INFINITY.to_bits());
    assert_eq!(parse_f64(9).to_bits(), f64::NEG_INFINITY.to_bits());
    assert_eq!(lines[10].parse::<i64>().unwrap(), canon_nan);
    assert_eq!(parse_f64(11).to_bits(), f64::EPSILON.to_bits());

    // Classification bools (lines 12..20)
    assert_eq!(&lines[12..20], ["1", "1", "0", "1", "0", "1", "1", "0"]);

    // copysign, cbrt, hypot (lines 20..32)
    assert_eq!(parse_f64(20), -3.5);
    assert_eq!(parse_f64(21).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(lines[22].parse::<i64>().unwrap(), canon_nan);
    check_ulp(23, 27.0_f64.cbrt(), "cbrt(27)");
    check_ulp(24, (-8.0_f64).cbrt(), "cbrt(-8)");
    check_ulp(25, 1e-315_f64.cbrt(), "cbrt(1e-315)");
    assert_eq!(parse_f64(26).to_bits(), (-0.0_f64).to_bits());
    check_ulp(27, 3.0_f64.hypot(4.0), "hypot(3,4)");
    check_ulp(28, 1e300_f64.hypot(1e300), "hypot(1e300,1e300)");
    check_ulp(29, 1e-300_f64.hypot(1e-300), "hypot(1e-300,1e-300)");
    assert_eq!(parse_f64(30), f64::INFINITY);
    assert_eq!(parse_f64(31), f64::INFINITY);

    // Trig (lines 32..49)
    assert_eq!(parse_f64(32).to_bits(), 0.0_f64.to_bits());
    assert_eq!(parse_f64(33).to_bits(), (-0.0_f64).to_bits());
    check_ulp(34, 0.5_f64.sin(), "sin(0.5)");
    check_ulp(35, std::f64::consts::FRAC_PI_2.sin(), "sin(pi/2)");
    check_ulp(36, 1e10_f64.sin(), "sin(1e10)");
    check_ulp(37, 1e20_f64.sin(), "sin(1e20)");
    assert_eq!(lines[38].parse::<i64>().unwrap(), canon_nan);
    check_ulp(39, 0.0_f64.cos(), "cos(0)");
    check_ulp(40, 1.0_f64.cos(), "cos(1)");
    check_ulp(41, std::f64::consts::PI.cos(), "cos(pi)");
    check_ulp(42, 1e20_f64.cos(), "cos(1e20)");
    assert_eq!(lines[43].parse::<i64>().unwrap(), canon_nan);
    check_ulp(44, 0.0_f64.tan(), "tan(0)");
    check_ulp(45, std::f64::consts::FRAC_PI_4.tan(), "tan(pi/4)");
    check_ulp(46, 1.2_f64.tan(), "tan(1.2)");
    check_ulp(47, 1e20_f64.tan(), "tan(1e20)");
    assert_eq!(lines[48].parse::<i64>().unwrap(), canon_nan);

    // Inverse trig (lines 49..63)
    check_ulp(49, 0.5_f64.asin(), "asin(0.5)");
    check_ulp(50, (-0.99_f64).asin(), "asin(-0.99)");
    assert_eq!(lines[51].parse::<i64>().unwrap(), canon_nan);
    check_ulp(52, 0.5_f64.acos(), "acos(0.5)");
    check_ulp(53, (-0.5_f64).acos(), "acos(-0.5)");
    assert_eq!(lines[54].parse::<i64>().unwrap(), canon_nan);
    check_ulp(55, 0.0_f64.atan(), "atan(0)");
    check_ulp(56, 1.0_f64.atan(), "atan(1)");
    check_ulp(57, (-10.0_f64).atan(), "atan(-10)");
    check_ulp(58, f64::INFINITY.atan(), "atan(inf)");
    check_ulp(59, 1.0_f64.atan2(1.0), "atan2(1,1)");
    check_ulp(60, (-1.0_f64).atan2(-1.0), "atan2(-1,-1)");
    check_ulp(61, (-0.0_f64).atan2(-0.0), "atan2(-0,-0)");
    check_ulp(
        62,
        f64::INFINITY.atan2(f64::NEG_INFINITY),
        "atan2(inf,-inf)",
    );

    // Hyperbolic (lines 63..72)
    check_ulp(63, 0.5_f64.sinh(), "sinh(0.5)");
    check_ulp(64, (-25.0_f64).sinh(), "sinh(-25)");
    check_ulp(65, 710.0_f64.sinh(), "sinh(710)");
    check_ulp(66, 0.5_f64.cosh(), "cosh(0.5)");
    check_ulp(67, 25.0_f64.cosh(), "cosh(25)");
    check_ulp(68, 710.0_f64.cosh(), "cosh(710)");
    check_ulp(69, 0.5_f64.tanh(), "tanh(0.5)");
    check_ulp(70, (-2.5_f64).tanh(), "tanh(-2.5)");
    check_ulp(71, 50.0_f64.tanh(), "tanh(50)");

    // Exp / Log / Pow (lines 72..107)
    check_ulp(72, 0.0_f64.exp(), "exp(0)");
    check_ulp(73, 1.0_f64.exp(), "exp(1)");
    check_ulp(74, (-10.0_f64).exp(), "exp(-10)");
    check_ulp(75, 709.0_f64.exp(), "exp(709)");
    assert_eq!(parse_f64(76), f64::INFINITY);
    assert_eq!(parse_f64(77), 0.0);
    check_ulp(78, 10.0_f64.exp2(), "exp2(10)");
    check_ulp(79, 0.5_f64.exp2(), "exp2(0.5)");
    check_ulp(80, 1e-10_f64.exp_m1(), "expm1(1e-10)");
    check_ulp(81, 10.0_f64.exp_m1(), "expm1(10)");
    check_ulp(82, (-1.0_f64).exp_m1(), "expm1(-1)");
    check_ulp(83, 1.0_f64.ln(), "ln(1)");
    check_ulp(84, std::f64::consts::E.ln(), "ln(e)");
    check_ulp(85, f64::from_bits(1).ln(), "ln(subnormal)");
    assert_eq!(parse_f64(86), f64::NEG_INFINITY);
    assert_eq!(lines[87].parse::<i64>().unwrap(), canon_nan);
    check_ulp(88, 1024.0_f64.log2(), "log2(1024)");
    check_ulp(89, 3.5_f64.log2(), "log2(3.5)");
    check_ulp(90, 1000.0_f64.log10(), "log10(1000)");
    check_ulp(91, 2.5_f64.log10(), "log10(2.5)");
    check_ulp(92, 1e-10_f64.ln_1p(), "ln_1p(1e-10)");
    check_ulp(93, 1.0_f64.ln_1p(), "ln_1p(1)");
    assert_eq!(parse_f64(94), f64::NEG_INFINITY);
    assert_eq!(lines[95].parse::<i64>().unwrap(), canon_nan);
    check_ulp(96, 2.0_f64.powf(10.0), "powf(2,10)");
    check_ulp(97, 3.0_f64.powf(4.5), "powf(3,4.5)");
    check_ulp(98, (-2.0_f64).powf(3.0), "powf(-2,3)");
    check_ulp(99, (-2.0_f64).powf(4.0), "powf(-2,4)");
    assert_eq!(lines[100].parse::<i64>().unwrap(), canon_nan);
    assert_eq!(parse_f64(101), 1.0);
    assert_eq!(parse_f64(102), 1.0);
    assert_eq!(parse_f64(103), 1024.0);
    assert_eq!(parse_f64(104), 0.125);
    assert_eq!(parse_f64(105), 1.0);
    assert_eq!(parse_f64(106), 0.0);
}

#[test]
fn f32_three_way_parity() {
    let src = r#"use std::bytes
use std::fmt

struct Vec2f {
    x: f32,
    y: f32,
}

fn dot(a: Vec2f, b: Vec2f) -> f32 {
    a.x * b.x + a.y * b.y
}

fn main() -> i64 ! IO {
    let a: f32 = 1.5
    let b: f32 = -2.25
    let sum: f32 = a + b
    let diff: f32 = a - b
    let prod: f32 = a * b
    let quot: f32 = b / a
    let neg: f32 = -a
    println(core::bits_f32(sum))
    println(core::bits_f32(diff))
    println(core::bits_f32(prod))
    println(core::bits_f32(quot))
    println(core::bits_f32(neg))
    println(a > b)
    println(a == (1.5 as f32))
    println((a as f64) == 1.5)
    println(((3.75 as f64) as f32) == (3.75 as f32))
    println((-42 as f32) as i64)
    println(((100 as u64) as f32) as u64)
    let v = Vec2f { x: 3.0, y: 4.0 }
    println(dot(v, v))
    let arr: Slice[f32] = [1.0, 2.5, -0.5]
    println(arr[0] + arr[1] + arr[2])
    println(core::bits_f32(f32::MAX))
    println(core::bits_f32(f32::MIN))

    pool p = StackPool::fixed(512)
    let mut buf = match Bytes::try_alloc(mut p, 8, 0) {
        Ok(x) => x,
        Err(_) => return 1,
    }
    assert(bytes::write_f32_le(mut buf, 0, b))
    assert(bytes::write_f32_be(mut buf, 4, a))
    let r_le = match bytes::read_f32_le(buf, 0) {
        Some(x) => x,
        None => return 2,
    }
    let r_be = match bytes::read_f32_be(buf, 4) {
        Some(x) => x,
        None => return 3,
    }
    assert_eq(r_le, b)
    assert_eq(r_be, a)
    let s = match fmt::format_f32(mut p, b) {
        Ok(x) => x,
        Err(_) => return 4,
    }
    println(s)
    let parsed = match fmt::parse_f32(s) {
        Some(x) => x,
        None => return 5,
    }
    assert_eq(parsed, b)
    0
}
"#;
    let out = run_three_way(src, 1_000_000);
    let expected = format!(
        "{}\n{}\n{}\n{}\n{}\n1\n1\n1\n1\n-42\n100\n25\n3\n{}\n{}\n-2.25\n",
        (1.5_f32 + (-2.25_f32)).to_bits(),
        (1.5_f32 - (-2.25_f32)).to_bits(),
        (1.5_f32 * (-2.25_f32)).to_bits(),
        ((-2.25_f32) / 1.5_f32).to_bits(),
        (-1.5_f32).to_bits(),
        f32::MAX.to_bits(),
        f32::MIN.to_bits(),
    );
    assert_eq!(out, expected);
}

#[test]
fn i128_u128_three_way_parity() {
    let src = r#"use std::bytes
use std::fmt

struct Pair128 {
    s: i128,
    u: u128,
}

fn main() -> i64 ! IO {
    let big: i128 = 1000000000000000000000000000000
    let step: i128 = 123456789012345678901234567890
    println(big + step)
    println(big - step)
    println((-big) / step)
    println((-big) % step)
    println(step * (3 as i128))
    println(i128::MAX +% (1 as i128))
    println(i128::MIN -% (1 as i128))
    println(i128::MAX +| (10 as i128))
    println(i128::MIN -| (10 as i128))
    let chk_none = match i128::MAX +? (1 as i128) {
        Some(_) => 1,
        None => 0,
    }
    let chk_some = match (100 as i128) *? (200 as i128) {
        Some(v) => v as i64,
        None => -1,
    }
    println(chk_none)
    println(chk_some)

    let u: u128 = 0x0123456789abcdef_fedcba9876543210
    println(u >> 64)
    println((1 as u128) << 100)
    println(u.leading_zeros())
    println(u.trailing_zeros())
    println(u.count_ones())
    println(u.swap_bytes())
    println(u.rotate_left(16))
    println(u.rotate_right(16))
    println((u128::MAX / (1000000000000000000000 as u128)))
    println((u128::MAX % (1000000000000000000000 as u128)))

    let mut acc: i128 = 50
    acc += 25
    acc -= 10
    acc *= 2
    acc /= 5
    println(acc)
    let matched = match acc {
        26 => 1,
        _ => 0,
    }
    println(matched)

    let pair = Pair128 { s: i128::MIN, u: u128::MAX }
    let sl: Slice[u128] = [1, u, u128::MAX]
    assert_eq(pair.s, i128::MIN)
    assert_eq(sl[1], u)
    assert_eq(sl[2], u128::MAX)

    pool p = StackPool::fixed(512)
    let mut buf = match Bytes::try_alloc(mut p, 32, 0) {
        Ok(x) => x,
        Err(_) => return 1,
    }
    assert(bytes::write_u128_le(mut buf, 0, u))
    assert(bytes::write_i128_be(mut buf, 16, pair.s))
    assert_eq(match bytes::read_u128_le(buf, 0) {
        Some(v) => v,
        None => return 2,
    }, u)
    assert_eq(match bytes::read_i128_be(buf, 16) {
        Some(v) => v,
        None => return 3,
    }, pair.s)

    let s_min = match fmt::format_i128(mut p, i128::MIN) {
        Ok(v) => v,
        Err(_) => return 4,
    }
    let s_max = match fmt::format_u128(mut p, u128::MAX) {
        Ok(v) => v,
        Err(_) => return 5,
    }
    println(s_min)
    println(s_max)
    assert_eq(match fmt::parse_i128(s_min) {
        Some(v) => v,
        None => return 6,
    }, i128::MIN)
    assert_eq(match fmt::parse_u128(s_max) {
        Some(v) => v,
        None => return 7,
    }, u128::MAX)
    0
}
"#;
    let out = run_three_way(src, 2_000_000);
    let big: i128 = 1_000_000_000_000_000_000_000_000_000_000;
    let step: i128 = 123_456_789_012_345_678_901_234_567_890;
    let u: u128 = 0x0123456789abcdef_fedcba9876543210;
    let expected = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n0\n20000\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n26\n1\n{}\n{}\n",
        big + step,
        big - step,
        (-big) / step,
        (-big) % step,
        step * 3,
        i128::MAX.wrapping_add(1),
        i128::MIN.wrapping_sub(1),
        i128::MAX,
        i128::MIN,
        u >> 64,
        1_u128 << 100,
        u.leading_zeros(),
        u.trailing_zeros(),
        u.count_ones(),
        u.swap_bytes(),
        u.rotate_left(16),
        u.rotate_right(16),
        u128::MAX / 1_000_000_000_000_000_000_000_u128,
        u128::MAX % 1_000_000_000_000_000_000_000_u128,
        i128::MIN,
        u128::MAX,
    );
    assert_eq!(out, expected);
}

#[test]
fn verify_128bit_overflow_and_bounds() {
    let p = Project::new();
    p.write(
        "src/main.tr",
        r#"fn safe_add(a: i128, b: i128) -> i128
  req a >= 0 && a <= 1000000000000000000000
  req b >= 0 && b <= 1000000000000000000000
  ens ret >= 0
{
    a + b
}

fn safe_shift(x: u128, s: u32) -> u128
  req s < 128
{
    x << s
}

fn main() -> i64 {
    let _ = safe_add(10, 20)
    let _ = safe_shift(1, 100)
    0
}
"#,
    );
    success(p.cmd(&["verify", "--strict", "src/main.tr"]));

    let bad = Project::new();
    bad.write(
        "src/main.tr",
        r#"fn bad_add(a: u128, b: u128) -> u128
  ens ret == a + b
{
    a + b
}

fn main() -> i64 {
    let _ = bad_add(1, 2)
    0
}
"#,
    );
    let out = bad.cmd(&["verify", "--strict", "src/main.tr"]);
    assert!(
        !out.status.success(),
        "expected unguarded u128 addition to fail strict verification"
    );
}
