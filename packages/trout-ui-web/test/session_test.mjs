// Usage: node session_test.mjs <web.wasm>
// Drives the freestanding Wasm core through UiSession and checks the
// session field tables against the Trout struct declarations.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import zlib from "node:zlib";
import { fileURLToPath } from "node:url";
import {
  A11Y_FIELDS, APP_FIELDS, COLUMN_FIELDS, ENGINE_FIELDS, HEADER_FIELDS, KEY,
  POINTER_DOWN, POINTER_UP, UiSession,
} from "../web/session.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const src = path.join(here, "../../trout-ui/src");

function structFields(file, name) {
  const text = fs.readFileSync(path.join(src, file), "utf8");
  const m = text.match(new RegExp(`pub struct ${name} \\{([^}]*)\\}`));
  assert.ok(m, `struct ${name} in ${file}`);
  return m[1].split("\n").map((l) => l.trim().match(/^(?:pub )?([a-z0-9_]+):/)?.[1]).filter(Boolean);
}

for (const [file, name, fields] of [
  ["frame.tr", "FrameHeader", HEADER_FIELDS],
  ["frame.tr", "FrameCols", COLUMN_FIELDS],
  ["a11y.tr", "A11yCols", A11Y_FIELDS],
  ["engine.tr", "Engine", ENGINE_FIELDS],
  ["web.tr", "App", APP_FIELDS],
]) {
  assert.deepEqual(fields, structFields(file, name), `${name} field order drifted`);
}

const bytes = fs.readFileSync(process.argv[2]);
assert.ok(zlib.gzipSync(bytes).length <= 60 * 1024, "web core exceeds 60 KB gzip");

const measure = (t, pt) => ({ w: t.length * pt * 0.55, h: pt * 1.25 });
const s = await UiSession.create(bytes, { measure, width: 480, height: 360 });
assert.notEqual(s.frame(), 0, "first frame paints");
assert.equal(s.nodeCount, 31);
assert.ok(s.drawList().length > 0);
const names = s.a11yNodes().filter((n) => n.interactive).map((n) => n.name);
assert.ok(names.includes("Add Task") && names.includes("Clear Done"));

const click = (x, y) => {
  s.pointer(POINTER_DOWN, x, y);
  const r = s.pointer(POINTER_UP, x, y);
  s.frame();
  return r;
};
const before = s.app.get("count");
assert.ok(click(400, 30));
assert.equal(s.app.get("count"), before + 1, "Add Task appends");
const done = s.app.get("done_mask");
assert.ok(click(100, 126));
assert.notEqual(s.app.get("done_mask"), done, "toggle flips done");

s.key(KEY.Tab);
s.frame();
assert.ok(s.focusedNode >= 0, "Tab focuses");
s.resize(300, 300);
assert.notEqual(s.frame(), 0, "resize repaints");
assert.equal(s.frame(), 0, "idle after paint (0 fps idle)");
console.log("ui web session ok");
