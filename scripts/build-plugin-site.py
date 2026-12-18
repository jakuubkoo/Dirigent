#!/usr/bin/env python3
"""Builds the website's plugin catalog from the repository's plugins/ folder.

    python3 scripts/build-plugin-site.py plugins site/plugins

For each folder with a dirigent-plugin.json it writes:
  <folder>.json   the bundle Dirigent installs: every file in the folder, as text (pictures as base64)
  <folder>/       the files themselves (the web page's previews)
and catalog.json, the list Settings -> Plugins and plugins.html read.
"""

import base64
import json
import shutil
import sys
from pathlib import Path

MANIFEST = "dirigent-plugin.json"
# Icons the web page shows first, when the plugin has them.
PREVIEW = ["rs", "ts", "js", "py", "go", "json", "md", "yml", "dockerfile", "html", "css", "sh", "gitignore", "toml"]


def build(src: Path, out: Path) -> dict:
    m = json.loads((src / MANIFEST).read_text(encoding="utf-8"))
    pictures = [m["icon"]] if m.get("icon") else []
    pictures += m.get("screenshots", [])
    for rel in [*m.get("themes", []), *m.get("icons", {}).values(), *pictures]:
        p = (src / rel).resolve()
        if src.resolve() not in p.parents or not p.is_file():
            sys.exit(f"{src.name}: {rel} is missing or outside the plugin")
    # Every file, scripts included: what the commands call comes along.
    files, binary = {}, {}
    for p in sorted(src.rglob("*")):
        if p.is_file() and ".git" not in p.relative_to(src).parts:
            rel = p.relative_to(src).as_posix()
            if p.suffix.lower() in (".png", ".jpg", ".jpeg"):
                binary[rel] = base64.b64encode(p.read_bytes()).decode()
                continue
            try:
                files[rel] = p.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                sys.exit(f"{src.name}: {rel} is neither text nor a PNG/JPEG picture")
    bundle = {"format": 1, "folder": src.name, "files": files, "binary": binary}
    (out / f"{src.name}.json").write_text(json.dumps(bundle, separators=(",", ":")), encoding="utf-8")
    shutil.copytree(src, out / src.name, dirs_exist_ok=True)
    icons = m.get("icons", {})
    preview = [icons[k] for k in PREVIEW if k in icons]
    preview += [v for v in dict.fromkeys(icons.values()) if v not in preview]
    themes = []
    for rel in m.get("themes", []):
        t = json.loads(files[rel])
        themes.append(t.get("name") or Path(rel).stem)
    return {
        "id": m.get("id") or src.name,
        "name": m.get("name") or src.name,
        "version": m.get("version", ""),
        "description": m.get("description", ""),
        "folder": src.name,
        "bundle": f"{src.name}.json",
        "themes": themes,
        "icons": len(icons),
        "commands": [c["title"] for c in m.get("commands", []) if c.get("title")],
        "prompts": [p["title"] for p in m.get("prompts", []) if p.get("title")],
        "status": [s["title"] for s in m.get("status", []) if s.get("title")],
        "hooks": sorted({h["on"] for h in m.get("hooks", []) if h.get("on")}),
        "preview": [f"{src.name}/{p}" for p in dict.fromkeys(preview)][:24],
        "icon": f"{src.name}/{m['icon']}" if m.get("icon") else "",
        "screenshots": [f"{src.name}/{p}" for p in m.get("screenshots", [])],
    }


def main(plugins: Path, out: Path):
    out.mkdir(parents=True, exist_ok=True)
    entries = [build(d, out) for d in sorted(plugins.iterdir()) if (d / MANIFEST).is_file()]
    catalog = {"format": 1, "plugins": entries}
    (out / "catalog.json").write_text(json.dumps(catalog, indent=2) + "\n", encoding="utf-8")
    print(f"{len(entries)} plugins: {', '.join(e['id'] for e in entries)}")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
