#!/usr/bin/env python3
"""Builds plugins/file-icons from a checkout of https://github.com/file-icons/atom.

    python3 -m venv /tmp/v && /tmp/v/bin/pip install fonttools brotli
    git clone --depth 1 https://github.com/file-icons/atom /tmp/atom
    git clone --depth 1 https://github.com/primer/octicons /tmp/octicons
    /tmp/v/bin/python scripts/build-file-icons.py /tmp/atom /tmp/octicons plugins/file-icons

Reads config.cson (file name or extension -> icon and colour), styles/icons.less (icon -> font and code point) and
styles/colours.less, and writes each glyph used as a coloured SVG plus dirigent-plugin.json. Only rules a plain
lookup can express are taken: an extension (`.rs`) or a whole file name (`^Dockerfile$`), with small alternations
(`\\.(h|geo)?json$`, `[cm]?ts`) expanded. Octicons glyphs come from primer/octicons' SVGs: Atom ships that font,
not the package.
"""

import colorsys
import json
import re
import sys
from pathlib import Path

from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.ttLib import TTFont

FONTS = {"fi": "file-icons.woff2", "mf": "mfixx.woff2", "devicons": "devopicons.woff2", "fa": "fontawesome.woff2"}
PLAIN = "#9da5b4"
# Octicons v4 names the package uses -> today's SVG names.
OCTICONS = {"binary": "file-binary", "zip": "file-zip", "github": "mark-github", "secret": "lock", "text": "file"}  # rules without a colour: Atom draws them in the text colour


def colours(less: str) -> dict:
    base = dict(re.findall(r"^@(\w+):\s*(#[0-9a-f]{6});", less, re.M | re.I))
    out = {}
    for name, hexc in base.items():
        r, g, b = (int(hexc[i : i + 2], 16) / 255 for i in (1, 3, 5))
        h, l, s = colorsys.rgb_to_hls(r, g, b)
        for tone, dl in (("medium", 0), ("light", 0.15), ("dark", -0.15)):
            rr, gg, bb = colorsys.hls_to_rgb(h, min(1, max(0, l + dl)), s)
            out[f"{tone}-{name}"] = "#%02x%02x%02x" % tuple(round(c * 255) for c in (rr, gg, bb))
    return out


def glyphs(less: str) -> dict:
    """icon name -> (font key, code point); for octicons the icon's own name."""
    out = {}
    for sels, body in re.findall(r"^([^{\n]*-icon:before[^{\n]*)\{([^}]*)\}", less, re.M):
        font = re.search(r"\.(fi|mf|devicons|fa|octicons)\b", body)
        cp = re.search(r'content:\s*"(\\[0-9a-fA-F]+|[^"\\])"', body)
        if not (font and cp):
            continue
        c = cp.group(1)
        code = int(c[1:], 16) if c.startswith("\\") else ord(c)
        for name in re.findall(r"\.([\w-]+)-icon:before", sels):
            out[name] = (font.group(1), code)
    return out


def expand(rx: str):
    """Every string a small regex matches (literals, escapes, (a|b) groups, `?`); None if it uses anything else."""

    def alts(s, i):
        seqs, cur = [], [""]
        while i < len(s):
            c = s[i]
            if c == ")":
                break
            if c == "|":
                seqs += cur
                cur = [""]
                i += 1
                continue
            if c == "(":
                if s.startswith("(?:", i):
                    i += 2
                inner, i = alts(s, i + 1)
                if i >= len(s) or s[i] != ")":
                    raise ValueError
                i += 1
                piece = inner
            elif c == "\\":
                if i + 1 >= len(s) or s[i + 1].isalnum():
                    raise ValueError
                piece, i = [s[i + 1]], i + 2
            elif c == "[":
                # Its letters only: escapes like \d drop out (a subset of the names is still right).
                j = s.index("]", i)
                body = re.sub(r"\\.", "", s[i + 1 : j])
                piece, i = list(body), j + 1
                if not piece or re.search(r"\w-\w", body) or "^" in body:
                    raise ValueError
            elif c in ".*+]{}":
                raise ValueError
            else:
                piece, i = [c], i + 1
            if i < len(s) and s[i] == "?":
                piece, i = piece + [""], i + 1
            elif (rep := re.match(r"\{(\d)\}", s[i:])) :
                for _ in range(int(rep.group(1)) - 1):
                    piece = [a + b for a in piece for b in piece[: len(set(piece))]]
                i += rep.end()
            cur = [a + b for a in cur for b in piece]
            if len(cur) > 64:
                raise ValueError
        return seqs + cur, i

    try:
        out, i = alts(rx, 0)
        return None if i != len(rx) else out
    except ValueError:
        return None


def branches(rx: str):
    """The top-level `a|b|c` of a regex."""
    out, depth, start, i = [], 0, 0, 0
    while i < len(rx):
        c = rx[i]
        if c == "\\":
            i += 1
        elif c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif c == "|" and depth == 0:
            out.append(rx[start:i])
            start = i + 1
        i += 1
    return out + [rx[start:]]


