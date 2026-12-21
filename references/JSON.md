# greeg JSON output

greeg writes JSON Lines in two dialects:

| Flag | Dialect | For |
|---|---|---|
| `--json=greeg`, and bare `--json` for searches and verbs | greeg's own records, schema 2 (this page) | agents and tools that read greeg |
| `--json=rg` | ripgrep's records, nothing else; no file size limit unless `--max-filesize` is given | tools written for `rg --json` |

`--json=rg` is described under [JSON output](ARCHITECTURE.md#json-output).
`--json=legacy`, greeg's records through 0.10, was removed in 0.12.1: it exits
2 and names `--json` as its replacement.

## Migrating from bare `--json`

Bare `--json` names no dialect, so its meaning changes:

| Release | Bare `--json` | `--json=legacy` |
|---|---|---|
| 0.10 | `legacy`; on a terminal, stderr says it will change | available |
| 0.11 | `greeg` | available; on a terminal, stderr says it goes in 0.12 |
| 0.12.0 | `greeg` | still available, by mistake |
| 0.12.1 | `greeg` | removed: exit 2, naming `--json` |

Name a dialect so the release does not choose for you: `--json=greeg` and
`--json=rg` stay. Commands with a JSON
report of their own, such as `greeg stats --json`, keep it under bare
`--json`.

From `legacy` to `greeg`:
- Read the header first; `command` says which records follow.
- A search's `match` records no longer carry the path: take it from the
  `begin` before them. `line_number` is `line`, `absolute_offset` is
  `byte_offset` (check `begin.coordinates`), `lines` is `text` without its
  terminator, and `submatches` are `[start, end]` pairs.
- `end` and `summary` records are gone; `begin.matched_lines` and the footer
  hold the counts. `hits_total`, `hits_shown`, `rung` and `source` are in the
  footer's `outcome` (`total`, `shown`, `rung`, `source`).
- `def` and `impl` records are `{"type", "data"}` like the rest, and every
  path is `{"text"}` or `{"bytes"}`.
- `impact`'s `will_break` and `may_break` are `likely` and `possible`.

## Schema 2 (`--json=greeg`)

Every line is one record, `{"type": …, "data": {…}}`. The first record names
the schema and the command:

```json
{"type":"greeg","data":{"schema":2,"dialect":"greeg","command":"search","version":"0.14.1"}}
```

`command` is `search` (also for stdin) or the verb: `def`, `refs`, `callers`,
`impls`, `impact`, `show`, `outline`, `map`, `find`. Other commands, such as `stats`
and `index`, refuse `--json=greeg` (exit 2).

The last record is a `footer` with an `outcome`. A run that fails before it
answers writes nothing to stdout and exits 2. The exception is `map` or `find` while the
index it needs is rebuilt, or cannot be built for now (`"reason":"build-failed"`,
while a failed build backs off), or cannot be checked (`"reason":"unreadable"`,
when part of the tree cannot be read), or cannot be published to (`"reason":"read-only"`,
when the index directory or its current generation directory cannot be written; `greeg doctor` shows it): its footer then holds only
`"outcome":{"exit":2,"rebuilding":{"reason":…,"estimate_ms":…}}`.

**Compatibility.** A new record type or field keeps the schema number;
consumers should ignore what they do not know. Removing or renaming a field
or a record type, or changing a field's meaning, bumps it. A new
`truncated_by` value keeps it too; read an unknown one as "not complete".
`"cap"` is such a value: a depth-2 `callers` answer that left names out used
to say `complete: true` in error. An index answer under `--fresh none` now
says `complete: false` with `truncated_by` null, and `fresh` is never `ttl`
any more.

**From schema 1** (greeg 0.10): only the `impact` record changed. Its
`will_break` and `may_break` became `likely` and `possible`, graded by import
evidence rather than syntax alone, and it gained `import_graph`. Every other
record is as in schema 1.

### Text

Paths and file content are a `Text`: `{"text": "…"}` when the bytes are
UTF-8, otherwise `{"bytes": "<base64>"}`, so the exact bytes always come back.
Paths are relative to the root.

Identifiers and summaries are plain strings: symbol `name`, `container`,
`symbol`, `signature`, `doc`, `imports`, `hints`, and the directory and
language names in `facets`. They come from the symbol index and display
text, which hold UTF-8 (a byte that is not UTF-8 shows as U+FFFD).

Scores, ranks and `elapsed_ms` are rounded to three decimals.

### Outcome

Every footer has `outcome`:

| Field | Meaning |
|---|---|
| `exit` | the exit status of the run: 0, 1 when nothing exact was found, or 2 when a path could not be read |
| `exact` | the query matched as given (`rung` is `exact`) |
| `rung` | `exact`, or the relaxed rung that answered |
| `total` | eligible results: matched lines for a search, entries for a verb (for `impact`, referring files plus callers) |
| `shown` | results the answer shows |
| `complete` | `shown` is all of `total` and no fixed limit left names out; false when the budget or `--max-bytes` left results out, when `--fresh none` answered from the index without checking the tree, when `callers --depth 2` (also run by `impact NAME`) leaves names out under its fixed limit (12 callers expanded, 12 names each), when a file could not be opened or read or a directory could not be listed (`skipped_unreadable` in the footer is above 0), or, for `show`, when it clipped a body |
| `truncated_by` | `"bytes"` when `--max-bytes` cut the answer, `"budget"` when it is otherwise not complete (null when only `--fresh none` made it not complete, since nothing was cut), `"cap"` when only that depth-2 limit left names out, else null |
| `source` | `index`, `index (phase 1)` or `scan`; `parse` or `regex` for a file `outline` read itself; `text` for `show` read from the file, or whose locations were not all read one way |
| `fresh` | the freshness check an index answer ran (`stat`, `fsevents`, `none`; for `show`, the weakest of its locations), empty when files were read directly (a scan, or `show` and `outline` without the index) |
| `deferred` | files changed since the index was published, read from disk |

When files that match the name have no grammar, the footer can carry
`no_grammar`: `{"files": N, "languages": ["go", …]}`, the count and the
extensions, lowercase and sorted. Only files whose extension names a
programming language (`.go`, `.java`, …) count; files without an extension
and other text files such as `.md` do not. `refs` without `--kind` carries
the field whenever there are such files. `def`, `callers`, `impls` and
`refs --kind` carry it only when they found nothing. The field is left out
when there are none. It does not change `outcome`: the answer is as complete as it
was. `outline` of such a file answers with no symbols and `no_grammar` for its
one file, from the index and from a scan.

`show`, `outline` and `map` answer a location, a file or a directory: they
exit 0 whenever they answer, even with nothing to show.

### Budget

A non-zero `--budget` bounds the estimated tokens of the JSON as written, not
of the text answer: JSON shows fewer results than text at the same budget. A
search is shaped to a budget whose JSON fits; a verb lists the rows that fit.
Below the smallest answer (header, counts and footer), that answer is written
anyway. `outcome.complete` says whether results were left out. `--budget 0`,
`-l`, `-c` and searches of piped input are never budgeted: they write every
result, as ripgrep does.

`outcome` counts a verb's results. The definitions `refs` and `impact` list
beside them are context: `definitions_total` says how many there are.

`--max-bytes N` bounds the JSON's bytes too (`0`, the default, sets no bound): the
answer is fitted to the budget, then cut so its records fit in N bytes, with
`"truncated_by": "bytes"` and a `--max-bytes` hint. Records are never split.
When even the smallest answer is larger, nothing is written and greeg exits `2`.

### Search

**`facets`** (ranked layouts only, before the files): `total`, `files`,
`by_kind`, `by_dir`, `by_lang`, `by_flag` (`[name, count]` pairs),
`definitions_total`, `demoted_definitions`, and `imported_by` (`Text` paths).

**`begin`**, one per file, before its lines:

| Field | Meaning |
|---|---|
| `path` | `Text` |
| `encoding` | `utf-8`, `utf-8-bom`, `utf-16le` or `utf-16be` |
| `coordinates` | `bytes`: offsets index the file's bytes, a UTF-8 BOM included. `decoded`: they index the UTF-8 decoded from UTF-16, without its BOM |
| `file_flags` | `test`, `vendored`, `generated`, … |
| `matched_lines` | matched lines in the file, shown or not |
| `binary_offset` | only when a NUL byte past the first 64 KiB (counted after a UTF-8 BOM) ended the search at the start of its line: the NUL's offset ([binary files](ARCHITECTURE.md#binary-files)) |

Then the file's lines in line order. They belong to the file of the
`begin` before them.

**`match`**: `line` (1-based), `byte_offset` (start of the line, in the file's
coordinates), `text` (`Text`, the line without its `\n` or `\r\n`),
`submatches` (`[start, end]` byte ranges within `text`), `kind` (`def`,
`call`, `type`, …), `symbol` (`{name, kind, container}` of the enclosing
definition, or null), `score`, `clipped`.

**`context`** (with `-A`, `-B`, `-C`): `line`, `byte_offset`, `text`.

**`file`** (with `-l` or `-c`, in place of `begin` and lines): `path`,
`count` (matched lines) under `-c`, and `binary_offset` as in `begin`.

**`footer`**: `files_shown`, `files_total`, `demoted_files`, `demoted_hits`,
`skipped_binary`, `binary_tails` (files whose search a later NUL ended; only
when non-zero), `skipped_huge`, `skipped_unreadable` (files that could not be
opened or read and directories that could not be listed), `rung_names` (the names a relaxed rung
used), `ignored_only` (`[files, hits]` found only in ignored or hidden files,
or null), `ignored_partial` (those counts are a lower bound), `est_tokens`, `elapsed_ms`, `hints`, `related` (`[name, count]` longer
identifiers), `layout`, `outcome`. In a budgeted answer `est_tokens` is the
JSON's own estimate, with timings counted at a fixed width: the clock cannot
change which records fit or the estimate (the timings written still vary);
unbudgeted answers (`-l`, `-c`, `--budget 0`) keep the text's estimate.

### Verbs

**`def`** records (`def`, and the definitions `refs` found): `path`, `line`,
`kind`, `name`, `container`, `signature`, `doc`, `flags` (`exported`, `test`,
`generated`, `vendored`), `supertypes`, `score`, `reach`, `start` and `end`
(byte offsets of the definition). Footer: `name`, `suggestions` (near names
when nothing matched, cut to the budget), `suggestions_total`, `elapsed_ms`,
`outcome`, `skipped_huge`.

**`impl`** records (`impls`): a `def` record's fields plus `confidence`
(`high` for a direct implementation, `low` for a type-position use). Footer:
`name`, `direct`, `extras`, `elapsed_ms`, `outcome`, `skipped_huge`.

**`ref`** records (`refs`, after its `def` records): `kind`, `path`, `line`,
`text` (`Text`), `symbol` (enclosing definition), `file_flags`, `score`.
Footer: `name`, `definitions_total` (at least three of them are listed when
there are; more as the budget allows), `files_total`, `by_kind`, `resolved`,
`classified`, `elapsed_ms`, `outcome`, `skipped_huge`.

**`caller`** records (`callers`): `path`, `symbol`, `kind`, `def_line`, `count`,
`lines`, `file_flags`, `called_by`. Footer: `name`, `call_sites`, `files`,
`elapsed_ms`, `outcome`, `skipped_huge`.

**`impact`**, one record: `name`, `definitions` (`def` records' fields), the
files that use the name in three groups, `import_graph`, and `callers`
(`caller` records' fields, matched by name; cut to the budget, as
`outcome.shown` counts).
- `likely`: a call, type use or import, in a source file that is a
  definition's file, imports one, or imports a module that does;
- `possible`: any other use in source;
- `review`: tests, demoted files, files without a grammar, comments and
  strings.

Each file has `path`, `hits`, `kinds`, `file_flags` and `sample` (`[line,
Text]`). `import_graph` is false when the answer had no import graph (a scan, or
an index without symbols): `likely` is then empty. The budget cuts the groups
and `definitions` as text cuts them. Footer: `name`, `definitions_total`,
`files`, `callers_total`, `total_hits`, `elapsed_ms`, `outcome`,
`skipped_unreadable`.

**`impact --diff`**: a **`file`** record per changed file (`path`, `status`:
added, modified, deleted, renamed or untracked, `old_path`, `binary`,
`parsed`), then a **`change`** record per changed definition: `path`,
`kind`, `name`, `parents`, `line`, `change` (added, removed, renamed,
signature, body), `from` (a renamed definition's old name),
`signature_old`, `signature_new`, `searched`, `uses_total`, `use_files`,
`edited` (uses on the changed lines, left out), `uses`,
`other_definitions` (`[path, line, kind]`), `other_definitions_total` and
`uses_as_for` (`[path, line]` of the change whose record lists the same
old name's uses). A removed or renamed function, macro or type also lists
the uses where its name appears as a value (a callback argument, a list
element, `isinstance(x, T)`): kind `ident`, `direct: true`. A binding of
the name (`let x`, `for x in`, `as x`, `x = 0`, a parameter) declares a
local and is not counted. Each use has `path`, `line`, `kind`, `direct`
(the change breaks or may break it), `text`, `container` and
`file_flags`. The budget cuts the uses, a few at a time from every change.
Footer: `base`, `commit`, `merge_base`, `staged_only`, `files`,
`definitions`, `unsearched`, `elapsed_ms`, `outcome` (`total` counts
changed files and uses), `skipped_unreadable`.

**`show`** records: `path`, `line` (as asked), `symbol` (the enclosing
definition or null), `start_line`, `end_line`, `shown_to`, `clipped`, `text`
(`Text`, the lines joined by `\n`). Footer: `elapsed_ms`, `outcome`.

**`symbol`** records (`outline`): `name`, `kind`, `line`, `start`, `end`,
`container`, `depth`, `flags`. Footer: `path`, `imports`, `parse_errors`,
`elapsed_ms`, `outcome`, `skipped_huge`.

`skipped_huge` in the footers of `def`, `impl`, `ref`, `caller` and `symbol`
records counts the files over `--max-filesize` (4 MiB by default) that the
verb did not read. The key is left out when it is 0. Raise `--max-filesize`
to read them: `def`, `refs`, `callers` and `outline` then give the same
answer from the index and from a scan. `impls` still skips such files as
implementors, in both backends. `outline` of a file over the limit lists no
symbols and reports `skipped_huge` 1.

`skipped_unreadable` in the same footers and in those of `impact` and
`impact --diff` counts the files a verb could not open or read and the
directories it could not list. `impact --diff` counts each path once across the
searches for all its changed definitions. The key is left out when it is 0;
when it is above 0, the `outcome` is not `complete` and its `exit` is 2.

**`dir`** and **`file`** records (`map`): `dir` has `path`, `files`,
`symbols`, `rank`; `file` has `path`, `rank`, `symbols`, `imported_by`,
`by_kind`, `top` (`[kind, name]`), `file_flags`. Footer: `dir`, `files_total`,
`symbols_total`, `dirs_total`, `graph_changes`, `elapsed_ms`, `outcome`.

**`file`** records (`find`), best first: `path`, `score`, `terms` (the
question's pieces the file holds), `defs` (`[kind, name, line]`, at most
three), `file_flags`. Footer: `terms` (every piece searched for), `unknown`
(pieces no selected file holds), `files_total` (files holding any piece),
`elapsed_ms`, `outcome`.

## Capabilities

`greeg --capabilities` prints one record, `{"type":"capabilities","data":…}`,
so an adapter can check what the binary on PATH supports before it relies on a
flag. Its `schema` (1) is versioned apart from the answers'. It takes no
other argument (exit 2), reads no index and records nothing.

| Field | Meaning |
|---|---|
| `version`, `index_format` | the build and the index format it reads and writes |
| `json` | `dialects`, `greeg_schema`, and what bare `--json` means (`bare`) |
| `global` | long flags every search and command accepts (`--budget`, `--json`, `--max-bytes`, …) |
| `search` | `args` (positional names) and `flags` (its own long flags) of a search |
| `commands` | the same for each command, with nested `commands` (`hook claude`, `stats replay`, …); a flag is listed once, by the command that declares it, and its subcommands accept it too (`stats --since`) |
| `budget` | `levels`, the `default` in effect and its `source` (`env`, `config`, `default`), `max_bytes` |
| `matching`, `fresh` | matching policies; freshness modes, and whether `fsevents` is native (macOS) or falls back to `stat` |
| `languages` | `builtin` languages with full syntax support; `extra` runtime languages with `name`, `extensions` and `ready` (grammar and tags query load) |
| `agents` | `greeg hook` targets |

Commands and flags come from greeg's argument parser, so every one listed
parses. A run can still refuse a combination, or a flag a command has no use
for (`--json=rg` with a command, for one). Hidden compatibility flags are left
out. New
fields do not change `schema`.

## Explain

`--explain` on a search or a symbol verb adds one `explain` record before the
footer, in `--json=greeg` (text writes the same as
`explain:` lines on stderr). It says what the answer was built from and changes
nothing else: the other records, the budget fit and the byte ceiling are as
without it, and it is not counted in either. Under `--max-bytes` the record
goes to stderr, so stdout keeps its ceiling. Statistics do not record it.
`--json=rg` and the other commands (`index`, `stats`, …) refuse it (exit 2).

A search's record:

| Field | Meaning |
|---|---|
| `source` | as the outcome's |
| `index_skipped` | why the index did not answer, or null: `not used` (`--no-index`), `ignored or hidden files asked for`, a rebuild reason (`no-index`, `derivation`, `threshold`, `corrupt`, …), `an unindexed file named src/x.rs` (or directory), `a path outside the index root or not resolvable: PATH`, `files the index skipped`, `no cache directory: HOME is unset or empty` (no `--index-dir`, `GREEG_INDEX_DIR`, `XDG_CACHE_HOME` on Linux or `HOME`), `error`, … |
| `fresh` | index answers: `method`, `ms`, `changed`, `deferred` |
| `plan` | index answers: the candidate plan (words and trigram hashes) |
| `rung` | the rung that matched |
| `candidates` | `walked`, `candidates` (index), `searched`, `matched_files`, `hits_before_kind`, `hits` |
| `filters` | `kinds`, `excluded` (`--no-tests` …), `globs`, `types`, `types_not`, `demoted` with `demoted_files`/`demoted_hits`, `skipped_binary`, `binary_tails`, `skipped_huge`, `ignored_only` |
| `ranking` | `terms` and, for the first ten shown hits, `path`, `line`, `kind`, `score`, `kind_weight`, `exact_boost`, `prior` (location, `--near` and PageRank); `score` is the product of the terms |
| `parse_errors` | index answers: matched files parsed with errors or by the regex fallback |

The plan holds the query's words; the record goes only to the caller.

A symbol verb's record (`def`, `refs`, `callers`, `impls`, `impact`,
`outline`, `show`, `map`):

| Field | Meaning |
|---|---|
| `verb` | the command |
| `source`, `rung`, `total`, `shown`, `truncated_by` | as the outcome's |
| `fresh` | index answers: the freshness method; null for a scan |
| `deferred` | the number of files changed since the index was published, read from disk instead (0 for a scan) |
| `fit` | when the budget or the byte ceiling cut the answer: `rows`, the row allowance it was written at; `of`, the largest allowance the verb offered (for some verbs already scaled to the budget, so `total` and `shown` say what was left out; null when it offered every row); and `cut_by`, an array of the limits that cut it (`budget`, `bytes`). A verb's rows are its lines or entries, so a `show` body clipped to the budget is reported here even when every location is shown. Null when nothing was cut |
| `considered` | what the answer was chosen from, per verb (counts, and `import_graph`, whether the import graph was used): `def` `definitions`, `described`, `near_names`; `refs` `definitions`, `files_searched`, `files_matched`, `hits`, `classified`, `resolved`; `callers` `depth`, `files`, `hits`, `callers`; `impls` `direct`, `extras`; `impact` `definitions`, `likely`, `possible`, `review`, `import_graph`, `callers`, `hits`; `outline` `symbols`, `imports`, `parse_errors`; `show` `locations`, `in_a_definition`; `map` `files`, `symbols`, `graph_changes`; `find` `terms`, `unknown`, `files` |
| `ranking` | `def` only: `terms`, the term names, and `definitions`, an array of the first ten shown definitions with `path`, `line`, `kind`, `score` and `terms` (`kind`, `exported`, `nested`, `location`, `rank`, `reach`; null when the definition was not ranked from the index); `score` is the product of the terms |
