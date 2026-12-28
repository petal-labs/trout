// DOM accessibility mirror: one real element per interactive/labelled node,
// positioned over the canvas so screen readers, find-in-page and AT focus work.
export class A11yMirror {
  constructor(root, onActivate, onFocus) {
    this.root = root;
    this.onActivate = onActivate;
    this.onFocus = onFocus;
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
    } else if (n.role === "checkbox") {
      el = doc.createElement("div");
      el.setAttribute("role", "checkbox");
    } else {
      el = doc.createElement("div");
      el.setAttribute("role", n.role === "text" ? "note" : n.role === "none" ? "presentation" : n.role);
      if (n.name) el.textContent = n.name;
    }
    if (n.interactive) {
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
}
