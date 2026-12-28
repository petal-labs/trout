# Trout UI Agent Skill (`trout-ui`)

Build, verify, inspect, lint, and test complete Trout UI applications **headlessly with no window** using `packages/trout-ui`, `trout ui`, and `trout mcp`.

`trout-ui` is a pure, zero-effect, strictly verified columnar UI core: apps depend on it with **zero `allow_effects`** and **zero `[trust]` / `@unverified` grants**.

---

## 1. Project Setup (`trout.toml`)

Add `trout-ui` as a dependency with strict verification enabled and zero trust exemptions:

```toml
[package]
name = "my-todo"
version = "0.1.0"
entry = "src/main.tr"

[dependencies]
ui = { path = "path/to/packages/trout-ui" }

[verify]
rlimit = 500_000
strict = true

[trust]
modules = []
```

To enable `trout ui ...` and the 4 UI MCP tools (`trout_ui_snapshot`, `trout_ui_act`, `trout_ui_lint`, `trout_ui_preview`) through `trout mcp` (C10 external plugin discovery), put `packages/trout-ui/bin/trout-ui` on `PATH`, symlink it into `.trout/bin/trout-ui`, or set `TROUT_PLUGIN_PATH=packages/trout-ui/bin`.

---

## 2. The Four Trout UI API Rules (CI-Enforced)

1. **One argument order everywhere:** `(key, [content], opts, [msg])`.
   - Containers: `(key: Str, opts: frame::Opts) -> ContainerToken`, closed with `v.end(token)`.
   - Content leaves: `(key: Str, content, opts: frame::Opts) -> i64`.
   - Interactive leaves: `(key: Str, content: Str, opts: frame::Opts, msg: Msg) -> i64`.
2. **One way to do each thing:** no styled/indexed/closure variants of the same widget; customize appearance and state via value-type `frame::Opts` builders.
3. **Every interactive node has a mandatory non-empty `key` and accessibility `content` (label):** its full slash-separated key path (e.g. `root/header/add`, `root/list/item_0/toggle`) is its stable identity for focus, hit testing, `trout ui act`, and lint diagnostics.
4. **Failures are loud in tests:** duplicate sibling keys, unclosed containers, column/buffer overflows, and unlabelled interactive controls fail `test_host::drive_frame` / `eng.step` and report the exact offending `key_path` via `inspect::invariant_diagnostic`.

---

## 3. Core Widgets, Options, and Frame Engine Reference

### Widgets on `ui::view::View[Msg]`

| Method | Signature | Role |
| --- | --- | --- |
| `v.row` / `v.col` / `v.stack` / `v.box_node` | `(key: Str, opts: frame::Opts) -> ContainerToken` | `group` |
| `v.scroll` | `(key: Str, opts: frame::Opts) -> ContainerToken` | `list` (auto-clips) |
| `v.grid` | `(key: Str, opts: frame::Opts) -> ContainerToken` | `grid` |
| `v.end` | `(token: ContainerToken)` | Closes open container |
| `v.text` | `(key: Str, content: Str, opts: frame::Opts) -> i64` | `text` |
| `v.text_i64` | `(key: Str, content: i64, opts: frame::Opts) -> i64` | `text` |
| `v.image` | `(key: Str, content: i64, opts: frame::Opts) -> i64` | `image` |
| `v.button` | `(key: Str, content: Str, opts: frame::Opts, msg: Msg) -> i64` | `button` (interactive, focusable) |
| `v.checkbox` | `(key: Str, content: Str, opts: frame::Opts, msg: Msg) -> i64` | `checkbox` (interactive, focusable, uses `opts.with_checked(bool)`) |

### Units & `frame::Opts` Builders

