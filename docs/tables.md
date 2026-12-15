# Tables

mlog shows CSV and TSV files as tables, and the objects of an XML file's class as a table
([below](#object-tables)). Files named `.csv`, `.tsv` or `.tab` (also before
`.gz`) open as tables when their first records split into more than one field. View > Table
View switches any file between table and text, and the table's Text View button goes back to
the text at the same line.

## How the file is read

mlog guesses three things from the start of the file, and the toolbar changes each of them:

- **Delimiter.** Comma, tab, semicolon or pipe: the one that gives most records the same number
  of fields. A name ending in `.tsv` or `.tab` means tab, and `.csv` means comma, unless the
  content says otherwise.
- **Header row.** The first record names the columns when its fields are distinct, aren't
  numbers, and differ from the rows below. Without a header the columns are named 1, 2, 3 and
  so on.
- **Quotes.** A field in double quotes may hold delimiters and newlines, and `""` inside it is
  one quote. A quote opens a field only at the field's start. A quoted field that would run on
  for more than 10,000 lines is taken to begin at a stray quote, which then counts as text.

## Columns and rows

- Drag a header's edge to resize its column.
- Right-click a header to hide, move or fit a column, to sort by it, or to filter to (or
  exclude) the current row's value in that column.
- The Columns menu shows and hides columns.
- Row Details (or Enter, or a double-click) shows every field of the current row.
- The gutter shows each row's number in the file, whatever the filter and order.
- Arrows, Page Up and Page Down, Home and End move the cursor. `m` marks the row, `[` and `]`
  go to the previous and next mark, and Cmd+C copies the row's visible cells.

The table and the text view share one position: a search result, mark, finding or Go to Line
moves the table to the row that holds that line, and moving in the table moves the text view.

## Filters

Type a filter in the Filter box and press Enter (or Apply). Clear shows every row again.

```text
status = DOWN and value > 500
region = east or region = west
comment contains "manual override"
site ~ ^SITE3
not (status = OK or status = DEGRADED)
timeout
"a.b"
#3 >= 2026-01-15T10:00
```

- **Column conditions** are a column, an operator and a value:

  | Operator | Passes when the cell |
  |---|---|
  | `=` (or `==`) | equals the value |
  | `!=` (or `<>`) | doesn't equal the value |
  | `<` `<=` `>` `>=` | is less or greater |
  | `contains` | holds the value, ignoring case |
  | `~` (or `=~`, `matches`) | matches the value as a regular expression |
  | `!~` | doesn't match it |

  A value that is a number compares as a number: `value > 500` passes 512.5 and fails 64, and
  a cell that isn't a number fails it. Other values compare as text, so ISO dates and times
  compare in time order. Spaces around a cell or a value don't count.
- **Columns** are named as in the header, ignoring case when no name matches exactly, or as
  `#N` for the N-th column. Put a name with spaces in quotes: `"unit name" = A1`.
- **Values** run to the next `and`, `or` or closing parenthesis, so `comment = pending review`
  works without quotes. Quotes keep `and` and `or` in a value: `note = "this or that"`.
  Inside quotes, `\"` is a quote and `\\` a backslash.
- **Other text** is a regular expression over the whole row (the record's text as written,
  quotes included): `timeout`, `(?i)down`, `SITE00[0-4]2`. Text in quotes is found exactly as
  written: `"a.b"` finds the three characters, not "a", any character, "b".
- **Combine** conditions with `and` (or `&&`), `or` (or `||`), `not` and parentheses. `and`
  binds tighter than `or`.

A filter reads the whole file on several threads: about 0.7 s for 2 GiB with the file in the
page cache. Mistakes are explained under the box, and the rows shown stay until the filter is
fixed.

## Sorting

Click a header to sort by it, again for descending order, and a third time for the file's
order. The column's menu does the same, and the × beside "sorted by" goes back to file order.

- Numbers sort as numbers when every value in the column is one. Otherwise values sort as
  text, by their first 64 bytes, ignoring ASCII case.
- Empty values come last in both directions, and equal values keep their file order.
- Up to 10,000,000 rows sort (about 12 bytes of memory a row, plus the values). Filter a larger
  table first.

The sort stays when the filter changes, and the cursor stays on its row when that row is still
shown.

## Column statistics

A column's menu (right-click its header) has **Column Statistics…**. It counts the column over
the rows shown, all of them or those that pass the filter:

- how many values are empty, how many are numbers, and how many are different;
- the minimum, maximum and mean of the numbers, or the first and last value in text order;
- the 50 most common values, with counts and shares. Click one to filter to it; right-click to
  exclude it.

The statistics follow the rows: a new filter counts again. The Column menu in the window moves
to another column. Values are compared as filters compare them, without surrounding spaces;
in an object table, a repeated attribute's values count as one value, joined with "; ".

Counting reads every row, on several threads: about a second for a column of a 2 GiB file or of
a million objects. Up to 500,000 different values are counted exactly. A column with more, such
as an id, is counted approximately: the number of different values becomes an estimate
(within about 2%), and the most common values still show, with counts that may be low. The
window says so when that happens.

## Object tables

Once an XML file's objects are indexed, View > Object Table shows one class's objects as rows:
the class of the object at the cursor (or of the next object, when the cursor isn't in one),
or another one from the Class menu (it lists every class with its count, and has a search
box).

Flat XML works too: a file of records with no ids, such as an XML log of `<event>` elements
or an export of `<row>` elements. Index objects finds the repeated element and names each
record by its position (`event=1`, `event=2`, …); see [packs.md](packs.md). A pack can name
the record elements with `element`.

- The first column is the object's path. The others are its attributes: those in its start
  tag, and the values of elements under it that hold only text, named by their path below the
  object (leaving out containers such as `attributes`, and those a pack lists in
  `attribute_containers`). An attribute that repeats shows its values joined with "; ".
- The columns come from objects spread over the class. An attribute that only rare objects
  have becomes a column when such an object comes on screen.
- Filters, sorting, Row Details, marks, and the shared position with the text view work as in
  CSV tables. Text in a filter (not a column condition) searches the object's own XML: its
  start tag and attributes, not its children. Moving in the table puts the text view on the
  object's start tag.

A filter or sort reads every object of the class, on several threads: about a second for a
million objects in the page cache.

## For Claude

With Claude enabled (`mlog setup claude`), the MCP tool `query_table` reads the same tables:
a CSV or TSV file, or with `class` an XML file's objects, with a filter in this language, a
sort, the columns wanted, and pages. `table_stats` gives the column statistics above for some
columns, or all of them in one pass, over the rows that pass a filter: a quick way to see which
settings vary across a class and which values are rare. Values are redacted as in the other
tools. The table and its last filter and sort are kept for the session, so later pages come at
once.

## From the command line

```sh
mlog table data.csv                     # the dialect, the row count, and the first 10 rows
mlog table data.csv 1000 20             # rows 1,000 to 1,019
mlog table data.tsv -d tab --no-header  # set the delimiter, and say there is no header
mlog table data.csv --where 'status = DOWN and value > 990' --sort value --desc
```

`--where` takes the same filters as the Filter box, and `--sort` a column name or `#N`. The
output gives the time each step took. For an XML file's objects, name a class:

```sh
mlog table inventory.xml --class Cell --where 'maxPower > 40 and operState = DISABLED' --sort maxPower --desc
```

`--stats` prints column statistics instead of rows: for the columns named (comma-separated),
or for every column, over the rows that pass `--where`. `--top N` sets how many common values
to print (5 by default).

```sh
mlog table data.csv --stats status,region --where 'value > 500'
mlog table inventory.xml --class Cell --stats --top 3
```
