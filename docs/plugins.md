# Plugins

A pack can include code: **plugins**, which analyze a file and report findings, **tools**,
which run a command on the current file and show its output, and **decoders**, which turn a
binary format into text. All are declared in the pack's `mlog-pack.toml` (see `packs.md`). Use them for logic that rules can't express. The design is in
`architecture.md` section 8.5.

A plugin never reads the big file itself. mlog starts it and asks it to run an analyzer, and
while it runs the plugin calls back into mlog's indexes: "every Cell with its maxPower", "lines
matching this regex", "the children of this object". Rust does every pass over the whole file;
the plugin does the reasoning.

The example pack `testdata/packs/example-inventory` has a plugin with two analyzers
(`tools/inventory_plugin.py`) and a tool (`tools/explain_path.py`), for the fictional
inventory that `mlog-gen xml` writes. `testdata/packs/example-frames` has a decoder for a
made-up binary format, with a sample.

## Declaring them

```toml
[[plugins]]
id = "inventory-analyzers"
command = ["python3", "tools/inventory_plugin.py"]

[[plugins.analyzers]]
name = "power-outliers"                       # unique in the pack
title = "Cells with unusual maximum power"   # shown in View > Analyzers
description = "Compares each cell's maxPower with the rest."

[[tools]]
id = "explain-path"
title = "Explain the object's path"
command = ["python3", "tools/explain_path.py", "{object}"]
```

- `command` is a program and its arguments. It runs in the pack's folder, never through a shell,
  with the user's permissions. Relative paths are relative to the pack's folder.
- In a tool's command, `{file}` is the file's path, `{line}` the line at the cursor (from 1)
  and `{object}` the path of the object at the cursor (empty if none). A tool's standard input is
  empty, and mlog shows the first 1 MiB of what it prints, then what it wrote to stderr.
- A pack that `extends` another gets its plugins, tools and decoders too. One with the same
  `id` replaces the parent's, and each runs in the folder of the pack that declared it.

## Decoders

A decoder turns files of a binary format into text that mlog can show, search and index:

```toml
[[decoders]]
id = "frames-text"
title = "frame records"                       # "This looks like frame records"
extensions = ["frm"]                          # file name endings
magic = "46 52 4d 01"                         # the bytes files start with, in hex
command = ["python3", "tools/decode_frames.py", "{file}"]
```

- Give `extensions`, `magic` or both; with both, a file must have both. Packs are tried in
  order, and the first decoder that fits a file is used, whatever pack detects the file.
- The command gets the file's path in `{file}` and writes text to its standard output. mlog
  writes that to `FILE.txt` next to the file (as with a `.gz`: no hidden copies), through
  `FILE.txt.partial`, and shows the text as it comes. Standard error is for messages. On exit
  code 0 the partial file takes the final name; otherwise mlog shows the end of standard error
  and keeps what was decoded for viewing.
- Opening such a file asks first: **Decode** (**Trust and Decode** the first time, showing the
  command), **Open the Earlier Text** when `FILE.txt` is already there, or **Open as It Is**.
  Closing the tab while decoding stops the command.
