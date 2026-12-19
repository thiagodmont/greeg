//! greeg CLI: ripgrep-compatible surface, symbol verbs, shaped output for agents.

mod budget;
mod capabilities;
mod doctor;
mod explain;
mod hook;
mod hook_config;
mod hook_skill;
mod json_native;
mod rewrite;
#[cfg(test)]
mod shell_rewrite_tests;
mod stats;
mod stream;
mod verbs_out;

use anyhow::Result;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use greeg_query::outcome::Outcome;
use greeg_query::shape::{Layout, Report, ShownFile};
use greeg_query::{HitKind, MatchingPolicy, Mode, Options, ScanResult};
use std::io::{BufWriter, Write};
use std::path::PathBuf;

const EXAMPLES: &str = "\
Examples:
  greeg get_queryset                ranked hits grouped by file, definitions first, ~2k tokens
  greeg -w respond -t kt -l
  greeg \"fn poll_read\" --budget 400   phrase; budget in tokens (0 = unlimited, rg-shaped path:line:text)
  greeg budget low                  save a default budget: low, medium, high, none or a number
  greeg def JoinHandle              where is it defined (signature, doc, reachability)
  greeg refs Semaphore              references grouped by kind (call, type, import, …)
  greeg callers spawn_blocking --depth 2
  greeg outline src/lib.rs          symbols of one file as a tree
  greeg show src/lib.rs:120         the definition enclosing a line, whole (def NAME --mode block: bodies)
  greeg map src/                    important files by import PageRank
  greeg impact get_queryset         files that use it, graded by evidence
  greeg impact --diff               what the uncommitted changes touch, and where it is used
  greeg find where retries back off files for a question in plain words
  greeg -e def --kind def           a pattern that looks like a verb

Reading the output: one header line per file (`path [test]`), then
`line kind text  ‹ container` beneath it; the container is the enclosing
`Class.method` (full chain with --chain). Kinds: def import call type member
ident (blank) doc comment string. Tests/vendored/generated files are demoted, never
hidden; the footer says what was cut and suggests flags for the next query.
Exit 1 = no hits for the pattern as given (a relaxed match is reported, exit 1).
The index builds itself in the background on first use; `greeg doctor` shows it.";

#[derive(Parser, Debug)]
#[command(name = "greeg", version = stats::VERSION, about = "A grep for coding agents: syntax-aware, ranked, budgeted. Accepts ripgrep flags.", after_help = EXAMPLES, disable_help_subcommand = true, disable_help_flag = true, args_override_self = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// Regex pattern (ripgrep syntax). Use -F for a literal, -e for a pattern that looks like a verb.
    pattern: Option<String>,
    /// Paths to search (default: current directory; stdin when piped and no path is given)
    paths: Vec<PathBuf>,
    /// Pattern (repeatable: patterns are joined as alternatives; use when the pattern starts with `-` or equals a verb name)
    #[arg(
        short = 'e',
        long = "regexp",
        value_name = "PATTERN",
        allow_hyphen_values = true,
        num_args = 1
    )]
    regexp: Vec<String>,

    #[command(flatten)]
    common: Common,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum JsonDialect {
    /// Removed; refused with the flag that replaces it
    #[value(hide = true)]
    Legacy,
    /// ripgrep's records and semantics only: every match, no budget
    Rg,
    /// greeg's own records, schema 2: typed, byte-safe, shaped by the budget
    Greeg,
    /// Bare `--json`: `greeg` for searches and the verbs, and a command's own
    /// JSON for the others
    #[value(hide = true)]
    Default,
}

/// Each `--json=legacy` is refused as it is parsed, so a later `--json` cannot
/// override it.
fn refuse_legacy(d: JsonDialect) -> Result<JsonDialect, &'static str> {
    match d {
        JsonDialect::Legacy => {
            Err("--json=legacy was removed in 0.12.1; --json (greeg's records) replaces it")
        }
        d => Ok(d),
    }
}

/// Flags shared by search and the verbs (accepted before or after a verb).
#[derive(Args, Debug, Clone)]
struct Common {
    /// Print help
    #[arg(long = "help", action = ArgAction::Help, global = true)]
    _help: Option<bool>,

    // ---- ripgrep-compatible ----
    // as in ripgrep, the last of -i/-S/-s and of -w/-x wins
    /// Case-insensitive search
    #[arg(short = 'i', long = "ignore-case", global = true, overrides_with_all = ["smart_case", "case_sensitive"])]
    ignore_case: bool,
    /// Smart case: insensitive unless the pattern has uppercase
    #[arg(short = 'S', long = "smart-case", global = true, overrides_with_all = ["ignore_case", "case_sensitive"])]
    smart_case: bool,
    /// Case-sensitive search (default)
    #[arg(short = 's', long = "case-sensitive", global = true, overrides_with_all = ["ignore_case", "smart_case"])]
    case_sensitive: bool,
    /// Only match whole words
    #[arg(
        short = 'w',
        long = "word-regexp",
        global = true,
        overrides_with = "line_regexp"
    )]
    word: bool,
    /// Only match whole lines
    #[arg(
        short = 'x',
        long = "line-regexp",
        global = true,
        overrides_with = "word"
    )]
    line_regexp: bool,
    /// Treat the pattern as a literal string
    #[arg(short = 'F', long = "fixed-strings", global = true)]
    fixed_strings: bool,
    /// Multiline matching
    #[arg(short = 'U', long = "multiline", global = true)]
    multiline: bool,
    /// Show line numbers (always on in ranked output; for stdin as in ripgrep)
    #[arg(short = 'n', long = "line-number", action = ArgAction::SetTrue, global = true)]
    line_number: bool,
    /// Only print paths with matches (one bare path per line)
    #[arg(short = 'l', long = "files-with-matches", global = true)]
    files_with_matches: bool,
    /// Only print the count of matching lines per file (`path:count`)
    #[arg(short = 'c', long = "count", global = true)]
    count: bool,
    /// Lines of context after each hit
    #[arg(short = 'A', long = "after-context", value_name = "N", global = true)]
    after: Option<usize>,
    /// Lines of context before each hit
    #[arg(short = 'B', long = "before-context", value_name = "N", global = true)]
    before: Option<usize>,
    /// Lines of context around each hit
    #[arg(short = 'C', long = "context", value_name = "N", global = true)]
    context: Option<usize>,
    /// Include or exclude files by glob (prefix ! to exclude)
    #[arg(short = 'g', long = "glob", value_name = "GLOB", global = true)]
    globs: Vec<String>,
    /// Skip files (not directories) whose name matches a glob: grep's `--exclude`
    #[arg(
        long = "exclude-files",
        value_name = "GLOB",
        global = true,
        hide = true
    )]
    exclude_files: Vec<String>,
    /// Only search files of a language: py rs js ts kt (or full names)
    #[arg(short = 't', long = "type", value_name = "TYPE", global = true)]
    types: Vec<String>,
    /// Exclude files of a language
    #[arg(short = 'T', long = "type-not", value_name = "TYPE", global = true)]
    types_not: Vec<String>,
    /// Do not respect .gitignore / .ignore
    #[arg(long = "no-ignore", global = true)]
    no_ignore: bool,
    /// Search hidden files and directories
    #[arg(long = "hidden", global = true)]
    hidden: bool,
    /// Reader threads (default: 4 on macOS, all cores elsewhere)
    #[arg(short = 'j', long = "threads", default_value_t = 0, global = true)]
    threads: usize,
    /// Clip lines longer than N columns around the match (0 = never)
    #[arg(long = "max-columns", default_value_t = 200, global = true)]
    max_columns: usize,
    /// Skip files larger than this many bytes [default: 4194304; no limit
    /// under `--json=rg`]
    #[arg(long = "max-filesize", global = true)]
    max_filesize: Option<u64>,
    /// JSON Lines output. `--json=greeg`: greeg's own records, schema 2.
    /// `--json=rg`: exactly ripgrep's records and semantics. Bare `--json` is
    /// `greeg`
    #[arg(
        long = "json",
        global = true,
        value_name = "DIALECT",
        value_parser = clap::builder::TypedValueParser::try_map(clap::builder::EnumValueParser::<JsonDialect>::new(), refuse_legacy),
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "default"
    )]
    json_dialect: Option<JsonDialect>,
    /// Sort output: `path` (for -l, -c and --budget 0); other kinds are ignored
    #[arg(long = "sort", value_name = "KIND", global = true)]
    sort: Option<String>,

    // ---- ripgrep flags accepted for compatibility and ignored ----
    #[arg(short = 'N', long = "no-line-number", global = true, hide = true)]
    _no_line_number: bool,
    #[arg(short = 'H', long = "with-filename", global = true, hide = true)]
    _with_filename: bool,
    #[arg(short = 'h', long = "no-filename", global = true, hide = true)]
    _no_filename: bool,
    #[arg(long = "heading", global = true, hide = true)]
    _heading: bool,
    #[arg(long = "no-heading", global = true, hide = true)]
    _no_heading: bool,
    #[arg(long = "color", value_name = "WHEN", global = true, hide = true)]
    _color: Option<String>,
    #[arg(long = "colors", value_name = "SPEC", global = true, hide = true)]
    _colors: Vec<String>,
    #[arg(short = 'p', long = "pretty", global = true, hide = true)]
    _pretty: bool,
    #[arg(long = "column", global = true, hide = true)]
    _column: bool,
    #[arg(long = "no-column", global = true, hide = true)]
    _no_column: bool,
    #[arg(long = "sortr", value_name = "KIND", global = true, hide = true)]
    sortr: Option<String>,
    #[arg(long = "no-messages", global = true, hide = true)]
    _no_messages: bool,
    #[arg(long = "trim", global = true, hide = true)]
    _trim: bool,
    #[arg(long = "line-buffered", global = true, hide = true)]
    _line_buffered: bool,
    #[arg(long = "block-buffered", global = true, hide = true)]
    _block_buffered: bool,
    /// -u: --no-ignore; -uu: --no-ignore --hidden. `-uuu` also means `--text`
    /// in ripgrep, which greeg rejects rather than answers wrongly (see `text`).
    #[arg(short = 'u', long = "unrestricted", action = ArgAction::Count, global = true, hide = true)]
    unrestricted: u8,
    /// Search binary files as text. greeg's index never holds them and its
    /// scan mode stops at the first NUL, so accepting this flag would drop
    /// matches ripgrep reports. Rejected with exit 2 instead of ignored.
    #[arg(short = 'a', long = "text", global = true, hide = true)]
    text: bool,
    #[arg(long = "no-config", global = true, hide = true)]
    _no_config: bool,

    // ---- greeg ----
    /// Output token budget: low (1000), medium (2000), high (5000), none (0 = unlimited, rg-shaped `path:line:text` in path order) or a number. Default: `greeg budget`, else 2000
    #[arg(long = "budget", global = true, value_name = "LEVEL|N", value_parser = budget::parse)]
    budget_arg: Option<usize>,
    /// Print what this build supports (commands, flags, JSON dialects, budget levels, languages) as one JSON record, and exit
    #[arg(long = "capabilities")]
    capabilities: bool,
    /// Say what an answer was built from: index use, freshness, candidates, filters, ranking terms (a JSON `explain` record, or stderr lines); searches and the symbol verbs
    #[arg(long = "explain", global = true)]
    explain: bool,
    /// Hard ceiling on stdout bytes for searches and verbs: whole lines and records only, cut noted in the outcome; exit 2 when the smallest answer does not fit
    #[arg(long = "max-bytes", global = true, value_name = "N")]
    max_bytes: Option<usize>,
    /// Output mode: files | outline | content | block
    #[arg(long = "mode", default_value = "content", global = true)]
    mode: String,
    /// Bias ranking toward these paths (repeatable)
    #[arg(long = "near", value_name = "PATH", global = true)]
    near: Vec<String>,
    /// Exclude test files entirely
    #[arg(long = "no-tests", global = true)]
    no_tests: bool,
    /// Exclude vendored files entirely
    #[arg(long = "no-vendored", global = true)]
    no_vendored: bool,
    /// Exclude generated, minified and lock files entirely
    #[arg(long = "no-generated", global = true)]
    no_generated: bool,
    /// Disable demotion of tests/vendored/generated files
    #[arg(long = "all", global = true)]
    all: bool,
    /// Only hits of these kinds: def import call type member ident doc comment string (comma-separated)
    #[arg(long = "kind", value_name = "KINDS", global = true)]
    kind: Option<String>,
    /// Matching policy: exact (no relaxation) or discover (retry empty answers).
    /// Default: exact for -l, -c, --mode files|count, --budget 0 and --json; discover for ranked text.
    #[arg(long, value_parser = ["exact", "discover"], global = true)]
    matching: Option<String>,
    /// Legacy spelling of --matching exact (conflicts with --matching)
    #[arg(long = "no-ladder", conflicts_with = "matching", global = true)]
    no_ladder: bool,
    /// Maximum hits shown per file
    #[arg(long = "per-file", default_value_t = 4, global = true)]
    per_file: usize,
    /// Show the full enclosing chain (`Outer › Inner › fn`) instead of the last container
    #[arg(long = "chain", global = true)]
    chain: bool,
    /// Root directory paths are reported relative to
    #[arg(long = "root", global = true)]
    root: Option<PathBuf>,
    /// Print scan statistics to stderr and timings in the footer
    #[arg(long = "stats", global = true)]
    stats: bool,
    /// Freshness check for the index: auto | none | stat | fsevents
    #[arg(long = "fresh", default_value = "auto", global = true)]
    fresh: String,
    /// Do not use (or build) the index; scan the tree
    #[arg(long = "no-index", global = true)]
    no_index: bool,
    /// Directory for this repository's index, kept in its v<N>-<key>/ subdirectory
    /// (default: per-repo directory under the user cache dir)
    #[arg(long = "index-dir", global = true)]
    index_dir: Option<PathBuf>,
    /// Re-parse shown files with tree-sitter for syntax-level hit kinds (call/type/member); names are not resolved by a compiler
    #[arg(long = "precise", global = true)]
    precise: bool,
    /// Session id for memory (default: the calling agent process; env GREEG_SESSION)
    #[arg(long = "session", value_name = "ID", global = true)]
    session: Option<String>,
    /// Disable session memory (dedup, focus, loop detection)
    #[arg(long = "no-session", global = true)]
    no_session: bool,
    /// Write nothing to disk: no index build or refresh, session or
    /// statistic; answer from the index as it is, or a scan (env GREEG_NO_PERSIST=1)
    #[arg(long = "no-persist", global = true)]
    no_persist: bool,
    /// Internal: re-executed after a SIGBUS on an index file
    #[arg(long = "after-sigbus", hide = true, global = true)]
    after_sigbus: bool,
    /// Internal: the hook rewrote a `grep -r`; say on stderr that ignore rules applied
    #[arg(long = "from-grep", hide = true)]
    from_grep: bool,
}

