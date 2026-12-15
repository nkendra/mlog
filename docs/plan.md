# mlog plan

**Approved 2026-12-14.** The design is in `architecture.md` and the feature spec in
`features.md`. This file tracks milestones, risks and decisions.

## Milestones

Sizes are relative: S, M, L. ★ marks a review checkpoint with the user. Milestones run in order,
except that M5 continues alongside later ones as feedback arrives. Work in `nkendra/mlog-3gpp`
and the internal packs repo happens alongside the milestone that needs it.

| Milestone | Status | Size | Scope | Exit criteria |
|---|---|---|---|---|
| **M0 Foundations** | Done | S | Install Rust. Add eframe and egui; a window opens. CI on macOS. `mlog-gen` (logs, CSV, JSONL, nested XML; fictional; optional gzip). Criterion bench harness. `rg`, `grep` and `wc` baselines. | An empty window runs. `mlog-gen` produces a 5 GB log. Baselines are recorded in `benchmarks.md`. |
| **M1 Big-file engine** | Done | M | Source: positional reads, block cache, change polling. Sparse `RecordIndex` with the newline scanner, incremental growth, truncation and rotation detection. UTF-8 and Latin-1. gzip v1. CLI `mlog index` and `mlog lines`. Property tests. Benchmarks. | Warm indexing runs at 5 GiB/s or more. Engine memory (index plus caches) for a 10 GB, 100M-line file stays under 100 MB. A random line fetched warm takes under 1 ms. A 2 GB `.gz` is readable while it decompresses. |
| **M2 Main view** ★ | Done; review pending | M | `LogView` scroller. Line numbers. Horizontal scroll and long-line truncation. Keyboard navigation (arrows, PgUp/PgDn, Home/End, `j`/`k`/`g`/`G` with counts). Selection and copy. Open via dialog, CLI or drag-and-drop. Status bar with indexing progress. Follow mode. | A 10 GB file shows its first screen in under 200 ms and scrolls smoothly. Jump to line is instant. `tail -f` keeps up with a writer. **User review.** |
| **M3 Search and filtered view v1** ★ | Done; review pending | L | `grep-searcher` spike, then the engine. Modes and options. Background, parallel, progressive, cancellable search. Filtered view with click-to-jump. In-line highlighting. Overview bar. Quick Find. Auto-refresh. Inline regex errors. Search history. | A literal search over 10 GB runs at close to `rg` speed. The UI keeps its frame rate. A new search cancels the old one in about 50 ms. **The view review sets the M5 backlog.** |
| **M4 glogg parity, v0.1** | Done; tag after daily use | L | Highlighters. Marks. Tabs. Recent files with positions. Settings (font, theme, density). Session restore. Encoding picker. macOS release build. | Used daily instead of glogg. Tag `v0.1.0`. |
| **M5 View iteration** ★ | Ongoing | — | From the M3 feedback. Likely: filter stack, context lines, timestamps (go-to-time, histogram), multiple filtered views. | Agreed per iteration. |
| **M6 XML objects and 3GPP pack** ★ | Core done; review pending | L | Generic XML object index driven by pack rules, saved to the cache. Breadcrumb. Path search, plus class and attribute queries. Object tree. References. Detail pane. Pack discovery v1 (`[packs] paths`, `MLOG_PACK_PATH`, schema v1, `extends`, Packs settings page, `mlog packs list`, `check`, `add`, `update` and `init`, `docs/packs.md`). Create `nkendra/mlog-3gpp` with the bulk CM pack and fictional test files. | On a 20 GB bulk CM export, finding an object by DN pattern and jumping to it takes seconds. The breadcrumb shows the DN at the cursor. References are clickable. **User tests with real files.** |
| **M7 Claude via MCP** ★ | Done; review pending | M | Query layer, including object tools and check results. Error templates. JSONL and object-class profiles. Redaction. Findings store and audit log. `mlog mcp` and the GUI endpoint. Findings panel. Public Claude Code plugin and generic skills. `mlog setup claude`. Off by default; `team.toml`. | Set up in three steps or fewer. Triage and "review these cells for inconsistent settings" both produce findings in mlog. **User reviews usefulness.** |
| **M8 Plugins and checks** | Done, pending review | M | Pack rules v2 (parent classes, values and ranges, required attributes, reference consistency). Plugin protocol and host API. Python helper library. Plugin capabilities in the UI and through MCP. `[[tools]]` and `[[decoders]]`. Trust prompts. `mlog plugins test`. `mlog-plugin-authoring` skill. Example plugin. | Claude Code writes a working plugin from a short description, and teammates get it with `git pull`. A Python plugin meets the speed targets. |
| **M9 Records and tables** ★ | Done, pending review | L | CSV and flat XML record scanners. CSV/TSV table view with filters, sorting and a row detail pane. Object table view. | A multi-GB CSV filters by column. Every cell in a 20 GB export appears in one sortable table. **User tests with real data.** |
| **M10 gzip v2 (optional)** | Deferred | M | Only if v1's disk use or open time hurts. Checkpoint index, random access, parallel search. | A 20 GB `.gz` opens without a full copy. A random line appears in under 50 ms. |
| **M11 Decision: in-app assistant** | | M–L | If approved: Messages API client, agent loop, Ask panel, "Triage errors" button, cost display and caps, keychain auth. | Agreed at the gate. |
| **M12 Find and replace** | Done, pending review | M | Transform engine. Replace dialog with preview. Redaction presets. Column-scoped replace. | Replacing across 10 GB writes a correct new file, checked against `sed`. |

