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
  - flat XML element, one record per repeated element. Done through the object index (D26):
    the record element is an object named by its position, so object tables, statistics and
    Claude's table tools read flat files too.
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

`objects` (rules from `pack`, section 8; pack format in `packs.md`).

- **Indexing.** One pass with a small tag scanner written for the job (D22). It reads start and
  end tags and the attributes of start tags, and skips comments, CDATA, processing instructions
  and DOCTYPE. It keeps the text of an element only when a class override needs it. It checks
  that each end tag matches the open element, recording the first 100 problems and a count in
  `.meta`; after a mismatch it closes the elements left open inside, or ignores an end tag that
  matches nothing. It runs after line indexing, on its own thread, reading 4 MiB at a time;
  both passes are disk-bound on a file larger than memory, so running them one after the other
  is no slower than together. Memory stays small (16 MB peak for tens of millions of objects): records are
  buffered 64K at a time, and the end offset of an object already written is patched in place.
- **On disk (D21).** An index is three files in the cache folder ("Index files" in `packs.md`),
  named from a hash of the file's path and a hash of its length, modification time, the rules
  and the format version:
  - `.rec`: 24 bytes per object, in document order. Start and end offsets (40 bits each, so
    files up to 1 TiB), the id's place in `.ids` (40 bits) and its length (16 bits), the
    parent's number (32 bits), the class (16 bits) and the depth (8 bits).
  - `.ids`: every id, one after another.
  - `.meta`: TOML with counts, class names and what the index was built from. Written last, so
    an index with a `.meta` is complete. An index for the same path with other contents or
    rules is deleted when a new one is built.
  - Tens of millions of objects take GiBs of records and ids. They're read through a block cache
    (32 MiB), like the file itself, never loaded whole.
- **Lookup.**
  - *At an offset* (the breadcrumb): binary search for the last object starting at or before
    the offset, then up its parents to the first one that contains it.
  - *Path patterns:* `*` and `?` within a component, `**` across components; matching the end of
    a path unless anchored. A single sequential pass over the records runs an NFA over the
    components (a bitmask of states per depth). When no state is left alive below an object, its
    whole subtree is skipped by a binary search for its end, so an anchored pattern looks at a
    few thousand objects out of tens of millions. When the format is `{class}<literal>{id}`, the class part
    is decided per class number before the pass, and ids are read only for objects whose class
    can match.
  - *Exact paths* (references) use the same search, anchored, stopping at the first hit. No
    hash table is kept; a lookup takes about 60 ms on tens of millions of objects.
  - Classes match with or without a prefix that a class override strips (references often keep
    it).
- **Breadcrumb, references, Find Objects** are in the GUI (section 6).
- **Not yet:** class and attribute queries beyond path patterns, an object tree with counts per
  class, a detail pane, and removing indexes for files that are gone.
- **Columns.** Attribute extraction for tables and plugins runs in parallel, and the extracted
  columns are cached (M9).

### 5.5 Other engine modules

