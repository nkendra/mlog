# mlog

A fast, cross-platform log file explorer: a modern successor to [glogg](https://github.com/nickbnf/glogg).

> **Status: pre-alpha.** The repository is scaffolded and the feature spec is written. There is
> no working application yet.

## Why

glogg is a "graphical, interactive combination of grep and less" for browsing and searching huge
log files. It is excellent at that job and has been unmaintained since 2018. mlog aims to keep
the same workflow:

- Open multi-GB files instantly, without loading them into memory.
- Search with regular expressions, wildcards or fixed strings, with matches in a live filtered
  view beneath the full file.
- Highlight lines with colour rules, mark lines of interest, and see where everything sits in
  the file on an overview bar.
- Follow a growing file like `tail -f`.
- Navigate from the keyboard, vi/less-style.

On top of that it fixes glogg's known gaps: dark mode, tabs, native Apple Silicon builds,
reliable file watching on every OS, Unicode paths, and more. See [docs/features.md](docs/features.md)
for the full spec and priorities.

## Tech

Rust, with [egui](https://github.com/emilk/egui)/eframe for the GUI. The engine lives in a
GUI-free crate (`mlog-core`) so it can be tested and benchmarked on its own. See
[docs/architecture.md](docs/architecture.md).

## Building

Install Rust with [rustup](https://rustup.rs), then:

```sh
cargo build --release
cargo run -p mlog
cargo test --workspace
```

## Layout

```
crates/mlog-core/   engine: files, line index, search, marks, filters
crates/mlog/        egui application
docs/               feature spec and architecture notes
testdata/           small sample logs for tests
```

## License

[MIT](LICENSE). mlog is an independent implementation inspired by glogg (by Nicolas Bonnefon,
GPL-3.0). It does not contain glogg's code.