- From a shell: `mlog decode FILE` (`--trust` to trust the decoder first, `--force` to decode
  again, `-o` for another output, `--pack DIR` to use a pack folder's decoder without trust).
- mlog copies the output as fast as the decoder writes it: on 2 million records of the example
  format, decoding takes the decoder's own time (6 s for 114 MiB).

## Trust

A plugin, tool or decoder runs only after the user trusts it: the app asks the first time,
showing the command and the folder it runs in, and `mlog plugins trust PACK/ID` does the same
from a shell.
The trust covers the command and the contents of the files in the pack folder that the command
names (such as `tools/inventory_plugin.py`). When either changes, after a `git pull` for
example, mlog asks again. Trust is kept in `trusted-plugins.toml` in mlog's data folder.

Claude can run analyzers through the MCP tool `run_analyzer`, but only ones the user has
already trusted.

## Protocol

JSON-RPC 2.0, one JSON message per line (no embedded newlines), on the plugin's stdin and
stdout, in both directions. stderr is free for the plugin's own messages: mlog keeps the last
16 KiB and shows them if the run fails. Nothing else may be written to stdout.

A run goes like this:

1. mlog starts the program and sends
   `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"mlog":"0.1.0"}}`.
   The plugin answers `{"protocol":1}`, and may add `"analyzers":[...]`, which mlog ignores.
   mlog stops if the protocol differs.
2. mlog sends `{"id":2,"method":"analyze","params":{"analyzer":"power-outliers","file":"/path"}}`.
3. While working, the plugin sends requests to mlog (below), with ids of its own (strings such
   as `"p1"` keep them apart from mlog's), and waits for each answer. It may send notifications:
   - `{"method":"progress","params":{"message":"Read 100,000 cells","fraction":0.4}}`;
   - `{"method":"log","params":{"message":"..."}}`, shown in the run's log.
4. The plugin answers the `analyze` request with `{"summary":"650 cells with unusual
   maxPower"}`, or an error: `{"error":{"code":-32000,"message":"why"}}`.
5. mlog sends the notification `{"method":"exit"}` and closes stdin. A plugin still running two
   seconds later is stopped.

If the user stops a run, mlog kills the process. Each run starts the program afresh.

## Host API

Requests a plugin can send while it runs an analyzer. They concern the file being analyzed.
Lines count from 1. Lists come in pages: pass the `next_offset` (or `next`) of one answer as the
`offset` (or `after`) of the next request. Values are as in the file: there is no redaction.

| Method | Params | Result |
|---|---|---|
| `file.info` | none | `{path, bytes, lines, encoding, xml, pack: {id, name, analyzers}, objects}` |
| `lines.read` | `first`, `count` (100) | `{lines: [{line, text, cut?}], total_lines, next}` |
| `search.run` | `pattern`, `mode` (regex, wildcard, fixed), `ignore_case`, `invert`, `offset`, `limit` (1,000) | `{total, lines: [{line, text}], next_offset}` |
| `mo.classes` | none | `{objects, classes: [{class, count}]}` |
| `mo.find` | `pattern` (a path pattern), `anchored`, `ignore_case`, `offset`, `limit` | `{total, objects: [{path, class, line}], next_offset}` |
| `mo.get` | `path` | `{path, class, first_line, last_line, bytes, children, xml}` |
| `mo.attributes` | `path` | `[[name, value], ...]` |
| `mo.children` | `path`, `offset`, `limit` | as `mo.find` |
| `mo.references` | `path`, `offset`, `limit` | lines that mention the object, as `search.run` |
| `mo.table` | `class`, `attributes`, `after`, `limit` (10,000; at most 100,000) | `{columns, rows, next, total}` |
| `findings.add` | `title`, `detail`, `severity` (info, warning, error), `line`, `object` | `{id}` |
| `marks.add` | `first`: a line | `null` |

Object methods need an XML file; mlog builds the object index on first use. In `mo.table`, the
columns are `path`, `line`, then one per attribute, in the order asked; a row holds an
attribute's first value, or null. Attribute names are as `profile_class` and `[[checks]]` use
them: a start-tag attribute by its local name, or a child element's path below the object
(`attributes` and the pack's `attribute_containers` left out), such as `maxPower` or
`timers.t1`. Rows come in file order.

Findings appear in mlog's findings panel, marked as coming from the plugin, and through the MCP
tool `list_findings`.

Errors come back as JSON-RPC errors with a message for the user.

## Python helper

mlog puts `mlog_plugin` on `PYTHONPATH` when it starts a plugin, so a plugin needs nothing
installed:

```python
import mlog_plugin

plugin = mlog_plugin.Plugin()

@plugin.analyzer("power-outliers")
def power_outliers(host, file):
    high = 0
    for row in host.table("Cell", ["maxPower"]):      # pages through every Cell
        if row["maxPower"] is not None and float(row["maxPower"]) > 60:
            host.finding("maxPower above 60", line=row["line"], object=row["path"])
            high += 1
    return f"{high} cells above 60"                   # the run's summary

plugin.run()
```

`host` has `table`, `find`, `children` and `search` (generators that page for you), `get`,
`attributes`, `classes`, `lines`, `count`, `info`, `finding`, `mark`, `progress`, `log`, and
`call(method, **params)` for anything else. An exception in an analyzer becomes the run's error,
with its traceback on stderr. `print` goes to stderr, so it can't break the protocol.

Plugins in other languages speak the protocol directly; `mlog_plugin.py`
(`crates/mlog-core/plugins/`) is a short reference implementation.

## Testing

```sh
mlog plugins test PACK_DIR [SAMPLE ...]     # every analyzer on each sample (default: PACK_DIR/samples)
mlog plugins list                           # plugins and tools, and whether each is trusted
mlog plugins run FILE ANALYZER [--trust]    # one analyzer, saving its findings as the app does
```

`mlog plugins test` prints each analyzer's summary, the findings it added, the host calls it
made and the time mlog spent answering them, or the error and the plugin's stderr. It saves
nothing, and needs no trust: naming the folder is the permission.

## Speed

On the generated 2 GiB inventory (1.27 million cells), `host.table("Cell", ["maxPower"])`
delivers the first 100,000 rows in 0.8 s and all of them in 3.9 s; both example analyzers
finish in about 5 s. Most of the time is mlog extracting attributes. When a plugin needs every
object of a large class, a table is the fastest way; per-object calls (`mo.get`) cost a round
trip each.

## Not yet

From the design, still to come: search providers (a search-bar mode filled by a plugin),
actions on lines or objects, and derived table columns (with M9's table views).