impl Common {
    /// The last of each rival flag group given at any command level.
    fn keep_last_given(&mut self, m: &ArgMatches) {
        if let Some(id) = last_given(m, &CASE_FLAGS) {
            self.ignore_case = id == "ignore_case";
            self.smart_case = id == "smart_case";
            self.case_sensitive = id == "case_sensitive";
        }
        if let Some(id) = last_given(m, &BOUNDARY_FLAGS) {
            self.word = id == "word";
            self.line_regexp = id == "line_regexp";
        }
    }

    /// Any JSON output.
    fn json(&self) -> bool {
        self.json_dialect.is_some()
    }

    fn json_rg(&self) -> bool {
        self.json_dialect == Some(JsonDialect::Rg)
    }

    /// `--json=rg` keeps ripgrep's semantics: every match, so no budget.
    fn budget(&self) -> usize {
        if self.json_rg() {
            0
        } else {
            self.budget_arg.unwrap_or_else(budget::configured)
        }
    }
}

const CASE_FLAGS: [&str; 3] = ["ignore_case", "smart_case", "case_sensitive"];
const BOUNDARY_FLAGS: [&str; 2] = ["word", "line_regexp"];

fn is_rival(a: &Arg) -> bool {
    let id = a.get_id().as_str();
    CASE_FLAGS.contains(&id) || BOUNDARY_FLAGS.contains(&id)
}

/// A global flag's overrides act only within its command level, and clap
/// copies the deepest occurrence to every level, so `-s refs -i` keeps both.
/// Declaring the rival flags at each level instead keeps where each was given.
fn parse_command() -> clap::Command {
    fn declare(cmd: clap::Command, rivals: &[Arg]) -> clap::Command {
        cmd.args(rivals.iter().cloned())
            .mut_subcommands(|sc| declare(sc, rivals))
    }
    let cmd = Cli::command().mut_args(|a| if is_rival(&a) { a.global(false) } else { a });
    let rivals: Vec<Arg> = cmd
        .get_arguments()
        .filter(|a| is_rival(a))
        .cloned()
        .collect();
    cmd.mut_subcommands(|sc| declare(sc, &rivals))
}

/// The last of `ids` given, the deepest command level first; overrides leave
/// at most one per level.
fn last_given(m: &ArgMatches, ids: &[&'static str]) -> Option<&'static str> {
    let here = ids
        .iter()
        .filter(|id| m.value_source(id) == Some(ValueSource::CommandLine))
        .max_by_key(|id| m.index_of(id))
        .copied();
    m.subcommand()
        .and_then(|(_, sub)| last_given(sub, ids))
        .or(here)
}

fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let mut cmd = parse_command();
    let m = match cmd.try_get_matches_from_mut(&args) {
        Ok(m) => m,
        Err(e) if e.use_stderr() => {
            // `greeg foo def`: the missing NAME is not what went wrong
            let lenient = parse_command()
                .ignore_errors(true)
                .try_get_matches_from(&args);
            return Err(lenient
                .ok()
                .and_then(|m| subcommand_after_pattern(&m))
                .unwrap_or(e));
        }
        Err(e) => return Err(e),
    };
    if let Some(e) = subcommand_after_pattern(&m) {
        return Err(e);
    }
    let mut cli = Cli::from_arg_matches(&m).map_err(|e| e.format(&mut cmd))?;
    cli.common.keep_last_given(&m);
    Ok(cli)
}

/// A subcommand name after a search pattern (`greeg foo index`) is almost
/// always a path: refused, naming the spelling that searches it.
fn subcommand_after_pattern(m: &clap::ArgMatches) -> Option<clap::Error> {
    let name = m.subcommand_name()?;
    let pattern = matches!(
        m.value_source("pattern"),
        Some(clap::parser::ValueSource::CommandLine)
    ) || matches!(
        m.value_source("regexp"),
        Some(clap::parser::ValueSource::CommandLine)
    );
    pattern.then(|| {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            format!(
                "`{name}` after a pattern is the {name} command; to search a path with that name write `greeg PATTERN -- {name}` or `./{name}`\n"
            ),
        )
    })
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Build or inspect the index for a repository
    Index {
        /// Repository root (default: current directory)
        #[arg(long = "root", default_value = ".")]
        root: PathBuf,
        /// Directory for this repository's index, kept in its v<N>-<key>/ subdirectory
        #[arg(long = "index-dir")]
        index_dir: Option<PathBuf>,
        /// Print the manifest and exit
        #[arg(long = "status")]
        status: bool,
        /// Run a freshness check, apply it, and report what changed
        #[arg(long = "check")]
        check: bool,
        /// Freshness mode for --check: auto | stat | fsevents
        #[arg(long = "fresh", default_value = "stat")]
        fresh: String,
        /// Reader threads for the build (default: 4 on macOS, all cores elsewhere)
        #[arg(short = 'j', long = "threads", default_value_t = 0)]
        threads: usize,
        /// Grams only (no symbols, spans or graph)
        #[arg(long = "phase1")]
        phase1: bool,
        /// No progress output
        #[arg(long = "quiet")]
        quiet: bool,
        /// Publish pending changes as a delta (or rebuild past the threshold): the
        /// detached step of a search that answered first
        #[arg(long = "refresh")]
        refresh: bool,
        /// Internal: the refresh runs the stat pass, whatever check the index would pick
        #[arg(long = "stat-pass", hide = true, requires = "refresh")]
        stat_pass: bool,
    },
    /// Where is NAME defined? Ranked by kind, visibility, PageRank and reachability from --from; --mode block prints each body
    Def {
        name: String,
        /// Origin file(s) for reachability ranking (default: files seen in this session)
        #[arg(long = "from", value_name = "FILE")]
        from: Vec<String>,
        /// Only this definition kind: fn method class struct enum trait interface type mod object const var macro field variant
        #[arg(long = "def-kind", value_name = "KIND")]
        def_kind: Option<String>,
    },
    /// References to NAME, grouped by kind (call, type, member, import, …)
    Refs { name: String },
    /// Functions that call NAME (grouped by enclosing symbol); --depth 2 adds who calls them
    Callers {
        name: String,
        #[arg(long = "depth", default_value_t = 1)]
        depth: usize,
    },
    /// Types that implement, extend or subclass NAME
    Impls { name: String },
    /// The definition enclosing FILE:LINE, whole and dedented (20 lines each way when nothing encloses it)
    Show {
        /// One or more `path:line` (a trailing `:column` is ignored)
        #[arg(value_name = "FILE:LINE", required = true)]
        locations: Vec<String>,
    },
    /// Definitions of one file as a tree
    Outline {
        file: String,
        /// List the file's imports (shown by default only when there are at most three)
        #[arg(long = "imports")]
        imports: bool,
    },
    /// The most important files and directories under DIR by import PageRank
    Map {
        #[arg(default_value = "")]
        dir: String,
    },
    /// Files that use NAME, graded by evidence (likely affected, possible, review), plus callers by name; --diff [REV]: the definitions changed since REV and the uses of each
    Impact {
        #[arg(required_unless_present = "diff", conflicts_with = "diff")]
        name: Option<String>,
        /// Changes since REV (default HEAD; `REV...`: since its merge base with HEAD): staged, unstaged and untracked files
        #[arg(long, value_name = "REV", num_args = 0..=1, default_missing_value = "HEAD")]
        diff: Option<String>,
        /// With --diff: only the staged changes
        #[arg(long, requires = "diff")]
        staged: bool,
    },
    /// Files ranked for a question in plain words, from the index (no names needed)
    Find {
        #[arg(required = true, num_args = 1..)]
        words: Vec<String>,
    },
    /// Index health, freshness mode, language coverage, disk use, installed skill state
    Doctor,
    /// Remove greeg's indexes, sessions and statistics: every repository in
    /// the cache, or what `--index-dir` holds (lists them unless --yes)
    Purge {
        /// Remove them
        #[arg(long)]
        yes: bool,
    },
    /// Print the man page (roff) to stdout
    Man,
    /// Agent integrations: `greeg hook claude` / `greeg hook codex` / `greeg hook omp` install the rg→greeg hook and the skill file
    Hook {
        #[command(subcommand)]
        which: HookCmd,
    },
    /// Runtime-loaded languages: `greeg lang check DIR` validates and measures coverage
    Lang {
        #[command(subcommand)]
        which: LangCmd,
    },
    /// Show the default output budget, or save one: low (1000), medium (2000), high (5000), none (no limit) or a number. `--budget` overrides it for one run; GREEG_BUDGET for one shell
    Budget {
        #[arg(value_name = "LEVEL|N")]
        level: Option<String>,
    },
    /// Opt-in local usage stats: latency and token percentiles, savings vs the rg/grep calls the hook replaced
    Stats {
        #[command(subcommand)]
        which: Option<StatsCmd>,
        #[command(flatten)]
        filter: StatsFilter,
        /// rg output cap in bytes for the token comparison (default: `stats_cap` in the config file, else 30000, Claude Code's Bash output limit)
        #[arg(long = "cap", global = true)]
        cap: Option<usize>,
        /// List every replayed query (largest saving first) and the runs per directory (never printed otherwise)
        #[arg(long = "verbose", global = true)]
        verbose: bool,
    },
}

#[derive(Args, Debug, Clone)]
struct StatsFilter {
    /// Only records newer than this: 30m, 12h, 7d, 2w
    #[arg(long = "since", value_name = "DURATION", global = true)]
    since: Option<String>,
    /// Only records from this repository (`.` for the current one)
    #[arg(long = "repo", value_name = "PATH", global = true)]
    repo: Option<PathBuf>,
    /// Only records from one agent session: a Claude Code session id (a prefix will do), or `current` for the session running this command
    #[arg(long = "session-id", value_name = "ID", global = true)]
    session_id: Option<String>,
    /// Only records made by this greeg build (`0.4.0` covers `0.4.0+<commit>` builds; `unversioned` for records older than 0.4), and its replays as the counterfactual
    #[arg(long = "greeg", value_name = "VERSION", global = true)]
    greeg: Option<String>,
}

#[derive(Subcommand, Debug)]
enum StatsCmd {
    /// Turn collection on (writes `stats = true` to ~/.config/greeg/config.toml)
    Enable,
    /// Turn collection off (records are kept)
    Disable,
    /// Whether collection is on, where the records are, how many there are
    Status,
    /// Delete every record
    Clear,
    /// What each agent session saved, newest first (the hook records the Claude Code session id; greeg runs record CLAUDE_CODE_SESSION_ID)
    Sessions,
    /// Two greeg builds side by side on the queries replayed under both (`replay --binary PATH` replays with another build)
    Compare {
        /// The older build: a version, a release family (`0.3.0`) or a build prefix (`0.4.0+ff9`)
        #[arg(value_name = "A")]
        a: String,
        /// The newer build
        #[arg(value_name = "B")]
        b: String,
    },
    /// Run the original rg/grep commands and their greeg rewrites under the same conditions
    Replay {
        /// Timed runs per command after one warm-up (median is kept)
        #[arg(long = "runs", default_value_t = 3)]
        runs: usize,
        /// Replay at most this many distinct queries (newest first)
        #[arg(long = "limit")]
        limit: Option<usize>,
        /// Re-run queries that already have a replay record
        #[arg(long = "force")]
        force: bool,
        /// Kill a replayed command after this many seconds
        #[arg(long = "timeout", default_value_t = 60)]
        timeout: u64,
        /// Replay with this greeg binary instead of the running one (it gets an index directory of its own under the stats cache)
        #[arg(long = "binary", value_name = "PATH")]
        binary: Option<PathBuf>,
        /// Replay rg commands with this ripgrep (absolute path; default: the first rg on an absolute PATH entry)
        #[arg(long = "rg", value_name = "PATH")]
        rg: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum HookCmd {
    /// Claude Code: a PreToolUse hook in ~/.claude/settings.json that rewrites supported simple `rg` Bash calls to `greeg`, and ~/.claude/skills/greeg/SKILL.md
    Claude {
        /// Remove the hook and the skill file
        #[arg(long)]
        uninstall: bool,
        /// Print what would change without writing
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Codex: the same hook as `[[hooks.PreToolUse]]` in $CODEX_HOME/config.toml (default ~/.codex), and skills/greeg/SKILL.md next to it; trust it with /hooks in Codex
    Codex {
        /// Remove the hook and the skill file
        #[arg(long)]
        uninstall: bool,
        /// Print what would change without writing
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// omp (Oh My Pi): an extension in omp's agent directory that rewrites supported simple `rg` shell calls to `greeg`, and skills/greeg/SKILL.md next to it. The directory is $PI_CODING_AGENT_DIR when set, else ~/.omp/agent (or $HOME/$PI_CONFIG_DIR/agent), and profiles/<name>/agent under that root when OMP_PROFILE or PI_PROFILE names a profile
    Omp {
        /// Remove the extension and the skill file
        #[arg(long)]
        uninstall: bool,
        /// Print what would change without writing
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Leave omp's `grep` tool as it is; install only the shell rewrite and the skill file
        #[arg(long = "no-grep-tool")]
        no_grep_tool: bool,
    },
    /// Show what the hook does with a Bash COMMAND: the greeg command it would run (exit 0), or `declined: REASON` (exit 1)
    Explain {
        /// The Bash command, quoted as one argument: `greeg hook explain 'rg -l foo src'`
        command: String,
        /// The agent the hook answers (Codex runs a rewrite without asking)
        #[arg(long, value_enum, default_value_t = hook::Agent::Claude)]
        agent: hook::Agent,
    },
    /// The hook itself: reads the tool call on stdin, prints a rewritten command (internal)
    Run {
        /// Which agent is calling; shapes the reply (Codex applies a rewrite only with permissionDecision=allow)
        #[arg(long, value_enum, default_value_t = hook::Agent::Claude)]
        agent: hook::Agent,
    },
}

#[derive(Subcommand, Debug)]
enum LangCmd {
    /// Validate every extra language and report capture coverage on files under DIR
    Check {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
}

#[allow(clippy::too_many_arguments)]
fn run_index(
    root: PathBuf,
    index_dir: Option<PathBuf>,
    status: bool,
    check: bool,
    fresh: String,
    threads: usize,
    phase1: bool,
    quiet: bool,
    refresh: bool,
    stat_pass: bool,
) -> Result<()> {
    let dir = greeg_index::index_dir(&root, index_dir.as_deref())?;
    if refresh {
        return greeg_query::indexed::refresh_now(
            &root,
            &dir,
            if threads == 0 { 4 } else { threads },
            stat_pass,
        );
    }
    if status {
        match greeg_index::read_manifest(&dir) {
            Some(m) => println!("{}", serde_json::to_string_pretty(&m)?),
            None => println!("no index at {}", dir.display()),
        }
        println!("dir: {}", dir.display());
        return Ok(());
    }
    if check {
        let mode = greeg_index::fresh::Mode::parse(&fresh)
            .ok_or_else(|| anyhow::anyhow!("bad --fresh"))?;
        // printed once the index is closed
        let mut report = String::new();
        let applied = {
            let idx = greeg_index::Index::open(&dir)?;
            if !idx.built_for(&root) {
                anyhow::bail!(
                    "the index in {} was built for another root; run `greeg index` to rebuild it",
                    dir.display()
                );
            }
            let t = std::time::Instant::now();
            match greeg_index::fresh::check(&idx, &root, mode, 4) {
                Some(ch) => {
                    report += &format!(
                        "{}: modified {} deleted {} added {} added_dirs {} touched_dirs {} rebuild {} in {:.1} ms\n",
                        ch.method,
                        ch.modified.len(),
                        ch.deleted.len(),
                        ch.added.len(),
                        ch.added_dirs.len(),
                        ch.touched_dirs.len(),
                        greeg_index::fresh::rebuild_reason(&idx, &ch).map_or("none", |r| r.name()),
                        ch.ms
                    );
                    if ch.unreliable {
                        report += "not applied: a stat failed for a reason other than not found\n";
                        Ok(())
                    } else if greeg_index::fresh::needs_rebuild(&idx, &ch) {
                        report += "needs full rebuild\n";
                        Ok(())
                    } else if !greeg_index::persist::allowed() {
                        report += "not applied (--no-persist)\n";
                        Ok(())
                    } else {
                        greeg_index::fresh::apply(&idx, &root, &ch).map(|n| {
                            report += &format!(
                                "applied delta with {n} files in {:.1} ms total\n",
                                t.elapsed().as_secs_f64() * 1e3
                            );
                        })
                    }
                }
                None => {
                    report += "skipped (mode none)\n";
                    Ok(())
                }
            }
        };
        let mut w = stats::Tee(std::io::stdout().lock());
        w.write_all(report.as_bytes())?;
        w.flush()?;
        return applied;
    }
    let Some(marker) = greeg_index::lock::take_marker(&dir, greeg_index::lock::Work::Build)? else {
        if !quiet {
            eprintln!(
                "greeg index: another build is running ({})",
                dir.join("BUILDING").display()
            );
        }
        return Ok(());
    };
    let mut opts = greeg_index::build::BuildOpts {
        quiet,
        phase1_only: phase1,
        ..Default::default()
    };
    if threads > 0 {
        opts.reader_threads = threads;
    }
    // a build that cannot write this small file cannot publish: it fails
    // now rather than after walking the tree
    greeg_index::failure::begin(&dir, &root).map_err(|e| {
        e.context(format!(
            "cannot write in the index directory {}",
            dir.display()
        ))
    })?;
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        greeg_index::build::build(&root, &dir, &opts)
    }))
    .unwrap_or_else(|_| Err(anyhow::anyhow!("the build panicked")));
    // settled before the marker goes, so a query that sees it free sees why
    match &r {
        Ok(_) => greeg_index::failure::clear(&dir),
        Err(e) => {
            let _ = greeg_index::failure::fail(&dir, &root, &format!("{e:#}"));
        }
    }
    drop(marker);
    let m = r?;
    if !quiet {
        eprintln!(
            "greeg index: written to {} (generation {})",
            dir.display(),
            m.generation
        );
    }
    Ok(())
}

struct Argv(Vec<*const libc::c_char>);
unsafe impl Sync for Argv {}
unsafe impl Send for Argv {}
static REEXEC: std::sync::OnceLock<(Vec<std::ffi::CString>, Argv)> = std::sync::OnceLock::new();

/// SIGBUS means an mmapped index file was truncated underneath us. Before
/// any of the answer reached stdout, re-exec the same command once with
/// `--no-index --after-sigbus` (execv is async-signal-safe): the answer comes
/// from a scan and the index is rebuilt. The flags go first, where no `--`
/// can turn them into patterns or paths. A run that already recovered, read
/// stdin, or started its output ends with exit 2 instead: running again
/// would loop, lack its input, or print rows twice.
extern "C" fn on_sigbus(_: libc::c_int) {
    fn say(msg: &[u8]) {
        unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
    }
    if greeg_index::commit::committed() {
        say(b"greeg: a mapped file changed while writing results; output is incomplete\n");
        unsafe { libc::_exit(2) }
    }
    if !greeg_index::commit::stdin_read()
        && let Some((_, argv)) = REEXEC.get()
    {
        unsafe {
            libc::execv(argv.0[0], argv.0.as_ptr());
        }
    }
    say(b"greeg: a mapped file changed while in use\n");
    unsafe { libc::_exit(2) }
}

fn install_sigbus_guard() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigbus as *const () as usize;
        sa.sa_flags = libc::SA_RESETHAND | libc::SA_NODEFER;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGBUS, &sa, std::ptr::null_mut());
    }
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let flags = args.iter().skip(1).take_while(|a| *a != "--");
    if flags.clone().any(|a| a == "--after-sigbus") || flags.clone().any(|a| a == "--no-index") {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    use std::os::unix::ffi::OsStrExt;
    let mut cs: Vec<std::ffi::CString> = Vec::with_capacity(args.len() + 3);
    let Ok(e) = std::ffi::CString::new(exe.as_os_str().as_bytes()) else {
        return;
    };
    cs.push(e);
    cs.push(std::ffi::CString::new("--no-index").unwrap());
    cs.push(std::ffi::CString::new("--after-sigbus").unwrap());
    for a in args.iter().skip(1) {
        // an argument holding NUL cannot be passed on: without it the re-run
        // would answer a different query
        let Ok(c) = std::ffi::CString::new(a.as_bytes()) else {
            return;
        };
        cs.push(c);
    }
    let mut ptrs: Vec<*const libc::c_char> = cs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let _ = REEXEC.set((cs, Argv(ptrs)));
}

