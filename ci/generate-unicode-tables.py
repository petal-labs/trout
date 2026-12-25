#!/usr/bin/env python3
"""Regenerate Trout's Unicode 17.0.0 data using only the Python standard library.

Download https://www.unicode.org/Public/17.0.0/ucd/UCD.zip and run
python3 ci/generate-unicode-tables.py path/to/UCD.zip [--check].
The runtime uses the checked-in Trout tables and needs neither Python nor UCD.zip.
"""
import argparse
from array import array
from hashlib import sha256
from itertools import groupby
from pathlib import Path
from zipfile import ZipFile

VERSION = "17.0.0"
UCD_SHA256 = "2066d1909b2ea93916ce092da1c0ee4808ea3ef8407c94b4f14f5b7eb263d28e"
ROOT = Path(__file__).resolve().parents[1]
SCALARS = 0x110000

# UnicodeData supplies General_Category, PropList supplies White_Space,
# and DerivedCoreProperties supplies the contributory case/alphabetic flags.
FLAGS = {name: 1 << i for i, name in enumerate((
    "Alphabetic", "Numeric", "White_Space", "Control", "Punctuation", "Uppercase",
    "Lowercase", "Cased", "Case_Ignorable", "Wide", "Zero_Width",
    "Emoji_Presentation", "Extended_Pictographic", "Emoji", "Printable",
))}
GCB = {name: i for i, name in enumerate((
    "Other", "CR", "LF", "Control", "Extend", "ZWJ", "Regional_Indicator",
    "Prepend", "SpacingMark", "L", "V", "T", "LV", "LVT",
))}
INCB = {"None": 0, "Consonant": 1, "Extend": 2, "Linker": 3}
GCB_SHIFT = 15
INCB_SHIFT = 19


def records(ucd, filename):
    for line in ucd.read(filename).decode().splitlines():
        line = line.partition("#")[0].strip()
        if line:
            yield [field.strip() for field in line.split(";")]


def interval(field):
    points = field.split("..")
    return int(points[0], 16), int(points[-1], 16) + 1


def sequence(field):
    return tuple(int(cp, 16) for cp in field.split())


def word(n):
    # Four printable six-bit digits. Escaping the ASCII backslash in Trout
    # source leaves exactly four bytes in the runtime's immutable string.
    assert 0 <= n < 1 << 24
    return "".join(chr(48 + ((n >> shift) & 63)) for shift in (18, 12, 6, 0))


def literal(value):
    return '"' + value.replace("\\", "\\\\") + '"'


def packed_ranges(values):
    # Sorted change points. A lookup chooses the last start <= its scalar.
    out = []
    index = 0
    for value, group in groupby(values):
        out.extend((word(index), word(value)))
        index += sum(1 for _ in group)
    return "".join(out)


