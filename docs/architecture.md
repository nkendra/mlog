# mlog architecture

This is the approved design (2026-12-14). `features.md` is the feature spec, and `plan.md` tracks
milestones and records decisions. Update this file whenever the design changes.

## 1. Constraints

- Files of 10 to 20 GB (uncompressed), often gzipped, on local disks. Logs may grow, shrink or be
  replaced while open.
- macOS on Apple Silicon first. Linux and Windows aren't targets yet, but nothing should make them
  a rewrite later (section 11).
- mlog stays generic. Domain support lives in separate pack repos, and proprietary content lives
  only in an internal repo (section 2).
- Clean room: glogg is GPL-3.0 and mlog is MIT, so glogg's source is never copied, translated or
  closely paraphrased.

## 2. Repositories

| Repo | Visibility | Contains |
|---|---|---|
| `nkendra/mlog` | Public | The app, the generic engines, the pack and plugin formats, the public Claude Code plugin with generic skills, fictional examples. |
| `nkendra/mlog-3gpp` | Public | 3GPP support as packs: bulk CM object and DN rules, 3GPP containment checks, a bulk CM skill, generic plugins, fictional test files. Only people who need it install it. |
| Internal packs repo, e.g. `<team>-mlog-packs` | Internal git | Vendor skills and packs, proprietary tools and plugins, sanitised samples, team defaults (`team.toml`). |

Packs stack: a vendor pack `extends` the 3GPP pack, which runs on mlog's generic engines.

## 3. Workspace layout

```
crates/
  mlog-core/   the engine: synchronous; no GUI, async or network dependencies
  mlog-ai/     MCP server, Claude Messages API client, agent loop; tokio lives only here (M7)
  mlog/        the binary: egui GUI plus CLI subcommands (mlog mcp, mlog index, mlog packs, ...)
  mlog-gen/    synthetic test data: logs, CSV, JSON Lines, nested XML (all fictional)
claude/        public Claude Code plugin: MCP registration and generic skills (M7)
examples/      fictional example packs and plugins (M6 onward)
docs/          this design, the feature spec, the plan, benchmark results
testdata/      small fixtures; generated/ and private/ are git-ignored
```

Dependencies point one way: `mlog` → `mlog-ai` → `mlog-core`. Nothing depends on `mlog`.

## 4. Principles

1. **Never load the whole file.** Read with positional I/O into a bounded block cache, and keep
   only compact indexes in memory.
2. **Never memory-map a file we don't own** (decision D1).
3. **Never block the UI thread.** Long work runs on worker threads, reports progress and can be
   cancelled.
4. **Render only what is visible.**
5. **The file isn't ours.** It can grow, shrink or be replaced. Detect that and report it; never
   crash.
6. **Deterministic work in Rust, judgment for Claude.** Anything with one right answer over the
   whole file is engine code. Claude calls it as a tool instead of working it out.
7. **Generic core, rules in packs.** Format-specific behaviour is data (packs) or plugins, never
   hard-coded domain knowledge.
8. **Portable by construction** (section 11).

## 5. Engine (`mlog-core`)

```
 ┌──────────────────────────── mlog (binary) ─────────────────────────────┐
 │  GUI (eframe/egui)                          CLI subcommands            │
 │  tabs · LogView · FilteredView · TableView   mlog [FILE]   (GUI)       │
 │  DetailPane · OverviewBar · FindingsPanel    mlog mcp      (stdio MCP) │
 │  dialogs (highlighters, settings, replace)   mlog index|search|lines   │
 └──────────────┬─────────────────────────────────────┬───────────────────┘
                │                                     │
 ┌──────────────▼───────────────┐      ┌──────────────▼─────────────────┐
 │ mlog-core (sync, no GUI/net) │◄─────┤ mlog-ai (tokio lives here)     │
 │ source: positional reads,    │      │ MCP server (stdio + localhost) │
 │   block cache, change poll,  │      │ plugin tools re-exported       │
 │   gzip (copy, then index)    │      │ Claude Messages API client     │
 │ index: RecordIndex (sparse)  │      │ agent loop, cost tracking      │
 │   newline | csv | xml-elem   │      └────────────────────────────────┘
 │ decode: utf-8/latin-1(/utf16)│
 │ search: matchers, jobs,      │
 │   MatchSet, LineSet algebra  │
 │ mo: MO index, DN, references │
 │ marks, highlighters, sessions│
 │ formats: json/xml/csv parse, │
 │   profiling, templates       │
 │ timestamps                   │
 │ packs: loader, rules, checks │
 │ plugins: host, JSON-RPC      │
 │ query: bounded tool API,     │
 │   redaction, findings store  │
 │ transform: replace/redact    │
 └──────────────────────────────┘
```

