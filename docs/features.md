# mlog feature spec

mlog is a modern replacement for [glogg](https://github.com/nickbnf/glogg), a "graphical,
interactive combination of grep and less" for browsing and searching very large log files. glogg
has been unmaintained since 2018. mlog aims for glogg's functionality and workflow, fixing its
long-standing gaps.

This spec is derived from glogg's README, user manual, TODO file and open issues. Priorities:

- **P0**: needed for parity with glogg. mlog is not usable as a replacement without it.
- **P1**: fixes a known glogg gap or a frequently requested feature.
- **P2**: nice to have, later.

Items marked _(verify)_ come from memory of glogg's behaviour, not from the documentation we
read. Check them against a real glogg build before implementing.

## Layout

glogg shows two stacked panes with the search bar between them:

- **Main view** (top): the whole file, line by line.
- **Filtered view** (bottom): only the lines matching the current search, in file order.
- **Search bar** (between): regex input plus options.
- **Overview bar** (right edge of each view): a thin map of the file showing where matches
  (red) and marks (blue) sit.

## Features

### Files

| Pri | Feature |
| --- | --- |
| P0 | Open files of any size without loading them into memory (memory-mapped, indexed by line). |
| P0 | Open from the command line, a file dialog, or drag-and-drop. |
| P0 | Reopen the last file on launch when started with no argument. |
| P0 | Reload the file on demand. |
| P1 | Multiple files open at once, in tabs. |
| P1 | Recent files list that remembers scroll position and filters per file, not just the last file. |
| P1 | Non-ASCII file paths work on every platform (glogg #281). |
| P1 | Clear errors for permission problems and unreadable files (glogg #291). |
| P1 | Encodings: UTF-8 and ISO-8859-1 at minimum, with auto-detection and a manual override. Handle invalid byte sequences without failing. |
| P1 | Handle LF, CRLF and mixed line endings. |
| P1 | Handle very long lines without truncating or dropping them (glogg #271). |

### Search and filtering

| Pri | Feature |
| --- | --- |
| P0 | Regex search over the whole file, results shown live in the filtered view. |
| P0 | Three pattern modes: regular expression (default), wildcard (`*`, `?`, `[]`), fixed string. |
| P0 | Case-insensitive option _(verify)_. |
| P0 | Inverse match (show lines that do not match) _(verify)_. |
| P0 | Search runs in the background, can be cancelled, and never blocks the UI. |
| P0 | Quick Find (`/`) searches within the main view; `n` / `N` repeat forward / backward. |
| P0 | `*` / `#` jump to the next / previous occurrence of the selected text. |
| P0 | Auto-refresh: when the file grows, search results update without a manual re-run. |
| P1 | Clear button in the search box (glogg #294). |
| P1 | Report invalid regexes inline while typing instead of failing silently (glogg #279). |
| P1 | Line numbers in the filtered view (glogg TODO). |
| P1 | Stay responsive when a search matches millions of lines (glogg TODO, perf). |
| P2 | Predefined, named, saved searches _(verify)_. |
| P2 | Search history. |

### Highlighting

| Pri | Feature |
| --- | --- |
| P0 | Any number of highlighters, each with a regex plus foreground and background colour. |
| P0 | Highlighters apply in order; the first match decides the line's colours. |
| P0 | Highlighters are edited in a dialog and persisted. |
| P1 | Non-modal highlighter editor (glogg TODO). |
| P1 | Reorder highlighters by drag-and-drop (glogg TODO). |
| P2 | Import / export highlighter sets. |

### Marks

| Pri | Feature |
| --- | --- |
| P0 | Click the margin bullet to mark or unmark a line. |
| P0 | Marked lines are always shown in the filtered view. |
| P0 | Marks appear in the overview bar. |
| P0 | Jump to the next / previous mark. |
| P1 | Keep marks across sessions, per file. |
| P2 | Attach a text annotation to a line without modifying the file (glogg #299). |

### Following live files

| Pri | Feature |
| --- | --- |
| P0 | Follow mode (`f`): the view sticks to the end as the file grows, like `tail -f`. |
| P0 | Follow mode and auto-refresh work reliably on Linux, macOS and Windows (glogg #292, #296). |
| P1 | Detect truncation and rotation and say so in the UI. |

### Navigation

| Pri | Feature |
| --- | --- |
| P0 | Arrow keys scroll by line and column; Page Up/Down; mouse wheel. |
| P0 | vi/less-style keys: `j` / `k` (down/up, accept a count), `h` / `l` (scroll left/right), `g` (go to line, accepts a count), `G` (last line). |
| P0 | Click a line in the filtered view to jump to it in the main view. |
| P0 | Selecting text and copying it to the clipboard. |
| P1 | Home / End go to the top / bottom of the file (glogg #282). |

### Appearance and settings

| Pri | Feature |
| --- | --- |
| P0 | Configurable monospace font and size. |
| P0 | Settings persisted between runs. |
| P1 | Dark mode and a light/dark/system theme choice (glogg #274). |
| P1 | Display density: comfortable or compact. |
| P1 | Status bar that stays a fixed size when file names are long (glogg TODO). |

### Platforms

| Pri | Feature |
| --- | --- |
| P0 | Native builds for Linux, Windows and macOS. |
| P1 | Native Apple Silicon (arm64) macOS build (glogg #302). |
| P1 | File associations and "open with" work on macOS (glogg #283). |

## Non-goals

- Editing log files, including find-and-replace (glogg #280 asks for it; a log viewer should not
  write to logs).
- Remote or network log sources (SSH, cloud log APIs). Revisit later.
- Structured or JSON log parsing. Revisit later.
- Compatibility with glogg's settings or session files.

## Performance targets (initial)

These are starting points to be confirmed with benchmarks.

- Open a multi-GB file and show the first screen immediately, while indexing continues in the
  background.
- Memory use stays far below the file size.
- Scrolling holds the display's frame rate on any file size.
- A search is cancellable and reports progress.

## Clean-room rule

glogg is licensed GPL-3.0. mlog is MIT-licensed. mlog must stay an independent implementation:
do not copy, translate or closely paraphrase glogg's source code. Use glogg's documented
behaviour and observed UI as the specification, never its source.
