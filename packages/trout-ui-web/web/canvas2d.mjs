// Thin stateless Canvas 2D fallback renderer over the canonical 12-word draw
// list. It keeps no retained scene: every call repaints from the command buffer.
import {
  CMD_BORDER, CMD_CLIP_POP, CMD_CLIP_PUSH, CMD_RECT, CMD_TEXT, DRAW_CMD_STRIDE, Q64,
} from "./session.mjs";

export const FONT_FAMILY = 'system-ui, -apple-system, "Segoe UI", Roboto, sans-serif';

export function fontCss(pt) {
  return `${pt}px ${FONT_FAMILY}`;
}

function rgba(v) {
  const n = Number(BigInt.asUintN(32, v));
  const a = (n & 0xff) / 255;
  return `rgba(${(n >>> 24) & 0xff},${(n >>> 16) & 0xff},${(n >>> 8) & 0xff},${a})`;
}

function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  const rr = Math.min(r, w / 2, h / 2);
  if (rr > 0) ctx.roundRect(x, y, w, h, rr);
  else ctx.rect(x, y, w, h);
}

// `session.text(off, len)` resolves text bytes; `dpr` scales the backing store.
export function renderCanvas2d(ctx, cmds, session, width, height, dpr = 1) {
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, width, height);
  let depth = 0;
  for (let i = 0; i < cmds.length; i += DRAW_CMD_STRIDE) {
    const op = Number(cmds[i]);
    const x = Number(cmds[i + 1]) / Q64;
    const y = Number(cmds[i + 2]) / Q64;
    const w = Number(cmds[i + 3]) / Q64;
    const h = Number(cmds[i + 4]) / Q64;
    if (op === CMD_RECT) {
      ctx.fillStyle = rgba(cmds[i + 6]);
      roundRect(ctx, x, y, w, h, Number(cmds[i + 5]) / Q64);
      ctx.fill();
    } else if (op === CMD_BORDER) {
      const bw = Number(cmds[i + 6]) / Q64;
      ctx.strokeStyle = rgba(cmds[i + 7]);
      ctx.lineWidth = bw;
      roundRect(ctx, x + bw / 2, y + bw / 2, w - bw, h - bw, Number(cmds[i + 5]) / Q64);
      ctx.stroke();
    } else if (op === CMD_CLIP_PUSH) {
      ctx.save();
      ctx.beginPath();
      ctx.rect(x, y, w, h);
      ctx.clip();
      depth += 1;
    } else if (op === CMD_CLIP_POP) {
      if (depth > 0) {
        ctx.restore();
        depth -= 1;
      }
    } else if (op === CMD_TEXT) {
      const pt = Number(cmds[i + 5]) / Q64;
      ctx.font = fontCss(pt);
      ctx.fillStyle = rgba(cmds[i + 6]);
      ctx.textBaseline = "top";
      const text = session.text(Number(cmds[i + 7]), Number(cmds[i + 8]));
      drawWrapped(ctx, text, x, y, w, pt * 1.25);
    }
  }
  while (depth-- > 0) ctx.restore();
}

function drawWrapped(ctx, text, x, y, maxW, lineH) {
  const lines = wrapLines((s) => ctx.measureText(s).width, text, maxW);
  lines.forEach((line, n) => ctx.fillText(line, x, y + n * lineH));
}

// Greedy word wrap shared by measurement and painting so both agree.
export function wrapLines(widthOf, text, maxW) {
  if (!(maxW > 0) || widthOf(text) <= maxW + 0.01) return [text];
  const lines = [];
  let cur = "";
  for (const word of text.split(" ")) {
    const next = cur ? `${cur} ${word}` : word;
    if (cur && widthOf(next) > maxW) {
      lines.push(cur);
      cur = word;
    } else {
      cur = next;
    }
  }
  lines.push(cur);
  return lines;
}

// Browser-delegated measurement for the NeedsText protocol (CSS px).
export function canvasMeasurer(ctx) {
  return (text, pt, maxW) => {
    ctx.font = fontCss(pt);
    const widthOf = (s) => ctx.measureText(s).width;
    const lines = wrapLines(widthOf, text, maxW);
    return { w: Math.max(...lines.map(widthOf)), h: lines.length * pt * 1.25 };
  };
}

// Where the single-line value of text field `node` is painted: the CMD_TEXT
// for its child text node (`node + 1`), or the field's padding box when the
// value is empty and no command was emitted.
export function textFieldOrigin(cmds, session, node) {
  for (let i = 0; i < cmds.length; i += DRAW_CMD_STRIDE) {
    if (Number(cmds[i]) === CMD_TEXT && Number(cmds[i + 11]) === node + 1) {
      return {
        x: Number(cmds[i + 1]) / Q64,
        y: Number(cmds[i + 2]) / Q64,
        pt: Number(cmds[i + 5]) / Q64,
      };
    }
  }
  return {
    x: session.getCol("out_x", node) / Q64 + 10,
    y: session.getCol("out_y", node) / Q64 + 6,
    pt: 14,
  };
}

// Selection, composition underline and caret for the focused text field. The
// draw list carries no editing state, so the host paints it after the frame.
export function renderTextOverlay(ctx, cmds, session, node, edit, dpr = 1) {
  const o = textFieldOrigin(cmds, session, node);
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.font = fontCss(o.pt);
  const xAt = (n) => o.x + ctx.measureText(edit.value.slice(0, n)).width;
  const h = o.pt * 1.25;
  if (edit.anchor !== edit.caret) {
    const a = xAt(Math.min(edit.anchor, edit.caret));
    const b = xAt(Math.max(edit.anchor, edit.caret));
    ctx.fillStyle = "rgba(60,120,255,0.3)";
    ctx.fillRect(a, o.y, b - a, h);
  }
  if (edit.composition) {
    const a = xAt(edit.composition[0]);
    const b = xAt(edit.composition[1]);
    ctx.fillStyle = "rgba(60,120,255,1)";
    ctx.fillRect(a, o.y + h - 1.5, b - a, 1.5);
  }
  ctx.fillStyle = "rgba(20,20,20,1)";
  ctx.fillRect(xAt(edit.caret), o.y, 1, h);
}

// Hover/pressed tint and a keyboard focus ring. Like the text overlay this is
// host chrome drawn after the frame; the draw list carries no interaction state.
export function renderInteractionOverlay(ctx, nodes, state, dpr = 1) {
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  const find = (i) => (i >= 0 ? nodes.find((n) => n.index === i && n.interactive) : undefined);
  const path = (n, inset) => {
    ctx.beginPath();
    ctx.roundRect(n.x + inset, n.y + inset, n.w - 2 * inset, n.h - 2 * inset, 6);
  };
  const hot = find(state.pressed) ?? find(state.hovered);
  if (hot && hot.role !== "textbox") {
    ctx.fillStyle = find(state.pressed) ? "rgba(0,0,0,0.18)" : "rgba(255,255,255,0.08)";
    path(hot, 0);
    ctx.fill();
  }
  const focus = state.keyboard ? nodes.find((n) => n.index === state.focused && n.focusable) : undefined;
  if (focus) {
    ctx.strokeStyle = "rgba(88,166,255,1)";
    ctx.lineWidth = 2;
    path(focus, 1);
    ctx.stroke();
  }
}
