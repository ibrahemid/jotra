# `jotra` verbs

The `jotra` command opens files (ADR-017) and answers questions about Jotra's
folder. This page is the record of the second half: the verbs, their output, and
the exit codes a script can rely on.

Implementation: `crates/jotra-cli/src/verbs.rs` and
`crates/jotra-cli/src/host_verbs.rs`; the command line is read by clap in
`crates/jotra-cli/src/args.rs`, so `jotra --help` lists every verb and
`jotra <verb> --help` prints its arguments.

## Where the answers come from

Each verb resolves the folder from the same sources in the same order the app
uses: `JOTRA_NOTES_DIR`, then `WRIT_NOTES_DIR`, then `[notes] root` in
`config.toml`, then the default folder. The default is `~/Jotra`, or `~/Writ`
when the data folder is `~/.writ`. With `JOTRA_DATA_DIR` or `WRIT_DATA_DIR` set,
it is `Writ` inside that folder when it exists, else `Jotra`.

It reads the index in the data folder: `JOTRA_DATA_DIR`, then `WRIT_DATA_DIR`,
then `~/.jotra` with `jotra.db`, or `~/.writ` with `writ.db` on a machine that
ran Writ. Inside a folder a variable names, the index is `jotra.db`, or
`writ.db` when only that one exists.

A source that names a relative folder is skipped and the next one is tried,
which is what the app does with the same config. The command creates nothing,
so a configured folder that is not there is still the folder named, and the
verb that needs it says it could not be read.

The index is opened read-only. The command runs no migration, writes no row and
creates no index database. Only the app builds the index, so on a machine where Jotra
has not run, `links`, `backlinks`, `properties`, `tags` and `search` exit 1 and
say to open Jotra once. Reading a WAL database does make SQLite create the `-shm`
and `-wal` companions when they are absent; no frame is written into either.

Link resolution is `jotra_core::notes::links` reached through `jotra-storage`, the
same policy the editor, the preview and the index itself use. Nothing in the CLI
re-implements it.

`open` and `today` open a window; no other verb does. `jotra <path>` opens a
file too.

`search`, `cat`, `ls`, `append`, `today` and `open` run on
`jotra_storage::note_host::NoteHostImpl`, the surface `jotra mcp` serves from
(ADR-032), so the command line and a connected program read and write a file
the same way. A file outside the notes folder is refused by these verbs with
exit 1, as it is for a connected program.

## The verbs

| Command | Answers |
|---|---|
| `jotra links <file> [--json]` | every link written in the file |
| `jotra backlinks <file> [--json]` | every link in another file that points at it |
| `jotra properties <file> [--json]` | the file's frontmatter properties |
| `jotra tags <file> [--json]` | the file's tags, with the line each is on |
| `jotra tags [--json]` | every tag in the folder, with a file count |
| `jotra search <query> [--limit N] [--json]` | files whose text matches, best match first (20 unless `--limit`) |
| `jotra cat <file> [--json]` | the file's text, as written |
| `jotra ls [<folder>] [--json]` | every file in the folder, or in one folder inside it |
| `jotra append <file> [-] [--json]` | adds piped stdin to the end of the file |
| `jotra today [--append [-]] [--no-open] [--json]` | opens today's file, creating it when the day has none |
| `jotra open <name>[:<line>] [--wait] [--json]` | opens a file in the folder by name, at a line |
| `jotra new [<name>] [-] [--json]` | creates a file, holding piped stdin when there is any, and prints its path |
| `jotra rename <file> <new-name> [--json]` | renames a file inside its folder |
| `jotra trash <file> [--json]` | moves a file to the trash and prints where it was |
| `jotra rewrite --instruction <text> [<file>] [-] [--json]` | prints the file's text, or piped stdin, rewritten by the model chosen in Jotra |
| `jotra mcp` | serves the folder to an MCP client over stdin and stdout |

A `<file>` is a path, absolute or relative to the current directory, or the
name of a file in the folder, with or without its extension. A name is looked
for as written, then with the configured extension (`[files] default_extension`),
then with `.md`. A read verb that finds none of those asks the index, and a
name two files answer to there is refused with both paths rather than resolved
to one.

A first argument that is one of the verb names runs the verb. A file of that
name is opened by spelling a path for it: `jotra ./links`.

## Opening, lines and `--wait`

`jotra <path>`, `jotra open` and `jotra today` open the file in Jotra. A path or a
name may end in `:<line>` or `:<line>:<column>` to open at that line:
`jotra Plan.md:12`. The suffix is read as a line only when no file carries the
whole argument as its name, so a file called `log:12` opens as written.

`--wait` returns once every file it opened has been closed in Jotra, which is
what an editor command has to do:

