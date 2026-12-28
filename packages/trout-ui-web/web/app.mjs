// Browser wiring: loads the Wasm core, drives frames on demand (0 fps idle),
// renders with Canvas 2D, mirrors accessibility into the DOM and routes input.
import { UiSession, KEY, POINTER_DOWN, POINTER_MOVE, POINTER_UP, FRAME_IDLE } from "./session.mjs";
import { A11yMirror } from "./a11y.mjs";
import { canvasMeasurer, renderCanvas2d, renderTextOverlay } from "./canvas2d.mjs";

export async function startUi({ canvas, a11yRoot, wasmUrl, width, height }) {
  const dpr = globalThis.devicePixelRatio || 1;
  const ctx = canvas.getContext("2d");
  const wasm = await (await fetch(wasmUrl)).arrayBuffer();
  const session = await UiSession.create(wasm, { measure: canvasMeasurer(ctx), width, height, scale: 1 });

  const size = (w, h) => {
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
    canvas.style.width = `${w}px`;
    canvas.style.height = `${h}px`;
  };
  size(width, height);

  let scheduled = false;
  let mirror;
  const present = () => {
    scheduled = false;
    if (session.frame() === FRAME_IDLE) return;
    renderCanvas2d(ctx, session.drawList(), session, canvas.clientWidth || width, canvas.clientHeight || height, dpr);
    const nodes = session.a11yNodes();
    const field = nodes.find((n) => n.role === "textbox");
    if (field && field.index === session.focusedNode) {
      renderTextOverlay(ctx, session.drawList(), session, field.index, session.textEdit(), dpr);
    }
    mirror.sync(nodes, session.focusedNode);
    canvas.dataset.frame = String(session.header.get("frame_no"));
  };
  const schedule = () => {
    if (!scheduled) {
      scheduled = true;
      requestAnimationFrame(present);
    }
  };
  const activate = (node) => {
    if (session.activate(node)) {
      session.engine.set("pending_kind", 3);
      schedule();
    }
  };
  mirror = new A11yMirror(
    a11yRoot,
    activate,
    (node) => {
      if (session.focusedNode !== node) {
        session.focus(node);
        schedule();
      }
    },
    (_node, value, selStart, selEnd, composition) => {
      if (session.setText(value, selStart, selEnd, composition)) schedule();
    },
    (e) => {
      session.key(KEY[e.key], e.shiftKey);
      schedule();
      return true;
    },
  );

  const pos = (e) => {
    const r = canvas.getBoundingClientRect();
    return [e.clientX - r.left, e.clientY - r.top];
  };
  canvas.addEventListener("pointermove", (e) => {
    session.pointer(POINTER_MOVE, ...pos(e));
    schedule();
  });
  canvas.addEventListener("pointerdown", (e) => {
    session.pointer(POINTER_DOWN, ...pos(e));
    schedule();
  });
  canvas.addEventListener("pointerup", (e) => {
    session.pointer(POINTER_UP, ...pos(e));
    schedule();
  });
  globalThis.addEventListener("keydown", (e) => {
    const code = KEY[e.key];
    if (code === undefined || e.target.closest?.("[data-node]")) return;
    e.preventDefault();
    session.key(code, e.shiftKey);
    schedule();
  });
  present();
  return { session, schedule, present, resize: (w, h) => { size(w, h); session.resize(w, h, 1); schedule(); } };
}