def build(ucd):
    props = array("I", [0]) * SCALARS
    lower, upper, fold = {}, {}, {}

    def mark(lo, hi, bits):
        if bits:
            for cp in range(lo, hi):
                props[cp] |= bits

    for row in records(ucd, "UnicodeData.txt"):
        cp = int(row[0], 16)
        if row[1].endswith(", First>"):
            first = cp
            continue
        lo = first if row[1].endswith(", Last>") else cp
        cat = row[2]
        flags = FLAGS["Printable"] if cat[0] in "LMNPS" or cp == 32 else 0
        if cat.startswith("N"):
            flags |= FLAGS["Numeric"]
        if cat.startswith("P"):
            flags |= FLAGS["Punctuation"]
        if cat == "Cc":
            flags |= FLAGS["Control"]
        if cat.startswith("M") or cat in ("Cc", "Cf"):
            flags |= FLAGS["Zero_Width"]
        mark(lo, cp + 1, flags)
        if row[12]:
            upper[cp] = sequence(row[12])
        if row[13]:
            lower[cp] = sequence(row[13])

    for filename in ("PropList.txt", "DerivedCoreProperties.txt", "emoji/emoji-data.txt"):
        for bounds, prop, *values in records(ucd, filename):
            if prop == "InCB":
                bits = INCB[values[0]] << INCB_SHIFT
            elif prop == "Default_Ignorable_Code_Point":
                bits = FLAGS["Zero_Width"]
            else:
                bits = FLAGS.get(prop, 0)
            mark(*interval(bounds), bits)

    for bounds, value in records(ucd, "EastAsianWidth.txt"):
        if value in ("W", "F"):
            mark(*interval(bounds), FLAGS["Wide"])
    for bounds, value in records(ucd, "auxiliary/GraphemeBreakProperty.txt"):
        bits = GCB[value] << GCB_SHIFT
        if value in ("V", "T"):  # conjoining Hangul jamo
            bits |= FLAGS["Zero_Width"]
        mark(*interval(bounds), bits)
    for cp, lo, _, up, condition, *_ in records(ucd, "SpecialCasing.txt"):
        if not condition:  # Locale-neutral Final_Sigma is handled using string context.
            lower[int(cp, 16)] = sequence(lo)
            upper[int(cp, 16)] = sequence(up)
    for cp, status, mapped, *_ in records(ucd, "CaseFolding.txt"):
        if status in ("C", "F"):
            fold[int(cp, 16)] = sequence(mapped)

    expansions = {}

    def mappings(table):
        values = array("I", [0]) * SCALARS
        for cp, mapped in table.items():
            if len(mapped) == 1:
                delta = mapped[0] - cp
                # An even tag contains a zigzag-encoded signed scalar delta.
                values[cp] = 2 * (2 * delta if delta >= 0 else -2 * delta - 1)
            else:
                assert 2 <= len(mapped) <= 3
                values[cp] = 2 * expansions.setdefault(mapped, len(expansions)) + 1
        return packed_ranges(values)

    tables = {"properties": packed_ranges(props), "lower": mappings(lower),
              "upper": mappings(upper), "fold": mappings(fold)}
    tables["expansions"] = "".join(
        word(cp) for mapping in expansions for cp in (*mapping, *((0,) * (3 - len(mapping))))
    )
    constants = {name.upper(): bit for name, bit in FLAGS.items()}
    constants.update({f"GCB_{name.upper()}": v for name, v in GCB.items()})
    constants.update({f"INCB_{name.upper()}": v for name, v in INCB.items()})
    constants.update({"GCB_SHIFT": GCB_SHIFT, "INCB_SHIFT": INCB_SHIFT})
    header = f"// Generated from Unicode {VERSION} by ci/generate-unicode-tables.py.\n"
    header += "// Unicode data © Unicode, Inc.; see std/unicode/LICENSE.txt.\n"
    sections = [f'pub fn version() -> Str {{\n    "{VERSION}"\n}}']
    sections.extend(f"pub const {name}: i64 = {value}" for name, value in constants.items())
    sections.extend(f"pub fn {name}() -> Str {{\n    {literal(data)}\n}}" for name, data in tables.items())
    return header + "\n\n".join(sections) + "\n"


def break_test_data(ucd):
    # A scalar's bit 21 is set if a boundary precedes it. A reserved value
    # separates rows, allowing control characters including NUL to be tested.
    out = []
    for row in records(ucd, "auxiliary/GraphemeBreakTest.txt"):
        tokens = row[0].split()
        assert tokens[0] == tokens[-1] == "÷"
        for boundary, cp in zip(tokens[:-1:2], tokens[1::2]):
            out.append(word(int(cp, 16) | ((boundary == "÷") << 21)))
        out.append(word(0xFFFFFF))
    return "".join(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if sha256(args.archive.read_bytes()).hexdigest() != UCD_SHA256:
        parser.error(f"expected the official Unicode {VERSION} UCD.zip ({UCD_SHA256})")
    with ZipFile(args.archive) as ucd:
        outputs = {
            ROOT / "std/unicode/tables.tr": build(ucd),
            ROOT / "crates/trout-cli/tests/fixtures/unicode-graphemes.txt": break_test_data(ucd) + "\n",
        }
    for path, data in outputs.items():
        if args.check:
            if path.read_text() != data:
                parser.error(f"outdated generated file {path}")
        else:
            path.write_text(data)


if __name__ == "__main__":
    main()
