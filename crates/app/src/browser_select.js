// Runs in a world of its own in every page. Chrome's list of a <select> is in none of its pictures and takes no clicks
// from outside, so Dirigent draws one: this tells what is in it, and `choose` sets the option clicked there.
let select = null;
addEventListener(
  "mousedown",
  (ev) => {
    const el = ev.composedPath()[0]?.closest?.("select");
    if (!el || ev.button !== 0 || el.disabled || el.multiple || el.size > 1 || window.top !== window) return;
    ev.preventDefault();
    el.focus();
    select = el;
    const box = el.getBoundingClientRect();
    const options = [...el.options].slice(0, 1000).map((o) => ({
      label: (o.label || o.text).slice(0, 200),
      group: o.parentElement.localName === "optgroup" ? o.parentElement.label.slice(0, 200) : "",
      disabled: o.disabled || !!o.parentElement.disabled,
    }));
    dirigentSelect(
      JSON.stringify({ x: box.x, y: box.y, w: box.width, h: box.height, at: el.selectedIndex, options }),
    );
  },
  true,
);
function choose(i) {
  if (!select || select.selectedIndex === i) return;
  select.selectedIndex = i;
  select.dispatchEvent(new Event("input", { bubbles: true }));
  select.dispatchEvent(new Event("change", { bubbles: true }));
}
