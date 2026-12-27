#!/usr/bin/env python3
"""Automated runner for Trout UI Phase 0 Render Spikes (0A & 0B, #194).

Builds benchmarks/ui_web_spike/draw_kernel.tr to freestanding wasm32-unknown-unknown,
serves spike.html over localhost (secure context), and runs Playwright + Chrome in:
  1. Default headless mode (verifies WebGPU unavailable -> automatic Canvas 2D fallback)
  2. WebGPU SwiftShader mode (head-to-head WebGPU vs Canvas 2D + Spike 0B glyph atlas)

Usage:
  python3 benchmarks/ui_web_spike/run_spike.py [--out-dir /tmp/trout-ui-spike]
"""
from __future__ import annotations

import argparse
import gzip
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

from playwright.sync_api import sync_playwright

SPIKE_DIR = Path(__file__).resolve().parent
REPO_ROOT = SPIKE_DIR.parent.parent


def find_trout_bin() -> Path:
    for rel in ("target/release/trout", "target/debug/trout"):
        p = REPO_ROOT / rel
        if p.is_file():
            return p
    raise FileNotFoundError("trout binary not found; run `cargo build --locked -p trout-cli`")


def build_wasm(trout: Path, out_wasm: Path) -> tuple[int, int]:
    kernel = SPIKE_DIR / "draw_kernel.tr"
    subprocess.run([str(trout), "fmt", "--check", str(kernel)], check=True)
    subprocess.run([str(trout), "verify", "--strict", str(kernel)], check=True)
    subprocess.run(
        [
            str(trout),
            "build",
            "--bin",
            "--target",
            "wasm32-unknown-unknown",
            "--lto=thin",
            "-o",
            str(out_wasm),
            str(kernel),
        ],
        check=True,
    )
    raw_bytes = out_wasm.read_bytes()
    gz_bytes = gzip.compress(raw_bytes, compresslevel=9)
    return len(raw_bytes), len(gz_bytes)


def start_static_server(directory: Path) -> tuple[http.server.ThreadingHTTPServer, int]:
    class QuietHandler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(directory), **kwargs)

        def end_headers(self):
            self.send_header("Cache-Control", "no-store")
            super().end_headers()

        def log_message(self, format, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), QuietHandler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, port


def find_chrome() -> str | None:
    for candidate in ("google-chrome", "chromium", "chromium-browser"):
        found = shutil.which(candidate)
        if found:
            return found
    return None


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path, default=Path(tempfile.mkdtemp(prefix="trout-ui-spike-")))
    args = parser.parse_args()
    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    trout = find_trout_bin()
    chrome = find_chrome()

    with tempfile.TemporaryDirectory(prefix="trout-ui-serve-") as serve_tmp:
        serve_dir = Path(serve_tmp)
        for name in ("spike.html", "spike.mjs", "renderer_canvas2d.mjs", "renderer_webgpu.mjs"):
            shutil.copy2(SPIKE_DIR / name, serve_dir / name)
        wasm_path = serve_dir / "draw_kernel.wasm"
        raw_sz, gz_sz = build_wasm(trout, wasm_path)
        print(f"Built draw_kernel.wasm: {raw_sz} bytes raw, {gz_sz} bytes gzipped")

        server, port = start_static_server(serve_dir)
        url = f"http://localhost:{port}/spike.html"
        results: dict[str, object] = {
            "wasmRawBytes": raw_sz,
            "wasmGzipBytes": gz_sz,
        }

        try:
            with sync_playwright() as p:
                launch_base = {"headless": True}
                if chrome:
                    launch_base["executable_path"] = chrome

                # 1. Default headless Chrome (no GPU flags): verify automatic Canvas 2D fallback.
                browser_def = p.chromium.launch(**launch_base)
                page_def = browser_def.new_page(viewport={"width": 1280, "height": 800})
                page_def.goto(url, wait_until="networkidle")
                results["defaultHeadless"] = page_def.evaluate("() => window.__runSpike({ mode: 'auto' })")
                page_def.evaluate("() => window.__renderSnapshot({ rendererKind: 'webgpu', scenario: 'cjk_list', dpr: 1.5, width: 960, height: 540 })")
                page_def.locator("#stage canvas").screenshot(path=str(out_dir / "fallback_cjk_1.5x.png"))
                browser_def.close()

                # 2. WebGPU headless Chrome (SwiftShader Vulkan): head-to-head + Spike 0B glyph atlas.
                webgpu_args = [
                    "--enable-unsafe-webgpu",
                    "--use-vulkan=swiftshader",
                    "--enable-features=Vulkan",
                    "--ignore-gpu-blocklist",
                ]
                browser_gpu = p.chromium.launch(**launch_base, args=webgpu_args)
                page_gpu = browser_gpu.new_page(viewport={"width": 1280, "height": 800})
                page_gpu.goto(url, wait_until="networkidle")
                results["webgpuHeadless"] = page_gpu.evaluate(
                    "() => window.__runSpike({ mode: 'auto', allowOffscreenFallback: true })"
                )

                # Export side-by-side PNG snapshots for visual quality check (Spike 0A + Spike 0B DPRs)
                for kind in ("canvas2d", "webgpu"):
                    for scenario, dpr in [("cjk_list", 1.5), ("cjk_list", 2.0), ("dense_grid", 1.0)]:
                        page_gpu.evaluate(
                            "([k, s, d]) => window.__renderSnapshot({ rendererKind: k, scenario: s, dpr: d, width: 960, height: 540, allowOffscreenFallback: true })",
                            [kind, scenario, dpr],
                        )
                        page_gpu.locator("#stage canvas").screenshot(
                            path=str(out_dir / f"{kind}_{scenario}_{dpr}x.png")
                        )
                browser_gpu.close()
        finally:
            server.shutdown()

    report_path = out_dir / "spike_report.json"
    report_path.write_text(json.dumps(results, indent=2))
    print(f"Wrote report and PNGs to {out_dir}")
    print(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
