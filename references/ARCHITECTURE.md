# How greeg works

greeg answers a search from a persistent per-repository index instead of
walking the tree. What follows is what that index holds, how a query becomes an
answer, and why the pieces are shaped the way they are.

Five crates: `greeg` (CLI, output), `greeg-query` (planning, verification,
ranking, budget), `greeg-index` (file table, postings, symbols, freshness,
build), `greeg-lang` (grammars, extraction, import resolvers),
`greeg-fsevents` (macOS change log).

## Why an index at all

Searching a large tree is bound by opening files. On a 66k-file checkout,
ripgrep spends about 17 µs per file on `open`/`read`/`close` and only 0.26 s of
user time actually matching. Throw more threads at it and it gets *worse*,
because the kernel starts contending on its own locks.

Matching all of TypeScript takes milliseconds. Reaching the bytes takes seconds.

So the index exists to answer one question cheaply: **which files could
possibly match?** Everything else follows from that.

## What is on disk

The index lives outside the repository, under
`~/Library/Caches/greeg/<sanitized name>-<first 16 hex of the blake3 hash of the
realpath's bytes>` on macOS or `$XDG_CACHE_HOME/greeg/…` elsewhere. It
never dirties the working tree and survives `git clean`. `GREEG_INDEX_DIR` or
`--index-dir` override that repository directory. When greeg's own
directories lie inside the tree (a chosen index directory there, or the cache
when the tree is the home directory), every walk leaves them out, by device
and inode (`owned_ids`): the index never holds its own files, its writes are
not changes to the tree, and no search, indexed or scan, reads them. They
count as walk inputs (`ignores::digest`), so an index whose walk kept one
rebuilds. An index directory that is the tree itself is refused.

Inside it, each build has its own directory, `v<N>-<key>/` for
`FORMAT_VERSION` N and the first 16 hex of the blake3 hash of the version, the
tree-sitter runtime and grammar versions in `Cargo.lock`, the built-in tags
queries and the parse budget (`derive::build_key`). It holds the components,
manifest, lock, markers and an `OWNER` file (`greeg <version> <N>`); sessions
sit beside them in `session/`. Every change to what a build writes gets a new
N, and a test pins each N to a digest of a fixture build, so two binaries with
different layouts never share each other's files. The key keeps versions of
one layout apart too: each would rebuild an index another derived (below), so
two used in turn on one repository would rebuild on every switch. Releases
before 0.8 kept their files at the top of the repository directory, and 0.8.0
in `v11/`; newer ones build their own directory once. Another layout's or
build's index is never read, and it is removed (`legacy.rs`) only once nothing
has verified it for 14 days, which a binary still using it does on every
refresh, and only when its writer lock is free. It must be greeg's: a layout
directory with `OWNER` whose N is at most this layout's, or the top-level
files a pre-0.8 manifest vouches for, by the names those releases wrote. Newer
layouts, sessions and a chosen directory itself stay. When greeg writes, it
also tightens its default cache directory and the repository directory to
0700, so files an older release left readable are out of other users' reach; a
chosen directory keeps its mode.

`greeg purge` lists what greeg keeps and `greeg purge --yes` removes it
(`purge.rs`): in the cache, every repository directory named as greeg names
them that holds a layout with `OWNER` or a pre-0.8 index, plus `stats/`; with
`--index-dir`, the owned entries of that directory, never the directory
itself. Each layout, pre-0.8 index and `session/` goes under its own lock, and
one in use is kept and reported (exit 1). A repository directory goes once
empty; files greeg did not write stay. `--no-persist` refuses `--yes`.

