# Plugins

A plugin is a folder in `plugins/` next to `settings.json`, with a `dirigent-plugin.json`:

- Linux: `~/.config/dirigent/plugins/<folder>/`
- Windows: `%APPDATA%\dirigent\plugins\<folder>\`

A plugin adds **themes**, **file icons**, **commands** (any command line or script, run from the Command Center) and
**hooks** (command lines run by themselves when something happens in a session), **status bar items** and **prompts** (text typed into
Claude). Settings → Plugins lists them,
switches each on or off (`plugins.disabled` in settings.json), installs one with `git clone` from a URL, and opens
the folder. Remove a plugin by deleting its folder. After editing a plugin by hand, press **Reload** there.

## Trust

A plugin's commands run on your computer with your rights, as if you typed them, and so do the scripts in its folder
they call. So a plugin with commands, hooks or prompts runs nothing until you trust it: the first time you pick one of its
commands or prompts, or with **Trust…** on its card in Settings → Plugins, a dialog lists every command line, hook and
prompt it has, and **Trust and run** records a SHA-256 of all its files
(`plugins.trusted` in settings.json). The files are hashed again before every run: an update, or any edit, asks
again. An untrusted plugin's hooks are skipped (Dirigent says so once). Trust a plugin only if you trust its author.

## The catalog

[The website's plugins page](https://jakuubkoo.github.io/Dirigent/plugins.html) lists the plugins in this
repository's `plugins/` folder, and Settings → Plugins → **Available** installs or updates one with a click (Update
shows when the catalog's version differs from yours). The release workflow builds it with
`scripts/build-plugin-site.py`: `plugins/catalog.json` plus one bundle per plugin (`<folder>.json`, its files as
text), so the catalog changes with each release. To offer a plugin there, add its folder to `plugins/` in a pull
request; its files must be text (JSON, SVG, scripts), and the bundle carries every file in the folder. `DIRIGENT_PLUGIN_CATALOG` points the app at another catalog URL, such
as `file:///…/catalog.json` from a local build.

## dirigent-plugin.json

```json
{
  "id": "you.dusk",
  "name": "Dusk",
  "version": "1.0.0",
  "description": "A dusky theme and file icons",
  "themes": ["themes/dusk.json"],
  "icons": {
    "rs": "icons/rust.svg",
    "md": "icons/markdown.svg",
    "dockerfile": "icons/docker.svg"
  },
  "commands": [
    { "title": "Run the tests", "run": "cargo test", "terminal": true },
    { "title": "Deploy preview", "run": "sh \"$DIRIGENT_PLUGIN_DIR/deploy.sh\"", "run_windows": "& \"$env:DIRIGENT_PLUGIN_DIR\\deploy.ps1\"" }
  ],
  "hooks": [
    { "on": "claude_done", "run": "notify-send \"$DIRIGENT_SESSION\" \"$DIRIGENT_NOTE\"" }
  ],
  "prompts": [
    { "title": "Review my changes", "text": "Review my uncommitted changes for bugs and missing tests." }
  ]
}
```

| Key | Meaning |
|---|---|
| `id` | Unique id, `owner.name` by convention. Defaults to the folder's name. |
| `name`, `version`, `description` | Shown on the plugin's card. |
| `themes` | Theme files, relative to the plugin's folder. Same format as `themes/*.json`: any token left out comes from the default theme. A theme's id (`appearance.theme`) is `<plugin id>/<file name without .json>`, e.g. `you.dusk/dusk`. |
| `icons` | A file extension or a whole file name (case ignored) → an SVG, relative to the plugin's folder. A whole name wins over an extension; a dot file's extension is its name after the dot (`gitignore` for `.gitignore`). The SVG keeps its own colors. Files without an icon keep the built-in one. |

| `icon`, `screenshots` | Pictures for its card in Settings → Plugins and in the catalog: a square icon (SVG or PNG) and screenshots (PNG or JPEG), relative to the plugin's folder. Without an icon, one of its file icons or its first letter stands in; its themes show drawn small from their colours. |
| `commands` | Each shows in the Command Center (Ctrl+Shift+P) as `<plugin name>: <title>`. `run` is a command line for `sh`: on Linux, and in a WSL session inside its distro. A Windows session runs `run_windows` in PowerShell (`run` when there is none). It runs in the active session's directory; `DIRIGENT_CWD` holds that directory and `DIRIGENT_PLUGIN_DIR` the plugin's folder, both as that shell sees them. With `"terminal": true` it runs in a new terminal of the session, which stays open as a shell afterwards; otherwise in the background, and the first line it prints (or its error) shows at the bottom. Call a script as `sh "$DIRIGENT_PLUGIN_DIR/x.sh"`: a plugin installed from the catalog has no executable bits. |
| `hooks` | Each runs its line in the background (where and how a command runs, `run_windows` too) when `on` happens in a session: `session_new` (you made a session), `claude_done` (Claude finished, or stopped on an error) or `claude_needs_you` (Claude asks you something). `DIRIGENT_EVENT`, `DIRIGENT_SESSION` (the session's name) and `DIRIGENT_NOTE` (Claude's message, when there is one) say what happened. A failing hook shows its error at the bottom. |
| `status` | Status bar items: `{ "title": "Tests", "run": "…", "every": 60 }`. The line runs (as a command runs) in the active session, again every `every` seconds (at least 10, 60 when left out) and when another session becomes active; the bar shows `<title>: <the first line it printed>`, nothing for an empty line, `failed` (its error in the tooltip) when it fails. |
| `prompts` | Each shows in the Command Center as `<plugin name>: <title> (prompt)`. Its `text` is typed into the session's Claude prompt, not sent: read it and press Enter. Control characters are dropped; when the session isn't at Claude's prompt nothing is typed. |

Problems (a missing file, invalid JSON) show on the plugin's card in Settings → Plugins.

[plugins/helpers](../plugins/helpers) is an example: three git commands and four prompts.

## File Icons (Atom)

[plugins/file-icons](../plugins/file-icons) brings the icons and colours of Atom's file-icons package: about 3,500
file names and extensions. Install it from Settings → Plugins → Available. It is generated by
`scripts/build-file-icons.py` (the usage is at the top of that script).
