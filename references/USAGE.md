# Using greeg

The [README](../README.md) is the overview. This guide holds the details: how
matching, budgets and JSON work, every flag, where greeg keeps its data, and
how the agent hook behaves.

## Searching

Common ripgrep flags work alongside ranked output:

```bash
greeg get_queryset                  # ranked hits, definitions first
greeg -w respond -l                 # files only, rg-shaped, pipe-safe
greeg 'fn poll_read' -t rs -C 3     # ripgrep flags behave as they do in rg
greeg createSourceFile --json       # typed JSON Lines for tools and agents
greeg createSourceFile --json=rg    # ripgrep JSON Lines only: every match
greeg respond --budget 0            # unlimited exact matches, path order
```

A pattern spelled like a subcommand needs `-e` (`greeg -e def`). A path
spelled like one goes after `--` or as `./name`: `greeg foo -- index` and
`greeg foo ./index` search the directory `index`, while `greeg foo index` is
refused with exit 2, since `index` there would be the index command.

### Paths greeg cannot read

A file that cannot be opened or read, and a directory that cannot be listed,
are reported during a search or a symbol verb. Each one goes to stderr as
`greeg: PATH: REASON` (`greeg: noread.txt: Permission denied (os error 13)`),
the first 20 in path order, then `greeg: N more paths could not be read`.
`--no-messages` leaves those lines out. The footer or outcome line counts all
of them (`skipped 2 unreadable`, joined with the binary and huge counts),
`--json=greeg` reports `skipped_unreadable`, and the answer is incomplete.
A file that vanished since it was listed is not counted.

greeg exits 2 then, even when it found matches, as ripgrep and grep do. This
is a compatibility change: before, such a run exited 0 or 1 and said nothing.
A script that treats only 0 as success now sees an unreadable path.

A query that runs out of open files or memory (`EMFILE`, `ENFILE`, `ENOMEM`)
fails with an error naming the resource, after one retry of the open,
instead of answering without the files it could not open.

### Exact and relaxed matching