The manifest records the root it was built for (a hash of the canonical
path's bytes, its device and inode), and a query from any other root scans
instead and rebuilds.

Every component is a flat, fixed-width table read through `mmap`, with no
deserialization step, after a 48-byte header: magic `GREEG\0\0\0`, format
u32, component u8, 3 reserved bytes, payload length u64, epoch u64, sequence
u32, block size u32 and 8 reserved bytes. A trailer follows the payload: an
XXH3-64 digest of each 16 KiB block. Each build writes its components
into its own directory, `g-<epoch>/`, under a random 64-bit epoch; a
`manifest` (JSON) names the current build, the file of each component and,
in `roots`, the blake3 digest of each file's trailer.

| File | Holds | Used for |
|---|---|---|
| `files.<seq>.bin` | path, stamp (size, mtime, ctime, inode, device), language, flags, rank | the file set, filters, ranking |
| `grams.<seq>.bin` | trigram → roaring bitmap of file ids | candidates for any pattern |
| `words.<seq>.bin` | whole word → roaring bitmap of file ids | candidates for identifier queries |
| `symbols.<seq>.bin` | every definition: name, kind, file, span, parent, supertypes | `def`, `impls`, enclosing-symbol lookup |
| `spans.<seq>.bin` | per file: definition, comment/string, and import ranges | classifying a hit in O(log n) |
| `graph.<seq>.bin` | file import graph (both directions) + PageRank | `map`, ranking, reachability |
| `d-NNNN.bin` | the same layouts, for recently changed files | edits, without a rebuild |
| `skipped.<seq>.bin` | hidden and ignored entries inside the walked directories (a refresh that changes them writes `d-NNNN.skipped`) | deciding whether the index covers a request |

`<seq>` is the publication that wrote the component: 1 for phase 1, 2 for
phase 2, which writes a new file table with ranks beside the first. No file is
ever renamed over, so the manifest a reader read names one whole snapshot. Every
header carries the build's epoch and the component's sequence (a delta's is its
number), and a reader checks them against the manifest, with the payload
length: a delta or record of another build is never applied.

A reader trusts no byte it has not checked against the build. Opening a
component compares its trailer with the manifest's root. Deltas, `skipped`
records and the graph (at first use) are then verified whole. The file
table, grams, words, symbols and spans are verified block by block as a
query reads them, each block once per process, however often it opens the
index. This detects accidental corruption (a disk, a copy, a stray
write), not a same-user adversary, who could rewrite the manifest too.

Paths are the bytes of each name below the root, joined by `/`, the only
separator on Unix: a backslash or a byte that is not UTF-8 is part of a name
and is never converted, in the file table, the `skipped` record, freshness
checks or scans. `--budget 0`, `-l` and `-c` write paths byte for byte, as
ripgrep does, so each can be opened again. ripgrep-shaped JSON gives a path
as `{"text"}` when it is UTF-8 and as `{"bytes"}` (base64) otherwise; greeg's
own JSON fields give the string, or `{"bytes"}`. File content follows the same
rule: matched and context lines and submatches in ripgrep-shaped JSON, and
`show` text, `refs` text and `impact` samples in verb JSON, are never
replaced; `--budget 0` writes lines byte for byte. Ranked headers and verb text
show invalid UTF-8 and control bytes as `\xNN`, and path heuristics (test,
vendored and generated flags) read that form. Sessions keep the UTF-8 path,
or a NUL and the bytes in hex. A file whose path is not UTF-8 resolves no
imports of its own, and resolution by path never reaches it, since no import
can spell its path; a Kotlin import resolves by package and still can.

Two choices here were deliberate.

**Postings are per file, not per position.** A positional index (which byte
offsets hold this trigram) costs 2–3.5× the corpus. greeg has to open a
candidate file anyway to print the line, its enclosing symbol and its context,
so knowing *where* in the file buys almost nothing. File-level postings with
roaring compression land at 0.15–0.6× of source, and they intersect at memory
speed.

**Words sit next to trigrams.** Trigrams can't tell `createSourceFile` from
`createSourceFileWithText`. On a 74k-file tree, that query opened 486 files to
find 30 with a real match. One posting list per distinct word cuts it to 31,
and `-w node` from 6,086 files to 1,879. The word section costs 0.4–0.6× of the
gram section, and it answers the question agents ask most.

**`--no-persist` writes nothing.** With it (or `GREEG_NO_PERSIST=1`), a query
opens the index read-only and never publishes: no build, delta, manifest
stamp, corruption mark, session, statistic or detached process
(`greeg_index::persist`). A search answers changed files from disk, as it
does before any delta is published; a verb whose changed files would need
publishing first answers from a scan, and `map`, which has no scan answer,
exits 2 and says so. Commands that exist to write (`greeg index`, hook
installs, `stats enable|disable|clear|replay`) refuse; `index --check`
reports without applying. Every write primitive (the writer lock, private
directories and files) also refuses, so a path that forgets to check fails
instead of writing.

## Building the index

The first query in a new repository is answered by a ripgrep-speed scan while
the build runs detached behind it. There is no setup step and no daemon.
One build and one refresher run per index: each holds an exclusive `flock`
on its marker (`BUILDING`, `REFRESHING`) while it works, and another process
that finds the marker locked leaves the work to it. A marker left by a process
that died is not locked, so the next one takes it over at once; a build that
runs long keeps its lock however old the file is. The process that takes a marker opens it through the private-storage checks (no symlink, one link, owned) before writing it; the probe that only asks whether one is held (`doctor`, a query deciding whether to start a build) opens it without following a symlink and writes nothing, and an older greeg's unlocked marker (a bare pid) counts as live for its old window (10 min for a build, 30 s for a refresh).

A build writes `BUILD_FAILED` beside its marker as it starts, and its
error, if it fails (an error, a panic), before it lets the marker go: the
root, the error, when, and how many builds of that root failed in a row. A
build killed after it wrote the record counts as failed; one that cannot write that small
file fails at once, since it could not publish either, rather than walk the
tree first. Queries then leave the background build alone for 30 s after
the first failure, doubling after each one up to an hour, rather than start
the same failing walk and extraction on every call: searches and the verbs
that can scan answer from a scan, and `map` and `find` exit 2 without
waiting. The first query after a failure that may write (not
`--no-persist`) says so once on stderr (which
one query claims the telling, in a file of its own), and `doctor` shows the
record. A build that succeeds removes it; `greeg index` run by hand never
waits for the back-off; `--no-persist` writes none.

The build runs in two phases so queries get useful answers early:

**Phase 1** walks the tree (honouring `.gitignore` exactly as ripgrep does),
reads each file on a small pool, classifies it, and extracts its trigrams and
words. The pool is 4 threads on macOS, where reading degrades badly past that,
and all cores on Linux.

Postings accumulate against a byte budget and spill sorted segments to disk
when they hit it, so peak memory stops tracking the size of the tree. A k-way
merge streams them back at publish time. It opens at once half the
descriptor limit, clamped to 3–256 (a limit under 6 still gets 3); more
segments are merged in passes first. Merged batches go straight into the
component's section buffers, written piece by piece, so the peak holds the
budget and the serialized grams and words (both are kept until they are
published), never every entry beside them. Small repositories never reach the
budget and never spill; the manifest's `spilled` says whether the grams or the
words did.

**Phase 2** re-reads the files that have a grammar (now warm in the page
cache), parses them with tree-sitter on all cores, extracts definitions,
comment/string spans and imports, resolves the imports into graph edges, runs
PageRank, and republishes the file table with ranks. A parse holds many times
its file in syntax tree, so the eligible files of 256 KiB to 4 MiB share a
budget of 4 MiB of source parsed at once, charged by the bytes read for the
parse (a 4 MiB file parses alone). That budget only delays a parse's start.
A parse stopped by its own limit (tree-sitter progress reports and wall time,
`PARSE_BUDGET` and `PARSE_WALL_LIMIT`) releases its partial tree at once. The extracts of every file are still
held until the imports resolve, so phase 2 grows with the repository's symbols.

Between the two phases, queries already prune candidates with the grams, and
fall back to a regex definition extractor for kinds. A builder that dies
between its two publications (killed, out of memory) leaves an index at
phase 1 with no build marker held: the next query that opens it starts a
build (unless a failed one backs off, or under `--no-persist`), and `map` and
`find`, which need the symbols, say it is being finished. An index built
with `greeg index --phase1` records it (`phase1_only`) and is left as asked.

Publication writes new files under new names, then renames the manifest over
the old one. Writers take an exclusive lock; **readers never wait on it**:
reading an index takes no lock, and a query whose check found nothing takes
the lock to refresh the verification stamp only if it is free at once (a
writer holding it leaves the stamp to a later check). A reader
opens every component the manifest names, the graph included (it is mapped
on first use from the descriptor already open), before it uses any, and keeps
that snapshot until it exits. If opening fails and the manifest has changed
meanwhile, it opens the new snapshot, three attempts at most; otherwise the
query scans and a rebuild is queued.

What a publication supersedes (the previous build's directory, phase 1's file
table, a delta's replaced skipped record) is listed as retired in the manifest
and deleted once 30 s have passed, time for a reader that read an older
manifest to open it, by the next publication or freshness check that updates
the manifest, so an idle index does not keep two builds on disk. At most two
retired builds wait out their grace period; a burst of rebuilds removes older
ones at once, and a reader that loses one retries. A build also removes what no manifest names
and is older than 10 minutes: build directories and temporary files of writers
that died, and spill directories (`scratch-<pid>`) of processes that are gone.
Cleanup touches only those names, at most 64 per publication.

## Answering a query

1. **Plan.** The pattern is parsed into a regex HIR, and the required grams are
   computed over it (Cox's algorithm): concatenation crosses literal sets,
   alternation unions, classes expand while they are small. Case folding
   happens at index time, so `-i` is free. A whole-word query skips the grams
   and reads word postings instead. A pattern with no usable literal (say
   `\w{5}\s+\w{5}`) plans a full scan over the file table, which still beats
   a walk.
2. **Select candidates.** Roaring bitmap intersections in ascending
   document-count order, with early exit on empty. Tombstones are
   subtracted, delta postings unioned. Each candidate then passes the
   request's paths, globs, types and `--no-tests`-style flags, the same
   selection the symbol verbs apply before counting and ranking.

   Globs and types never apply to a path named on the command line or to its
   ancestors, only to the entries below it, because the walker never filters a
   root; the index and the scan agree on that. A rewritten `grep -r` is the
   exception (`Options::from_grep`): grep's `--include`, `--exclude` and
   `--exclude-dir` apply to named files and directories, and the scan drops a
   named root the globs exclude.

   The index holds only what a plain walk yields, but ripgrep lets a positive
   glob select a hidden or ignored file, and a type a hidden one. Such files
   are read from disk next to the candidates, listed by the `skipped` record.
   A text search with `--hidden` does the same for every hidden entry no
   ignore rule excluded: hidden files are read from disk, hidden directories
   are walked with the scan's own walker (ancestor ignore files, globs,
   types), and the tracked-only ignore files are searched; its cost is the
   indexed query plus reading those entries. `--no-ignore`, a glob that would
   enter a skipped directory, a hidden or ignored directory named on the
   command line, a directory whose entries could not be listed (a read
   error), and an index built before the record existed are answered by a
   scan, as is `--hidden` for the symbol verbs. `map` refuses them.
3. **Verify.** A pool of reader threads reads candidates in *prior order*
   (best files first) and matches them with the real regex engine. Ordering by
   prior means the budget can stop early and still hold the best hits.
4. **Classify.** Each hit gets a kind from binary searches over that file's span
   tables: inside a definition's name → `def`; inside a comment or string →
   `comment`/`string`; inside an import → `import`. Otherwise a per-language
   byte rule reads the characters around the match: `(` after → `call`, `.`
   before → `member`, `: ` or `-> ` or `impl ` before → `type`, else `ident`.
   That's O(1) per hit, and right for the overwhelming majority of identifier
   hits. `--precise` re-parses the shown files and replaces the rule with real
   node kinds. A file without span tables (a scan, or a file changed since
   the build) takes its comment and string spans from lexing the file from
   its start, so a line inside a block comment or docstring is classified
   by what encloses it.

   Under `--kind` every occurrence is classified while the file is searched,
   and a line qualifies when any occurrence on it has a requested kind. That
   happens before the per-file hit cap, the counts and `-l`'s early stop, so
   a call after 70 commented mentions is still found and `-c` counts
   qualifying lines.
5. **Rank.** `kind × location × importance`. Definitions outrank calls outrank
   types outrank comments. Source files outrank tests, mocks, vendored and
   generated code, which are **demoted, never hidden**: the footer always says
   how many got pushed down. Important files (import-graph PageRank) outrank
   leaves, and a definition whose name equals the query exactly gets a further
   boost.
6. **Shape to a budget.** If everything fits, print it. If it doesn't, print
   *facets*: counts by kind, by directory, by language, the top definitions and
   the top hits. What an agent needs first from a 357-hit query is the shape of
   the answer, and 50 lines of it won't tell you that.

   Facets count every matched line: each is classified as it is found, and
   per file only the best are held for the answer: 16 whole-word matches, 16
   others (or `--per-file` of each, if larger) and up to 64 definitions, so
   memory does not grow with a file's matches. When at most three files
   match and some of their lines were dropped, an answer can show more of
   each, so those files are read again, keeping their first 64 matched
   lines as well.

`--explain` reports what the answer was built from (index use or why not,
freshness, candidate counts, filters, the score terms of the first ten shown
hits) in its
own record or on stderr, outside the budget, the byte ceiling and statistics.
On a symbol verb it reports the counts the answer was chosen from, the row
allowance the budget or byte ceiling left it, and, for `def`, the score terms
of the first ten shown definitions.

`--budget 0`, `-l` and `-c` bypass token shaping and default to exact matching.
Their stdout contains only result rows; diagnostics and the footer go to
stderr. They never relax a failed query unless `--matching discover` is explicit.

### When nothing matches

A ranked text query that finds nothing climbs a ladder, and the footer says which rung
answered: drop `-w`, then case-insensitive, then split the query on
camelCase/snake_case boundaries and look for names built from those tokens,
then a bounded fuzzy search over the symbol names, then hits that exist only in
ignored or hidden files. `SpawnBlocking` finds `spawn_blocking` this way.
`--matching exact` (or the retained `--no-ladder` spelling) turns it off.
Files/count modes, unlimited output and JSON default to exact matching;
`--matching discover` explicitly enables the ladder for file searches in
those formats. The query layer carries a `MatchingPolicy` independent of
rendering; its default is exact, and the CLI selects discovery for ranked text.

`--mode files|count` follows the same defaults as `-l`/`-c`. An explicit policy
overrides the format default; `--no-ladder` conflicts with `--matching`.
Exact matching still honors `-i`, `-S`, regexes and fixed strings. It does not
change file selection, classification, freshness, or output budgets.

`def` also honors `-i` and `-S` without enabling discovery. Requested case
variants remain exact hits, even when a same-case definition also exists.
Non-ASCII definition names absent from the symbol/module index use the scan
fallback because the current symbol and word indexes can truncate them.
Existing indexed symbol/module results are retained; the fallback costs a
scan of the selected files.

File searches and the search verbs (`def`, `refs`, `callers`, `impls`,
`impact`, and `find`, whose hits are files holding a piece) exit 0 for exact hits, 1 for no exact hits (including answers a
relaxed rung found), and 2 for errors, including output-write failures such
as a closed pipe. One typed outcome decides the status in every format:
eligible results (`total`), results shown, the rung, the source and the
freshness check. JSON footers carry it as an `outcome` object with the exit
status it implies; `complete` is false when the budget or `--max-bytes` left
results out, when depth-2 `callers` (also run by `impact NAME`) leaves names
out under its fixed limit, or when `show` clips a body.
Stdin always uses exact matching and rejects explicit discovery. JSON keeps
its existing summary/footer records on a miss, without match records.

Callers that previously consumed relaxed file lists, counts, unlimited output
or JSON must now opt in with `--matching discover`. Library callers replace
`Options::ladder` with `Options::matching`; its default is exact. These policies
do not promise complete enumeration under a positive budget or resolve the
remaining symbol-verb and selection inconsistencies.

### Agent hook contract

The hook accepts a simple `rg` or `grep -r` invocation (alone, in a list,
piped into `head`, or a `grep -rn`/`-rl` piped into read-only filters only) and emits `greeg --matching exact`
with an explicit `--max-filesize`: the supplied byte limit, or `18446744073709551615`
when no limit was requested, then `--` before the pattern and paths, so an
operand named like a subcommand (`rg foo index`) or starting with `-` is
searched (a lone `-`, stdin, is still declined). The limit prevents the native 4 MiB default from omitting
large files. Explicit zero retains its zero-byte meaning. Reading larger files
can cost more memory and time; native greeg's default remains unchanged.
It is an agent-facing presentation adapter: ranked text remains budgeted and
adds syntax information. It is not a byte-compatible replacement for ripgrep.
Once its arguments parse, `greeg hook run` exits 0, since exit 2 would block
the agent's command: an unreadable payload, a failed reply write or a panic
gives no reply, and the original command runs. A mistyped `--agent` is an
install mistake and still exits 2.
Direct `greeg` calls retain the exact/discovery defaults described above.

| Input | Hook behavior |
|---|---|
| Plain `rg PATTERN [PATHS]`, one pattern including `-e`, literal quoting/escapes | Rewrite; preserve argument boundaries, request exact matching and the requested file-size limit |
| `-i -S -s -w -x -F -U`, context, type/glob, thread and numeric size limits | Forward supported flags; `-u`/`-uu` map to ignore/hidden flags |
| Standalone `-l` / `-c` | Exact matching with paths/counts on stdout; greeg diagnostics/footer on stderr |
| Line/heading/column/color presentation flags | Use greeg's ranked presentation; validate `--color` values |
| `grep -r` (and `egrep`/`fgrep -r`) with `-n -i -w -x -l -E -F -e -A -B -C`, `--include`, `--exclude`, `--exclude-dir` and GNU's long names | Rewrite: the POSIX basic/extended pattern becomes the Rust regex matching the same lines (GNU's `\|`, `\+`, `\?`, `\<`, `\>`, `\b`, `\w`, `\s` kept); `--include` and `--exclude-dir` become `-g`, and `--exclude` becomes the internal `--exclude-files`, which skips matching files but still enters directories of that name, as grep does. Hidden files are searched (`--hidden`), as grep searches them, and the version-control directories `.git` `.svn` `.hg` `.bzr` `.jj` `.sl` are left out by globs that win over `--include`; a path operand inside one declines. Ignored and binary files are skipped as rg skips them (grep searches them, and reports a binary match); as with rg, an `--include` glob brings back the ignored files it names, not those under ignored directories. greeg says which on stderr before the answer. No file operand searches `.`, as grep does; `-s`, two different matchers and an unknown `--color` value decline |
| `grep` without `-r`, `-R`, `-c`, `-h`, `-o`, `-v`, `-L`, `-q`, `-m`, `-P`, back-references, `(?` groups in `-E` patterns, `\d` and other escapes, brace or path globs | Decline: no exact greeg equivalent |
| `--json`, `--stats`, sorting, suppressed diagnostics, unknown/unsupported flags | Decline; retain the original output/error contract |
| Paths such as `./rg` or `/usr/bin/rg`, wrappers, assignments | Decline; do not substitute another executable |
| `;`, `&&`, `\|\|` and newline lists (`cd src && rg …`) | Rewrite each eligible search command (`rg`, `grep -r`) on its own; keep every other byte. Exit statuses agree (0/1/2), so the list's control flow is unchanged. For Codex, only a list of rewritten commands: Codex runs an allowed rewrite without asking, so another command in it would skip its approval |
| A search piped into `head`, `head -N`, `head -n N`, `head -nN` or `head --lines=N` | Rewrite the search, keep the `head`: it shows greeg's best lines and may cut its closing summary. For Codex too: that `head` reads only its stdin. Not recorded for stats (a replay would compare rg's whole output) |
| `grep -rn` or `grep -rl` (also `egrep -r`, `fgrep -r`) piped into read-only filters only (`\| grep`/`egrep`/`fgrep` with no `-r` and no file operand, `\| sort`, `\| uniq`, `\| wc`, `\| cut`, `\| head`, `\| tail`, `\| tr`, `\| nl`, `\| cat` with no operand; no redirection or `-o`/`--output`); every other pipeline (`\| xargs`, `\| tee`, `\| while`, `\| sed`, …) is declined with "the next command may act on the files listed" | Rewrite the search as `--budget 0`: every match, as `path:line:text` (or a path per `-l`), context lines as grep prints them, in path order instead of grep's walk order; the readers are kept. A binary tail's warning goes to stderr (`--from-grep`), where rg prints it on stdout. Only when greeg's lines are grep's: `-n` or `-l` given, no `--color=always`, no `2>&1` into the pipe (greeg's notes would reach the reader), every path printed as written (not `.`, `./x`, `x/.`, `x//y`, nor none), and a lone path a directory where the search runs (BSD grep names a lone file's lines, GNU grep does not), checked after the line's literal `cd PATH`s when each is followed by `&&` (so the search runs only where they succeeded), declined after any other command. Files are picked as for any rewritten `grep -r`. Not for Codex (the readers are other programs) or stats |
| Other pipelines (`rg \| …`, `head -c`, a search reading stdin) | Leave that pipeline as it is: its reader may parse the original tool's lines |
| `\|&`, a pipe continued on the next line, background jobs, subshells/groups, substitutions, here-documents, `$'…'`/`$"…"` quoting | Decline the entire command |
| `2>/dev/null`, `2> /dev/null`, `2>>/dev/null`, `2>> /dev/null`, `2>&1` after a search's last word and a blank; `</dev/null`, `< /dev/null` after it, with or without a blank | Keep them byte for byte after the rewrite (stdout is unchanged). Not for `grep -r` with stderr to `/dev/null`: it would hide greeg's note on the files the rewrite skips |
| Other redirections (stdout, stderr to a file, `&>`, one before a word) | Leave that command as it is |
| An unquoted glob in `--include=`, `--exclude=` or `--exclude-dir=` | Rewrite when the command runs in the hook's working directory and no name there starts so (bash then passes the glob on; zsh stops the original with "no matches found"). Decline after another command (a `cd`) or when such a name exists |
| Comments, continuations, expansions, other unquoted globs, malformed quoting | Decline; quoted metacharacters remain literal |
| Leading/trailing unquoted blank lines | Accept only at command boundaries; preserve escaped spaces and literal Unicode whitespace |
| Nonempty inherited `RIPGREP_CONFIG_PATH`, even with `--no-config` | Decline conservatively; do not interpret configuration |

