"""Exercise an isolated copy of the real CLI over binary stdio on all native hosts."""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
from queue import Queue
import shutil
from statistics import median
import subprocess
import tempfile
from threading import Thread
from time import perf_counter_ns
from urllib.parse import urlsplit
from urllib.request import url2pathname

ROOT = Path(__file__).resolve().parents[1]
BINARY = "trout.exe" if os.name == "nt" else "trout"
CLI = Path(os.environ.get("TROUT_BIN", ROOT / "target/debug" / BINARY)).resolve()
LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"
SOURCE = """use math as numbers
fn main() -> i64 { let _s = "🐟🌊"; numbers::answer() }

fn gain() -> i64 ens ret == 2 { 2 }

@test
fn correct() { assert_eq(numbers::answer(), 42) }
"""
TYPE_ERROR = """fn pair[T](x:T,y:T) -> T { x }
fn bad() { let _s = "🐟🌊"; let _v = pair(1, true) }
"""
TIMEOUT = 45


def resources(pid):
    """Sample the server itself, excluding the Python driver and CLI subprocesses."""
    if os.name == "nt":
        import ctypes as c
        from ctypes import wintypes as w

        class Counters(c.Structure):
            _fields_ = [("cb", w.DWORD), ("faults", w.DWORD), ("peak", c.c_size_t),
                        ("rss", c.c_size_t), ("rest", c.c_size_t * 6)]

        kernel = c.WinDLL("kernel32", use_last_error=True)
        kernel.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
        kernel.OpenProcess.restype = w.HANDLE
        kernel.K32GetProcessMemoryInfo.argtypes = [w.HANDLE, c.POINTER(Counters), w.DWORD]
        kernel.GetProcessHandleCount.argtypes = [w.HANDLE, c.POINTER(w.DWORD)]
        kernel.CloseHandle.argtypes = [w.HANDLE]
        handle = kernel.OpenProcess(0x410, False, pid)  # QUERY_INFORMATION | VM_READ
        if not handle:
            raise c.WinError(c.get_last_error())
        try:
            counts, handles = Counters(), w.DWORD()
            counts.cb = c.sizeof(counts)
            if not kernel.K32GetProcessMemoryInfo(handle, c.byref(counts), counts.cb):
                raise c.WinError(c.get_last_error())
            if not kernel.GetProcessHandleCount(handle, c.byref(handles)):
                raise c.WinError(c.get_last_error())
            return {"working_set_kib": counts.rss // 1024, "handles": handles.value}
        finally:
            kernel.CloseHandle(handle)
    if platform.system() == "Linux":
        proc = Path("/proc") / str(pid)
        rss = (proc / "status").read_text().split("VmRSS:")[1].split()[0]
        return {"rss_kib": int(rss), "fds": len(list((proc / "fd").iterdir()))}
    rss = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)], timeout=10)
    files = subprocess.check_output(["lsof", "-nP", "-p", str(pid), "-Ff"], timeout=10)
    return {"rss_kib": int(rss), "fds": sum(v.startswith(b"f") and v[1:].isdigit()
                                          for v in files.splitlines())}


def frames(stream, lsp, queue):
    """Strict framing keeps stray stdout, broken UTF-8 and partial messages visible."""
    try:
        while line := stream.readline():
            if lsp:
                prefix = b"Content-Length: "
                assert line.startswith(prefix) and line.endswith(b"\r\n"), line
                length = int(line[len(prefix):])
                assert stream.readline() == b"\r\n" and 0 < length <= 8 * 1024 * 1024
                line = stream.read(length)
                assert len(line) == length
            else:
                assert line.endswith(b"\n")
            msg = json.loads(line.decode("utf-8"))
            assert msg["jsonrpc"] == "2.0"
            queue.put(msg)
    except Exception as exc:
        queue.put(exc)
    finally:
        queue.put(None)


