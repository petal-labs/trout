// Host-side ABI for the freestanding `trout-ui` Wasm core (docs/design/wasm-host-abi.md).
// Pure ES module: runs unchanged in browsers and Node. The host owns every
// column in linear memory; all allocations happen once in `create`, so views
// never need refreshing after the Wasm module runs.

export const Q64 = 64;
export const NO_NODE = -1;
export const UNMEASURED = -1;
export const DEFAULT_FONT_Q64 = 896;
export const DRAW_CMD_STRIDE = 12;
export const TEXT_RUN_STRIDE = 6;

export const STEP_DONE = 0;
export const STEP_NEEDS_TEXT = 1;

export const FRAME_IDLE = 0;
export const FRAME_PAINT = 1;
export const FRAME_RELAYOUT = 2;
export const FRAME_REBUILD = 3;

export const POINTER_MOVE = 1;
export const POINTER_DOWN = 2;
export const POINTER_UP = 3;
export const POINTER_CANCEL = 4;

export const CMD_RECT = 1;
export const CMD_BORDER = 2;
export const CMD_CLIP_PUSH = 3;
export const CMD_CLIP_POP = 4;
export const CMD_TEXT = 5;
export const CMD_IMAGE = 6;

export const KEY = {
  Tab: 1,
  Enter: 2,
  " ": 3,
  Escape: 4,
  ArrowUp: 5,
  ArrowDown: 6,
  ArrowLeft: 7,
  ArrowRight: 8,
  Home: 9,
  End: 10,
};

export const ROLE_NAMES = ["none", "group", "list", "grid", "text", "image", "button", "checkbox", "textbox"];

// Field orders mirror packages/trout-ui/src/{frame,a11y,engine,web}.tr.
// `ci/test_ui_web.mjs` re-derives them from the Trout sources to catch drift.
export const HEADER_FIELDS = [
  "abi_version", "viewport_w_q64", "viewport_h_q64", "scale_q64", "safe_top_q64",
  "safe_right_q64", "safe_bottom_q64", "safe_left_q64", "density_q64", "cell_w_q64",
  "cell_h_q64", "pointer_id", "pointer_kind", "pointer_phase", "pointer_x_q64",
  "pointer_y_q64", "pointer_buttons", "wheel_dx_q64", "wheel_dy_q64", "lifecycle_event",
  "frame_no", "frame_kind", "step_status", "node_count", "text_run_count", "text_round",
  "draw_cmd_count", "text_bytes_len", "overflow_nodes", "overflow_cmds", "overflow_text",
  "duplicate_key_node", "unclosed_containers", "unlabelled_interactive",
];

export const COLUMN_FIELDS = [
  "parent", "prev", "kind", "w_mode", "h_mode", "align_main", "align_cross", "wrap_flag",
  "clip_flag", "key_id", "msg_idx", "spec_w", "spec_h", "min_w", "max_w", "min_h", "max_h",
  "pad_l", "pad_r", "pad_t", "pad_b", "gap", "aux0", "aux1", "bg_rgba", "border_rgba",
  "border_w", "radius", "fg_rgba", "font_q64", "text_w", "text_h", "text_max_w", "meas_w",
  "meas_h", "out_x", "out_y", "out_w", "out_h", "work0", "work1", "work2", "work3",
  "clip_x0", "clip_y0", "clip_x1", "clip_y1", "clip_stack", "text_runs", "draw_cmds",
  "text_bytes",
];

export const A11Y_SLICES = ["role", "interactive", "focusable", "checked", "key_off", "key_len", "name_off", "name_len"];
export const A11Y_FIELDS = [...A11Y_SLICES, "meta_bytes", "meta_len", "overflow_meta", "unlabelled_node", "unclosed_node"];

export const ENGINE_FIELDS = [
  "pending_kind", "last_executed_kind", "sim_time_ms", "idle_ticks", "frames_rendered",
  "paint_frames", "relayout_frames", "rebuild_frames", "focused_node", "focused_key",
  "hovered_node", "pressed_node", "viewport_w_q64", "viewport_h_q64", "scale_q64",
];

export const APP_FIELDS = [
  "count", "active_mask", "done_mask", "filter", "scroll_y",
  "caret", "anchor", "comp_start", "comp_end", "text",
];
export const TEXT_CAP = 256;
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

const SLICE_DEFAULTS = {
  parent: NO_NODE, prev: NO_NODE, msg_idx: NO_NODE, font_q64: DEFAULT_FONT_Q64,
  text_w: UNMEASURED, text_h: UNMEASURED, text_max_w: UNMEASURED,
};

const PAGE = 65536;

