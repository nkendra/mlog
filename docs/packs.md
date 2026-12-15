# Packs

A pack tells mlog about one file format: how to recognise it, which XML elements are objects
and how to name them, which elements hold references, and which lines to colour. Packs are
plain TOML, kept in their own repos, so domain knowledge stays out of mlog (see
`architecture.md` section 8 for how packs fit with skills and plugins).

`testdata/packs/example-inventory` is a complete example for the fictional inventory XML that
`mlog-gen xml` writes. The generic 3GPP Bulk CM pack lives in `nkendra/mlog-3gpp`.

## Where mlog looks

A pack is a folder holding `mlog-pack.toml`. mlog looks for those folders, up to four levels
deep, in:

1. the folders in `[packs] paths` in `settings.toml` (`~` means the home folder);
2. the folders in `MLOG_PACK_PATH` (separated by `:`, or `;` on Windows);
3. `packs` in mlog's config folder (on macOS `~/Library/Application Support/mlog/packs`).

Folders whose names start with `.` are skipped. If two packs have the same id, the first one
found wins and the other is reported as a problem. Settings (Cmd+,) lists the folders, the packs
found and any problems, has Add folder… and Remove, and Look again rescans after a change.

```sh
mlog packs list                         # the folders, the packs found, and problems
mlog packs check DIR [SAMPLE...]        # check a pack, and whether it detects each sample
```

`mlog packs add`, `update` and `init` aren't written yet. Until then, add a folder in Settings or
in `settings.toml`, and use git to update it.

## Which pack a file gets

When a file opens, every pack whose `[detect]` rules accept it is a candidate: its name ends
with one of the `extensions` (if any are given) and its first 64 KiB match `content` (if
given). The candidate with the longest `extends` chain wins, so a vendor pack beats the
generic pack it builds on. Among equals, the first pack found wins.

## Format

```toml
id = "example-inventory"          # required, and unique among your packs
schema_version = 1                # required; this mlog reads version 1
name = "Example inventory"        # shown in the UI
description = "..."
extends = "other-pack-id"         # optional: inherit that pack's rules (below)
min_mlog_version = "0.2.0"        # optional; not checked yet
skill = "skill-name"              # optional: a Claude Code skill for these files (M7)
attribute_containers = ["wrap*"]  # optional: elements left out of attribute names (below)

[detect]
extensions = ["xml", "xml.gz"]    # file name endings, case ignored; empty means any
content = '<inventory xmlns="urn:example:inventory"'   # a regex over the first 64 KiB

[xml.objects]
match = { has_attribute = "id" }  # or a list: ["id", "name"]; element = ["event"] for records
class = { from = "element_name" } # the element's name, without its namespace prefix
id = { from = "attribute", name = "id" }   # the first of these attributes it has

[[xml.objects.class_overrides]]   # elements whose class comes from a descendant's text
element = "Container"
class = { from = "child_text", path = "type", strip_prefix = "x" }

[xml.path]
format = "{class}={id}"           # one path component
separator = ","                   # between components

[[xml.references]]
elements = ["*Ref", "reservedBy"] # elements whose text is another object's path

[[highlighters]]                  # line colours, as in View > Highlighters
pattern = "<operState>DISABLED</operState>"
mode = "fixed"                    # regex (default), wildcard or fixed
ignore_case = false
foreground = "#ffffff"            # either colour may be left out
background = "#5a2626"
```

Unknown keys are errors, so a typo is reported rather than ignored (except within
`[[highlighters]]`, which share their format with `settings.toml`). A pack with no `[detect]`
rules at all is never chosen for a file, but others can extend it.

### Objects

- **Which elements.** An element is an object if it has any of the `has_attribute` attributes,
  or if its local name is in `element` (records such as each `<event>` of a log, which have no
  id). An `element` object with no id attribute is named by its position among the objects of
  its class directly below its parent object (or at the top of the file): `event=1`,
  `event=2`, and so on. Give `has_attribute`, `element` or both.
- **Without a pack** (or a pack without `[xml]`), elements with an `id` or `name` attribute are
  objects. If the first 256 KiB of the file has no such attribute, the element that repeats
  nearest the top (each `<row>` of an export, each `<event>` of a log, even without a root
  element) becomes `element`, so the file still has records for a table.
- **Class.** The element's local name (`xn:MeContext` gives `MeContext`), unless a class
  override applies.
- **Id.** The value of the first `id.name` attribute the element has; the default is the
  `has_attribute` list.
- **Class overrides.** For a generic element that says what it is in a child, such as
  `<Container><type>Cell</type>…`. `path` lists element names from the object down, joined by
  `/` and without namespace prefixes (`attributes/kind`). The text found there, trimmed,
  becomes the class, with `strip_prefix` removed if present. If the text never appears, the
  element's own name is kept.
- **Path.** Each object's path is its ancestors' components and its own, joined by `separator`.
  With `format = "{class}={id}"` and `separator = ","` that is
  `Region=R1,Site=SITE0001,Equipment=EQ1`, the 3GPP distinguished name style.