def keys(pattern: str):
    """Lookup keys for a config.cson pattern: a lowercase extension (`rs`, also what `.gitignore` looks up) or
    a whole file name. A branch or name the lookup can't express is skipped; the rest still counts."""
    if pattern.startswith('"'):
        s = pattern.strip('"').lower()
        return [s[1:]] if s.startswith(".") and "." not in s[1:] else [] if "/" in s or s.startswith(".") else [s]
    m = re.fullmatch(r"/(.*)/[a-z]*", pattern)
    out = []
    for branch in branches(m.group(1)) if m else []:
        for alt in expand(branch) or []:
            if alt.startswith("^") and "^" not in alt[1:] and "$" not in alt[1:].rstrip("$"):
                # `^Dockerfile` also matches longer names: the exact one is still right.
                out.append(alt[1:].rstrip("$").lower())
            elif alt.startswith(".") and alt.endswith("$") and "." not in alt[1:-1] and "^" not in alt:
                out.append(alt[1:-1].lower())
    return [k for k in out if k]


def rules(cson: str):
    """(key, icon, colour, priority) for every usable fileIcons rule, in file order."""
    body = cson[cson.index("\nfileIcons:") :]
    for block in re.split(r"\n\t(?=\S)", body)[1:]:
        icon = re.search(r'^\t\ticon:\s*"([\w-]+)"', block, re.M)
        if not icon:
            continue
        colour = re.search(r'^\t\tcolour:\s*"([\w-]+)"', block, re.M)
        prio = re.search(r"^\t\tpriority:\s*([\d.]+)", block, re.M)
        m = re.search(r"^\t\tmatch:\s*(.*)$", block, re.M)
        if not m:
            continue
        entries = []
        if m.group(1).strip() == "[":
            for raw in block[m.end() :].split("\n"):
                if raw.rstrip() == "\t\t]":
                    break
                line = raw.strip()
                lm = re.match(r'\[\s*("[^"]*"|/.*?/[a-z]*)\s*(?:,\s*"([\w-]+)")?(.*)', line) if raw.startswith("\t\t\t[") else None
                if lm:
                    p = re.search(r"priority:\s*([\d.]+)", lm.group(3))
                    entries.append((lm.group(1), lm.group(2), float(p.group(1)) if p else None))
                elif re.fullmatch(r'"[^"]*"|/.*/[a-z]*', line):
                    entries.append((line, None, None))
        else:
            entries.append((m.group(1).strip(), None, None))
        for pat, col, p in entries:
            col = col or (colour.group(1) if colour else None)
            if col and col.startswith("auto-"):
                col = "medium-" + col[5:]
            pr = p if p is not None else float(prio.group(1)) if prio else 1.0
            for k in keys(pat):
                yield k, icon.group(1), col, pr


def svg(font: TTFont, cp: int, fill: str):
    name = font.getBestCmap().get(cp)
    if not name:
        return None
    gs = font.getGlyphSet()
    bp = BoundsPen(gs)
    gs[name].draw(bp)
    if not bp.bounds:
        return None
    x0, y0, x1, y1 = bp.bounds
    side = max(x1 - x0, y1 - y0) * 1.06
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    pen = SVGPathPen(gs, ntos=lambda v: ("%.1f" % v).rstrip("0").rstrip("."))
    gs[name].draw(pen)
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{cx - side / 2:.1f} {-cy - side / 2:.1f} {side:.1f} {side:.1f}">'
        f'<path transform="scale(1,-1)" fill="{fill}" d="{pen.getCommands()}"/></svg>\n'
    )


def octicon(octicons: Path, icon: str, fill: str):
    name = OCTICONS.get(icon, icon.removeprefix("icon-"))
    p = octicons / "icons" / f"{name}-16.svg"
    if not p.is_file() and name.startswith("file-"):
        p = octicons / "icons" / "file-16.svg"  # file-pdf, file-text: gone from today's set
    return p.read_text().replace("<svg ", f'<svg fill="{fill}" ', 1) if p.is_file() else None


def main(atom: Path, octicons: Path, out: Path):
    pal = colours((atom / "styles/colours.less").read_text())
    gl = glyphs((atom / "styles/icons.less").read_text())
    fonts = {k: TTFont(atom / "fonts" / f) for k, f in FONTS.items()}
    best = {}
    for key, icon, col, pr in rules((atom / "config.cson").read_text()):
        if icon.startswith("icon-"):  # noSuffix: Atom's own Octicons class
            gl.setdefault(icon, ("octicons", 0))
        if icon in gl and (key not in best or pr > best[key][2]):
            best[key] = (icon, col, pr)
    (out / "icons").mkdir(parents=True, exist_ok=True)
    files, mapping = {}, {}
    for key, (icon, col, _) in sorted(best.items()):
        fname = f"icons/{icon}-{col or 'plain'}.svg"
        if fname not in files:
            font, cp = gl[icon]
            fill = pal.get(col, PLAIN)
            files[fname] = octicon(octicons, icon, fill) if font == "octicons" else svg(fonts[font], cp, fill)
        if files[fname]:
            mapping[key] = fname
    for fname, text in files.items():
        if text:
            (out / fname).write_text(text)
    manifest = {
        "id": "file-icons.atom",
        "name": "File Icons (Atom)",
        "version": "1.0.0",
        "description": "File icons and colours of the Atom file-icons package, by John Gardner and contributors",
        "themes": [],
        "icons": mapping,
    }
    (out / "dirigent-plugin.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"{len(mapping)} names, {sum(1 for t in files.values() if t)} icons")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]))