Declining produces no hook response and no successful-rewrite statistics record.
`greeg hook explain 'COMMAND'` prints the command the hook would run (exit 0)
or `declined: REASON` (exit 1), without writing statistics.
The original tool runs under the host's normal permission handling. Accepted
commands use the existing `Bash` / `tool_input.command` protocol; Codex replies
retain the required `permissionDecision: allow`, while Claude replies omit that
decision. Automated tests exercise both response shapes and execute rewritten
arguments through `/bin/sh`; they do not certify every host version or live
approval interaction. New host protocols require separate verification.

A list is split only where the shell would split it: outside quotes, with no
construct the splitter does not model. `crates/greeg/tests/hooks.rs` runs rewritten lists
through `/bin/sh` and checks their output and control flow.

This narrows earlier hook eligibility, including grep and pipeline rewrites.
It does not fix the remaining native search selection/index-coverage gaps or
make limited ranked output complete. File/count differential tests cover the
recorded fixture and flags, not all ripgrep inputs. Configure the host to disable
the hook when original output or unverified behavior is required. No grep, JSON,
or pipeline rewrite should be re-enabled without end-to-end equivalence tests.
`| head` is kept with one: `head_shows_the_first_lines_of_a_rewritten_search_and_nothing_else`
runs the rewrites through `/bin/sh` and checks the line count, status and
stderr. `grep -r` is rewritten with one: `rewritten_greps_find_the_lines_grep_finds`
runs each case through the system grep and the rewritten greeg on a tree
without ignored files and compares exit status and matched lines (BSD grep on
macOS, GNU grep in CI).