class Client:
    def __init__(self, child, mode):
        self.child = child
        self.lsp = mode == "lsp"
        self.messages = Queue()
        self.serial = 0
        self.reader = Thread(target=frames, args=(child.stdout, self.lsp, self.messages), daemon=True)
        self.reader.start()

    def notify(self, method, params, **fields):
        data = dict(jsonrpc="2.0", method=method, params=params, **fields)
        body = json.dumps(data, ensure_ascii=False).encode("utf-8")
        wire = f"Content-Length: {len(body)}\r\n\r\n".encode() + body if self.lsp else body + b"\n"
        self.child.stdin.write(wire)
        self.child.stdin.flush()

    def receive(self):
        msg = self.messages.get(timeout=TIMEOUT)
        if isinstance(msg, Exception):
            raise msg
        assert msg is not None, "unexpected server EOF"
        return msg

    def request(self, method, params, error=None):
        self.serial += 1
        self.notify(method, params, id=self.serial)
        msg = self.receive()
        while msg.get("method") == "textDocument/publishDiagnostics":
            msg = self.receive()
        assert msg["id"] == self.serial, msg
        if error is not None:
            assert msg.get("error", {}).get("code") == error, msg
            return
        assert "error" not in msg, msg
        return msg["result"]

    def diagnostics(self, uri=None):
        msg = self.receive()
        assert msg["method"] == "textDocument/publishDiagnostics", msg
        if uri is not None:
            assert msg["params"]["uri"] == uri, msg
        return msg["params"]["diagnostics"]

    def tool(self, tool, **args):
        reply = self.request("tools/call", {"name": "trout_" + tool, "arguments": args})
        assert not reply["isError"], reply
        return json.loads(reply["content"][0]["text"])


@contextmanager
def server(root, mode, stats):
    start = perf_counter_ns()
    with tempfile.TemporaryFile() as log, subprocess.Popen(
        [root / BINARY, mode], cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log
    ) as child:
        try:
            client = Client(child, mode)
            params = (dict(rootUri=root.as_uri(), capabilities={}, initializationOptions={"target": LINUX})
                      if client.lsp else dict(protocolVersion="2025-03-26", capabilities={},
                                              clientInfo=dict(name="Trout 🐟", version="1")))
            reply = client.request("initialize", params)
            assert reply["serverInfo"]["name"] == "trout-" + mode
            stats[mode + "_init_us"].append((perf_counter_ns() - start) // 1000)
            client.notify("initialized" if client.lsp else "notifications/initialized", {})
            yield client
            child.stdin.close()
            assert child.wait(timeout=TIMEOUT) == 0
            client.reader.join(timeout=5)
            assert not client.reader.is_alive() and client.messages.get_nowait() is None
        except Exception:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=TIMEOUT)
            log.seek(0)
            print(log.read().decode(errors="replace"))
            raise


def alias(path):
    uri = path.as_uri().replace("/src/", "/src/./")
    if os.name == "nt":
        uri = uri.replace(path.drive, path.drive.lower(), 1).replace("/src/", "\\src\\")
    return uri.replace("file:///", "file://localhost/")


