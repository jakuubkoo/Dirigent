async function () {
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

  const kept = new Map();
  // `read` of what `url` serves, once per pick: a bundle's map can be big.
  const load = (url, read) => {
    if (!kept.has(url)) {
      const got = fetch(url, { cache: "no-cache", signal: AbortSignal.timeout(1500) });
      kept.set(url, got.then((r) => (r.ok ? r[read]() : Promise.reject(r.status))));
    }
    return kept.get(url);
  };
  // Not fetched: the page's security policy may forbid it.
  const inline = (url) => {
    const data = url.slice(url.indexOf(",") + 1);
    if (!/^[^,]*;base64,/.test(url)) return JSON.parse(decodeURIComponent(data));
    return JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(data), (c) => c.charCodeAt(0))));
  };
  // Where a place in a served script, which made a `type`, is in the source: `src/Card.tsx:11`. Null: a
  // library's. Throws when no source map tells.
  const original = async (url, lineNo, column, type) => {
    // Next.js: code that ran on its server, and webpack's modules, have an address of their own.
    const own = url.match(/^about:\/\/React\/[^/]+\/(.*)\?\d+$/);
    const file = own ? decodeURI(own[1]) : url; // React encoded it once more
    let base = file;
    let map;
    let same = null; // the script is still the one the page ran; null: can't be told
    if (own || file.startsWith("webpack-internal:")) {
      map = await load("/__nextjs_source-map?filename=" + encodeURIComponent(file), "json");
    } else {
      const text = await load(file, "text");
      const ran = performance.getEntriesByName(file).find((e) => e.initiatorType !== "fetch" && e.decodedBodySize);
      if (ran) same = ran.decodedBodySize === new Blob([text]).size;
      const told = [...text.matchAll(/\/\/[#@] sourceMappingURL=(\S+)/g)].pop();
      if (!told) throw "no map";
      if (told[1].startsWith("data:")) map = inline(told[1]);
      else {
        base = new URL(told[1], file).href;
        map = await load(base, "json");
      }
    }
    let at = lineNo - 1;
    column -= 1;
    // A bundle's map has one for each module in it.
    if (map.sections) {
      const before = ({ offset: o }) => o.line < at || (o.line === at && o.column <= column);
      const s = map.sections.filter(before).pop();
      if (!s) throw "not in the map";
      if (s.offset.line === at) column -= s.offset.column;
      at -= s.offset.line;
      map = s.map;
    }
    // The mappings: numbers in base 64 with a sign and a continuation bit, each the difference to the one before.
    const digits = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const rows = map.mappings.split(";");
    let [source, row] = [0, 0];
    let found = null;
    for (let n = 0; n <= at && n < rows.length; n++) {
      let to = 0;
      for (const segment of rows[n].split(",")) {
        const numbers = [];
        let [value, shift] = [0, 0];
        for (const c of segment) {
          const d = digits.indexOf(c);
          value += (d & 31) << shift;
          shift += 5;
          if (d & 32) continue;
          numbers.push(value & 1 ? -(value >> 1) : value >> 1);
          [value, shift] = [0, 0];
        }
        if (!numbers.length) continue;
        to += numbers[0];
        if (numbers.length > 1) {
          source += numbers[1];
          row += numbers[2];
        }
        if (n === at && to <= column) found = numbers.length > 1 ? [source, row] : null;
      }
    }
    if (!found) throw "not in the map";
    if ((map.ignoreList || map.x_google_ignoreList || []).includes(found[0])) return null;
    let name = (map.sourceRoot || "") + map.sources[found[0]];
    if (/^(webpack|turbopack):/.test(name)) {
      name = name.replace(/^\w+:\/\/(.*?\/(?=\.\/)|[^/]*\/)/, "").replace(/^(\[project\]|\.)\//, "");
    } else {
      // Vite's `@fs` goes before a path outside its folder. Windows: `/C:/…`.
      name = new URL(name, base).href.replace(/^https?:\/\/[^/]*\/(.*?@fs(?=\/))?|^file:\/\//, "").replace(/^\/(?=[A-Za-z]:)/, "");
    }
    name = decodeURIComponent(name.replace(/[?#].*$/, ""));
    if (library(name)) return null;
    // React keeps the place an element first had, also when the code was edited since. So the line is sure in the same
    // script, or when it is the only one there now that makes such an element. A tag that is also in quotes may be a
    // variable's (`const Comp = "button"`), on any line.
    const line = found[1] + 1;
    if (same) return `${name}:${line}`;
    const code = (map.sourcesContent || [])[found[0]] || "";
    const tag = typeof type === "string" ? type.replace(/[^\w-]/g, "") : "";
    const jsx = new RegExp(`<${tag}(?![\\w.-])`);
    const fit = tag ? code.split("\n").flatMap((l, i) => (jsx.test(l) ? [i + 1] : [])) : [];
    const only = fit.length === 1 && !new RegExp(`(?<!\\btype=)["'\`]${tag}["'\`]`).test(code);
    if (only && fit[0] === line) return `${name}:${line}`;
    const near = only ? fit[0] : same === null && fit.includes(line) ? line : 0;
    return near ? `${name} (around line ${near})` : name;
  };
  const library = (path) => /(^|[/\\])node_modules[/\\]/.test(path);

  // Where it is in the source, if the framework's dev build says: React, Svelte, Vue (the line only with its devtools
  // plugin). An element a library made: where the app used that. What isn't sure isn't said: the elements around it may
  // well be in another file.
  let source = null;
  let component = null;
  let late = false;
  const named = (type) => {
    const t = type && (type.render || type.type || type);
    return typeof t === "function" ? t.displayName || t.name || null : null;
  };
  const react = async (fiber) => {
    for (let f = fiber; f && !source && !late; f = f.return) {
      // The component that wrote it; a production build only knows the one around it.
      const o = f._debugOwner;
      const name = o ? o.name || named(o.type) : named(f.type);
      if (name && !component) component = name;
      const old = f._debugSource; // up to React 18
      if (old && !library(old.fileName)) source = `${old.fileName}:${old.lineNumber}`;
      // Since React 19: the calls that made it, from React's own down to where React called the component.
      if (f._debugStack) {
        const calls = String(f._debugStack.stack).split("\n").filter((l) => /^\s+at /.test(l)).slice(1);
        const end = calls.findIndex((l) => /react.stack.bottom.frame/.test(l));
        // Of very many elements React doesn't keep them.
        if (end === 0) throw "not kept";
        // The first that isn't a library's: one may wrap React's (Emotion).
        for (const call of calls.slice(0, end < 0 ? 1 : end)) {
          const place = call.match(/^\s+at (?:.*? \()?((?:https?|about|webpack-internal|data):.*):(\d+):(\d+)\)?$/);
          if (place && !library(place[1])) source = await original(place[1], +place[2], +place[3], f.type);
          if (source) break;
        }
      }
      if (name && source) component = name;
    }
  };
  const svelte = (meta) => {
    let at = meta.loc;
    // A library's: the nearest use of a component that isn't in one.
    for (let p = meta.parent; at && library(at.file); p = p.parent) {
      if (!p) return;
      if (p.type === "component") at = p;
    }
    if (at) source = `${at.file}:${at.line}`;
  };
  const vue = (node, parent) => {
    // What fills a component's slot is written elsewhere: in `ctx`. An old Vue may not tell.
    let by = (node && node.ctx) || (parent && !Object.keys(parent.slots || {}).length ? parent : null);
    while (by && (!by.type.__file || library(by.type.__file))) {
      node = by.vnode;
      by = node && node.ctx;
    }
    if (!by) return;
    const place = node && node.props && node.props.__v_inspector;
    source = place ? String(place).replace(/:\d+$/, "") : by.type.__file;
    component = by.type.__name || by.type.name || null;
  };
  const look = async () => {
    for (let e = el; e; e = e.parentElement) {
      const key = Object.keys(e).find((k) => k.startsWith("__reactFiber$"));
      if (key) return react(e[key]);
      if (e.__svelte_meta) return svelte(e.__svelte_meta);
      if (e.__vnode || e.__vueParentComponent) return vue(e.__vnode, e.__vueParentComponent);
    }
  };
  // Never waited for long: the page may have a `fetch` of its own.
  const enough = new Promise((done) => setTimeout(done, 3000));
  await Promise.race([look().catch(() => {}), enough]);
  late = true;

  const box = el.getBoundingClientRect();
  const at = { x: box.x + scrollX, y: box.y + scrollY, w: box.width, h: box.height };

  return JSON.stringify({
    label: cut(label(el), 300),
    selector: cut(path.join(" > "), 500),
    parents,
    text: cut((el.innerText || "").trim(), 120),
    html: cut(el.outerHTML, 3000),
    styles,
    source: source && cut(String(source), 300),
    component: component && cut(String(component), 100),
    ...at,
    top: window.top === window,
  });
}
