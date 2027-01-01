#!/usr/bin/env python3
"""Generate #391's namespace corpus or run its pre-cutover correctness controls."""

import argparse
import hashlib
import json
import os
import platform
import subprocess
import tempfile
from pathlib import Path

if __package__:
    from .run import sha256_file
else:
    from run import sha256_file


def manifest(name):
    return f'[package]\nname = "{name}"\nversion = "0.1.0"\nentry = "src/main.tr"\n'


def main_function(lines):
    body = "\n".join("    " + line for line in lines)
    return f"fn main() -> i64 ! IO {{\n{body}\n    0\n}}\n"


def response_module(kind, flat, public_fields):
    client = kind.title() + "Client" if flat else "Client"
    encode = kind + "_encode" if flat else "encode"
    if kind == "json":
        answer, fields, literal, read = 42, "value: i64,", "value: 7", "self.value"
    else:
        answer = 43
        fields = "padding: i64,\n    value: i64,"
        literal = "padding: 2, value: 9"
        read = "self.padding + self.value"
    if public_fields:
        fields = fields.replace("value:", "pub value:").replace("padding:", "pub padding:")
    return f"""pub fn {encode}(x: i64) -> i64
  req x == 41
  ens ret == {answer}
{{
    x + {answer - 41}
}}

pub struct {client} {{
    {fields}
}}

impl {client} {{
    pub fn new() -> {client} {{
        {client} {{ {literal} }}
    }}

    pub fn read(self) -> i64
      ens ret == {read}
    {{
        {read}
    }}
}}
"""


def responses(order, flat, prefix="", public_fields=True):
    lines = []
    for kind in ("json", "html"):
        encode = kind + "_encode" if flat else kind + "::encode"
        lines.append(f"println({encode}(41))")
    for kind in ("json", "html"):
        client = kind.title() + "Client" if flat else kind + "::Client"
        lines += [f"let {kind}_client = {client}::new()", f"println({kind}_client.read())"]
    entry = main_function(lines)
    if flat:
        return {"main.tr": "\n".join(response_module(k, True, public_fields) for k in order) + "\n" + entry}
    imports = "".join(f"use {prefix}response::{k} as {k}\n" for k in order)
    return {
        "src/main.tr": imports + "\n" + entry,
        **{f"src/response/{k}.tr": response_module(k, False, public_fields) for k in order},
    }