### 5.1 Source

- **Reads.** Positional reads (`read_at` on Unix, `seek_read` on Windows) behind a small
  `platform` module.
- **Block cache.** Fixed-size blocks (64 KiB to start), least-recently-used eviction, bounded
  size (64 MB to start).
- **Sequential scans.** Indexing and search use large reads (1 to 8 MiB) with read-ahead.
- **Change detection.** Every 250 to 500 ms, poll size, modification time and file identity
  (inode, or file index on Windows).
  - Growth extends the indexes.
  - A shrink or an identity change triggers a reload, and the UI says what happened.
  - OS file-change events (`notify`) may be added later as a latency hint, never for correctness.
- **gzip, v1.** Decompress in the background into an ordinary file that the user can see and
  owns. mlog keeps no hidden copies, so it leaves nothing behind. The rest of the engine sees a
  growing file, so the top is viewable at once.
  - **Ask first.** Opening `app.log.gz` asks whether to write `app.log` next to it, showing the
    estimated size and the free space. The choices are: decompress here, choose another
    location, or cancel. A setting can make "decompress here" the default.
  - **Partial files.** Output goes to `app.log.partial` and is renamed to `app.log` when it is
    complete, so an incomplete file never carries the final name. Cancelling, or closing the
    tab before decompression finishes, deletes the partial file. After a crash, opening the
    `.gz` again finds the leftover `.partial` and offers to delete it.
  - **Existing output.** If `app.log` already exists, mlog offers to open it as it is. The
    gzip trailer records the size modulo 4 GiB. If the file's size agrees, it is almost
    certainly a complete copy, and mlog says so. Otherwise, mlog shows both files' sizes and
    modification times and lets the user decide (a multi-member file can disagree even when
    complete). mlog never overwrites a file without asking.
  - **Failures.** If the folder is read-only, mlog says so and offers another location. If the
    disk fills, decompression stops, the part written so far stays viewable, and mlog explains
    what happened.
  - **No prompts outside the GUI.** CLI and MCP never prompt: the CLI takes an explicit output
    path (`mlog gunzip`), and MCP tools work on files that are already decompressed.
  - The estimated size comes from the compression ratio of the first few MiB. The gzip trailer
    stores the size modulo 4 GiB, so it can't be trusted for large files.
  - Concatenated (multi-member) gzip files are supported.
