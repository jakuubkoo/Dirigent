# Security policy

## Supported versions

Only the [latest release](https://github.com/jakuubkoo/Dirigent/releases/latest) gets security fixes. They ship as a
new patch or minor version, never as a change to a published one.

## Reporting a vulnerability

Please don't open a public issue. Use the private form:
[Report a vulnerability](https://github.com/jakuubkoo/Dirigent/security/advisories/new) (Security → Report a
vulnerability). Only the maintainer sees it.

Useful to include: the version (`dirigent --version`), the platform, steps to reproduce and what an attacker gains.

Dirigent is maintained by one person in their free time, so there is no guaranteed response time. You'll be credited
in the advisory unless you'd rather not be.

## What matters most

- Remote mode: pairing with a code, the ssh key it lets in (meant for Dirigent only: no shell, no port forwarding) and
  what a connected machine can do.
- Plugins: anything that runs a plugin's commands or hooks before you trusted its current files
  ([docs/plugins.md](../docs/plugins.md)).
- The self-update and the APT repository: installing something other than what was released.
- Saved database passwords leaving the OS keyring, or a write getting through the read-only database connection.
- A repository, file or terminal output that makes Dirigent run code just by being opened or shown.

Not a vulnerability in Dirigent: what Claude Code or a shell does in a session with your own permissions, and a plugin
you trusted doing what its dialog listed. Report problems in Claude Code itself to Anthropic.