### Hook configuration updates

Both installers share a configuration snapshot and publication helper in the
CLI crate. Reads require a regular file and do not follow a config-file symlink.
Edits are parsed before publication. Changed configurations acquire a persistent
same-directory `.greeg-<filename>.lock` using a nonblocking advisory lock, then
validate the original content, identity and timestamps. Busy writers return an
error to retry. No-op edits and dry runs do not create locks or temporary files.
No-op updates recheck the snapshot before allowing subsequent skill changes.

The replacement is written exclusively to a same-directory temporary file,
metadata is preserved, and the file is synced before a final snapshot check.
Existing files are replaced by rename; initially absent files are published by
hard link, which cannot overwrite a concurrent creation. The directory is synced
after publication. Failures before publication leave the original intact and
clean up the temporary file; a directory-sync error explicitly reports that
publication already occurred. A forced kill can leave a temporary file, but the
original remains complete and the OS releases the lock. Lock files are retained
to keep one stable inode for cooperating writers; do not delete them during use.

Replacement requires current-user ownership and a single link, preserves existing
permissions, and creates new configurations with mode `0600`. Newly created lock
and temporary files explicitly receive mode `0600` regardless of umask; existing
lock permissions and caller-owned parent directories are not changed. macOS copies
metadata, including ACLs and extended attributes, and updates the modification
time to reflect the new content. Linux preserves the mode and
group for ordinary files; source or replacement files with extended attributes or ACLs are refused
instead of silently losing that metadata. Parent-directory permissions are not
modified. Config-file symlinks and nonregular files are refused rather than
followed or replaced; directory symlinks remain supported.

This is optimistic conflict detection for third-party editors, not a filesystem
compare-and-swap: an uncoordinated write after the final check can still race with
rename. The lock coordinates current greeg writers only. Parent-directory swaps
and arbitrary same-user tampering are outside this contract. File and directory
syncs improve durability but are not a tested power-loss guarantee. Configuration
publication and generated-skill changes are not a joint transaction; a later
skill error can occur after configuration publication and is reported as such.

### Generated skill ownership

Both installers inspect `SKILL.md` before editing configuration. Generated text
ends with a `greeg-managed-skill:v1` HTML comment identifying the agent and a
BLAKE3 checksum of the generated body. This detects edits; it is not an
authentication signature against other code running as the same user. Unknown
marker versions, another agent's marker, checksum mismatches, and unrecognized
unmarked text are preserved, including on uninstall. Unmarked text is adopted
on install or removed on uninstall when it is an exact copy of the current
body, or of the text a release wrote before skills carried the marker (0.2.0
to 0.6.0, recognized by BLAKE3 digest, for the agent it was written for); any
other unmarked text is preserved. Older greeg binaries do not honor this
protection.

Unmodified managed skills can be upgraded and removed. Reinstalling identical
content does not rewrite the file or change its mode, inode or modification time.
Modified skills produce a preservation message while hook configuration edits
continue. Move a preserved file aside before reinstalling to regenerate it.
Dry runs report the same ownership decision without writes. `greeg doctor`
prints a `skill` line for each agent with a skill file (`current`, `outdated`,
`edited`, or `unreadable` for one the installer would refuse to read) and, for an outdated one, the command that updates it; the skill
is rewritten only by `greeg hook claude` or `greeg hook codex`, never by a
search.

The shared configuration snapshot helper also publishes skill updates atomically
and checks identity/content before removal under the same persistent per-file
lock. Locks are explicitly released when an operation ends so inherited descriptor
copies cannot prolong ownership. New skill files use mode `0600`; replacements retain metadata under the
platform rules above. Removals sync the containing directory and retain the lock
file. An unmodified read-only skill can be removed when its directory permits
deletion; replacement still requires a writable target. File symlinks, nonregular files, invalid UTF-8 and unreadable skill files are
rejected at inspection before configuration publication. Mutation of a hard-linked
or foreign-owned managed file is refused. Existing parent directories and their
permissions are retained. Configuration and skill publication are separate;
uncoordinated changes after the final snapshot check, directory swaps, and
power-loss behavior have the same limitations as configuration publication.

### Session memory

A query that names an agent session (`--session ID`, `GREEG_SESSION`, or the
parent agent process discovered automatically) remembers normalized query tokens,
shown files, and printed line ranges under `session/` in the index directory.
This memory is independent of opt-in statistics. New records omit the unused raw
pattern field; normalized tokens and paths remain sensitive.

- **Context dedup.** Previously printed implicit context for the same file and
  mtime is marked as seen. Explicit `-A`/`-B`/`-C`, blocks and `--all` remain visible.
- **Focus set.** The 12 most recently shown files receive a ranking boost.
- **Loop detection.** Repeated normalized queries can add a footer hint.

The reserved session directory is owned by the current user and mode `0700`;
regular log, lock and temporary files are single-link, current-user-owned and
mode `0600`. Existing verified session objects have their permissions tightened.
Caller-selected parent directories are never chmodded. The final index directory
and session directory cannot be symlinks; ancestor paths are caller-controlled.
Leaf opens use `O_NOFOLLOW` and directory-relative descriptors, including directory
enumeration, rename and unlink, so cleanup and publication remain anchored after
a directory rename.
Extended ACLs are conservatively refused instead of relying only on mode bits.
Symlinks, hard links, foreign owners and nonregular files are refused before
reading or writing log content. Extremely restrictive permissions/umasks or an
incompatible filesystem can disable memory rather than weaken privacy.

Each read admits at most **4 MiB**, **2,000 records**, and **256 KiB per record**.
Records at least 24 hours old, future-dated records, malformed lines and incomplete
last lines are excluded before ranking or deduplication. Oversized logs contribute
no history and are replaced with the next accepted record. Existing safe IDs of
1–64 ASCII letters, digits, `_` or `-` retain their filenames. Other IDs, including
an explicit empty CLI ID, use `h-` plus the full BLAKE3 digest; lossy legacy names are
not imported because they may belong to a different session. An empty `GREEG_SESSION` still falls back to parent-process discovery. Implicit PID-based
IDs retain their existing reuse limitations within the retention window.

Writers share a stable `.lock`, wait at most approximately 50 ms for contention,
and reload the current log under that lock. Appends cannot interleave between
cooperating writers. Compaction uses an exclusive temporary file and atomic rename;
record-count compaction retains the newest half, and byte-limit compaction aims
for half the byte budget. Expired/invalid records are removed on the next accepted
write. New/empty logs trigger a bounded sweep of up to 4,096 directory entries,
removing only recognized, single-link, user-owned regular log files whose mtime
is at least 24 hours old. Enumeration runs after releasing the append lock and
collects a bounded batch of expired names, then closes the directory stream before
deleting anything. Each candidate is rechecked under a nonblocking lock before
deletion. A busy writer stops cleanup without waiting. Other entries and the stable lock remain intact.
This is opportunistic cleanup, not a global disk quota or a background eraser;
inactive logs beyond the sweep limit and crash-left temporary files may remain.

Session storage is a disposable cache: it does not fsync on each query. A crash
can lose the latest append, and readers ignore incomplete tails; compaction does
not truncate the published file in place. Lock timeout or I/O failure skips memory
without failing the search. Arbitrary same-user code and older binaries that do
not honor these checks are outside the concurrency guarantee. Older releases may
ignore new records that omit `pat`; rolling back can reset remembered context. `--no-session`
bypasses all session storage, but does not disable index or statistics writes.

Statistics use the same private-directory rules (see `references/STATS.md`),
except that a directory named by `GREEG_STATS_DIR` is refused rather than
chmodded when other users can access it. New index directories are created
`0700`, and every file greeg writes there `0600` whatever the umask: components,
manifest, lock, build directories, deltas, spill files and markers. Existing directories, including
a caller-chosen `--index-dir`, are never chmodded, so an index built by an older
release becomes private only as it is rebuilt.

## Staying fresh

The index has to reflect the working tree at query time, and there's no daemon
to keep it there.