- All coordinates and sizes use `1/64 pt` integers via `frame::pt(n)` (and `frame::Q64` = `1 pt`).
- `frame::default_opts()` starts as hug-width, hug-height, transparent background, light text (`0xe6edf3ff`, `14 pt`).
- Chain builders cleanly:
  - Sizing: `.with_w(frame::pt(120))`, `.with_h(frame::pt(28))`, `.with_fill()`, `.with_fill_w()`, `.with_fill_h()`, `.with_bounds(min_w, max_w, min_h, max_h)`
  - Spacing & layout: `.with_pad(frame::pt(8))`, `.with_pad_edges(t, r, b, l)`, `.with_gap(frame::pt(8))`, `.with_align(main, cross)`, `.with_wrap()`, `.with_clip()`, `.with_scroll(sx, sy)`, `.with_grid(cols, row_h)`
  - Visuals & state: `.with_bg(rgba)`, `.with_fg(rgba, font_q64)`, `.with_border(w_q64, rgba, radius_q64)`, `.with_checked(bool)`

### Four Frame Kinds, Hit Testing, Focus, and 0-FPS Idle

- `engine::new_engine(viewport_w_q64, viewport_h_q64, scale_q64)` manages:
  - **`FRAME_IDLE` (0 fps):** `eng.step(dt_ms, mut hdr, mut fc)` advances `sim_time_ms` and increments `idle_ticks` while performing **0 layout passes, 0 draw passes, and 0 `frames_rendered` increments**.
  - **`FRAME_PAINT`:** hover/focus changes or `LIFECYCLE_SURFACE_LOST`/`RESUME` repaint draw commands without re-running layout.
  - **`FRAME_RELAYOUT`:** `eng.handle_resize(w, h, scale)` (only when dimensions actually change) re-runs layout + `NeedsText` + draw without rebuilding the view tree.
  - **`FRAME_REBUILD`:** activating an interactive control promotes to `FRAME_REBUILD`; call `app.draw(mut v)` and `eng.sync_focus_after_rebuild(hdr, fc, ac)` to preserve focus by 64-bit `key_id`.
- **Hit testing:** `engine::hit_test(hdr, fc, ac, x_q64, y_q64)` returns the topmost visible interactive node respecting ancestor scroll/clip rects; `eng.handle_pointer(hdr, fc, ac, x, y, phase)` drives hover/press/click.
- **Keyboard focus:** `eng.handle_key(hdr, fc, ac, key_code, shift)` handles `KEY_TAB`, `KEY_UP`/`KEY_DOWN`/`KEY_LEFT`/`KEY_RIGHT`, `KEY_HOME`/`KEY_END`, `KEY_ENTER`/`KEY_SPACE` (activates focused node), and `KEY_ESCAPE` (clears focus).

---

## 4. Headless Agent Loop (CLI & MCP)

| CLI Command | MCP Tool | Purpose |
| --- | --- | --- |
| `trout ui snapshot --json` | `trout_ui_snapshot` | Laid-out accessibility tree (`key_path`, `role`, `name`, integer `rect`, `focused`, `checked`, `invariants`) |
| `trout ui act <key-path>` | `trout_ui_act` | Trigger interactive node, returning dispatched `message`, `frame_kind`, `state`, and updated `snapshot` |
| `trout ui lint --json` | `trout_ui_lint` | Detect `UI_OVERFLOW`, `UI_CLIPPED_TEXT`, `UI_SMALL_TARGET` (`<24x24pt`), `UI_LOW_CONTRAST` (`<4.5:1`), and invariant errors with exact `key_path` |
| `trout ui preview` | `trout_ui_preview` | Static pure-Trout ANSI box-drawing preview for human inspection and golden diffs |

### Recommended Agent Workflow

