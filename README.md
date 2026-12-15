# mlog

A fast log file explorer for very large files: a modern successor to
[glogg](https://github.com/nickbnf/glogg).

> **Status: pre-alpha, close to glogg parity.** mlog opens multi-GB files at once, indexes them
> at disk or page-cache speed, scrolls and jumps anywhere instantly, follows growing files, and
> searches them in parallel with results shown as they arrive. Highlighters, marks, recent
> files with their positions, session restore, settings and an encoding picker are in (M4).
> Huge XML files get an object index: the path of the object at the cursor, references you
> can follow, and finding objects by path pattern, with rules from packs (M6). Claude Code can
> query files through `mlog mcp`, and its findings show in mlog (M7). See
> [docs/plan.md](docs/plan.md) for progress and [docs/benchmarks.md](docs/benchmarks.md) for
> numbers.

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
- CSV and TSV files, and XML records, as sortable, filterable tables with column statistics.
- Nested XML and JSON: object paths, parent/child navigation, structure profiles.
- Packs and plugins that add domain knowledge (formats, rules, checks, decoders for binary
  formats) without changing mlog.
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

On macOS, `scripts/macos-app.sh --install` builds `mlog.app`, with its icon, and copies it to
`~/Applications`. `scripts/make-icon.py` draws the icon (`assets/icon.png`).

Open files with `mlog FILE...`, File > Open (Cmd+O), File > Open Recent, or by dropping them on
the window. Started with no files, mlog reopens the ones open last time, where you left them.
Settings and remembered state live in `~/Library/Application Support/mlog` on macOS
(`MLOG_CONFIG_DIR` overrides it). Keys in the view:

| Keys | Action |
|---|---|
| Up/Down, `j`/`k` (with a count, as in `25j`) | Move the current line |
| PgUp/PgDn, Space/`b` | Scroll a page |
| Home/End, Cmd+Up/Cmd+Down | First or last line |
| Left/Right, `h`/`l`, `0`/`$` | Scroll sideways |
| `Ng` or `NG` | Go to line N; `g` alone or Cmd+L opens Go to Line; `G` goes to the end |
| `f` | Follow the end of a growing file |
| Cmd+F, then Enter | Search: matching lines fill the filtered view below |
| `/`, then Enter or Shift+Enter | Quick Find forward or backward, without filtering |
| `n`/`N`, `*`/`#` | Find again; find the selected text forward or backward |
| `m`, or click left of a line number | Mark or unmark the line; marked lines join the filtered view |
| `]`/`[` | Next and previous mark |
| Cmd+Shift+F | Find Objects by path pattern, in an XML file with an object index |
| Cmd+, | Settings: font, size, theme, density, packs, Claude |
| Cmd+C | Copy the selection, or the current line |
| Cmd+R, Cmd+W | Reload, close |

Command-line use (more subcommands will follow):

```sh
mlog index app.log            # line count, longest line, encoding, indexing speed
mlog lines app.log 1000 20    # print lines 1000 to 1019
mlog search app.log 'ERROR|WARN'   # matching lines with line numbers (-c count, -i, -v, -F)
mlog gunzip app.log.gz        # write app.log next to it (via app.log.partial); never overwrites
mlog objects export.xml --find 'Cell=*'   # index XML objects (cached), find them by path
mlog objects export.xml --at 123456       # the path of the object at a byte offset
mlog check export.xml         # XML errors, duplicate paths, broken references, pack checks
mlog packs list               # pack folders, the packs found, and problems
mlog packs check DIR [FILE...]   # check a pack, and which files it detects
mlog table data.csv 1000 20   # a CSV or TSV as a table: dialect, row count, rows 1000 to 1019
mlog table data.csv --where 'status = DOWN' --sort value --desc   # filter and sort
mlog table export.xml --class Cell --where 'maxPower > 40'         # an XML class as a table
mlog table data.csv --stats status,region   # column statistics: counts, range, common values
mlog profile events.jsonl --flagged         # JSON Lines: rare, missing and mixed-type keys
mlog replace app.log 'user=([a-z]+)' 'user=<$1>' --dry-run --show 5  # find and replace (or --redact ip)
mlog plugins list             # the packs' plugins and tools, and whether each is trusted
mlog plugins run FILE ANALYZER   # run a pack's analyzer; findings go to the findings panel
mlog plugins test DIR [FILE...]  # for pack authors: every analyzer on sample files
```

## Tables

CSV and TSV files open as tables: a pinned header, columns you can resize (drag a header edge),
hide, move and fit (right-click a header, or the Columns menu), and Row Details with every field
of the current row. mlog guesses the delimiter, quoting and header row, and the toolbar changes
them; View > Table View shows any file as a table. Quoted fields may hold delimiters and
newlines. The Filter box keeps the rows that pass a filter such as
`status = DOWN and value > 500`, clicking a header sorts by that column, and a header's
Column Statistics… counts its values: empty, different, minimum and maximum, and the most
common ones (see [docs/tables.md](docs/tables.md)). Search, marks and Go to Line work as in the text view, and
Text View goes back to the same line. For an indexed XML file, View > Object Table shows one
class's objects the same way: their paths and attributes as columns, filtered and sorted
over the whole class. XML without ids, such as an XML log of `<event>` elements, gets one row
per repeated element.

## Find and replace

File > Find and Replace… (Cmd+Option+F) changes text across a whole file, or redacts IP
addresses, emails, MAC addresses and tokens as consistent pseudonyms. It works on one column
of a table too. A preview shows how many lines change and the first changes. The result goes
to a new file by default, through a `.partial` file, and changing the file itself needs a
confirmation. A 10 GB log takes about 16 s, and the output matches `sed`. See
[docs/replace.md](docs/replace.md).

## Claude

mlog can answer Claude Code's questions about a file through MCP tools: search, count, read
lines, summarise errors, look up and profile XML objects, query and count tables, and map
the structure of JSON Lines. Claude never gets a whole file:
each answer is at most about 20 KB, IP and email addresses, MAC addresses and tokens are
replaced by pseudonyms, and every call is logged. What Claude finds appears in mlog's findings
panel. It's off until you turn it on:

```sh
mlog setup claude             # what Claude would see, and what --apply does
mlog setup claude --apply     # turn it on and register `mlog mcp` with Claude Code
```

Then ask Claude Code, for example, "Use mlog to find out why app.log's requests started
failing". For skills that guide it (triage, reviewing XML objects, writing packs and plugins), install
the `mlog` plugin from this repo, in Claude Code:

```
/plugin install mlog --marketplace nkendra/mlog
```

## XML objects and packs

For an XML file, mlog can index every object (an element with an `id`, say) and show the path of
the one at the cursor in a bar above the view, such as `Region=R1,Site=S1,Equipment=EQ1`. Click
a part to go to it. On a line that refers to another object, the bar says whether the target
exists and goes to it. Find References searches the file for the current object's path. Find
Objects (Cmd+Shift+F) lists objects by pattern: `*` and `?` within a part, `**` for any number
of parts.

Which elements are objects, how paths are written and which elements hold references comes from
a **pack**: a folder with an `mlog-pack.toml`, usually in its own repo. Add pack folders in
Settings. Without a pack, an XML file gets an "Index objects" button that uses generic rules.
See [docs/packs.md](docs/packs.md) for the format, and `testdata/packs/` for an example. The
index is saved in the cache folder, so a file opens with its objects at once the next time.

**Checks** (View > Run Checks, or `mlog check FILE`) look through every object: XML errors,
objects that share a path, references to objects that aren't in the file, and the pack's own
rules, such as which parent a class needs, required attributes, and allowed values or ranges.
A 2 GiB file takes a few seconds once indexed.

**Plugins** (View > Analyzers) are programs in a pack, usually short Python scripts, for
analyses rules can't express, such as outliers across every object of a class. They ask mlog
for what they need ("every Cell with its maxPower") rather than reading the file, so they stay
fast on big files, and what they find appears in the findings panel. **Tools** (View > Tools)
run a command on the current line or object and show its output. mlog runs a plugin or tool
only after you trust it, and asks again when its script changes. See
[docs/plugins.md](docs/plugins.md).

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
crates/mlog-core/   engine: file access, record index, search, marks, XML objects, packs, queries
crates/mlog-ai/     MCP server for Claude Code (the only crate using tokio)
claude-plugin/      Claude Code plugin with skills (marketplace in .claude-plugin/)
crates/mlog/        egui application
crates/mlog-gen/    fictional test-data generator
docs/               feature spec, architecture, packs, plan, benchmarks
testdata/           small fixtures and an example pack (generated/ and private/ are git-ignored)
```

## License

[MIT](LICENSE). mlog is an independent implementation inspired by glogg (by Nicolas Bonnefon,
GPL-3.0). It does not contain glogg's code.