### Path patterns

Find Objects (Cmd+Shift+F) and `mlog objects FILE --find PATTERN` take a pattern made of
components joined by the separator:

- `*` matches any run of characters within one component, and `?` one character.
- A component that is just `**` matches any number of components, including none.
- Without "From top" (`--anchored`), a pattern matches the end of a path, so `Cell=*` finds
  every cell.
- When the format is `{class}<literal>{id}`, the class and id parts are matched separately, and
  a class written with a prefix that a class override strips also matches (`xKind=1` finds
  `Kind=1`).

### References

When the cursor line is `<name>path</name>` and `name` matches one of the `elements` patterns
(`*` is a wildcard), the bar above the main view looks the path up at once. It offers "Go to
reference" if the target exists, and shows "Reference target missing" if it doesn't. A path that
isn't found exactly is tried as the end of a path, for references that leave out the top.

"Find References" searches the file for the current object's path. It finds the path where it
ends a value, so references to the object's children don't count. A stripped class prefix is
optional in the search too.

### `extends`

A pack with `extends = "base-id"` gets the base pack's `[xml]` rules if it has none of its own,
and its `[detect]` rules if it has neither `extensions` nor `content`. Its highlighters come
after the base pack's, and so do its checks; a check with the same `id` as one of the base
pack's replaces it. Chains work; a cycle or a missing base is reported, and the pack is skipped.

### Highlighters

A pack's highlighters apply to the files it is chosen for, after the user's own highlighters, so
the user's rules win where both match a line.

### Checks

`[[checks]]` are rules a file's objects must follow. They sit at the top level, not under
`[xml]`, so changing a check doesn't rebuild the object index. Each check has an `id`, the
`class` (or list of classes) it applies to, an optional `title` shown with its results, an
optional `severity` (`info`, `warning`, the default, or `error`), and one test:

```toml
[[checks]]
id = "cell-parent"
title = "Cells must be inside a controller"
class = "Cell"
parent = ["Controller"]           # classes an object's parent may have
severity = "error"

[[checks]]
id = "cell-required"
class = "Cell"
required = ["cellId", "carrierRef"]   # attributes every object must have

[[checks]]
id = "cell-bandwidth"
class = "Cell"
attribute = "bandwidth"
values = ["20", "40", "60", "100"]    # or range = [0, 60], or pattern = "[A-Z]+[0-9]*"

[[checks]]
id = "carrier-reserved-by"
class = "Carrier"
attribute = "reservedBy"              # a reference...
refers_back = "carrierRef"            # ...to an object whose carrierRef names this carrier
```

- **Attributes** are an object's own XML up to its first child object: the XML attributes of
  its start tag, and elements that hold only text, named by their path below the object with
  `attributes` containers left out (`timers.keepAlive`). An attribute can repeat; each value is
  tested. A format that wraps attributes in more elements lists them in
  `attribute_containers` (`*` patterns; a pack inherits its parent's): with `["wrap*"]`,
  `<attributes><wrapCell><power>` is `power`. An element that holds text keeps its name even
  if it matches. The same names are used by `profile_class` and by plugins' `mo.table`.
- `values`, `range` and `pattern` test `attribute` where the object has it; use `required` to
  insist on it. `pattern` must match the whole value. `range` is inclusive, and a value that
  isn't a number fails it.
- `parent` skips objects at the top, which have no parent.
- `refers_back` skips references to objects that aren't in the file; the built-in
  `missing-references` check reports those.
- A check for a class the file doesn't have is noted, not an error. So is a value check whose
  attribute no object of its class has: it checked nothing, and the name is probably wrong for
  the file (`profile_class` shows the names mlog sees).

mlog also runs three built-in checks on every XML file: `xml-errors` (end tags that don't match
and elements never closed, found while indexing), `duplicate-paths` (objects that share a path)
and, when the pack has `[[xml.references]]`, `missing-references` (references whose target isn't
in the file, also tried without a prefix the file doesn't hold, as above).

Run checks with `mlog check FILE`, with View > Run Checks, or from Claude Code with the
`run_checks` tool. A 2 GiB file with five checks takes about 6 seconds once its objects are
indexed; memory stays small.

### Plugins and tools

`[[plugins]]` declare programs that analyze a file through mlog's indexes and report findings,
each with its `[[plugins.analyzers]]`; `[[tools]]` declare commands run on the current file,
whose output mlog shows; `[[decoders]]` declare commands that turn a binary format into text.
All run in the pack's folder, only once the user trusts them. See `plugins.md`.

## Index files

The object index is saved in mlog's cache folder (on macOS `~/Library/Caches/mlog/objects`),
under a name made from the file's path and the rules. It is rebuilt when the file's length or
modification time changes, or when the rules change. It takes 4 to 5% of the file's size. The
first run of checks adds a table of path hashes next to it, 12 bytes per object. An
index for a file that no longer exists isn't removed yet; delete the folder to reclaim the
space.