class Arena {
  constructor(memory) {
    this.memory = memory;
    this.cursor = memory.grow(0) * PAGE;
    // Everything below the first grown page belongs to the Wasm stack/data.
    this.cursor = memory.buffer.byteLength;
    memory.grow(1);
    this.limit = memory.buffer.byteLength;
  }

  alloc(bytes) {
    const start = (this.cursor + 7) & ~7;
    const end = start + bytes;
    if (end > this.limit) {
      this.memory.grow(Math.ceil((end - this.limit) / PAGE));
      this.limit = this.memory.buffer.byteLength;
    }
    this.cursor = end;
    return start;
  }
}

// A packed struct of 8-byte word slots; slice fields take two words.
class Struct {
  constructor(session, fields, kinds = {}) {
    this.session = session;
    this.fields = fields;
    this.offsets = {};
    let off = 0;
    for (const f of fields) {
      this.offsets[f] = off;
      off += kinds[f] === "slice" ? 16 : 8;
    }
    this.ptr = session.arena.alloc(off);
  }

  get dv() {
    return this.session.dv;
  }

  get(field) {
    return Number(this.dv.getBigInt64(this.ptr + this.offsets[field], true));
  }

  set(field, value) {
    this.dv.setBigInt64(this.ptr + this.offsets[field], BigInt(value), true);
  }

  sliceLen(field) {
    return Number(this.dv.getBigInt64(this.ptr + this.offsets[field] + 8, true));
  }

  setSlice(field, dataPtr, len) {
    const o = this.ptr + this.offsets[field];
    this.dv.setUint32(o, dataPtr >>> 0, true);
    this.dv.setUint32(o + 4, 0, true);
    this.dv.setBigInt64(o + 8, BigInt(len), true);
  }
}

export class UiSession {
  static async create(wasmBytes, opts) {
    const mod = await WebAssembly.compile(wasmBytes);
    const imports = WebAssembly.Module.imports(mod);
    if (imports.length !== 0) {
      throw new Error(`trout-ui wasm must have zero imports, got ${JSON.stringify(imports)}`);
    }
    const instance = await WebAssembly.instantiate(mod, {});
    return new UiSession(instance.exports, opts);
  }

  constructor(exports, { measure, width = 640, height = 480, scale = 1, nodeCap = 256, cmdCap = 1024, textCap = 16384, metaCap = 16384 } = {}) {
    if (exports.ui_abi() !== 1n) throw new Error("trout-ui web ABI mismatch");
    this.x = exports;
    this.memory = exports.memory;
    this.measure = measure;
    this.arena = new Arena(this.memory);
    this.nodeCap = nodeCap;

    this.header = new Struct(this, HEADER_FIELDS);
    const colKinds = Object.fromEntries(COLUMN_FIELDS.map((f) => [f, "slice"]));
    this.cols = new Struct(this, COLUMN_FIELDS, colKinds);
    const a11yKinds = Object.fromEntries([...A11Y_SLICES, "meta_bytes"].map((f) => [f, "slice"]));
    this.a11y = new Struct(this, A11Y_FIELDS, a11yKinds);
    this.engine = new Struct(this, ENGINE_FIELDS);
    this.app = new Struct(this, APP_FIELDS, { text: "slice" });

    this.colData = {};
    for (const f of COLUMN_FIELDS) {
      let words = nodeCap;
      if (f === "clip_stack") words = 64;
      else if (f === "text_runs") words = nodeCap * TEXT_RUN_STRIDE;
      else if (f === "draw_cmds") words = cmdCap * DRAW_CMD_STRIDE;
      if (f === "text_bytes") {
        const p = this.arena.alloc(textCap);
        this.cols.setSlice(f, p, textCap);
        this.textBytesPtr = p;
        continue;
      }
      const p = this.arena.alloc(words * 8);
      this.cols.setSlice(f, p, words);
      this.colData[f] = { ptr: p, len: words };
      if (f in SLICE_DEFAULTS) this.fillColumn(f, SLICE_DEFAULTS[f]);
    }
    for (const f of A11Y_SLICES) {
      const p = this.arena.alloc(nodeCap * 8);
      this.a11y.setSlice(f, p, nodeCap);
      this.colData[`a11y.${f}`] = { ptr: p, len: nodeCap };
    }
    this.metaPtr = this.arena.alloc(metaCap);
    this.a11y.setSlice("meta_bytes", this.metaPtr, metaCap);
    this.a11y.set("unlabelled_node", NO_NODE);
    this.a11y.set("unclosed_node", NO_NODE);
    for (let i = 0; i < nodeCap; i += 1) this.setCol("a11y.checked", i, -1);

    this.textPtr = this.arena.alloc(TEXT_CAP);
    const textHeader = this.arena.alloc(16);
    this.dv.setUint32(textHeader, this.textPtr, true);
    this.dv.setUint32(textHeader + 4, 0, true);
    this.dv.setBigInt64(textHeader + 8, 0n, true);
    this.x.ui_app_init(this.app.ptr, textHeader);
    this.x.ui_header_init(this.header.ptr, BigInt(width * Q64), BigInt(height * Q64));
    this.x.ui_engine_init(this.engine.ptr, BigInt(width * Q64), BigInt(height * Q64), BigInt(Q64));
    this.scale = scale;
    this.lastError = 0;
  }

