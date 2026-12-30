#!/usr/bin/env python3
"""Generate reference vectors for the existing `std::math` f64 API (issue #285).

Row format: `fn arg_bits... expected_bits` (hex); constants are `NAME bits`. Predicates expect 0 or 1.
Approximate functions use MPFR (gmpy2) evaluated directly in binary64 (with subnormals), so the
reference is correctly rounded for the exact binary64 inputs. Exact functions (rounding, sign,
min/max, clamp, fused multiply-add) use exact rules. NaN results are the canonical quiet NaN
0x7ff8000000000000 (the documented Trout policy); min/max return the non-NaN operand.

    python3 generate.py              # write vectors.txt
    python3 generate.py --check      # verify the checked-in file is current
    python3 generate.py --precision  # also confirm MPFR references at 200-bit precision

Regeneration needs `pip install gmpy2` and Python >= 3.13 (math.fma); tests only read the file.
"""
import math
import random
import struct
from fractions import Fraction
import sys
from pathlib import Path

import gmpy2

SEED = 285
OUT = Path(__file__).resolve().parent / "vectors.txt"
NAN = 0x7FF8000000000000
CTX = gmpy2.context(precision=53, emin=-1073, emax=1024, subnormalize=True, round=gmpy2.RoundToNearest)
WIDE = gmpy2.context(precision=200, emin=-1100, emax=1100)

PREDICATES = ["is_nan", "is_finite", "is_infinite", "is_normal", "is_subnormal"]
MPFR_UNARY = {
    "sqrt": gmpy2.sqrt, "cbrt": gmpy2.cbrt, "exp": gmpy2.exp, "exp2": gmpy2.exp2,
    "expm1": gmpy2.expm1, "ln": gmpy2.log, "log2": gmpy2.log2, "log10": gmpy2.log10,
    "ln_1p": gmpy2.log1p, "sin": gmpy2.sin, "cos": gmpy2.cos, "tan": gmpy2.tan,
    "asin": gmpy2.asin, "acos": gmpy2.acos, "atan": gmpy2.atan, "sinh": gmpy2.sinh,
    "cosh": gmpy2.cosh, "tanh": gmpy2.tanh,
}
with gmpy2.context(precision=400):
    RAD_PER_DEG = gmpy2.const_pi() / 180
    DEG_PER_RAD = 180 / gmpy2.const_pi()
MPFR_UNARY["asinh"] = gmpy2.asinh
MPFR_UNARY["acosh"] = gmpy2.acosh
MPFR_UNARY["atanh"] = gmpy2.atanh
MPFR_UNARY["sin_cos"] = gmpy2.sin  # sine component of the pair
MPFR_UNARY["sin_cos_cos"] = gmpy2.cos  # cosine component of the pair
MPFR_UNARY["to_radians"] = lambda x: x * RAD_PER_DEG
MPFR_UNARY["to_degrees"] = lambda x: x * DEG_PER_RAD
EXACT_UNARY = ["abs", "canonical", "trunc", "floor", "ceil", "round", "signum", "round_ties_even", "next_up", "next_down"]
BINARY = ["copysign", "min", "max", "hypot", "atan2", "fmod", "remainder", "log"]
CONSTANTS = {
    "PI": math.pi, "TAU": math.tau, "FRAC_PI_2": math.pi / 2, "FRAC_PI_4": math.pi / 4,
    "E": math.e, "LN_2": math.log(2), "LN_10": math.log(10), "SQRT_2": math.sqrt(2),
    "INFINITY": math.inf, "NEG_INFINITY": -math.inf, "NAN": None, "EPSILON": 2.0**-52,
}

NAN_F = float("nan")
MIN_SUB = 5e-324
MAX_SUB = struct.unpack("<d", struct.pack("<Q", 0x000FFFFFFFFFFFFF))[0]
MIN_NORM = 2.2250738585072014e-308
MAX = 1.7976931348623157e308
NANS = [0x7FF8000000000000, 0x7FF0000000000001, 0xFFF8000000000001, 0x7FFFFFFFFFFFFFFF, 0xFFF0000000000001]


def bits(x):
    return struct.unpack("<Q", struct.pack("<d", x))[0]


def val(b):
    return struct.unpack("<d", struct.pack("<Q", b))[0]


def canon(x):
    return NAN if x != x else bits(x)