* **macOS, large trees**: the manifest stores an FSEvents stream id. The query
  asks the kernel's persistent log which directories changed since then, and
  rescans only those. About 12 ms for a 200-file change set. The log's
  history ends at what the event service has processed, which can trail a
  write by milliseconds, so the read also watches an empty directory beside
  the index (never in the tree), writes a file there, and waits for that
  event: events arrive in order, so every earlier change has arrived too.
  Without it, an edit made just before a query was missed (3 of 10 queries a
  second after an edit on a 9,000-file tree). When the cookie cannot be
  written (`--no-persist`, a read-only index directory), the stored id is
  ahead of the system's (a reset event database) or was recorded for another
  one (the manifest keeps the root device's FSEvents UUID beside it: an index
  directory copied from another disk or machine), the log reports dropped
  events, an event names a directory that is neither the root as given nor
  below it (a root spelled through `/System/Volumes/Data`, which FSEvents
  reports by its short name; the cookie's own directory is expected), or the
  read passes its 40 ms cutoff, the stat pass below answers. A rename names
  only the parent directory, so the check stats the known directories, as well
  as the known files, below a directory whose entries moved, and lists again
  each one that differs from its record.
* **Gone directories**: both checks record a known directory they find gone
  with a zeroed stamp and a recheck mark, so it is listed again with its
  subdirectories when it returns, even unchanged.
* **Everywhere else**: a parallel `lstat` of every known file, comparing its
  whole stamp (size, mtime, ctime, inode and device), plus each directory's
  mtime, ctime, inode and device to catch additions and deletions. The
  change time catches an entry added while the directory's mtime was put
  back (`rsync -a`, `tar x`, `cp -a`) and a directory that a `chmod` made
  readable. A directory listed within its racy window (20 ms after its
  mtime or ctime, 2 s on file systems that keep whole seconds) is listed
  again by the next check, as such a file is read again, until a listing
  comes late enough to trust its stamp. Both checks also try the
  directories the build could not list (`UNKNOWN` in the skipped record):
  one that lists now is listed like a changed directory, since nothing an
  FSEvents check reads names a directory a `chmod` made readable; one that
  still cannot be listed is no change.
  41 ms for 66k files. Below about 8,000 files this beats FSEvents, whose
  stream setup costs ~11 ms no matter how small the tree.
* **Every query checks**: under `--fresh auto` each command runs the check
  once, even right after another one, so an edit is never missed. The cost is
  the stat pass above on every call (0.8 ms at 849 files, 41 ms at 66k). A
  command that reads the index more than once reuses that check: the
  relaxation ladder of a search that finds nothing, and `greeg show` with
  several locations. A rung checks again only when the first answer found
  changed files: their delta is deferred, so the index does not hold them
  yet. The manifest is verified as of when its check or build began reading
  the tree, not when it was published, so a change made while either ran is
  found by the next check. Only `--fresh none` answers without a check.
* **Files held open (macOS)**: macOS may post the content-modified event only
  when a file is closed, not when it is written, so the FSEvents check may not
  see text a process writes to a file it keeps open. In the freshness-checked
  modes (not `--fresh none`, which runs no check) three bounds limit that:
  a file named on the command line is stat'd before the index answers (when
  only that stat finds it changed, the detached step after the answer is
  `greeg index --refresh --stat-pass`, which runs the stat pass and publishes
  it, so a later search that does not name the file finds its text; it gives
  up after waiting 30 seconds for another refresh, and a later search that
  names the file starts it again, unless a build is running or a refresh that
  could not publish backs off); every
  FSEvents check also stats the files the delta segments hold, whether or not
  an event names their directory; and under `--fresh auto` the stat pass
  answers in place of the event check once the last stat pass is more than
  60 seconds old (`STAT_PASS_INTERVAL`, recorded in the manifest as
  `stat_pass_unix_ms`; a manifest without it counts as never). `--explain`
  shows the age of that stat pass when the event check answered. Under
  `--no-persist` nothing is published, so only a search that names the file,
  or one the stat pass answers, finds the text. What remains is this: text
  written to a file that is held open, was not named and is not yet in a
  delta segment is found under `--fresh auto` by the first search that runs
  more than 60 seconds after the last stat pass; `--fresh fsevents` has no
  such bound.

Only "not found", a file on the way (`ENOTDIR`), a symlink on the way
(`ELOOP`) or a path the tree cannot hold makes a known file deleted. Any
other stat error (a directory made
unreadable, `EIO` or `ESTALE` on a network mount) says nothing about the
file: that check publishes nothing, leaves the verification stamp as it was,
and a scan answers (reason `unreadable`). No build is queued: the first
check that reads the tree again publishes, and `greeg index` rebuilds without
the unreadable part.

A directory a walk could not list (the build's, or a check's listing of a
changed or new directory) is recorded as `UNKNOWN`, even when a later
listing succeeds, so its files are never taken for ignored ones. A file the
build could not read for a reason that may pass (`EIO`, `ESTALE`) is marked
for a recheck; one it cannot read as it is (gone, no permission, not a
regular file) is not, as a scan skips it too. An ignore file that cannot be
read leaves its directory `UNKNOWN`. Running out of descriptors or memory
(`EMFILE`, `ENFILE`, `ENOMEM`), or a listing error that names no directory,
fails a build rather than publish what it missed, and makes a check
unreliable.

A known file that is no longer a regular file (replaced by a symlink, FIFO
or device) counts as deleted, and added entries are indexed only when they
are regular files, as a scan would. Every file found below the root, by the
walk or in the index, is opened and stat'd relative to a descriptor of the
root, following no symlink in any component (`tree.rs`): a directory swapped
for a symlink cannot redirect a read, and its files count as deleted. macOS
11+ does this in one call (`O_NOFOLLOW_ANY`), Linux 5.6+ opens with
`openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`, and otherwise each
directory on the way is opened with `O_NOFOLLOW`. Where a stat cannot refuse
symlinks in one call (Linux), the freshness pass stats by name without
following the last component, and whatever lies below a known directory
that is gone or no longer a directory counts as deleted: the directory pass
already stats every known directory, so this adds no system call, where
opening each directory cost django +28 % per check. On macOS before 11 the
FSEvents check defers to this full pass. Files are
opened without blocking and checked to be regular. A path named on the
command line is resolved as given, symlinks included, as ripgrep does; only
what lies below it is read this way. The walk still lists directories by
path, so a swap that races it can put names from outside into a listing,
but their contents are not read.

Ignore files inside the tree are tracked like files. Ignore inputs outside
it (ancestor ignore files, the repository's `info/exclude`, the global git
excludes file and the git configuration that names it) are recorded as a
digest of their identity and timestamps in the manifest; a different digest
rebuilds the index and the query scans meanwhile. The repository directory
counts by identity only: git writes in it on every `add`, `commit` or index
refresh, and none of that changes which files are ignored. An index built
before this digest existed has none and is not checked until its next full
build (`greeg index` forces one).

A file's stamp is taken from the open descriptor before it is read, and
checked again after: a file that changed during the read, or since the walk
saw it, is marked and re-extracted by the next check. So is a file that
symbol extraction finds changed since the grams were read, or reads too soon
to tell. A stamp written less than 20 ms (2 s on file systems with
whole-second timestamps) before the read started could
survive a later write unchanged; a build re-reads such files once the window
has passed and keeps the mark only if the bytes differ, and a delta does the
same when the wait is under 25 ms. An mtime still ahead of the clock when the
stamp is judged, after the stat (`touch -t`, an unpacked archive), does not
count: a later write stamps the time it happens, and the ctime still moves,
so the window follows the ctime alone.
A ctime ahead of the clock (a clock stepped back) keeps the file marked
until the clock passes it and its window (20 ms or 2 s) has elapsed.

Restoring an edited file's mtime still moves its ctime, and an editor's
save-by-rename brings a new inode, so both are seen. On file systems that do
not keep inode numbers (some network and FUSE mounts), a check that finds more
than half of the indexed files changed only in inode switches the index to `stamp_mode: "no-ino"`, and
`greeg doctor` says so: an atomic replace that keeps size, mtime and ctime is
then missed. Metadata is not proof of equal bytes; `--no-index` scans the tree
when that matters.

A search that finds changes **answers first**. It drops the stale versions from
its candidates, reads the changed files directly, prints the answer, and only
then spawns a detached process to extract them and publish a delta segment.
You still get the working tree as it was at query time. The tree-sitter work is
what moved off the critical path. A verb that reads the index more than once
(`refs` looks definitions up after its search, `impact` adds the import graph
and the callers) applies the delta before its first read instead, since only
the read that ran the check knows which files changed; when the index cannot
answer, every read scans.

Some changes need a full rebuild, which greeg spawns while it answers the
query with a scan:

* an ignore file or ignore input changed (which files the walk yields);
* a file import resolution reads changed: one named `tsconfig.json`,
  `jsconfig.json`, `package.json`, `pnpm-workspace.yaml`, `Cargo.toml`,
  `pyproject.toml`, `setup.py` or `setup.cfg`, or a configuration an
  `extends` names, which may be one the walk does not index (`node_modules`);
  the build records a digest of those, as it does of the ignore inputs. Edges
  of files that did not change move with them, and a delta re-resolves only
  the files it re-extracts;
* the index was derived otherwise: with another set of extra languages (their
  spec, query or grammar file). Another greeg version builds in its own
  directory instead (above). The manifest records the derivation, and the name
  of every language code in the file table (`builtin:rust`,
  `extra:zig@<fingerprint>`);
* a threshold: more than 2,000 changed files, 16 accumulated deltas, or 5 % of
  the tree.

A check that finds added or deleted files resolves the stored imports of
unchanged Python, Rust, JavaScript and TypeScript files again against the new
file set (`fresh::reresolve`); resolution reads only an import's module and the
file set, both stored. A file whose import now names another file, or none,
joins the delta as if edited, so its edges match a clean build's: an import
that now resolves, one a new file shadows (`a.ts` beside `a.js`, `net.rs`
beside `net/mod.rs`), and one whose target was deleted, recreated or renamed.
Only imports that can reach a changed file are resolved (`Reach`): resolution
probes paths built from the module, so an import whose module names none of
the changed files' names resolves as before. The exceptions resolve every
import of their language: an added or deleted `__init__.py`, `mod.rs`,
`lib.rs` or `main.rs`, an `x.rs` beside a directory `x/`, and `.` or `..` in
JavaScript. A bare JavaScript import (an alias or a package name) also
resolves again when a changed file bears a name configuration fixes: an exact
`paths` target, a package's `main`, or the `index` and `main` files a package
falls back to. The build records those names in the manifest
(`resolver_names`). Kotlin resolution in a delta is approximate and is not
repeated: the manifest counts Kotlin files added or removed since the build,
and `map` says how many the graph may miss.

