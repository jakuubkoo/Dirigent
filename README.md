<p align="center"><img src="crates/app/assets/icon/dirigent.svg" alt="" width="96" height="96"></p>

<h1 align="center">Dirigent</h1>

<p align="center">Conduct many Claude Code sessions at once: see who needs you, review what each agent changed.<br>
Native, GPU-rendered, idle at 0 % CPU. Linux, Windows 11 and macOS (Apple Silicon, experimental).</p>

<p align="center"><b><a href="#features">Features</a> · <a href="#install">Install</a> · <a href="#update">Update</a> · <a href="#uninstall">Uninstall</a> · <a href="#usage">Usage</a> · <a href="#shortcuts">Shortcuts</a> · <a href="#state">State</a> · <a href="#license">License</a></b></p>

A native desktop app for conducting many [Claude Code](https://claude.com/claude-code) sessions at once. Each
session is a real terminal; Dirigent watches what the agents in them are doing, tells you which one needs you, shows
what each agent changed in git, and lets you review, stage, commit or put an agent in its own git worktree, without
leaving the window. Written in Rust on [gpui](https://github.com/zed-industries/zed) (GPU-rendered, no web view),
built to stay at zero lag and 0 % CPU when idle. Linux (Wayland and X11), Windows 11 (with WSL) and macOS on Apple
Silicon (experimental).

![Dirigent with four Claude Code sessions: two need you, one is done](docs/screenshots/sessions.png)

More screenshots on the [website](https://jakuubkoo.github.io/Dirigent/).

## Features

- **Sessions:** a list grouped by project, agent states (working / needs you / done) with desktop notifications,
  Claude usage limits, sessions restored and resumed after a restart. Extra terminals per session (Ctrl+T) come back
  after a restart too.
- **Projects:** a fuzzy project picker, pinned projects, and per-project defaults (start claude automatically, its flags).
- **Worktrees:** give a session its own branch and directory in one dialog; when you close it, keep it or remove it
  safely.
- **Git:** changes and diffs (word-level, split, syntax-highlighted, structural with moved code), per-agent change
  tracking, staging per file or hunk, commits with an optional generated message.
- **Review:** comment on diff lines (the comment sits under its line) and send them all to the session's Claude as
  one prompt; **Review…** in the Changes panel starts a separate read-only Claude session that reviews the staged
  changes, the agent's files or the whole branch.
- **Files:** a file tree and an editor in the file preview (syntax colors, Ctrl+S saves; a file an agent changes
  reloads, or asks when you have unsaved edits), with completion (Godot's language server for `.gd` files, words
  from the file elsewhere) and search in files. Pictures, PDFs, Markdown and CSV open as previews: zoomable images
  (and image diffs side by side), PDF pages, rendered Markdown and CSV tables (their text, and an SVG's, a click away).
- **Database:** browse a MySQL, MariaDB, PostgreSQL or SQLite database (connections from the project's `.env` and the ones you
  used there, their passwords in the OS keyring): its databases, tables, and a table's rows, columns and indexes over
  the terminal, rows a page at a time, sorted and filtered by the server; a SQL editor with a history, whose statement
  and result Send to Claude pastes into Claude's prompt. Read-only until you confirm a statement that does more, connects only on a click; TLS for servers that aren't local, or an SSH tunnel through the
  system `ssh`. A Compose service or a container needs no published port.
- **Browser:** your running app beside Claude (Ctrl+Shift+L); with **Pick element** you write notes at its
  elements and send them to Claude together, each with a screenshot and, when known, the source file. Runs the Chrome, Edge, Chromium or
  Brave you have, or a browser of its own that one click downloads (Settings → Browser; not on Ubuntu 23.10 and newer, which
  don't let it use its sandbox: install Chrome there).
- **Remote:** show and drive the sessions of Dirigent on other machines over your own `ssh`, several at once, also on a
  server without a display (`dirigent --headless`), see [docs/remote.md](docs/remote.md).
- **Layout:** two docks around the terminal; Sessions, Files, Changes, Search and Database go in either one (drag a
  tab to the other dock, or right click it). Settings → Layout sets docks and widths, and resets them.
- **Settings:** a searchable page (Ctrl+,) over `settings.json`; hand edits of the file apply live.
- **Plugins:** themes and file icons from a folder or a git URL (Settings → Plugins), see
  [docs/plugins.md](docs/plugins.md).
- **From the terminal:** `dirigent .` opens a session in the running app (single instance).

## Install

| Platform | How | |
|---|---|---|
| Windows 11 | `dirigent-X.Y.Z-x86_64-windows-setup.exe` from [Releases](https://github.com/jakuubkoo/Dirigent/releases), run it | [details](#windows-11) |
| Ubuntu 22.04+ / Debian 12+ (amd64) | the apt repository, then `sudo apt install dirigent` | [details](#linux-apt) |
| Other Linux x86_64 (glibc 2.35+) | release tarball, `install.sh --prebuilt` | [details](#linux-release-tarball) |
| Any Linux, from source | `scripts/install.sh` (needs Rust) | [details](#from-source) |
| macOS (Apple Silicon), experimental | `dirigent-X.Y.Z-arm64-macos.tar.gz` from [Releases](https://github.com/jakuubkoo/Dirigent/releases) | [details](#macos) |

### Windows 11

Download `dirigent-X.Y.Z-x86_64-windows-setup.exe` from [Releases](https://github.com/jakuubkoo/Dirigent/releases)
and run it. It installs for your user only, without admin rights, into `%LOCALAPPDATA%\Programs\Dirigent`, and adds
Dirigent to the Start menu and to Installed apps, where you can uninstall it. Your sessions and settings are kept.
The installer isn't signed yet: SmartScreen asks once (More info → Run anyway).

- **Shells:** new sessions start PowerShell 7 when installed (recommended: `winget install Microsoft.PowerShell`),
  else Windows PowerShell; Settings → Terminal → Shell picks Command Prompt or Git Bash instead.
- **State:** settings in `%APPDATA%\dirigent`, sessions, state and the log in `%LOCALAPPDATA%\dirigent`.
- **WSL:** your WSL 2 distros show up in the New session picker. Install git and `claude` inside the distro: the
  git panel runs git there (your Linux config, ssh and credentials). Windows can't watch files inside WSL, so the
  panel refreshes after the agent's steps, at every prompt and on a click.
- **Update:** installed with the setup, click the new version in the status bar (see [Update](#update)).

<details>
<summary>Without the installer: the zip</summary>

Download `dirigent-X.Y.Z-x86_64-windows.zip` and `SHA256SUMS`, check the hash and unpack it anywhere, for example:

```powershell
(Get-FileHash dirigent-*-x86_64-windows.zip).Hash   # compare with its line in SHA256SUMS
Expand-Archive dirigent-*-x86_64-windows.zip "$env:LOCALAPPDATA\Programs"
```

Run `dirigent.exe` from the unpacked folder; keep `dirigent-hook.exe` and the `wsl` folder next to it. Add the folder
to your PATH for `dirigent C:\some\dir` from a terminal (it opens the session in the running window). The exe isn't
signed yet: SmartScreen asks once (More info → Run anyway).

- **Update:** quit Dirigent, unpack the new zip and point PATH at its folder; settings and sessions stay.
- **Uninstall:** delete the folder (and the two state folders above to drop your settings and sessions).

</details>

### macOS

Apple Silicon, macOS 12 or newer (the Trash needs macOS 15). Download `dirigent-X.Y.Z-arm64-macos.tar.gz` from
[Releases](https://github.com/jakuubkoo/Dirigent/releases) and, in Terminal:

```sh
tar xzf dirigent-*-arm64-macos.tar.gz
xattr -dr com.apple.quarantine Dirigent.app   # not notarized yet: Gatekeeper blocks a download otherwise
mv Dirigent.app /Applications/
```

- **Shortcuts:** Cmd where Linux and Windows take Ctrl (Cmd+Shift+T, Cmd+P, Cmd+1..9), except Ctrl+Tab. In the
  terminal Cmd+C / Cmd+V copy and paste, Cmd+click opens a link, Ctrl+V stays Claude Code's image paste.
- **From a terminal:** `ln -s /Applications/Dirigent.app/Contents/MacOS/dirigent /usr/local/bin/dirigent`, then
  `dirigent some/dir` opens a session in the running window.
- **State:** settings in `~/.config/dirigent`, sessions, state and the log in `~/.local/state/dirigent`; saved
  database passwords in the Keychain.
- **Update:** quit Dirigent and replace the app with the new release's. **Uninstall:** delete the app (and the two
  folders above to drop your settings and sessions).

### Linux (apt)

Ubuntu 22.04+ / Debian 12+, amd64. Add the repository once:

```sh
sudo install -d -m 0755 /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/dirigent.gpg https://jakuubkoo.github.io/Dirigent/dirigent.gpg
gpg --show-keys /etc/apt/keyrings/dirigent.gpg   # the fingerprint must be A604D170945C76BBA9E4EE3025E2F2B4838194E1
sudo curl -fsSLo /etc/apt/sources.list.d/dirigent.sources https://jakuubkoo.github.io/Dirigent/dirigent.sources
sudo apt update && sudo apt install dirigent
```

From then on, `sudo apt update && sudo apt upgrade` brings new releases. The package puts the app in
`/usr/lib/dirigent/` (`/usr/bin/dirigent` links to it) with a launcher entry and icon. Each
[release](https://github.com/jakuubkoo/Dirigent/releases) also has the `.deb` attached
(`sudo apt install ./dirigent_X.Y.Z_amd64.deb`).

Remove it with `sudo apt remove dirigent`. To drop the repository too, delete
`/etc/apt/sources.list.d/dirigent.sources` and `/etc/apt/keyrings/dirigent.gpg`. Your sessions and settings stay in
`~/.local/state/dirigent` and `~/.config/dirigent`.

<details>
<summary>The repository entry, by hand</summary>

`dirigent.sources` is this deb822 entry (write it by hand if you prefer):

```
Types: deb
URIs: https://jakuubkoo.github.io/Dirigent
Suites: stable
Components: main
Architectures: amd64
Signed-By: /etc/apt/keyrings/dirigent.gpg
```

</details>

<details>
<summary>Switching from a local install to apt</summary>

A local install (`scripts/install.sh` or a release tarball) lives in `~/.local`, and `~/.local/bin` usually comes
before `/usr/bin` on PATH. A terminal's `dirigent` would then keep starting the old local copy, which apt never
updates; Dirigent prints a hint when it starts with both installed. Remove the local one (your sessions and settings
stay):

```sh
scripts/uninstall.sh      # from your checkout or the unpacked tarball
hash -r                   # make the shell forget the old path
```

</details>

### Linux (release tarball)

No Rust needed. Download `dirigent-X.Y.Z-x86_64-linux.tar.gz` and `SHA256SUMS` from
[Releases](https://github.com/jakuubkoo/Dirigent/releases) (Linux x86_64, glibc 2.35+, e.g. Ubuntu 22.04 or newer):

```sh
sha256sum -c --ignore-missing SHA256SUMS
tar xzf dirigent-*-x86_64-linux.tar.gz
dirigent-*-x86_64-linux/install.sh --prebuilt
```

It installs the same files as a build from source (below) and says which runtime libraries are missing, if any.
`uninstall.sh` in the same folder removes it.

### From source

Needs Rust (https://rustup.rs) and the build packages; the script checks them first and prints the exact
`sudo apt install …` line if something is missing (it never runs sudo itself).

```sh
git clone https://github.com/jakuubkoo/Dirigent.git
cd Dirigent
scripts/install.sh
```

This builds a release and installs `~/.local/bin/dirigent` (the binaries live in `~/.local/lib/dirigent/`) plus a
launcher entry with its icon. `dirigent --version` shows the installed build.

## Update

At start and every 3 hours Dirigent asks github.com for the newest release (its only request of its own to the
internet, besides a database you connect to, pages you open in the browser and that browser, if you download it: from Google, which is then
asked for a newer one at most once a day, when the browser starts; Settings → General → Check for updates turns both off;
the Chrome or Edge behind the built-in browser also makes some requests of its own to its maker while it runs). A newer version
shows in the status bar. Installed with the Windows installer or into `~/.local` (a release tarball's
`install.sh --prebuilt`, or `scripts/install.sh`), a click installs it: Dirigent downloads the installer or tarball, checks it against the release's `SHA256SUMS`,
installs it, closes and starts the new version (with unsaved edits in the editor it waits for another click). Otherwise the click opens the release page; apt updates as usual.

```sh
git pull && scripts/install.sh      # from source
```

or unpack a newer release and run its `install.sh --prebuilt`.

Safe while Dirigent runs: the binaries are replaced atomically, the running window keeps its copy until you
restart it.

## Uninstall

```sh
scripts/uninstall.sh          # keeps your state
scripts/uninstall.sh --purge  # also removes it
```

## Usage

```sh
dirigent                  # start, or bring the running window to the front
dirigent .                # a session in this directory (focuses an existing one there)
dirigent src/main.rs      # a session in the file's directory, the file in the preview
dirigent --new ~/proj     # always a new session
dirigent --claude .       # ... and start claude in it
```

In the app, Ctrl+Shift+T opens the project picker: type to search your projects, or a path (`/`, `~`, `.`) with Tab
completion. Enter opens the setup dialog (name, shared directory or a new worktree, start claude with a first
prompt); Ctrl+Enter opens a session at once. Hover a sidebar group for `+` (new session there) and `⋯` (pin, rename,
defaults, worktrees). Right click a session (or Shift+F10 / the Menu key) for rename, close, restart, duplicate,
resume, mark as read, copy path, open folder and forget the agent's files; drag sessions to reorder them.

Each project has its group. To split one project's sessions, `⋯` → Duplicate group… adds another group for it; New
group… under the list makes one for sessions of any project. Drag a session onto a group, or right click it → Move to
group…. Removing a group closes nothing: its sessions go back to their projects' groups.

To see two sessions side by side on two screens, drag one out of the window, or right click it → Move to new window. What
runs in it goes on. Drop it on another window (or Move to other window) to bring it back. Closing a window while another
one is open asks whether its sessions move there or end.

## Shortcuts

| Keys | Action |
|---|---|
| Ctrl+, | Settings |
| Ctrl+= or Ctrl++ / Ctrl+- / Ctrl+0 | In a terminal: its font size up / down by 1 px / back to the default (saved as the terminal font size). Elsewhere: zoom the whole UI in / out / back to 100 % (saved as UI zoom) |
| Ctrl+P | Go to file in the active session's project (`name:42` jumps to a line, Ctrl+Enter opens its diff) |
| Ctrl+Shift+P | Command palette (`>` in the title-bar search box) |
| Ctrl+Shift+F | Search in files (`#`; results in the Search panel; `.*` regex, `Aa` case, `ab` whole word) |
| Ctrl+Shift+T | New session (project picker) |
| Ctrl+Shift+N | New session in the current project |
| Ctrl+Shift+W / middle click / hover x | Close session (asks first while claude runs in it) |
| Shift+F10 / Menu key / right click | Session menu (arrows, Enter, Esc) |
| Drag / double click / triple click | Select text / a word / a line in the terminal (Shift+click extends; hold Shift while an app uses the mouse) |
| Ctrl+Shift+C / Ctrl+Shift+V | Copy the selection / paste text (Ctrl+V stays the app's, e.g. image paste in Claude Code; on Windows Ctrl+C copies a selection and Ctrl+V pastes text, like Windows Terminal) |
| Middle click | Paste the last selection (primary selection) |
| Ctrl+click | Open a link in the browser, or a path like `src/main.rs:42` in the preview |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous session |
| Ctrl+1..9 | Jump to session |
| Ctrl+Shift+J | Next session that needs you |
| Ctrl+Shift+R | Resume all saved Claude sessions |
| F2 / double click | Rename session |
| Ctrl+Shift+B | Show / hide Sessions (in whichever dock it lives) |
| Ctrl+Shift+G / Ctrl+Shift+E | Show Changes / Files |
| Ctrl+Shift+D | Unified / split diff |
| Ctrl+Enter | Commit (in the commit box) |
| Ctrl+S | Save the file open in the editor |
| Esc | Close a diff, preview, Settings, menu or dialog (asks first with unsaved edits) |

## State

Preferences live in `~/.config/dirigent/settings.json` (`$XDG_CONFIG_HOME`): change them on the Settings page
(Ctrl+, or the gear) or edit the file, both apply at once. Tabs, layout and projects live in
`~/.local/state/dirigent/state.json` (`$XDG_STATE_HOME`); on Windows `%APPDATA%\dirigent\settings.json` and
`%LOCALAPPDATA%\dirigent\state.json`. Your
`~/.claude/settings.json` is never modified: Dirigent passes its hooks to each claude it starts with `--settings`.

## License

MIT, see [LICENSE](LICENSE). Bundled fonts, icons, grammars and linked crates are listed with their licenses in
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