def mpfr(fn, *args, ctx=CTX):
    with gmpy2.context(ctx):
        return float(fn(*[gmpy2.mpfr(a) for a in args]))


def exact_unary(name, x):
    if name == "abs":
        return abs(x)
    if name == "canonical":
        return x
    if name == "signum":
        return NAN_F if x != x else math.copysign(1.0, x)
    if name == "next_up":
        return math.nextafter(x, math.inf)
    if name == "next_down":
        return math.nextafter(x, -math.inf)
    if x != x or math.isinf(x) or x == 0:
        return x
    if name == "round_ties_even":
        r = float(round(Fraction(x)))  # Python rounds exact rationals half to even
        return math.copysign(0.0, x) if r == 0 else r
    if name == "round":
        r = math.copysign(float(math.floor(Fraction(abs(x)) + Fraction(1, 2))), x)
    else:
        f = {"trunc": math.trunc, "floor": math.floor, "ceil": math.ceil}[name]
        r = float(f(x))
    return math.copysign(0.0, x) if r == 0 else r


def fmin(x, y):
    if x != x:
        return y if y == y else x
    if y != y or x < y:
        return x
    if x == y:
        return x if math.copysign(1, x) < 0 else y
    return y


def fmax(x, y):
    if x != x:
        return y if y == y else x
    if y != y or x > y:
        return x
    if x == y:
        return x if math.copysign(1, x) > 0 else y
    return y


MASK64 = (1 << 64) - 1


def ldexp_exact(x, n_bits):
    """x * 2^n via exact rational arithmetic; float(Fraction) rounds once, to nearest even."""
    n = n_bits - (1 << 64) if n_bits >> 63 else n_bits
    if x != x:
        return NAN
    if x == 0 or math.isinf(x):
        return bits(x)
    if n > 5000:
        return bits(math.copysign(math.inf, x))
    if n < -5000:
        return bits(math.copysign(0.0, x))
    q = Fraction(x) * (Fraction(2) ** n)
    try:
        return bits(float(q))
    except OverflowError:
        return bits(math.copysign(math.inf, x))


def log_ref(x, b):
    """ln(x)/ln(b) at 400 bits, rounded once; IEEE special cases follow the documented policy."""
    if x != x or b != b or b <= 0 or b == 1 or math.isinf(b) or x < 0:
        return NAN
    up = b > 1
    if x == 0:
        return bits(-math.inf if up else math.inf)
    if math.isinf(x):
        return bits(math.inf if up else -math.inf)
    if x == 1:
        return bits(0.0 if up else -0.0)
    with gmpy2.context(precision=400, emin=-5000, emax=5000):
        q = gmpy2.log(gmpy2.mpfr(x)) / gmpy2.log(gmpy2.mpfr(b))
    return bits(float(q))


def rem_exact(name, x, y):
    """Exact rational quotient: truncated for fmod, nearest-even for remainder (never a binary64 division)."""
    if x != x or y != y or math.isinf(x) or y == 0:
        return NAN
    if x == 0 or math.isinf(y):
        return bits(x)
    fx, fy = Fraction(x), Fraction(y)
    q = fx / fy
    n = int(q) if name == "fmod" else round(q)  # int() truncates; round() is half-even on Fractions
    r = fx - n * fy
    if r == 0:
        return bits(math.copysign(0.0, x))
    return bits(float(r))


def reference(name, args):
    x = val(args[0])
    if name in PREDICATES:
        b = args[0] & 0x7FFFFFFFFFFFFFFF
        exp = b >> 52
        return int({
            "is_nan": b > 0x7FF0000000000000,
            "is_finite": b < 0x7FF0000000000000,
            "is_infinite": b == 0x7FF0000000000000,
            "is_normal": 0 < exp < 2047,
            "is_subnormal": b != 0 and exp == 0,
        }[name])
    if name in EXACT_UNARY:
        return canon(exact_unary(name, x))
    if name in MPFR_UNARY:
        return canon(mpfr(MPFR_UNARY[name], x))
    if name == "frexp":
        return NAN if x != x else bits(math.frexp(x)[0]) if math.isfinite(x) else args[0]
    if name == "frexp_exp":
        return 0 if not math.isfinite(x) else math.frexp(x)[1] & MASK64
    if name == "ldexp":
        return ldexp_exact(x, args[1])
    y = val(args[1])
    if name == "copysign":
        return canon(math.copysign(x, y)) if x == x else NAN
    if name == "min":
        return canon(fmin(x, y))
    if name == "max":
        return canon(fmax(x, y))
    if name == "log":
        return log_ref(x, y)
    if name in ("fmod", "remainder"):
        return rem_exact(name, x, y)
    if name == "hypot":
        return canon(mpfr(gmpy2.hypot, x, y))
    if name == "atan2":
        return canon(mpfr(gmpy2.atan2, x, y))
    z = val(args[2])
    if name == "mul_add":
        try:
            return canon(math.fma(x, y, z))
        except ValueError:
            return NAN
        except OverflowError:
            exact = Fraction(x) * Fraction(y) + Fraction(z)
            return bits(math.inf if exact > 0 else -math.inf)
    if name == "clamp":
        if x != x or y != y or z != z:
            return NAN
        return canon(fmin(fmax(x, y), z))
    raise KeyError(name)


