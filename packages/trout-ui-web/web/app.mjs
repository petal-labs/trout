// Browser wiring: loads the Wasm core, drives frames on demand (0 fps idle),
// renders with WebGPU (Canvas 2D fallback), mirrors accessibility into the DOM
// and routes input.
import {
  UiSession, KEY, POINTER_DOWN, POINTER_MOVE, POINTER_UP, FRAME_IDLE, FRAME_PAINT,
} from "./session.mjs";
import { A11yMirror } from "./a11y.mjs";
import { canvasMeasurer, renderCanvas2d, renderInteractionOverlay, renderTextOverlay } from "./canvas2d.mjs";
import { WebGpuRenderer } from "./webgpu.mjs";

// `renderer`: "auto" (WebGPU when available), "webgpu" (fail if unavailable) or "canvas2d".
export async function startUi({ canvas, a11yRoot, wasmUrl, width, height, renderer = "auto" }) {
  const dpr = globalThis.devicePixelRatio || 1;
  const measureCtx = document.createElement("canvas").getContext("2d");
  const wasm = await (await fetch(wasmUrl)).arrayBuffer();
  const session = await UiSession.create(wasm, { measure: canvasMeasurer(measureCtx), width, height, scale: 1 });

  let gpu = null;
  let ctx = null;
  let overlay = null;
  let overlayCtx = null;
  let cw = width;
  let ch = height;

  const size = (w, h) => {
    cw = w;
    ch = h;
    for (const c of [canvas, overlay].filter(Boolean)) {
      c.width = Math.round(w * dpr);
      c.height = Math.round(h * dpr);
      c.style.width = `${w}px`;
      c.style.height = `${h}px`;
    }
  };

  // A canvas can only ever hold one context type, so the backend is chosen
  // before the first `getContext`, and a lost device swaps in a fresh canvas.
  const useCanvas2d = () => {
    ctx = canvas.getContext("2d");
    overlayCtx = ctx;
    canvas.dataset.renderer = "canvas2d";
  };
  const useGpu = async () => {
    gpu = await WebGpuRenderer.create(canvas, { onLost: (reason) => fallback(reason) });
    if (!gpu) return false;
    overlay = document.createElement("canvas");
    overlay.id = `${canvas.id}-overlay`;
    overlay.style.pointerEvents = "none";
    overlay.style.position = "absolute";
    overlay.style.inset = "0";
    canvas.after(overlay);
    overlayCtx = overlay.getContext("2d");
    canvas.dataset.renderer = "webgpu";
    return true;
  };
  const fallback = (reason) => {
    const fresh = document.createElement("canvas");
    fresh.id = canvas.id;
    canvas.replaceWith(fresh);
    overlay?.remove();
    overlay = null;
    gpu = null;
    canvas = fresh;
    size(cw, ch);
    bindInput(canvas);
    useCanvas2d();
    canvas.dataset.fallback = String(reason);
    session.engine.set("pending_kind", Math.max(session.engine.get("pending_kind"), FRAME_PAINT));
    schedule();
  };

  if (renderer === "canvas2d" || !(await useGpu())) {
    if (renderer === "webgpu") throw new Error("WebGPU unavailable");
    useCanvas2d();
  }
  size(width, height);

  let scheduled = false;
  let keyboardFocus = false;
  let mirror;
  const present = () => {
    scheduled = false;
    if (session.frame() === FRAME_IDLE) return;
    const cmds = session.drawList();
    const w = cw;
    const h = ch;
    if (gpu) {
      gpu.render(cmds, session, w, h, dpr);
      overlayCtx.setTransform(dpr, 0, 0, dpr, 0, 0);
      overlayCtx.clearRect(0, 0, w, h);
    } else {
      renderCanvas2d(ctx, cmds, session, w, h, dpr);
    }
    const nodes = session.a11yNodes();
    renderInteractionOverlay(
      overlayCtx,
      nodes,
      { hovered: session.hoveredNode, pressed: session.pressedNode, focused: session.focusedNode, keyboard: keyboardFocus },
      dpr,
    );
    const field = nodes.find((n) => n.role === "textbox");
    if (field && field.index === session.focusedNode) {
      renderTextOverlay(overlayCtx, cmds, session, field.index, session.textEdit(), dpr);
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
      keyboardFocus = true;
      if (session.focusedNode !== node) {
        session.focus(node);
        schedule();
      }
    },
    (_node, value, selStart, selEnd, composition) => {
      if (session.setText(value, selStart, selEnd, composition)) schedule();
    },
    (e) => {
      keyboardFocus = true;
      session.key(KEY[e.key], e.shiftKey);
      schedule();
      return true;
    },
  );

  function bindInput(target) {
    target.addEventListener("pointerleave", () => {
      session.pointer(POINTER_MOVE, -1, -1);
      schedule();
    });
    const pos = (e) => {
      const r = target.getBoundingClientRect();
      return [e.clientX - r.left, e.clientY - r.top];
    };
    for (const [type, phase] of [["pointermove", POINTER_MOVE], ["pointerdown", POINTER_DOWN], ["pointerup", POINTER_UP]]) {
      target.addEventListener(type, (e) => {
        if (type === "pointerdown") keyboardFocus = false;
        session.pointer(phase, ...pos(e));
        schedule();
      });
    }
  }
  bindInput(canvas);
  globalThis.addEventListener("keydown", (e) => {
    const code = KEY[e.key];
    if (code === undefined || e.target.closest?.("[data-node]")) return;
    e.preventDefault();
    keyboardFocus = true;
    session.key(code, e.shiftKey);
    schedule();
  });
  present();
  return {
    session,
    schedule,
    present,
    get renderer() { return gpu ? "webgpu" : "canvas2d"; },
    get gpu() { return gpu; },
    resize: (w, h) => { size(w, h); session.resize(w, h, 1); schedule(); },
  };
}