  get dv() {
    return new DataView(this.memory.buffer);
  }

  fillColumn(name, value) {
    const c = this.colData[name];
    const dv = this.dv;
    for (let i = 0; i < c.len; i += 1) dv.setBigInt64(c.ptr + i * 8, BigInt(value), true);
  }

  getCol(name, i) {
    const c = this.colData[name];
    return Number(this.dv.getBigInt64(c.ptr + i * 8, true));
  }

  setCol(name, i, value) {
    const c = this.colData[name];
    this.dv.setBigInt64(c.ptr + i * 8, BigInt(value), true);
  }

  bytes(ptr, len) {
    return new Uint8Array(this.memory.buffer, ptr, len);
  }

  text(off, len) {
    return new TextDecoder().decode(this.bytes(this.textBytesPtr + off, len));
  }

  meta(off, len) {
    return new TextDecoder().decode(this.bytes(this.metaPtr + off, len));
  }

  get nodeCount() {
    return this.header.get("node_count");
  }

  // Flat `[op,x,y,w,h,a0..a5,node]` commands, 1/64 pt units.
  drawList() {
    const n = this.header.get("draw_cmd_count");
    const c = this.colData.draw_cmds;
    return new BigInt64Array(this.memory.buffer, c.ptr, n * DRAW_CMD_STRIDE);
  }

  resize(width, height, scale = 1) {
    this.x.ui_resize(
      this.engine.ptr,
      this.header.ptr,
      BigInt(Math.round(width * Q64)),
      BigInt(Math.round(height * Q64)),
      BigInt(Math.round(scale * Q64)),
    );
  }

  fulfillText() {
    const count = this.header.get("text_run_count");
    const r = this.colData.text_runs;
    const dv = this.dv;
    for (let i = 0; i < count; i += 1) {
      const base = r.ptr + i * TEXT_RUN_STRIDE * 8;
      const word = (k) => Number(dv.getBigInt64(base + k * 8, true));
      const node = word(0);
      const text = this.text(word(1), word(2));
      const { w, h } = this.measure(text, word(3) / Q64, word(4) > 0 ? word(4) / Q64 : 0);
      this.setCol("text_w", node, Math.ceil(w * Q64));
      this.setCol("text_h", node, Math.ceil(h * Q64));
    }
  }

  layout() {
    let status = Number(this.x.ui_layout(this.header.ptr, this.cols.ptr));
    for (let round = 0; status === STEP_NEEDS_TEXT && round < 3; round += 1) {
      this.fulfillText();
      status = Number(this.x.ui_layout(this.header.ptr, this.cols.ptr));
    }
    if (status !== STEP_DONE) throw new Error(`layout failed with status ${status}`);
  }

  rebuild() {
    const err = Number(this.x.ui_build(this.app.ptr, this.header.ptr, this.cols.ptr, this.a11y.ptr));
    if (err !== 0) throw new Error(`ui_build failed with ${err}`);
    this.layout();
    this.x.ui_sync_focus(this.engine.ptr, this.header.ptr, this.cols.ptr, this.a11y.ptr);
    this.x.ui_draw(this.header.ptr, this.cols.ptr);
  }

  // Runs one frame honoring the engine's pending kind. Returns the executed
  // kind (`FRAME_IDLE` means nothing changed, so a host can stay at 0 fps).
  frame() {
    const kind = this.engine.get("pending_kind");
    if (kind === FRAME_IDLE) return FRAME_IDLE;
    if (kind >= FRAME_REBUILD) {
      this.rebuild();
    } else if (kind === FRAME_RELAYOUT) {
      this.header.set("text_round", 0);
      this.layout();
      this.x.ui_draw(this.header.ptr, this.cols.ptr);
    } else {
      this.x.ui_draw(this.header.ptr, this.cols.ptr);
    }
    this.engine.set("pending_kind", FRAME_IDLE);
    this.engine.set("last_executed_kind", kind);
    this.engine.set("frames_rendered", this.engine.get("frames_rendered") + 1);
    return kind;
  }

