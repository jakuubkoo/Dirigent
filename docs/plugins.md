# Plugins

A plugin is a folder in `plugins/` next to `settings.json`, with a `dirigent-plugin.json`:

- Linux: `~/.config/dirigent/plugins/<folder>/`
- Windows: `%APPDATA%\dirigent\plugins\<folder>\`

Plugins are data only: no code runs. A plugin adds **themes** and **file icons**. Settings → Plugins lists them,
switches each on or off (`plugins.disabled` in settings.json), installs one with `git clone` from a URL, and opens
the folder. Remove a plugin by deleting its folder. After editing a plugin by hand, press **Reload** there.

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
  }
}
```

| Key | Meaning |
|---|---|
| `id` | Unique id, `owner.name` by convention. Defaults to the folder's name. |
| `name`, `version`, `description` | Shown on the plugin's card. |
| `themes` | Theme files, relative to the plugin's folder. Same format as `themes/*.json`: any token left out comes from the default theme. A theme's id (`appearance.theme`) is `<plugin id>/<file name without .json>`, e.g. `you.dusk/dusk`. |
| `icons` | A file extension or a whole file name (case ignored) → an SVG, relative to the plugin's folder. A whole name wins over an extension; a dot file's extension is its name after the dot (`gitignore` for `.gitignore`). The SVG keeps its own colors. Files without an icon keep the built-in one. |

Problems (a missing file, invalid JSON) show on the plugin's card in Settings → Plugins.