- **gzip, v2 (optional, only if v1's disk use or open time hurts).** During the same pass, save a
  checkpoint every ~16 MB of output: the compressed-stream position plus the 32 KB of history
  needed to resume there (the zran technique, implemented from the published algorithm). This
  gives random access and parallel search without a full copy, at about 0.2% of the
  uncompressed size.

### 5.2 Record index

- **Sparse.** Store the byte offset of every K-th record start. K = 64 costs 0.125 bytes per
  line, or 12.5 MB for 100M lines. To find record *n*, jump to its checkpoint and scan forward
  (`memchr`) past at most K−1 boundaries.
- **Line length.** Track the longest line seen, for the horizontal scrollbar.
- **Growth.** Extend incrementally as the file grows. Treat a final line without a newline as
  partial, and re-scan it on growth.
- **Pluggable boundary scanners:**
  - newline, for logs (LF and CRLF);
  - CSV, using the `csv-core` state machine so quoted newlines work. This scan is sequential,
    because quote state makes blind parallel splitting ambiguous;
  - flat XML element, one record per repeated element.
- **Encodings.** UTF-8 and ASCII-compatible encodings (Latin-1, Windows-1252) first. UTF-16
  later: detect the BOM, scan for two-byte newlines, and transcode chunks for search.

### 5.3 Search

- **Buffer-oriented** (the ripgrep approach): run `regex::bytes` over a 4 MiB chunk, then count
  newlines to get line numbers. A match that crosses a newline (possible with `\s` or `[^x]`) is
  checked again against its first line alone, so results are always per line. Our own engine
  reached 12 to 15 GiB/s on a cached file and disk speed on a larger one (`benchmarks.md`, M3),
  so the planned `grep-searcher` spike wasn't needed (decision D19).
- **Modes:** regular expression, wildcard (`*`, `?`, `[]`, `[!]`), fixed string. Options:
  ignore case, and inverse. Regexes use multi-line mode with CRLF support, so `^` and `$` work
  per line in CRLF files too.
- **Execution:** a `Job` splits the range into parts of about 32 MiB, cut at index checkpoints
  so each part knows its first line number, and runs them on one thread per core. Results
  appear as parts finish. Cancelling sets a flag the threads check between chunks; it takes
  2 to 11 ms.
- **Sessions:** a `Session` keeps a search current. It searches what is indexed, then only what
  is indexed or appended later; an unterminated last line is searched again once it grows. A
  reload of the file starts over. This is the auto-refresh, and it is always on.
- **Results:** `MatchSet` is a list of per-part `LineSet`s, so adding a finished part doesn't
  copy the others.
- **`LineSet`.** An ordered set of line numbers in blocks of 65,536, each a sorted array of
  16-bit offsets while sparse, or a bitmap once dense: at most about 2 bytes per line held, or 1
  bit per line in range. It has `len`, `nth(i)`, `rank(line)` and `contains`. Marks, context
  lines and combined filters will build on it.
- **Quick Find** (`Find`) looks for the next or previous match from a line on a background
  thread: forward in one scan, backward in windows of 262,144 lines.
- **In-line highlighting.** Match spans are computed only for the visible rows, from a second
  regex compiled for decoded text.

### 5.4 XML object index

- **Indexing.** One streaming pass (`quick-xml`), shared with record indexing and gzip, records
  each object's start and end offsets, parent, depth, class (interned) and id.
  - Roughly 40 bytes per object, so 4 million objects take about 160 MB.
  - The index is saved in mlog's cache directory, keyed by file identity, so reopening is
    instant.
- **Lookup.**
  - A hash of each object's path (for example a 3GPP DN) maps to the object, for exact lookup.
  - Pattern search over paths: `*` within one component, `**` across any number of components.
  - Class and attribute queries.
- **Breadcrumb.** For any byte offset, find the innermost containing object and show its path.
- **References.**
  - Attributes matching a pack's reference patterns, whose values parse as paths, become links.
  - "Find references" is a literal search for the object's path.
  - References to missing targets are flagged.
- **Rules come from packs** (section 8.2). Without a pack, mlog falls back to a generic
  breadcrumb of element names plus their `id` or `name` attributes.
- **Columns.** Attribute extraction for tables and plugins runs in parallel, and the extracted
  columns are cached.

### 5.5 Other engine modules

- **`formats`:**
  - pretty trees for JSON (`serde_json`) and XML (`quick-xml`), including payloads embedded in
    log lines;
  - JSON Lines structure profiles: key-path frequencies, outliers, type inconsistencies;
  - error-template mining, which masks numbers, hex, UUIDs, IPs, paths and quoted strings, then
    groups and counts.
- **`timestamps`:** sniff common formats, or take one from a pack. Used for go-to-time (binary
  search, assuming roughly monotonic times) and time-bucketed counts.
- **`marks`, `highlight`, `settings`** (M4):
  - `Marks` is a set of line numbers. `Filtered` merges marks with a search's `MatchSet` for
    the filtered view, each line once, with `nth` and `rank` like a `LineSet`.
  - Highlighters are ordered rules (pattern, mode, case, text and background colours), and
    the first one that matches a line decides its colours. They match the decoded text.
  - `settings.toml` holds the user's choices (font, size, theme, density, highlighters).
    `state.toml` holds what mlog remembers by itself: open tabs, the 30 most recent files with
    their position, cursor, follow, marks, search and encoding, and the search history. Both
    are written through a temporary file and a rename. The app picks the folders with the
    `directories` crate (`~/Library/Application Support/mlog` on macOS); `MLOG_CONFIG_DIR`
    overrides both. A remembered position or set of marks is dropped if the file is now shorter
    than it was, since it probably holds other content.
  - The encoding can be changed on an open file without a new index: line ends are found the
    same way in UTF-8 and Latin-1, so only decoding changes.
- **`checks`:**
  - built in: references to missing objects, duplicate paths, XML errors;
  - declared in packs: allowed parent classes, values and ranges, required attributes,
    two-way reference consistency.
- **`query`:** the bounded tool API shared by the CLI, MCP and the in-app assistant (section 9).
- **`transform`:** streaming replace and redact into a new file (section 10).
- **`packs`, `plugins`:** section 8.

### 5.6 Threading

Each job (index, search, profile, transform) runs on worker threads and has a cancellation
token. It sends progress and results over channels (`std::sync::mpsc`). Workers wake the UI
through a `Notifier` callback (`Box<dyn Fn() + Send + Sync>`), which the GUI wires to
`ctx.request_repaint()`, so the engine never depends on egui.

## 6. GUI (`mlog`)

- **Custom `LogView` scroller.** egui positions are `f32`. At 16 px per row, 10M rows is
  1.6e8 px, where `f32` spacing is already 16 px, a whole row. So `LogView` keeps its position
  in rows as an `f64` (`mlog_core::view::Viewport`), renders only the visible rows, paints its
  own scrollbars, and maps the mouse wheel, keys and scrollbar to row deltas. Rows come from a
  `RowSource`: every line for the main view, matching lines for the filtered view. The table
  view will reuse it.
- **Long lines.** Lay out at most 64 KiB of any visible line, with a "truncated" marker that
  gives the full size. The detail pane shows the full content. A line longer than 2,000
  characters is laid out only around the visible columns (plus a margin), so a screen of very
  long lines costs no more than a screen of short ones. This assumes one column per character,
  which holds for the monospace font except for wide characters such as CJK.
- **Selection.** Text positions are (row, character index); hit-testing uses the laid-out
  galleys. Copy takes the selection, or the current line when nothing is selected, and refuses
  more than 64 MiB or a line cut for display, saying why.
- **Layout.** Tabs. Each tab has a main view, a search bar and a filtered view. There's an
  overview bar (matches and marks), a detail pane, a findings panel, and dialogs.
- **Keyboard-first.** Use `Modifiers::command`, which is Cmd on macOS and Ctrl elsewhere. A
  view with focus locks the arrow keys, so they move the current line instead of moving focus.
- **Layout cache.** epaint caches galleys between frames; a view lays out only its visible
  rows.
- **View logic in the engine.** `mlog_core::view` holds the scroll position, vi-style counts
  and selections, so they are unit-tested without a GUI.
- **Decorations.** Each frame a view gets a `Decor`: whole-line highlighter colours, marks for
  the gutter, and the search and Quick Find matches to colour within lines. A highlighter with a
  background and no text colour gets near-black or near-white text, whichever reads better.
  The gutter's left edge holds the mark bullets: click there, or press `m`, to mark a line.
- **Appearance.** Theme (system, light or dark), density (row spacing and widget padding) and
  the monospace font are applied to the egui context when they change. A font file is checked
  with `skrifa` before egui sees it, because egui panics on a font it can't parse.
- **Saving.** Settings are saved a second after they stop changing. State is saved every 5
  seconds if it changed, when the window is asked to close, and when the app is dropped.

## 7. Tables: CSV and TSV (M9)

- **Detection.** File extension plus content sniffing (delimiter, quote character, header row).
  Any file can be switched into table mode.
- **Indexing.** A `csv-core` record index, built sequentially. After indexing, filters run in
  parallel over checkpoint ranges.
- **Table view:**
  - a pinned header row;
  - column widths sampled from the first ~1,000 rows, resizable, hideable and reorderable;
  - truncated cells, with a row detail pane showing `column: value`.
- **Filters.** A regex over the whole row, or column predicates (`=`, `!=`, contains, regex,
  numeric `<` and `>`), combined with AND or OR.
- **Sorting.** The filtered set is sorted in memory up to a limit (10M rows to start), with a
  warning above it.
- **XML object tables.** Every object of one class as a row, with its attributes as columns.
- **DuckDB.** Not part of mlog. It may become a plugin later, if that turns out to be feasible.

## 8. Packs and plugins

### 8.1 Layers

| Layer | Lives in | Used for |
|---|---|---|
| Built-in engines | mlog | Whole-file work: record and object indexes, search, path lookup, tables. |
| Packs (declarative TOML) | Pack repos | Detection, object rules, references, checks, highlighters, timestamp and severity patterns, column presets, skill link. |
| Code plugins | Pack repos | Logic rules can't express: analyzers, search providers, actions, derived columns, decoders. |

### 8.2 Pack format (`mlog-pack.toml`)

A sketch of the 3GPP bulk CM pack, which lives in `nkendra/mlog-3gpp`:

```toml
id = "3gpp-bulkcm"
schema_version = 1
min_mlog_version = "0.2.0"
skill = "3gpp-bulkcm"                     # Claude Code skill for files this pack matches

[detect]
extensions = ["xml", "xml.gz"]
content = '<bulkCmConfigDataFile'        # regex over the first 64 KiB

[xml.objects]
match = { has_attribute = "id" }          # elements with an id attribute are objects
class = { from = "element_name" }
id    = { from = "attribute", name = "id" }

[[xml.objects.class_overrides]]           # VsDataContainer takes its class from vsDataType
element = "VsDataContainer"
class   = { from = "child_text", path = "attributes/vsDataType" }

[xml.path]                                # DN: Class=id pairs joined by commas
format    = "{class}={id}"
separator = ","

[[xml.references]]                        # attribute values that are DNs of other objects
attributes = ["*Ref"]
```

A vendor pack sets `extends = "3gpp-bulkcm"` and adds reference attributes, checks,
highlighters and its own skill. The schema is versioned. `mlog packs check` validates a pack:
the TOML, regexes, referenced files, and detection against sample files.

### 8.3 Discovery and setup

- **Config.** `config.toml` in the platform config directory lists pack paths:
  `[packs] paths = ["~/work/<team>-mlog-packs"]`. `MLOG_PACK_PATH` adds more paths. A personal
  `<config dir>/packs/` is searched last.
- **Scanning.** mlog finds every `mlog-pack.toml` under those paths. If two packs share an id,
  the first path wins and mlog shows a warning. A Packs settings page shows each pack, where it
  came from, and any errors.
- **`mlog packs add <path or git URL>`.** Writes the config entry. Given a URL, it first clones
  the repo into mlog's packs directory using your existing git credentials. `mlog packs update`
  pulls the latest version. The command also prints the Claude Code setup command.
- **Claude Code.** Each pack repo is also a Claude Code plugin and its own marketplace. Run
  `claude plugin marketplace add <clone path>`, then install the plugin. A marketplace added from
  a local folder loads in place, so one `git pull` updates mlog and Claude Code together.
  Teammates who only use Claude Code can add the git URL directly.

### 8.4 Pack repo layout

```
<team>-mlog-packs/
  .claude-plugin/
    marketplace.json     marketplace with one plugin whose source is "./"
    plugin.json          plugin manifest (name, version)
  skills/                one folder per format; each folder is one pack
    <format>/
      SKILL.md           for Claude: what the objects mean, how they relate, what "bad" looks like
      reference/*.md     longer material, loaded on demand
      mlog-pack.toml     for mlog: detection, object rules, references, checks, tools
  packs/                 mlog-only packs with no Claude content
  tools/                 plugins and scripts referenced from packs and skills
  .mcp.json              optional: extra MCP servers for Claude Code
  team.toml              team defaults for mlog, e.g. Claude features on, redaction rules
  setup.sh               one-step teammate setup: registers the packs with mlog and Claude Code
  samples/               sanitised sample files for pack tests
  CLAUDE.md              conventions for Claude sessions working in the repo
  README.md              setup steps
```

Claude ignores `mlog-pack.toml` unless `SKILL.md` points to it.

### 8.5 Code plugins

- **Protocol.** A plugin is a program, usually Python, declared in a pack. mlog starts it when
  needed and keeps it running. The two sides speak JSON-RPC 2.0 over stdin and stdout, in both
  directions, the way an editor talks to a language server.
- **What a plugin can provide:**
  - search providers, which appear as a search-bar mode and fill the filtered view;
  - analyzers, which produce findings;
  - actions on lines or objects;
  - derived table columns;
  - decoders, which open a binary format as text.
- **Host API.** mlog offers the plugin `mo.find`, `mo.get`, `mo.children`, `mo.table`,
  `lines.read`, `search.run` and `findings.add`.
- **Speed.**
  - Plugins never read the big file; Rust does every whole-file pass, in parallel.
  - Calls are queries rather than loops. For example, `mo.table(class=..., attrs=[...],
    where=...)` returns columns for every match in one call.
  - Results come in pages of thousands of rows: JSON first, and a binary encoding (MessagePack
    or Arrow) only if measurements show JSON is the bottleneck.
  - Targets: 100,000 rows in under a second, and a check over every object in a 20 GB file in
    seconds once the index exists.
- **Simple commands.** `[[tools]]` (run a command, show its output) and `[[decoders]]` (open a
  binary format as text). Both run with an argument list, never through a shell.
- **Trust.** Commands run only from pack paths you added. mlog shows each command on first run
  and again when the pack's version changes. Plugins run as separate processes, so a crash
  doesn't take mlog down.
- **Claude access.** mlog's MCP server re-exports plugin capabilities as tools.
- **Authoring.** The `mlog-plugin-authoring` skill, the protocol spec and `mlog plugins test`
  (which runs a plugin against `samples/`) let Claude Code write plugins in a pack repo.
- **Alternatives considered:**
  - plugins as MCP servers: a server can't call back into mlog's index, and UI hooks would need
    conventions on top. A possible later bridge;
  - WebAssembly: sandboxed, but awkward to write in Python;
  - embedded Lua or Rhai: another language for the team, and a hung script can freeze mlog.

## 9. Claude integration

### 9.1 Principle

Claude never receives the whole file. A 20 GB file is roughly 5 to 6 billion tokens, while
Claude's context window is 1 million tokens, about 3 to 4 MB of XML. One 9 KB XML object is
roughly 2,500 tokens. So mlog computes summaries (error templates, profiles, check results,
tables), and Claude reads those plus tens of specific records through tools.

### 9.2 Tools (`mlog-core::query`)

All results are capped (roughly 20 KB), with long lines truncated and offset and limit for
paging. Everything except annotations is read-only.

| Tool | Purpose |
|---|---|
| `list_files`, `file_info` | Open documents: size, records, encoding, detected format, matching pack and skill, time range. |
| `search`, `count` | Matches with a total count; counts bucketed by time or position. |
| `read_lines`, `context` | A bounded range, or ±N lines around a line. |
| `error_summary`, `template_examples` | Top error templates with counts and samples. |
| `structure_profile`, `get_record` | Anomaly candidates; one record pretty-printed. |
| `mo_find`, `mo_get`, `mo_children`, `mo_references` | Object search and navigation by path, class or attribute. |
| `check_results` | Results of built-in and pack-defined checks. |
| Plugin tools | Re-exported plugin capabilities. |
| `add_finding`, `add_mark` | Annotation only. Writes to mlog's findings store, which the GUI shows. |

### 9.3 Path A: MCP for Claude Code (M7)

- **Server.** `mlog mcp` is a subcommand of the same binary, built on `rmcp`, the official Rust
  MCP SDK.
- **Live GUI.** The running GUI can serve the same tools on localhost, so findings and marks
  appear immediately.
- **Skills.** The public `mlog` Claude Code plugin provides generic skills (`mlog-triage`,
  `mlog-structured-review`, `mlog-pack-authoring`, `mlog-plugin-authoring`). Pack repos provide
  domain and vendor skills, and `file_info` tells Claude which one applies.
- **Setup in three steps or fewer:**
  1. install mlog;
  2. run `mlog setup claude`, which registers the MCP server after asking;
  3. team members only: run the internal repo's setup script.

### 9.4 Path B: in-app assistant (decision at M11)

If it's built, the in-app assistant works like this:

- **Loop.** The agent loop runs locally on the Messages API. There's no official Rust SDK, so
  it uses raw HTTP with `reqwest` and `serde`.
- **Why not Managed Agents.** Managed Agents is in beta and would host the loop, but every tool
  runs against the local file anyway. It also keeps session history on Anthropic's side until
  deleted, and adds runtime billing.
- **Model.** The default is `claude-opus-5-5`, user-selectable. Adaptive thinking with an
  explicit `effort`.
- **Output.** Structured outputs for findings, and `strict` tool schemas. Forced `tool_choice`
  isn't available on Opus 5.5.
- **Cost.** Prompt caching for the system prompt, tools and skill text. Estimated $0.25 to $1
  per triage run, to be measured, with running totals and a per-run cap in the UI.
- **Auth.** `ant auth login` first, or `ANTHROPIC_API_KEY`, kept in the OS keychain.

### 9.5 Privacy and safety

- **Off by default.** Public builds ship with Claude features off. A team turns them on in
  `team.toml`.
- **Explicit action.** Nothing leaves the machine except through an explicit Claude action, and
  the first use explains what is sent.
- **Redaction.** Masks in the query layer (IPs, emails, MACs, hostnames, tokens, custom regexes)
  use consistent pseudonyms, and they apply to every client.
- **Audit log.** A record of every tool call and the bytes it returned.
- **Prompt injection.** Log content is untrusted data. The tools are read-only except for
  annotations: no shell, no file writes, no network.

## 10. Find and replace (M12)

- **Preview first.** The total count and the first N replacements, shown side by side.
- **Output.** A new file by default. In-place replacement is not allowed on followed files, needs
  confirmation, and goes through a temporary file and an atomic rename.
- **Execution.** A streaming, cancellable job using the search engine.
- **Options.** `$1` capture groups, redaction presets, and column-scoped replacement in table
  mode.

## 11. Portability

macOS is the only target and the only CI platform for now. These rules keep Linux and Windows
possible without a rewrite:

- Use `std` and cross-platform crates. Put OS-specific code behind `cfg` in small `platform`
  modules: positional reads, file identity, open flags (on Windows, share modes that let writers
  rotate files).
- Use `Path`, `PathBuf` and `OsStr`. Never assume UTF-8 paths or `/` separators.
- Use the `directories` crate for config and cache locations, never hard-coded paths.
- Use `Modifiers::command` for shortcuts. Handle CRLF line endings.
- Run subprocesses with argument lists, never `sh -c`.
- Don't use macOS-only crates outside `cfg(target_os = "macos")`.
- To add a platform later: add its CI job, check its `platform` modules and file-change
  behaviour, and test fonts.

## 12. Testing

- **Property tests** (`proptest`): the record index against a naive split under random appends
  and truncations; CSV boundaries against the `csv` crate.
- **Differential tests:** search against a naive per-line regex, and counts against `rg -c`.
- **Object index:** paths, parents and resolved references compared with a simple DOM-based
  parser on generated files.
- **gzip:** reads from checkpoints compared byte for byte with a full decompression.
- **Benchmarks** (`criterion` plus `mlog-gen` fixtures in `testdata/generated/`): indexing,
  search, random access, first-screen latency. Results go in `docs/benchmarks.md`.
- **GUI:** kept thin, so most logic is tested in the engine. `egui_kittest` drives the real app
  off-screen: it opens files, sends keys, clicks buttons and checks the state
  (`crates/mlog/src/ui_tests.rs`). The tests render only when `MLOG_SCREENSHOTS=<dir>` is set,
  which also saves a PNG of each checked state; without it they need no GPU. An ignored test,
  `first_screen_latency`, measures a big file given by `MLOG_BIG_FILE`.
- **Claude features:** query-layer unit tests, plus a small eval set of sample files with known
  issues for comparing skill and prompt changes.
- **Real data** stays out of this repo, in `testdata/private/` or the internal repo.

## 13. Decision record

| # | Decision | Why |
|---|---|---|
| D1 | Positional reads and a block cache, not mmap. | Truncating a mapped file raises SIGBUS on Unix. On Windows, a mapped file can't be truncated, which would break the writer's log rotation. |
| D2 | Sparse record index (every 64th record). | A full `u64` per line costs 800 MB for 100M lines; sparse costs 12.5 MB. |
| D3 | Custom `LogView` scroller. | egui's `f32` positions lose row precision beyond a few million rows. |
| D4 | Buffer-oriented search, spiking `grep-searcher` first. | Per-line regex calls are slow when matches are rare. |
| D5 | Polling for file changes. | OS change events are unreliable (glogg #292, #296). |
| D6 | Cap per-line layout at 64 KiB. | Single lines can be hundreds of MB. |
| D7 | Records, not lines, with pluggable scanners. | CSV fields contain newlines; XML elements span lines. |
| D8 | Replace writes a new file by default. | Never risk corrupting a log in place. |
| D9 | A bounded query layer in the engine. | Claude can't read a 20 GB file, and the CLI and tests reuse it. |
| D10 | `tokio` only in `mlog-ai`. | Keeps the engine simple and synchronous. |
| D11 | UTF-8 and ASCII-compatible encodings first. | UTF-16 needs a different newline scan. |
| D12 | Timestamp support in the engine. | Triage needs time context and histograms. |
| D13 | gzip through a decompressed copy next to the `.gz`, written only after asking; a random-access index is optional. | Files are 10 to 20 GB uncompressed, so a copy is practical. A visible file the user owns can't be orphaned, unlike a hidden cache (user decision, 2026-12-14). |
| D14 | Packs and out-of-process plugins in separate repos. | Proprietary and domain-specific content stays out of mlog. |
| D15 | A generic XML object index in mlog, with the 3GPP rules in `mlog-3gpp`. | It needs Rust speed. Most users don't need 3GPP. |
| D16 | MCP first; in-app assistant decided at M11. | Least to build, and it uses the existing Claude Code setup. |
| D17 | Our own CSV engine; DuckDB possibly a later plugin. | Lighter, and shares the scroller and index. |
| D18 | macOS first; Linux and Windows kept possible. | The user's platform; portability rules avoid a rewrite. |
| D19 | Our own chunked search engine on `regex::bytes`, not `grep-searcher`. | It matched `rg` counts, ran faster than `rg` on cached files (parallel parts) and at disk speed otherwise, and fits checkpoint-aligned parts, inverted ranges and early stops directly. |
| D20 | Search results as compact `LineSet`s (array or bitmap per 65,536 lines). | A search can match most of a billion lines; a `Vec<u64>` would need gigabytes. |

## 14. Dependencies

Candidates. Check the current version and API with the compiler and docs when adding each one.

| Need | Crate |
|---|---|
| GUI | `eframe`, `egui` |
| Byte search, regex | `memchr`, `regex`, `grep-searcher`, `grep-regex` |
| Parallelism, channels | `rayon`, `std::sync::mpsc` (crossbeam-channel only if select is needed) |
| XML, JSON, CSV | `quick-xml`, `serde_json`, `csv-core` (tests: `csv`) |
| gzip | `flate2` (v2 needs zlib's raw inflate API) |
| Encodings | `encoding_rs`, `chardetng` |
| Config | `serde`, `toml`, `directories` |
| CLI | `clap` |
| MCP, HTTP | `rmcp`, `tokio`, `reqwest` (in `mlog-ai` only) |
| Testing | `criterion`, `proptest` |