def nb(xs):
    out = []
    for x in xs:
        out += [x, math.nextafter(x, math.inf), math.nextafter(x, -math.inf)]
    return out


def specials():
    base = [0.0, MIN_SUB, MAX_SUB, MIN_NORM, MAX, 1.0, 0.5, 2.0, 1e-10, 1e10, 3.0, 10.0,
            2.0**-27, 2.0**-54, 2.0**-28, 2.0**53, 2.0**52 + 1, 0.4999999999999999]
    out = []
    for x in nb(base):
        out += [x, -x]
    out += [math.inf, -math.inf] + [val(n) for n in NANS]
    out.append(-0.0)
    return out


def trig_points():
    pts = [7.450580596923828e-09, 823549.6645826428, math.pi / 4, 2**20 * math.pi / 2]
    pts += [k * math.pi / 4 for k in range(1, 40)]
    pts += [1e5, 1e6, 1e9, 1e15, 1e22, 1e100, 1e300, 2.0**1023, 2.0**120, 2.0**-30]
    return nb(pts) + [-p for p in nb(pts)]


def domain_points(name):
    if name in ("asin", "acos"):
        return nb([1.0, 0.5, 1e-9, 2.0**-27, math.sqrt(0.5), 2.0, -1.0, -0.5])
    if name in ("ln", "log2", "log10"):
        return nb([1.0, 2.0, 10.0, 0.5, MIN_NORM, MAX, MIN_SUB, 1 + 2.0**-20, math.e, 1000.0, 1e-3])
    if name == "ln_1p":
        return nb([-1.0, -0.5, 2.0**-54, 2.0**-30, 1e-10, 0.4142135623730951, 1.0, 1e300, -1 + 2.0**-52])
    if name in ("exp", "exp2", "expm1", "sinh", "cosh", "tanh"):
        pts = [709.782712893384, 710.4758600739439, -745.1332191019411, -745.2, -708.3964185322641,
               2.0**-28, 2.0**-54, 1.0, 22.0, 20.0, 0.5, 0.34657359027997264, 1.0397207708399179,
               56.0, 36.7, 38.0, 1024.0, -1074.0, -1075.0, -1022.0, 0.6931471805599453, 1e-300]
        return nb(pts) + [-p for p in nb(pts)]
    if name in ("sin", "cos", "tan", "sin_cos", "sin_cos_cos"):
        return trig_points()
    if name in ("asinh", "acosh", "atanh"):
        pts = [3.725290298461914e-09, 2.0**-28, 2.0**-27, 0.5, 1.0, 2.0, 2.0**28, 2.0**27, 2.0**29, 1e150, 1e154,
               1e300, MAX, 1.0000001, 1.5, 3.0, 10.0, 0.9999999999999999, 1 - 2.0**-53, 1 + 2.0**-52,
               0.4999999999999999, 0.3, 0.75, 1e-5, 1e-300, MIN_SUB, MIN_NORM]
        return nb(pts) + [-p for p in nb(pts)]
    if name in ("to_radians", "to_degrees"):
        k = 180.0 / math.pi if name == "to_degrees" else math.pi / 180.0
        pts = [180.0, 90.0, 360.0, 45.0, 1.0, 1e-5, math.pi, math.pi / 2, 2 * math.pi, 1e-270, 1e-300, 1e-310,
               MIN_SUB, MAX_SUB, MIN_NORM, MAX, MAX / k, MAX / 57.29577951308232, MAX / 0.017453292519943295,
               1e300, 1e301, 1e302, 3e306, 2.0**1000, 2.0**1023, 2.0**-1000, 2.0**-969, 1e-280]
        return nb(pts) + [-p for p in nb(pts)]
    if name == "atan":
        return nb([0.4375, 0.6875, 1.1875, 2.4375, 2.0**66, 2.0**-27, 1.0, 1e300])
    if name in ("sqrt", "cbrt"):
        return nb([4.0, 8.0, 27.0, 2.0, 0.125, MIN_NORM, MAX, MIN_SUB, 1e-320])
    return []


