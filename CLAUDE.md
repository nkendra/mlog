# CLAUDE.md

## What this is

mlog is a Rust/egui reimplementation of [glogg](https://github.com/nickbnf/glogg), a GUI log
file explorer (grep + less) for very large files. The goal is glogg's workflow and feature set,
plus fixes for its known gaps. Read `docs/features.md` for the spec and priorities, and
`docs/architecture.md` for the design.

## Clean-room rule (important)

glogg is GPL-3.0. This repo is MIT. Never copy, translate or closely paraphrase glogg source
code, and never paste it into the repo. Use glogg's documented behaviour and its observable UI as
the spec.

## Layout

- `crates/mlog-core/`: GUI-free engine. Must never depend on a GUI crate.
- `crates/mlog/`: the egui/eframe application. It depends on `mlog-core`, never the reverse.
- `docs/`: feature spec and architecture notes. Update them when decisions change.
- `testdata/`: small fixtures. Big generated fixtures go in `testdata/generated/` (git-ignored).

## Commands

```sh
cargo build --workspace
cargo run -p mlog
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
```

CI (`.github/workflows/ci.yml`) runs `fmt --check`, clippy with `-D warnings`, and tests on
Linux, macOS and Windows. Run fmt, clippy and tests before committing.

## Conventions

- Performance rules from `docs/architecture.md` are requirements: never load the file into
  memory, never block the UI thread, make long work cancellable, render only visible lines.
- Rust edition 2024, stable toolchain (`rust-toolchain.toml`).
- Commit `Cargo.lock` (this is an application).
- eframe/egui change their API often between releases. Check the version in `Cargo.lock` and its
  docs, and let the compiler confirm, rather than relying on memory of older versions.
- Keep the GUI layer thin; put logic in `mlog-core` where it can be unit-tested.