## Decision log

**2026-12-14, design review and the user's answers:**

- Rust with egui. MIT licence, with a clean-room rule against using glogg's source.
- The design review produced decisions D1 to D18 (`architecture.md` section 13).
- Vendor knowledge and proprietary tools stay out of this repo. They are shared through an
  internal git repo.
- Generic 3GPP support goes in a separate public repo, `nkendra/mlog-3gpp`. mlog keeps the
  generic engine.
- The first domain format is 3GPP bulk CM XML with nested managed objects. Files are 10 to 20 GB
  uncompressed, often gzipped, on local disks.
- Claude: MCP first, with easy setup, not necessarily early. The user may send excerpts to the
  API; public users generally may not, so Claude features are off by default.
- Plugins may be written in Python, provided they're fast.
- CSV uses our own lightweight engine; DuckDB is a possible future plugin.
- macOS first. Linux and Windows are not targets for now, and CI runs on macOS only. Code stays
  portable.

**2026-12-14, M0 done.** Baselines are in `benchmarks.md`. Two targets changed as a result, and
the user approved both:

- Indexing speed: "about `wc -l` speed" became "5 GiB/s or more, warm". macOS `wc -l` reaches
  only 1 GiB/s, while page-cache reads reach 10.8 GiB/s and `rg` about 9 GiB/s.
- Memory: the 100 MB limit applies to the engine (index plus caches). The empty eframe window
  alone uses about 110 MB of process memory.

**2026-12-14, gzip v1 storage.** A hidden cache in `~/Library/Caches/mlog` could leave large
orphaned files behind. Instead, mlog asks, then writes the decompressed copy next to the `.gz`
(or in a folder the user chooses), using a `.partial` name until it is complete
(`architecture.md` section 5.1, D13). The prompt itself arrives with the M2 open flow. M1
builds the engine part and `mlog gunzip`. The saved M6 object index raises the same question,
which will be decided at M6.

**2026-12-14, M1 done.** Results are in `benchmarks.md`. All four exit criteria are met. Notes:

- The `mlog` binary has `index`, `lines` and `gunzip` subcommands. `mlog gunzip` never
  overwrites a file and never prompts: it stops with an explanation, and `--force` overrides.
- The engine API for the GUI is `Document`: a background worker that indexes, polls every
  250 ms, and reloads after truncation, an in-place rewrite or rotation.