fn main() {
    let r = main_inner();
    greeg_query::indexed::flush_pending_build();
    if let Err(e) = r {
        if reader_left(&e) {
            die_of_sigpipe();
        }
        eprintln!("greeg: {e:#}");
        std::process::exit(2);
    }
}

/// Stdout's reader went away (`greeg … | head`).
fn reader_left(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

/// End as grep does when its reader leaves: killed by SIGPIPE, without a
/// message. The answer was not delivered, so the status is not a success.
fn die_of_sigpipe() -> ! {
    // SAFETY: restores the default action, then raises it on this thread
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::raise(libc::SIGPIPE);
    }
    std::process::exit(2)
}

fn main_inner() -> Result<()> {
    // One line per panic, no backtrace hint: the index path is wrapped in
    // catch_unwind and degrades to a scan.
    std::panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let loc = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        eprintln!("greeg: internal error{loc}: {msg}");
    }));
    install_sigbus_guard();
    run()
}

fn build_options(c: &Common, pattern: String, paths: Vec<PathBuf>) -> Result<Options> {
    if c.json_rg() && c.budget_arg.is_some() {
        anyhow::bail!("--json=rg returns every match, as ripgrep does; it takes no --budget");
    }
    if c.json_rg() && c.max_bytes.is_some() {
        anyhow::bail!("--json=rg returns every match, as ripgrep does; it takes no --max-bytes");
    }
    if c.json_rg() && c.explain {
        anyhow::bail!("--json=rg writes ripgrep's records only; it takes no --explain");
    }
    // greeg's hits are single lines; ripgrep prints a multiline match as one record
    if c.json_rg() && c.multiline {
        anyhow::bail!("--json=rg does not print multiline matches as ripgrep does; use --json");
    }
    // A flag greeg cannot honour is an error, not a silent divergence: the
    // answer would be missing the matches the flag was asked for. Cosmetic
    // flags (-N -H --color --no-heading --column ...) stay accepted and
    // ignored, because the output they ask for is the output greeg gives.
    if c.text {
        anyhow::bail!(
            "greeg does not search binary files (-a/--text): its index holds no binary file \
             and its scan stops at the first NUL, so the answer would be missing matches. \
             Use `rg -a` for this one."
        );
    }
    if c.unrestricted >= 3 {
        anyhow::bail!(
            "`-uuu` means `-uu --text` in ripgrep and greeg does not search binary files. \
             Use `-uu` for ignored and hidden files, or `rg -uuu` for this one."
        );
    }
    let root = c.root.clone().unwrap_or_else(|| PathBuf::from("."));
    let mode = if c.files_with_matches {
        Mode::Files
    } else if c.count {
        Mode::Count
    } else {
        match c.mode.as_str() {
            "files" => Mode::Files,
            "count" => Mode::Count,
            "outline" => Mode::Outline,
            "content" => Mode::Content,
            "block" => Mode::Block,
            m => anyhow::bail!("unknown --mode {m:?} (files|outline|content|block)"),
        }
    };
    let kinds = match &c.kind {
        Some(k) => k
            .split(',')
            .map(|s| {
                HitKind::parse(s.trim()).ok_or_else(|| anyhow::anyhow!("unknown --kind {s:?}"))
            })
            .collect::<Result<Vec<_>>>()?,
        None => vec![],
    };
    let sort_path = match c.sort.as_deref().or(c.sortr.as_deref()) {
        None => false,
        Some("path") => true,
        Some(other) => {
            if !c._no_messages {
                eprintln!("greeg: --sort {other} is not supported (only `path`); ignored");
            }
            false
        }
    };
    Ok(Options {
        from_grep: c.from_grep,
        pattern,
        fixed_strings: c.fixed_strings,
        case_insensitive: c.ignore_case && !c.case_sensitive,
        smart_case: c.smart_case && !c.case_sensitive,
        word: c.word,
        line_regexp: c.line_regexp,
        multiline: c.multiline,
        root,
        paths,
        globs: c.globs.clone(),
        exclude_files: c.exclude_files.clone(),
        types: c.types.clone(),
        types_not: c.types_not.clone(),
        no_ignore: c.no_ignore || c.unrestricted >= 1,
        hidden: c.hidden || c.unrestricted >= 2,
        threads: c.threads,
        // ripgrep has no size limit, and its `summary` has no field to
        // disclose a skipped file, so `--json=rg` searches any size by default.
        max_filesize: c
            .max_filesize
            .unwrap_or(if c.json_rg() { u64::MAX } else { 4 << 20 }),
        mode,
        budget: c.budget(),
        max_bytes: c.max_bytes.unwrap_or(0),
        near: c.near.clone(),
        no_tests: c.no_tests,
        no_vendored: c.no_vendored,
        no_generated: c.no_generated,
        all: c.all,
        kinds,
        matching: match c.matching.as_deref() {
            Some("discover") => MatchingPolicy::Discover,
            Some("exact") => MatchingPolicy::Exact,
            _ if c.no_ladder
                || c.json()
                || c.budget() == 0
                || matches!(mode, Mode::Files | Mode::Count) =>
            {
                MatchingPolicy::Exact
            }
            _ => MatchingPolicy::Discover,
        },
        max_columns: c.max_columns,
        per_file_cap: c.per_file,
        context: c.context,
        before: c.before.unwrap_or(0),
        after: c.after.unwrap_or(0),
        use_index: !c.no_index,
        fresh: greeg_index::fresh::Mode::parse(&c.fresh).ok_or_else(|| {
            anyhow::anyhow!("unknown --fresh {:?} (auto|none|stat|fsevents)", c.fresh)
        })?,
        index_dir: c.index_dir.clone(),
        precise: c.precise,
        sort_path,
        keep_lines: 0,
        count_parts: false,
    })
}

/// Join `-e` patterns the way ripgrep does: each becomes an alternative; with
/// `-F` each is escaped and the joined pattern is a regex.
fn join_patterns(pats: &[String], fixed: bool) -> (String, bool) {
    if pats.len() == 1 {
        return (pats[0].clone(), fixed);
    }
    let alts: Vec<String> = pats
        .iter()
        .map(|p| {
            format!(
                "(?:{})",
                if fixed {
                    greeg_index::plan::escape(p)
                } else {
                    p.clone()
                }
            )
        })
        .collect();
    (alts.join("|"), false)
}

/// Rendering choices that live outside `Options`.
#[derive(Clone, Copy)]
pub(crate) struct Fmt {
    pub(crate) chain: bool,
    pub(crate) stats: bool,
    /// `-n` was given (line numbers for stdin, as ripgrep).
    pub(crate) line_numbers: bool,
    pub(crate) stdin: bool,
    /// `--max-columns`: hit lines are clipped to it when shown (0: never).
    pub(crate) cols: usize,
    /// The hook rewrote a `grep -r` (`--from-grep`): stdout holds only
    /// grep's kind of lines, so a binary-tail warning goes to stderr.
    pub(crate) from_grep: bool,
}

