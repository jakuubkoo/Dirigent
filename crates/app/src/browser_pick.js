function () {
  const el = this.nodeType === 1 ? this : this.parentElement;
  const cut = (s, n) => (s.length > n ? s.slice(0, n) + "…" : s);
  // Not `e.id`: in a form with a field named "id" that is the field.
  const id = (e) => e.getAttribute("id");
  const label = (e) =>
    e.localName + (id(e) ? "#" + id(e) : "") + [...e.classList].slice(0, 6).map((c) => "." + c).join("");
  const path = [];
  for (let e = el; e; e = e.parentElement) {
    if (id(e)) {
      path.unshift("#" + CSS.escape(id(e)));
      break;
    }
    const same = e.parentElement ? [...e.parentElement.children].filter((c) => c.localName === e.localName) : [];
    path.unshift(e.localName + (same.length > 1 ? `:nth-of-type(${same.indexOf(e) + 1})` : ""));
  }
  const parents = [];
  for (let e = el.parentElement; e && parents.length < 4; e = e.parentElement) parents.push(cut(label(e), 200));

  const css = getComputedStyle(el);
  const plain = ["", "none", "normal", "auto", "0px", "static", "visible", "rgba(0, 0, 0, 0)", "start", "0"];
  const styles = [
    "display", "position", "width", "height", "margin", "padding", "gap", "flex-direction", "align-items",
    "justify-content", "grid-template-columns", "color", "background-color", "background-image", "border",
    "border-radius", "box-shadow", "font-family", "font-size", "font-weight", "line-height", "letter-spacing",
    "text-align", "text-transform", "opacity", "overflow", "z-index", "transform", "transition",
  ]
    .map((k) => [k, cut(css.getPropertyValue(k), 200)])
    .filter(([k, v]) => !plain.includes(v) && !(k === "border" && v.startsWith("0px")) && !(k === "opacity" && v === "1"));

  // Where it is in the source, if the framework's dev build says: React up to 18, Svelte, Vue (the file only).
  let source = null;
  let component = null;
  try {
    for (let e = el; e && !source; e = e.parentElement) {
      const svelte = e.__svelte_meta && e.__svelte_meta.loc;
      if (svelte) source = `${svelte.file}:${svelte.line}`;
      const vue = e.__vueParentComponent && e.__vueParentComponent.type;
      if (vue && vue.__file) {
        source = vue.__file;
        component = component || vue.__name || vue.name || null;
      }
      const key = Object.keys(e).find((k) => k.startsWith("__reactFiber$"));
      if (!key) continue;
      for (let f = e[key]; f && !(source && component); f = f.return) {
        const at = f._debugSource;
        if (at && !source) source = `${at.fileName}:${at.lineNumber}`;
        const type = f.type && (f.type.render || f.type.type || f.type);
        if (!component && typeof type === "function") component = type.displayName || type.name || null;
      }
      break;
    }
  } catch {}

  const box = el.getBoundingClientRect();
  return JSON.stringify({
    label: cut(label(el), 300),
    selector: cut(path.join(" > "), 500),
    parents,
    text: cut((el.innerText || "").trim(), 120),
    html: cut(el.outerHTML, 3000),
    styles,
    source: source && cut(String(source), 300),
    component: component && cut(String(component), 100),
    x: box.x + scrollX,
    y: box.y + scrollY,
    w: box.width,
    h: box.height,
    top: window.top === window,
  });
}