- **`formats`:**
  - pretty trees for JSON (`serde_json`) and XML (`quick-xml`), including payloads embedded in
    log lines;
  - JSON Lines structure profiles (`jsonl`, done): key-path presence, types, ranges with the
    lines of the extremes, common values, and rare, missing and mixed-type keys, from one
    parallel pass that walks each line's JSON without building a tree;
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
- **`checks` (M8):**
  - built in: XML errors (recorded by the index build), duplicate paths, references to objects
    not in the file;
  - declared in packs (`[[checks]]`, in `packs.md`): allowed parent classes, required
    attributes, allowed values, ranges, patterns, and references that must be returned;
  - how: a sorted path-hash table next to the index (D25) finds duplicates and resolves
    references. One sequential pass over the records checks parents and collects objects with
    attribute rules; their own XML is read in batches and checked on all cores, nearby objects
    with one read. A parallel scan of the file (4 MiB parts) finds reference elements. Only the
    first examples of each check are kept, so memory stays under 100 MB on tens of millions of objects;
  - results go to `mlog check`, the Checks window and the `run_checks` MCP tool.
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
- **Objects.** When a file opens, its tab picks a pack from its name and first 64 KiB. If the
  pack has XML rules, the object index is opened from the cache or built once the lines are
  indexed, with a progress bar. An XML file without a pack gets an "Index objects" button
  (generic rules).
  - *The bar above the main view* shows the path of the object at the cursor (or the top line).
    Each component is a link to its object. A path too long for the bar loses components on the
    left, behind a "…" that shows the whole path on hover.
  - *References:* on a line whose element holds a reference, the target is looked up in the
    background when the cursor arrives. The bar then shows "Go to reference" or "Reference
    target missing".
  - *Find References* runs a text search for the current object's path, so the results fill
    the filtered view.
  - *Find Objects* (Cmd+Shift+F) is a window: a path pattern, From top and ignore-case toggles,
    and a virtualized list of up to 1M matching paths (with the total count), filled while the
    search runs. Clicking a path goes to the object. Long paths keep their end.
  - *Pack highlighters* apply after the user's own.
  - *Checks* (View > Run Checks) run in the background with progress and Stop; the window
    lists each failed check with its count and examples (line, path, problem), and the checks
    that passed. Clicking an example goes to it.
