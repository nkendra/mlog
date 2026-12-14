# mlog

A fast log file explorer for very large files: a modern successor to
[glogg](https://github.com/nickbnf/glogg).

> **Status: pre-alpha.** The design and plan are written and the foundations (milestone M0) are
> in place: an empty application window, a test-data generator and benchmark baselines. There is
> no file viewer yet. See [docs/plan.md](docs/plan.md) for progress.

## Why

glogg is a "graphical, interactive combination of grep and less" for browsing and searching huge
log files. It is excellent at that job and has been unmaintained since 2018. mlog aims to keep
the same workflow:

- Open multi-GB files (10–20 GB and more) instantly, without loading them into memory.
- Search with regular expressions, wildcards or fixed strings, with matches in a live filtered
  view beneath the full file.
- Highlight lines with colour rules, mark lines of interest, and see where everything sits in
  the file on an overview bar.
- Follow a growing file like `tail -f`.
- Navigate from the keyboard, vi/less-style.

It also fixes glogg's known gaps (dark mode, tabs, native Apple Silicon builds, reliable file
watching) and goes further:

- gzip-compressed logs opened directly.
- CSV and TSV files as sortable, filterable tables.
- Nested XML and JSON: object paths, parent/child navigation, structure profiles.
- Packs and plugins that add domain knowledge (formats, rules, checks) without changing mlog.
- Optional Claude integration through MCP, off by default, for triaging errors and reviewing
  unusual records.

See [docs/features.md](docs/features.md) for the full spec and priorities.

## Tech

Rust, with [egui](https://github.com/emilk/egui)/eframe for the GUI. The engine lives in a
GUI-free crate (`mlog-core`) so it can be tested and benchmarked on its own. macOS comes first;
the code is kept portable so Linux and Windows can follow. See
[docs/architecture.md](docs/architecture.md).

## Building

Install Rust with [rustup](https://rustup.rs), then:

```sh
cargo build --release
cargo run -p mlog
cargo test --workspace
```

## Test data

`mlog-gen` writes fictional files of any size for tests and benchmarks:

```sh
cargo run --release -p mlog-gen -- log   --size 5G   --out testdata/generated/app-5g.log
cargo run --release -p mlog-gen -- csv   --size 1G   --delimiter tab --out testdata/generated/table.tsv
cargo run --release -p mlog-gen -- jsonl --size 500M --gzip --out testdata/generated/events.jsonl.gz
cargo run --release -p mlog-gen -- xml   --size 2G   --out testdata/generated/inventory.xml
```

The same `--seed` always produces the same file. `testdata/generated/` is git-ignored.

## Layout

```
crates/mlog-core/   engine: file access, record index, search, marks, filters
crates/mlog/        egui application
crates/mlog-gen/    fictional test-data generator
docs/               feature spec, architecture, plan, benchmarks
testdata/           small fixtures (generated/ and private/ are git-ignored)
```

## License

[MIT](LICENSE). mlog is an independent implementation inspired by glogg (by Nicolas Bonnefon,
GPL-3.0). It does not contain glogg's code.
