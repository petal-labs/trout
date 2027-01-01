"""Contract tests for project namespace queries and editor overlays using the built CLI."""
import json
import os
import shutil
import subprocess
import tempfile
from collections import defaultdict
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import url2pathname

from test_protocols import BINARY, CLI, position, server

MAIN = """use api::{First as A, Second as B, transmit as call}
use left as l
use right as r
fn first(x: A) -> i64 { x.n }
fn second(x: B) -> i64 { x.n }
fn main() -> i64 { call(l::send(r::send(1))) }
"""
LEFT = """pub struct Client { pub n: i64 }
pub fn accepted(x: i64) -> bool { x >= 0 }
pub fn send(x: i64) -> i64 req accepted(x) { x }
fn hidden() {}
pub spec Service { pub fn run(self) -> i64 }
impl Service for Client { pub fn run(self) -> i64 { self.n } }
"""
API = "pub use left::{Client as First, Client as Second, send as transmit}\n"


def check(root):
    files = {"main.tr": MAIN, "left.tr": LEFT, "right.tr": "pub struct Client { pub n: i64 }\npub fn send(x: i64) -> i64 { x + 1 }",
             "trout.toml": '[package]\nname="demo"\nentry="main.tr"\n', "api.tr": API}
    for name, src in files.items():
        (root / name).write_bytes(src.encode("utf-8"))
    manifest = root / "trout.toml"

    def query(op, *args, error=None):
        cmd = [CLI, "query", op, *args, "--manifest", manifest, "--json"]
        result = subprocess.run(cmd, capture_output=True, text=True)
        if error:
            assert result.returncode == 1 and result.stderr.startswith(error) and not result.stdout, result
            return
        assert result.returncode == 0, result
        payload = json.loads(result.stdout)
        assert sorted(payload) == ["results", "schema_version"] and payload["schema_version"] == 1
        return payload["results"]

    modules = query("modules", "--module", "demo")
    assert [m["public_path"] for m in modules] == ["demo::api", "demo::left", "demo::right"]
    surface = query("surface", "--module", "demo::api")
    first, second, transmit = surface
    assert [s["public_path"].split("::")[-1] for s in surface] == ["First", "Second", "transmit"]
    assert first["declaration_id"] == second["declaration_id"] != transmit["declaration_id"]
    assert first["canonical_owner"] == "demo::left" and first["kind"] == "struct"
    assert first["visibility"] == "public" and first["definition"]["start"] == 0
    assert transmit["contracts"][0]["references"] and transmit["contracts"][0]["text"] == "req accepted(x)"
    assert query("declaration", "--symbol", "demo::api::First") == [first]
    assert query("declaration", "--symbol", "demo::left::hidden") == []
    assert query("surface", "--module", "demo::missing") == []
    query("declaration", "--symbol", "Client", error="Q0402: ambiguous selector")
    query("declaration", "--symbol", "demo::::Client", error="Q0401: invalid selector")
    impl, = query("implementations", "--symbol", "demo::left::Service")
    assert len(impl["locations"]) == 1 and LEFT[impl["locations"][0]["start"]:].startswith("impl Service")
    method, = query("implementations", "--symbol", "demo::left::Service::run")
    assert len(method["locations"]) == 1 and LEFT[method["locations"][0]["start"]:].startswith("pub fn run")
    refs, = query("references", "--symbol", "demo::left::send")
    assert all(not loc["file"].endswith("right.tr") for loc in refs["locations"])
    assert any(loc["file"].endswith("main.tr") for loc in refs["locations"])
    with server(root, "mcp", defaultdict(list)) as client:
        assert client.tool("namespace", manifest=str(manifest), query="surface", module="demo::api")["results"] == surface
        assert client.tool("surface", manifest=str(manifest), module="demo::api")["results"] == surface
        hit, = client.tool("definition", manifest=str(manifest), symbol="demo::api::First")
        assert Path(hit["file"]).samefile(root / "left.tr")
    main = {"uri": (root / "main.tr").as_uri()}
    left = {"uri": (root / "left.tr").as_uri()}
    def edits_by_file(changes):
        return {Path(url2pathname(urlsplit(uri).path)).resolve(): edits for uri, edits in changes.items()}

    def at(doc, src, word):
        return dict(textDocument=doc, position=position(src, word))
    with server(root, "lsp", defaultdict(list)) as client:
        client.notify("textDocument/didOpen", {"textDocument": dict(main, text=MAIN, version=1)})
        client.diagnostics()
        pos = at(main, MAIN, "call(l")
        hit = client.request("textDocument/definition", pos)
        assert Path(url2pathname(urlsplit(hit["uri"]).path)).samefile(root / "left.tr"), hit
        hover = client.request("textDocument/hover", pos)
        assert "demo::left::send" in hover["contents"]["value"]
        changes = client.request("textDocument/rename", dict(pos, newName="emit"))["changes"]
        assert {p: len(edits) for p, edits in edits_by_file(changes).items()} == {root / "main.tr": 2}, changes
        for label in ("A", "B"):
            alias = at(main, MAIN, label + ")")
            definition = client.request("textDocument/definition", alias)
            assert Path(url2pathname(urlsplit(definition["uri"]).path)).samefile(root / "left.tr")
            edits = client.request("textDocument/rename", dict(alias, newName="LocalClient"))["changes"]
            edits = edits_by_file(edits)
            assert list(edits) == [root / "main.tr"]
            starts = [edit["range"]["start"] for edit in edits[root / "main.tr"]]
            assert len(starts) == 2 and all(MAIN.splitlines()[p["line"]][p["character"]] == label for p in starts)
        changes = client.request("textDocument/rename", dict(at(left, LEFT, "send(x"), newName="emit"))["changes"]
        changes = edits_by_file(changes)
        assert root / "right.tr" not in changes
        assert len(changes[root / "main.tr"]) == 1, changes
        candidates = client.request("textDocument/completion", at(main, MAIN, "send(r"))
        assert "send" in [c["label"] for c in candidates] and "hidden" not in [c["label"] for c in candidates], candidates
        stats = lambda: client.request("trout/namespaceStats", {})["parsed_units"]
        before = stats()
        edited = MAIN.replace("send(1)", "send(2)")
        client.notify("textDocument/didChange", dict(textDocument=dict(main, version=2), contentChanges=[{"text": edited}]))
        client.diagnostics()
        assert client.request("textDocument/definition", pos) == hit
        assert stats() - before == 1
        incomplete = edited.replace("l::send(r::send(2))", "l::")
        client.notify("textDocument/didChange", dict(textDocument=dict(main, version=3), contentChanges=[{"text": incomplete}]))
        client.diagnostics()
        candidates = client.request("textDocument/completion", at(main, incomplete, ") }"))
        assert "send" in [c["label"] for c in candidates] and "hidden" not in [c["label"] for c in candidates], candidates


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        try:
            os.link(CLI, root / BINARY)
        except OSError:
            shutil.copy2(CLI, root / BINARY)
        check(root)
    print("Namespace queries, MCP identity, navigation and unsaved edits passed")
