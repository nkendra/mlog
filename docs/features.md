# mlog feature spec

mlog is a modern replacement for [glogg](https://github.com/nickbnf/glogg), a "graphical,
interactive combination of grep and less" for browsing and searching very large files. glogg has
been unmaintained since 2018. mlog keeps glogg's workflow and fixes its long-standing gaps. It
also goes further: tables for CSV and TSV, navigation of huge nested XML, and optional
Claude-assisted triage.

The glogg-parity items come from glogg's README, user manual, TODO file and open issues. Design
details are in `architecture.md`, and milestones are in `plan.md`.

**Priorities:**

- **P0:** needed for mlog to be usable as a glogg replacement, or for the core use cases (huge
  files, gzipped XML exports).
- **P1:** fixes a known glogg gap, or is an important extension.
- **P2:** nice to have, later.

Items marked _(verify)_ come from memory of glogg's behaviour, not from the documentation we
read. Check them against a real glogg build before implementing.

## Layout

As in glogg, two stacked panes with the search bar between them:

- **Main view** (top): the whole file, line by line.
- **Filtered view** (bottom): only the lines matching the current search, plus marked lines, in
  file order.
- **Search bar** (between): the pattern and its options.
- **Overview bar** (right edge): a map of the file showing where matches and marks are.

mlog adds a detail pane (the selected record, pretty-printed), a findings panel, and tabs.

## Files

| Pri | Feature |
| --- | --- |
| P0 | Open files of any size without loading them into memory (indexed, read on demand). |
| P0 | Open from the command line, a file dialog, or drag-and-drop. |
| P0 | Reopen the last file on launch when started with no argument. |
| P0 | Reload on demand. Detect growth, truncation and replacement, and say what happened. |
| P0 | Open `.gz` files directly. mlog asks before writing a decompressed copy next to the file (or in a chosen folder). The top is readable while the rest decompresses. |
| P0 | Handle LF, CRLF and mixed line endings. |
| P1 | Multiple files open at once, in tabs. |
| P1 | A recent-files list that remembers scroll position and filters per file. |
| P1 | Non-ASCII file paths (glogg #281). |
| P1 | Clear errors for permission problems and unreadable files (glogg #291). |
| P1 | Encodings: UTF-8 and ISO-8859-1 at minimum, with auto-detection and a manual override. Invalid bytes never cause a failure. |
| P1 | Very long lines are never truncated or dropped (glogg #271). They are shortened on screen, with the full content in the detail pane. |
| P2 | gzip random access without a full decompressed copy. |
| P2 | UTF-16 files. |

## Search and filtering

| Pri | Feature |
| --- | --- |
| P0 | Regex search over the whole file, with results shown live in the filtered view. |
| P0 | Three pattern modes: regular expression (default), wildcard (`*`, `?`, `[]`), fixed string. |
| P0 | Case-insensitive option _(verify)_. |
| P0 | Inverse match: show lines that don't match _(verify)_. |
| P0 | Search runs in the background, can be cancelled, and never blocks the UI. |
| P0 | Quick Find (`/`) within the main view; `n` and `N` repeat forward and backward. |
| P0 | `*` and `#` jump to the next and previous occurrence of the selected text. |
| P0 | Auto-refresh: when the file grows, results update without a manual re-run. |
| P1 | A clear button in the search box (glogg #294). |
| P1 | Invalid regexes are reported inline while typing (glogg #279). |
| P1 | Line numbers in the filtered view (glogg TODO). |
| P1 | Stay responsive when a search matches millions of lines (glogg TODO). |
| P1 | Several filters at once (include and exclude, AND and OR), and context lines (±N). |
| P1 | Timestamps: go to a time, and a histogram of matches over time. |
| P2 | Saved, named searches _(verify)_. |
| P2 | Search history. |

## Highlighting

| Pri | Feature |
| --- | --- |
| P0 | Any number of highlighters, each a regex with foreground and background colours. |
| P0 | Highlighters apply in order; the first match decides a line's colours. |
| P0 | Highlighters are edited in a dialog and saved. |
| P1 | A non-modal highlighter editor (glogg TODO). |
| P1 | Reorder highlighters by drag-and-drop (glogg TODO). |
| P1 | Packs can supply highlighter presets. |

## Marks

| Pri | Feature |
| --- | --- |
| P0 | Click the margin bullet to mark or unmark a line. |
| P0 | Marked lines always appear in the filtered view. |
| P0 | Marks appear in the overview bar. |
| P0 | Jump to the next or previous mark. |
| P1 | Marks persist across sessions, per file. |
| P2 | Attach a text note to a line without modifying the file (glogg #299). |

## Following live files

| Pri | Feature |
| --- | --- |
| P0 | Follow mode (`f`): the view sticks to the end as the file grows, like `tail -f`. |
| P0 | Follow and auto-refresh work reliably (glogg #292, #296). |
| P1 | Detect truncation and rotation and say so. |

## Navigation

| Pri | Feature |
| --- | --- |
| P0 | Arrow keys scroll by line and column; Page Up and Page Down; mouse wheel. |
| P0 | vi- and less-style keys: `j` / `k` (down and up, with a count), `h` / `l` (scroll left and right), `g` (go to line, with a count), `G` (last line). |
| P0 | Click a line in the filtered view to jump to it in the main view. |
| P0 | Select text and copy it to the clipboard. |
| P1 | Home and End go to the top and bottom of the file (glogg #282). |

## XML objects

These run on a generic engine in mlog. The rules for a format come from a pack. For example, the
3GPP bulk CM rules live in the separate `nkendra/mlog-3gpp` repo.

| Pri | Feature |
| --- | --- |
| P0 | Index the objects in a huge XML file in one pass, and save the index so reopening is instant. |
| P0 | A breadcrumb showing the path (for example a DN) of the object at the cursor. Click a component to jump to that ancestor. |
| P0 | Search objects by exact path, by path pattern (`*` within a component, `**` across several), or by class and attribute. Results fill the filtered view. |
| P0 | Attributes that reference other objects become links. "Find references" to an object. References to missing objects are flagged. |
| P1 | An object tree pane with counts per class. |
| P1 | A detail pane showing an object's attributes as a table, or its raw XML. |
| P1 | Checks: duplicate paths, XML errors, and pack-defined rules (parent classes, value ranges, required attributes, two-way reference consistency). |
| P1 | An object table: every object of a class as a row, attributes as columns, sortable and filterable. |
| P2 | Copy path; export a subtree. |

## Tables: CSV and TSV

| Pri | Feature |
| --- | --- |
| P1 | Open CSV and TSV files as tables, with quoted fields and embedded newlines handled correctly. |
| P1 | Detect the delimiter, quote character and header row, with manual overrides. Switch any file into table mode. |
| P1 | A pinned header, and resizable, hideable and reorderable columns. A row detail pane. |
| P1 | Filter by regex over the row or by column predicates. Sort the filtered rows. |
| P2 | Column statistics: counts, distinct values, minimum and maximum, top values. |
| P2 | SQL over huge CSVs, possibly as a DuckDB plugin if that proves feasible. |

## Structured data in logs

| Pri | Feature |
| --- | --- |
| P1 | Pretty-print JSON and XML lines and payloads embedded in log lines, in the detail pane. |
| P1 | JSON Lines structure profile: rare keys, missing keys, type inconsistencies, outliers. |
| P1 | Error-template summary: group similar error lines and count them, with first and last occurrence. |

## Packs and plugins

| Pri | Feature |
| --- | --- |
| P1 | Load packs from configured paths or git URLs (`mlog packs add`, `mlog packs update`). |
| P1 | Packs supply detection, object rules, references, checks, highlighters, and timestamp and severity patterns. A pack can extend another. |
| P1 | Code plugins (for example Python) add search modes, analyzers, actions, table columns and decoders, using mlog's indexes through a host API. |
| P1 | Plugins only run from paths you added, and you confirm each command on first run and after updates. |
| P1 | `mlog packs check` and `mlog plugins test` for pack and plugin authors. |

## Claude integration

Off by default. A team turns it on in its packs repo's `team.toml`.

| Pri | Feature |
| --- | --- |
| P1 | An MCP server (`mlog mcp`) gives Claude Code mlog's search, navigation, summaries and checks as tools. |
| P1 | Findings from Claude appear in mlog's findings panel, linked to lines and objects. |
| P1 | Setup takes three steps or fewer (`mlog setup claude`). |
| P1 | Redaction with consistent pseudonyms, and an audit log of everything sent. |
| P1 | Generic skills: error triage, structured-data review, pack and plugin authoring. |
| P2 | An in-app assistant using the Claude API, if approved at milestone M11. |

## Find and replace

| Pri | Feature |
| --- | --- |
| P2 | Replace with a preview, writing a new file by default. In place only with confirmation, and never on a followed file. |
| P2 | Capture groups, redaction presets, and column-scoped replacement in tables. |

## Appearance and settings

| Pri | Feature |
| --- | --- |
| P0 | A configurable monospace font and size. |
| P0 | Settings saved between runs. |
| P1 | Dark mode, with a light, dark or system theme choice (glogg #274). |
| P1 | Display density: comfortable or compact. |
| P1 | A status bar that stays a fixed size when file names are long (glogg TODO). |

## Platforms

| Pri | Feature |
| --- | --- |
| P0 | macOS on Apple Silicon. |
| P1 | File associations and "open with" on macOS (glogg #283). |
| P2 | Linux and Windows. The code is kept portable (`architecture.md` section 11). |

## Non-goals

- General-purpose text editing.
- Remote or network log sources (SSH, cloud log APIs). Revisit later.
- Domain-specific formats built into mlog itself. They belong in pack repos.
- Compatibility with glogg's settings or session files.

## Performance targets

Measured on the development machine. Baselines are in `benchmarks.md`.

- A 10 GB file shows its first screen in under 200 ms, while indexing continues in the
  background.
- Indexing a warm file runs at 5 GiB/s or more. For a 10 GB, 100M-line file, the engine's
  memory (index plus caches) stays under 100 MB.
- A literal search over 10 GB runs at close to `rg` speed. The UI keeps its frame rate during a
  search, and a new search cancels the old one in about 50 ms.
- Finding an object by path in a 20 GB XML export takes seconds once the index exists.
- A plugin query returning 100,000 rows completes in under a second.

## Clean-room rule

glogg is licensed GPL-3.0. mlog is MIT-licensed. mlog must stay an independent implementation:
do not copy, translate or closely paraphrase glogg's source code. Use glogg's documented
behaviour and observed UI as the specification, never its source.
