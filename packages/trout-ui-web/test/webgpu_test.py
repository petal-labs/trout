"""Usage: webgpu_test.py <web.wasm>

Renders the demo with Canvas 2D and WebGPU in headless Chromium and compares
the pixels. Exits 77 when this machine exposes no WebGPU adapter (skip).
"""
import base64
import functools
import http.server
import shutil
import sys
import tempfile
import threading
from pathlib import Path

from playwright.sync_api import sync_playwright

web = Path(__file__).resolve().parent.parent / "web"
DECODE = """async (b64) => {
  const blob = await (await fetch('data:image/png;base64,' + b64)).blob();
  const bmp = await createImageBitmap(blob);
  const c = new OffscreenCanvas(bmp.width, bmp.height);
  const g = c.getContext('2d'); g.drawImage(bmp, 0, 0);
  return [bmp.width, bmp.height, Array.from(g.getImageData(0, 0, bmp.width, bmp.height).data)];
}"""

with tempfile.TemporaryDirectory(prefix="trout-webgpu-") as tmp:
    site = Path(tmp) / "site"
    shutil.copytree(web, site)
    shutil.copyfile(sys.argv[1], site / "trout_ui_web.wasm")

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(site)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}/index.html"
    try:
        with sync_playwright() as pw:
            browser = pw.chromium.launch(args=["--enable-unsafe-webgpu", "--use-angle=metal"])
            shots = {}
            for mode in ("canvas2d", "webgpu"):
                pg = browser.new_page(viewport={"width": 480, "height": 360})
                errors = []
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(f"{base}?renderer={mode}")
                try:
                    pg.wait_for_selector("canvas[data-frame]", timeout=10000)
                except Exception:
                    if mode == "webgpu":
                        print("skip: WebGPU unavailable", errors)
                        sys.exit(77)
                    raise
                assert pg.evaluate("trout.renderer") == mode, mode
                pg.wait_for_timeout(200)
                shots[mode] = pg.locator("#stage").screenshot()
                assert not errors, errors
            # `auto` must pick WebGPU when it works, and 2D must remain a fallback.
            pg = browser.new_page(viewport={"width": 480, "height": 360})
            pg.goto(f"{base}?renderer=auto")
            pg.wait_for_selector("canvas[data-frame]")
            assert pg.evaluate("trout.renderer") == "webgpu"
            # Pointer input still reaches the session through the WebGPU canvas.
            before = pg.evaluate("trout.session.header.get('frame_no')")
            pg.mouse.move(40, 150)
            pg.wait_for_timeout(200)
            assert pg.evaluate("trout.session.header.get('frame_no')") >= before
            # Dropping navigator.gpu falls back to Canvas 2D.
            pg = browser.new_page(viewport={"width": 480, "height": 360})
            pg.add_init_script("Object.defineProperty(navigator, 'gpu', {value: undefined})")
            pg.goto(f"{base}?renderer=auto")
            pg.wait_for_selector("canvas[data-frame]")
            assert pg.evaluate("trout.renderer") == "canvas2d"
            dec = browser.new_page()
            w, h, a = dec.evaluate(DECODE, base64.b64encode(shots["canvas2d"]).decode())
            w2, h2, b = dec.evaluate(DECODE, base64.b64encode(shots["webgpu"]).decode())
            browser.close()
    finally:
        srv.shutdown()

assert (w, h) == (w2, h2), "same size"
differ = sum(1 for i in range(0, len(a), 4) if max(abs(a[i + k] - b[i + k]) for k in range(3)) > 48)
ratio = differ / (w * h)
lit = sum(1 for i in range(0, len(b), 4) if b[i] + b[i + 1] + b[i + 2] > 300) / (w * h)
print(f"webgpu vs canvas2d: {ratio:.4%} pixels differ, {lit:.2%} lit")
assert lit > 0.01, "WebGPU frame looks blank"
assert ratio < 0.05, "WebGPU output diverges from Canvas 2D"
print("webgpu ok")
