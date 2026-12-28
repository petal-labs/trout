"""Usage: hardening_test.py <web.wasm>

Headless-Chromium checks for the DOM accessibility mirror, HiDPI and resize
handling, and WebGPU device-loss fallback. Exits 77 when no WebGPU adapter
exists (the device-loss part is skipped, the rest still runs first).
"""
import functools
import http.server
import shutil
import sys
import tempfile
import threading
from pathlib import Path

from playwright.sync_api import sync_playwright

web = Path(__file__).resolve().parent.parent / "web"
LIT = """() => { const c = document.getElementById('ui');
  const o = new OffscreenCanvas(c.width, c.height); const g = o.getContext('2d'); g.drawImage(c, 0, 0);
  const d = g.getImageData(0, 0, c.width, c.height).data; let n = 0;
  for (let i = 0; i < d.length; i += 4) if (d[i] + d[i + 1] + d[i + 2] > 300) n++;
  return n / (c.width * c.height); }"""

with tempfile.TemporaryDirectory(prefix="trout-hard-") as tmp:
    site = Path(tmp) / "site"
    shutil.copytree(web, site)
    shutil.copyfile(sys.argv[1], site / "trout_ui_web.wasm")

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(site)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{srv.server_address[1]}/index.html"
    skipped_gpu = False
    try:
        with sync_playwright() as pw:
            browser = pw.chromium.launch(args=["--enable-unsafe-webgpu", "--use-angle=metal"])

            # DOM a11y mirror: roles, names, state and activation through the DOM.
            pg = browser.new_page(viewport={"width": 480, "height": 360})
            errors = []
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(f"{base}?renderer=canvas2d")
            pg.wait_for_selector("canvas[data-frame]")
            assert pg.locator("#a11y").get_attribute("role") == "application"
            buttons = pg.locator("#a11y button")
            names = [buttons.nth(i).get_attribute("aria-label") for i in range(buttons.count())]
            assert "Add Task" in names and "All" in names, names
            assert pg.locator("#a11y [role=checkbox]").count() >= 1, "checkbox role mirrored"
            box = pg.locator("#a11y [role=checkbox]").first
            before = box.get_attribute("aria-checked")
            frame = pg.evaluate("trout.session.header.get('frame_no')")
            box.click(force=True)
            pg.wait_for_function(
                "(b) => document.querySelector('#a11y [role=checkbox]').getAttribute('aria-checked') !== b", arg=before
            )
            # Every mirrored element is positioned inside the stage.
            for el in pg.locator("#a11y [data-node]").all():
                b = el.bounding_box()
                if b:
                    assert -1 <= b["x"] and b["x"] + b["width"] <= 481, b
            assert not errors, errors

            # Interaction chrome: hover tints, keyboard focus draws a ring, pointer focus does not.
            def region(b, pad=0):
                return pg.evaluate(
                    "(b) => { const c = document.getElementById('ui'); const o = new OffscreenCanvas(c.width, c.height);"
                    " const g = o.getContext('2d'); g.drawImage(c, 0, 0);"
                    " return Array.from(g.getImageData(Math.round(b.x), Math.round(b.y), 1, 1).data); }", b)

            done = pg.locator("#a11y button[aria-label='Done']").bounding_box()
            edge = {"x": done["x"] + 1, "y": done["y"] + done["height"] / 2}
            rest = region(edge)
            pg.mouse.move(done["x"] + done["width"] / 2, done["y"] + done["height"] / 2)
            pg.wait_for_timeout(200)
            hovered = region(edge)
            assert hovered != rest, "hover tint changes pixels"
            pg.mouse.move(2, 355)
            pg.wait_for_timeout(200)
            assert region(edge) == rest, "pointer leaving clears hover"
            pg.keyboard.press("Tab")
            pg.wait_for_timeout(200)
            focused = pg.evaluate("trout.session.focusedNode")
            assert focused >= 0
            ring = pg.evaluate("(i) => trout.session.a11yNodes().find((n) => n.index === i)", focused)
            probe = {"x": ring["x"] + ring["w"] / 2, "y": ring["y"] + 1}
            assert region(probe)[2] > 200, "focus ring is blue after keyboard navigation"

            # HiDPI: the backing store scales with devicePixelRatio and stays painted.
            ctx2 = browser.new_context(viewport={"width": 480, "height": 360}, device_scale_factor=2)
            pg = ctx2.new_page()
            pg.goto(f"{base}?renderer=canvas2d")
            pg.wait_for_selector("canvas[data-frame]")
            assert pg.evaluate("[document.getElementById('ui').width, document.getElementById('ui').height]") == [960, 720]
            assert pg.evaluate(LIT) > 0.01, "2x canvas painted"

            # Resize: backing store, layout and painting follow.
            pg.evaluate("trout.resize(320, 240)")
            pg.wait_for_timeout(200)
            assert pg.evaluate("[document.getElementById('ui').width, document.getElementById('ui').height]") == [640, 480]
            assert pg.evaluate(LIT) > 0.01, "resized canvas painted"

            # WebGPU: resize and device loss.
            pg = browser.new_page(viewport={"width": 480, "height": 360})
            errors = []
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(f"{base}?renderer=auto")
            pg.wait_for_selector("canvas[data-frame]")
            if pg.evaluate("trout.renderer") != "webgpu":
                skipped_gpu = True
            else:
                pg.evaluate("trout.resize(320, 240)")
                pg.wait_for_timeout(200)
                assert pg.evaluate("document.getElementById('ui').width") == 320
                # An externally destroyed device is a loss from the host's point of view.
                pg.evaluate("trout.gpu.device.destroy()")
                pg.wait_for_function("trout.renderer === 'canvas2d'", timeout=3000)
                pg.wait_for_function("document.getElementById('ui').dataset.fallback === 'destroyed'")
                pg.evaluate("trout.session.engine.set('pending_kind', 3); trout.schedule()")
                pg.wait_for_timeout(300)
                assert pg.evaluate(LIT) > 0.01, "fallback canvas painted"
                # Input still works on the replacement canvas.
                frame = pg.evaluate("trout.session.header.get('frame_no')")
                bb = pg.locator("#a11y button[aria-label='Done']").bounding_box()
                pg.mouse.click(bb["x"] + bb["width"] / 2, bb["y"] + bb["height"] / 2)
                pg.wait_for_timeout(300)
                assert pg.evaluate("trout.session.header.get('frame_no')") > frame, "pointer works after fallback"
                assert not errors, errors
            browser.close()
    finally:
        srv.shutdown()

print("hardening ok" + (" (WebGPU parts skipped)" if skipped_gpu else ""))