```
git config --global core.editor "jotra --wait"
```

Closing the tab ends the wait with exit 0, and so does quitting Jotra. A file a
sync provider has not downloaded yet is waited on while it downloads. Canceling
that download, closing one that failed, or choosing Cancel when Jotra asks about
the file's size ends the wait the same way.

A folder cannot be waited on (exit 2). A plain open goes through the operating
system's open-files path. An open carrying a line or a wait is written into
`<data dir>/open-requests/` for the running Jotra to take, starting it first
when it is not running; when nothing takes the request within 10 seconds (60
when the command had to start Jotra), it is withdrawn and the command exits 1.
ADR-017 records the channel.

`--no-open` on piped text saves it and prints its path without opening Jotra:
`make 2>&1 | jotra --no-open --title "build log"`. Piped text is read until
stdin closes, and stderr says it is waiting once 5 seconds pass. Given with a file path it is
exit 2. `today --no-open` prints the day's path without opening it.

`jotra rewrite` makes no network request. It leaves the text in
`<data dir>/rewrite-orders/` for the running Jotra, which makes the request when
Rewrite is on in Settings, Apps and prints nothing in the window. It changes no
file. With Jotra not running, Rewrite off, no model or key, or a host not yet
confirmed, it exits 1 and says which. The text and the answer are removed once
read; an answer nobody reads is removed after 30 seconds.

`jotra mcp` is started by the client, opens no port, and answers no tool call
until Connected programs is on in Settings, Apps and the client is approved
there. `jotra mcp --help` prints its usage. Started as `writ mcp`, the server
names itself `writ` and lists the tool `open_in_writ`, so a program registered
under that name keeps its approvals; under any other name it is `jotra` with
`open_in_jotra`. Both accept either tool name. A write to a file in the app's
notes folder keeps the text it replaced as a version, up to 2 MB, and each
write answers `version_kept`: false for a new file, a write that leaves the
file as it was, a replaced text over 2 MB, or a version the store could not
keep. With `JOTRA_NOTES_DIR` naming a folder outside it nothing is kept, and
the server's instructions and write tools say so.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | the verb ran |
| 1 | the file, the index or the operation was not there |
| 2 | the arguments could not be read |

Code 1 covers: no file of that name, a name two files answer to, a file the
index does not hold yet, an absent index, an index written under a different
schema version than this build reads, a file outside the notes folder, a file
over 2 MB for `cat` and `append`, a failed create, rename, trash or append, an
open Jotra did not take, and an open stdin that sends nothing for 5 seconds
without `-`. Code 2 prints what was wrong on stderr, with the usage or a Try: line. `append` and
`today --append` with nothing piped exit 2, as does `-` with nothing piped. The
file-opening path uses the same codes: two folders at once, a file and a folder
together, `--wait` on a folder, `--no-open` with a path, and `jotra -` with
nothing piped exit 2.

## Default output

One record per line on stdout, tab-separated, in the field order below. A tab or
a line break inside a field is replaced with a space so a record stays on one
line; `--json` carries the field as written. No header line, so the output pipes
into `cut` and `awk` directly.

| Verb | Fields |
|---|---|
| `links` | `line`, `col`, `kind`, `status`, `target`, `path` |
| `backlinks` | `from_path`, `from_name`, `kind`, `line`, `col`, `certainty`, `target`, `alias`, `context` |
| `properties` | `key`, `value` |
| `tags <file>` | `tag`, `line` |
| `tags` | `tag`, `notes` |
| `search` | `path`, `line`, `excerpt` |
| `ls` | `path`, `name`, `bytes` |
| `new`, `rename`, `trash`, `append`, `today`, `open` | the file's path, alone on the line |

`cat` prints the file's text and nothing else, and `rewrite` the rewritten text.
`rewrite --json` prints `{"text": ...}`.

For `links`, `path` holds the resolved file's path when `status` is `resolved`,
the candidate paths joined by `, ` when it is `ambiguous`, and nothing when it is
`unresolved`. A path containing `, ` is why the exact list is in `--json`.

Tags are printed as the index stores them, without the leading `#`.

For `properties`, `value` is printed as the JSON below, quotes and all, so a
string is told apart from a number and a multi-line value stays on one record.

### The line a name-only file earns

A file whose bytes are not on this machine is indexed by its name alone, so its
links, properties and tags are empty because nothing was read, not because there
are none. `links`, `properties` and `tags <file>` say so on stderr and still exit
0:

```
jotra: this file has no data on this machine, so nothing was read out of it
```

Under `--json` the line is not printed; the document's `indexed_by` field carries
it instead. `backlinks` never prints it: a file held by name alone still has
backlinks, because they are written in other files.

## `--json`