`map` needs the graph. When a rebuild is needed and the last build took under
2 s, it starts the rebuild at once and waits for it, up to 2 s (not under
`--fresh none`); otherwise, or when the wait runs out, it exits 2 with one
line naming the reason and the last build's time, `greeg: the import graph is
being rebuilt (reason: resolver-inputs, about 3s); retry, or run \`greeg
index\``, and under `--json` a footer whose `outcome` holds `"exit": 2` and
`"rebuilding": {"reason", "estimate_ms"}`. A freshness check that could not
read part of the tree gives reason `unreadable`, with no rebuild queued;
while a failed build backs off, an index that does not exist yet gives
`build-failed`.

When the index directory cannot be written (reason `read-only`), the inline
`fresh::apply` of a symbol verb fails. The verb answers from a scan instead of
exiting 2, and the first such query in a process says once on stderr: `greeg:
cannot write the index directory DIR (Permission denied (os error 13));
answering from a scan`. DIR is whichever directory `access(2)` refuses: the
index directory, else its current generation directory (`g-<epoch>`), where
deltas are written. `map` and `find` exit 2 with `"reason":"read-only"`, and
`map` does not wait for a rebuild that was never started. A detached refresh
that cannot publish writes `REFRESH_FAILED` (the `BuildFailure` shape, with
`"refresh": true`), a file of its own beside `BUILD_FAILED`, so a refresh never
removes or replaces a build's record. It backs off like a build, but only
refreshes wait for it: a failed build does not hold refreshes back, and a
refresh failure does not hold builds back. A refresh that publishes a delta
removes it, and so does a successful build. A refresh is spawned only when
`access(2)` with `W_OK | X_OK` accepts both the index directory and the
current generation directory (`g-<epoch>`): no record could be written where
the directory refuses, so no back-off could be kept. The first search after a
failure says so once on stderr. `doctor` prints whether the index
directory and its current generation directory can be written, and names the
one that cannot.

Symbol verbs are the exception. `def`, `refs` and `outline` need the changed
files' symbols, so they apply the delta inline before answering.

## Symbols and the import graph

Definitions come from tree-sitter queries written for greeg, modelled on
Sourcegraph's tag queries. The upstream `tags.scm` files are too coarse to tell
a method from a field.

A file in a built-in language that fails to parse falls back to anchored
regexes for that language. They find declarations (functions, classes, types)
but not every name the grammar does: an enum variant or a field, for example,
is missed. `def` answered by a scan (before the index exists, or with
`--no-index`) parses at most 200 of the files that hold the name with the
same extractor as the index, so within those files it finds the same variants
and fields. The scan's regex definition rules still answer in these cases:

- files the index does not extract: no grammar, binary, minified, lockfile,
  flagged huge, or over 4 MiB
- files past the first 200 that hold the name; on a relaxed rung, their
  entries take the name as the file spells it
- parsed files where the extractor finds no symbol of that name
- names with non-ASCII characters, which the extractor cuts at the first
  non-ASCII byte
- the without-word-boundary rung

On the case-insensitive, split-token and fuzzy rungs, a parsed file where the
extractor finds no accepted symbol keeps its regex hits, so a substring match
is still reported.

A runtime-loaded
language has no such regexes, so its file that fails to parse gives no symbols; neither does a file whose language has no grammar: the
symbol verbs find nothing in it, and `refs` lists its matches as `ident`.

A parse stops, and the file falls back, after a budget of parser work: 20,000
tree-sitter progress reports, about 2 MB of ordinary source. The budget counts
work, not time, so two builds of one tree extract the same symbols however
loaded the machine is. A 5 s clock stops only a parse that never ends. The
query-time parse of `--precise` keeps a 200 ms clock instead.

Imports are resolved to file ids at index time, per language: Python package
paths and relative dots, TypeScript/JavaScript through the nearest
`tsconfig.json` `paths` and `baseUrl` plus workspace packages, Rust `use` and
`mod` declarations against the crate layout, Kotlin through the package table.
Resolved imports become weighted graph edges. PageRank over that graph is what
makes a hub file outrank a leaf in every ranked answer.

The verbs read this directly. `refs` is a word-bounded search grouped by kind.
`callers` is `refs` filtered to calls and keyed by the *enclosing function*, so
you get back a list of functions instead of a list of lines. `impls` reads the
supertype lists: from the index, or on a scan by parsing every file that
mentions the name, so both list the same implementations. `impact` grades each file that uses the name by its
evidence:
- LIKELY AFFECTED: a call, type use or import, in a source file that is a
  definition's file, imports one, or imports a module that does (a
  re-export);
- POSSIBLE: any other use in source: a call without that import link, or a
  member or bare-name use;
- REVIEW: tests, demoted files, files without a grammar, comments and
  strings.

The link comes from the index's import graph. It shows the file depends on
a file that defines the name, not which definition a call binds to: with
several definitions, a link to any of them counts. A scan has no import
graph, so nothing is likely affected there, and the header says so. Its
`callers by name` section matches calls by name.

`impact --diff` starts from git instead of a name (`change.rs`). One
`git diff -U0 -M --relative` against the base gives the changed files and
their changed line ranges on both sides; `git ls-files --others` adds the
untracked files. The old side of each file is read with one
`git cat-file --batch`, the new side from the working tree (from the git
index under `--staged`); git runs without optional locks, so nothing in
`.git` is written. Both sides are parsed by the symbol extractor, each
changed line is charged to the innermost definition holding it, and the
definitions are matched by kind, enclosing names and name: one on both
sides changed its signature (the declaration up to its body) or only its
body; one on a single side was added or removed, and the only removed and
the only added definition of a kind in one scope count as a rename.
`impact_diff.rs` then searches each breaking change's old name with the
kinds that can depend on its definition, skips the hits on changed lines,
and lists other definitions of the name: a use found by name may be of any
of them. A removed or renamed function, macro or type also counts its name
used as a value (`ident` hits: a callback argument, a list element,
`isinstance(x, T)`, a unit struct expression, except on a line that holds an
import and on a binding site: after `let`, `let mut`, `val`, `var`, `for` or
`as`, before an assignment `=`, or a top-level parameter in the parameter
list of a `def`, `fn`, `fun` or `function` line, but not a pattern such as
`let Point { x, .. }`; a binding line counts only through another
occurrence of the name, classified as its own kind); these uses are
`direct` and the text lists them under
`named as a value`, counted before the site list is cut. A method is never
named by a bare identifier, so its `ident` hits are not searched. A string hit inside an interpolation (`${…}`, a Python f-string's
`{…}`) counts as code.

`find` answers a question in plain words from the same index, with no
model and nothing more on disk (`find.rs`). The question's words are cut
into identifier pieces, as `split_tokens` cuts names. One pass over every
segment's word dictionary finds the words that hold each piece. A file's
term frequency is the number of its distinct words holding the piece: the
word postings record which files hold a word, not how often. Definition
names come from the symbol table's token index, and path pieces from the
file table. BM25 (k1 1.2, b 0.75, file size as the length) then scores each
piece, adding 1 for a definition and 3 for a path segment that holds it. The
sum is multiplied by the location weight and `1 + 0.5·√rank`. These weights
were fixed on the development split of a frozen evaluation and nowhere
else. Per-file tables are dense arrays indexed by file id, reset after each
piece, so a question costs a few passes over the file and word tables:
p95 41 ms on TypeScript-5.9 (73k files) and 14 ms on django, warm.

Cross-file type resolution here is heuristic. It's a set of import-graph rules,
not a compiler, so where it matters the output carries a confidence, and
`--precise` tightens classification on the files actually shown.

## What the output means

Ranked text is grouped by file, with the path printed once:

```
django/db/models/manager.py
  150 def   def get_queryset(self):        ‹ BaseManager
  212 call  return self.get_queryset()     ‹ BaseManager.all
```

The column after the line number is the hit kind, and `‹` names the enclosing
symbol. A row that *is* a definition names its parent, never itself.

The footer is a contract, and the tests in `crates/greeg/tests/cli.rs` assert
it:

* A complete answer (every hit shown, nothing skipped, matched as asked) ends
  with just `N hits · M files`. `no hits` is bare. Those counts say the output
  is whole, and anything more would be 5 tokens that change nothing about what
  you do next.
* Everything else is accounted for: `shown/total hits · shown/total files`,
  `N files demoted (hits)`, `skipped N binary, N binary tails, N huge, N
  unreadable` (each only when non-zero), `matched <rung>` when the ladder relaxed the query,
  `index not checked for changes` when the index answered under
  `--fresh none`, and `~N tokens`.
* `next:` suggests flags only, never a different pattern.