def corpus(public_fields=True):
    """Yield (name, lane, source tree, ordered CLI inputs, expected stdout or diagnostic)."""
    output = {"stdout": "42\n43\n7\n11\n"}
    def resolved(package):
        proofs = sorted(f"pkg__{package}__response__{kind}__{member}"
                        for kind in ("html", "json") for member in ("encode", "Client::read"))
        return {**output, "proven": proofs}

    for order in (("json", "html"), ("html", "json")):
        suffix = "-".join(order)
        proofs = ["json_encode", "html_encode", "JsonClient::read", "HtmlClient::read"]
        yield "flat-" + suffix, "control", responses(order, True, public_fields=public_fields), ["main.tr"], {**output, "proven": proofs}
        files = responses(order, False, public_fields=public_fields)
        files["trout.toml"] = manifest("responses")
        yield "app-" + suffix, "conformance", files, ["trout.toml"], resolved("responses")
        # Swap the actual input files too, independently of filesystem iteration order.
        inputs = ["src/main.tr", *(f"src/response/{k}.tr" for k in order)]
        yield "loose-" + suffix, "conformance", files, inputs, resolved("7x3c6c6f6f73653e")
        consumer = responses(order, False, prefix="web::", public_fields=public_fields)
        consumer_entry = consumer.pop("src/main.tr")
        workspace = {
            "trout.toml": '[workspace]\nmembers = ["apps/demo", "libs/web"]\n',
            "apps/demo/trout.toml": manifest("demo") + '\n[dependencies]\nweb = { path = "../../libs/web" }\n',
            "apps/demo/src/main.tr": consumer_entry,
            "libs/web/trout.toml": manifest("web"),
            "libs/web/src/main.tr": "// Package root. Exported declarations live in response/.\n",
            **{"libs/web/" + path: source for path, source in consumer.items()},
        }
        yield "workspace-" + suffix, "conformance", workspace, ["apps/demo/trout.toml"], resolved("web")

    free = "fn encode(x: i64) -> i64 {\n    x\n}\n\n"
    for qualifier, lane in [("", "control"), ("jsno::", "conformance")]:
        source = free + main_function([f"println({qualifier}encode(41))"])
        expected = {"diagnostic": "jsno"} if qualifier else {"stdout": "41\n"}
        yield f"qualifier-{lane}", lane, {"main.tr": source}, ["main.tr"], expected

    for name, lane in [("Crate", "control"), ("Box", "conformance")]:
        source = f"""struct {name}[T] {{
    items: i64,
    last: T,
}}

fn keep(b: {name}[i64]) -> {name}[i64] {{
    b
}}

fn bump(b: {name}[i64]) -> i64 {{
    b.items + 1
}}

""" + main_function([f"let b = {name} {{ items: 41, last: 0 }}", "println(bump(keep(b)))"])
        yield f"box-{lane}", lane, {"main.tr": source}, ["main.tr"], {"stdout": "42\n"}

    view = {"view.tr": "pub fn view_count() -> i64 {\n    5\n}\n"}
    entry = "use view\n\n" + main_function(["println(view::view_count())"])
    for lane in ("control", "conformance"):
        inputs = ["main.tr", "view.tr"] if lane == "control" else ["main.tr"]
        yield "sibling-" + lane, lane, {"main.tr": entry, **view}, inputs, {"stdout": "5\n"}
    yield "missing", "conformance", {"main.tr": entry}, ["main.tr"], {"diagnostic": "view"}

    diamond = {
        "main.tr": "use left\nuse right\n\n" + main_function(["println(left::a() + right::b())"]),
        "left.tr": "use leaf\n\npub fn a() -> i64 {\n    leaf::value()\n}\n",
        "right.tr": "use leaf\n\npub fn b() -> i64 {\n    leaf::value()\n}\n",
        "leaf.tr": "pub fn value() -> i64 {\n    3\n}\n",
    }
    yield "diamond", "conformance", diamond, ["main.tr"], {"stdout": "6\n"}
    cycle = {**diamond, "leaf.tr": "use left\n\n" + diamond["leaf.tr"]}
    yield "cycle", "conformance", cycle, ["main.tr"], {"diagnostic": "cycle"}


def fanout(modules, depth, seed, layouts=("flat", "nested")):
    """Ten declarations per leaf. Same calls, literals and output in both layouts."""
    for layout in layouts:
        flat = layout == "flat"
        files, imports, blocks, calls = {}, [], [], []
        expected = 0
        for i in range(modules):
            leaf = f"m_{i}"
            parts = [f"level_{n}" for n in range(depth - 1)] + [leaf]
            imports.append("use " + "::".join(parts) + "\n")
            functions = []
            for j in range(10):
                name = f"f_{j}"
                value = (seed + 31 * i + j) % 997
                declaration = name if layout == "nested" else leaf + "_" + name
                functions.append(f"pub fn {declaration}() -> i64 {{\n    {value}\n}}\n")
                callee = declaration if flat else leaf + "::" + declaration
                calls.append(f"total += {callee}()")
                expected += value
            source = "\n".join(functions)
            if flat:
                blocks.append(source)
            else:
                files["/".join(parts) + ".tr"] = source
        entry = main_function(["let mut total: i64 = 0", *calls, "println(total)"])
        files["main.tr"] = "\n".join(blocks if flat else imports) + "\n" + entry
        lane = "conformance" if layout == "nested" else "control"
        inputs = ["main.tr"]
        if layout == "unique":
            inputs.extend(sorted(p for p in files if p != "main.tr"))
        label = "unique" if layout == "unique" else lane
        yield f"fanout-{modules}-d{depth}-{label}", lane, files, inputs, {"stdout": f"{expected}\n"}


def generate(root, cases):
    root.mkdir(parents=True, exist_ok=True)
    if any(root.iterdir()):
        raise ValueError(f"fixture directory must be empty: {root}")
    index = {}
    for name, lane, files, inputs, expected in cases:
        hashes = {}
        for rel, source in sorted(files.items()):
            path = root / name / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            data = source.encode("utf-8")
            path.write_bytes(data)
            hashes[rel] = hashlib.sha256(data).hexdigest()
        index[name] = dict(lane=lane, inputs=inputs, expected=expected, sha256=hashes)
    (root / "index.json").write_bytes((json.dumps(index, indent=2, sort_keys=True) + "\n").encode())
    return index