fn run() -> Result<()> {
    let trace = std::env::var_os("GREEG_DEBUG_START").is_some();
    if trace {
        eprintln!(
            "greeg: main entry at {:?} µs after process start",
            stats::since_start_us()
        );
    }
    let cli = parse_cli(std::env::args_os()).unwrap_or_else(|e| e.exit());
    if trace {
        eprintln!("greeg: args parsed at {:?} µs", stats::since_start_us());
    }
    let c = &cli.common;
    verbs_out::set_quiet(c._no_messages);
    if c.capabilities {
        if std::env::args_os().len() != 2 {
            anyhow::bail!("--capabilities takes no other arguments");
        }
        return capabilities::run();
    }
    if c.no_persist || std::env::var("GREEG_NO_PERSIST").is_ok_and(|v| stats::env_on(&v)) {
        greeg_index::persist::disable();
    }
    stats::begin();
    if c.after_sigbus {
        // the previous process died on a truncated index file: the index is
        // unusable, for a verb as for a search
        eprintln!(
            "greeg: an index file was truncated while in use; answering from a scan{}",
            if greeg_index::persist::allowed() {
                " and rebuilding the index"
            } else {
                ""
            }
        );
        if let Ok(o) = build_options(c, String::new(), vec![]) {
            greeg_query::indexed::mark_corrupt(&o);
        }
    }
    greeg_index::commit::inject("every-run");
    if let Some(cmd) = cli.cmd {
        if c.json_rg() {
            anyhow::bail!("--json=rg is ripgrep's search output; commands take --json");
        }
        if let Some(what) = writes(&cmd)
            && !greeg_index::persist::allowed()
        {
            anyhow::bail!(
                "--no-persist: `greeg {what}` writes to disk; run it without --no-persist"
            );
        }
        let verb = match &cmd {
            Cmd::Def { .. } => "def",
            Cmd::Refs { .. } => "refs",
            Cmd::Callers { .. } => "callers",
            Cmd::Impls { .. } => "impls",
            Cmd::Outline { .. } => "outline",
            Cmd::Show { .. } => "show",
            Cmd::Map { .. } => "map",
            Cmd::Impact { .. } => "impact",
            Cmd::Find { .. } => "find",
            _ => "",
        };
        if c.explain && verb.is_empty() {
            anyhow::bail!(
                "--explain explains searches and the symbol verbs; this command does not take it"
            );
        }
        if c.json_dialect == Some(JsonDialect::Greeg) && verb.is_empty() {
            anyhow::bail!(
                "--json=greeg covers searches and the symbol verbs; this command takes --json"
            );
        }
        let r = match cmd {
            Cmd::Index {
                root,
                index_dir,
                status,
                check,
                fresh,
                threads,
                phase1,
                quiet,
                refresh,
                stat_pass,
            } => run_index(
                root, index_dir, status, check, fresh, threads, phase1, quiet, refresh, stat_pass,
            ),
            Cmd::Def {
                name,
                from,
                def_kind,
            } => verbs_out::run_def(
                c,
                &build_options(c, name.clone(), vec![])?,
                &name,
                &from,
                def_kind.as_deref(),
            ),
            Cmd::Refs { name } => {
                verbs_out::run_refs(c, &build_options(c, name.clone(), vec![])?, &name)
            }
            Cmd::Callers { name, depth } => {
                verbs_out::run_callers(c, &build_options(c, name.clone(), vec![])?, &name, depth)
            }
            Cmd::Impls { name } => {
                verbs_out::run_impls(c, &build_options(c, name.clone(), vec![])?, &name)
            }
            Cmd::Outline { file, imports } => {
                verbs_out::run_outline(c, &build_options(c, String::new(), vec![])?, &file, imports)
            }
            Cmd::Show { locations } => {
                let locs = locations
                    .iter()
                    .map(|s| parse_location(s))
                    .collect::<Result<Vec<_>>>()?;
                verbs_out::run_show(c, &build_options(c, String::new(), vec![])?, &locs)
            }
            Cmd::Map { dir } => {
                verbs_out::run_map(c, &build_options(c, String::new(), vec![])?, &dir)
            }
            Cmd::Impact {
                name: Some(name), ..
            } => verbs_out::run_impact(c, &build_options(c, name.clone(), vec![])?, &name),
            Cmd::Impact { diff, staged, .. } => {
                let spec = greeg_query::change::DiffSpec {
                    base: diff.unwrap_or_else(|| "HEAD".into()),
                    staged,
                };
                verbs_out::run_impact_diff(c, &build_options(c, String::new(), vec![])?, &spec)
            }
            Cmd::Find { words } => {
                let query = words.join(" ");
                verbs_out::run_find(c, &build_options(c, String::new(), vec![])?, &query)
            }
            Cmd::Doctor => doctor::run(c),
            Cmd::Purge { yes } => run_purge(c, yes),
            Cmd::Man => {
                let mut out = Vec::new();
                clap_mangen::Man::new(Cli::command()).render(&mut out)?;
                std::io::stdout().write_all(&out)?;
                Ok(())
            }
            Cmd::Hook {
                which: HookCmd::Claude { uninstall, dry_run },
            } => hook::install_claude(uninstall, dry_run),
            Cmd::Hook {
                which: HookCmd::Codex { uninstall, dry_run },
            } => hook::install_codex(uninstall, dry_run),
            Cmd::Hook {
                which:
                    HookCmd::Omp {
                        uninstall,
                        dry_run,
                        no_grep_tool,
                    },
            } => hook::install_omp(uninstall, dry_run, !no_grep_tool),
            Cmd::Hook {
                which: HookCmd::Explain { command, agent },
            } => {
                if !hook::explain(&command, agent)? {
                    std::process::exit(1);
                }
                Ok(())
            }
            Cmd::Hook {
                which: HookCmd::Run { agent },
            } => hook::run(agent),
            Cmd::Lang {
                which: LangCmd::Check { dir },
            } => doctor::lang_check(&dir),
            Cmd::Stats {
                which,
                filter,
                cap,
                verbose,
            } => run_stats(c, which, filter, cap, verbose),
            Cmd::Budget { level } => budget::run(level.as_deref(), c.budget_arg),
        };
        if !verb.is_empty() && r.is_ok() {
            stats::record_run(stats::RunInfo {
                verb,
                ..Default::default()
            });
        }
        return r;
    }
    let (pattern, paths, fixed) = if cli.regexp.is_empty() {
        match &cli.pattern {
            Some(p) => (p.clone(), cli.paths.clone(), c.fixed_strings),
            None => anyhow::bail!("missing PATTERN (see --help)"),
        }
    } else {
        let (p, fixed) = join_patterns(&cli.regexp, c.fixed_strings);
        let paths: Vec<PathBuf> = cli
            .pattern
            .iter()
            .map(PathBuf::from)
            .chain(cli.paths.iter().cloned())
            .collect();
        (p, paths, fixed)
    };
    let mut opts = build_options(c, pattern, paths)?;
    opts.fixed_strings = fixed;
    // before the answer: a `| head` may end the run before its end
    if c.from_grep && !c._no_messages {
        // a glob that names files brings back the ignored ones it names
        let include = c.globs.iter().any(|g| !g.starts_with('!'));
        eprintln!(
            "greeg: grep -r ran as greeg: {}",
            if include {
                "ignored directories, binary files and VCS data such as .git/ are skipped (-u searches the directories)"
            } else {
                "ignored files, binary files and VCS data such as .git/ are skipped (-u searches ignored ones)"
            }
        );
    }
    let fmt = Fmt {
        chain: c.chain,
        stats: c.stats,
        line_numbers: c.line_number,
        stdin: false,
        cols: opts.max_columns,
        from_grep: c.from_grep,
    };
    if opts.paths.is_empty() && greeg_query::stdin::is_readable_stdin() && !stdin_is_socket() {
        return run_stdin(c, opts, fmt);
    }
    if opts.sort_path
        && opts.budget > 0
        && !matches!(opts.mode, Mode::Files | Mode::Count)
        && !c._no_messages
    {
        eprintln!(
            "greeg: --sort path applies to -l, -c and --budget 0; ranked output keeps score order"
        );
    }
    // a ranked answer shows a few lines per file: the best are kept, every line counted
    opts.keep_lines = greeg_query::RANKED_LINES.max(opts.per_file_cap);
    let session = if c.no_session {
        None
    } else {
        greeg_query::session::Session::open(&opts, c.session.as_deref())
    };
    if let Some(s) = &session
        && opts.near.is_empty()
    {
        opts.near = s.focus();
    }
    let t0 = std::time::Instant::now();
    if stream::applies(c, &opts) {
        return stream::run(c, &opts, fmt, session.as_ref(), t0);
    }
    let mut result = greeg_query::scan(&opts)?;
    let t_scan = t0.elapsed();
    let build = |result: &mut ScanResult, budget: usize| {
        let mut report = greeg_query::shape::shape_within(result, budget);
        if opts.precise {
            greeg_query::precise::apply(result, &report);
        }
        if let Some(s) = &session {
            s.dedup(result, &mut report);
            s.loop_hint(&opts, result, &mut report);
        }
        report
    };
    let mut report = build(&mut result, opts.budget);
    if !c.json_rg() {
        report = fit_search(c, &mut result, report, build, fmt)?;
    }
    let t_shape = t0.elapsed() - t_scan;
    emit(c, &result, &report, fmt)?;
    if let Some(s) = &session {
        s.record(&opts, &result, &report);
    }
    if c.stats {
        let s = &result.stats;
        let t_render = t0.elapsed() - t_scan - t_shape;
        eprintln!(
            "greeg: {} · walked {} files, candidates {}, searched {}, matched {} ({} hits) with {} threads; binary {} tails {} huge {}",
            s.source,
            s.files_walked,
            s.candidates,
            s.files_searched,
            s.files_matched,
            s.total_hits,
            s.threads,
            s.skipped_binary,
            s.binary_tails,
            s.skipped_huge
        );
        if s.source == "index" {
            eprintln!(
                "greeg: fresh {} {:.1} ms ({} changed{}) · plan {}",
                s.fresh_method,
                s.fresh_ms,
                s.fresh_changed,
                if s.fresh_deferred > 0 {
                    ", delta after the answer"
                } else {
                    ""
                },
                if s.plan.len() > 120 {
                    format!("{}…", &s.plan[..120])
                } else {
                    s.plan.clone()
                }
            );
        }
        eprintln!(
            "greeg: scan {:.1} ms · shape {:.1} ms (refine {:.1}) · render {:.1} ms · total {:.1} ms · cpu: read {:.1} search {:.1} classify {:.1} ms",
            t_scan.as_secs_f64() * 1e3,
            t_shape.as_secs_f64() * 1e3,
            s.refine_ms,
            t_render.as_secs_f64() * 1e3,
            t0.elapsed().as_secs_f64() * 1e3,
            s.cpu_read_ms,
            s.cpu_search_ms,
            s.cpu_classify_ms
        );
    }
    verbs_out::finish_run(
        stats::RunInfo {
            verb: "search",
            scan_ms: Some(t_scan.as_secs_f64() * 1e3),
            shape_ms: Some(t_shape.as_secs_f64() * 1e3),
            source: Some(result.stats.source.to_string()),
            hits: Some(result.stats.total_hits),
            files: Some(result.stats.files_matched),
            exit: 0,
        },
        &Outcome::of_answer(&result, &report.footer),
    )
}

/// `greeg purge`: what the cache (or `--index-dir`) holds, removed with
/// `yes`. Exits 1 when something in use was kept.
fn run_purge(c: &Common, yes: bool) -> Result<()> {
    use greeg_index::purge::{Kind, Scope, State, purge};
    let scope = match c
        .index_dir
        .clone()
        .or_else(|| std::env::var_os("GREEG_INDEX_DIR").map(PathBuf::from))
    {
        Some(d) => Scope::Chosen(d),
        None => Scope::Cache(greeg_index::cache_base()?),
    };
    let items = purge(&scope, yes);
    let (Scope::Cache(where_) | Scope::Chosen(where_)) = &scope;
    let mut out = stats::Tee(std::io::stdout().lock());
    if items.is_empty() {
        writeln!(
            out,
            "greeg purge: nothing to remove in {}",
            where_.display()
        )?;
        return Ok(());
    }
    let mb = |b: u64| match b {
        0..1_000_000 => format!("{:.1} KB", b as f64 / 1e3),
        _ => format!("{:.1} MB", b as f64 / 1e6),
    };
    let mut text = String::new();
    for i in &items {
        let what = match i.kind {
            Kind::Index => "index",
            Kind::TopLevel => "pre-0.8 index",
            Kind::Sessions => "sessions",
            Kind::Stats => "statistics",
        };
        let state = match i.state {
            State::Found | State::Removed => "",
            State::Busy => "  (in use, kept)",
            State::Failed => "  (could not remove)",
        };
        text += &format!(
            "{:>10}  {what:<13}  {}{state}\n",
            mb(i.bytes),
            i.path.display()
        );
    }
    let done = |s: State| items.iter().filter(move |i| i.state == s);
    let kept = done(State::Busy).count() + done(State::Failed).count();
    if yes {
        let removed: Vec<_> = done(State::Removed).collect();
        let bytes = removed.iter().map(|i| i.bytes).sum();
        text += &format!("removed {} entries, {}\n", removed.len(), mb(bytes));
    } else {
        let bytes = items.iter().map(|i| i.bytes).sum();
        text += &format!(
            "{} entries, {}; run `greeg purge --yes` to remove them\n",
            items.len(),
            mb(bytes)
        );
    }
    out.write_all(text.as_bytes())?;
    out.flush()?;
    if yes && kept > 0 {
        eprintln!("greeg purge: {kept} entries were kept; run it again once they are free");
        std::process::exit(1);
    }
    Ok(())
}

/// The command, when it exists to write to disk.
fn writes(cmd: &Cmd) -> Option<&'static str> {
    match cmd {
        Cmd::Index {
            status: false,
            check: false,
            ..
        } => Some("index"),
        Cmd::Purge { yes: true } => Some("purge --yes"),
        Cmd::Budget { level: Some(_) } => Some("budget"),
        Cmd::Hook {
            which: HookCmd::Claude { dry_run: false, .. },
        } => Some("hook claude"),
        Cmd::Hook {
            which: HookCmd::Codex { dry_run: false, .. },
        } => Some("hook codex"),
        Cmd::Hook {
            which: HookCmd::Omp { dry_run: false, .. },
        } => Some("hook omp"),
        Cmd::Stats {
            which: Some(which), ..
        } => match which {
            StatsCmd::Enable => Some("stats enable"),
            StatsCmd::Disable => Some("stats disable"),
            StatsCmd::Clear => Some("stats clear"),
            StatsCmd::Replay { .. } => Some("stats replay"),
            _ => None,
        },
        _ => None,
    }
}

fn run_stats(
    c: &Common,
    which: Option<StatsCmd>,
    f: StatsFilter,
    cap: Option<usize>,
    verbose: bool,
) -> Result<()> {
    let session = match f.session_id.as_deref() {
        Some("current") => Some(stats::agent_session().ok_or_else(|| {
            anyhow::anyhow!(
                "no agent session in the environment (CLAUDE_CODE_SESSION_ID or GREEG_SESSION)"
            )
        })?),
        Some(id) => Some(id.to_string()),
        None => None,
    };
    let filter = stats::Filter {
        since_ms: f.since.as_deref().map(stats::parse_since).transpose()?,
        repo: f.repo,
        session,
        greeg: f.greeg,
    };
    match which {
        None => stats::report(&stats::ReportOpts {
            filter,
            cap,
            json: c.json(),
            verbose,
        }),
        Some(StatsCmd::Enable) => stats::enable(cap),
        Some(StatsCmd::Disable) => stats::disable(),
        Some(StatsCmd::Status) => stats::status(),
        Some(StatsCmd::Clear) => stats::clear(),
        Some(StatsCmd::Sessions) => stats::sessions(&stats::ReportOpts {
            filter,
            cap,
            json: c.json(),
            verbose,
        }),
        Some(StatsCmd::Compare { a, b }) => stats::compare(
            &stats::ReportOpts {
                filter,
                cap,
                json: c.json(),
                verbose,
            },
            &a,
            &b,
        ),
        Some(StatsCmd::Replay {
            runs,
            limit,
            force,
            timeout,
            binary,
            rg,
        }) => stats::replay(&stats::ReplayOpts {
            filter,
            runs,
            limit,
            force,
            timeout: std::time::Duration::from_secs(timeout),
            binary,
            rg,
        }),
    }
}

/// Some agent harnesses attach a Unix socket as stdin and never close it:
/// ripgrep would wait on it forever, and so would we. A socket is not a pipe
/// or a file with data, so with no path given the tree is searched instead.
fn stdin_is_socket() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata("/dev/stdin").is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// `path:line` or `path:line:column` (the column is ignored); a path may
/// itself contain colons.
fn parse_location(s: &str) -> Result<(String, u32)> {
    let mut parts = s.rsplitn(3, ':');
    let last = parts.next().unwrap_or("");
    let mid = parts.next();
    let rest = parts.next();
    if let (Ok(_col), Some(m), Some(r)) = (last.parse::<u32>(), mid, rest)
        && let Ok(line) = m.parse::<u32>()
    {
        return Ok((r.to_string(), line));
    }
    if let (Ok(line), Some(m)) = (last.parse::<u32>(), mid) {
        let path = match rest {
            Some(r) => format!("{r}:{m}"),
            None => m.to_string(),
        };
        return Ok((path, line));
    }
    anyhow::bail!("show needs FILE:LINE, got {s:?}")
}

