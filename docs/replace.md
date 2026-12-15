# Find and replace

File > Find and Replace… (Cmd+Option+F) changes text, or hides sensitive values, across a
whole file. It writes a new file by default. Changing the file itself needs a confirmation,
and isn't offered while the file is followed.

## Rules

- **Find** is a pattern in the search bar's modes: Regex, Fixed or Wildcard, and Aa to ignore
  case. It starts as the search bar's pattern.
- **Replace with** is the new text. In Regex mode, `$1` or `${name}` stands for a group and
  `$$` for a dollar sign. In the other modes the text goes in as it is.
- Each line is changed on its own, every match in it, like `sed -E 's/…/…/g'`. A pattern
  never matches across lines, and `^` and `$` are the start and end of a line.
- **Add Rule** adds another find and replace, up to 20. Each line goes through the rules in
  order, like `sed -e … -e …`, so a rule sees the text the rules above it made. **Up** moves
  a rule earlier and **×** removes it. Rules with nothing to find are skipped, and an invalid
  pattern is reported with its rule's number. On the command line, each `--rule PAT REP`
  adds one after PATTERN and REPLACEMENT.
- **Redact** replaces IP addresses, emails, MAC addresses or tokens (32 or more hex or base64
  characters, mixing letters and digits) with pseudonyms such as `<ip-1>`. The same value
  gets the same pseudonym throughout the file. They are numbered in file order, so the same
  file gives the same output. Redaction runs after the replacement, and either can be used
  alone. These are the same patterns as Claude's redaction.
- **Column**: when the file is shown as a table, the change can be limited to one column. The
  field is matched without its quotes, and quoted in the output when it was quoted or now
  holds a delimiter, quote or newline. The header row never changes.

## Preview, then write

**Preview** reads the whole file without writing anything. It shows how many lines change,
how many replacements and redactions there are, and the first 200 changes with the changed
part marked. **Write** writes the result to the path shown: `NAME.replaced.EXT` next to the
file, or another path from Choose…. **Open** opens it in a new tab.

The file is read in parts on several threads, and written in order to `OUTPUT.partial`. The
partial file becomes the output only when everything is written, so a cancelled or failed run
leaves nothing behind. Writing over the file itself works the same way: the new file takes
the old one's place, with its permissions, in one rename.

On a 10 GB log, a replacement with groups takes about 16 s (about 3.5 s without writing),
and its output is byte for byte the same as `sed -E`'s.

Pseudonyms need about 40 bytes of memory for each different value, however long the values
are. Redacting a file with tens of millions of different values takes a gigabyte or more.

Patterns are matched against the file's bytes. In a Latin-1 file, a pattern with characters
beyond ASCII won't match them.

## From the command line

```sh
mlog replace app.log 'Connection ([0-9]+) opened' 'conn $1 up'       # writes app.replaced.log
mlog replace app.log 'user' 'U' -F -i --dry-run --show 5               # count, show five changes
mlog replace app.log 'WARN' 'warn' --rule 'user=[a-z]+' 'user=*'        # two rules, in that order
mlog replace app.log --redact ip,email -o app.shared.log               # redact only
mlog replace hosts.csv 'east' 'west' --column region                   # one column of a table
mlog replace app.log 'secret=[^ ]+' 'secret=***' --in-place            # change the file itself
```

`--redact` takes `ip`, `email`, `mac`, `tokens` or `all`. An existing output needs `--force`.
The command never asks: writing over the input needs `--in-place`.