def sample(rng, name):
    if name in ("asinh", "acosh", "atanh"):
        gens = [lambda: rng.uniform(-3, 3), lambda: math.exp(rng.uniform(-30, 30)) * rng.choice((-1, 1)),
                lambda: 1 + math.exp(rng.uniform(-36, 3)), lambda: rng.uniform(-1, 1),
                lambda: 1 - math.exp(rng.uniform(-36, -0.1))]
    elif name in ("to_radians", "to_degrees"):
        gens = [lambda: rng.uniform(-720, 720), lambda: math.exp(rng.uniform(-745, 709)) * rng.choice((-1, 1)),
                lambda: rng.uniform(-10, 10)]
    elif name in ("sin", "cos", "tan", "sin_cos", "sin_cos_cos"):
        gens = [lambda: rng.uniform(-10, 10), lambda: rng.uniform(-1e6, 1e6),
                lambda: math.exp(rng.uniform(math.log(1e6), math.log(1e300))) * rng.choice((-1, 1))]
    elif name in ("asin", "acos"):
        gens = [lambda: rng.uniform(-1, 1)]
    elif name in ("ln", "log2", "log10", "sqrt", "cbrt"):
        gens = [lambda: math.exp(rng.uniform(-700, 700)), lambda: rng.uniform(0.5, 2.0)]
    elif name == "ln_1p":
        gens = [lambda: rng.uniform(-0.9, 5.0), lambda: rng.uniform(-1e-5, 1e-5)]
    elif name in ("exp", "exp2", "expm1"):
        gens = [lambda: rng.uniform(-40, 40), lambda: rng.uniform(-745, 710), lambda: rng.uniform(-1e-4, 1e-4)]
    elif name in ("sinh", "cosh", "tanh"):
        gens = [lambda: rng.uniform(-30, 30), lambda: rng.uniform(-710, 710), lambda: rng.uniform(-1e-3, 1e-3)]
    else:
        gens = [lambda: rng.uniform(-100, 100), lambda: math.exp(rng.uniform(-30, 30)) * rng.choice((-1, 1))]
    return [rng.choice(gens)() for _ in range(80)]