File searches with `-l`, `-c`, `--mode files|count`, `--budget 0`, or `--json`
default to **exact matching**: a miss never becomes a case, word-boundary, or
fuzzy-name match. Ranked text keeps the discovery ladder. Use
`--matching exact` to disable it there, or `--matching discover` to explicitly
request relaxed results in another format. `--no-ladder` remains a spelling
of `--matching exact`; use one or the other. Relaxed results still exit `1`
and name the rung: in the footer of a search, and in the header and the closing outcome line of a symbol verb. See [matching policies](ARCHITECTURE.md#when-nothing-matches).

### Symbol verbs

```bash
greeg def JoinHandle                # where it's defined: ranked, with signature and doc
greeg refs Semaphore                # references grouped by kind (call, type, import, …)
greeg callers spawn_blocking        # which functions call it (not which lines)
greeg impls Future                  # implementations and subclasses
greeg impact get_queryset           # files using it, by evidence: LIKELY AFFECTED / POSSIBLE / REVIEW
greeg impact --diff                 # definitions the checkout changed, and the uses of each
greeg outline src/sync/oneshot.rs   # the shape of a file
greeg show src/sync/oneshot.rs:340  # the whole definition enclosing that line
greeg map tokio/src/sync            # important files and directories, by PageRank
```

`greeg show FILE:LINE` and `greeg def NAME --mode block` both print a whole
definition, which beats guessing a `sed -n '340,380p'` range. Under each body,
`def --mode block` adds a `reads` line for each constant or module-level
variable the body names (a setting such as `SECRET_KEY`, a module constant),
with the line that defines it. It needs the index. A name counts when it is
defined in the body's own file, or when it is written as a constant and has at
most three definitions, all of them values; definitions in test, generated and
vendored files count only for a body in one. Every verb takes
the search flags (`--budget`, `--json`, `--no-tests`, `--root`) and answers in a
few milliseconds from the index.

### What a change touches

`greeg impact --diff` compares the checkout with a git base: `HEAD` by
default, `--diff REV` for another revision, `--diff REV...` for the merge base
of REV and HEAD. It counts staged, unstaged and untracked files; `--staged`
counts only what is staged. Each changed file lists its changed definitions
(added, removed, renamed, signature changed, body changed), read from both
sides with the same parser `outline` uses; the old side comes from git, with
nothing checked out.

For each removed, renamed or re-signed definition it lists the uses of the
old name outside the changed lines: calls, imports and type uses to update,
then, for a removed or renamed function or type, the places its name
appears as a value (a callback argument, a list element, `isinstance(x, T)`,
a unit struct expression; kind `ident`, listed under `named as a value`;
a binding of the name, such as `let x` or `x = 0`, declares a local and is
not counted), then other uses (an import a new signature leaves valid, a member access
that may be a same-named field). A body change lists a few callers to
recheck. Uses are found by name, so a definition with the same name
elsewhere is listed (`also defined:`) rather than told apart:

```text
impact --diff HEAD (ea91b33ca57f)  1 file · 1 definition changed · staged, unstaged and untracked · index
tokio/src/runtime/time/handle.rs  modified
  method Handle.clock_source:12  renamed from time_source
    13 uses of time_source in 6 files to update
    tokio/src/runtime/time/entry.rs
      482  call  let tick = self.driver().time_source().deadline_to_tick(deadline);  ‹ TimerEntry.init
    …
    5 other uses of time_source (member): a member access may be of a same-named field
    …
    also defined: tokio/src/runtime/time/handle.rs:6 (field) — a use may be of one of these
```

At most 16 changed definitions are searched per answer, breaking changes
first; `greeg impact NAME` covers the rest. Exit 1 means nothing changed.

### Questions in plain words

```bash
greeg find where retries back off          # files for a question, best first
greeg find "which file parses the tsconfig paths" -t ts
```

`find` is for when you don't know a name to search for. It cuts the
question into identifier pieces, the way `RetryBackoff` and `retry_backoff`
are cut into `retry` and `backoff`. Short and common words (`the`, `how`,
`file`, `function`, …) are left out. Each file then gets a score:

- how many of its distinct words hold each piece (BM25, rare pieces count
  more);
- more when one of its definitions or its path holds the piece;
- less for tests, generated and vendored files;
- a little more for files many others import.

Each file lists the pieces it holds and up to three definitions whose names
hold the most of them, with their lines. `in no file:` names the pieces that
no file holds.

It is a ranking, not a search. It never claims to list every file that
mentions a word: the outcome counts the files holding any piece, and only
the best 50 are kept. Use a search once you have a name. `find` reads only
the index (it needs one, like `map`) and takes `-g`/`-t` filters. It exits
`1` when no selected file holds any piece, and `2` when the question has no
words left to search for.

## Budgets

`--budget` sets one run's token budget. Without it, greeg uses `GREEG_BUDGET`,
then the level saved with `greeg budget`, then 2000:

```bash
greeg budget          # the budget in use and where it comes from
greeg budget low      # 1000; also medium (2000), high (5000), a number, or none
greeg budget none     # no limit: every search prints every match
```

`--max-bytes N` caps stdout at N bytes, on top of the budget (`0`, the default,
sets no cap): the answer is fitted to both limits, in whole lines and records,
and its footer says `cut by --max-bytes` (`truncated_by: "bytes"` in JSON). It applies to `-l`,
`-c`, `--budget 0` and stdin too, which keep their first results. When not even
the smallest answer fits, greeg writes nothing and exits `2`. `--json=rg` takes
no `--max-bytes`.

The level is saved as `budget = N` in `~/.config/greeg/config.toml`
(`GREEG_CONFIG_DIR` names another directory). `none`
suits a human at a terminal more than an agent: a search for a common word
can print hundreds of thousands of tokens. `--json=rg`, `-l` and `-c` are
never budgeted. A search for the word `budget` needs `greeg -e budget`, as
for any command name.

Tokens are estimated, not counted: greeg splits text the way OpenAI's
o200k_base tokenizer does for ASCII and weights each piece. Measured on 716
search and verb answers from seven corpora, the estimate is within 8 % of
the real count for 95 % of them; short answers with unusual words can be off
by up to 24 %. Non-ASCII characters count as punctuation, so text in scripts
such as Chinese or Japanese is undercounted.

## Flags and output formats

**ripgrep-compatible flags**: `-i -S -s -w -x -F -U -n -l -c -A -B -C -g -t -T
-e -j --no-ignore --hidden -u -uu --max-columns --max-filesize --json --sort path`.
Cosmetic flags (`-N -H --color --no-heading --column --trim`) are accepted and
ignored, because the output they ask for is the output greeg already gives.
`-g`, `-t` and `-T` apply only to what is below a path named on the command
line, never to the path itself, as in ripgrep: `-g '*.rs' Cargo.toml` searches
`Cargo.toml`. In a rewritten `grep -r`, `--include`, `--exclude` and
`--exclude-dir` apply to named files and directories too, as in grep.
`-a`/`--text` and `-uuu` exit `2` rather than quietly answering without the
binary files ripgrep would have searched. A NUL byte in a file's first 64 KiB
skips it as binary; a later one ends its search at that line, and the output
says where ([binary files](ARCHITECTURE.md#binary-files)).

`--json=rg` prints ripgrep's JSON Lines records and nothing else, for every
match: no budget, ripgrep's offsets (after a UTF-8 BOM) and exit status. It
takes no `--budget`, no `--max-bytes`, no command and no `-U` (exit `2`). `--json=greeg` is greeg's
own format for searches and verbs: a header naming the schema, typed records,
paths and content that never lose a byte, each file's encoding and offset
coordinates, and an `outcome` in every footer. For searches and verbs, bare
`--json` is `--json=greeg` since 0.11; commands with a JSON report of their
own (`stats`, `index --status`) keep it. `--json=legacy`, greeg's records
through 0.10, was removed in 0.12.1 and exits 2. See
[`references/JSON.md`](JSON.md#migrating-from-bare---json).

**greeg flags**: `--budget LEVEL|N` (tokens: `low` 1000, `medium` 2000, `high`
5000, `none` or `0` = unlimited; default 2000 or the level `greeg budget` saved) ·
`--max-bytes N` (stdout ceiling) ·
`--capabilities` (what this build supports, one JSON record; [JSON.md](JSON.md#capabilities)) ·
`--explain` (what an answer was built from: index use and freshness; a search's candidates, filters and ranking terms; a symbol verb's counts, and `def`'s score terms; [JSON.md](JSON.md#explain)) ·
`--mode files|outline|content|block` · `--kind def,call,…` · `--near PATH` ·
`--no-tests --no-vendored --no-generated --all` · `--per-file N` · `--chain` ·
`--matching exact|discover` · `--no-ladder` · `--fresh auto|none|stat|fsevents` · `--no-index` ·
`--root PATH` · `--index-dir DIR` · `--stats` · `--precise` · `--session ID` · `--no-session` ·
`--no-persist` (write nothing to disk: no index build or refresh, session or
statistic; also `GREEG_NO_PERSIST=1`)

`--fresh auto` (the default) checks the tree on every query. `--fresh none` is
the one unchecked mode: it answers from the index as it stands, the footer
says `index not checked for changes`, and `--json=greeg` reports
`complete: false`.

**Languages with full syntax support**: Python, TypeScript/TSX, JavaScript,
Rust, Kotlin. A file in any other language is searched, ranked and budgeted
as text: its hits carry no kind (`ident` in JSON) and no enclosing symbol, and
the symbol verbs find no definitions, callers or implementations in it
(`def` answers `no definition found`; `outline` prints `0 symbols` and exits
`0`, from the index and from a scan). When files that match the name have no
grammar, `refs` adds `N matching files have no grammar (go, java)` to its
outcome line whenever there are any. `def`, `callers`, `impls` and
`refs --kind` add it only when they found nothing, and then `def` suggests
`greeg NAME` instead of `--kind def`. The plain search says the same in its
hint instead of "a dependency or generated code?". Only files whose extension
names a programming language (`.go`, `.java`, `.c`, …) count; files without
an extension (`Makefile`, `LICENSE`) and other text files (`.md`, `.log`, …)
do not. You can add a language yourself by dropping a tree-sitter grammar and a
`tags.scm` into `~/.config/greeg/lang/<name>/`; `greeg lang check DIR` validates
it. See [`references/ARCHITECTURE.md`](ARCHITECTURE.md).

**When something goes wrong**: a panic in the index path, a corrupt component
or a truncated file all fall back to a scan-mode answer plus a background
rebuild, which `--no-persist` skips (`map` and `find`, which need the index,
exit `2` and ask you to retry). Every component carries a digest per block, checked as it is read,
so a changed byte is found before it can change an answer. A `--budget 0`
search streams its output, so a failed check after output has started can't
fall back: greeg stops with `the index failed a check after output started;
output is incomplete (the index will be rebuilt)` and exits `2`. Otherwise
you get a correct answer either way. Writers hold a lock and publish
atomically; readers never wait on it.

**When output can't be written**: an answer greeg could not deliver never
exits `0`. A write error exits `2` with the reason on stderr. A reader that
leaves (`greeg … | head`) ends the run by SIGPIPE without a message, as it
ends grep.

## The index

```bash
greeg index                 # build now instead of on first query
greeg index --status        # manifest: files, generation, deltas, build peak RSS
greeg --no-index PATTERN    # scan the tree like ripgrep, ignore the index
greeg doctor                # index location, freshness mode, languages, disk use, skill state
greeg purge                 # list every index, session and statistic greeg keeps
greeg purge --yes           # remove them (what is in use is kept)
```

The index lives outside your repo (under `~/Library/Caches/greeg` on macOS,
`$XDG_CACHE_HOME/greeg` elsewhere), so it never dirties the working tree and
survives `git clean`; an `--index-dir` inside the tree is left out of searches,
and one that is the tree itself is refused.
Each greeg version has its own `v<N>-<key>/` directory there, so two versions
used on one repository in turn never rebuild each other's index; another
version's index is removed once it has gone unused for 14 days. A new greeg
version, or a change to the extra languages, rebuilds once in the background;
so does an edit to a file import resolution reads (`tsconfig.json`,
`package.json`, `Cargo.toml`, ...), since it moves the edges of unchanged
files.

When a background build fails (out of file descriptors, a full disk), greeg
says so once on stderr and waits before trying again: 30 s after the first
failure, doubling up to an hour. Searches and the verbs that can scan answer
from a scan meanwhile; `map` and `find`, which need the index, exit 2.
`greeg doctor` shows the error; `greeg index` builds at once.

When the index directory or its current generation directory (`g-<epoch>`) is
read-only, the verbs that publish changed files inline (`def`, `refs`,
`outline`, `show`) answer them from a scan. They say so once on stderr, naming
whichever directory refuses writes and the OS error. A search answers changed
files from disk without that line. `map` and `find` exit 2
(`reason: read-only`). No background refresh starts in a directory that cannot
be written. A refresh that fails where its failure can be recorded backs off
the same way a build does, and `greeg doctor` shows it and names the index
directory or generation directory that cannot be written.

## Session memory

Session memory is separate from opt-in statistics. Agent searches remember recently
shown files and context for up to 24 hours. `--no-session` disables those reads and
writes; it does not disable indexing or opt-in statistics.

Session logs use a private `0700` directory and `0600` files under the index
location. Each log is limited to 2,000 records and 4 MiB; individual records are
limited to 256 KiB. Expired records cannot influence ranking or context deduplication.
New records contain normalized query tokens and shown paths/ranges, but no raw
pattern field. These tokens and paths can still reveal sensitive activity.

Unsafe storage is refused. Session persistence is best effort: a busy lock or I/O
failure can skip a record while the search still succeeds. See the
[session storage contract](ARCHITECTURE.md#session-memory) for retention,
compatibility and concurrency limits.

## Agent hook details

A rewrite changes only the command: the call's timeout, background flag and
description are passed back unchanged. Codex applies hook rewrites from 0.131
on. `crates/greeg/tests/fixtures/hooks` holds each host's documented hook
payload; the hook tests check that each reply has the shape that host's
documentation accepts.

Install/uninstall recognizes exact command handlers: `greeg hook run` (also
`--agent claude`) for Claude, and `greeg hook run --agent codex` for Codex.
Uninstall removes those handlers while preserving other handlers and entry
metadata. Prefix lookalikes, wrappers and custom commands are left alone.
Newly empty entries are removed only when they have no custom metadata and
their matcher is absent or exactly `Bash`; pre-existing empty entries stay intact.
New registrations append without moving existing entries; no-op configuration
edits preserve the original text. Invalid or unreadable settings stop the edit.
Comments on retained TOML entries and stored trust data are preserved, but
removing handlers can change positional hook IDs; review `/hooks` after changing the configuration.

Configuration changes use a synced temporary file and atomic publication. A
nonblocking lock serializes greeg writers; changed content or file identity
causes a conflict instead of overwriting a detected external edit. Config-file
symlinks, hard links and files owned by another user cannot be replaced.
Existing permissions are retained; new configurations use mode `0600`.
On macOS, metadata is copied; on Linux, configurations with extended attributes
or ACLs are left unchanged with an error. See the
[configuration update contract](ARCHITECTURE.md#hook-configuration-updates)
for concurrency and interruption limits.

Generated skills carry a versioned ownership marker and content checksum.
A new greeg version does not rewrite the skill by itself: run `greeg hook
claude`, `greeg hook codex` or `greeg hook omp` again after upgrading, and
`greeg doctor` says when an installed skill is outdated. Reinstall updates
unmodified managed skills, and the unmodified skill of a release from before
the marker (0.2 to 0.6); uninstall removes only those. Edited or unrecognized
skills are preserved with a message; move one aside before reinstalling to
regenerate it.
Skill-file symlinks, nonregular files and unreadable content stop the operation
before configuration changes. Configuration and skill updates are separate
operations; `--dry-run` previews both and writes neither.

The hook preserves supported search arguments and requests exact matching; text
results still use greeg's ranking and token budget. An explicit file-size flag
preserves ripgrep's requested limit (unlimited by default), so files over 4 MiB
are not silently omitted. The pattern and paths follow `--`, so a path named
like a subcommand (`rg foo index`) is searched, not run. A recursive `grep -r` (or `egrep -r`, `fgrep -r`) is
rewritten too: its pattern is translated from grep's syntax. Hidden files are
searched, as grep searches them, and version-control directories (`.git`,
`.svn`, `.hg`, `.bzr`, `.jj`, `.sl`) are left out, as in Claude Code's own
grep; a path inside one is left to grep. Ignored and binary files are skipped,
as rg skips them, where grep searches them (greeg says so on stderr; `-u`
searches ignored files). As with rg's `-g`, an `--include` glob brings back the
ignored files it names, not those under ignored directories. It leaves other grep forms, JSON/stats output, explicit
executable paths, other pipelines, subshells and groups, comments,
redirections other than those that end a search and leave its output alone
(`2>/dev/null`, `2> /dev/null`, `2>>/dev/null`, `2>> /dev/null`, `2>&1`,
`</dev/null`, `< /dev/null`), command substitutions and other shell expansions with the original
tool. In a list joined by `;`, `&&`, `||` or newlines, each eligible
search is rewritten on its own; a list with a command that can change the
environment (an assignment, `export`, `source`, `alias`, `set`, …) is left
alone. A search piped into `head`, `head -N`, `head -n N`, `head -nN` or
`head --lines=N` keeps the `head`, which then shows greeg's best lines instead
of the first ones found, and may cut greeg's closing summary; other `head`
options (`-c`, a negative count, a file) leave the pipeline as it is. A
`grep -rn` or `grep -rl` (also `egrep -r`, `fgrep -r`) piped into another
reader gives it every match in grep's format, in path order, but only when
every later stage is a read-only filter: `grep`, `egrep` or `fgrep` (no `-r`, no
file operand), `sort`, `uniq`, `wc`, `cut`, `head`, `tail`, `tr`, `nl` or `cat`
(no operands), with no redirection or `-o`/`--output`. Every other pipeline
(`| xargs rm`, `| tee`, `| while read ...`, `| sed`) is declined, because greeg's
file list differs from grep's and the next command could act on it. A binary file's warning goes to stderr. A rewrite is declined
whenever greeg's lines could differ from grep's, for example: no `-n`/`-l`,
`--color=always`, `2>&1`, no path, a path greeg prints otherwise (`.`, `./x`,
`x/.`, `x//y`), a lone path that is not a directory, or a `cd` before it that
may not have run (one not followed by `&&`). An `rg` piped into another reader
stays as it is. A `grep -r`, `egrep -r` or `fgrep -r` with stderr sent to `/dev/null` is left alone: it would
hide greeg's note on the files it skips. For Codex, which runs a rewrite without asking, a line is
rewritten only when every command in it is one the hook rewrites, a search
piped into such a `head` included (`cd src && rg foo` and `grep -rn foo src | sort` run unchanged). A
nonempty inherited `RIPGREP_CONFIG_PATH` also disables rewriting.
`greeg hook explain 'rg -l foo src'`
shows the rewrite, or why a command is left alone. See the
[hook capability matrix](ARCHITECTURE.md#agent-hook-contract) for the
supported subset and validation limits.

### omp

omp has no hook configuration to edit: it loads an extension by its location.
`greeg hook omp` writes `extensions/greeg.ts` in the omp agent directory, which
it resolves as omp does at startup. With a profile named by `OMP_PROFILE`, or
by `PI_PROFILE` when `OMP_PROFILE` is unset (`default` is no profile), it is
`profiles/<name>/agent` and omp ignores `PI_CODING_AGENT_DIR`. Otherwise it is
`$PI_CODING_AGENT_DIR` when set, else `agent` under omp's config root,
`$HOME/$PI_CONFIG_DIR` (`.omp` by default; an absolute `PI_CONFIG_DIR` is
joined under `$HOME` as well). The extension runs
`greeg hook run --agent omp` on every shell call and replaces the command only
when greeg answers, and `skills/greeg/SKILL.md` next to it. The rewrite is the
Claude Code one: omp decides on the new command as it does on any shell
command, so a `bash.patterns` rule that allows `rg` does not match `greeg`.
Sessions that are already running do not load the extension; start a new one.

The same extension re-registers omp's `grep` tool. A plain search (the pattern
and one folder on disk, no `skip`) is answered by greeg in its own format —
ranked, definitions first, within a token budget, exact matching, at most
50 KB — with `case: false` as `--ignore-case` and `gitignore: false` as
`--no-ignore`. Every other call runs the search omp ships, through omp's own
delegation: a single file, several paths, globs and exclusions, internal and
web URLs, archives, line ranges, `skip` pages, a pattern with a newline, and
anything greeg declines or cannot answer in 25 seconds. `--no-grep-tool`
installs the shell rewrite and the skill only.

The extension carries an ownership marker, as the skill does. Reinstall
updates one greeg wrote, and `greeg doctor` reports it; an edited one is
preserved with a message, and a file without the marker stops the install:
move it aside first. When greeg is missing, fails or has not answered in 5
seconds, the command runs as it was. omp does not tell greeg about other
extensions that rewrite shell commands, so another one can override or be
overridden.

## Statistics storage

The records live in a private cache directory (`0700`, files `0600`), stay under
about 33 MB per file kind, never leave the machine, and `greeg stats clear`
deletes them. Replay runs only a ripgrep found on an absolute `PATH` entry, or the
one you pass with `--rg /absolute/path`. See [`references/STATS.md`](STATS.md) for per-session
breakdowns and build-to-build comparisons.

## Environment variables

| Variable | Effect | Default |
|---|---|---|
| `GREEG_BUDGET` | token budget of ranked searches and symbol verbs run without `--budget`: a level name or a token count (`-l`, `-c` and `--json=rg` are never budgeted) | the level `greeg budget` saved, else 2000 |
| `GREEG_CONFIG_DIR` | directory of `config.toml` (saved budget, statistics switch) | `~/.config/greeg` |
| `GREEG_INDEX_DIR` | directory for this repository's index and sessions, as `--index-dir` | under the cache directory, one per repository |
| `GREEG_LANG_DIR` | directory of the extra languages | `~/.config/greeg/lang` |
| `GREEG_NO_PERSIST` | `1` writes nothing to disk, as `--no-persist` | off |
| `GREEG_SESSION` | session id, as `--session`; empty means unset | the agent's parent process |
| `GREEG_STATS` | `1` or `0` turns statistics on or off for one shell, over the config file | the config file, else off |
| `GREEG_STATS_DIR` | directory of the statistics records | `stats/` under the cache directory |
| `GREEG_BUILD_BUDGET_MB` | size the postings an index build buffers may reach before they spill to disk, in MiB; not a limit on the build's memory | 192 |
| `GREEG_BUILD_BLOCK_KIB` | size of an index component's verified blocks, in KiB | 16 |

`GREEG_INDEX_DIR` holds one repository's index. Two repositories that share
it still get correct answers, but each rebuilds the index over the other's
and scans meanwhile: give each repository its own.
Variables starting with `GREEG_DEBUG` exist for greeg's tests; they inject
faults or print internals, and can change between releases.

## Verifying a release archive

Each archive is built and qualified on its own target's runner before
publication: its version, files and a semantic suite (`bench/qualify.py`).
The release log prints the minimum macOS each binary declares (11.0 on arm64,
10.12 on x86_64) and the newest glibc each Linux binary requires. Linux
archives are built on Ubuntu 22.04 and need glibc 2.35 or newer (Ubuntu 22.04,
Debian 12 and later); the release fails if one needs more. 0.11.0's aarch64
Linux archive needs glibc 2.39. Systems older than the runners (macOS 15,
Ubuntu 22.04) are not run. Archives from 0.11 on
carry a build provenance attestation; to check one, download the archive and
verify it with the GitHub CLI (2.49 or newer):

```bash
v=0.14.1; t=aarch64-apple-darwin
curl -sSLO https://github.com/thiagodmont/greeg/releases/download/v$v/greeg-$v-$t.tar.gz
gh attestation verify greeg-$v-$t.tar.gz --repo thiagodmont/greeg
```
