---
name: mlog-pack-authoring
description: Write or fix an mlog pack (mlog-pack.toml) - the rules that tell mlog how to recognise a file format, which XML elements are objects, how to name them, which elements hold references, and which lines to colour. Use when the user wants mlog to understand a new file format or a vendor's variant of one.
---

# Writing an mlog pack

A pack is a folder holding `mlog-pack.toml`, usually in a repo of its own (domain and vendor
knowledge stays out of mlog itself). The full reference is `docs/packs.md` in the mlog repo;
`testdata/packs/example-inventory/mlog-pack.toml` is a complete example.

## Workflow

1. Look at the start of a real file (`read_lines` from line 1) and at a few typical objects
   (`get_object`, or `search` then `context`). Never copy real names or values into a pack
   meant for sharing; use them only to work out the structure.
2. Write the pack:

```toml
id = "my-format"
schema_version = 1
name = "My format"

[detect]
extensions = ["xml"]
content = '<rootElement'            # a regex over the first 64 KiB

[xml.objects]
match = { has_attribute = "id" }      # which elements are objects
class = { from = "element_name" }
id = { from = "attribute", name = "id" }

# A generic element that names its class in a child:
[[xml.objects.class_overrides]]
element = "Container"
class = { from = "child_text", path = "attributes/type", strip_prefix = "x" }

[xml.path]
format = "{class}={id}"
separator = ","

[[xml.references]]
elements = ["*Ref"]                   # elements whose text is another object's path

[[highlighters]]
pattern = "DISABLED"
mode = "fixed"
background = "#5a2626"

# Rules every object must follow; see "Checks" in docs/packs.md.
[[checks]]
id = "cell-parent"
class = "Cell"
parent = ["Controller"]               # or required = [...], or attribute = ... with
severity = "error"                    # values, range, pattern or refers_back
```

3. To build on an existing pack, set `extends = "<its id>"` and add only what differs:
   references, highlighters, a `skill` for Claude.
4. Check it: `mlog packs check <dir> <sample files>` validates the TOML, regexes and checks,
   and says which samples it detects. Then `mlog objects <file> --pack <dir> --find '<Class>=*'`
   shows the paths it produces, `--at <offset>` the path at a byte offset, and
   `mlog check <file> --pack <dir>` runs the checks with examples. Plant a few problems in a
   fictional sample and confirm each check finds exactly those.
5. Add the folder in mlog (Settings > Packs > Add folder…) or to `MLOG_PACK_PATH`.

## Tips

- Unknown keys are errors, so typos are caught.
- The longest `extends` chain wins when several packs detect a file.
- Changing the rules rebuilds the object index on next open.
- For analyses rules can't express (statistics across objects, outliers, cross-object
  consistency), write a plugin: see the `mlog-plugin-authoring` skill.