- Windows file identity and free disk space are stubs until Windows becomes a target.

**2026-12-14, gzip v2 deferred.** The user chose to keep gzip v1, a decompressed copy written to
disk. A 20 GB export decompresses in about 25 s and the top is readable at once. M10 is
revisited only if disk space becomes a problem.

**2026-12-14, M2 done.** Results are in `benchmarks.md`. All four exit criteria are met on a
real export of tens of GB and hundreds of millions of lines. Notes:

- The user asked to continue through the milestones in one session (commit each to `main`, no
  push), so the M2 and M3 reviews happen together at the end.
- The UI is tested off-screen with `egui_kittest`, which can also save screenshots. No screen
  recording permission is needed.
- Keys: arrows, `j`/`k` with counts, PgUp/PgDn (also Space and `b`), Home/End (also Cmd+Up and
  Cmd+Down), `h`/`l`, `0`/`$`, `Ng` or `NG` to go to line N, `g` alone opens Go to Line
  (Cmd+L), `G` for the last line, `f` for follow, Cmd+C to copy, Cmd+R to reload.
- With no current line, the first `j` selects the top line on screen rather than moving past
  it.
- A real file's index can exceed the 100 MB engine budget (over 100 MiB for hundreds of millions of lines). Delta
  encoding would halve it; deferred until it matters.

**2026-12-14, M3 done.** Results are in `benchmarks.md`. All three exit criteria are met.
Notes:

- The engine is our own chunked search on `regex::bytes`, not `grep-searcher` (D19): it beat
  single-threaded `rg` on cached files and matched it on disk-bound ones, with identical
  counts, so the spike wasn't needed.
- Results are `LineSet`s (D20), so a search matching most of a billion-line file stays small.
- Auto-refresh is always on: a search follows indexing and growth by searching only new data.
  There is no toggle, since nothing is re-run.
- Layout as in glogg: main view on top with the overview bar on its right, then the search bar,
  then the filtered view in a resizable panel. Cmd+F focuses the search field; Up and Down in
  it step through history (kept for the session; saved from M4).
- Quick Find: `/` opens a find bar under the main view (fixed text, or regex with `.*`), Enter
  and Shift+Enter find forward and backward, `n`/`N` repeat, and `*`/`#` find the selected text.
  With no Quick Find text, `n`/`N` step through the search's matches.
- `mlog search FILE PATTERN` (with `--count`, `-i`, `-v`, `-F`, `-W`) is the CLI form, used for
  the benchmarks.
- **For M6:** the real export holds tens of millions of objects, an order of magnitude more
  than the 4M objects the object-index estimate assumed. At 40 bytes per object the index
  would need GBs of memory, so M6 needs a more compact, disk-backed design.
- **Possible later improvement:** for a file larger than memory, a search started while
  indexing reads the file again from disk, doubling the time for the real export. Searching the chunks the
  indexer has just read would make the first search nearly free.

**2026-12-14, M4 done, pending the user's daily use and the `v0.1.0` tag.** Notes:

- **Highlighters:** ordered rules with a pattern (regex, wildcard or fixed), ignore case, and
  a text colour, a background colour or both. The first rule that matches decides a line's
  colours. Edited in a non-modal window (View > Highlighters…), with Up and Down to reorder
  (drag-and-drop later), applied as you type, and saved.
- **Marks:** click the left edge of the gutter or press `m`. `]` and `[` go to the next and
  previous mark. Marked lines show in the filtered view with or without a search, and in blue
  in the overview bar. They're kept per file. They're cleared if the file is truncated or
  replaced, since they were about the old content.
- **Recent files and session restore:** File > Open Recent lists the last 15 files. Reopening
  one brings back its position, cursor, follow, marks, search and encoding. Started without
  files, mlog reopens the tabs from last time; this can be turned off in Settings.
- **Settings** (Cmd+,): font (built-in, a system monospace font, or a font file), size, theme
  (system, light, dark) and density (comfortable, compact).