- **Plugins** (View > Analyzers and View > Tools, for the file's pack). The first run of a
  plugin or tool asks for trust, showing the command and its folder. A run window shows
  progress, Stop, and the summary; findings go to the findings panel, marked with the plugin's
  id. A tool's output appears in the same window.

## 7. Tables: CSV and TSV (M9)

- **Detection** (`mlog_core::table::sniff`). A `.csv` or `.tsv` name whose first records split
  into more than one field opens as a table. The delimiter (comma, tab, semicolon or pipe) is
  the one that gives the most records the same number of fields. A first row of distinct
  names that aren't numbers, and that differs from the rows below, is a header. The toolbar
  overrides all three (delimiter, header row, quotes), and View > Table View switches any file.
- **Records** (`table::scan`, `Records`). A record is a line unless a quoted field holds a
  newline, so the line index does most of the work. A parallel scan (16 MiB parts, each
  rescanned if it turns out to begin inside a quoted field) lists the lines that continue a
  record. Record N's first line is then N plus the continuation lines before it: a short
  binary search. A quote opens a field only at the field's start. A field longer than 10,000
  lines is taken to start at a stray quote, which becomes text. The scan runs at about
  11 GB/s from the page cache (0.18 s for 2 GiB), and costs 8 bytes per continuation line.
- **Table view** (`table_view`, over a `TableSource`):
  - only the rows on screen are read and painted, on the text view's `Viewport`, so tables of
    any length scroll alike;
  - a pinned header row; column widths from the 90th percentile of the first 1,000 and last
    200 rows, widened to fit short values whole;
    drag a header edge to resize; the header's context menu hides, moves and fits a column,
    and the toolbar's Columns menu shows and hides them;
  - cells cut with "…" (newlines inside shown as ¶), numbers right-aligned, a row-number
    gutter with marks;
  - a row detail pane (Row Details, Enter or double-click) with every field, wrapped;
  - the text view's cursor line is the shared position: the table follows it when searches,
    marks, findings or Go to Line move it, and sets it when the user moves, so marks, the
    filtered view and Text View agree with the table.
- **Filters** (`mlog_core::table_query`). A small language, shared by the Filter box,
  `mlog table --where` and (later) Claude: column predicates (`=`, `!=`, `<`, `<=`, `>`, `>=`,
  `contains`, `~`, `!~`), text to find in the row, `and`, `or`, `not` and parentheses
  (`docs/tables.md`). A filter is a parallel pass over the file in 16 MiB parts cut at record
  starts. Fields are located without copying, and only the compared ones are unquoted. The
  matches are a `LineSet` of record numbers. A filter over 2 GiB (21.5M rows) takes about
  0.7 s.
- **Sorting.** Up to 10M rows. A first pass reads the column as numbers; at the first value
  that isn't one, a second reads text keys (64 bytes, ASCII-lowercased) into one arena. The
  result is a permutation of `u32` positions in the shown rows, sorted on several threads
  (chunks, then pairwise merges). Empty values sort last, and ties keep file order. About
  12 bytes a row plus the keys; 4.3M rows sort in 0.6 s. A `RowOrder` (the rows, plus the
  permutation) maps view rows to records and back, so the cursor follows its row through
  filters and sorts.
- **XML object tables** (`mlog_core::object_table`, View > Object Table). Every object of one
  class as a row: its path, then its attributes (start-tag attributes and leaf values, named
  as `AttributeNames` names them, so a pack's `attribute_containers` apply). A repeated
  attribute shows its values joined with "; ".
  - Rows are positions in the class's object list (`u32` object numbers in document order),
    built by one pass over the index's records: about 0.5 s for tens of millions of objects.
  - Columns come from up to 400 objects spread over the class (each at a different offset in
    its stretch, so a repeating pattern can't hide an attribute). An attribute seen later, in
    rows on screen, becomes a new column at once.
  - Rows on screen are read on demand: the record, the object's own XML (start tag to first
    child, at most 256 KiB), its path from the parent's path, and its line. The last 4,096 are
    cached. A frame takes a few milliseconds anywhere in a tens-of-GB export.
  - Filters and sorts are the same `table_query` language and ordering, run by an
    `ObjectTable` engine: a parallel pass over chunks of the class, reading objects that are
    close together in one read (up to 1 MiB) and parsing only what a filter asks for. Sorting
    collects numbers and text keys in one pass, since reading the objects again costs more
    than the memory.
  - The text view's cursor stays the shared position: the table follows it to the object of
    the class that holds the cursor line, and moving in the table moves it to the object's
    start tag.
  - `mlog table FILE --class CLASS` prints the table, with `--where` and `--sort`.
  - The CSV and object tables share the filter bar, the job handling (`table_ui::TableQuery`
    over a `table_query::Engine`), the Columns menu and the detail pane.
- **DuckDB.** Not part of mlog. It may become a plugin later, if that turns out to be feasible.

## 8. Packs and plugins

### 8.1 Layers

| Layer | Lives in | Used for |
|---|---|---|
| Built-in engines | mlog | Whole-file work: record and object indexes, search, path lookup, tables. |
| Packs (declarative TOML) | Pack repos | Detection, object rules, references, checks, highlighters, timestamp and severity patterns, column presets, skill link. |
| Code plugins | Pack repos | Logic rules can't express: analyzers, search providers, actions, derived columns, decoders. |

### 8.2 Pack format (`mlog-pack.toml`)

The full format is in `packs.md`. The generic 3GPP Bulk CM pack in `nkendra/mlog-3gpp` looks
like this:

```toml
id = "3gpp-bulkcm"
schema_version = 1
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
class   = { from = "child_text", path = "attributes/vsDataType", strip_prefix = "vsData" }

[xml.path]                                # DN: Class=id pairs joined by commas
format    = "{class}={id}"
separator = ","

[[xml.references]]                        # elements whose text is the DN of another object
elements = ["*Ref", "*RefList", "reservedBy"]
```

A vendor pack sets `extends = "3gpp-bulkcm"` and adds references, checks (M8), highlighters
and its own skill. The schema is versioned. `mlog packs check` validates a pack (the TOML, its
regexes and rules) and reports which sample files it detects.

### 8.3 Discovery and setup

- **Paths.** `settings.toml` lists pack folders: `[packs] paths = ["~/work/<team>-mlog-packs"]`.
  `MLOG_PACK_PATH` adds more, and `packs` in the config folder is searched last.
- **Scanning.** mlog finds every `mlog-pack.toml` up to four levels under those folders, at
  start and when asked (Settings > Look again). If two packs share an id, the first one found
  wins and the other is reported. Settings lists the folders, the packs and any problems;
  `mlog packs list` prints the same.
- **Choosing.** Of the packs that detect a file, the one with the longest `extends` chain wins.
- **Later: `mlog packs add <path or git URL>`.** Writes the settings entry. Given a URL, it
  first clones the repo into mlog's packs folder using your existing git credentials.
  `mlog packs update` pulls the latest version, and `mlog packs init` starts a new pack. The
  command also prints the Claude Code setup command.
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

- **Protocol** (`plugins.md`). A plugin is a program, usually Python, declared in a pack. mlog
  starts it for each run. The two sides speak JSON-RPC 2.0 over stdin and stdout, one message per
  line, in both directions, the way an editor talks to a language server. `mlog_core::plugin`
  runs it and answers its calls from a query workspace (`query`) that shares the app's open
  files and indexes, without redaction.
- **What a plugin can provide:**
  - analyzers, which produce findings (done in M8);
  - search providers, which appear as a search-bar mode and fill the filtered view;
  - actions on lines or objects;
  - derived table columns;
  - decoders, which open a binary format as text.
- **Host API.** mlog offers the plugin `mo.find`, `mo.get`, `mo.children`, `mo.table`,
  `lines.read`, `search.run` and `findings.add`, among others (`plugins.md`). A Python helper,
  `mlog_plugin`, is built into mlog and put on the plugin's `PYTHONPATH`.
- **Speed.**
  - Plugins never read the big file; Rust does every whole-file pass, in parallel.
  - Calls are queries rather than loops. For example, `mo.table(class=..., attributes=[...])`
    returns columns for every object of a class, a page at a time. Extraction looks only for the
    attributes asked for and stops when it has them.
  - Results come in pages of thousands of rows: JSON first, and a binary encoding (MessagePack
    or Arrow) only if measurements show JSON is the bottleneck.
  - Targets: 100,000 rows in under a second, and a check over every object in a 20 GB file in
    seconds once the index exists.
- **Simple commands.** `[[tools]]` (run a command on the current file with `{file}`, `{line}`
  and `{object}` filled in, and show its output) and `[[decoders]]` (match files by name
  ending or leading bytes, and stream the command's output to `FILE.txt` through a `.partial`
  file, viewable as it grows, like a `.gz`). Both run with an argument list, never through a
  shell.
- **Trust.** Commands run only from pack paths you added, and only once trusted. mlog shows each
  command on first run, and again when the command or a file of the pack it names changes (a
  fingerprint of both is kept in `trusted-plugins.toml`). Plugins run as separate processes, so
  a crash doesn't take mlog down.
- **Claude access.** `file_info` lists a file's analyzers and `run_analyzer` runs a trusted one;
  what Claude sees of the result is redacted.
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

All results are capped (about 20 KB), with long lines cut and `offset` and `limit` for paging.
Lines count from 1. Everything except findings and marks is read-only. Answers are compact JSON.

| Tool | Purpose |
|---|---|
| `list_files`, `file_info` | Files open in mlog or recent; size, lines, encoding, longest line, the pack and its skill, whether it's XML. |
| `search`, `count` | Matches with a total count and pages; counts in equal parts of the file. The last 4 complete searches per file are kept. |
| `read_lines`, `context` | A bounded range, or lines around a line. |
| `error_summary` | Lines matching a pattern (default: error words), grouped by template (numbers, ids, addresses and quoted text replaced), with counts, first and last line and an example. Reads up to 100,000 matching lines spread over the file. |
| `object_classes`, `find_objects`, `get_object`, `object_children`, `object_references` | XML objects: counts per class, path patterns, one object's XML, children, lines that refer to it. |
| `profile_class` | For a sample of a class's objects (up to 2,000): per attribute, presence, distinct values, commonest values, numeric range. Varying attributes first; constant ones as name and value. |
| `query_table` | A CSV or TSV file, or one class of an XML file's objects, as a table (the M9 engines): the table filter language, a sort, chosen columns, pages. Every row is checked, not a sample. The file's table and its last filter and sort are kept, so later pages are instant. |
| `table_stats` | The same tables: per column, over the rows that pass a filter, empty values, numbers, different values, minimum, maximum and mean, and the commonest values with counts. Every row, one pass for all the columns asked for. Exact up to 500,000 different values per column; past that, an estimate and counts that may be low, marked `exact: false`. |
| `add_finding`, `add_mark`, `list_findings` | Annotation only: the findings store, which the GUI shows. |
| `run_checks` | XML: the built-in and pack checks, counts per check with examples; the results are kept for later calls. |
| `run_analyzer` | Runs one of the pack's analyzers (`file_info` lists them) if the user has trusted its plugin; returns the redacted summary and the number of findings, which `list_findings` returns. |
| `structure_profile` | JSON Lines, or JSON at the end of log lines: every key path with presence (against the lines that have its parent), types with the first line of each, number ranges with the lines of the minimum and maximum, common values, and flags (rare, sometimes missing, mixed types). Every line, once; cached until the file grows. |

### 9.3 Path A: MCP for Claude Code (M7)

- **Server.** `mlog mcp` is a subcommand of the same binary. It runs `mlog-ai`'s server, built
  on `rmcp` 3, over stdio. Each tool runs the synchronous query layer on a blocking thread.
  Files are opened on first use and kept open for the session; the object index is shared with
  the GUI through the cache folder.
- **Findings reach the GUI** through the findings store: one JSON Lines file per file, in the
  data folder, appended to by `mlog mcp`. The GUI checks it once a second, shows findings in a
  panel that opens when new ones arrive, and adds marks to the file's marks. A live endpoint in
  the GUI isn't needed for this, so it is deferred.
- **Skills.** The public plugin in `claude-plugin/` (marketplace in `.claude-plugin/`) has
  `mlog-triage`, `mlog-structured-review`, `mlog-pack-authoring` and (from M8)
  `mlog-plugin-authoring`. Pack repos provide domain and vendor skills, and `file_info` names
  the one that applies.
- **Setup in three steps or fewer:**
  1. install mlog;
  2. run `mlog setup claude`, which explains what Claude can see, then
     `mlog setup claude --apply`, which turns Claude on in mlog's settings and runs
     `claude mcp add --scope user mlog -- <mlog> mcp`;
  3. optionally install the plugin for the skills, and team members run the internal repo's
     setup script.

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

- **Off by default.** `[claude] enabled` is off, and `mlog mcp` refuses to answer until it is
  on (`mlog setup claude --apply`, or Settings > Claude). `team.toml` defaults come later.
- **Explicit action.** Nothing leaves the machine except through an explicit Claude action, and
  the first use explains what is sent.
- **Redaction.** Masks in the query layer (IPv4 and IPv6 addresses, emails, MACs, tokens of 32
  or more mixed letters and digits, and custom regexes; all on by default except custom) use
  consistent pseudonyms such as `<ip-3>`, and they apply to every client. A pseudonym in a
  request is turned back into its value, so Claude can search for it. Hostnames aren't masked:
  too many false positives in logs.
- **Audit log.** `audit.jsonl` in the data folder: time, tool, arguments, whether it worked, the
  bytes returned and the time taken, for every call.
- **Prompt injection.** Log content is untrusted data. The tools are read-only except for
  annotations: no shell, no file writes, no network.

## 10. Find and replace (M12)

`mlog_core::transform`; the user guide is `docs/replace.md`.

- **Preview first.** A run without output counts every change and collects the first 200
  (line, before, after), in file order, as they are found. The window marks the part of each
  line that changed.
- **Output.** A new file by default. In-place replacement is not allowed on followed files, needs
  confirmation, and goes through `OUTPUT.partial` and an atomic rename that keeps the file's
  permissions. A failed or cancelled run removes the partial file.
- **Execution.** Parts of 8 MiB cut at line starts (or at record starts, from the table's
  record scan, for a column) are transformed on several threads. A writer takes them in
  order, holding at most a few per thread. In each part, one regex combining every pattern
  (with `^` and `$` at line ends) finds the next line that can change. Other lines are copied
  as they are, and only that line goes through the rules: per-line semantics at search speed.
- **Rules.** Each rule is `regex::bytes`, applied to the whole line in turn, like
  `sed 's/…/…/g'`. `$1` groups work in regex mode, and the replacement is literal in the
  others.
- **Redaction** uses the query layer's patterns (`redact::patterns`), in the same order and
  with the same token test. Workers leave values in place as markers. The writer numbers them
  as it writes, so pseudonyms follow file order and the output is reproducible. Their numbers
  are kept by a 128-bit hash of kind and value.
- **Columns.** The field is unquoted, changed, and quoted again if it was quoted or now needs
  quotes. Other fields and the header are copied byte for byte.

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
| D21 | The object index on disk in the cache folder, 24 bytes per object plus ids, read through a block cache; no path hash table in the index itself. | A real export has tens of millions of objects: GiBs of index, too much for memory. Pattern search with subtree skipping answers single exact lookups in about 60 ms; checks, which need millions, build a hash table (D25). The index is derived data, so the cache folder suits it, unlike the gzip copy (D13). |
| D22 | Our own XML tag scanner for the object index, not `quick-xml`. | It only needs tags, attributes and an occasional text, and reads 1.1 GiB/s with 16 MB of memory. Object boundaries need byte offsets, which a tag scanner gives directly. |
| D23 | Find Objects in its own window listing paths, not in the filtered view. | The filtered view lists lines; object results are best read as paths. Find References does fill the filtered view, as a text search. |
| D24 | Findings reach the GUI through an append-only store the GUI polls, not a live endpoint. | `mlog mcp` runs in Claude Code's process tree, separate from the GUI. A shared file works whether or not the GUI is running, and polling one `stat` a second costs nothing. |
| D25 | Checks resolve references with a sorted table of path hashes kept next to the object index (12 bytes per object, a 2^16-entry fan-out header), built on the first run. | A whole-file reference check looks up millions of paths; at 60 ms each (D21) that would take days. The table is built in one pass and a sort in 256 parts on disk, so memory stays small, and a lookup is one small read. |
| D26 | Flat XML records go in the object index, as objects named by their position, not in a separate record index. | The object index already scans tags in one fast pass, keeps a record's start and end, and feeds object tables, statistics, Find Objects and the MCP tools. A line-based record index would break on records that share a line. Without a pack, the record element is guessed from the file's first 256 KiB, only when no element there has an id. |

## 14. Dependencies

Candidates. Check the current version and API with the compiler and docs when adding each one.

| Need | Crate |
|---|---|
| GUI | `eframe`, `egui` |
| Byte search, regex | `memchr`, `regex`, `grep-searcher`, `grep-regex` |
| Parallelism, channels | `rayon`, `std::sync::mpsc` (crossbeam-channel only if select is needed) |
| XML, JSON, CSV | own tag scanner for objects (D22); `quick-xml` if a full parser is needed; `serde_json`, `csv-core` (tests: `csv`) |
| gzip | `flate2` (v2 needs zlib's raw inflate API) |
| Encodings | `encoding_rs`, `chardetng` |
| Config | `serde`, `toml`, `directories` |
| CLI | `clap` |
| MCP, HTTP | `rmcp`, `tokio`, `reqwest` (in `mlog-ai` only) |
| Testing | `criterion`, `proptest` |