/// C6: no path given and stdin is a pipe or file: search it like ripgrep.
fn run_stdin(c: &Common, mut opts: Options, fmt: Fmt) -> Result<()> {
    use std::io::Read;
    if c.matching.as_deref() == Some("discover") {
        anyhow::bail!(
            "--matching discover requires file input; stdin supports exact matching only"
        );
    }
    opts.budget = 0;
    opts.matching = MatchingPolicy::Exact;
    opts.use_index = false;
    opts.max_columns = 0;
    let mut data = Vec::new();
    std::io::stdin().lock().read_to_end(&mut data)?;
    greeg_index::commit::note_stdin_read();
    greeg_index::commit::inject("after-stdin");
    let mut result = greeg_query::stdin::scan(&opts, data)?;
    let fmt = Fmt {
        stdin: true,
        cols: 0,
        ..fmt
    };
    let mut report = greeg_query::shape::shape(&mut result);
    if opts.max_bytes > 0 {
        report = keep_within(c, &result, report, fmt, opts.max_bytes)?;
    }
    emit(c, &result, &report, fmt)?;
    verbs_out::finish_run(
        stats::RunInfo {
            verb: "search",
            hits: Some(result.stats.total_hits),
            ..Default::default()
        },
        &Outcome::of_answer(&result, &report.footer),
    )
}

/// What a search writes: stdout, and the footer that goes to stderr when
/// stdout must stay pipe-safe (`-l`, `-c`, `--budget 0`).
fn render_search(
    c: &Common,
    result: &ScanResult,
    report: &Report,
    fmt: Fmt,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut out: Vec<u8> = Vec::with_capacity(16 * 1024);
    let err = write_search(c, &mut out, result, report, fmt)?;
    Ok((out, err))
}

/// Write a search's stdout to `out`, returning what goes to stderr. JSON and
/// pipe-safe text stream; shaped text is small and measured before its footer.
fn write_search(
    c: &Common,
    out: &mut impl Write,
    result: &ScanResult,
    report: &Report,
    fmt: Fmt,
) -> Result<Vec<u8>> {
    // ripgrep prints -l and -c as text even under --json
    let plain = c.json_rg() && matches!(report.layout, Layout::Files | Layout::Count);
    if c.json() && !plain {
        if c.json_rg() {
            render_rg_json(out, result, report)?;
        } else {
            json_native::search(out, result, report)?;
        }
        return Ok(Vec::new());
    }
    let mut err = Vec::new();
    if pipe_safe(result, report) {
        render_body(out, result, report, fmt)?;
        // stdin answers as ripgrep does, without a footer, unless cut
        if !fmt.stdin || report.footer.byte_cut {
            render_footer(
                &mut err,
                result,
                report,
                report.footer.est_tokens,
                fmt,
                false,
            )?;
        }
    } else {
        let mut body: Vec<u8> = Vec::with_capacity(16 * 1024);
        render_body(&mut body, result, report, fmt)?;
        // measured estimate for the whole output: body plus the footer itself
        let mut probe = Vec::new();
        render_footer(&mut probe, result, report, 8888, fmt, true)?;
        let est = greeg_query::tokens::rendered(&body) + greeg_query::tokens::rendered(&probe);
        render_footer(&mut body, result, report, est, fmt, true)?;
        out.write_all(&body)?;
    }
    Ok(err)
}

/// Text whose stdout is lines only, its footer on stderr.
fn pipe_safe(result: &ScanResult, report: &Report) -> bool {
    matches!(report.layout, Layout::Files | Layout::Count) || result.opts.budget == 0
}

/// A shaping budget's answer and its size.
type Sizer<'a> = dyn Fn(&mut ScanResult, usize) -> Result<(Report, usize)> + 'a;

/// Fit a search to `--budget` in the format written (JSON by its own size;
/// text is shaped to it already) and to `--max-bytes`. Shaped answers are
/// shaped again to a smaller budget; `-l`, `-c` and `--budget 0` keep the
/// first results that fit.
fn fit_search(
    c: &Common,
    result: &mut ScanResult,
    report: Report,
    build: impl Fn(&mut ScanResult, usize) -> Report,
    fmt: Fmt,
) -> Result<Report> {
    let (budget, cap) = (result.opts.budget, result.opts.max_bytes);
    let json = c.json() && !c.json_rg();
    // the JSON's tokens (its footer's `est_tokens` set to them), and stdout bytes
    let measure = |result: &ScanResult, mut report: Report| -> Result<(Report, usize, usize)> {
        if !json {
            let out = render_search(c, result, &report, fmt)?.0;
            let n = if c.json() {
                greeg_query::tokens::timeless(&out).len()
            } else {
                out.len()
            };
            return Ok((report, 0, n));
        }
        // an estimate as wide as the budget renders the same bytes and tokens,
        // so render again only when the answer's estimate is another width
        report.footer.est_tokens = budget;
        let (out, _) = render_search(c, result, &report, fmt)?;
        // timings at a fixed width: the clock cannot move the fit
        let size = |out: &[u8]| {
            let out = greeg_query::tokens::timeless(out);
            (greeg_query::tokens::estimate(&out), out.len())
        };
        let (mut tokens, mut bytes) = size(&out);
        report.footer.est_tokens = tokens;
        let width = |n: usize| n.max(1).ilog10();
        if width(tokens) != width(budget) {
            let shown = tokens;
            (tokens, bytes) = size(&render_search(c, result, &report, fmt)?.0);
            // a number as wide leaves the measured bytes and tokens as they are
            if width(tokens) == width(shown) {
                report.footer.est_tokens = tokens;
            }
        }
        Ok((report, tokens, bytes))
    };
    if budget == 0 || matches!(report.layout, Layout::Files | Layout::Count) {
        if cap == 0 {
            return Ok(report);
        }
        return keep_within(c, result, report, fmt, cap);
    }
    if !json && cap == 0 {
        return Ok(report);
    }
    // budgets above the shaped answer's own text estimate shape the same
    // answer; where the shaper picks another there, its size is measured
    let (layout, units, est) = (report.layout, report.units(), report.footer.est_tokens);
    let plateau = budget.min(est * 5 / 4 + 16);
    // where `shrink` starts, from the answer at `budget` and its size
    let start = |result: &mut ScanResult,
                 at_budget: usize,
                 limit: usize,
                 size: &Sizer|
     -> Result<(usize, usize)> {
        if plateau >= budget {
            return Ok((budget, at_budget));
        }
        let r = build(result, plateau);
        if r.layout == layout && r.units() == units && r.footer.est_tokens == est {
            return Ok((plateau, at_budget));
        }
        let n = size(result, plateau)?.1;
        Ok(if n > limit {
            (plateau, n)
        } else {
            (budget, at_budget)
        })
    };
    let (mut report, tokens, bytes) = measure(result, report)?;
    let mut shaped = budget;
    // a budget of 1 shapes the floor already
    if tokens > budget && budget > 1 {
        let size = |result: &mut ScanResult, b: usize| {
            let r = build(result, b);
            let (r, t, _) = measure(result, r)?;
            Ok((r, t))
        };
        let (over, over_size) = start(result, tokens, budget, &size)?;
        (shaped, report) = shrink(result, over, over_size, budget, size)?;
    }
    if cap == 0 {
        return Ok(report);
    }
    let bytes = if shaped == budget {
        bytes
    } else {
        measure(result, report.clone())?.2
    };
    if bytes <= cap {
        return Ok(report);
    }
    let hint = format!("--max-bytes {}", cap * 2);
    // a smaller shape asks for a bigger budget only if the budget cut too
    let budget_cut = report
        .footer
        .hints
        .iter()
        .any(|h| h.starts_with("--budget "));
    let size = |result: &mut ScanResult, b: usize| {
        let mut r = build(result, b);
        r.footer.byte_cut = true;
        if !budget_cut {
            r.footer.hints.retain(|h| !h.starts_with("--budget "));
        }
        r.footer.hints.insert(0, hint.clone());
        let (r, _, n) = measure(result, r)?;
        Ok((r, n))
    };
    let (over, over_size) = if shaped < budget {
        (shaped, bytes)
    } else {
        start(result, bytes, cap, &size)?
    };
    let (_, report) = shrink(result, over, over_size, cap, size)?;
    let n = measure(result, report.clone())?.2;
    if n > cap {
        anyhow::bail!("--max-bytes {cap} is below the {n} bytes this answer needs");
    }
    Ok(report)
}

/// Shape to the largest budget below `over` whose answer's size is within
/// `limit`, `size` measuring one: budgets scaled by how far the size is over
/// find one that fits (or, after six, the floor: a budget of 1); up to four
/// bisections toward the last one over then fill what is left, until less than
/// a tenth is unused. The answer at budget 1 may still be over.
fn shrink(
    result: &mut ScanResult,
    over: usize,
    over_size: usize,
    limit: usize,
    size: impl Fn(&mut ScanResult, usize) -> Result<(Report, usize)>,
) -> Result<(usize, Report)> {
    let (mut over, mut over_size) = (over, over_size);
    let mut fit = None;
    for _ in 0..6 {
        if over <= 1 {
            break;
        }
        // size grows roughly with the shaping budget
        let b =
            ((over as f64 * limit as f64 / over_size as f64 * 0.97) as usize).clamp(1, over - 1);
        let (r, n) = size(result, b)?;
        if n <= limit || b == 1 {
            fit = Some((b, r, n));
            break;
        }
        (over, over_size) = (b, n);
    }
    let (mut lo, mut best, mut best_size) = match fit {
        Some(f) => f,
        None => {
            let (r, n) = size(result, 1)?;
            (1, r, n)
        }
    };
    for _ in 0..4 {
        if best_size > limit || best_size >= limit - limit / 10 || over - lo <= 1 {
            break;
        }
        let mid = lo + (over - lo) / 2;
        let (r, n) = size(result, mid)?;
        if n <= limit {
            (lo, best, best_size) = (mid, r, n);
        } else {
            over = mid;
        }
    }
    Ok((lo, best))
}

/// The first results of an unshaped answer (`-l`, `-c`, `--budget 0`) whose
/// stdout fits `cap` bytes; an error when not even the first fits.
fn keep_within(
    c: &Common,
    result: &ScanResult,
    report: Report,
    fmt: Fmt,
    cap: usize,
) -> Result<Report> {
    // ripgrep prints -l and -c as text even under --json
    let json = c.json() && !(c.json_rg() && matches!(report.layout, Layout::Files | Layout::Count));
    // stdout and its size (JSON's timings at a fixed width) if that fits
    // `limit`; rendered no further than `limit`, as the fixed width is never narrower
    let within = |r: &Report, limit: usize| -> Result<Option<(Vec<u8>, usize)>> {
        let mut w = Capped::new(limit, true);
        match write_search(c, &mut w, result, r, fmt) {
            Ok(_) => {}
            Err(_) if w.over => return Ok(None),
            Err(e) => return Err(e),
        }
        let n = if json {
            greeg_query::tokens::timeless(&w.buf).len()
        } else {
            w.len
        };
        Ok((n <= limit).then_some((w.buf, n)))
    };
    if within(&report, cap)?.is_some() {
        return Ok(report);
    }
    // the first `n`, with the hint and the estimate of what it writes (JSON's
    // timings at a fixed width, as its bytes are)
    let first = |n: usize, limit: usize| -> Result<Option<(Report, usize)>> {
        let mut r = report.keep(n);
        r.footer.hints.insert(0, format!("--max-bytes {}", cap * 2));
        // the narrowest estimate, so a rendering over `limit` is over with its own
        r.footer.est_tokens = 0;
        let Some((out, _)) = within(&r, limit)? else {
            return Ok(None);
        };
        r.footer.est_tokens = if json {
            greeg_query::tokens::rendered(&greeg_query::tokens::timeless(&out))
        } else {
            greeg_query::tokens::rendered(&out)
        };
        Ok(within(&r, limit)?.map(|(_, n)| (r, n)))
    };
    let best = largest_below(report.units(), |n| Ok(first(n, cap)?.map(|(r, _)| r)))?;
    if let Some(kept) = best {
        return Ok(kept);
    }
    match first(0, usize::MAX)? {
        Some((floor, n)) if n <= cap => Ok(floor),
        floor => {
            let n = floor.map_or(0, |(_, n)| n);
            anyhow::bail!("--max-bytes {cap} is below the {n} bytes this answer needs")
        }
    }
}

/// The passing probe at the largest `n` below `over`, doubling from 0 and then
/// bisecting, so a probe stays near the size that passes; `over` may be
/// unbounded. Assumes a probe that fails at `n` fails above it too.
pub(crate) fn largest_below<T>(
    mut over: usize,
    mut probe: impl FnMut(usize) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let (mut best, mut lo, mut n) = (None, 0, 0);
    while n < over {
        match probe(n)? {
            Some(t) => (best, lo) = (Some(t), n + 1),
            None => over = n,
        }
        n = n.saturating_mul(2).max(1);
    }
    while lo < over {
        let mid = lo + (over - lo) / 2;
        match probe(mid)? {
            Some(t) => (best, lo) = (Some(t), mid + 1),
            None => over = mid,
        }
    }
    Ok(best)
}

/// A sink whose writes fail past `cap` bytes; it keeps them when asked.
struct Capped {
    cap: usize,
    len: usize,
    over: bool,
    keep: bool,
    buf: Vec<u8>,
}

impl Capped {
    fn new(cap: usize, keep: bool) -> Self {
        Capped {
            cap,
            len: 0,
            over: false,
            keep,
            buf: Vec::new(),
        }
    }
}