def position(source, token):
    prefix = source[:source.index(token)]
    return {"line": prefix.count("\n"), "character": len(prefix.split("\n")[-1].encode("utf-16-le")) // 2}


def exercise(root, newline, stats):
    src = root / "apps/client/src"
    src.mkdir(parents=True)
    manifest, main, helper = src.parent / "trout.toml", src / "main.tr", src / "math.tr"
    (root / "trout.toml").write_bytes(b'[workspace]\nmembers = ["apps/client"]\n')
    manifest.write_bytes(b'[package]\nname="client"\nversion="0.1.0"\nentry="src/main.tr"\n')
    helper.write_bytes(f"pub fn answer() -> i64 {{ 42 }}{newline}".encode())
    good = SOURCE.replace("\n", newline)
    bad = good + TYPE_ERROR.replace("\n", newline)
    refuted = good.replace("ret == 2", "ret == 3")
    main.write_bytes(good.encode())
    doc = {"uri": main.as_uri()}
    alt = {"uri": alias(main)}
    cursor = dict(textDocument=doc, position=position(good, "answer"))

    with server(root, "lsp", stats) as lsp:
        for i, td in enumerate([doc, alt]):
            lsp.notify("textDocument/didOpen", dict(textDocument=dict(td, languageId="trout", version=i, text=good)))
            assert lsp.diagnostics(doc["uri"]) == []
        symbols = lsp.request("workspace/symbol", {"query": "main"})
        assert len([s for s in symbols if s["name"] == "main"]) == 1, symbols
        for method in ("textDocument/documentSymbol", "textDocument/semanticTokens/full", "trout/proofStatus"):
            original = lsp.request(method, {"textDocument": doc})
            assert original and lsp.request(method, {"textDocument": alt}) == original, method
        lsp.request("textDocument/documentSymbol", {"textDocument": {"uri": main.as_uri() + "#bad"}}, error=-32602)
        definition = lsp.request("textDocument/definition", cursor)
        uri = definition["uri"]
        assert all(encoded in uri for encoded in ("%20", "%23", "%25", "%E9%9B%AA")), uri
        assert Path(url2pathname(urlsplit(uri).path)).samefile(helper), uri
        edits = lsp.request("textDocument/rename", dict(cursor, newName="reply"))["changes"]
        assert len(edits) == 2 and any(edit["range"]["start"] == cursor["position"]
                                       for changes in edits.values() for edit in changes), edits
        formatted = lsp.request("textDocument/formatting", dict(textDocument=alt, options=dict(tabSize=4, insertSpaces=True)))
        assert formatted and "🐟🌊" in formatted[0]["newText"], formatted
        assert formatted[0]["range"]["end"] == {"line": good.count("\n"), "character": 0}, formatted

        def change(text, version):
            lsp.notify("textDocument/didChange", dict(textDocument=dict(alt, version=version), contentChanges=[dict(text=text)]))
            return lsp.diagnostics()

        diagnostic, = change(bad, 2)
        assert diagnostic["code"] == "E0216", diagnostic
        assert diagnostic["range"]["start"] == position(bad, "pair(1, true)"), diagnostic
        assert main.read_bytes() == good.encode()
        main.write_bytes(bad.encode())
        cli = subprocess.run([root / BINARY, "check", "--json", "--manifest", manifest], cwd=root,
                             capture_output=True, timeout=TIMEOUT)
        assert cli.returncode == 1, cli
        expected, = json.loads(cli.stdout)
        assert all(diagnostic[k] == expected[k] for k in ("code", "message"))
        main.write_bytes(good.encode())

        def verdict():
            status = lsp.request("trout/proofStatus", {"textDocument": alt})
            return next(x["status"] for x in status["entries"] if x["symbol"] == "gain")

        assert change(refuted, 3)[0]["code"] == "V0104" and verdict() == "refuted"
        lsp.notify("workspace/didChangeConfiguration", {"settings": {"target": WINDOWS}})
        assert lsp.diagnostics()[0]["code"] == "V0104" and verdict() == "refuted"
        assert not change(good, 4) and verdict() == "proven"
        lsp.notify("$/cancelRequest", {"id": lsp.serial})
        for i in range(100):
            if i % 25 == 0:
                stats["lsp_resources"].append(resources(lsp.child.pid))
            start = perf_counter_ns()
            diags = change(good if i % 2 else bad, i + 5)
            stats["edit_us"].append((perf_counter_ns() - start) // 1000)
            assert [d["code"] for d in diags] == ([] if i % 2 else ["E0216"]), diags
        stats["lsp_resources"].append(resources(lsp.child.pid))
        assert change(good + "fn unfinished(", 105)[0]["code"] == "E0101"
        assert not lsp.request("trout/proofStatus", {"textDocument": doc})["entries"]
        assert change(refuted, 106)[0]["code"] == "V0104"
        lsp.notify("textDocument/didSave", dict(textDocument=doc, text=good))
        assert verdict() == "proven"

        # Errors in a second unsaved buffer must be cleared when it closes.
        broken = helper.read_bytes().decode() + TYPE_ERROR.replace("\n", newline)
        other = dict(uri=helper.as_uri(), version=1, text=broken, languageId="trout")
        lsp.notify("textDocument/didOpen", {"textDocument": other})
        assert lsp.diagnostics(helper.as_uri())[0]["code"] == "E0216"
        assert not lsp.diagnostics(main.as_uri())
        lsp.notify("textDocument/didClose", {"textDocument": {"uri": helper.as_uri()}})
        assert not lsp.diagnostics(helper.as_uri())
        assert not lsp.diagnostics(main.as_uri())

        moved = src / "other.tr"
        helper.rename(moved)
        lsp.notify("workspace/didRenameFiles", {"files": [{"oldUri": helper.as_uri(), "newUri": moved.as_uri()}]})
        assert lsp.request("textDocument/definition", cursor) is None
        updated = good.replace("use math", "use other")
        main.write_bytes(updated.encode())
        lsp.notify("textDocument/didSave", dict(textDocument=doc, text=updated))
        assert not lsp.diagnostics()
        location = lsp.request("textDocument/definition", cursor)
        assert location, "new import should resolve after save"
        assert Path(url2pathname(urlsplit(location["uri"]).path)).samefile(moved), location
        moved.rename(helper)
        main.write_bytes(good.encode())
        lsp.notify("textDocument/didClose", {"textDocument": doc})
        assert lsp.request("shutdown", None) is None
        lsp.request("workspace/symbol", {"query": "main"}, error=-32600)
        lsp.notify("exit", None)

    with server(root, "mcp", stats) as mcp:
        args = {"manifest": str(manifest)}
        mcp.request("tools/call", {"name": "trout_check", "arguments": {"manifest": manifest.as_uri() + "%ZZ"}},
                    error=-32602)
        assert mcp.tool("check", **args)["ok"]
        hit, = mcp.tool("definition", symbol="answer", files=[str(helper), alias(helper), helper.as_uri()])
        assert Path(hit["file"]).samefile(helper), hit
        assert definition["range"]["start"] == {"line": hit["line"] - 1, "character": hit["column"] - 1}
        main.write_bytes(bad.encode())
        assert mcp.tool("check", manifest=manifest.as_uri())["diagnostics"] == [expected]
        main.write_bytes(refuted.encode())
        failed = mcp.tool("verify", **args)
        assert not failed["verified"] and any(r["status"] == "refuted" and r["symbol"] == "gain"
                                              for r in failed["reports"]), failed
        main.write_bytes(good.encode())
        assert mcp.tool("verify", **args)["verified"]
        policies = [mcp.tool("spec_lock", **args, target=t)["verifier_policy"] for t in [LINUX, WINDOWS, LINUX]]
        assert policies[0] == policies[2] != policies[1], policies
        main.write_bytes(good.replace("42", "43").encode())
        failure = mcp.tool("test", **args)
        assert failure["failed"] == 1 and failure["tests"][0]["exit_code"] == 100, failure
        main.write_bytes(good.encode())
        assert mcp.tool("test", **args)["passed"] == 1
        mcp.notify("notifications/cancelled", {"requestId": mcp.serial})
        for i in range(100):
            if i % 25 == 0:
                stats["mcp_resources"].append(resources(mcp.child.pid))
            start = perf_counter_ns()
            assert mcp.tool("check", **args)["ok"]
            stats["query_us"].append((perf_counter_ns() - start) // 1000)
        stats["mcp_resources"].append(resources(mcp.child.pid))
        rendered = mcp.tool("fmt", files=[alias(main), str(main)], write=True)
        assert rendered["files_checked"] == 1, rendered
        assert main.read_bytes() == formatted[0]["newText"].encode()
        assert mcp.tool("fmt", files=[main.as_uri()], check=True)["formatted_ok"]

    # Reconnect and close stdin without shutdown, including after a live document.
    for mode in ("lsp", "mcp"):
        with server(root, mode, stats) as client:
            if client.lsp:
                client.notify("textDocument/didOpen", {"textDocument": dict(doc, text=good, version=1)})
                assert client.diagnostics() == []
            else:
                assert client.tool("check", manifest=manifest.as_uri())["ok"]
    src.rename(src.with_name("renamed"))


def main():
    if not __debug__:
        raise RuntimeError("Run with Python assertions enabled")
    out = ROOT / "target/protocols"
    out.mkdir(parents=True, exist_ok=True)
    report = dict(os=platform.platform(), python=platform.python_version(), cpu=platform.processor(),
                  compiler_sha256=hashlib.sha256(CLI.read_bytes()).hexdigest(), revision=os.getenv("GITHUB_SHA"))
    for key in list(os.environ):
        if key.startswith("TROUT_"):
            del os.environ[key]
    for mode, newline in [("LF", "\n"), ("CRLF", "\r\n")]:
        with tempfile.TemporaryDirectory(prefix="Trout 雪 #100% ") as tmp:
            root = Path(tmp).resolve()
            shutil.copy2(CLI, root / BINARY)
            os.environ["TROUT_CACHE_DIR"] = str(root / "cache")
            os.environ["TROUT_HOME"] = str(root / "home")
            stats = {k: [] for k in ("lsp_init_us", "mcp_init_us", "edit_us", "query_us", "lsp_resources", "mcp_resources")}
            exercise(root, newline, stats)
            report[mode] = stats
            print(mode, {k: median(v) if k in ("edit_us", "query_us") else [v[0], v[-1]]
                         for k, v in stats.items()})
    (out / "results.json").write_text(json.dumps(report, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