```bash
# 1. Verify and run unit/headless tests (0 unknowns, 0 @unverified)
trout fmt --check src/*.tr
trout verify --strict --manifest trout.toml
trout test --manifest trout.toml

# 2. Inspect initial laid-out tree and lint for layout/a11y/contrast issues
trout ui snapshot --manifest trout.toml --viewport 640x360 --json
trout ui lint --manifest trout.toml --viewport 640x360 --json

# 3. Drive interactive flows headlessly across steps (stateless `--actions` or stateful `--session`)
trout ui act root/header/add --manifest trout.toml --session /tmp/todo.session.json --reset --json
trout ui act root/list/item_1/toggle --manifest trout.toml --session /tmp/todo.session.json --json
trout ui act root/filters/clear_done --manifest trout.toml --session /tmp/todo.session.json --json
trout ui snapshot --manifest trout.toml --session /tmp/todo.session.json --json

# 4. Human-readable ANSI layout preview (optional)
trout ui preview --manifest trout.toml --cols 64 --rows 18
```

### Lint Guidelines (Pass With 0 Issues)

- Keep every `button` / `checkbox` at least `24x24 pt` (recommended `with_h(frame::pt(28))` and comfortable horizontal padding).
- Ensure text `fg_rgba` against its nearest opaque ancestor `bg_rgba` (default canvas `0x0d1117ff`) meets WCAG 2.1 AA **>= 4.5:1** contrast (e.g. `0xf0f6fcff` or `0xffffffff` on `0x0d1117ff` / `0x161b22ff` / `0x21262dff` / `0x1f6febff` / `0xb62324ff`).
- Never let a child overflow a non-clipping parent or the viewport; put variable-length lists inside `v.scroll(...)`.
- Avoid narrow fixed widths on single-line text that clip measured glyphs (use hug width or `.with_fill_w().with_wrap()`).

---

## 5. Complete Tested Headless Todo App Example

This complete application (also checked into `packages/trout-ui/examples/todo/src/main.tr`) verifies strictly (`trout verify --strict`), passes `trout test`, passes `trout ui lint` with `0` issues, runs at `0 fps` when idle over simulated time, and works with every `trout ui` / `trout mcp` tool:

```trout
use std::env
use std::fmt
use ui::frame
use ui::view
use ui::a11y
use ui::engine
use ui::inspect
use ui::test_host

const FILTER_ALL: i64 = 0
const FILTER_ACTIVE: i64 = 1
const FILTER_DONE: i64 = 2
const MAX_TODOS: i64 = 8

pub enum TodoMsg {
    AddTask,
    Toggle(i64),
    Delete(i64),
    SetFilter(i64),
    ClearDone,
}

pub struct TodoApp {
    pub count: i64,
    pub active_mask: i64,
    pub done_mask: i64,
    pub filter: i64,
}

fn bit_is_set(mask: i64, idx: i64) -> bool {
    if idx < 0 || idx >= 30 {
        return false
    }
    ((mask >> idx) & 1) != 0
}

fn bit_set(mask: i64, idx: i64) -> i64 {
    if idx < 0 || idx >= 30 { return mask }
    mask | (1 << idx)
}

fn bit_clear(mask: i64, idx: i64) -> i64 {
    if idx < 0 || idx >= 30 { return mask }
    mask & (~(1 << idx))
}

fn bit_toggle(mask: i64, idx: i64) -> i64 {
    if idx < 0 || idx >= 30 { return mask }
    mask ^ (1 << idx)
}

fn task_label(idx: i64) -> Str {
    if idx == 0 { "Write spec" }
    else if idx == 1 { "Run verifier" }
    else if idx == 2 { "Check UI lint" }
    else { "Follow-up task" }
}

fn item_key(idx: i64) -> Str {
    if idx == 0 { "item_0" }
    else if idx == 1 { "item_1" }
    else if idx == 2 { "item_2" }
    else if idx == 3 { "item_3" }
    else if idx == 4 { "item_4" }
    else if idx == 5 { "item_5" }
    else if idx == 6 { "item_6" }
    else { "item_7" }
}

fn msg_name(m: TodoMsg) -> Str {
    match m {
        AddTask => "AddTask",
        Toggle(_) => "Toggle",
        Delete(_) => "Delete",
        SetFilter(_) => "SetFilter",
        ClearDone => "ClearDone",
    }
}

pub fn new_todo_app() -> TodoApp {
    TodoApp { count: 3, active_mask: 7, done_mask: 1, filter: FILTER_ALL }
}

impl TodoApp {
    pub fn total_items(self) -> i64 {
        let mut n: i64 = 0
        for i in 0..MAX_TODOS {
            if bit_is_set(self.active_mask, i) { n = n +% 1 }
        }
        n
    }

    pub fn remaining_items(self) -> i64 {
        let mut n: i64 = 0
        for i in 0..MAX_TODOS {
            if bit_is_set(self.active_mask, i) && !bit_is_set(self.done_mask, i) {
                n = n +% 1
            }
        }
        n
    }

    pub fn update(mut self, m: TodoMsg) {
        match m {
            AddTask => {
                if self.count < MAX_TODOS {
                    self.active_mask = bit_set(self.active_mask, self.count)
                    self.done_mask = bit_clear(self.done_mask, self.count)
                    self.count = self.count +% 1
                }
            },
            Toggle(idx) => {
                if bit_is_set(self.active_mask, idx) {
                    self.done_mask = bit_toggle(self.done_mask, idx)
                }
            },
            Delete(idx) => {
                self.active_mask = bit_clear(self.active_mask, idx)
                self.done_mask = bit_clear(self.done_mask, idx)
            },
            SetFilter(f) => { self.filter = f },
            ClearDone => {
                for i in 0..MAX_TODOS {
                    if bit_is_set(self.done_mask, i) {
                        self.active_mask = bit_clear(self.active_mask, i)
                        self.done_mask = bit_clear(self.done_mask, i)
                    }
                }
            },
        }
    }

    pub fn draw(self, mut v: view::View[TodoMsg]) {
        let root = v.col("root", frame::default_opts().with_fill().with_bg(0x0d1117ff).with_pad(frame::pt(12)).with_gap(frame::pt(10)).with_border(frame::Q64, 0x30363dff, frame::pt(4)))
        let hdr = v.row("header", frame::default_opts().with_fill_w().with_h(frame::pt(36)).with_pad(frame::pt(4)).with_gap(frame::pt(10)).with_align(frame::ALIGN_SPACE_BETWEEN, frame::ALIGN_CENTER).with_bg(0x161b22ff))
        let _ = v.text("title", "Trout Todo", frame::default_opts().with_fg(0xf0f6fcff, frame::pt(14)))
        let _ = v.text_i64("remaining", self.remaining_items(), frame::default_opts().with_fg(0xf0f6fcff, frame::pt(14)))
        let primary = frame::default_opts().with_h(frame::pt(28)).with_pad_edges(frame::pt(4), frame::pt(10), frame::pt(4), frame::pt(10)).with_bg(0x1f6febff).with_fg(0xffffffff, frame::pt(14))
        let _ = v.button("add", "Add Task", primary, AddTask)
        v.end(hdr)
        let list = v.scroll("list", frame::default_opts().with_fill().with_scroll(0, 0).with_pad(frame::pt(6)).with_gap(frame::pt(6)).with_bg(0x161b22ff))
        let del_btn = frame::default_opts().with_w(frame::pt(72)).with_h(frame::pt(28)).with_pad_edges(frame::pt(4), frame::pt(8), frame::pt(4), frame::pt(8)).with_bg(0xb62324ff).with_fg(0xffffffff, frame::pt(14))
        for i in 0..MAX_TODOS {
            if bit_is_set(self.active_mask, i) {
                let done = bit_is_set(self.done_mask, i)
                let show = self.filter == FILTER_ALL || (self.filter == FILTER_ACTIVE && !done) || (self.filter == FILTER_DONE && done)
                if show {
                    let row_tok = v.row(item_key(i), frame::default_opts().with_fill_w().with_h(frame::pt(32)).with_gap(frame::pt(8)))
                    let chk = frame::default_opts().with_fill_w().with_h(frame::pt(28)).with_pad_edges(frame::pt(4), frame::pt(8), frame::pt(4), frame::pt(8)).with_bg(0x21262dff).with_fg(0xf0f6fcff, frame::pt(14)).with_checked(done)
                    let _ = v.checkbox("toggle", task_label(i), chk, Toggle(i))
                    let _ = v.button("delete", "Delete", del_btn, Delete(i))
                    v.end(row_tok)
                }
            }
        }
        v.end(list)
        v.end(root)
    }
}
```

