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

[detect]
extensions = ["xml", "xml.gz"]    # file name endings, case ignored; empty means any
content = '<inventory xmlns="urn:example:inventory"'   # a regex over the first 64 KiB

[xml.objects]
match = { has_attribute = "id" }  # or a list: ["id", "name"]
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

- **Which elements.** An element is an object if it has any of the `has_attribute` attributes.
  Without a pack, or a pack without `[xml]`, the default is `["id", "name"]`.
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
after the base pack's. Chains work; a cycle or a missing base is reported, and the pack is
skipped.

### Highlighters

A pack's highlighters apply to the files it is chosen for, after the user's own highlighters, so
the user's rules win where both match a line.

## Index files

The object index is saved in mlog's cache folder (on macOS `~/Library/Caches/mlog/objects`),
under a name made from the file's path and the rules. It is rebuilt when the file's length or
modification time changes, or when the rules change. It takes 4 to 5% of the file's size. An
index for a file that no longer exists isn't removed yet; delete the folder to reclaim the
space.