- **Encoding:** View > Encoding switches between automatic, UTF-8 and Latin-1 at once, with no
  new index.
- **Release build:** `scripts/macos-app.sh [--install]`. There's no icon yet, and no "Open
  With" from Finder, because winit doesn't pass the open-file events on.
- **Fixed along the way:** a manual reload (Cmd+R) didn't restart the search, which kept
  showing the old results.
- **Not done:** drag-and-drop reordering of highlighters, pack-supplied highlighter presets
  (M6), and a CJK fallback-font check (a risk noted in M2, still open).

**2026-12-14, M6 core done, pending the user's tests with real files.** Results are in
`benchmarks.md`; the pack format is in `packs.md`. Notes:

- **Engine:** `mlog_core::objects` builds an on-disk index (24 bytes per object plus the ids,
  D21) with its own tag scanner (D22): the real export's tens of millions of objects at
  1.1 GiB/s, about 4% of the file on disk, 16 MB of memory. Path patterns search them all in
  under 2.5 s; exact DNs take
  under 0.1 s, so there is no hash table.
- **Where the index lives:** the platform cache folder, which answers the question left open
  by the gzip decision. It is derived data, about 4% of the file, and can always be rebuilt.
  An index is replaced when its file changes; indexes for deleted files aren't cleaned up yet.
- **Packs:** `mlog_core::pack` reads schema v1 (detection, object rules, class overrides with
  `strip_prefix`, path format, references, highlighters, `extends`), finds packs on the pack
  paths, and picks one per file. `mlog packs list` and `check` work; `add`, `update` and `init`
  are deferred. Settings has a Packs section. The example pack is `testdata/packs/`.
- **GUI:** a bar above the main view with the path at the cursor (each part a link), the
  reference check ("Go to reference" or "Reference target missing"), Find References (a text
  search for the object's path, into the filtered view) and Find Objects (Cmd+Shift+F, a window
  listing matching paths; D23).
- **`nkendra/mlog-3gpp`:** created as a local repo next to this one (no remote yet), with the
  generic Bulk CM pack, a Claude Code skill and plugin files, and a generator for fictional
  exports.
- **Found on the real file:** references to vendor-specific objects keep the `vsData` prefix
  that the class override strips. Matching now accepts a class with or without a stripped
  prefix.
- **Deviation to review:** the spec says object search results fill the filtered view. Find
  Objects lists paths in a window instead (D23), since a path says more than the element's
  line.
- **Not done (later in M6 or after the review):** class and attribute queries beyond path
  patterns, the object tree with counts per class, the detail pane, a whole-file reference
  check (M8), cleaning up old indexes, and building the object index in parallel (it is
  CPU-bound at 1.1 GiB/s on one thread).
- **Cosmetic:** a Find References match also colours the `<` after the path, since the regex
  needs to see where the path ends.

**2026-12-15, M7 done, pending the user's review of usefulness.** Results are in
`benchmarks.md`. Notes:

- **Query layer** (`mlog_core::query`): 16 bounded, redacted, read-only tools over lines,
  searches, error templates and XML objects, plus findings and marks (architecture 9.2). Lines
  count from 1. `profile_class` is the tool for "review these cells for inconsistent
  settings": per attribute, presence, distinct values, commonest values and ranges over a
  sample, varying attributes first.
- **Redaction** (`redact`): pseudonyms such as `<ip-3>` for IPs, emails, MACs and tokens (all on
  by default) and custom regexes; pseudonyms in requests are restored.
- **Server** (`mlog-ai`, rmcp 3.14 over stdio) with an audit log. `mlog mcp` refuses unless
  `[claude] enabled`. `mlog setup claude` explains what Claude can see; `--apply` turns it on
  and runs `claude mcp add` (three steps or fewer, as planned).
- **GUI:** a findings panel (View > Findings) that opens when Claude records something; marks
  from Claude join the file's marks; a Claude section in Settings (on/off, redaction, audit
  log). Findings travel through an append-only store the GUI polls (D24).