One JSON document per invocation, on one line, on stdout. Keys are snake_case.
Every list is a JSON array, never an object. A field with no value is `null`,
never an empty string.

The four read verbs carry `note` (the file's path as the index keys it) and
`indexed_by` (`"content"` or `"name"`).

### `jotra links <file> --json`

```json
{
  "note": "/Users/x/Jotra/One.md",
  "indexed_by": "content",
  "links": [
    {"target": "Two", "kind": "wikilink", "line": 10, "col": 4,
     "status": "resolved", "path": "/Users/x/Jotra/Two.md", "candidates": []},
    {"target": "Ghost", "kind": "wikilink", "line": 10, "col": 13,
     "status": "unresolved", "path": null, "candidates": []},
    {"target": "Dup", "kind": "markdown", "line": 11, "col": 0,
     "status": "ambiguous", "path": null,
     "candidates": ["/Users/x/Jotra/a/Dup.md", "/Users/x/Jotra/b/Dup.md"]}
  ]
}
```

`kind` is `wikilink` or `markdown`. `status` is `resolved`, `ambiguous` or
`unresolved`. `path` is set only when `status` is `resolved`; `candidates` is
non-empty only when it is `ambiguous`. `line` is 1-based, `col` is a 0-based
character offset in that line.

### `jotra backlinks <file> --json`

```json
{
  "note": "/Users/x/Jotra/One.md",
  "indexed_by": "content",
  "backlinks": [
    {"from_path": "/Users/x/Jotra/Two.md", "from_name": "Two",
     "kind": "wikilink", "line": 1, "col": 8, "certainty": "resolved",
     "target": "One", "alias": "the first", "context": "Back to [[One|the first]]."}
  ]
}
```

`certainty` is `resolved` or `ambiguous`, the same two words the app uses. A
link that resolved to a different file of the same name, and a link that
resolved to nothing, are backlinks of no file and appear in no list.

`alias` is a wikilink's `|alias` and is `null` for every markdown link, whose
label the parser does not keep. `context` is the sentence the link sits in, cut
from the text the index holds; it is empty when the index holds no text for the
linking file.

### `jotra properties <file> --json`

```json
{"note": "/Users/x/Jotra/One.md", "indexed_by": "content",
 "properties": [{"key": "title", "value": "One"}, {"key": "tags", "value": ["a", "b"]}]}
```

`value` is the property's value as JSON: a string, a number, a boolean, `null`
or an array, matching what the frontmatter held. A nested mapping is not reduced
to a JSON object; it arrives as the string of the block as written, line breaks
included. Properties are listed in the order they were written.

### `jotra tags <file> --json`

```json
{"note": "/Users/x/Jotra/One.md", "indexed_by": "content",
 "tags": [{"tag": "idea", "line": 8}, {"tag": "draft", "line": 8}]}
```

### `jotra tags --json`

```json
{"note": null, "notes_folder": "/Users/x/Jotra",
 "tags": [{"tag": "idea", "notes": 12}, {"tag": "draft", "notes": 3}]}
```

`note` is `null`, which is what tells the two `tags` documents apart. Tags are
ordered by file count descending, then by tag. `notes` counts files, not
mentions: a file tagged twice with one tag counts once.

`notes_folder` is the folder this invocation resolved, from `JOTRA_NOTES_DIR`,
then `WRIT_NOTES_DIR`, then the config, then the default. The tags come from the index, which
describes the folder the app last read. They are the same folder unless
`JOTRA_NOTES_DIR` points somewhere the app has never indexed, so read the field
as where this command was pointed rather than as where a tag was found.

### `jotra new --json`, `jotra trash --json`

```json
{"note": "/Users/x/Jotra/Ideas.md"}
```

### `jotra search --json`

```json
{"query": "launch",
 "hits": [{"path": "/Users/x/Jotra/Plan.txt", "name": "Plan.txt", "line": 1,
           "excerpt": "launch the site"}]}
```

`line` is 1-based and `null` when the match is in the file's name only.

### `jotra cat --json`

```json
{"note": "/Users/x/Jotra/Plan.txt", "bytes": 29,
 "hash": "<sha-256 of the file's bytes>", "text": "launch the site\n..."}
```

`text` is decoded from the file's own encoding (ADR-049); `hash` is of the
bytes on disk.

### `jotra ls --json`

```json
{"notes_folder": "/Users/x/Jotra",
 "notes": [{"path": "/Users/x/Jotra/Plan.txt", "name": "Plan.txt", "bytes": 29}]}
```

A `<folder>` is matched against each path relative to the notes folder, so
`jotra ls projects/` lists what is inside `projects`.

### `jotra append --json`

```json
{"note": "/Users/x/Jotra/Plan.txt", "bytes": 32,
 "hash": "<sha-256 of the file's bytes>", "changed": true, "version_kept": true}
```

`changed` is `false` when the piped text held nothing but blank space and
nothing was written. A name no file has is then not created: `note` is the
path it would have and `bytes` is 0. `version_kept` is whether the text the
append replaced was kept as a version, which happens only for a file in the
app's notes folder holding 2 MB or less; a new file has no earlier text to
keep.

### `jotra today --json`

```json
{"note": "/Users/x/Jotra/2026-10-15.txt", "created": false, "changed": true,
 "version_kept": true}
```

`created` is whether this run made the day's file; `changed` whether
`--append` added anything; `version_kept` whether the text it replaced was
kept as a version, as for `jotra append`.

### `jotra open --json`

```json
{"note": "/Users/x/Jotra/Plan.txt", "line": 12}
```

`line` is `null` when the name carried none. The document is printed once
Jotra has taken the file.

### `jotra rename --json`

```json
{"note": "/Users/x/Jotra/Renamed.md", "previous_path": "/Users/x/Jotra/Ideas.md"}
```

## What the writing verbs do and do not do

`append` reads piped stdin, takes off blank lines before the text and blank
space after it, and adds the rest to the end of the file on lines of its own,
in the line ending most of the file's lines use and in the file's encoding
(`jotra_core::capture`, the rule quick capture follows). A character the
encoding has no bytes for refuses the append with exit 1. The write goes
through the guard against the bytes the append read and is tried again when
the file changed in between; before it lands, the app's version store keeps
what the file held, so Revert To in Jotra can put it back. A file outside the
app's notes folder keeps no version, as in the app. A bare name no file has yet
is created in the notes folder holding the text. `today --append` does the same
to the day's file, `<yyyy-mm-dd>.<ext>`, found and minted by the rule the
window's Today's File uses. Blank text adds nothing: `append` then creates no
file, and `today` still makes the day's file.

`new` with piped stdin creates the file holding the text as piped.

`new`, `append` and `today --append` write nothing before stdin is read to its
end. A stdin that is closed or empty is read at once. On an open stdin the
first byte has 5 seconds to come; once it has, the rest is read however long it
takes. When nothing comes in 5 seconds, the command exits 1 with nothing
written and stderr names the two ways out: pass `-` to wait for slow input, or
close stdin. With `-` there is no limit: the command waits for stdin to close,
and stderr says it is waiting once 5 seconds pass. Verbs that take no piped
text never read stdin. A failed read exits 1 with nothing written.

`new` with no name mints the name the window's New File mints,
`jotra-<yymmdd>-<hhmm>` in local time (`jotra_core::notes::minted_stem`). A name
you give goes through the app's sanitiser (`jotra_core::notes::note_file_stem`),
and one that sanitises to nothing is named for today's date. Either way the name
is deduped against the folder with a hyphenated counter, so a second file in the
same minute is `jotra-260921-0748-2` (`dedupe_file_name`). A name ending in
`.md`, `.markdown`, `.txt` or `.text` sets the extension, so `jotra new
Groceries.md` makes a Markdown file whatever the config says
(`jotra_core::notes::explicit_extension`); otherwise the extension is the
configured one, `[files] default_extension`, `txt` or `md`. Without piped text
the file is created empty. `new` needs no index.

`rename` and `trash` go through `jotra_storage::note_ops`, the same functions the
app's menu items call. Neither passes a stamp: the stamp exists to keep the app
from reading its own write back as somebody else's, and from another process
there is nothing to suppress. The app's watcher sees a rename from the command
line as the outside change it is.

Neither updates the index. The app picks the change up through its watcher while
it is running, and through its next pass over the folder otherwise, so a read
verb run in between can name a file that has moved.

`rename` does not rewrite links that name the file by its old name. The usage
text says so too, so nobody learns it from a broken link. Rewriting them is the
app's, and the command line gains the option once the app has it.

The new name goes through `jotra_core::notes::rename_stem`, the function the
app's rename runs. The file's own extension comes off a name that ends in it, so
`rename Draft "Foo.md"` on `Draft.md` gives `Foo.md` and not `Foo.md.md`. A new
name ending in `.md`, `.markdown`, `.txt` or `.text` sets the file's format, so
`rename Draft "Foo.md"` on `Draft.txt` gives `Foo.md`; any other name keeps the
file's extension. The characters no filename may carry on any platform
(`/ \ < > : " | ? *` and control characters) become spaces, on every platform,
so a name minted here is one the app would mint and one that survives a sync
onto another machine. What comes back is a name and never a path: an absolute
new name or one carrying `..` loses the separators that would take the file out
of its folder, and a name that survives to nothing is refused with
`That name is empty.` and exit 1.