  activate(node) {
    if (node < 0) return false;
    const ran = Number(this.x.ui_activate(this.app.ptr, this.header.ptr, this.cols.ptr, this.a11y.ptr, BigInt(node)));
    return ran === 1;
  }

  // Pointer coordinates are CSS px relative to the canvas.
  pointer(phase, x, y) {
    const node = Number(this.x.ui_pointer(
      this.engine.ptr, this.header.ptr, this.cols.ptr, this.a11y.ptr,
      BigInt(Math.round(x * Q64)), BigInt(Math.round(y * Q64)), BigInt(phase),
    ));
    return this.activate(node);
  }

  key(code, shift = false) {
    const node = Number(this.x.ui_key(
      this.engine.ptr, this.header.ptr, this.cols.ptr, this.a11y.ptr, BigInt(code), shift ? 1n : 0n,
    ));
    return this.activate(node);
  }

  // Pushes the DOM input proxy state into the app. Offsets are UTF-16 code
  // units (as the DOM reports them) and are converted to UTF-8 byte offsets;
  // `comp` is `[start, end]` while an IME composition is active.
  setText(value, selStart, selEnd, comp = null) {
    const bytes = textEncoder.encode(value);
    if (bytes.length > TEXT_CAP) return false;
    const u8 = (n) => textEncoder.encode(value.slice(0, n)).length;
    new Uint8Array(this.memory.buffer, this.textPtr, bytes.length).set(bytes);
    this.app.setSlice("text", this.textPtr, bytes.length);
    const r = Number(this.x.ui_text_set(
      this.app.ptr, BigInt(u8(selEnd)), BigInt(u8(selStart)),
      BigInt(comp ? u8(comp[0]) : -1), BigInt(comp ? u8(comp[1]) : -1),
    ));
    if (r < 0) return false;
    this.engine.set("pending_kind", Math.max(this.engine.get("pending_kind"), FRAME_REBUILD));
    return true;
  }

  // Current text-edit state with UTF-8 offsets converted back to UTF-16.
  textEdit() {
    const len = this.app.sliceLen("text");
    const bytes = new Uint8Array(this.memory.buffer, this.textPtr, len);
    const value = textDecoder.decode(bytes);
    const u16 = (off) => (off < 0 ? -1 : textDecoder.decode(bytes.subarray(0, off)).length);
    const cs = this.app.get("comp_start");
    return {
      value,
      caret: u16(this.app.get("caret")),
      anchor: u16(this.app.get("anchor")),
      composition: cs < 0 ? null : [u16(cs), u16(this.app.get("comp_end"))],
    };
  }

  focus(node) {
    const key = node >= 0 ? this.getCol("key_id", node) : 0;
    this.engine.set("focused_node", node);
    this.engine.set("focused_key", key);
    this.engine.set("pending_kind", Math.max(this.engine.get("pending_kind"), FRAME_PAINT));
  }

  // Accessibility nodes (one per focusable/interactive/labelled node) in tree order.
  a11yNodes() {
    const out = [];
    const n = this.nodeCount;
    const edit = this.textEdit();
    for (let i = 0; i < n; i += 1) {
      const role = this.getCol("a11y.role", i);
      const interactive = this.getCol("a11y.interactive", i) !== 0;
      if (role === 0 && !interactive) continue;
      const nameLen = this.getCol("a11y.name_len", i);
      const keyLen = this.getCol("a11y.key_len", i);
      const checked = this.getCol("a11y.checked", i);
      out.push({
        index: i,
        role: ROLE_NAMES[role] ?? "none",
        interactive,
        focusable: this.getCol("a11y.focusable", i) !== 0,
        checked: checked < 0 ? null : checked !== 0,
        name: nameLen > 0 ? this.meta(this.getCol("a11y.name_off", i), nameLen) : "",
        keyPath: keyLen > 0 ? this.meta(this.getCol("a11y.key_off", i), keyLen) : "",
        ...(ROLE_NAMES[role] === "textbox"
          ? { value: edit.value, selStart: Math.min(edit.anchor, edit.caret), selEnd: Math.max(edit.anchor, edit.caret) }
          : {}),
        parent: this.getCol("parent", i),
        x: this.getCol("out_x", i) / Q64,
        y: this.getCol("out_y", i) / Q64,
        w: this.getCol("out_w", i) / Q64,
        h: this.getCol("out_h", i) / Q64,
      });
    }
    return out;
  }

  get focusedNode() {
    return this.engine.get("focused_node");
  }

  get hoveredNode() {
    return this.engine.get("hovered_node");
  }

  get pressedNode() {
    return this.engine.get("pressed_node");
  }
}
