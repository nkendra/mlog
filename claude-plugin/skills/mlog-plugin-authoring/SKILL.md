---
name: mlog-plugin-authoring
description: Write, test or fix an mlog plugin - a Python program in an mlog pack that analyzes a large log or XML file through mlog's indexes and reports findings - or an mlog tool, a command run on the current file. Use when the user wants an analysis that pack rules and checks can't express, such as statistics across objects, cross-object consistency, or outliers.
---

# Writing an mlog plugin

A plugin is a program declared in a pack's `mlog-pack.toml`. mlog starts it, asks it to run an
analyzer on a file, and answers its calls about the file from mlog's indexes, so the plugin
never reads the file itself. The reference is `docs/plugins.md` in the mlog repo;
`testdata/packs/example-inventory/tools/inventory_plugin.py` is a complete example.

Before writing one, check whether a `[[checks]]` rule (`docs/packs.md`) does the job: parent
classes, required attributes, allowed values, ranges, patterns and references that must be
returned need no code.

## Workflow

1. Learn the file's structure with mlog's MCP tools: `file_info`, `object_classes`,
   `profile_class` (attribute names and typical values) and `get_object`. Attribute names are as
   `profile_class` gives them, such as `maxPower` or `timers.t1`.
2. Declare the plugin in the pack:

```toml
[[plugins]]
id = "my-analyzers"
command = ["python3", "tools/my_plugin.py"]   # run in the pack folder, never via a shell

[[plugins.analyzers]]
name = "unusual-power"                        # unique in the pack
title = "Cells with unusual power"            # shown in View > Analyzers
description = "One sentence on what it reports."
```

3. Write `tools/my_plugin.py` with the `mlog_plugin` helper, which mlog puts on `PYTHONPATH`:

```python
import mlog_plugin

plugin = mlog_plugin.Plugin()

@plugin.analyzer("unusual-power")
def unusual_power(host, file):
    total = host.classes().get("Cell", 0)
    found = 0
    for i, row in enumerate(host.table("Cell", ["maxPower", "state"])):
        if i % 100_000 == 0:
            host.progress(f"{i:,} of {total:,} cells", i / max(total, 1))
        value = row["maxPower"]                  # None if the cell has none
        if value is not None and float(value) > 60:
            found += 1
            if found <= 20:                      # list a few; sum up the rest
                host.finding(f"maxPower {value}", line=row["line"], object=row["path"],
                             severity="warning")
    return f"{found:,} of {total:,} cells above 60"   # the run's summary

plugin.run()
```

4. Test it on samples: `mlog plugins test <pack dir> [files]` (default: the pack's `samples/`
   folder) runs every analyzer and prints its summary, findings, calls and time, or its error
   with the plugin's stderr. Fix and repeat. Generate test files with `mlog-gen` rather than
   using real ones in a shared repo.
5. Tell the user how to run it: View > Analyzers in mlog (it asks them to trust the plugin
   first), or `mlog plugins run FILE ANALYZER`. You can run trusted analyzers yourself with the
   `run_analyzer` MCP tool.

## Rules that keep plugins fast and safe

- Never open or read the big file in the plugin. Ask mlog: `host.table` for every object of a
  class with chosen attributes (the fastest way, in pages of 10,000), `host.find` for objects by
  path pattern, `host.search` for lines by regex, `host.get` and `host.children` for one object.
- Prefer one `table` over many `get` calls: each call is a round trip.
- Keep only what you need from each row; a class can have millions of objects.
- Record few findings: the first 20 or so of each kind, then one finding that sums up the rest.
  Findings are for people to read.
- Never print to stdout; it carries the protocol. `host.log()` or stderr are for messages.
- Lines count from 1. A finding's `object` is a path, as `table` and `find` give them.
- Keep vendor names, real values and real samples out of packs meant for sharing.

## Decoders

A decoder turns a binary format into text. It reads the file named in `{file}` and prints
text to stdout; messages go to stderr, and a non-zero exit marks a failure (what was printed
is kept). Name files by `extensions`, `magic` (hex of the first bytes) or both:

```toml
[[decoders]]
id = "frames-text"
title = "frame records"
extensions = ["frm"]
magic = "46 52 4d 01"
command = ["python3", "tools/decode_frames.py", "{file}"]
```

Stream the output (write records as they're decoded, not at the end) so mlog can show the
start while the rest decodes. Try it with `mlog decode SAMPLE --pack DIR`. The example is
`testdata/packs/example-frames` in the mlog repo.

## Tools

A tool runs a command on the current file and shows its output, with no protocol:

```toml
[[tools]]
id = "explain-path"
title = "Explain the object's path"
command = ["python3", "tools/explain_path.py", "{object}"]   # also {file} and {line} (from 1)
```