- **Plugin:** `claude-plugin/` with the `mlog-triage`, `mlog-structured-review` and
  `mlog-pack-authoring` skills; `.claude-plugin/marketplace.json` makes the repo a
  marketplace. `claude plugin validate` passes (no icon yet).
- **Not done:** JSON Lines structure profiles (with M9's record scanners), `check_results` (M8),
  a live endpoint in the GUI (not needed, D24), `team.toml` defaults, and a per-run cost display
  (only relevant to the M11 in-app assistant).

**2026-12-15, M8 part 1: checks.** `mlog_core::checks` runs built-in checks (XML errors,
recorded while indexing; duplicate paths; references to objects not in the file) and pack
`[[checks]]` (parent classes, required attributes, values, ranges, patterns, references that
must be returned; `packs.md`). A sorted path-hash table kept with the index resolves references
(D25). Results in `mlog check`, a Checks window (View > Run Checks) and the `run_checks` MCP tool.
The example pack has five checks, and `mlog-3gpp` has nine from the 3GPP specifications. On the
generated 2 GiB inventory the counts match independent tallies of every planted problem. On the
real export: 35 to 45 s (most of it the reference scan at disk speed), under 100 MB of
memory; the missing references sampled were confirmed absent from the file, and one 3GPP
containment check fails for every LTE cell because the vendor uses its own parent class, which a
vendor pack should override by id. The index format went to 2, so indexes are rebuilt once.


**2026-12-15, M8 done, pending the user's review.** Part 2, plugins (`plugins.md`):

- **Protocol and host:** JSON-RPC 2.0, one message per line over stdio, both ways
  (`mlog_core::plugin`). The host API answers from a query workspace that shares the app's
  open files and indexes, without redaction: lines, search, classes, objects, `mo.table` and
  findings.
- **`mlog_plugin`:** a Python helper built into mlog and put on the plugin's `PYTHONPATH`, so
  plugins need nothing installed.
- **Pack schema:** `[[plugins]]` with `[[plugins.analyzers]]`, and `[[tools]]` with `{file}`,
  `{line}` and `{object}` placeholders.
- **Trust:** keyed by pack, id, command and a fingerprint of the files the command names. mlog
  asks again after they change.
- **Where it shows:**
  - `mlog plugins list|trust|run|test`;
  - View > Analyzers and View > Tools, with a trust question, a run window, and findings in the
    panel;
  - the MCP tool `run_analyzer`, for trusted plugins only and with a redacted result.
- **Example and skill:** an example plugin with two analyzers and a tool in the example pack,
  and the `mlog-plugin-authoring` skill.
- **Speed:** the target of 100,000 table rows in under a second is met (0.8 s; 1.27 million rows
  in 3.9 s on the 2 GiB inventory). This took extraction that looks only for the attributes
  asked for: extracting every attribute took twice as long.
- **Found on the real export:** the 3GPP pack's value checks had checked nothing. That export
  carries its cells as vendor-specific data, with the attributes inside a container element
  whose name mlog put in front of every attribute name. Two fixes:
  - a pack's `attribute_containers` (a name pattern) leaves such elements out of attribute
    names;
  - a value check that found its attribute on no object now says so in the notes.

  Most checks now test real values. One still finds none, because the export names that
  attribute differently, which is for a vendor pack to override.
- **Real-file speed:** the table of the export's NR cells, which are spread over the whole file, took
  11 s until reads were sized to the objects rather than 1 MiB each; it now takes 4.5 s.
- **Not done:** search providers, actions and derived columns (with M9), and the
  exit criterion "Claude Code writes a working plugin from a short description", which needs
  the user's review.

**2026-12-15, M9 part 1: CSV and TSV tables.** `mlog_core::table` sniffs the dialect, finds
records with a parallel scan for quoted newlines on top of the line index, and splits fields.
The table view (pinned header, resizable, hideable and reorderable columns, row details)
replaces the text view for `.csv` and `.tsv` files, or any file through View > Table View.
`mlog table FILE` prints the dialect, counts and rows. On a generated 2 GiB CSV (21.5M rows,
some fields over several lines), records take 0.18 s once the lines are indexed. Row ids match
the row numbers at every sampled point, and Python's `csv` module counts the same rows. **Left
for M9:** filters (a regex over the row, column predicates), sorting, and XML object tables.

**2026-12-15, M9 part 2: filters and sorting.** One filter language for the Filter box and
`mlog table --where` (and Claude later), described in `docs/tables.md`. A filter is a parallel
pass that reuses the record index: 0.7 s for a 2 GiB CSV (21.5M rows). Its counts match
Python's `csv` module exactly. Sorting handles up to 10M rows, numerically when every value is
a number, and keeps the cursor on its row; 4.3M rows sort in 0.6 s. Clicking a header sorts.
The header menu sorts, and filters to or excludes the current value. **Left for M9:** XML
object tables.

**2026-12-15, M9 part 3: object tables.** View > Object Table shows one class's objects as
rows: path first, then attributes. The columns are sampled from objects spread over the class
and grow when rows on screen turn up new attributes. Filters and sorts use the same language
and ordering as CSV tables, run by an engine over the class's objects. On a real export of
tens of GB, a class of hundreds of thousands of objects lists in 0.6 s, filters (path included)
in 1.5 s and sorts in 0.9 s, and frames stay under 5 ms. On the generated 2 GiB inventory, the
filter count matches an independent Python scan. The CSV and object tables now share the
filter bar and job handling. **Not done:** the flat XML record scanner from the M9 summary
(records that aren't objects) and column statistics (P2).

**2026-12-15, tables for Claude and plugins.** A new MCP tool, `query_table`, reads a CSV or
TSV file or one class of objects with the same filters, sorting and pages. The file's table
and its last query are kept, so later pages are instant. Plugins' `mo.table` now reads its
pages with the object table's parallel pass and keeps each class's object list: on the real
export's NR cells, 4.6 s became 1.8 s. **Review:** open a CSV and the real export; try the
filters, sorting, and the class picker.

**2026-12-15, M12 ahead of M10 and M11.** M10 (gzip v2) is deferred until v1 hurts, and M11
is a decision for the user, so M12 came next. File > Find and Replace and `mlog replace` use
a new transform engine. It has per-line rules with `$1` groups, redaction presets numbered in
file order, and one-column replacement in tables. A preview comes before any write, which goes
to a new file or (confirmed, never while following) the file itself, through a `.partial`
file. **Exit:** a 10 GB log replaced with groups in 15.6 s, byte-identical to `sed -E`'s
output (56 s). Redacting every kind runs at about 550 MB/s, and its memory grows with the
number of different values (about 40 bytes each). **Not done:** replacements in an XML object
table's attributes. (Several rules in the window followed on 2026-12-15.)

**2026-12-15, column statistics (P2).** A column's menu opens Column Statistics: empty values,
numbers, different values, minimum, maximum and mean, and the 50 most common values, over the
rows shown; clicking a value filters to it, and the statistics follow the filter. The MCP tool
`table_stats` and `mlog table --stats` give the same for many columns in one pass. Counting is
exact up to 500,000 different values per column (fewer per column when many are counted at
once); past that, a Misra–Gries summary keeps the common values and a HyperLogLog sketch
estimates the number of different values, so memory stays bounded on any file. Parts are
added up in file order as they finish, so results don't depend on thread timing. On the 2 GiB
CSV, one column takes about 1 s and all 12 take 5.5 s; the counts match Python's `csv` module.
On the real export, every attribute of a class of tens of thousands of objects takes 1.2 s.

**2026-12-15, flat XML records (M9's last item).** XML without ids, such as an XML log of
`<event>` elements, now has records: a pack's `match.element` names the record elements, and
without a pack the element that repeats nearest the top of the file's first 256 KiB is taken
when no element there has an id. Records are objects named by position (`event=1`), so the
object table, column statistics and Claude's `query_table` and `table_stats` work on them
(D26). The object table now starts with the next object's class when the cursor isn't in an
object. A 1 GB XML log of 5.5M events indexes in 1.4 s; a filter over every event takes 2.3 s,
and its count matches awk's over the source lines.

**2026-12-15, JSON Lines structure profiles (P1).** `mlog profile FILE` and the MCP tool
`structure_profile` read every line (JSON objects, or JSON at the end of a log line) and list
each key path: how many lines have it, against the lines that have its parent; its types,
with the first line of each; number ranges with the lines of the minimum and maximum; and the
commonest values. Keys that are rare (under 1%), sometimes missing (90% or more) or of mixed
types are flagged. Memory is bounded (1,000 key paths, 1,000 values each). The 1 GiB
generated file (4.2M lines) takes 0.8 s, and all four kinds of planted oddity are found with
the counts and first lines Python finds. Outliers are left to the minimum and maximum and
their lines; a GUI view is not done.

**2026-12-15, `[[decoders]]` (from M8).** A pack decoder names files by `extensions`, `magic`
(leading bytes) or both, and a command that prints text. Opening such a file asks first
(Decode, Trust and Decode, Open the Earlier Text, Open as It Is), then streams the command's
output to `FILE.txt` through `.partial` in a tab that shows the text as it comes, with the
gzip job's machinery. A failure keeps what was decoded and shows the end of stderr;
cancelling kills the command even when it is silent. `mlog decode FILE` does the same from a
shell, and `mlog plugins list` and `trust` include decoders. The example pack
`testdata/packs/example-frames` decodes a made-up binary format. On 2 million records the
pipe adds nothing to the decoder's 6 s, and the output is byte-identical to the script's.

**2026-12-15, app icon.** `scripts/make-icon.py` draws `assets/icon.png` (1024 px) and
`assets/icon-256.png` in pure Python: a dark rounded square with log lines, one highlighted,
and the overview bar with its marks. `scripts/macos-app.sh` makes `mlog.icns` from it with
`sips` and `iconutil`, and the window uses the 256 px one (the Dock's icon under `cargo run`,
the taskbar's on other systems). "Open With" from Finder is still to do.

## Risks

| Risk | Mitigation |
|---|---|
| egui text: CJK glyphs, font fallback, no complex shaping. | Configure fallback fonts in M2 and test with a CJK fixture. |
| Layout cost of long or many visible lines. | Cap per-line layout and cache galleys. |
| `grep-searcher` doesn't fit incremental, range-based search. | Spike first in M3; fall back to our own chunked engine. |
| Slow disk reads stall rendering. | Files are local, so synchronous cached reads should do. Add async fetching only if measurements show stalls. |
| The object index is too large for the biggest exports. | Done in M6: 24 bytes per object on disk, read through a block cache; a few GiB for tens of millions of objects. |
| Exports vary in ways the object rules don't cover. | Rules are declarative and packs can override them. Test against real files in `testdata/private/`. |
| Python plugins are too slow. | Push whole-file work into Rust and batch results. Measure in M8. |
| Plugins run code from a shared repo. | Only from paths you added, confirmed on first run and on updates, in separate processes. |
| Sensitive data sent to an API. | Off by default, redaction, audit log, MCP first. |
| Portability erodes while CI covers only macOS. | Portability rules in `architecture.md` section 11. Re-add CI platforms before supporting them. |
| Scope creep before the basics are solid. | Parity (M4) comes before objects, Claude and tables, with review gates. |

## Future decisions

- **How teammates install mlog.** `scripts/macos-app.sh` builds an ad-hoc-signed `mlog.app`,
  which runs on the machine that built it. A copy sent to someone else needs right-click > Open
  the first time. Builds from source run as they are. A downloaded binary that opens without
  that step needs Developer ID signing and notarization (an Apple Developer account).
- **M11:** whether to build the in-app assistant.
- **After M9:** whether a DuckDB plugin is feasible and worth it.
- **Later:** when to support Linux and Windows.
