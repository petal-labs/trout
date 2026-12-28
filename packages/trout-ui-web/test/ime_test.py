"""Usage: ime_test.py <web.wasm>

Drives the DOM input proxy in headless Chromium with CDP IME composition
(Input.imeSetComposition / Input.insertText). This exercises the browser's
composition event flow; it is not a real OS input method.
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
with tempfile.TemporaryDirectory(prefix="trout-ime-") as tmp:
    site = Path(tmp) / "site"
    shutil.copytree(web, site)
    shutil.copyfile(sys.argv[1], site / "trout_ui_web.wasm")

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(site)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        with sync_playwright() as pw:
            browser = pw.chromium.launch()
            pg = browser.new_page(viewport={"width": 480, "height": 360})
            errors = []
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(f"http://127.0.0.1:{srv.server_address[1]}/index.html")
            pg.wait_for_selector("canvas[data-frame]")
            assert pg.locator("#a11y input").count() == 1, "textbox proxy present"
            pg.locator("#a11y input").focus()
            cdp = pg.context.new_cdp_session(pg)
            edit = lambda: pg.evaluate("trout.session.textEdit()")

            cdp.send("Input.imeSetComposition", {"text": "にほ", "selectionStart": 2, "selectionEnd": 2})
            pg.wait_for_timeout(100)
            e = edit()
            assert e["value"] == "にほ" and e["composition"] == [0, 2], e
            assert pg.evaluate("document.querySelector('#a11y input').value") == "にほ"

            cdp.send("Input.insertText", {"text": "日本"})
            pg.wait_for_timeout(100)
            e = edit()
            assert e["value"] == "日本" and e["composition"] is None and e["caret"] == 2, e

            pg.keyboard.type("ab")
            pg.keyboard.press("Shift+ArrowLeft")
            pg.wait_for_timeout(100)
            e = edit()
            assert e["value"] == "日本ab" and (e["anchor"], e["caret"]) == (4, 3), e

            pg.keyboard.press("Tab")
            pg.wait_for_timeout(100)
            assert pg.evaluate("document.activeElement.tagName") == "BUTTON", "Tab leaves the field"
            assert not errors, errors
            browser.close()
    finally:
        srv.shutdown()
print("ime ok")