Symbol verbs, `outline` and `map` end the same way, with one outcome line
before `next:`. It names what the budget cut (`3/23 definitions`, `4/14
directories · 5/378 files`), a relaxed match, an unchecked index, files
skipped for exceeding `--max-filesize` (`skipped 1 huge file`), files
and directories that could not be read (`skipped 2 unreadable`), names a
fixed limit left out (`called by: first 12 callers, 12 names each`), and how
to see the rest (`raise --budget`). A complete, exact, checked answer has no
outcome line. Inside the answer, a cut group ends with `+N more` where its
rows stop. `show` states a clipped body inside it (`… N more lines to L`),
and its outcome line only reports an unchecked index.

Unreadable paths are recorded where they fail: `process_file` notes a file
whose open or read fails, and each walk closure notes a directory it cannot
list, both in `StatsAcc`, which `finish_acc` turns into `Stats::unreadable`
(a path that vanished is left out). `Outcome` and the footers count them, and
`Outcome::exit_code` returns 2. The CLI names the first 20 on stderr in path
order before it exits, unless `--no-messages` is given. Running out of
descriptors or memory (`EMFILE`, `ENFILE`, `ENOMEM`, the test the index build
uses) is fatal: an open is retried once, then the query fails with an error
naming the resource, since an answer without those files would be wrong.

A verb's answer fits its budget in the format it is written: text, or
JSON by its own size. Each verb has a row allowance (rows, lines or body
lines); the answer is rendered, its tokens estimated, and the largest
allowance whose rendering fits is kept. Allowance 0 is the floor, written
even when the budget is smaller: header, counts, outcome and `next:` in text;
header, counts and footer in JSON. A search's JSON is fitted by shaping it to
smaller budgets until it fits. `cli.rs` `verb_text_fits_its_budget` and `json_fits_its_budget`
check it.

`--max-bytes N` is a second ceiling, on stdout's bytes, in every format but
`--json=rg`, which refuses it (`0`, the default, sets none). A verb is fitted again
within both, by the same search as for the budget alone (so it can miss an
allowance where a completed group drops its `+N more` line); a shaped search is
shaped again to smaller budgets until its output fits. `-l`, `-c`, `--budget 0` and stdin keep their first results
(`Report::keep`). The cut is the outcome's (`byte_cut`, `truncated_by: bytes`)
and its hint names `--max-bytes`; a verb's names `--budget` too when the budget
had cut rows first (its allowance, or a row limit drawn from the budget), and a
search keeps its shape's hints but `--budget` only when the budget had cut it; a floor larger than the ceiling is exit 2
with nothing written. `cli.rs` `max_bytes_bounds_stdout` checks every format.

`tokens::estimate` is the one token estimate, for search shaping, verb
fitting, the footer and statistics. It splits text into o200k_base's
pre-tokenizer pieces (ASCII rules; other bytes count as punctuation) and
weights each piece by kind and length. The weights were fitted on 716 search
and verb outputs, text and JSON, from seven corpora.

The line counts the rows of the text. These can differ from `--json=greeg`:
each format counts the rows it fits, and JSON rows cost more tokens than
text rows; `refs` text folds import hits into its `imported by` line, which
accounts for all of them. `cli.rs` `text_states_its_outcome_as_json_does` checks that both
formats say the same about exit status, cuts, relaxed matches and freshness.

A bare identifier is answered as a whole word. Matches inside *longer*
identifiers stop competing for answer lines and collapse into one `related`
line naming them with their file counts. If nothing in the searched scope (its paths, globs and
types) matches the whole word, those near-misses become the answer instead,
even when a file outside the scope holds the word.

### Binary files

greeg reads a file as ripgrep reads one it finds by walking:
- A NUL byte in the first 64 KiB makes the file binary: it is skipped and
  counted (`skipped N binary`). The 64 KiB start after a UTF-8 BOM, as
  ripgrep strips the BOM before its first read.
- A later NUL ends the search at the start of its line. The matches before it
  are kept and none after it is reported. With `--budget 0` the file's lines
  end with ripgrep's `PATH: WARNING: stopped searching binary file after match
  (found "\0" byte around offset N)`. The JSON dialects give the NUL's offset
  as `binary_offset`, and the footer counts the file as a `binary tail`.

The rule is the same in both backends, with `-U`, and on stdin. ripgrep stops
at the start of the read that holds the NUL, not at its line. Its first read
is 64 KiB, but a thread's buffer grows with the long lines it has seen and
does not shrink for the next file, so it can report fewer matches before the
NUL, and which ones depends on the files searched before. Three copies of
one file can answer differently. Also:
- `rg -c` prints no count for such a file; greeg counts the lines it searched.
- ripgrep searches a file named on the command line, and stdin, past a NUL,
  printing `binary file matches` in place of a match after it; greeg reads
  them as it reads a walked file.

### Unbudgeted answers stream

A `--budget 0` content search (text, `--json=rg` or `--json=greeg`, without
`--max-bytes`, `--explain` or `--matching discover`)
writes each matched file once the files before it in path order are written,
so memory is bounded by the files in flight, each holding at most 1,024
match records plus its source bytes, whatever the number of matches printed:
a broad query on TypeScript keeps about 200 MB instead of 1.7 GB. A file with
more matches than that is handed over in parts while it is searched: the
worker on the next file in path order sends its parts to the writer as it goes,
and a worker on a later file waits with one part held. A part keeps back its
last lines, the next matches its after-context can reach, so context is
printed once and a context line that matches is shown as a match. A native
`begin` shows the file's whole count, so a file that fills its first part is
counted once more before it is handed over. Files are read by
several threads, in chunks of 32, and at most a few chunks are held ahead of
the one being written. A scan of one root reads while it walks, its walk
sorted by name, and the walk stops when the output fails. Several roots are
walked first, then sorted, so their paths are held at once: one per file
walked, not per match. The index orders its candidates the same way and
checks each file before it is written. A failed check, also one on a
candidate that does not match, answers again from a scan while no file is
written, and otherwise ends the run with exit 2 as incomplete. The footer is
the sum of what was written, and the output is byte for byte what the whole
answer would have been.

### JSON output

`--json=greeg` is greeg's own format, schema 2, for searches and verbs,
specified in [JSON.md](JSON.md): typed `{type, data}` records after a header,
paths and content as `{"text"}` or `{"bytes"}`, each file's encoding and
offset coordinates, and an `outcome` in every footer. A non-zero `--budget`
bounds its own estimated tokens once its smallest answer fits (that answer is
written regardless), `--budget 0` writes everything, and
`outcome.truncated_by` says what cut it: the budget, `--max-bytes`, or a
verb's fixed limit (`cap`). Serde structs in `json_native.rs` define it.

Bare `--json` is `--json=greeg` for searches and the symbol verbs; commands
with a JSON report of their own (`stats`, `index --status`) keep it.
`--json=legacy`, what bare `--json` meant through 0.10, was removed in 0.12.1
([migrating](JSON.md#migrating-from-bare---json)): each occurrence, even one
a later `--json` would override, exits 2 before any work, naming `--json`.

`--json=rg` is ripgrep's dialect, and nothing else:
- `begin`, `match`, `context`, `end` and `summary` records with the fields
  ripgrep 15 prints, for every match. It has no budget, and `--budget` with
  it exits 2, as does a command (`def --json=rg`).
- `-U` exits 2: ripgrep prints a match across lines as one record, and
  greeg's hits are single lines.
- Offsets are ripgrep's: from the start of the decoded stream, after a UTF-8
  BOM, UTF-16 transcoded.
- `-l` and `-c` print text, as `rg --json -l` does. Exit status is 0, 1 or 2.
- Files come in path order (`--sort path`).
- Without `--max-filesize`, files of any size are searched, as in ripgrep.
  Other formats keep the 4 MiB default.
- Timings differ: only the whole query is timed (`summary.elapsed_total`);
  per-file and summed search times are 0.
- `searches` and `bytes_searched` count what greeg read (the decoded bytes),
  which an index makes less than what ripgrep reads.
- Paths are relative to the root (`a.txt`), where ripgrep prefixes the path it
  was given (`./a.txt` for `.`), as in every other format.
- A NUL byte ends a file's search as described under
  [Binary files](#binary-files); `end.binary_offset` is its offset, in these
  coordinates.

`bench/matching.py` checks every search case under `--json=rg` against
`rg --json` byte for byte, timings aside, in both backends.

`--sort path` orders as `rg --sort path` does: by name within each directory,
so `a/x` comes before `a-b/x`.

## Languages

Python, TypeScript/TSX, JavaScript, Rust and Kotlin ship compiled in with
tree-sitter grammars. Every other language, until a grammar is added for it
as described below, gets text search, ranking and budgeting only: no symbols,
no hit kinds (each hit is an `ident`), no enclosing symbol and no import
edges. `def`, `callers`, `impls` and `refs` find nothing classified in such
files. A matching file counts as one without a grammar only when its
extension, in any case, is on `CODE_WITHOUT_GRAMMAR` in `greeg-lang`
(`.go`, `.java`, `.c`, …); files without an extension, dotfiles and other
text files do not. `refs` without `--kind` notes such files from its own
search whenever there are any. `def`, `callers`, `impls` and `refs --kind`
run a word-bounded search of the name for them only when they found
nothing, so an answer costs no extra search. The note reads
`1 matching file has no grammar (go)` on the outcome line, the footer
carries `no_grammar`, and `def`'s `next:` suggests `greeg NAME`, not
`--kind def`. The same search runs for the index and for a scan, so both
backends print the same note. `outline` of such a file prints `0 symbols` with the
same note and exits `0`, from the index and from a scan alike.

You can add one without rebuilding greeg. Drop `spec.toml`, a compiled
`grammar.so`/`.dylib` and a `tags.scm` using greeg's capture names into
`~/.config/greeg/lang/<name>/`, then run `greeg lang check DIR` to validate
coverage against your fixtures.

## When things go wrong

The index is a cache, and the failures below end in a correct answer.
Every answer is complete before its first byte is written: the index
snapshot is closed by then (debug builds panic on any use of the index after
it), so each failure is recovered from at most once, by answering again
without the index. The exception is a `--budget 0` content search, which is
written as it is found (see [Unbudgeted answers stream](#unbudgeted-answers-stream)):
a failure before its first file recovers the same way, and one after it ends
the run with exit 2 and a message that the output is incomplete.

A panic anywhere in the index path is caught, degrades to a scan, and queues a
background rebuild (not under `--no-persist`), for search and for every verb
that has a scan answer (`def`, `refs`, `callers`, `impls`, `impact`,
`impact --diff`, `outline`, `show`). A verb's panic counts as the index's
only when its scan answer then succeeds; one in the scan too is raised as
it is, and the index is kept. `map` and `find` have no scan answer: a panic
after they open the index exits 2 with the rebuild error a missing index
gives (`outcome.rebuilding`), with reason `corrupt`. `GREEG_DEBUG_PANIC`
makes opening an index panic, for the recovery tests. A block whose digest does not match, a dictionary entry
or posting list changed without changing its length included, marks the
index corrupt: the query is answered again from a scan before anything is
printed, a rebuild is queued, and no delta is published from it. A posting
list that does not decode reads as "every file" and marks the index for
rebuild; a superset is harmless, because verification runs the real matcher
anyway. A truncated component fails to open and triggers a rebuild,
unless the snapshot changed while it was opened. Marking an index corrupt
marks the manifest unusable, only if it still names the snapshot the reader
opened; the rebuild that follows retires that build like any other.
A `SIGBUS` from a file truncated under an active mmap re-executes the same
command once with `--no-index`, which rebuilds the index. A run that cannot
be repeated ends with exit 2 and a message instead: one that already
recovered, one that read stdin, and one that started its output, which
reports it as incomplete rather than print its rows twice. A format-version
mismatch rebuilds. There's no
migration code, by design.

A detached refresh that cannot publish its delta is recorded in
`REFRESH_FAILED`, apart from a failed build's `BUILD_FAILED`, and no refresh
is spawned while that record backs off, or when the index directory or its
current generation directory fails the `W_OK | X_OK` probe. The searches in
between answer the changed files from disk.

## Design decisions

| Decision | Chosen | Instead of | Why |
|---|---|---|---|
| Process model | short-lived process per query | a resident server | warm queries are 3–10 ms; a daemon is a lot of code to keep an index and a filesystem in step, and buys nothing at that latency |
| Posting granularity | one bitmap per file | positional postings | the file has to be opened anyway to print; 3× smaller |
| Identifier queries | whole-word postings beside the trigrams | sparse or variable-length grams | measured: every sparse variant was larger *and* slower to build; word postings cut candidate reads 15× on the queries agents actually ask |
| Call/type kinds | byte rules at query time | stored spans for every call | spans for every call site would roughly double the index; the rules are O(1) and `--precise` exists for when they are not enough |
| Index location | user cache directory | `.greeg/` in the repository | never dirties the tree, survives `git clean`, no `.gitignore` edits |
| Freshness | stat pass, or the OS change log | a mandatory watcher process | zero setup is the whole point, and the measured cost is tens of milliseconds |
| Post-edit search | answer first, publish the update after | apply the update, then answer | the inline update cost 28–150 ms on every search after an edit |
| Delta durability | no fsync on delta segments | fsync every publish | `F_FULLFSYNC` was 4–5 ms of the 28 ms an edit cost the next query, and the index is a cache: a torn delta simply rebuilds |
| Demoted files | ranked down, always counted | filtered out | an agent that can't see test code can't reason about test failures; the footer says what got pushed down and how to bring it back |
| Cross-file resolution | import-graph heuristics | stack-graphs | archived upstream, no Kotlin or Rust support |
| Reader threads on macOS | 4 | all cores | measured 3× faster on 66k small files; kernel lock contention dominates |
| Serialization | hand-laid fixed-width tables over mmap | a serialization framework | zero-copy, with no framework churn or format instability, for what are 4 flat tables |
| Unsupported flags | exit 2 | accept and ignore | `-a` asks for binary files the index doesn't hold, so answering without them is a wrong answer dressed as a cosmetic one |
| Type filters | ripgrep's own type definitions | greeg's language table | parity means rg's rules, including its glob precedence |
| Extra languages | `dlopen` a user-compiled parser | WASM grammars or a plugin format | no new dependencies; the tree-sitter C ABI is stable |

## Measuring it

`crates/greeg/tests/known_gaps.rs` holds reproduced defects that are not fixed
yet. Each test asserts the intended behavior and is ignored; CI runs them with
`--ignored` and fails if one passes, so the fix that closes a gap also removes
its `#[ignore]`. List them with `cargo test --test known_gaps -- --ignored`.

