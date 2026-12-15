# CLAUDE.md

## What this is

mlog is a Rust/egui reimplementation of [glogg](https://github.com/nickbnf/glogg), a GUI log
file explorer (grep + less) for very large files. The goal is glogg's workflow and feature set,
plus fixes for its known gaps, and extends it to CSV/TSV tables, nested XML objects, packs and
plugins, and optional Claude integration. Read `docs/features.md` for the spec and priorities,
`docs/architecture.md` for the design, and `docs/plan.md` for milestones and their status.

## Clean-room rule (important)

glogg is GPL-3.0. This repo is MIT. Never copy, translate or closely paraphrase glogg source
code, and never paste it into the repo. Use glogg's documented behaviour and its observable UI as
the spec.

## Proprietary content rule (important)

This repo holds only generic code and fictional examples. Never add vendor names, vendor
documentation, real sample files, or proprietary tools, scripts or knowledge, including in tests,
docs, commit messages and issue text. Those belong in the user's internal packs repo; see
`docs/architecture.md` section 8. Real files for local testing go in `testdata/private/`, which
is git-ignored. Test data comes from `mlog-gen`, which invents everything it writes.

## Keep mlog generic

Support for particular domains or standards, such as 3GPP bulk CM, goes in separate pack repos
like `nkendra/mlog-3gpp`. Those repos use mlog's generic engines and pack rules. Put a feature in
mlog only if most users would want it. Performance-critical engines stay in Rust inside mlog,
and other repos supply only rules and plugins.

## Layout

- `crates/mlog-core/`: the engine. Synchronous; never depends on GUI, async or network crates.
- `crates/mlog/`: the egui/eframe application (and later CLI subcommands such as `mlog mcp`).
- `crates/mlog-gen/`: fictional test-data generator (logs, CSV/TSV, JSON Lines, nested XML).
- `crates/mlog-ai/` (from M7): MCP server and Claude client. The only crate that uses tokio.
- Dependencies point one way: `mlog` → `mlog-ai` → `mlog-core`. Nothing depends on `mlog`.
- `docs/`: spec, design, plan, benchmark results. Update them when decisions change, and keep the
  milestone status in `docs/plan.md` current.
- `testdata/`: small fixtures. `testdata/generated/` (big generated files) and
  `testdata/private/` (real files) are git-ignored.
- `staging/` (git-ignored): the user's local checklist of things to test and confirm, and
  where to resume. Read it at the start of a session and update it at the end.

## Commands

```sh
cargo build --workspace
cargo run -p mlog
cargo test --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo bench -p mlog-core                       # criterion benchmarks
cargo run --release -p mlog-gen -- log --size 1G --out testdata/generated/app-1g.log
cargo run --release -p mlog-gen -- --help      # formats: log, csv, jsonl, xml (all take --gzip)
cargo run --release -p mlog -- index FILE           # index a file; report lines and speed
cargo run --release -p mlog -- lines FILE 100 20    # print lines 100-119
cargo run --release -p mlog -- gunzip FILE.gz       # decompress next to the .gz via .partial
cargo run --release -p mlog -- decode FILE          # a pack decoder's text, FILE.txt; --trust, --pack DIR
cargo run --release -p mlog -- search FILE PATTERN  # matching lines; --count, -i, -v, -F, -W
cargo run --release -p mlog -- objects FILE --find 'Class=*'   # XML object index; --at, --pack DIR
cargo run --release -p mlog -- check FILE           # object checks; --pack DIR, --examples N
cargo run --release -p mlog -- table FILE 1 20      # CSV/TSV rows; -d, --no-header, --where F, --sort C
cargo run --release -p mlog -- table FILE --class C # an XML class's objects as a table
cargo run --release -p mlog -- table FILE --stats   # column statistics; --stats a,b, --top N
cargo run --release -p mlog -- profile FILE         # JSON Lines key paths and oddities; --flagged
cargo run --release -p mlog -- replace FILE PAT REP # find and replace into FILE.replaced; --redact, -n
cargo run --release -p mlog -- packs list           # pack folders and packs; `packs check DIR`
cargo run --release -p mlog -- plugins test DIR FILE  # run a pack's analyzers; list|trust|run
cargo run --release -p mlog -- setup claude         # explain the MCP setup; --apply does it
cargo run --release -p mlog -- mcp                  # MCP server on stdio (needs [claude] enabled)
scripts/macos-app.sh [--install]                    # build mlog.app (ad-hoc signed)
```

CI (`.github/workflows/ci.yml`) runs `fmt --check`, clippy with `-D warnings`, and tests on
macOS only. Run fmt, clippy and tests before committing.

Shells may alias `grep` to another tool such as ugrep. Use `/usr/bin/grep` when the exact tool
matters, as in benchmarks.

## Conventions

- Performance rules from `docs/architecture.md` are requirements: never load the file into
  memory, never block the UI thread, make long work cancellable, render only visible lines.
- Rust edition 2024, stable toolchain (`rust-toolchain.toml`).
- Commit `Cargo.lock` (this is an application).
- eframe/egui change their API often between releases. Check the version in `Cargo.lock` and its
  docs, and let the compiler confirm, rather than relying on memory of older versions.
- Keep the GUI layer thin; put logic in `mlog-core` where it can be unit-tested.
- macOS first, but keep Linux and Windows possible: follow the portability rules in
  `docs/architecture.md` section 11 (OS-specific code behind `cfg` in small `platform` modules,
  `Path` rather than strings, no `sh -c`, no hard-coded config paths).