def run_case(trout, directory, case, tool_env, target=None, backend="cranelift"):
    env = {**os.environ, **tool_env, "TROUT_CACHE_DIR": str(directory / ".cache")}
    expected = case["expected"]
    commands = [["check", "--json"]] if "diagnostic" in expected else [["check"]]
    if "stdout" in expected:
        run_args = ["--target", target, "--runtime-archive", tool_env["TROUT_RT_ARCHIVE"]] if target else ["--backend", backend]
        commands += [["verify", "--strict", "--json"], ["run", *run_args]]
    results = []
    for command in commands:
        args = [*command, *case["inputs"]]
        proc = subprocess.run([trout, *args], cwd=directory, env=env, capture_output=True, timeout=120)
        stdout = proc.stdout.decode()
        stderr = proc.stderr.decode()
        if "diagnostic" in expected:
            # Graph loading can fail before the checker emits its JSON diagnostics.
            messages = [stderr] if stderr.startswith("error:") else []
            if stdout.strip():
                messages.extend(row["message"] for row in json.loads(stdout) if row["severity"] == "error")
            ok = proc.returncode == 1 and any(expected["diagnostic"] in msg for msg in messages)
        else:
            ok = proc.returncode == 0 and (command[0] != "run" or stdout == expected["stdout"])
        if ok and command[0] == "verify" and "proven" in expected:
            reports = json.loads(stdout)["reports"]
            proven = {row["symbol"] for row in reports if row["has_obligations"] and row["status"] == "proven"}
            ok = proven.issuperset(expected["proven"])
        if not ok:
            raise ValueError(f"{directory.name} {args}: exit {proc.returncode}\n{stdout}{stderr}\nexpected {expected}")
        results.append(dict(args=args, exit_code=proc.returncode, stdout=stdout, stderr=stderr))
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="action", required=True)
    gen = subs.add_parser("generate")
    gen.add_argument("out", type=Path)
    gen.add_argument("--modules", type=int, choices=(1, 10, 100, 1000))
    gen.add_argument("--depth", type=int, default=1, choices=(1, 4, 16))
    gen.add_argument("--seed", type=int, default=391)
    smoke = subs.add_parser("smoke")
    smoke.add_argument("--trout-bin", required=True, type=Path)
    smoke.add_argument("--rt", required=True, type=Path, help="matching target runtime archive")
    smoke.add_argument("--backend", choices=("cranelift", "llvm"), default="cranelift")
    smoke.add_argument("--target", choices=("wasm32-wasip1", "wasm32-unknown-unknown"))
    smoke.add_argument("--std", required=True, type=Path, help="matching toolchain std directory")
    smoke.add_argument("--lane", choices=("control", "conformance"), default="control")
    smoke.add_argument("--case", help="run one named case from the selected lane")
    args = parser.parse_args()
    if args.action == "generate":
        cases = fanout(args.modules, args.depth, args.seed) if args.modules else corpus()
        generate(args.out, cases)
    else:
        trout = args.trout_bin.resolve(strict=True)
        rt = args.rt.resolve(strict=True)
        std = args.std.resolve(strict=True)
        std_hashes = {p.relative_to(std).as_posix(): sha256_file(p) for p in sorted(std.rglob("*.tr"))}
        if not std_hashes:
            parser.error("std directory contains no Trout modules")
        tool_env = {"TROUT_STD_PATH": str(std), "TROUT_RT_ARCHIVE": str(rt)}
        meta = {
            "schema_version": 1,
            "system": platform.system(),
            "machine": platform.machine(),
            "trout_sha256": sha256_file(trout),
            "rt_sha256": sha256_file(rt),
            "std_sha256": hashlib.sha256(json.dumps(std_hashes, sort_keys=True).encode()).hexdigest(),
            "version": subprocess.check_output([trout, "--version"], text=True).strip(),
            "lane": args.lane,
            "target": args.target or "native",
            "backend": "llvm" if args.target else args.backend,
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            index = generate(root, corpus())
            if args.case and (args.case not in index or index[args.case]["lane"] != args.lane):
                parser.error(f"{args.case!r} is not in the {args.lane} lane")
            report = {}
            for name, case in index.items():
                if case["lane"] == args.lane and (not args.case or args.case == name):
                    report[name] = dict(**case, results=run_case(trout, root / name, case, tool_env, args.target, args.backend))
            print(json.dumps({"meta": meta, "cases": report}, indent=2, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        raise SystemExit(str(exc)) from exc
