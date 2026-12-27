# Contributing

Bug reports, ideas and pull requests are welcome. By taking part you agree to the
[code of conduct](CODE_OF_CONDUCT.md). Security problems go through the [private form](SECURITY.md), not an issue.

- **Bug or idea:** [open an issue](https://github.com/jakuubkoo/Dirigent/issues/new/choose).
- **Small fix:** just send the pull request.
- **Bigger change:** open an issue first, so you don't build something that won't be merged.
- **Plugin** (themes, file icons, commands): see [docs/plugins.md](../docs/plugins.md); it can live in your own
  repository.

## Building

You need [rustup](https://rustup.rs) (it picks the compiler from `rust-toolchain.toml`) and, on Debian / Ubuntu, the
build packages:

```sh
sudo apt install $(scripts/install.sh --print-deps)
cargo run -p dirigent
```

On Windows, C code is compiled with `clang-cl`, so install LLVM and the Visual Studio C++ build tools.

| Crate | What it is |
|---|---|
| `crates/app` | the window: views, settings, themes (the `dirigent` binary) |
| `crates/session` | terminal sessions |
| `crates/hook` | `dirigent-hook`, the helper Claude's hooks, WSL and remote mode run |
| `crates/git` | git status, diffs, staging, commits |
| `crates/gitserve` | runs git inside a WSL distro for the app |
| `crates/syntax` | syntax highlighting and structural diffs |

## Before you open a pull request

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI runs the same on Linux, Windows and macOS. Tests that open a window are `#[ignore]`d.

- Add a line under `## [Unreleased]` in `CHANGELOG.md` when you change `crates/`, written for users. If users won't
  notice the change, say so in the pull request and it gets the `no-changelog` label.
- One topic per pull request. It is squashed into one commit, so its title becomes the commit subject.
- Add a test for logic you change, and a screenshot for UI changes.
- Dirigent stays at 0 % CPU when idle: no polling, and no file or git work on the UI thread.
- A new dependency needs a license `deny.toml` allows (no GPL / AGPL).

Contributions are under the [MIT license](../LICENSE), like the rest of the project.
