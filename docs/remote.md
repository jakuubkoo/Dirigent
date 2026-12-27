# Remote mode

Shows the sessions of the Dirigent running on another machine and lets you type into them, review and commit their
changes, and edit their files. They keep running there when you disconnect. The connection is your system's `ssh`;
Dirigent opens no port for it.

## Connect

`Remote: Connect…` in the command palette (Ctrl+P, then `>`), or `dirigent --connect HOST`. HOST is what you would give
`ssh`: `user@server`, or a name from `~/.ssh/config`. Dirigent has to run on that machine, and `ssh` has to get in with a
key (it never asks for a password). *Pair with a code…* in the same dialog sets the key up.

Connect to as many machines as you like: the server tab of the Sessions panel lists them all, and they connect again at
the next start (Settings → Remote).

An older Dirigent on the host stays usable; what it can't do yet is hidden or says so.

## A machine without a display

On a Linux server, or a computer nobody is logged in to:

```sh
dirigent --headless
```

It runs without a window and needs no X11 or Wayland. Its sessions are restored as usual. It stays in the foreground;
Ctrl+C, SIGTERM and closing its terminal save the state and quit. While it runs, `dirigent some/dir` over ssh adds a session to it; a window can't be opened at the same
time (stop it first).

As a service of your user, started at boot, in `~/.config/systemd/user/dirigent.service`:

```ini
[Unit]
Description=Dirigent without a window

[Service]
ExecStart=/usr/bin/dirigent --headless
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now dirigent
sudo loginctl enable-linger "$USER"   # runs without you being logged in
```

With `scripts/install.sh` the program is `%h/.local/bin/dirigent`. Stopping the service ends the programs in its sessions,
Claude included; Claude sessions can be resumed after the next start.

`--headless` is for Linux. macOS isn't supported. On Windows, run it inside WSL, where `ssh`
to that machine has to land too. With Dirigent installed in Windows as well, you get the Windows one while it runs, else
the one in WSL. A machine paired with an earlier version needs pairing again for that.

## Images

Ctrl+V with an image in this machine's clipboard sends it to the host (20 MB at most) and pastes the file's path into the
session. The file is readable only by your user there and is gone when Dirigent quits on the host; the last 20 are kept.

## Databases

While a host's session is shown, the Database panel is for its project there: the host's Dirigent reads the project's
`.env`, connects to the database (so `127.0.0.1`, Docker service names and SQLite files are the host's) and sends the rows
over. Reading, confirmed writes, Commit / Roll back and Cancel work as they do here. When the connection to the host ends,
a write that wasn't committed is rolled back.

One connection is open at a time: one made before you switched machines stays until you disconnect it, and says which
machine it is on.

Passwords you type are saved in this machine's keyring, connections and SQL history in this machine's state file. The
host needs a Dirigent that can do this; an older one says so on Connect.