### Headless Protocol for `trout ui` Integration

To make any app inspectable by `trout ui snapshot|act|lint|preview` and `trout mcp`, read these environment variables in `pub fn main() -> i64 ! IO, Env`:
- `TROUT_UI_MODE`: `"snapshot"`, `"act"`, `"lint"`, or `"preview"` (default `"preview"`).
- `TROUT_UI_VIEWPORT`: `"WxH"` in points (parse with `inspect::parse_viewport_pt(s, 640, 360)`).
- `TROUT_UI_ACTIONS`: comma-separated key paths to replay deterministically before executing the current command.
- `TROUT_UI_KEY_PATH`: target key path for `act` mode (dispatch with `eng.act_on_key_path(hdr, fc, ac, key_path)` and `v.message_at(ev.activated_node)`, then print `inspect::act_json(...)`).
- `TROUT_UI_COLS`, `TROUT_UI_ROWS`, `TROUT_UI_COLOR`: terminal preview dimensions and ANSI color toggle for `ansi::render_ansi_preview`.

See the complete runnable reference implementation in `packages/trout-ui/examples/todo/src/main.tr`.

## Terminal host (`trout-ui-tty`)

`packages/trout-ui-tty` renders the same frames in a real terminal: `host::enter_sequence`/`reset_sequence` manage the alt screen, cursor and SGR mouse; `input::parse` decodes keys and mouse; `render::Screen` paints draw commands to a cell grid and emits minimal diffs. The root manifest must grant `allow_effects = ["IO", "Async", "Process"]` on the dependency. See `packages/trout-ui/examples/todo-tty`. The example runs the shared `ui::todo` app, including wheel scrolling; text editing is not yet supported in this host.

## Web host (`trout-ui-web`)

`packages/trout-ui-web/web/` hosts the freestanding Wasm core (`packages/trout-ui/src/web.tr`, zero imports; the demo app itself lives in the shared `ui::todo` module): `session.mjs` owns memory and the NeedsText measure loop, `canvas2d.mjs` is the stateless Canvas 2D renderer, `a11y.mjs` mirrors accessibility nodes into DOM elements, and `app.mjs`/`index.html` wire input and on-demand frames. `trout ui png [--viewport WxH] [-o FILE]` renders the demo headlessly (needs Playwright + Chromium). Build the core from `packages/trout-ui/src` with the multi-file `trout build --target wasm32-unknown-unknown` recipe in `crates/trout-cli/tests/ui_web.rs`. `View::text_field` is a single-line textbox: a hidden DOM `<input>` proxy (`a11y.mjs`) owns IME composition, selection and clipboard and pushes state through `UiSession.setText` / `ui_text_set` (the host sets the text slice length) (UTF-16 to UTF-8 offsets; the core snaps to character boundaries via `edit.tr`), while `canvas2d.mjs` paints caret, selection and composition underline. Tested with Node and CDP-driven composition in headless Chromium, not a real OS IME. `webgpu.mjs` is the primary renderer (instanced rects plus a glyph atlas; `app.mjs` picks it before touching any 2D context and swaps in a fresh canvas with Canvas 2D on device loss); force a backend with `?renderer=webgpu|canvas2d|auto` or `trout ui png --renderer`. The caret overlay is a transparent 2D canvas above the WebGPU one.