impl Write for Capped {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if b.len() > self.cap - self.len {
            self.over = true;
            return Err(std::io::Error::other("over --max-bytes"));
        }
        self.len += b.len();
        if self.keep {
            self.buf.extend_from_slice(b);
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Write the answer: JSON records, or the text body plus the footer (stdout;
/// stderr for `-l`/`-c` and `--budget 0`, whose stdout stays pipe-safe).
fn emit(c: &Common, result: &ScanResult, report: &Report, fmt: Fmt) -> Result<()> {
    let explained = c.explain.then(|| explain::search(result, report));
    // a JSON explain record goes before the footer, the last record, unless
    // stdout has a byte ceiling: then to stderr, as text's does
    let in_stdout = c.json() && result.opts.max_bytes == 0;
    let err = match explained.as_ref().filter(|_| in_stdout) {
        Some(e) => {
            let (out, err) = render_search(c, result, report, fmt)?;
            let at = out[..out.len().saturating_sub(1)]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let mut tee = |b: &[u8]| -> Result<()> {
                let mut w = BufWriter::with_capacity(64 * 1024, stats::Tee(&mut lock));
                w.write_all(b)?;
                w.flush()?;
                Ok(())
            };
            tee(&out[..at])?;
            // explain is outside what statistics count
            let mut line = serde_json::to_vec(e)?;
            line.push(b'\n');
            greeg_index::commit::commit();
            let mut raw = std::io::stdout().lock();
            raw.write_all(&line)?;
            raw.flush()?;
            tee(&out[at..])?;
            err
        }
        None => {
            let stdout = std::io::stdout();
            let mut w = BufWriter::with_capacity(64 * 1024, stats::Tee(stdout.lock()));
            let err = write_search(c, &mut w, result, report, fmt)?;
            w.flush()?;
            err
        }
    };
    if !err.is_empty() {
        std::io::stderr().write_all(&err)?;
        stats::observe(&err);
    }
    if let Some(e) = explained.as_ref().filter(|_| !in_stdout) {
        let mut block = Vec::new();
        if c.json() {
            serde_json::to_writer(&mut block, e)?;
            block.push(b'\n');
        } else {
            explain::write_text(&mut block, e, result, report)?;
        }
        std::io::stderr().write_all(&block)?;
    }
    Ok(())
}

pub(crate) fn fmt_n(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(crate) fn fmt_size(b: u64) -> String {
    if b < 1024 {
        format!("{b} B")
    } else if b < 1024 * 1024 {
        format!("{} KB", b / 1024)
    } else {
        format!("{:.1} MB", b as f64 / 1048576.0)
    }
}

pub(crate) fn chain_str(chain: &[(greeg_lang::DefKind, String)]) -> String {
    chain
        .iter()
        .map(|(_, n)| n.as_str())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// Container to display for a hit: the last enclosing `Class.method` (a
/// definition's own name is already in its text); the full chain with `--chain`.
pub(crate) fn container_of(
    chain: &[(greeg_lang::DefKind, String)],
    is_def: bool,
    full: bool,
) -> String {
    let chain = if is_def && !chain.is_empty() {
        &chain[..chain.len() - 1]
    } else {
        chain
    };
    if full {
        chain_str(chain)
    } else {
        let n = chain.len();
        chain[n.saturating_sub(2)..]
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// `[test,vendored]` suffix for a file header (mock paths count as demoted).
pub(crate) fn flag_suffix(f: &greeg_query::FileResult) -> String {
    let mut flags = f.flags.names();
    flags.retain(|x| *x != "huge");
    if flags.is_empty() && greeg_query::is_mock_path(&f.rel_text()) {
        flags.push("mock");
    }
    if flags.is_empty() {
        String::new()
    } else {
        format!("  [{}]", flags.join(","))
    }
}

fn digits(n: u32) -> usize {
    n.max(1).ilog10() as usize + 1
}

fn text_of(h: &greeg_query::Hit, cols: usize) -> std::borrow::Cow<'_, str> {
    match h.display(cols).0 {
        std::borrow::Cow::Borrowed(b) => String::from_utf8_lossy(b),
        std::borrow::Cow::Owned(v) => String::from_utf8_lossy(&v).into_owned().into(),
    }
}

/// The hit sits on the definition line of its enclosing symbol: the text
/// already names it, so the container link is the parent instead.
fn own_def(f: &greeg_query::FileResult, h: &greeg_query::Hit) -> bool {
    h.def_idx
        .is_some_and(|di| f.defs.get(di as usize).is_some_and(|d| d.line == h.line))
}

/// One `  <line> <kind> <text>  ‹ container` row. `kw` is the kind column width
/// (0 = no kind column); ident hits leave the column blank. The container is
/// printed only when it differs from the previous row's, and never names the
/// symbol whose definition line the row is (`own_def`).
fn hit_row(
    h: &greeg_query::Hit,
    own_def: bool,
    lw: usize,
    kw: usize,
    fmt: Fmt,
    last: &mut String,
    extra: &str,
) -> String {
    let kind = if kw == 0 {
        String::new()
    } else if h.kind == HitKind::Ident {
        format!(" {:kw$}", "")
    } else {
        format!(" {:<kw$}", h.kind.name())
    };
    let c = container_of(&h.chain, h.kind == HitKind::Def || own_def, fmt.chain);
    let tag = if !c.is_empty() && *last != c {
        format!("  ‹ {c}")
    } else {
        String::new()
    };
    *last = c;
    format!(
        "  {:>lw$}{kind}  {}{tag}{extra}",
        h.line,
        text_of(h, fmt.cols).trim_end()
    )
}

/// Kind column width for a set of hits: the widest non-ident kind, 0 when all are ident.
fn kind_width<'a>(hits: impl Iterator<Item = &'a greeg_query::Hit>) -> usize {
    hits.filter(|h| h.kind != HitKind::Ident)
        .map(|h| h.kind.name().len())
        .max()
        .unwrap_or(0)
}

/// Hits grouped by file (order of first appearance), one header per file.
pub(crate) fn write_groups(
    w: &mut impl Write,
    r: &ScanResult,
    list: &[(usize, usize)],
    fmt: Fmt,
    with_kind: bool,
) -> Result<()> {
    let mut order: Vec<usize> = Vec::new();
    let mut groups: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
    for &(fi, hi) in list {
        if !groups.contains_key(&fi) {
            order.push(fi);
        }
        groups.entry(fi).or_default().push(hi);
    }
    for fi in order {
        let f = &r.files[fi];
        let hits = groups.get_mut(&fi).unwrap();
        hits.sort_by_key(|&hi| f.hits[hi].line);
        let hits = &hits[..];
        writeln!(w, "{}{}", f.rel_text(), flag_suffix(f))?;
        let lw = hits
            .iter()
            .map(|&hi| digits(f.hits[hi].line))
            .max()
            .unwrap_or(1);
        let kw = if with_kind {
            kind_width(hits.iter().map(|&hi| &f.hits[hi]))
        } else {
            0
        };
        let mut last = String::new();
        for &hi in hits {
            writeln!(
                w,
                "{}",
                hit_row(
                    &f.hits[hi],
                    own_def(f, &f.hits[hi]),
                    lw,
                    kw,
                    fmt,
                    &mut last,
                    ""
                )
            )?;
        }
    }
    Ok(())
}

/// Short display names for an `imported by` list; a name that would repeat
/// falls back to the full path.
pub(crate) fn short_names<'a>(rels: impl Iterator<Item = &'a str>) -> Vec<String> {
    let rels: Vec<&str> = rels.collect();
    let short: Vec<String> = rels.iter().map(|r| short_name(r)).collect();
    short
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if short.iter().filter(|x| *x == s).count() > 1 {
                rels[i].to_string()
            } else {
                s.clone()
            }
        })
        .collect()
}

/// Short display name for a file in an `imported by` list.
pub(crate) fn short_name(rel: &str) -> String {
    let mut parts = rel.rsplit('/');
    let base = parts.next().unwrap_or(rel);
    let stem = base.split('.').next().unwrap_or(base);
    if matches!(stem, "mod" | "index" | "__init__" | "lib" | "main")
        && let Some(dir) = parts.next()
    {
        return format!("{dir}/{base}");
    }
    base.to_string()
}

fn render_body(w: &mut impl Write, r: &ScanResult, rep: &Report, fmt: Fmt) -> Result<()> {
    let files = &r.files;
    let parity = r.opts.budget == 0;
    match rep.layout {
        // file lists name each path byte for byte, so it can be opened again
        Layout::Files => {
            for sf in &rep.files {
                w.write_all(&files[sf.file].rel)?;
                writeln!(w)?;
            }
        }
        Layout::Count => {
            for sf in &rep.files {
                if fmt.stdin {
                    writeln!(w, "{}", files[sf.file].total)?;
                } else {
                    w.write_all(&files[sf.file].rel)?;
                    writeln!(w, ":{}", files[sf.file].total)?;
                }
            }
        }
        Layout::Outline => {
            for sf in &rep.files {
                let f = &files[sf.file];
                writeln!(w, "{}{}", f.rel_text(), flag_suffix(f))?;
                let lw = sf
                    .hits
                    .iter()
                    .map(|sh| digits(f.hits[sh.hit].line))
                    .max()
                    .unwrap_or(1);
                let kw = kind_width(sf.hits.iter().map(|sh| &f.hits[sh.hit]));
                for sh in &sf.hits {
                    let h = &f.hits[sh.hit];
                    let kind = if kw == 0 {
                        String::new()
                    } else if h.kind == HitKind::Ident {
                        format!(" {:kw$}", "")
                    } else {
                        format!(" {:<kw$}", h.kind.name())
                    };
                    let ch = container_of(&h.chain, h.kind == HitKind::Def, fmt.chain);
                    writeln!(
                        w,
                        "  {:>lw$}{kind}  {}{}{}",
                        h.line,
                        ch,
                        if ch.is_empty() { "" } else { " › " },
                        text_of(h, fmt.cols).trim_end()
                    )?;
                }
                if sf.more > 0 {
                    writeln!(w, "  +{} more", sf.more)?;
                }
            }
        }
        Layout::Content if parity => render_parity(w, r, rep, fmt)?,
        Layout::Content | Layout::Block => {
            let mut first = true;
            for sf in &rep.files {
                let f = &files[sf.file];
                if !first {
                    writeln!(w)?;
                }
                first = false;
                writeln!(w, "{}{}", f.rel_text(), flag_suffix(f))?;
                render_hits(w, f, sf, fmt)?;
            }
        }
        Layout::Facets => {
            let fc = rep.facets.as_ref().unwrap();
            if fc.defs_total > 0 {
                let shown = fc.top_defs.len();
                writeln!(w, "definitions ({} of {})", shown, fc.defs_total)?;
                write_groups(w, r, &fc.top_defs, fmt, false)?;
                for (g, n) in &fc.demoted_defs {
                    writeln!(w, "  +{n} {g} definitions (--all)")?;
                }
                writeln!(w)?;
            }
            let kinds: Vec<String> = fc
                .by_kind
                .iter()
                .map(|(k, n)| format!("{} {}", k.name(), fmt_n(*n)))
                .collect();
            let flags: Vec<String> = fc
                .by_flag
                .iter()
                .map(|(l, n)| format!("{} {}", l, fmt_n(*n)))
                .collect();
            write!(
                w,
                "{}  {} hits · {} files · {}",
                r.opts.pattern,
                fmt_n(r.stats.total_hits),
                fmt_n(r.stats.files_matched),
                kinds.join(" ")
            )?;
            if !flags.is_empty() {
                write!(w, " · {}", flags.join(" "))?;
            }
            writeln!(w)?;
            let dirs: Vec<String> = fc
                .by_dir
                .iter()
                .map(|(d, n)| format!("{} {}", d, fmt_n(*n)))
                .collect();
            writeln!(w, "areas  {}", dirs.join("  "))?;
            if !fc.by_lang.is_empty() {
                let langs: Vec<String> = fc
                    .by_lang
                    .iter()
                    .map(|(l, n)| format!("{} {}", l, fmt_n(*n)))
                    .collect();
                writeln!(w, "langs  {}", langs.join("  "))?;
            }
            if !fc.top_hits.is_empty() || !fc.import_files.is_empty() {
                writeln!(w, "\ntop hits")?;
                if !fc.import_files.is_empty() {
                    let rels: Vec<_> = fc
                        .import_files
                        .iter()
                        .take(6)
                        .map(|&fi| files[fi].rel_text())
                        .collect();
                    let names = short_names(rels.iter().map(|r| &**r));
                    let more = fc.import_files.len().saturating_sub(6);
                    writeln!(
                        w,
                        "imported by {} file{}: {}{}",
                        fc.import_files.len(),
                        if fc.import_files.len() == 1 { "" } else { "s" },
                        names.join(", "),
                        if more > 0 {
                            format!(" (+{more})")
                        } else {
                            String::new()
                        }
                    )?;
                }
                write_groups(w, r, &fc.top_hits, fmt, true)?;
            }
        }
    }
    if !rep.related.is_empty() {
        let names: Vec<String> = rep
            .related
            .iter()
            .map(|(n, c)| format!("{} {}", n, fmt_n(*c)))
            .collect();
        writeln!(w, "related  {}", names.join("  "))?;
    }
    Ok(())
}

/// `--budget 0` (and stdin): ripgrep's shape, `path:line:text` in path order,
/// context lines as `path-line-text` with `--` between groups.
fn render_parity(w: &mut impl Write, r: &ScanResult, rep: &Report, fmt: Fmt) -> Result<()> {
    let mut first_file = true;
    for sf in &rep.files {
        let part = greeg_query::Part::default();
        render_parity_file(
            w,
            &r.files[sf.file],
            sf,
            &part,
            fmt,
            &mut first_file,
            &mut 0,
        )?;
    }
    Ok(())
}

/// One file of [`render_parity`]; `first_file` is whether none was written.
///
/// A part of a split file is written after its earlier parts: `last` is the
/// last line written of the file so far, and the part's `next_matches` are
/// the matched lines the next part writes, where this part's context stops.
fn render_parity_file(
    w: &mut impl Write,
    f: &greeg_query::FileResult,
    sf: &ShownFile,
    part: &greeg_query::Part,
    fmt: Fmt,
    first_file: &mut bool,
    last: &mut u32,
) -> Result<()> {
    // the path as its bytes, as ripgrep writes it
    let prefix = |w: &mut dyn Write, ln: u32, sep: char| -> std::io::Result<()> {
        if !fmt.stdin {
            w.write_all(&f.rel)?;
            write!(w, "{sep}")?;
        }
        if !fmt.stdin || fmt.line_numbers {
            write!(w, "{ln}{sep}")?;
        }
        Ok(())
    };
    let has_ctx = sf.hits.iter().any(|sh| sh.context.is_some());
    if part.first {
        if has_ctx && !*first_file {
            writeln!(w, "--")?;
        }
        *first_file = false;
        *last = 0;
    }
    let hit_lines: std::collections::BTreeSet<u32> =
        sf.hits.iter().map(|sh| f.hits[sh.hit].line).collect();
    for sh in &sf.hits {
        let h = &f.hits[sh.hit];
        match &sh.context {
            Some((first, lines)) => {
                if *last > 0 && *first > *last + 1 {
                    writeln!(w, "--")?;
                }
                for (i, l) in lines.iter().enumerate() {
                    let ln = first + i as u32;
                    if ln <= *last {
                        continue;
                    }
                    if !hit_lines.contains(&ln) && part.next_matches.contains(&ln) {
                        break;
                    }
                    prefix(w, ln, if hit_lines.contains(&ln) { ':' } else { '-' })?;
                    w.write_all(l)?;
                    writeln!(w)?;
                    *last = ln;
                }
            }
            None => {
                if h.line > *last {
                    prefix(w, h.line, ':')?;
                    w.write_all(&h.raw)?;
                    writeln!(w)?;
                    *last = h.line;
                }
            }
        }
    }
    if !part.last {
        return Ok(());
    }
    if let Some(off) = f.binary_offset
        && fmt.from_grep
    {
        let mut e = std::io::stderr().lock();
        e.write_all(b"greeg: ")?;
        e.write_all(&f.rel)?;
        writeln!(
            e,
            ": stopped searching binary file after match (found \"\\0\" byte around offset {})",
            off - u64::from(f.bom)
        )?;
    } else if let Some(off) = f.binary_offset {
        if !fmt.stdin {
            w.write_all(&f.rel)?;
            write!(w, ": ")?;
        }
        writeln!(
            w,
            "WARNING: stopped searching binary file after match (found \"\\0\" byte around offset {})",
            off - u64::from(f.bom)
        )?;
    }
    Ok(())
}

fn render_footer(
    w: &mut impl Write,
    r: &ScanResult,
    rep: &Report,
    est: usize,
    fmt: Fmt,
    with_hints: bool,
) -> Result<()> {
    let ft = &rep.footer;
    if with_hints {
        writeln!(w)?;
    }
    // Everything shown, nothing skipped, matched as asked: the two counts say
    // the answer is whole (and was not cut by the caller's output limit); the
    // demotion note and the token estimate only matter when something was
    // left out.
    let complete = r.stats.total_hits > 0
        && ft.hits_shown == ft.hits_total
        && ft.files_shown == ft.files_total
        && ft.skipped_binary + ft.binary_tails + ft.skipped_huge + ft.skipped_unreadable == 0
        && ft.rung == greeg_query::Rung::Exact;
    if r.stats.total_hits == 0 {
        write!(w, "no hits")?;
    } else if complete {
        write!(
            w,
            "{} hits · {} files",
            fmt_n(ft.hits_total),
            fmt_n(ft.files_total)
        )?;
    } else {
        write!(
            w,
            "{}/{} hits · {}/{} files",
            fmt_n(ft.hits_shown),
            fmt_n(ft.hits_total),
            fmt_n(ft.files_shown),
            fmt_n(ft.files_total)
        )?;
        if ft.demoted_files > 0 {
            write!(
                w,
                " · {} files demoted ({})",
                ft.demoted_files,
                fmt_n(ft.demoted_hits)
            )?;
        }
    }
    // `skipped` only when non-zero, term by term: `skipped 1 binary, 0 huge`
    // spends five tokens saying nothing
    if ft.skipped_binary + ft.binary_tails + ft.skipped_huge + ft.skipped_unreadable > 0 {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        if ft.skipped_binary > 0 {
            parts.push(format!("{} binary", ft.skipped_binary));
        }
        if ft.binary_tails > 0 {
            let s = if ft.binary_tails == 1 { "" } else { "s" };
            parts.push(format!("{} binary tail{s}", ft.binary_tails));
        }
        if ft.skipped_huge > 0 {
            parts.push(format!("{} huge", ft.skipped_huge));
        }
        if ft.skipped_unreadable > 0 {
            parts.push(format!("{} unreadable", ft.skipped_unreadable));
        }
        write!(w, " · skipped {}", parts.join(", "))?;
    }
    if ft.byte_cut {
        write!(w, " · cut by --max-bytes")?;
    }
    if ft.rung != greeg_query::Rung::Exact {
        write!(w, " · matched {}", ft.rung.describe())?;
    }
    if let Some(note) = verbs_out::unchecked_note(&Outcome::of_answer(r, ft)) {
        write!(w, " · {note}")?;
    }
    if !complete && r.stats.total_hits > 0 {
        write!(w, " · ~{est} tokens")?;
    }
    if fmt.stats {
        write!(w, " · {:.0} ms", ft.elapsed_ms)?;
    }
    writeln!(w)?;
    if with_hints && !ft.hints.is_empty() {
        writeln!(w, "next: {}", ft.hints.join(" | "))?;
    }
    Ok(())
}

fn render_hits(
    w: &mut impl Write,
    f: &greeg_query::FileResult,
    sf: &ShownFile,
    fmt: Fmt,
) -> Result<()> {
    let mut max_line = 1u32;
    for sh in &sf.hits {
        max_line = max_line.max(f.hits[sh.hit].line);
        if let Some((first, lines)) = &sh.context {
            max_line = max_line.max(first + lines.len() as u32);
        }
        if let Some((first, lines)) = &sh.block {
            max_line = max_line.max(first + lines.len() as u32);
        }
    }
    let lw = digits(max_line);
    let kw = kind_width(sf.hits.iter().map(|sh| &f.hits[sh.hit]));
    let pad = if kw == 0 {
        String::new()
    } else {
        format!(" {:kw$}", "")
    };
    let mut last_line_printed = 0u32;
    let mut last = String::new();
    for sh in &sf.hits {
        let h = &f.hits[sh.hit];
        // context and bodies are dedented by the hit line's own indentation
        let indent = h
            .raw
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t'))
            .unwrap_or(h.raw.len());
        let dedent = |l: &[u8]| -> String {
            let lead = l
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t'))
                .unwrap_or(l.len());
            String::from_utf8_lossy(&l[lead.min(indent)..]).into_owned()
        };
        if let Some((first, lines)) = &sh.block {
            writeln!(
                w,
                "  ── {} {} (lines {}–{})",
                h.chain.last().map(|(k, _)| k.name()).unwrap_or("block"),
                chain_str(&h.chain),
                first,
                first + lines.len() as u32 - 1
            )?;
            for (i, l) in lines.iter().enumerate() {
                writeln!(w, "  {:>lw$}  {}", first + i as u32, dedent(l))?;
            }
            if sh.block_clipped {
                writeln!(w, "  … body clipped (--budget)")?;
            }
            continue;
        }
        if let Some((first, lines)) = &sh.context {
            if last_line_printed > 0 && *first > last_line_printed + 1 {
                writeln!(w, "  ...")?;
            }
            for (i, l) in lines.iter().enumerate() {
                let ln = first + i as u32;
                if ln <= last_line_printed {
                    continue;
                }
                if ln == h.line {
                    writeln!(
                        w,
                        "{}",
                        hit_row(h, own_def(f, h), lw, kw, fmt, &mut last, "")
                    )?;
                } else {
                    writeln!(w, "  {:>lw$}{pad}  {}", ln, dedent(l))?;
                }
                last_line_printed = ln;
            }
        } else {
            let seen = if sh.seen_before {
                "  (shown before)"
            } else {
                ""
            };
            writeln!(
                w,
                "{}",
                hit_row(h, own_def(f, h), lw, kw, fmt, &mut last, seen)
            )?;
            last_line_printed = h.line;
        }
    }
    if sf.more > 0 {
        let shown: Vec<HitKind> = sf.hits.iter().map(|sh| f.hits[sh.hit].kind).collect();
        let mut rest = f.kinds;
        for k in shown {
            rest[k.idx()] = rest[k.idx()].saturating_sub(1);
        }
        let f_kinds: Vec<String> = HitKind::ALL
            .iter()
            .filter(|k| rest[k.idx()] > 0)
            .map(|k| format!("{} {}", rest[k.idx()], k.name()))
            .collect();
        let counted: u32 = rest.iter().sum();
        let unclassified = sf.more.saturating_sub(counted as usize);
        let mut parts = f_kinds;
        if unclassified > 0 && !parts.is_empty() {
            parts.push(format!("{unclassified} uncounted"));
        }
        if parts.is_empty() {
            writeln!(w, "  +{} more", sf.more)?;
        } else {
            writeln!(w, "  +{} more ({})", sf.more, parts.join(", "))?;
        }
    }
    Ok(())
}

/// Byte range (start, end including the terminator) of line `n` in `bytes`,
/// found from a known (line, line_start) anchor.
fn line_span(bytes: &[u8], anchor_line: u32, anchor_start: u32, n: u32) -> Option<(usize, usize)> {
    let mut start = anchor_start as usize;
    if n < anchor_line {
        for _ in 0..(anchor_line - n) {
            let prev = start.checked_sub(1)?; // the '\n' ending the previous line
            start = memchr::memrchr(b'\n', &bytes[..prev])
                .map(|k| k + 1)
                .unwrap_or(0);
        }
    } else {
        for _ in 0..(n - anchor_line) {
            start = memchr::memchr(b'\n', &bytes[start..]).map(|k| start + k + 1)?;
            if start >= bytes.len() {
                return None;
            }
        }
    }
    let end = memchr::memchr(b'\n', &bytes[start..])
        .map(|k| start + k + 1)
        .unwrap_or(bytes.len());
    Some((start, end))
}

/// ripgrep's JSON form of bytes: `{"text": ...}` when they are UTF-8,
/// otherwise `{"bytes": <base64>}`.
fn json_data(b: &[u8]) -> serde_json::Value {
    match std::str::from_utf8(b) {
        Ok(s) => serde_json::json!({ "text": s }),
        Err(_) => serde_json::json!({ "bytes": base64(b) }),
    }
}

pub(crate) fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// What one file's `match` and `context` records hold.
#[derive(Default)]
struct JsonFile {
    /// Matched lines written.
    lines: usize,
    /// Submatches written.
    matches: usize,
    /// Bytes of the lines written.
    text_bytes: usize,
}

/// A line of a file's answer: a hit, or a line of explicit context.
pub(crate) enum FileLine {
    /// `text` is the whole line with its terminator.
    Match { hit: usize, text: Vec<u8> },
    /// `start..end` in the file's bytes, terminator included, after any
    /// UTF-8 BOM.
    Context { line: u32, start: usize, end: usize },
}

/// One file's shown lines in line order, explicit context merged.
///
/// A part of a split file continues after the earlier ones: `last` is the
/// last line written of the file so far, and `next` are the matched lines the
/// next part writes, where this part's trailing context stops.
pub(crate) fn file_lines(
    r: &ScanResult,
    sf: &ShownFile,
    last: &mut u32,
    next: &[u32],
) -> Vec<FileLine> {
    let f = &r.files[sf.file];
    let mut out = Vec::new();
    let mut hits: Vec<&greeg_query::shape::ShownHit> = sf.hits.iter().collect();
    hits.sort_by_key(|sh| f.hits[sh.hit].line);
    let src = f.src.as_ref().map(|s| &s.bytes[..]);
    // a UTF-8 BOM is not part of the first line
    let skip = f.bom as usize;
    let hit_lines: std::collections::BTreeMap<u32, usize> = sf
        .hits
        .iter()
        .map(|sh| (f.hits[sh.hit].line, sh.hit))
        .collect();
    let line_of = |hi: usize| -> FileLine {
        let h = &f.hits[hi];
        let text = match src
            .and_then(|b| line_span(b, h.line, h.line_start, h.line).map(|(s, e)| b[s..e].to_vec()))
        {
            Some(t) => t,
            None => {
                let mut t = h.raw.to_vec();
                t.push(b'\n');
                t
            }
        };
        FileLine::Match { hit: hi, text }
    };
    for sh in hits {
        let h = &f.hits[sh.hit];
        match (&sh.context, src) {
            (Some((first, lines)), Some(b)) if r.opts.explicit_context() => {
                for (i, _) in lines.iter().enumerate() {
                    let ln = first + i as u32;
                    if ln <= *last {
                        continue;
                    }
                    if !hit_lines.contains_key(&ln) && next.contains(&ln) {
                        break;
                    }
                    if let Some(&hi) = hit_lines.get(&ln) {
                        out.push(line_of(hi));
                    } else if let Some((s, e)) = line_span(b, h.line, h.line_start, ln) {
                        out.push(FileLine::Context {
                            line: ln,
                            start: s.max(skip),
                            end: e,
                        });
                    }
                    *last = ln;
                }
            }
            _ => {
                if h.line > *last {
                    out.push(line_of(sh.hit));
                    *last = h.line;
                }
            }
        }
    }
    out
}

/// One file's `match` and `context` records as ripgrep writes them, offsets
/// counted past a UTF-8 BOM.
fn json_hit_records(
    w: &mut dyn Write,
    r: &ScanResult,
    sf: &ShownFile,
    last: &mut u32,
    next: &[u32],
) -> Result<JsonFile> {
    use serde_json::json;
    let f = &r.files[sf.file];
    let mut out = JsonFile::default();
    let bom = f.bom;
    for line in file_lines(r, sf, last, next) {
        let record = match line {
            FileLine::Match { hit, text } => {
                let h = &f.hits[hit];
                let subs: Vec<serde_json::Value> = h.raw_submatches().iter().map(|&(s, e)| json!({"match":json_data(&h.raw[s as usize..e as usize]),"start":s,"end":e})).collect();
                out.matches += subs.len();
                out.lines += 1;
                out.text_bytes += text.len();
                json!({"type":"match","data":{
                    "path":json_data(&f.rel),
                    "lines":json_data(&text),
                    "line_number":h.line,
                    "absolute_offset":h.line_start - bom,
                    "submatches":subs
                }})
            }
            FileLine::Context { line, start, end } => {
                let b = &f.src.as_ref().expect("context comes from the source").bytes;
                json!({"type":"context","data":{"path":json_data(&f.rel),"lines":json_data(&b[start..end]),"line_number":line,"absolute_offset":start as u32 - bom,"submatches":[]}})
            }
        };
        serde_json::to_writer(&mut *w, &record)?;
        writeln!(w)?;
    }
    Ok(out)
}

/// `--json=rg`: ripgrep's records only, for every match, in path order.
/// Only the whole query is timed: per-file and summed search times are 0.
/// `searches` and `bytes_searched` count what greeg read, which an index
/// makes less than what ripgrep reads.
fn render_rg_json(w: &mut impl Write, r: &ScanResult, rep: &Report) -> Result<()> {
    let mut acc = RgPrinted::default();
    for sf in &rep.files {
        rg_json_file(w, r, sf, &mut acc)?;
    }
    rg_json_summary(w, &r.stats, &acc)
}

/// What `--json=rg` has written so far, for its summary.
#[derive(Default)]
struct RgPrinted {
    bytes: usize,
    lines: usize,
    matches: usize,
}

/// One file's `begin`, `match`/`context` and `end` records.
fn rg_json_file(
    w: &mut impl Write,
    r: &ScanResult,
    sf: &ShownFile,
    acc: &mut RgPrinted,
) -> Result<()> {
    let part = greeg_query::Part::default();
    rg_json_part(w, r, sf, &part, &mut RgFile::default(), acc)
}

/// What one file's records add up to, for its `end`.
#[derive(Default)]
struct RgFile {
    /// The last line written of the file so far.
    last: u32,
    searched: u64,
    bytes: usize,
    lines: usize,
    matches: usize,
}

/// A part of a file's records: its `begin` with the first, its `end` with the last.
fn rg_json_part(
    w: &mut impl Write,
    r: &ScanResult,
    sf: &ShownFile,
    part: &greeg_query::Part,
    file: &mut RgFile,
    acc: &mut RgPrinted,
) -> Result<()> {
    use serde_json::json;
    let f = &r.files[sf.file];
    let mut buf = Vec::new();
    if part.first {
        *file = RgFile {
            searched: f.searched,
            ..RgFile::default()
        };
        serde_json::to_writer(
            &mut buf,
            &json!({"type":"begin","data":{"path":json_data(&f.rel)}}),
        )?;
        buf.push(b'\n');
    }
    let n = json_hit_records(&mut buf, r, sf, &mut file.last, &part.next_matches)?;
    w.write_all(&buf)?;
    file.bytes += buf.len();
    file.lines += n.lines;
    file.matches += n.matches;
    acc.bytes += buf.len();
    acc.lines += n.lines;
    acc.matches += n.matches;
    if !part.last {
        return Ok(());
    }
    serde_json::to_writer(
        &mut *w,
        &json!({"type":"end","data":{"path":json_data(&f.rel),"binary_offset":f.binary_offset.map(|o| o - u64::from(f.bom)),"stats":{
            "elapsed":{"secs":0,"nanos":0,"human":"0.000000s"},
            "searches":1,"searches_with_match":1,"bytes_searched":file.searched,
            "bytes_printed":file.bytes,"matched_lines":file.lines,"matches":file.matches
        }}}),
    )?;
    writeln!(w)?;
    Ok(())
}

/// The `summary` record: ripgrep writes it with its keys sorted.
fn rg_json_summary(w: &mut impl Write, stats: &greeg_query::Stats, acc: &RgPrinted) -> Result<()> {
    use serde_json::json;
    let el = std::time::Duration::from_secs_f64(stats.elapsed_ms / 1e3);
    serde_json::to_writer(
        &mut *w,
        &json!({"data":{
            "elapsed_total":{"human":format!("{:.6}s", el.as_secs_f64()),"nanos":el.subsec_nanos(),"secs":el.as_secs()},
            "stats":{
                "bytes_printed":acc.bytes,"bytes_searched":stats.bytes_searched,
                "elapsed":{"human":"0.000000s","nanos":0,"secs":0},
                "matched_lines":acc.lines,"matches":acc.matches,
                "searches":stats.files_searched,"searches_with_match":stats.files_matched
            }
        },"type":"summary"}),
    )?;
    writeln!(w)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The rewrite tests below cover every subcommand name.
    #[test]
    fn hook_knows_every_subcommand() {
        let mut names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .filter(|n| n != "help")
            .collect();
        let mut verbs: Vec<String> = crate::rewrite::VERBS
            .iter()
            .map(|v| v.to_string())
            .collect();
        names.sort();
        verbs.sort();
        assert_eq!(verbs, names);
    }

    /// `greeg foo index` would build an index: a subcommand after a pattern is
    /// refused with the spelling that searches a path of that name.
    #[test]
    fn a_subcommand_after_a_pattern_is_refused() {
        let names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .filter(|n| n != "help")
            .collect();
        for name in &names {
            for args in [
                vec!["greeg", "foo", name],
                vec!["greeg", "-e", "foo", name],
                vec!["greeg", "-i", "foo", name, "x"],
            ] {
                let e = parse_cli(&args)
                    .err()
                    .unwrap_or_else(|| panic!("{args:?} parsed"));
                assert_eq!(
                    e.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}: {e}"
                );
                let msg = e.to_string();
                assert!(
                    msg.contains(&format!("`greeg PATTERN -- {name}`"))
                        && msg.contains(&format!("`./{name}`")),
                    "{args:?}: {msg}"
                );
                assert_eq!(msg.trim_end().lines().count(), 1, "{msg}");
            }
            for args in [
                vec!["greeg", "foo", "--", name],
                vec!["greeg", "foo", &format!("./{name}")],
            ] {
                let cli = parse_cli(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
                assert!(cli.cmd.is_none() && cli.paths.len() == 1, "{args:?}");
            }
        }
        for args in [
            vec!["greeg", "def", "foo"],
            vec!["greeg", "-i", "refs", "foo"],
            vec!["greeg", "--", "index"],
        ] {
            parse_cli(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
        let e = parse_cli(["greeg", "foo", "index", "--help"])
            .err()
            .unwrap();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    /// A pattern or path named like a subcommand stays a search operand.
    #[test]
    fn rewritten_operands_named_like_subcommands_are_searched() {
        for v in crate::rewrite::VERBS {
            for (cmd, pattern, paths) in [
                (format!("rg x {v}"), "x", vec![*v]),
                (format!("rg x {v} {v}2"), "x", vec![*v, &format!("{v}2")]),
                (format!("grep -rn x {v}"), "x", vec![*v]),
                (format!("rg {v} x"), *v, vec!["x"]),
                (format!("rg {v} {v}"), *v, vec![*v]),
            ] {
                let words = crate::rewrite::shell_words(
                    &crate::rewrite::rewrite_full(&cmd).unwrap().command,
                )
                .unwrap();
                let cli =
                    Cli::try_parse_from(&words).unwrap_or_else(|e| panic!("{cmd}: {words:?}: {e}"));
                assert!(cli.cmd.is_none(), "{cmd}: {words:?}");
                assert_eq!(cli.pattern.as_deref(), Some(pattern), "{cmd}: {words:?}");
                let got: Vec<String> = cli.paths.iter().map(|p| p.display().to_string()).collect();
                assert_eq!(got, paths, "{cmd}: {words:?}");
            }
        }
    }

    use super::*;

    #[test]
    fn json_data_is_text_when_it_can_be_and_base64_otherwise() {
        assert_eq!(
            json_data(b"a\\b.rs"),
            serde_json::json!({"text": "a\\b.rs"})
        );
        for (raw, b64) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"\xff", "/w=="),
            (b"caf\xff.txt", "Y2Fm/y50eHQ="),
        ] {
            assert_eq!(base64(raw), b64);
        }
        assert_eq!(json_data(b"x\xfe"), serde_json::json!({"bytes": "eP4="}));
    }

    #[test]
    fn patterns_join_like_ripgrep() {
        assert_eq!(join_patterns(&["a".into()], true), ("a".into(), true));
        assert_eq!(
            join_patterns(&["a".into(), "b(".into()], false),
            ("(?:a)|(?:b()".into(), false)
        );
        assert_eq!(
            join_patterns(&["a.b".into(), "-x".into()], true),
            (r"(?:a\.b)|(?:\-x)".into(), false)
        );
        assert_eq!(
            join_patterns(&["Vec<u8>".into(), "zzz".into()], true),
            ("(?:Vec<u8>)|(?:zzz)".into(), false)
        );
        for lit in ["<", ">", "->", "=>", "Vec<u8>", "a—b", "→", " ", "\t"] {
            let (joined, fixed) = join_patterns(&[lit.into(), "zzz".into()], true);
            assert!(!fixed);
            greeg_index::plan::plan(&joined, false, false)
                .unwrap_or_else(|e| panic!("{lit:?}: {e}"));
        }
    }

    #[test]
    fn locations_parse_with_and_without_a_column() {
        assert_eq!(
            parse_location("src/a.rs:12").unwrap(),
            ("src/a.rs".into(), 12)
        );
        assert_eq!(
            parse_location("src/a.rs:12:5").unwrap(),
            ("src/a.rs".into(), 12)
        );
        assert_eq!(
            parse_location("c:/x/a.rs:7").unwrap(),
            ("c:/x/a.rs".into(), 7)
        );
        assert!(parse_location("src/a.rs").is_err());
        assert!(parse_location("src/a.rs:x").is_err());
        assert!(parse_location("12").is_err());
    }

    #[test]
    fn containers_collapse_to_the_last_two() {
        use greeg_lang::DefKind::*;
        let chain = vec![
            (Function, "outer".to_string()),
            (Class, "Cls".to_string()),
            (Method, "m".to_string()),
        ];
        assert_eq!(container_of(&chain, false, false), "Cls.m");
        assert_eq!(container_of(&chain, true, false), "outer.Cls");
        assert_eq!(container_of(&chain, false, true), "outer › Cls › m");
        assert_eq!(container_of(&chain[..1], true, false), "");
    }

    #[test]
    fn line_spans_walk_both_ways() {
        let b = b"aa\nbb\r\ncc\ndd";
        assert_eq!(line_span(b, 3, 7, 3), Some((7, 10)));
        assert_eq!(line_span(b, 3, 7, 1), Some((0, 3)));
        assert_eq!(line_span(b, 3, 7, 2), Some((3, 7)));
        assert_eq!(line_span(b, 3, 7, 4), Some((10, 12)));
        assert_eq!(line_span(b, 3, 7, 5), None);
    }

    #[test]
    fn cli_accepts_ripgrep_cosmetic_flags() {
        for args in [
            vec![
                "greeg",
                "-N",
                "-H",
                "--color",
                "never",
                "--no-heading",
                "-p",
                "--column",
                "foo",
            ],
            vec!["greeg", "-uu", "--no-config", "--trim", "-h", "foo"],
            vec!["greeg", "-e", "-x", "-e", "y", "src"],
            vec!["greeg", "--sort", "path", "-l", "foo"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert!(cli.cmd.is_none());
        }
        let cli = Cli::try_parse_from(["greeg", "-e", "-x", "-e", "y", "src"]).unwrap();
        assert_eq!(cli.regexp, vec!["-x", "y"]);
        assert_eq!(cli.pattern.as_deref(), Some("src"));
        let cli = Cli::try_parse_from(["greeg", "-uu", "foo"]).unwrap();
        assert_eq!(cli.common.unrestricted, 2);
        assert!(
            Cli::try_parse_from(["greeg", "--help"]).is_err(),
            "--help exits through clap's help action"
        );
    }

    /// A kept part is measured with its own token estimate, not the whole
    /// answer's wider one: a cap fits an answer unless it needs more bytes.
    #[test]
    fn max_bytes_measures_what_it_keeps_with_its_own_estimate() {
        let cli = Cli::try_parse_from(["greeg", "--json=greeg", "x"]).unwrap();
        let c = &cli.common;
        let opts = Options {
            pattern: "x".into(),
            budget: 0,
            ..Default::default()
        };
        let mut result = greeg_query::stdin::scan(&opts, "x\n".repeat(20_000).into()).unwrap();
        result.stats.elapsed_ms = 0.0;
        let report = greeg_query::shape::shape(&mut result);
        assert!(report.footer.est_tokens > 10_000);
        let fmt = Fmt {
            chain: false,
            stats: false,
            line_numbers: false,
            stdin: true,
            cols: 0,
            from_grep: false,
        };
        let mut kept = 0;
        for cap in 1..2_000 {
            match keep_within(c, &result, report.clone(), fmt, cap) {
                Ok(r) => {
                    assert!(render_search(c, &result, &r, fmt).unwrap().0.len() <= cap);
                    kept += 1;
                }
                Err(e) => {
                    let need: usize = e.to_string().split(' ').nth(5).unwrap().parse().unwrap();
                    assert!(need > cap, "--max-bytes {cap}: {e}");
                }
            }
        }
        assert!(kept > 1_000);
    }

    /// The clock cannot change what a byte ceiling keeps: its estimate is of
    /// the timings at a fixed width, as its bytes are.
    #[test]
    fn max_bytes_keeps_the_same_answer_whatever_the_clock() {
        let dialect = "--json=greeg";
        let cli = Cli::try_parse_from(["greeg", dialect, "x"]).unwrap();
        let c = &cli.common;
        let opts = Options {
            pattern: "x".into(),
            budget: 0,
            ..Default::default()
        };
        let mut result = greeg_query::stdin::scan(&opts, "x\n".repeat(2_000).into()).unwrap();
        let report = greeg_query::shape::shape(&mut result);
        let fmt = Fmt {
            chain: false,
            stats: false,
            line_numbers: false,
            stdin: true,
            cols: 0,
            from_grep: false,
        };
        let kept = |result: &mut ScanResult, ms: f64, cap: usize| {
            result.stats.elapsed_ms = ms;
            let r = keep_within(c, result, report.clone(), fmt, cap).ok()?;
            let out = render_search(c, result, &r, fmt).unwrap().0;
            Some(greeg_query::tokens::timeless(&out).into_owned())
        };
        for cap in (300..3_000).step_by(7) {
            assert_eq!(
                kept(&mut result, 0.0, cap),
                kept(&mut result, 1234.567890123, cap),
                "{dialect} --max-bytes {cap}"
            );
        }
    }

    /// Global flags given on both sides of a verb: the last one still wins.
    #[test]
    fn the_last_case_or_boundary_flag_wins_across_a_verb() {
        let flags = |args: &[&str]| {
            let c = parse_cli(args)
                .unwrap_or_else(|e| panic!("{args:?}: {e}"))
                .common;
            let case = [c.ignore_case, c.smart_case, c.case_sensitive];
            (case, [c.word, c.line_regexp])
        };
        const I: [bool; 3] = [true, false, false];
        const BIG_S: [bool; 3] = [false, true, false];
        const S: [bool; 3] = [false, false, true];
        const NONE: [bool; 2] = [false, false];
        for (args, want) in [
            (&["greeg", "-s", "refs", "-i", "FOO"][..], (I, NONE)),
            (&["greeg", "-i", "refs", "-s", "FOO"], (S, NONE)),
            (&["greeg", "-i", "refs", "-S", "FOO"], (BIG_S, NONE)),
            (&["greeg", "-S", "refs", "-i", "FOO"], (I, NONE)),
            (&["greeg", "-S", "def", "-s", "FOO"], (S, NONE)),
            (&["greeg", "-s", "def", "-S", "FOO"], (BIG_S, NONE)),
            (&["greeg", "-i", "-s", "refs", "-S", "FOO"], (BIG_S, NONE)),
            (&["greeg", "-S", "refs", "-i", "-s", "FOO"], (S, NONE)),
            (
                &["greeg", "-x", "refs", "-w", "FOO"],
                ([false; 3], [true, false]),
            ),
            (
                &["greeg", "-w", "refs", "-x", "FOO"],
                ([false; 3], [false, true]),
            ),
            (
                &["greeg", "-i", "-x", "def", "-s", "-w", "FOO"],
                (S, [true, false]),
            ),
            // a flag on one side only is kept
            (&["greeg", "-i", "refs", "-w", "FOO"], (I, [true, false])),
            (&["greeg", "-i", "refs", "-i", "FOO"], (I, NONE)),
            (&["greeg", "-i", "-S", "FOO"], (BIG_S, NONE)),
            (&["greeg", "-x", "-w", "FOO"], ([false; 3], [true, false])),
        ] {
            assert_eq!(flags(args), want, "{args:?}");
        }
    }

    /// A flag value that starts with `-` stays a value after the hook's rewrite.
    #[test]
    fn a_rewritten_flag_value_starting_with_a_dash_still_parses() {
        for (cmd, globs, types_not) in [
            ("rg --glob=-a.txt bar", &["-a.txt"][..], &[][..]),
            ("rg -g -a.txt bar", &["-a.txt"], &[]),
            ("rg --glob -a.txt bar", &["-a.txt"], &[]),
            ("rg --type-not=-x bar", &[], &["-x"]),
        ] {
            let r = rewrite::rewrite_full(cmd).unwrap();
            let cli = Cli::try_parse_from(&r.parts[0].rewritten)
                .unwrap_or_else(|e| panic!("{cmd}: {:?}: {e}", r.parts[0].rewritten));
            assert_eq!(cli.common.globs, globs, "{cmd}");
            assert_eq!(cli.common.types_not, types_not, "{cmd}");
            assert_eq!(cli.pattern.as_deref(), Some("bar"), "{cmd}");
        }
    }

    /// A flag greeg cannot honour must fail loudly. `-a` and `-uuu` ask for
    /// binary files, which the index never holds and scan mode stops at; an
    /// answer under them would be missing matches ripgrep reports.
    #[test]
    fn cli_rejects_flags_it_cannot_honour() {
        for (args, want) in [
            (vec!["greeg", "-a", "foo"], "-a/--text"),
            (vec!["greeg", "--text", "foo"], "-a/--text"),
            (vec!["greeg", "-uuu", "foo"], "-uuu"),
        ] {
            let cli = Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let err = build_options(&cli.common, "foo".into(), vec![])
                .expect_err(&format!("{args:?} must be rejected"));
            let msg = err.to_string();
            assert!(msg.contains(want), "{args:?}: {msg}");
        }
        // -u and -uu stay supported: they widen the file set, not the bytes
        for args in [vec!["greeg", "-u", "foo"], vec!["greeg", "-uu", "foo"]] {
            let cli = Cli::try_parse_from(&args).unwrap();
            let o = build_options(&cli.common, "foo".into(), vec![]).unwrap();
            assert!(o.no_ignore, "{args:?}");
        }
    }
}