def binary_inputs(rng, name):
    sp = [0.0, -0.0, 1.0, -1.0, MIN_SUB, -MIN_SUB, MAX, -MAX, MIN_NORM, math.inf, -math.inf,
          val(NAN), val(NANS[1]), 3.0, -3.0, 0.5]
    pairs = [(a, b) for a in sp for b in sp]
    pairs += [(rng.uniform(-10, 10), rng.uniform(-10, 10)) for _ in range(150)]
    wide = lambda: math.exp(rng.uniform(-700, 700)) * rng.choice((-1, 1))
    if name == "hypot":
        pairs += [(wide(), wide()) for _ in range(150)]
        pairs += [(3e200, 4e200), (3e-200, 4e-200), (MAX, MAX), (MIN_SUB, MIN_SUB), (1e300, 1e-300), (3.0, 4.0)]
    if name == "atan2":
        w = lambda: math.exp(rng.uniform(-40, 40)) * rng.choice((-1, 1))
        pairs += [(w(), w()) for _ in range(150)]
        pairs += [(1e300, 1e-300), (1e-300, 1e300), (1e-320, 1e-320)]
    if name == "log":
        bases = [2.0, 10.0, 0.5, 0.1, 3.0, math.e, 1 + 2.0**-52, 1 - 2.0**-53, 1 + 2.0**-30, 1e-300, 1e300,
                 MAX, MIN_SUB, MIN_NORM, 1.5, 0.9999999999999999, 7.0, 16.0, 1000.0, 0.25]
        xs = [0.5, 0.25, 1.0, 2.0, 8.0, 100.0, 0.001, 1 + 2.0**-52, 1 - 2.0**-53, MAX, MIN_SUB, MIN_NORM,
              1e-300, 1e300, 3.0, 16.0, 1024.0, 0.1, 10.0, math.e]
        pairs += [(x, b) for x in xs for b in bases]
        pairs += [(b ** k, b) for b in (3.0, 5.0, 7.0, 0.5, 0.1, 12.0) for k in range(-8, 9)]
        pairs += [(math.exp(rng.uniform(-700, 700)), math.exp(rng.uniform(-30, 30))) for _ in range(250)]
        pairs += [(rng.uniform(0.01, 100), 1 + math.exp(rng.uniform(-36, -3))) for _ in range(100)]
    if name in ("fmod", "remainder"):
        e = 2.0**-52
        pairs += [(7.0, 2.0), (-7.0, 2.0), (7.0, -2.0), (-7.0, -2.0), (5.0, 2.0), (-5.0, 2.0), (5.0, -2.0),
                  (6.0, 4.0), (10.0, 4.0), (2.5, 1.0), (3.5, 1.0), (1.5, 1.0), (0.5, 1.0), (-0.5, 1.0)]
        for k in range(-12, 13):  # ties and their neighbors, in both directions
            t = (k + 0.5) * 3.0
            for a in (t, math.nextafter(t, math.inf), math.nextafter(t, -math.inf)):
                pairs += [(a, 3.0), (a, -3.0)]
        pairs += [(2.0**60 + 2.0**8, 3.0), (-(2.0**80), 7.0), (1e22, 3.0), (1e300, 7.0), (1e300, 1e-5),
                  (MAX, MIN_SUB), (-MAX, MIN_SUB), (MAX, MIN_NORM), (MAX, 3.0), (MAX, 1.0), (MAX, MAX / 2),
                  (MAX, math.nextafter(MAX, 0.0)), (MAX / 2, MAX), (MAX, -MIN_SUB), (MIN_SUB, MAX),
                  (MIN_SUB * 3, MIN_SUB * 2), (MIN_SUB * 7, MIN_SUB * 2), (MAX_SUB, MIN_SUB), (MAX_SUB, MIN_NORM),
                  (MIN_NORM, MAX_SUB), (1.0, 1.0 + e), (1.0 + e, 1.0), (1.0, 1.0 - e / 2), (2.0**1023, 3.0),
                  (2.0**-1022, 2.0**-1074 * 3), (5.0, math.inf), (-5.0, -math.inf), (-0.0, 3.0)]
        for _ in range(250):
            a = rng.choice((-1, 1)) * math.exp(rng.uniform(-745, 709))
            b = rng.choice((-1, 1)) * math.exp(rng.uniform(-745, 709))
            pairs.append((a, b))
            pairs.append((a, a * rng.uniform(0.3, 3.0)))
            m = rng.randint(1, 40)
            pairs.append((m * b + b * rng.choice((0.5, 0.25, -0.5, 0.0)), b))
    return pairs


def fma_inputs(rng):
    e = 2.0**-52
    rows = [(1 + e, 1 - e, -1.0), (1 + 2.0**-27, 1 - 2.0**-27, -1.0), (0.1, 10.0, -1.0),
            (1e308, 10.0, -1e308), (MIN_SUB, 0.5, MIN_SUB), (MIN_SUB, 0.5, 0.0), (MAX, 2.0, -MAX),
            (math.inf, 0.0, 1.0), (0.0, math.inf, math.nan), (math.inf, 1.0, -math.inf),
            (-0.0, 1.0, -0.0), (0.0, -1.0, 0.0), (3.0, 5.0, val(NANS[1]))]
    for _ in range(200):
        a, b = rng.uniform(0.5, 2.0), rng.uniform(0.5, 2.0)
        rows.append((a, b, -(a * b) + rng.choice((0, 2.0**-53, -2.0**-53, 2.0**-60))))
    return rows


