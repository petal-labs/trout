"""Check the official toml-test v2.2.0 TOML 1.0 manifest against both readers.

v1.0.0.jsonl contains every .toml listed in tests/files-toml-1.0.0 at
https://github.com/toml-lang/toml-test/tree/ce08da1ddb075d1c7596d663c7fcba9a2ae02c5c
and its expected typed JSON when valid. UTF-8 input is stored verbatim as a
JSON string (including CRLF). Invalid UTF-8 is stored as base64. See LICENSE.
"""
import base64
import datetime
import json
import math
from pathlib import Path
import subprocess
import sys
import tomllib


def typed(value):
    """Use explicit tags so bool, int, float, and temporal kinds stay distinct."""
    if isinstance(value, list):
        return [typed(v) for v in value]
    if isinstance(value, dict):
        return {key: typed(v) for key, v in value.items()}
    if isinstance(value, datetime.datetime):
        return ("datetime" if value.tzinfo is not None else "datetime-local", value)
    if isinstance(value, float) and math.isnan(value):
        return ("float", "nan")
    tags = {str: "string", int: "integer", bool: "bool", float: "float",
            datetime.date: "date-local", datetime.time: "time-local"}
    return (tags[type(value)], value)


def reference(value):
    if isinstance(value, list):
        return [reference(v) for v in value]
    if set(value) != {"type", "value"} or not isinstance(value["type"], str):
        return {key: reference(v) for key, v in value.items()}
    kind, s = value["type"], value["value"]
    conversions = {
        "string": str, "integer": int, "bool": lambda s: s == "true",
        "float": float, "date-local": datetime.date.fromisoformat,
        "time-local": datetime.time.fromisoformat,
        "datetime-local": datetime.datetime.fromisoformat,
        "datetime": datetime.datetime.fromisoformat,
    }
    return typed(conversions[kind](s.replace("Z", "+00:00") if kind == "datetime" else s))


def check(binary, case):
    name = case["name"]
    source = (case["input"].encode() if "input" in case
              else base64.b64decode(case["base64"], validate=True))
    run = subprocess.run([binary], input=source, capture_output=True, timeout=15)
    if "expected" not in case:
        # Invalid UTF-8 fails at the Str boundary, other TOML errors in parse.
        assert run.returncode in (1, 2), (name, binary, run)
        return
    assert run.returncode == 0, (name, binary, run)
    value = typed(tomllib.loads(run.stdout.decode()))
    assert value == reference(case["expected"]), (name, binary, value, case["expected"])
    return run.stdout


if __name__ == "__main__":
    cases = Path(__file__).with_name("v1.0.0.jsonl").read_text().splitlines()
    for line in cases:
        case = json.loads(line)
        results = [check(binary, case) for binary in sys.argv[1:]]
        assert all(out == results[0] for out in results), case["name"]
