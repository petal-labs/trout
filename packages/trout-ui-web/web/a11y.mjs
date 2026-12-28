// DOM accessibility mirror: one real element per interactive/labelled node,
// positioned over the canvas so screen readers, find-in-page and AT focus work.
export class A11yMirror {
  constructor(root, onActivate, onFocus, onInput = () => {}, onTabEscape = () => false) {
    this.root = root;
    this.onActivate = onActivate;
    this.onFocus = onFocus;
    this.onInput = onInput;
    this.onTabEscape = onTabEscape;
    this.root.setAttribute("role", "application");
    this.root.setAttribute("aria-label", "Trout UI");
    this.byKey = new Map();
  }

  sync(nodes, focusedNode) {
    const live = new Set();
    for (const n of nodes) {
      const id = n.keyPath || `node:${n.index}`;
      live.add(id);
      let el = this.byKey.get(id);
      if (!el) {
        el = this.create(n);
        this.byKey.set(id, el);
        this.root.appendChild(el);
      }
      el.dataset.node = String(n.index);
      Object.assign(el.style, {
        position: "absolute",
        left: `${n.x}px`,
        top: `${n.y}px`,
        width: `${n.w}px`,
        height: `${n.h}px`,
        opacity: "0",
        margin: "0",
        padding: "0",
        border: "0",
        font: "inherit",
        overflow: "hidden",
      });
      if (n.name) el.setAttribute("aria-label", n.name);
      if (n.role === "checkbox") el.setAttribute("aria-checked", String(!!n.checked));
      el.tabIndex = n.focusable ? 0 : -1;
      if (n.role === "textbox" && el.dataset.composing !== "1") {
        el.style.opacity = "0.01";
        if (n.value !== undefined && el.value !== n.value) el.value = n.value;
        if (n.value !== undefined && el.selectionStart !== n.selStart) {
          el.setSelectionRange(n.selStart, n.selEnd);
        }
      }
      if (n.index === focusedNode && this.root.ownerDocument.activeElement !== el && n.focusable) {
        el.focus({ preventScroll: true });
      }
    }
    for (const [id, el] of this.byKey) {
      if (!live.has(id)) {
        el.remove();
        this.byKey.delete(id);
      }
    }
  }

  create(n) {
    const doc = this.root.ownerDocument;
    let el;
    if (n.role === "button") {
      el = doc.createElement("button");
      el.type = "button";
    } else if (n.role === "textbox") {
      el = doc.createElement("input");
      el.type = "text";
      this.wireText(el);
    } else if (n.role === "checkbox") {
      el = doc.createElement("div");
      el.setAttribute("role", "checkbox");
    } else {
      el = doc.createElement("div");
      el.setAttribute("role", n.role === "text" ? "note" : n.role === "none" ? "presentation" : n.role);
      if (n.name) el.textContent = n.name;
    }
    if (n.role === "textbox") {
      el.addEventListener("focus", () => this.onFocus(Number(el.dataset.node)));
    }
    if (n.interactive && n.role !== "textbox") {
      el.addEventListener("click", () => this.onActivate(Number(el.dataset.node)));
      el.addEventListener("focus", () => this.onFocus(Number(el.dataset.node)));
      el.addEventListener("keydown", (e) => {
        if (e.key === " " || e.key === "Enter") {
          e.preventDefault();
          e.stopPropagation();
          this.onActivate(Number(el.dataset.node));
        }
      });
    }
    return el;
  }

  // The browser owns IME: the hidden <input> receives composition, selection
  // and clipboard; every change is forwarded to the app as UTF-16 offsets.
  wireText(el) {
    const report = (composition) => {
      const end = el.selectionEnd ?? el.value.length;
      const start = el.selectionStart ?? end;
      const dir = el.selectionDirection === "backward";
      this.onInput(Number(el.dataset.node), el.value, dir ? end : start, dir ? start : end, composition);
    };
    el.addEventListener("compositionstart", () => {
      el.dataset.composing = "1";
    });
    // The input's value only reflects an update after compositionupdate, so
    // the composition range is derived from the following `input` event.
    el.addEventListener("compositionupdate", (e) => {
      el.dataset.compLen = String(e.data?.length ?? 0);
    });
    el.addEventListener("compositionend", () => {
      delete el.dataset.composing;
      delete el.dataset.compLen;
      report(null);
    });
    el.addEventListener("input", (e) => {
      if (e.isComposing) {
        const end = el.selectionEnd ?? el.value.length;
        report([Math.max(0, end - Number(el.dataset.compLen ?? 0)), end]);
      } else {
        report(null);
      }
    });
    el.addEventListener("select", () => {
      if (el.dataset.composing !== "1") report(null);
    });
    el.addEventListener("keyup", (e) => {
      if (e.key.startsWith("Arrow") || e.key === "Home" || e.key === "End") report(null);
    });
    el.addEventListener("keydown", (e) => {
      if (e.isComposing) return;
      if ((e.key === "Tab" || e.key === "Escape") && this.onTabEscape(e)) {
        e.preventDefault();
        e.stopPropagation();
      }
    });
  }
}
