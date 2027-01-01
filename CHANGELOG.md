# Changelog

All notable changes to Dirigent are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Change marks in the editor's gutter, like VS Code's: a green bar by added lines, a bar in the modified color by
  changed ones and a red mark where lines were deleted, against the file at HEAD. They follow your edits as you
  type, and show along the scrollbar too, so you see where in the file the changes are.

### Changed

- The Files tree shows each changed file's git status letter at the right edge (U, M, A, D, R), like VS Code; a
  folder holding changes has its name in the modified color and a dot there.
- Wider scrollbars, like VS Code's: 14 px instead of 8, with a 10 px thumb that's easier to grab (lists, the
  Files and Changes panels, the file preview and diffs). Rendered Markdown has one too now, and the editor a
  horizontal one under its text when a line is wider than the pane.
- The terminal has a scrollbar for its history (drag it to scroll back); the grid keeps its room on the right,
  so it never covers the last column.

### Fixed

- Dragging a scrollbar's thumb no longer selects the text under the pointer.
- The editor no longer scrolls sideways when every line fits, nor past its widest line.

## [0.8.3] - 2026-12-30

### Added

- Built-in browser (#64): the globe in the session's header (Ctrl+Shift+L) opens a page beside the terminal, and offers the
  dev servers running on this computer. Its page stays while you work in the terminal; sign-ins are kept in a profile of
  its own. It runs the Chrome, Edge, Chromium or Brave you have installed, without a window.
- Without any of them, or to not depend on them: Download browser (Settings → Browser, or the browser itself when there is
  none) fetches one only for Dirigent, about 130 MB from Google. It is kept up to date while Check for updates is on, and
  Remove deletes it.
- Design mode (#64): Pick element in the browser, click what you want changed and write how. The notes collect under the
  page (hover one to see its element, click to edit it) and Send to Claude puts them into Claude's prompt together: your
  text, where each element is, a screenshot and, when the framework's dev build tells (React, Next.js, Vue, Svelte), its
  component, source file and line (Vue: the line with its devtools plugin); on request its CSS and HTML, too.
- Groups of your own in Sessions (#152): Duplicate group… in a project's ⋯ menu adds another group for the same project,
  New group… under the list one for sessions of any project. Drag sessions between them, or use Move to group… in a
  session's right-click menu. A group has its own name and color and stays when it is empty; removing it closes nothing.
- More windows (#151): drag a session out of the window, or use Move to new window in its right-click menu, and it goes on
  in a window of its own; nothing in it restarts. Drop it on another window, or use Move to other window, to put it there.
  Closing a window while another one is open asks whether to move its sessions or close them (Settings → General →
  Closing a window remembers it). The windows come back after a restart.

### Fixed

- Ctrl+Enter in the commit message closed Dirigent with an error instead of committing.

## [0.8.2] - 2026-12-27

### Fixed

- Database panel, PostgreSQL: the schema in Prisma's `DATABASE_URL` (`?schema=`) is the one that opens, and the one a
  statement runs in when none is expanded.
- Database panel, SQLite: a database file created after the panel was opened (a first migration) connects right away,
  without another click on `.env`.
- Database panel, PostgreSQL: a write with `RETURNING` says how many rows it changed also when it changed more than the
  1000 shown, and works on a table with a `DO ALSO` rule.
- Database panel, PostgreSQL: a confirmed statement that starts with `WITH` no longer holds its whole result in memory,
  only the rows shown.
- Database panel, PostgreSQL and MySQL: a query whose function or view does something that can't be rolled back (takes a
  sequence's number, writes a file, changes a server setting) asks first, like one that does it directly. Such a view
  no longer opens by a click in the tree. On MySQL it doesn't ask when the signed-in user has no right to see the source
  of that function or view.
- Remote mode: Forget on a host asks first when its database connections, their passwords or its SQL history would go
  with it.

## [0.8.1] - 2026-12-27

### Added

- Review comments (#63): comment on a range of lines (drag from the "+", or Shift+click a second one), and press C to
  comment on the line under the pointer. Send goes to the session whose agent changed the commented files; the arrow
  beside it picks another session or starts a new one.
- SQL editor (#99): SQL has syntax colors.
- Database grid (#99): click a column's header to sort by it (again: descending, then back). A table is sorted by the
  server, all of it; a query's result sorts the rows shown. Filter (Ctrl+F) finds a table's rows with a text in any
  column, on Enter. Click a cell to see its whole value under the grid; Ctrl+C copies it.
- Database queries can be cancelled (#99): Cancel (or Esc) stops the running statement on the server. Closing the editor
  or the table, and Disconnect, stop it too.
- SQL history (#99): the editor opens with the text it was closed with, also after a restart, and History lists the last
  50 statements of the project. They are kept as plain text in Dirigent's state file, which only your user can read
  (Linux, macOS: now mode 0600); statements that set a password aren't kept.
- Databases in Docker without a published port (#99): a Compose service name as the host (`db` in the project's `.env`)
  or a container's name connects through `docker exec`. A service name means the Compose project
  in the project's folder (or the nearest one above or below it), never another project's.
- Several database connections per project (#99): the connection form lists the project's `.env` connection and every
  other one you connected to; a click fills the form in, the x forgets one. One is open at a time.
- PostgreSQL and SQLite in the Database panel (#99), with everything MySQL has: `.env` (`postgresql://`, `sqlite:`,
  Prisma's `file:`, Laravel's `DB_CONNECTION`), tables, sort and filter, the SQL editor, cancel, and writes that wait for
  Commit or Roll back, `DROP` and `ALTER` included. PostgreSQL also goes through SSH and Docker; its tree lists the
  schemas of the connected database. A SQLite file is opened read-only until you confirm a write.
- Remote mode, several machines at once (#121): the server tab lists the sessions of every connected machine, and all of
  them connect again at the next start. "Connect another machine…" is under the list.
- Remote mode, a host without a window (#121): `dirigent --headless` runs on a Linux machine nobody is logged in to, no
  display needed. See [docs/remote.md](docs/remote.md), with a systemd unit.
- Remote mode, discard changes (#121): the trash button on a changed file puts it back on the host, after asking.
- Remote mode, rename a session (#121): its pencil in the Sessions panel, or F2 while it is shown. An empty name brings
  the automatic one back.
- Remote mode, databases (#121): with a host's session shown, the Database panel is for its project there. The host connects,
  so its `.env`, `127.0.0.1`, Docker containers and SQLite files work, writes and Cancel included.
- Remote mode, paste an image (#121): Ctrl+V with an image in the clipboard sends it to the host and pastes its path into
  the session, where Claude reads it.

### Changed

- Review comments (#63) stay after Send, marked as sent, so you can check the fix: Resolve closes one, and those still
  open go out with the next batch. The Changes panel says how many are open and goes through their files, also when none
  has changes left.
- SQL editor (#99): a statement that writes (`UPDATE`, `INSERT`, `ALTER` …) is no longer refused. The editor shows it with
  the server and database it changes, warns when an `UPDATE` or `DELETE` has no `WHERE`, and runs it only after you
  confirm. Then you see how many rows changed and pick Commit or Roll back; without an answer it's rolled back after
  60 seconds, or when the editor closes. MySQL and MariaDB commit `CREATE`, `ALTER`, `DROP` and the like at once.
  Only statements known to read run without asking there, and still read-only: `SET GLOBAL`, `FLUSH`, `RESET MASTER`,
  `KILL`, `CALL` and anything unknown ask first.
- SQL editor (#99): Ctrl+Enter and Run run only the statement at the cursor instead of everything typed.
- SQL editor (#99): a `SELECT` without a `LIMIT` stops on the server after the 1000 rows shown; the rest of a big
  table is no longer downloaded and thrown away.

### Fixed

- SQL editor (#99): a typed `SET SESSION TRANSACTION READ WRITE` or `START TRANSACTION READ WRITE` no longer lets the
  next statement write. Each statement runs in its own read-only transaction, rolled back after it.
- Remote mode (#121): Ctrl+Shift+W while a host's session is shown closes that one; it closed the local session behind it.
- Comments in SQL have their color (`.sql` files in the editor, previews and diffs too).

## [0.8.0] - 2026-12-27

### Added

- macOS on Apple Silicon (experimental): `Dirigent.app` from CI (ad-hoc signed). Started from Finder or the Dock
  it takes PATH from your login shell (Homebrew's `gh`, language servers) and writes its output to `dirigent.log`.
  Shortcuts take Cmd where Linux and Windows take Ctrl (Cmd+Shift+T, Cmd+P, Cmd+1..9; Ctrl+Tab stays), Cmd+click
  opens links in the terminal, Cmd+C / Cmd+V copy and paste there, Cmd+Q quits. Caps Lock and dead keys
  (ˇ then d = ď) work in the terminal and in text fields. A menu bar (Dirigent, Session, Go,
  View, Git) lists the actions with their shortcuts. Saved database passwords go to the
  Keychain, deleted files to the Trash (macOS 15 or newer). Notifications (needs you / done) come from Dirigent.app,
  silent, and a click brings the session forward. Session history marks Claude sessions running outside Dirigent. Characters made with Option (Czech `@`, `[`, `{`) type as
  themselves in the terminal; Settings → Terminal → Option as Meta sends Meta instead.
- Expand / collapse all folders in the Files panel: the chevron next to the eye in its header opens every folder
  when none is open (ignored ones like `target/` stay closed; up to 500, listed off the UI thread) and closes them
  all when any is open, like VS Code's collapse all.
- Database panel (#99): a new dock tab browses a MySQL or MariaDB database. It fills the connection in from the
  project's `.env` (`DATABASE_URL`, or `DB_HOST` / `DB_PORT` / `DB_DATABASE` / `DB_USERNAME` / `DB_PASSWORD`); edit
  it, then Connect. It lists the databases and their tables; a table opens over the terminal, 200 rows a page. The
  connection is read-only (the server refuses writes) and connects only when you click.
- Database queries (#99): Query (in the Database panel, or on an open table) opens a SQL editor over the terminal;
  Ctrl+Enter runs it on the read-only connection and shows up to 1000 rows. Send to Claude pastes the statement and
  up to 50 result rows (or its error) into the session's Claude prompt.
- A collapsed sidebar shows a chevron in the middle of its strip, pointing the way it opens (the strip is 14 px
  instead of 10); click it to show the sidebar again.
- Database TLS (#99): Encrypt (TLS) and Verify certificate in the connection form. On by default for servers that
  aren't local, off for local and Docker ones; `ssl-mode` in `DATABASE_URL` sets them. Unencrypted remote
  connections show a warning.
- Saved database connections (#99): a connection that the project's `.env` doesn't describe is remembered for the
  project after it connects; its password goes to the Windows Credential Manager (the keyring on Linux), never into
  Dirigent's files. Forget goes back to `.env`.
- Table structure (#99): an open table switches between Rows, Columns (type, null, default, key, extra, comment) and
  Indexes (columns in order, unique, type). Send to Claude pastes the one shown.
- Database tree refresh (#99): the refresh button next to Query lists the databases again and reloads the tables of
  the expanded ones, which stay expanded.
- Database table pages follow the primary key (#99): `ORDER BY` its columns, so the pages of a table don't come in
  whatever order the server picks. Tables without one keep the server's order.
- Database over SSH (#99): an optional SSH tunnel field (`user@server` or a `~/.ssh/config` host) in the connection
  form. Dirigent runs the system `ssh` with a port forward, so your keys, ssh-agent and `~/.ssh/config` apply; it
  never asks for a password. Saved with the connection; Disconnect closes the tunnel. A project in WSL uses the
  distro's `ssh` (its `~/.ssh` and agent).
- Remote mode (#121): Remote: Connect… (Command Center) or `dirigent --connect user@server` shows the sessions of
  the Dirigent running on another machine: a server tab next to Sessions lists them as that machine shows them
  (projects, branch, agent state, changes), the picked one runs live under a header naming that machine, and what you
  type goes to it. Over `ssh` only (your keys and agent, no password prompt, no new port); the host runs the
  installed `dirigent-hook attach` (a Windows host: ssh into its WSL). Sessions keep running on the host when you
  disconnect. The terminal fits the smaller screen, so both show all of it (Settings, Terminal: "Remote: fit both
  screens"; off, the side typed or clicked in last gets its size). The terminal header shows the agent's state, the
  status bar that machine's Claude limits, and the screen is drawn again from the host while it changes, so it
  can't stay garbled.
  A `+` on a project there opens the New session dialog (name, new worktree, claude with a first prompt) for that
  machine (Shift: right away, as for local projects); the one on the host's row starts a session right away. A row's
  x closes one there (a second click confirms while an agent runs in it).
  Sessions saved there from before a restart are listed too, and one with a Claude session shows the same "Resume
  Claude session?" bar: Enter resumes it on that machine.
  Hosts you connected to are saved: Remote: Connect… lists them with whether each is active or offline now, and after Disconnect the server button next to
  Sessions leads back there.
  Its sessions notify here when they need you or finish, like local ones; the notification shows that session.
  The panels work on the shown session's repository there: Changes lists its changed files with their diffs, Commit
  all… commits them (tick some and it commits only those), Push pushes the branch, and the branch button switches or creates one (it asks first when there
  are uncommitted changes); Files browses its directory and opens files with syntax colors; Search searches them and
  a result opens at its line.
  Files there are edited like local ones: Ctrl+S saves on that machine, only over the version you opened (one Claude
  changed meanwhile asks first: Show diff, Overwrite), and unsaved edits survive a dropped connection.
  A dropped connection (a laptop asleep, Wi-Fi gone) reconnects on its own and shows the same session again, and
  Dirigent connects again at start when it was connected on quit.
  The two machines may run different versions: each says what it can do when connecting, and what the host is too old
  for says to update it there. "Update both" is left for changes that can't work across versions.
  Settings → Remote: the hosts you connected to with their status (rename, forget, connect to one at every start),
  notifications from the host on or off, whether other machines may connect here (off disconnects them), and "Fit both
  screens" (moved from Terminal).
  Pairing with a code instead of copying ssh keys: Connect… → Pair with a code… shows an address and a code, typed on
  the host in Settings → Remote → Let a machine in…. The machine showing the code listens on port 27113 while that
  dialog is open (5 minutes at most), the host opens nothing; every message is signed with the code, which works once.
  The key let in is good for Dirigent only (no shell, no port forwarding over ssh); Settings → Remote lists the machines
  let in, and Remove… takes a key out and ends its connection.

### Changed

- A terminal whose shell exited (Ctrl+D, `exit`) closes: in its place a screen says so (with the exit code when it
  failed) and offers **Open new terminal** (also Enter) and **Close session**, instead of the dead terminal with
  "Enter to restart" under it.
- The x a session row shows on hover sits in the row's right corner, over its state icon, instead of over the
  "ago" text. On an exited session it stays left of the icon, which restarts it.

### Fixed

- Committing an agent's files takes their names literally: `[id].ts` no longer commits a changed `i.ts` along.
  A renamed file no longer takes along a new file under its old name.
- Updating no longer throws away unsaved edits in the editor. Once downloaded, the update waits: the status bar
  shows it as ready, and a click installs it, asking first if the edits still aren't saved.
- Quitting, or closing a session or a file's tab, asks about unsaved edits in a file hidden behind a host's session
  too.
- Closing a worktree's last session with unsaved edits asks about them before it offers to remove the worktree.
- The Files panel keeps up with changes it used to miss: in WSL projects, files and folders made by commands and
  new folders made by the agent show up after each agent step, prompt or click on refresh. Elsewhere, opened ignored
  folders (`target/`, `dist/`) update live, and so does the tree after a `.gitignore` edit.

## [0.7.0] - 2026-12-19

### Added

- Terminal look (#73): Settings → Terminal → Cursor (block, bar or underline), Blinking cursor, and Line height
  (1–2 × the font size, also in the editor and diffs). A program that picks its own cursor, like vim, still gets it.
- Window background (#73): Settings → Appearance → Window background: Automatic, Opaque, Blur, or Mica (Windows 11;
  blur elsewhere). The sidebar and panels let it show through; it switches at once, without a restart.
- Terminal history on disk (Settings → Performance, on by default): each session keeps its last 200 history lines
  in memory and writes older ones to a file readable by your account only, deleted when the session closes.
  Scrolling up past them reads them back, with colors; find, select and copy work there too. Three terminals with
  10 000 lines each now take ~31 MB instead of ~100 MB. Scrollback lines shows under Performance as well (the same
  setting as under Terminal).
- ANSI colors (#73): Settings → Terminal → ANSI colors replaces the theme's 16 terminal colors (`#rrggbb` separated
  by spaces); the field shows the palette in use.
- Density (#73): Settings → Appearance → Density: Compact, Normal or Comfortable row heights in the sidebar and the
  files, changes and search panels.
- Terminal tabs are named after the program running in them (`bash`, `zsh`, `htop`, `vim`, ...) and follow it as it
  changes, instead of "Terminal 2". (Linux; on Windows they keep their number.)
- A terminal tab closes itself when its shell exits (Ctrl+D, `exit`).
- With extra terminals open, the session's own terminal tab has an x too: its shell ends and the next terminal takes
  its place (asks first when claude runs in it). Its shell exiting does the same.
- Split panes (#77), like Windows Terminal: drag a session from the sidebar, or a terminal tab from the session
  header, onto the terminal and drop it on a side (the side lights up while you drag); every pane splits again the
  same way. Drag the bars between panes to share the room; a click in a pane gives it the keys (and makes its
  session the active one); hovering a pane shows whose it is and an x that takes it out of the split. The split
  button in the session header closes the split; the panes' shells keep running.
- Session history shows what each session would have cost at API prices (#74), "≈ $0.42" next to its message
  count, with its tokens in the tooltip. Counted from Claude's own transcripts, so no network call; a subscription
  isn't billed per token, so it's an estimate of how heavy a session was.
- Claude usage popover (#74): click the 5h / Week meters in the status bar for both windows with their reset times,
  and every session Claude reported on, with its model, context use and cost (Claude Code's own estimate). A
  session row opens it. Settings → General → "Claude limits show" switches the meters between used and remaining.
  The history's cost now counts the session's subagents too.
- Image viewer in the file preview (#75): PNG, JPEG, GIF, WebP, SVG, BMP, ICO and TIFF open as a picture, fitted to
  the pane (never above 100 %) on a checkerboard. Click the picture for its actual size and again to fit; Ctrl+= /
  Ctrl+- / Ctrl+0 or Ctrl+wheel zoom, and the bar under it has the same buttons, the size in pixels and the file size.
  An SVG switches to its text (and back) with **Show source** in the header.
- The diff of a changed image shows both versions side by side (HEAD and the working tree), with their sizes.
- Markdown files open rendered (#75): headings, lists and task lists, quotes, tables, code blocks with syntax colors,
  pictures next to the file and the HTML READMEs use for centered titles and logos. Web links open in the browser,
  links to files open them in the preview. **Show source** switches to the editor; a search hit, or a `file:line`
  clicked in the terminal, opens the text at that line.
- CSV and TSV files open as a table (#75): a sticky header, numeric columns aligned right, the delimiter (comma,
  semicolon or tab) guessed, quoted cells with line breaks; Shift+wheel scrolls sideways. **Show source** for the text.
- PDF viewer (#75), page by page: the page fitted to the pane, the same zoom as pictures, PgUp / PgDn or the bar's
  arrows for the other pages. Rendered on the CPU by hayro (pure Rust, no PDFium), one page at a time.
- Settings → Appearance (#73): an accent color (`#rrggbb`) over the theme's, the interface font and the code font
  (terminals, editor, diffs). A font field lists the installed fonts as you type (#92), each with a sample in its
  own face; arrows and Enter or a click pick one. The code font lists and accepts only monospaced fonts. They apply
  at once; a misspelled font name is refused with the installed names that come close.
- Settings → Appearance → **Modern look** (on by default) switches between the new look below (the floating main
  card, pill tabs, quieter rules) and the flat, ruled layout with accent-lined tabs and the earlier Dirigent Dark
  palette. The earlier palette is also a theme of its own, Dirigent Classic.
- Four more built-in themes in Settings → Appearance: Midnight (deep blue), Forest (green), Plum (violet) and Sand
  (a warm light one). Like the others, every text and mark color passes the contrast checks.
### Fixed

- A click outside a dialog (setup, branches, history, worktrees, confirmations, the new session picker) closes it,
  like Esc; so does a click elsewhere in the setup dialog for the open branch-prefix list. Menus and Quick Open
  already did.

### Changed

- The update check runs every 3 hours instead of once a day, so a new release shows the same day.
- The main area floats as a rounded card next to the panels, with no rules between the title bar, the panels and the
  status bar; tabs above the terminal (session, extra terminals, open files) are pills instead of an accent line.
  The line under the session header meets the panels' tab bars, the terminal text starts in line with the header
  above it, the panel tabs drop their accent underline, the active session row its accent bar (a session waiting on
  you keeps its bar), and the changed-file count sits next to the Changes icon.
- Dirigent Dark (the default theme) has crisper text and deeper panels: near-white primary text with clearly
  quieter secondary and dim text, darker side panels around a slightly lighter main card, and the terminal on the
  card's own colour. Every pair still passes the contrast checks.
- Session groups read as section labels: the project name a step smaller and quieter than the sessions under it,
  and groups set apart by space instead of a rule.
- The changes list is calmer: the open file is an inset rounded highlight (like the session rows) instead of a
  bar from edge to edge, an empty stage checkbox shows only on hover, and list rows are 2 px taller (24 px).
- The Changes panel: its dropdowns (⋯, Review, Commit ▾, the diff's view menu) hang below their button, right
  edges aligned, instead of at the pointer over the buttons; menu items are one line each (a tick marks the current
  choice, shortcuts sit on the right, explanations moved to tooltips, an item that can't run is greyed out). Review
  is an icon button, so the branch name gets the room. The commit message uses the UI font and the ✦ button sits
  next to Amend instead of over the text.
- The branch switcher is as tall as its list, opens where the new session picker does, and says on its own line
  that uncommitted changes come along. The keyboard highlight in the picker, branch switcher, history and setup
  lists is the neutral selection instead of dark blue.
- Search results read as blocks: the file's own icon and name with a match count, hits indented under it with dim
  line numbers, the line in the UI font and cut to start just before the match when it sits far in (so it's on
  screen), the match in bold.
- The diff header shows the file name first and its folder dimmed after it (the folder shortens first), and a chip
  only for staged changes.
- A calmer, cleaner look: dialogs, menus, Quick Open and tooltips float on a soft shadow (dialogs a little rounder);
  on/off settings are switches; checkboxes show a tick; buttons highlight on hover and show a press;
  segmented choices (Unified/Split, Card/Row…) mark the picked one as a raised pill; the selected session row has
  a hairline border and project groups a fainter divider. The new session picker is as tall as its list and stays
  put at the top while you type.
- Small motion: dialogs fade in and settle into place, menus, Quick Open, tooltips and status-bar messages fade in,
  and switches slide. Each is a single short animation (110–150 ms) that stops by itself, so an idle window stays
  idle; the system's reduce-motion setting turns them off.
- Plugins (#89): Settings → Plugins installs one from a git URL or lists the folders in `plugins/` next to
  settings.json. A plugin adds themes, file icons, commands (any command line or script, in the Command Center),
  prompts typed into Claude, hooks run when a session starts or Claude finishes or asks you something, and status
  bar items. Commands run where the session's shell runs (inside WSL for a WSL session). A plugin runs nothing until
  you trust it: a dialog lists what it runs, and any change to its files asks again. Each card shows the plugin's
  icon, screenshots, its themes drawn small and its file icons. The format is in [docs/plugins.md](docs/plugins.md);
  `plugins/helpers` is an example.
- File Icons (Atom), a plugin in `plugins/file-icons`: the file icons and colours of Atom's file-icons package for
  about 3,500 file names and extensions.
- A plugin catalog on the website (Plugins page) and in Settings → Plugins → Available: Install or Update with one
  click.

## [0.6.0] - 2026-12-17

### Added

- Linux: the update in the status bar installs itself when Dirigent is installed in `~/.local` (a release tarball
  or `scripts/install.sh`): it downloads the tarball, checks its hash, runs its `install.sh --prebuilt` and restarts.
  The apt package still updates with apt.
- Completion in the editor (#62). In a Godot project, `.gd` files ask the running Godot editor's language server:
  members after `.`, everything in scope while typing, with each item's documentation beside the list. Other files,
  or Godot not running: words from the open file, after three letters. Ctrl+Space opens it any time; Tab or Enter
  takes one, Up/Down moves, Esc closes it.
- GDScript (`.gd`) syntax colors in the editor, previews and diffs, and Godot file icons.
- Extra terminals (Ctrl+T) come back after a restart, as many as the session had, in the session's directory.
- Review comments in the diff (#63): hover a line and click "+" to comment on it, right under the line. A saved
  comment shows there as a card ("Note line N", edit, delete, its text) or, with Settings → Diff → Review
  comments → Row, as one compact row. "Send N comments to Claude" in the diff's header pastes them all into the
  session's Claude as one prompt (file, line, quoted code, comment) for you to send. Comments follow their line
  when the diff changes, and they're kept across restarts until sent.
- Review… in the Changes panel (#76): pick the staged changes, this agent's files or the whole branch (its commits
  against the default branch), and a new session "Review: <branch>" starts next to the current one with Claude
  already reviewing them. Edit, Write and NotebookEdit are off in it; it reports bugs, missed edge cases and
  missing tests, most severe first, each with file:line and a fix.

### Changed

- Ctrl+= / Ctrl+- / Ctrl+0 with focus in a terminal change only the terminal font size (1 px steps, Ctrl+0 back
  to the default); anywhere else they still zoom the whole UI (#72).
- The Changes panel is easier to scan: inside WSL a refresh button in the top row replaces the orange note, "No PR
  for this branch" is a plain line, This agent / All sits in the file list's own row, an empty list shows one note,
  and the commit box is one line until there is something to commit or you click it (#61).

## [0.5.0] - 2026-12-17

### Added

- Update check (Settings → General, on by default): at start and once a day Dirigent asks github.com for the
  newest release and shows a newer one in the status bar. With the Windows installer a click downloads it, checks
  its hash, closes Dirigent and starts the new version; otherwise it opens the release page.
- Windows installer (`dirigent-X.Y.Z-x86_64-windows-setup.exe`): installs for the current user without admin
  rights, adds Dirigent to the Start menu and Installed apps, and closes a running Dirigent first (after asking).
  The zip stays.
- Copy plan: when Claude puts a plan up for approval (plan mode), the session header offers "Copy plan", which
  copies the whole plan as Markdown. It stays until the next prompt.
- More terminals per session: Ctrl+T (or the + in the session header) opens another shell in the session's
  directory (inside WSL, its distro) as a tab next to the session's own; the x, a middle click or `exit` closes it.
  Not restored after a restart, and Claude started there isn't tracked. Settings → Terminal can give Ctrl+T back to
  the terminal (Claude Code's task list).
- Custom title bar (Settings → Layout, on by default on Windows): Dirigent's own bar replaces the system title
  bar, with the window buttons at its right. On Windows, snapping and the window menu work as before.
- The project picker (Ctrl+Shift+T) lists each project's three newest Claude sessions under it: Enter or a
  click resumes one (or switches to the tab that has it), like Session history.
- When Claude Code exits in a session (Ctrl+C, `/exit`), the terminal offers to resume it: Enter types the resume
  command, Esc or typing anything else dismisses the offer.
- Open files are tabs in the session header, next to the session itself: the session tab goes back to the terminal
  (like Esc), and the files stay one click away while you work in it.
- Find in terminal is also on Ctrl+Shift+H: Ctrl+Alt+F is AltGr+F, which types a character on many keyboard layouts.
- Project defaults keep `--advisor <model>`, `--system-prompt`, `--append-system-prompt` and `--ax-screen-reader`
  when a session is resumed.
- The project picker and the New session dialog have buttons for their actions (Open, Open with claude, Set up…;
  Cancel, Create session) next to the keyboard hints.

### Changed

- Windows 11 is no longer a preview: PowerShell, Command Prompt, Git Bash and WSL sessions are in daily use.

### Fixed

- Ctrl+Backspace deletes the word before the cursor in Claude Code and Unix shells (it sent ^H, which they read
  as a plain backspace); Windows shells keep ^H, which PowerShell already reads as Ctrl+Backspace (#51).
- Rejecting a permission prompt or a plan with Esc or Ctrl+C no longer leaves the session on "Needs you".
- Windows: closing Dirigent while it was minimized no longer makes it open as a tiny window next time.
- Windows: dead keys, AltGr characters and IME input work in the terminal (typing `ˇ` then `d` gave `ˇd`, not `ď`).
- Typing or pasting into the shell while the resume offer is shown dismisses it, so a later Enter can't type the
  resume command after your own line.

## [0.4.0] - 2026-12-01

A Windows 11 preview (PowerShell, Command Prompt, Git Bash and WSL sessions), editing files in the preview with
tabs, session history, themes and project colors.

### Added

- Windows (preview, first step, not yet tested on real hardware): Dirigent builds and runs on Windows 11 with
  PowerShell sessions. New sessions start PowerShell 7 when installed, else Windows PowerShell; Settings → Terminal →
  Shell picks Command Prompt or Git Bash instead. The Changes and Files panels follow `cd` in PowerShell and Command
  Prompt (your profile and prompt stay as they are). `dirigent <folder>` from a terminal reuses the running window.
  Settings live in `%APPDATA%\dirigent`, sessions and the log in `%LOCALAPPDATA%\dirigent`. Claude Code hooks, git
  writes, notifications and WSL come in the next steps.
- Windows (preview, second step): `claude` in a session (PowerShell, Windows PowerShell, Command Prompt, Git Bash)
  shows working / needs you / done and the usage limits, like on Linux, with your own statusLine still shown. The
  first prompt from the New session dialog, resume and the project's claude flags work in every shell; an npm
  install of claude works too. Ctrl-C goes to claude.
- Windows (preview, third step): git and notifications. Discarding a new file moves it to the Recycle Bin (a drive
  without one refuses and keeps the file). Cancel stops a fetch or push at once, ssh included, and Git Credential
  Manager never opens a sign-in window behind your back. Worktrees work, also for a project opened with
  `dirigent C:\some\dir`, and a folder typed in another case (`cd c:\users\…`) is still the same project. "Needs
  you" and "done" show as Windows notifications (always silent, so the Sound setting is hidden); clicking one opens
  its session. The exe has the Dirigent icon.
- Windows (preview, fourth step): WSL sessions. The New session picker lists your WSL distros; a session started in
  one (or at a `\\wsl.localhost\…` path) runs your login shell there, and the panels follow `cd` in bash and zsh.
  `claude` inside WSL shows working / needs you / done and the limits with your own Linux statusLine, and resume and
  session history find its sessions. The git panel runs git inside the distro (your Linux config, ssh and
  credentials); it refreshes after the agent's steps and at every prompt, or on a click, since Windows can't watch
  files inside WSL. One long-running helper per distro runs those git commands, so a refresh doesn't start WSL for
  each one. A `cd /mnt/c/…` there is the same folder as `C:\…`, with Windows git.
- Windows (preview): releases include `dirigent-X.Y.Z-x86_64-windows.zip` (`dirigent.exe`, `dirigent-hook.exe` and
  the Linux helper for WSL sessions); see README → Install.
- **File tabs**: every file opened in the preview gets a tab above it (per session); click one to switch, keeping
  its scroll position and cursor. Ctrl+W, the tab's x or a middle click closes it, and asks first while it has
  unsaved edits. Esc still goes back to the terminal, and the tabs are there again with the next file.
- **Edit files in the preview**: type, select with the mouse or Shift+keys, copy/cut/paste, undo/redo, auto-indent
  on Enter, Tab / Shift+Tab (also over selected lines), Ctrl+S saves. A dot next to the name marks unsaved edits;
  Esc, switching or closing the session, opening another file and closing the window ask before dropping them.
  When an agent changes the open file, it reloads (cursor kept, a short "Reloaded" notice) if you have no unsaved
  edits; otherwise a banner offers Reload (lose mine), Keep mine or Show diff. Ctrl+Z never goes back past a
  reload. Saving over a change made on disk asks first. Binary, non-UTF-8 and large files (over 2 MB / 50k lines,
  or lines over 2000 characters) stay read-only.
- New session dialog: a branch prefix dropdown (`feat/`, `fix/`, `chore/`, `docs/`, none) next to the branch field,
  `feat/` by default and remembered per project. The slug made from the session name never takes a `/` from it
  (`esc-ctrl-c`, not `esc/ctrl-c`).
- New session dialog: while Name is empty, `claude -p` on Haiku (off the UI thread, no tools, no saved session) names
  the session and its branch (prefix included) from the first prompt: right after you paste it, when you leave the
  prompt or press Create. It names the actual task and ignores instructions like plan mode or commit rules; "naming…"
  shows meanwhile. One call at a time (a newer one stops the older); closing the dialog stops it. A name or branch you
  type stays; a `Branch: x` line or a `## Branch` section (`Create feat/windows from main`) gives the branch as
  written. The prompt's first words (skipping headings and plan mode lines) name it only when claude can't.
- Settings → General → "Name new sessions with Claude" (on by default): off, the New session dialog makes no
  `claude -p` call; a branch written in the prompt and its first words still name the session.
- History: a project's past Claude Code sessions (project menu ⋯ → History…, or "Claude: Session history" in the
  Command Center), newest first, with Claude's title or your name for it, the first prompt, branch, message count
  and last activity; type to search titles and prompts. Enter resumes the session in a new tab where it was
  started, or switches to the tab that already has it. Read from Claude's own transcripts, never changed. A session
  that a claude outside Dirigent runs (Linux: its command line names it) or that was written in the last 2 minutes is
  marked "maybe running elsewhere" and asks before resuming, so two claude processes don't write one transcript. When
  a claude outside Dirigent works in the project (Linux), the list says so in its header. With no session open, the
  command asks for the project first.
- Themes: Slate (the new default), Neutral, Recessed, Ember, High contrast and Paper (light), picked in Settings →
  Appearance from cards with a small preview and applied at once. Your own themes are JSON files in `themes/` next
  to settings.json; any token left out or invalid comes from Slate, with a note saying which.
- Project colors: each project gets its own color, shown as a dot by its name and on its sessions' branch icons.
  Change it with ⋯ → Color… on the group header.

### Changed

- **New default theme, Dirigent Dark**, after VS Code's Dark Modern (Slate and the others stay in Settings →
  Appearance). File icons are colored by file type in every theme (Rust, TypeScript, JSON, Markdown, Dockerfile,
  .gitignore, lockfiles, …; folders have their own color), and a file's name carries its git status. The Files tree
  has indent guides, and list rows are a bit more compact (22 px). Themes have a new `file` token group for the icon
  colors.
- The `claude` shim that adds Dirigent's hooks is now part of `dirigent-hook` instead of a shell script: claude
  starts about 2 ms sooner, everything else behaves as before.
- Clearer layers and more contrast: the sidebar, main area and right dock are told apart, headers and tab bars are
  set off from their content, project groups have a stronger header with a divider, and the active session has a
  bold accent bar on a stronger background, unlike a hovered one. All small text now reaches WCAG AA (4.5:1): hints,
  line numbers, the Command Center and Settings labels included. Ignored files, placeholders and disabled controls
  stay faint but readable (3:1). Filled buttons (Publish, Commit) have dark text on the accent color.
- New session dialog: the first prompt is multi-line and wraps (3 to 10 lines, then it scrolls). Enter adds a line
  there, Ctrl+Enter creates the session. The prompt reaches claude as written (new lines and quotes intact, whatever
  your shell, also behind an alias that adds flags): it goes through a file in the runtime folder that the `claude`
  shim reads and deletes, never through the typed command.
- Every single-line field (dialogs, search, find, settings): a click places the cursor, drag or Shift+click selects,
  a double click selects a word, the field scrolls to keep the cursor visible, and Ctrl+C / X / V / A, Ctrl+Z / Y
  (undo, redo) and Ctrl+←/→ (word moves) work.

### Fixed

- Copying a selection made in Claude Code (it selects with the mouse itself and copies via OSC 52) now reaches the
  system clipboard; before, it was dropped. On Windows, Ctrl+C copies a selection (without one it stays ^C) and
  Ctrl+V pastes text, like Windows Terminal; with an image on the clipboard Ctrl+V still goes to Claude Code.
- Windows: discarding new files could be refused with "this drive has no Recycle Bin" when several discards ran at
  once, and always on a `subst` drive. Now they go to the Recycle Bin. A drive that really has none (a network share)
  still refuses and keeps the file, and so does an item too big for the bin (before, Windows asked whether to delete
  it permanently).
- Settings → Layout: Left / Right for Files, Changes and Search did nothing; only Sessions changed its dock.

## [0.3.0] - 2026-11-06

Find in the terminal, check progress in the PR/MR strip, and a round of fixes.

### Added

- **Find in the terminal** (Ctrl+Alt+F): searches the screen and the whole scrollback (also in full-screen apps),
  highlights every match, Enter / Shift+Enter step to the next / previous one, match case and regex toggles, Esc
  closes. Not Ctrl+F: the shell, Claude Code and less/vim use it.

### Changed

- The PR/MR strip shows check progress ("checks 3/5 · 1 failing", "all 5 passed") with each check's state and
  duration in a tooltip; clicking it opens the checks page. While checks run and the Changes panel is visible, the
  strip refreshes every 30 s. GitLab (with `glab`) lists the pipeline's jobs.
- The `+` on a project group header opens the New session setup dialog (name, git worktree, first prompt) for that
  project; Shift+click starts a session right away. The old instant behavior stays available as "Plain + opens" in
  Settings (Project default, Shell, Claude).

### Fixed

- Dirigent started from a terminal inside Dirigent used that session's Claude hook file as its settings.json
  ("Settings: 2 problems") and wrote into it. Settings are never read from or written to Dirigent's runtime folder.
- Interrupting Claude with Esc or Ctrl+C now ends the session's "working" state within about a second, instead of
  a minute later. Esc that only closes a Claude menu or switches its vim mode doesn't count.
- Settings: typing into a number field (e.g. Font size) no longer jumps back to the search box. After Enter or a
  click elsewhere the field keeps focus and shows the value just applied (it showed the previous one), and 13.52
  no longer shows as 13.520000457763672.
- Scrollbars in the diff (unified and split), file preview, Changes list, file tree and Search results can be
  dragged again, and clicking their track jumps there. They stopped responding as soon as any other part of the
  window redrew (e.g. a session spinner).
- In a window that isn't maximized (GNOME), the right panel's scrollbar and row buttons no longer sit under the
  window's resize edge, which took the clicks meant for them.

## [0.2.0] - 2026-11-06

A redesigned git workflow (branches, sync, push and pull, pull and merge requests) and sessions that name
themselves.

### Added

- **Automatic session names**
  - Sessions name themselves instead of "Session N": Claude Code's own title (`claude -n`, `/rename`, or the title
    it generates after the first response), else the first prompt shortened to a readable title, else the
    worktree's branch or the directory name.
  - A name you set yourself always wins and is never replaced; "Reset to automatic name" in the session menu
    brings the automatic one back.
  - A new Claude session in the same tab (a new `claude`, `/clear`) may update the automatic name.
  - Long names are cut with an ellipsis; the full name shows in a tooltip.
- **Branches** (Ctrl+Shift+O): switch, search, create, or check out a remote branch. Uncommitted changes that
  would move along ask first. The status bar shows the branch with ahead/behind counts.
- **Sync**: one button in the Changes panel that does the safe next step: Publish, Push, Pull, or tells you the
  branch has diverged or is up to date. Fetch, pull and push are also in the panel's ⋯ menu.
  - Pull is fast-forward only; Sync never merges or rebases.
  - Network commands run without a terminal, never prompt or store credentials, and can be cancelled (120 s
    timeout).
  - Optional background fetch (`git.fetch_minutes` in settings.json, off by default).
- **Pull requests and merge requests**
  - GitHub: with `gh` logged in, the panel shows the PR's number, state and checks, and creates a PR; without it,
    it opens the compare page.
  - GitLab: the merge request is created by the push itself; the state comes from `glab` when installed.
  - Commit & push and Commit, push & create PR from the commit button's menu.
- **Host mapping**: `git.hosts` in settings.json maps an SSH host (for example a self-hosted GitLab behind a
  separate SSH name) to its forge and web address.

### Changed

- A cleaner Changes panel: a repo bar with the branch, Sync and a ⋯ menu; checkboxes that stage and unstage; one
  commit button that follows the "This agent | All" choice; one view menu in the diff header.
- When a branch's remote was deleted (usually after a merge), Sync, Push and Create PR refuse to publish it again
  and offer "Switch to the default branch and pull" instead.
- settings.json keeps sections and keys it doesn't know, so an older or newer version of Dirigent never deletes
  your settings.

### Fixed

- The dock width fields in Settings → Layout can be typed into again.
- The APT repository build no longer fails when the release workflow passes relative paths.

## [0.1.1] - 2026-11-06

Install and update Dirigent with apt.

### Added

- A `.deb` package (`/usr/lib/dirigent`, `/usr/bin/dirigent`, a launcher entry and icon, runtime dependencies
  computed from the binaries), attached to each release.
- An APT repository on GitHub Pages, signed and rebuilt by every release: `sudo apt update && sudo apt upgrade`
  updates Dirigent.
- A hint at startup, and from `install.sh`, when a user-local install and the package are both installed.

## [0.1.0] - 2026-11-06

The first release: a native Linux app (Wayland and X11) for running many Claude Code sessions side by side.

### Added

- **Sessions**
  - One window, many terminal sessions: real PTYs rendered on the GPU with gpui.
  - Session list grouped by project; reorder sessions by dragging.
  - Rename sessions.
  - Context menu: close, restart, duplicate, resume, mark as read, copy path, open the folder.
- **Claude Code agents**
  - Per-session agent states (working, needs you, done) through hooks, without touching `~/.claude/settings.json`.
  - Claude usage limits in the status bar.
  - Desktop notifications that bring the window to the front when clicked.
  - Ctrl+Shift+J jumps to the next session that needs you.
- **Persistence**
  - Sessions, layout and window are restored after a restart.
  - Claude sessions are resumed with a safe set of their flags; permission bypasses are never replayed.
- **Projects and worktrees**
  - Fuzzy project picker with path completion.
  - Pinned projects.
  - Per-project defaults: start claude, its flags, a setup command.
  - A setup dialog that can give a session its own git worktree; when the last session closes, the worktree is kept or safely removed.
- **Git**
  - Changes panel that follows each shell's directory.
  - Diffs: unified or split, word-level, syntax-highlighted, and structural (moved code, reformatting ignored).
  - Per-agent change tracking: which files each agent changed.
  - Stage, unstage and discard per file or hunk.
  - Commit, amend, or commit only an agent's files.
  - Optional commit messages generated by `claude -p`.
- **Files**
  - Lazy, gitignore-aware file tree.
  - Read-only file preview with syntax highlighting.
- **Command Center** (title bar)
  - Quick open (Ctrl+P).
  - Command palette (`>`, Ctrl+Shift+P).
  - Search in files (`#`, Ctrl+Shift+F) with a Search panel.
  - Go to line (`:`).
- **Terminal**
  - Mouse selection: characters, words, lines.
  - Copy and paste with Ctrl+Shift+C and Ctrl+Shift+V; plain Ctrl+V still reaches the terminal.
  - Mouse reporting for terminal apps.
  - Ctrl+click opens links and `path:line` locations.
- **Layout**
  - Two docks around the terminal; Sessions, Files, Changes and Search can each live in either dock.
  - Move panels by dragging a tab or from its menu.
  - Collapse and resize each dock.
- **Settings**
  - A searchable page (Ctrl+,) over `settings.json`, with live hand edits.
  - UI zoom (Ctrl+= and Ctrl+-).
  - Terminal font size and scrollback.
  - Notifications, diff options and layout.
- **Command line**
  - `dirigent [--new] [--claude] [PATH]` opens a session in the running window (single instance).
  - `--install-desktop` adds a launcher entry and icon.
- **Releases**
  - Prebuilt Linux x86_64 tarballs with `install.sh --prebuilt` and SHA256 checksums.
  - CI checks formatting, clippy, tests, licenses and RustSec advisories.

[Unreleased]: https://github.com/jakuubkoo/Dirigent/compare/v0.8.3...HEAD
[0.8.3]: https://github.com/jakuubkoo/Dirigent/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/jakuubkoo/Dirigent/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/jakuubkoo/Dirigent/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jakuubkoo/Dirigent/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/jakuubkoo/Dirigent/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/jakuubkoo/Dirigent/releases/tag/v0.1.0