def scaling_rows(rng):
    xs = [v for v in specials() if v == v]
    xs += [math.ldexp(rng.uniform(1, 2) * rng.choice((-1, 1)), rng.randint(-1074, 1023)) for _ in range(120)]
    xs += [val(rng.getrandbits(63) | (rng.getrandbits(1) << 63)) for _ in range(40)]
    xs = [x for x in xs if x == x]
    out = [("frexp", (bits(x),)) for x in xs] + [("frexp_exp", (bits(x),)) for x in xs]
    out += [("frexp", (n,)) for n in NANS] + [("frexp_exp", (n,)) for n in NANS]
    ns = [0, 1, -1, 52, 53, 54, 1023, 1024, 1025, -1022, -1023, -1074, -1075, -1076, -1077, 2046, -2046,
          2098, -2098, 2**31, -(2**31), 2**62, -(2**62), 2**63 - 1, -(2**63), 2**63 - 2, -(2**63) + 1]
    for x in xs[:150]:
        for n in rng.sample(ns, 6) + [rng.randint(-2200, 2200)]:
            out.append(("ldexp", (bits(x), n & MASK64)))
    # every encoded exponent class and halfway cases at the subnormal boundary
    for e in range(-1074, 1024, 13):
        for frac in (1.0, 1.5, 1 + 2.0**-52, 2 - 2.0**-52, rng.uniform(1, 2)):
            x = math.ldexp(frac, e)
            for n in (-1, 1, -1022 - e, -1074 - e, -1075 - e, -1076 - e, 1023 - e, 1024 - e):
                out.append(("ldexp", (bits(x), n & MASK64)))
    for k in range(-1080, -1060):
        for m in (1, 3, 2**52 - 1, 2**52, 2**52 + 1, 2**53 - 1):
            x = float(m)
            out.append(("ldexp", (bits(x), (k) & MASK64)))
            out.append(("ldexp", (bits(-x), (k) & MASK64)))
    out.append(("ldexp", (bits(MIN_SUB), 1)))
    out.append(("ldexp", (bits(MIN_SUB), 2**63 - 1 & MASK64)))
    out.append(("ldexp", (bits(MAX), (-(2**63)) & MASK64)))
    return out


def rows():
    rng = random.Random(SEED)
    out = scaling_rows(random.Random(SEED + 1))
    for name in PREDICATES + EXACT_UNARY:
        for x in specials() + [rng.uniform(-100, 100) for _ in range(40)]:
            out.append((name, (bits(x),)))
    ties = [v + 0.5 for v in range(-6, 7)] + [0.49999999999999994, 4503599627370496.5, 2.0**52 - 0.5,
                                              2.0**52 + 1, 2.0**53 - 1, 2.0**53 + 2, 2.0**51 + 0.5, 2.0**50 + 0.25]
    for x in nb(ties) + nb([-t for t in ties]):
        for name in ("round", "trunc", "floor", "ceil", "round_ties_even"):
            out.append((name, (bits(x),)))
    chain = [0.0, -0.0, MIN_SUB, -MIN_SUB, MAX_SUB, MIN_NORM, MAX, -MAX, 1.0, -1.0, math.inf, -math.inf]
    for x in nb(chain):
        for name in ("next_up", "next_down"):
            out.append((name, (bits(x),)))
    for name in MPFR_UNARY:
        for x in specials() + domain_points(name) + sample(rng, name):
            out.append((name, (bits(x),)))
    for name in BINARY:
        out += [(name, (bits(a), bits(b))) for a, b in binary_inputs(rng, name)]
    out += [("mul_add", (bits(a), bits(b), bits(c))) for a, b, c in fma_inputs(rng)]
    vals = [0.0, -0.0, 1.0, -1.0, 5.0, math.inf, -math.inf, math.nan, 2.0]
    out += [("clamp", (bits(a), bits(b), bits(c))) for a in vals for b in vals for c in vals]
    seen, uniq = set(), []
    for r in out:
        if r not in seen:
            seen.add(r)
            uniq.append(r)
    return uniq


def render(precision_check=False):
    lines = ["# trout std::math reference vectors v1: fn arg_bits... expected_bits (see generate.py)\n"]
    for name, args in rows():
        exp = reference(name, args)
        if precision_check and name in MPFR_UNARY and val(args[0]) == val(args[0]):
            wide = mpfr(MPFR_UNARY[name], val(args[0]), ctx=WIDE)
            assert abs(bits(wide) - exp) <= 1 or canon(wide) == exp, f"unstable reference {name} {args}"
        lines.append(f"{name} " + " ".join(f"{a:016x}" for a in args) + f" {exp:016x}\n")
    for name, v in CONSTANTS.items():
        lines.append(f"{name} {NAN if v is None else bits(v):016x}\n")
    return "".join(lines)


def main():
    text = render("--precision" in sys.argv)
    if "--check" in sys.argv:
        if OUT.read_text() != text:
            print("vectors.txt is stale", file=sys.stderr)
            return 1
    else:
        OUT.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