`fuzz/` holds four fuzz targets, built on nightly with `cargo fuzz`: the query
planner never loses a match (`regex_plan`), index components read from any
bytes fail or read without a panic (`index_decode`), a rewritten `rg` command
splits back into its own words (`shell_rewrite`), and lexing and symbol
extraction keep their spans inside the source (`lang_extract`). Each starts
from the seeds in `fuzz/seeds/` (`python3 fuzz/seeds.py` writes them again).
Run one with `cargo +nightly fuzz run regex_plan fuzz/corpus/regex_plan
fuzz/seeds/regex_plan`: new inputs go to the first directory, which git
ignores. The `fuzz` workflow runs them all on demand.

`bench/bench.py` drives the benchmark protocol: pinned corpora, hyperfine runs
against `grep`, `rg` and `rg -j4`, an accuracy oracle scored against SCIP
indexes (`rust-analyzer`, `scip-python`, `scip-typescript`), and regression
gates keyed by host, so a laptop records its numbers but only the reference
machine can fail the build.

Paired reports are registered in `bench/reports.toml`: filenames, titles, order
within each section, optional analysis and configuration recheck relationships.
Use optional `notes` for measurement-specific interpretation and limits; headings
render them without adding branches for individual runs.
`bench/hook_config.py --suite skills` measures skill lifecycle and configuration together; the default
suite retains its configuration fixtures. Both it and `bench/hooks.py` record
execution start/completion timestamps in new result files.
Set `pr` to the positive number of the originating greeg PR once known; rendered
headings link to it. Omit it for unpublished measurements.
Record `measured_at` as an unquoted TOML offset datetime (for example,
`2026-09-23T11:35:57Z`) with `timestamp_source = "measurement"` for a known
execution time. For historical results without one, use the committer timestamp
of the first commit adding the dataset (follow renames), set
`timestamp_source = "first_commit"`, and include its full SHA in `timestamp_commit`.
Reports normalize times to UTC and explicitly label these commit dates as estimates,
not recorded execution times. Omit all three fields if neither time is known;
partial metadata and datetimes without a timezone are rejected. Other measurement
metadata stays in the raw results.
Add measurements to `hook`, `hook_config`, `session` or `matching_review` there without
changing renderers; `matching` and `matching_recheck` each allow exactly one dataset.
`bench/report_catalog.py` validates the catalog and report-facing fields for
matching, hook, installer and session protocols 1/2, and reads each dataset once
per render. The session harness emits protocol 2. Session rows require search
equality for a passing storage/search contract and reuse the shared latency/token tables. New measurement
families need a documented schema, validator and renderer; new runs within an
existing family need only catalog entries.
Unknown result metadata is allowed; unknown catalog options and protocols fail.
Missing files and valid empty result arrays produce no section. Present invalid
JSON, duplicate fields, invalid types or missing required fields stop the report
with a filename/field diagnostic before writing the output. Explicit null timings
remain unmeasured; failed or undefined timing pairs produce no comparison.
Validation does not recompute raw-sample statistics or verify binary contents;
legacy speed, oracle and disposable-corpus schemas remain outside this validator.

`bench/reporting.py` shares table formatting, links and latency thresholds;
`bench/bench.py` retains protocol-specific rendering and explanations.
Configuration recheck identity claims require both datasets and matching recorded
binary digests. No process-wide result cache is retained between renders.

`bench/parity.py` checks that greeg's match set equals ripgrep's across every
corpus and query family, in both indexed and scan mode. `bench/soak.py` fires
randomized queries at randomized edits.
`bench/index_costs.py` compares two binaries' build, disk, RSS, open,
freshness and post-edit refresh costs on disposable corpus snapshots.

Results and method: [BENCH.md](BENCH.md). Usage statistics: [STATS.md](STATS.md).
Raw results live in [`bench/results/`](../bench/results/). For measurements on
your own agent traffic, see [the README](../README.md#is-it-actually-helping).
