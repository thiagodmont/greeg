//! Scan-mode search: walk, match with ripgrep's crates, classify each hit with
//! the language layer, score it, and hand a `ScanResult` to `shape`.

pub mod change;
pub mod find;
pub mod impact_diff;
pub mod indexed;
mod ordered;
pub mod outcome;
pub mod precise;
mod select;
pub mod session;
mod session_store;
pub mod shape;
pub mod stdin;
pub mod tokens;
pub mod verbs;

use anyhow::{Context, Result};
use greeg_index::tree::Tree;
use greeg_lang::defs::{Outline, outline};
use greeg_lang::lexer::{Lexed, SpanKind, lex};
use greeg_lang::{DefKind, FileFlags, Lang, content_flags, is_import_line, path_flags};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkMatch};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const MAX_HITS_PER_FILE: usize = 64;
/// Lines a ranked search keeps per file from each of two pools, whole-word
/// matches and the rest, best first, beside its definitions.
pub const RANKED_LINES: usize = 16;
/// Definition lines kept per file beyond `MAX_HITS_PER_FILE` (C10).
pub const MAX_DEFS_PER_FILE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Files,
    Count,
    Outline,
    Content,
    Block,
}

/// Whether an empty answer may retry with relaxed word/case/name matching.
/// Exact still honors the caller's explicit flags, including `-i` and `-S`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchingPolicy {
    Exact,
    Discover,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub pattern: String,
    pub fixed_strings: bool,
    pub case_insensitive: bool,
    pub smart_case: bool,
    pub word: bool,
    pub line_regexp: bool,
    pub multiline: bool,
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
    pub globs: Vec<String>,
    /// Globs that skip matching files only, never directories (grep's `--exclude`).
    pub exclude_files: Vec<String>,
    pub types: Vec<String>,
    pub types_not: Vec<String>,
    pub no_ignore: bool,
    pub hidden: bool,
    pub threads: usize,
    pub max_filesize: u64,
    pub mode: Mode,
    pub budget: usize,
    /// Hard ceiling on the answer's stdout bytes; 0: none.
    pub max_bytes: usize,
    pub near: Vec<String>,
    pub no_tests: bool,
    pub no_vendored: bool,
    pub no_generated: bool,
    pub all: bool,
    pub kinds: Vec<HitKind>,
    pub matching: MatchingPolicy,
    pub max_columns: usize,
    pub per_file_cap: usize,
    pub context: Option<usize>,
    pub before: usize,
    pub after: usize,
    /// Use the persistent index when one exists (built in the background otherwise).
    pub use_index: bool,
    pub fresh: greeg_index::fresh::Mode,
    pub index_dir: Option<PathBuf>,
    /// Re-parse shown files with tree-sitter for exact call/type/member kinds.
    pub precise: bool,
    /// `--sort path`: path order for `-l`/`-c` (ranked layouts keep score order).
    pub sort_path: bool,
    /// A ranked search classifies and counts every matched line, and keeps
    /// this many of the best per pool ([`RANKED_LINES`]); 0 keeps the first
    /// [`MAX_HITS_PER_FILE`].
    pub keep_lines: usize,
    /// The request is a rewritten `grep -r`: globs apply to named paths, as
    /// grep's `--include`/`--exclude`/`--exclude-dir` do. Otherwise filters
    /// never apply to a named path, as in ripgrep.
    pub from_grep: bool,
    /// A streamed file split into parts is counted in a second pass, so
    /// each part carries [`Part::file_total`].
    pub count_parts: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            pattern: String::new(),
            fixed_strings: false,
            case_insensitive: false,
            smart_case: false,
            word: false,
            line_regexp: false,
            multiline: false,
            root: PathBuf::from("."),
            paths: vec![],
            globs: vec![],
            exclude_files: vec![],
            types: vec![],
            types_not: vec![],
            no_ignore: false,
            hidden: false,
            threads: 0,
            max_filesize: 4 << 20,
            mode: Mode::Content,
            budget: 2000,
            max_bytes: 0,
            near: vec![],
            no_tests: false,
            no_vendored: false,
            no_generated: false,
            all: false,
            kinds: vec![],
            matching: MatchingPolicy::Exact,
            max_columns: 200,
            per_file_cap: 4,
            context: None,
            before: 0,
            after: 0,
            use_index: true,
            fresh: greeg_index::fresh::Mode::Auto,
            index_dir: None,
            precise: false,
            sort_path: false,
            keep_lines: 0,
            from_grep: false,
            count_parts: false,
        }
    }
}

impl Options {
    /// The user asked for explicit context (`-A/-B/-C`).
    pub fn explicit_context(&self) -> bool {
        self.context.is_some() || self.before > 0 || self.after > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HitKind {
    Def,
    Import,
    Call,
    Type,
    Member,
    Ident,
    Docstring,
    Comment,
    Str,
}

impl HitKind {
    pub const ALL: [HitKind; 9] = [
        HitKind::Def,
        HitKind::Import,
        HitKind::Call,
        HitKind::Type,
        HitKind::Member,
        HitKind::Ident,
        HitKind::Docstring,
        HitKind::Comment,
        HitKind::Str,
    ];
    pub fn name(self) -> &'static str {
        match self {
            HitKind::Def => "def",
            HitKind::Import => "import",
            HitKind::Call => "call",
            HitKind::Type => "type",
            HitKind::Member => "member",
            HitKind::Ident => "ident",
            HitKind::Docstring => "doc",
            HitKind::Comment => "comment",
            HitKind::Str => "string",
        }
    }
    pub fn parse(s: &str) -> Option<HitKind> {
        Some(match s {
            "def" => HitKind::Def,
            "import" => HitKind::Import,
            "call" => HitKind::Call,
            "type" => HitKind::Type,
            "member" => HitKind::Member,
            "ident" => HitKind::Ident,
            "doc" | "docstring" => HitKind::Docstring,
            "comment" => HitKind::Comment,
            "string" | "str" => HitKind::Str,
            _ => return None,
        })
    }
    /// Ranking weight (calls above imports, imports are the
    /// least informative code kind).
    pub fn weight(self) -> f32 {
        match self {
            HitKind::Def => 1.0,
            HitKind::Call => 0.6,
            HitKind::Type => 0.5,
            HitKind::Member => 0.45,
            HitKind::Import => 0.45,
            HitKind::Ident => 0.4,
            HitKind::Docstring => 0.3,
            HitKind::Comment => 0.25,
            HitKind::Str => 0.25,
        }
    }
    pub fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    /// First line of the match (1-based).
    pub line: u32,
    /// Absolute byte offset of the (untrimmed) line start.
    pub line_start: u32,
    /// Absolute byte offset of the match that stands for the line: the first,
    /// or under a kind filter the first of a requested kind.
    pub match_start: u32,
    /// End of that match; may pass the line end under `-U`.
    pub match_end: u32,
    /// The submatches kept on this line as absolute byte ranges, in line
    /// order, when there are several (match_start..match_end among them, not
    /// always first); empty for one. A budgeted search keeps the first 8;
    /// `--budget 0` and stdin keep every one. Read them through
    /// [`raw_submatches`](Self::raw_submatches).
    pub submatches: Box<[(u32, u32)]>,
    pub kind: HitKind,
    /// Enclosing definition chain, outermost first.
    pub chain: Box<[(DefKind, String)]>,
    pub def_idx: Option<u32>,
    pub score: f32,
    /// The match is the whole pattern as a word, exact case (`is_exact`).
    pub exact: bool,
    /// The untrimmed line without its terminator (ripgrep's `lines.text` minus `\n`).
    pub raw: Box<[u8]>,
}

/// A line's submatches as a hit keeps them: none stored for one.
pub(crate) fn several(subs: Vec<(u32, u32)>) -> Box<[(u32, u32)]> {
    if subs.len() > 1 {
        subs.into_boxed_slice()
    } else {
        Box::default()
    }
}

impl Hit {
    /// Whether [`display`](Self::display) clips the line, without clipping it.
    pub fn clipped(&self, max_cols: usize) -> bool {
        let line = greeg_lang::trim_start(&self.raw);
        max_cols != 0 && line.strip_suffix(b"\r").unwrap_or(line).len() > max_cols
    }

    /// The line as shown: trimmed at the start and clipped to `max_cols`
    /// around the match (0: never), and whether it was clipped. Only a
    /// clipped line is copied.
    pub fn display(&self, max_cols: usize) -> (std::borrow::Cow<'_, [u8]>, bool) {
        let line = greeg_lang::trim_start(&self.raw);
        if max_cols == 0 || line.len() <= max_cols {
            return (std::borrow::Cow::Borrowed(line), false);
        }
        let lead = self.raw.len() - line.len();
        let ms = (self.match_start - self.line_start) as usize;
        let me = (self.match_end - self.line_start) as usize;
        let (text, clipped, _) = clip_line(
            line,
            ms.saturating_sub(lead),
            me.saturating_sub(lead),
            max_cols,
        );
        (std::borrow::Cow::Owned(text), clipped)
    }
    /// Column (byte offset) of `match_start` within `raw`.
    pub fn column(&self) -> u32 {
        self.match_start - self.line_start
    }
    /// The kept submatch ranges (see [`submatches`](Self::submatches))
    /// relative to `raw`, clamped to the line.
    pub fn raw_submatches(&self) -> Vec<(u32, u32)> {
        let len = self.raw.len() as u32;
        let one = [(self.match_start, self.match_end)];
        let subs: &[(u32, u32)] = if self.submatches.is_empty() {
            &one
        } else {
            &self.submatches
        };
        subs.iter()
            .map(|&(s, e)| {
                (
                    (s - self.line_start).min(len),
                    (e - self.line_start).min(len),
                )
            })
            .collect()
    }
}

/// A file's bytes plus its line-start table, read once per query and shared
/// by refine, context extraction, block extraction and `--precise`.
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub bytes: Vec<u8>,
    /// `starts[i]` is the byte offset of line `i + 1`.
    starts: Vec<u32>,
}

impl Source {
    pub fn new(bytes: Vec<u8>) -> Source {
        let mut starts = Vec::with_capacity(bytes.len() / 32 + 1);
        starts.push(0);
        for i in memchr::memchr_iter(b'\n', &bytes) {
            starts.push(i as u32 + 1);
        }
        Source { bytes, starts }
    }
    pub fn line_count(&self) -> u32 {
        self.starts.len() as u32
    }
    /// 1-based line number of a byte offset.
    pub fn line_of(&self, off: u32) -> u32 {
        self.starts.partition_point(|&s| s <= off) as u32
    }
    /// Line `n` (1-based) without its terminator (`\r\n` stripped too).
    pub fn line(&self, n: u32) -> Option<&[u8]> {
        let i = n.checked_sub(1)? as usize;
        let s = *self.starts.get(i)? as usize;
        let e = self
            .starts
            .get(i + 1)
            .map(|&e| e as usize - 1)
            .unwrap_or(self.bytes.len());
        let l = &self.bytes[s..e.max(s)];
        Some(l.strip_suffix(b"\r").unwrap_or(l))
    }
    /// Lines `from..=to` (1-based, clamped) as owned rows.
    pub fn lines(&self, from: u32, to: u32) -> (u32, Vec<Vec<u8>>) {
        let from = from.max(1);
        let to = to.min(self.line_count());
        let mut out = Vec::new();
        let mut n = from;
        while n <= to {
            if let Some(l) = self.line(n) {
                out.push(l.to_vec());
            }
            n += 1;
        }
        (from, out)
    }
    /// Last line (1-based) of a byte range starting on `start_line`.
    pub fn end_line(&self, start: u32, end: u32) -> u32 {
        let end = (end as usize).min(self.bytes.len());
        let last = end.saturating_sub(1).max(start as usize);
        self.line_of(last as u32).max(1)
    }
}

/// How a file's bytes are encoded, as greeg decodes them before searching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Utf8,
    /// UTF-8 after a byte order mark.
    Utf8Bom,
    /// UTF-16 after a byte order mark, transcoded to UTF-8.
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    /// The encoding a byte order mark at the start of `b` names.
    pub fn sniff(b: &[u8]) -> Encoding {
        if b.starts_with(&[0xFF, 0xFE]) {
            Encoding::Utf16Le
        } else if b.starts_with(&[0xFE, 0xFF]) {
            Encoding::Utf16Be
        } else if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
            Encoding::Utf8Bom
        } else {
            Encoding::Utf8
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
        }
    }

    /// Whether offsets index the file's bytes or the UTF-8 decoded from it.
    pub fn transcoded(self) -> bool {
        matches!(self, Encoding::Utf16Le | Encoding::Utf16Be)
    }
}

/// Matched lines a streamed file hands over at once, held back ones included.
pub const PART_LINES: usize = 1024;

/// Where one part of a file's matches lies among its parts. A file that is
/// not split is one part that is both first and last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub first: bool,
    pub last: bool,
    /// Matched lines of the whole file (after `--kind`). A whole file always
    /// carries it; a split file's parts only with [`Options::count_parts`],
    /// and 0 otherwise.
    pub file_total: usize,
    /// The matched lines that follow this part's last line, as many as its
    /// after-context reaches: they are printed with the next part.
    pub next_matches: Vec<u32>,
}

impl Default for Part {
    fn default() -> Part {
        Part {
            first: true,
            last: true,
            file_total: 0,
            next_matches: Vec::new(),
        }
    }
}

impl Part {
    pub fn is_whole(&self) -> bool {
        self.first && self.last
    }
}

#[derive(Clone, Debug)]
pub struct FileResult {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub path: PathBuf,
    pub lang: Lang,
    pub flags: FileFlags,
    pub size: u64,
    pub age_days: f32,
    /// Modification time in Unix seconds (0 when unknown).
    pub mtime: u64,
    pub prior: f32,
    pub hits: Vec<Hit>,
    /// Matched lines in the file after `--kind` filtering (lines beyond the
    /// cap are counted only; with a kind filter the count is of retained hits).
    pub total: usize,
    /// Matched lines before any `--kind` filter.
    pub total_unfiltered: usize,
    /// Kinds of the kept lines (`hits`), or of every matched line when the
    /// search counts them all ([`Options::keep_lines`]).
    pub kinds: [u32; 9],
    /// What the matched lines not kept in `hits` hold, when the search
    /// counted every line.
    pub dropped: Option<Box<Dropped>>,
    /// Definitions referenced by `hits[..].def_idx` (only those; a file can hold thousands).
    pub defs: Vec<DefSummary>,
    /// Kinds, chains and `defs` are final (from the index); `refine` skips the file.
    pub refined: bool,
    /// Index file id when the result came from the index.
    pub file_id: Option<u32>,
    /// The file's bytes once something needed them (read at most once per query).
    pub src: Option<Source>,
    /// Where the first line starts: 3 after a UTF-8 BOM, otherwise 0.
    pub bom: u32,
    /// Bytes searched: decoded, and without a UTF-8 BOM.
    pub searched: u64,
    /// Where a NUL past the first 64 KiB ended the search (an offset in the
    /// buffer, a UTF-8 BOM included).
    pub binary_offset: Option<u64>,
    pub encoding: Encoding,
    /// Where it is read from: a path below a tree, or `path` as named.
    pub(crate) below: Option<(Arc<Tree>, Vec<u8>)>,
}

impl FileResult {
    /// `rel` as text to read (`greeg_index::rel::display`).
    pub fn rel_text(&self) -> std::borrow::Cow<'_, str> {
        greeg_index::rel::display(&self.rel)
    }
    pub(crate) fn empty() -> FileResult {
        FileResult {
            rel: Vec::new(),
            path: PathBuf::new(),
            lang: Lang::None,
            flags: FileFlags::default(),
            size: 0,
            age_days: 0.0,
            mtime: 0,
            prior: 0.0,
            hits: vec![],
            total: 0,
            total_unfiltered: 0,
            kinds: [0; 9],
            dropped: None,
            defs: vec![],
            refined: false,
            file_id: None,
            src: None,
            bom: 0,
            searched: 0,
            binary_offset: None,
            encoding: Encoding::Utf8,
            below: None,
        }
    }
    /// Read the file (once) and return it.
    pub fn source(&mut self) -> Option<&Source> {
        if self.src.is_none() {
            let mut bytes = match &self.below {
                Some((tree, rel)) => tree.read(rel).ok()?,
                None => fs::read(&self.path).ok()?,
            };
            greeg_lang::transcode_utf16(&mut bytes);
            self.src = Some(Source::new(bytes));
        }
        self.src.as_ref()
    }
}

/// Matched lines a ranked search counted but did not keep.
#[derive(Clone, Debug, Default)]
pub struct Dropped {
    pub lines: u32,
    /// Of them, those whose match is the pattern as a whole word.
    pub exact: u32,
    /// For an identifier query: the longer identifiers the others lie in.
    pub near_names: Box<[Box<str>]>,
}

#[derive(Clone, Debug)]
pub struct DefSummary {
    pub name: String,
    pub kind: DefKind,
    pub line: u32,
    pub start: u32,
    pub end: u32,
    pub chain: Vec<(DefKind, String)>,
    /// Symbol flags (SYM_EXPORTED, SYM_HAS_DOC, SYM_TEST) when known.
    pub flags: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    /// The most match records held at once while one search ran (tests only).
    #[cfg(test)]
    pub max_held: usize,
    pub files_walked: usize,
    pub files_searched: usize,
    /// Bytes searched, as decoded and without a UTF-8 BOM, as ripgrep counts;
    /// a file skipped as binary counts none.
    pub bytes_searched: u64,
    pub files_matched: usize,
    /// Matched lines after `--kind` filtering.
    pub total_hits: usize,
    /// Matched lines before `--kind` filtering.
    pub total_unfiltered: usize,
    /// Kept lines by kind (`FileResult::kinds` summed): every matched line up
    /// to the per-file cap, plus definitions kept past it, one per file under `-c`.
    pub by_kind: [usize; 9],
    pub skipped_binary: usize,
    /// Files searched only up to a NUL past their first 64 KiB.
    pub binary_tails: usize,
    pub skipped_huge: usize,
    /// Files that could not be opened or read and directories that could not
    /// be listed, in path order.
    pub unreadable: Vec<Unreadable>,
    pub demoted_files: usize,
    pub demoted_hits: usize,
    pub minified_hits: usize,
    pub elapsed_ms: f64,
    pub threads: usize,
    pub cpu_read_ms: f64,
    pub cpu_search_ms: f64,
    pub cpu_classify_ms: f64,
    pub refine_ms: f64,
    /// "scan", "index" or "index+scan" (index unavailable this query)
    pub source: &'static str,
    pub candidates: usize,
    pub fresh_method: &'static str,
    pub fresh_ms: f64,
    pub fresh_changed: usize,
    /// Whole seconds since the last stat pass, when the event check answered
    /// and one is recorded (`Manifest::stat_pass_unix_ms`).
    pub fresh_stat_pass_age_s: Option<u64>,
    /// Changed files answered from disk this query; the delta follows the answer.
    pub fresh_deferred: usize,
    /// The check found changes the index does not hold yet (files,
    /// directories or skipped children): a later read must check again.
    pub fresh_pending: bool,
    pub plan: String,
    /// Why the index did not answer: empty when it did, `not used` under
    /// `--no-index`.
    pub index_skipped: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Rung {
    #[default]
    Exact,
    NoWord,
    CaseInsensitive,
    /// Split-token search over the symbol names (rung 3): the names that matched.
    SplitTokens(Vec<String>),
    /// Fuzzy (Levenshtein) search over the symbol names (rung 4).
    Fuzzy(Vec<String>),
    Ignored,
}

impl Rung {
    pub fn name(&self) -> &'static str {
        match self {
            Rung::Exact => "exact",
            Rung::NoWord => "without word boundary",
            Rung::CaseInsensitive => "case-insensitive",
            Rung::SplitTokens(_) => "split tokens",
            Rung::Fuzzy(_) => "fuzzy",
            Rung::Ignored => "in ignored/hidden files",
        }
    }
    /// Human description including the substituted names.
    pub fn describe(&self) -> String {
        match self {
            Rung::SplitTokens(v) | Rung::Fuzzy(v) => format!("{} → {}", self.name(), v.join(", ")),
            _ => self.name().to_string(),
        }
    }
}

#[derive(Debug)]
pub struct ScanResult {
    pub opts: Options,
    pub files: Vec<FileResult>,
    pub stats: Stats,
    pub rung: Rung,
    /// Hits that exist only in gitignored/hidden files (rung 5): (files, hits).
    pub ignored_only: Option<(usize, usize)>,
    /// Rung 5 stopped at its time/count bound: `ignored_only` is a lower bound.
    pub ignored_partial: bool,
    /// Identifiers containing the query, with file counts, from the index's
    /// word dictionary (a bare identifier answered from the word postings has
    /// no near-miss hits of its own).
    pub related_index: Vec<(String, usize)>,
}

pub(crate) fn default_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    if cfg!(target_os = "macos") {
        cores.min(4)
    } else {
        cores
    }
}

/// Whether `pattern` is a regex greeg's matcher accepts.
pub fn pattern_compiles(pattern: &str) -> bool {
    let mut b = RegexMatcherBuilder::new();
    b.multi_line(true).line_terminator(Some(b'\n'));
    b.build(pattern).is_ok()
}

pub(crate) fn build_matcher(o: &Options) -> Result<RegexMatcher> {
    let mut b = RegexMatcherBuilder::new();
    b.case_insensitive(o.case_insensitive)
        .case_smart(o.smart_case && !o.case_insensitive)
        .word(o.word)
        .multi_line(true)
        .fixed_strings(o.fixed_strings)
        .whole_line(o.line_regexp);
    if !o.multiline {
        b.line_terminator(Some(b'\n'));
    }
    b.build(&o.pattern)
        .with_context(|| format!("invalid pattern {:?}", o.pattern))
}

/// ripgrep's default file types plus greeg aliases (`rs`, `kt`, `python`, …)
/// and the runtime-loaded languages; `-t`/`-T` are applied with ripgrep's
/// precedence (a whitelist glob wins over a type filter).
pub(crate) fn build_types(o: &Options) -> Result<ignore::types::Types> {
    let mut tb = ignore::types::TypesBuilder::new();
    tb.add_defaults();
    for l in greeg_lang::extra::registry() {
        for e in &l.extensions {
            let _ = tb.add(l.name, &format!("*.{e}"));
        }
    }
    let alias = |t: &str| -> String {
        match t {
            "rs" => "rust",
            "kt" => "kotlin",
            "python" => "py",
            "javascript" => "js",
            "typescript" => "ts",
            "text" => "txt",
            x => x,
        }
        .to_string()
    };
    for t in &o.types {
        tb.select(&alias(t));
    }
    for t in &o.types_not {
        tb.negate(&alias(t));
    }
    tb.build()
        .map_err(|e| anyhow::anyhow!("unrecognized file type: {e}"))
}

/// Bounds for one scan pass (used by ladder rung 5, which must stay cheap).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScanBounds {
    pub(crate) deadline: Option<Instant>,
    /// Never descend into `.git/`.
    pub(crate) skip_git: bool,
    /// Stop after this many matched files (0 = unbounded).
    pub(crate) max_matched: usize,
}

/// Where a scan walks from: the paths named on the command line, or the root.
fn walk_roots(o: &Options) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = if o.paths.is_empty() {
        vec![o.root.clone()]
    } else {
        o.paths.clone()
    };
    roots.dedup();
    roots
}

fn walker(o: &Options, threads: usize, bounds: &ScanBounds) -> Result<ignore::WalkParallel> {
    Ok(walk_builder(o, threads, bounds)?.build_parallel())
}

/// The directory-only exclusions among the globs (`!name/`, what
/// `--exclude-dir` becomes): the only globs grep applies to a named directory.
pub(crate) fn dir_excludes(o: &Options) -> Result<Option<ignore::overrides::Override>> {
    let dirs: Vec<&String> = o
        .globs
        .iter()
        .filter(|g| g.starts_with('!') && g.ends_with('/'))
        .collect();
    if dirs.is_empty() {
        return Ok(None);
    }
    let mut ob = ignore::overrides::OverrideBuilder::new(&o.root);
    for g in dirs {
        ob.add(g).with_context(|| format!("bad glob {g:?}"))?;
    }
    Ok(Some(ob.build()?))
}

/// Whether grep's globs exclude a walk root: a named file against every
/// glob, a named directory only against a directory-only glob.
fn operand_excluded(
    o: &Options,
    ov: &ignore::overrides::Override,
    dov: Option<&ignore::overrides::Override>,
    files: Option<&ignore::overrides::Override>,
    root: &Path,
) -> bool {
    let rel = greeg_index::rel::of(&o.root, root);
    let path = greeg_index::rel::as_path(&rel);
    if root.is_dir() {
        dov.is_some_and(|d| d.matched(path, true).is_ignore())
    } else {
        ov.matched(path, false).is_ignore()
            || files.is_some_and(|f| f.matched(path, false).is_ignore())
    }
}

pub(crate) fn walk_builder(
    o: &Options,
    threads: usize,
    bounds: &ScanBounds,
) -> Result<ignore::WalkBuilder> {
    let overrides = if o.globs.is_empty() {
        None
    } else {
        let mut ob = ignore::overrides::OverrideBuilder::new(&o.root);
        for g in &o.globs {
            ob.add(g).with_context(|| format!("bad glob {g:?}"))?;
        }
        Some(ob.build()?)
    };
    let mut roots = walk_roots(o);
    let mut nothing = false;
    if o.from_grep
        && let Some(ov) = &overrides
    {
        // grep applies its globs to the operands too; the walker never does
        let dov = dir_excludes(o)?;
        let files = exclude_files_override(o)?;
        roots.retain(|r| !operand_excluded(o, ov, dov.as_ref(), files.as_ref(), r));
        if roots.is_empty() {
            // the walk yields only the root directory, which is no file
            nothing = true;
            roots = vec![o.root.clone()];
        }
    }
    let mut wb = ignore::WalkBuilder::new(&roots[0]);
    for r in &roots[1..] {
        wb.add(r);
    }
    wb.hidden(!o.hidden)
        .git_ignore(!o.no_ignore)
        .git_global(!o.no_ignore)
        .git_exclude(!o.no_ignore)
        .ignore(!o.no_ignore)
        .parents(!o.no_ignore)
        .threads(threads);
    if nothing {
        wb.max_depth(Some(0));
    }
    // greeg's own directories are never searched
    let owned = greeg_index::owned_ids(o.index_dir.as_deref());
    let skip_git = bounds.skip_git;
    let exclude_files = exclude_files_override(o)?;
    let from_grep = o.from_grep;
    wb.filter_entry(move |e| {
        if greeg_index::is_owned(&owned, e) || skip_git && e.file_name() == ".git" {
            return false;
        }
        let is_dir = e.file_type().is_some_and(|t| t.is_dir());
        // operands are never filtered, as with `-g`, except under grep's own rules
        is_dir
            || e.depth() == 0 && !from_grep
            || !exclude_files
                .as_ref()
                .is_some_and(|ov| ov.matched(e.path(), false).is_ignore())
    });
    if !o.types.is_empty() || !o.types_not.is_empty() {
        wb.types(build_types(o)?);
    }
    if let Some(ov) = overrides {
        wb.overrides(ov);
    }
    Ok(wb)
}

/// The `--exclude-files` globs as ignore globs (`!GLOB`), to test files only.
pub(crate) fn exclude_files_override(o: &Options) -> Result<Option<ignore::overrides::Override>> {
    if o.exclude_files.is_empty() {
        return Ok(None);
    }
    let mut ob = ignore::overrides::OverrideBuilder::new(&o.root);
    for g in &o.exclude_files {
        ob.add(&format!("!{g}"))
            .with_context(|| format!("bad glob {g:?}"))?;
    }
    Ok(Some(ob.build()?))
}

/// One matched line as recorded by the sink: line number, absolute line
/// start, and the submatches on that line (absolute ranges).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LineHit {
    pub(crate) line: u32,
    pub(crate) line_start: u32,
    pub(crate) subs: Vec<(u32, u32)>,
    /// The occurrence that stands for the line: the first, or under a kind
    /// filter the first one of a requested kind.
    pub(crate) primary: usize,
    /// Its kind, when the filter classified it.
    pub(crate) kind: Option<HitKind>,
}

/// Kind of one occurrence (match start, match end, line start) in the file
/// being searched.
pub(crate) type KindOf<'a> = &'a dyn Fn(u32, u32, u32) -> HitKind;

/// `KindOf` for a file's contents: the index's span-table classifier.
pub(crate) type SpanKindOf<'a> = &'a dyn Fn(&[u8], u32, u32, u32) -> HitKind;

/// Sink that groups matches by line: the first `cap` matched lines are
/// recorded with all their submatches, later lines are only counted, except
/// definition lines (the match overlaps the defined name), which are kept up
/// to `def_cap` so a definition after 64 uses is never hidden (C10).
///
/// Under a kind filter a line matches only when one of its occurrences has a
/// requested kind; that happens before the cap, the counts and `-l`'s stop.
pub(crate) struct CollectSink<'a> {
    pub(crate) matcher: &'a RegexMatcher,
    pub(crate) lang: Lang,
    pub(crate) hits: Vec<LineHit>,
    /// Matched lines (ripgrep's `-c` count), after the kind filter.
    pub(crate) total: usize,
    /// Matched lines before the kind filter.
    pub(crate) total_all: usize,
    pub(crate) filter: Option<(KindOf<'a>, &'a [HitKind])>,
    pub(crate) max_per_line: usize,
    pub(crate) cap: usize,
    pub(crate) keep_defs: bool,
    pub(crate) def_cap: usize,
    pub(crate) defs_kept: usize,
    /// `-l`: stop after the first matched line.
    pub(crate) first_only: bool,
    /// Offset of the searched slice within the file (3 after a UTF-8 BOM).
    pub(crate) base: u32,
    pub(crate) multiline: bool,
    /// Called with the recorded lines once `spill_at` of them are held, all
    /// complete; it takes those it wants.
    pub(crate) spill: Option<&'a mut Spill<'a>>,
    pub(crate) spill_at: usize,
}

pub(crate) type Spill<'a> = dyn FnMut(&mut Vec<LineHit>) + 'a;

impl<'a> CollectSink<'a> {
    pub(crate) fn new(
        matcher: &'a RegexMatcher,
        lang: Lang,
        cap: usize,
        keep_defs: bool,
        multiline: bool,
    ) -> CollectSink<'a> {
        CollectSink {
            matcher,
            lang,
            hits: Vec::new(),
            total: 0,
            total_all: 0,
            filter: None,
            // unlimited output keeps every occurrence, as ripgrep does
            max_per_line: if cap == usize::MAX { usize::MAX } else { 8 },
            cap,
            keep_defs,
            def_cap: MAX_DEFS_PER_FILE,
            defs_kept: 0,
            first_only: false,
            base: 0,
            multiline,
            spill: None,
            spill_at: usize::MAX,
        }
    }
}

impl Sink for CollectSink<'_> {
    type Error = io::Error;
    fn matched(&mut self, _s: &Searcher, m: &SinkMatch<'_>) -> Result<bool, io::Error> {
        let block_line = m.line_number().unwrap_or(0) as u32;
        let block_start = m.absolute_byte_offset() as u32 + self.base;
        let bytes = m.bytes();
        // a multi-line block (only under -U): line numbers are counted per match
        let multi = self.multiline
            && memchr::memchr(b'\n', &bytes[..bytes.len().saturating_sub(1)]).is_some();
        let mut nl_pos = 0usize; // scanned up to here for newlines
        let mut nl_count = 0u32;
        let mut line_off = 0usize; // start of the current line within `bytes`
        let mut last_line: Option<u32> = None;
        // the current line: its submatches so far, and whether it qualified / was kept
        let mut subs: Vec<(u32, u32)> = Vec::new();
        let mut qualified = false;
        let mut last_kept = false;
        let mut stop = false;
        let _ = self.matcher.find_iter(bytes, |mat| {
            if multi {
                for i in memchr::memchr_iter(b'\n', &bytes[nl_pos..mat.start()]) {
                    nl_count += 1;
                    line_off = nl_pos + i + 1;
                }
                nl_pos = mat.start();
            }
            let line = block_line + nl_count;
            let ms = block_start + mat.start() as u32;
            let me = block_start + mat.end() as u32;
            if last_line != Some(line) {
                last_line = Some(line);
                self.total_all += 1;
                subs.clear();
                qualified = false;
                last_kept = false;
            }
            if qualified {
                if last_kept
                    && let Some(h) = self.hits.last_mut()
                    && h.subs.len() < self.max_per_line
                {
                    h.subs.push((ms, me));
                }
                return true;
            }
            let line_start = block_start + line_off as u32;
            let kind = match self.filter {
                None => None,
                Some((kind_of, kinds)) => {
                    let k = kind_of(ms, me, line_start);
                    if !kinds.contains(&k) {
                        if subs.len() < self.max_per_line {
                            subs.push((ms, me));
                        }
                        return true;
                    }
                    Some(k)
                }
            };
            qualified = true;
            self.total += 1;
            let keep = if self.hits.len() < self.cap {
                true
            } else if self.keep_defs && self.defs_kept < self.def_cap {
                let le = memchr::memchr(b'\n', &bytes[mat.start()..])
                    .map(|k| mat.start() + k)
                    .unwrap_or(bytes.len());
                let l = &bytes[line_off..le];
                let (lms, lme) = (mat.start() - line_off, mat.end().min(le) - line_off);
                let is_def = greeg_lang::defs::is_def_name_on_line(
                    self.lang,
                    l,
                    lms,
                    lme,
                    greeg_lang::defs::line_code(self.lang, l),
                );
                if is_def {
                    self.defs_kept += 1;
                }
                is_def
            } else {
                false
            };
            last_kept = keep;
            if keep {
                // the qualifying occurrence always fits the per-line limit
                subs.truncate(self.max_per_line.saturating_sub(1));
                let primary = subs.len();
                subs.push((ms, me));
                if self.hits.len() >= self.spill_at
                    && let Some(spill) = &mut self.spill
                {
                    spill(&mut self.hits);
                }
                self.hits.push(LineHit {
                    line,
                    line_start,
                    subs: std::mem::take(&mut subs),
                    primary,
                    kind,
                });
            }
            if self.first_only {
                stop = true;
                return false;
            }
            true
        });
        Ok(!stop)
    }
}

/// ripgrep's first read of a file: a NUL in it makes the whole file binary.
const BINARY_PROBE: usize = 64 * 1024;

/// The end of the text to search in `body` and the offset of the NUL that
/// ended it, or None when the file is binary. A NUL in the first 64 KiB makes
/// it binary; a later one ends the search at the start of its line, where
/// ripgrep stops reading.
pub(crate) fn text_extent(body: &[u8]) -> Option<(usize, Option<usize>)> {
    match memchr::memchr(0, body) {
        None => Some((body.len(), None)),
        Some(p) if p < BINARY_PROBE => None,
        Some(p) => {
            let line = memchr::memrchr(b'\n', &body[..p]).map_or(0, |i| i + 1);
            Some((line, Some(p)))
        }
    }
}

/// `near` holds paths as `--near` gives them or as a session keeps them
/// (`greeg_index::rel::key`); both are compared as bytes.
fn near_weight(rel: &[u8], near: &[String]) -> f32 {
    use greeg_index::rel::{as_path, from_key, parent};
    if near.is_empty() {
        return 1.0;
    }
    let dir = parent(rel);
    let mut best = 0.7f32;
    for n in near {
        let n = from_key(n);
        let mut n = n.as_slice();
        while let [rest @ .., b'/'] = n {
            n = rest;
        }
        let ndir = if as_path(n).extension().is_some() {
            parent(n)
        } else {
            n
        };
        if rel.starts_with(n) || dir == ndir || (ndir.is_empty() && !rel.contains(&b'/')) {
            return 1.0;
        }
        if parent(dir) == parent(ndir) {
            best = best.max(0.85);
        }
    }
    best
}

const MOCK_SEGMENTS: &[&str] = &[
    "mock",
    "mocks",
    "__mocks__",
    "stub",
    "stubs",
    "fake",
    "fakes",
];

/// `greeg_lang::path_flags` of a path's bytes; names that are not UTF-8
/// are read as `greeg_index::rel::display` shows them.
pub(crate) fn path_flags_of(rel: &[u8]) -> FileFlags {
    path_flags(&greeg_index::rel::display(rel))
}

/// A path with a `mock`/`stub`/`fake` directory or file stem: demoted like tests.
pub fn is_mock_path(rel: &str) -> bool {
    let mut parts = rel.split('/').peekable();
    while let Some(seg) = parts.next() {
        let is_file = parts.peek().is_none();
        let stem = if is_file {
            seg.split('.').next().unwrap_or(seg)
        } else {
            seg
        };
        if stem.len() <= 10 && MOCK_SEGMENTS.iter().any(|m| m.eq_ignore_ascii_case(stem)) {
            return true;
        }
    }
    false
}

/// Location weight shared by search and the verbs.
pub(crate) fn loc_weight(flags: FileFlags, rel: &str, all: bool) -> f32 {
    if all {
        1.0
    } else if flags.has(FileFlags::MINIFIED) {
        0.1
    } else if flags.has(FileFlags::GENERATED | FileFlags::VENDORED | FileFlags::LOCKFILE) {
        0.2
    } else if flags.has(FileFlags::TEST) || is_mock_path(rel) {
        0.45
    } else {
        1.0
    }
}

/// File prior: location × near. (Recency from mtime is not used: every file
/// of a fresh clone is "today".)
pub(crate) fn file_prior(flags: FileFlags, rel: &[u8], o: &Options) -> f32 {
    loc_weight(flags, &greeg_index::rel::display(rel), o.all) * 0.8 * near_weight(rel, &o.near)
}

/// Last whitespace-delimited identifier at the end of `head`, if `head` ends with one.
fn last_word(head: &[u8]) -> &[u8] {
    let mut i = head.len();
    while i > 0 && is_word_byte(head[i - 1]) {
        i -= 1;
    }
    &head[i..]
}

fn trim_end_ws(s: &[u8]) -> &[u8] {
    let mut e = s.len();
    while e > 0 && (s[e - 1] == b' ' || s[e - 1] == b'\t') {
        e -= 1;
    }
    &s[..e]
}

/// `head` ends with the keyword `kw` as a whole word.
fn ends_kw(head: &[u8], kw: &[u8]) -> bool {
    head.ends_with(kw) && (head.len() == kw.len() || !is_word_byte(head[head.len() - kw.len() - 1]))
}

/// Innermost unclosed bracket in `head` (line-local), if any.
fn open_bracket(head: &[u8]) -> Option<u8> {
    let (mut paren, mut brace, mut sq) = (0i32, 0i32, 0i32);
    for &b in head.iter().rev() {
        match b {
            b')' => paren += 1,
            b'}' => brace += 1,
            b']' => sq += 1,
            b'(' if paren > 0 => paren -= 1,
            b'{' if brace > 0 => brace -= 1,
            b'[' if sq > 0 => sq -= 1,
            b'(' | b'{' | b'[' => return Some(b),
            _ => {}
        }
    }
    None
}

/// First keyword of a statement line, skipping closing braces and `else`.
fn stmt_keyword(line: &[u8]) -> &[u8] {
    let mut t = greeg_lang::trim_start(line);
    loop {
        t = greeg_lang::trim_start(t);
        if let Some(rest) = t.strip_prefix(b"}") {
            t = rest;
            continue;
        }
        if t.starts_with(b"else") && !t.get(4).map(|&b| is_word_byte(b)).unwrap_or(false) {
            t = &t[4..];
            continue;
        }
        break;
    }
    let mut i = 0;
    while i < t.len() && is_word_byte(t[i]) {
        i += 1;
    }
    &t[..i]
}

/// Position of the byte after the `>` closing a `<` at `open` (balanced, line-local).
fn close_angle(line: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, &b) in line.iter().enumerate().skip(open) {
        match b {
            b'<' => depth += 1,
            b'>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            b';' | b'{' | b'}' => return None,
            _ => {}
        }
    }
    None
}

/// Byte-context rule for kinds that are not stored as spans,
/// language-aware. `ms`/`me` are offsets into `_src`; `line` is the line
/// containing the match and starts at `line_start` in `_src`. Only the line is
/// consulted, so every rule is line-local.
pub(crate) fn kind_by_context(
    lang: Lang,
    _src: &[u8],
    ms: usize,
    me: usize,
    line_start: usize,
    line: &[u8],
) -> HitKind {
    if is_import_line(lang, line) {
        return HitKind::Import;
    }
    let lms = ms.saturating_sub(line_start).min(line.len());
    let lme = me.saturating_sub(line_start).clamp(lms, line.len());
    let (rust, kotlin, ts, js, py) = (
        lang == Lang::Rust,
        lang == Lang::Kotlin,
        lang == Lang::TypeScript,
        lang == Lang::JavaScript,
        lang == Lang::Python,
    );
    // context after the match
    let after_i = {
        let mut i = lme;
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        i
    };
    let after = line.get(after_i).copied().unwrap_or(0);
    let after_tight = line.get(lme).copied().unwrap_or(0); // no whitespace skipped
    let after2 = line.get(after_i + 1).copied().unwrap_or(0);
    // context before the match
    let head = trim_end_ws(&line[..lms]);
    let prev_tight = if lms > 0 { line[lms - 1] } else { 0 };
    let prev = head.last().copied().unwrap_or(0);
    let word = last_word(head);
    let kw = stmt_keyword(line);
    let kw_off = kw.as_ptr() as usize - line.as_ptr() as usize;
    let ends_sym = |s: &[u8]| head.ends_with(s);
    let double_colon = ends_sym(b"::");
    let member_or_ident = |prev_tight: u8| {
        if prev_tight == b'.' {
            HitKind::Member
        } else {
            HitKind::Ident
        }
    };
    // Rust forbids struct literals in `if`/`while`/`match`/`for` heads: `X {` there opens the block
    let rust_block_head =
        rust && matches!(kw, b"if" | b"while" | b"match" | b"for") && kw_off < lms;
    let decl_line = match lang {
        Lang::Kotlin => matches!(
            kw,
            b"class"
                | b"interface"
                | b"object"
                | b"enum"
                | b"data"
                | b"sealed"
                | b"abstract"
                | b"open"
                | b"private"
                | b"public"
                | b"internal"
                | b"inner"
                | b"annotation"
                | b"fun"
                | b"override"
                | b"protected"
                | b"companion"
                | b"value"
                | b"typealias"
        ),
        Lang::TypeScript | Lang::JavaScript => matches!(
            kw,
            b"class" | b"export" | b"interface" | b"abstract" | b"declare"
        ),
        Lang::Python => matches!(kw, b"class" | b"except"),
        _ => false,
    };
    let type_kw = match lang {
        Lang::Rust => {
            matches!(
                word,
                b"impl"
                    | b"dyn"
                    | b"as"
                    | b"struct"
                    | b"trait"
                    | b"enum"
                    | b"type"
                    | b"union"
                    | b"where"
            ) || (word == b"for" && kw == b"impl")
        }
        Lang::Kotlin => matches!(
            word,
            b"is" | b"as" | b"class" | b"interface" | b"object" | b"typealias"
        ),
        Lang::TypeScript => matches!(
            word,
            b"extends"
                | b"implements"
                | b"as"
                | b"is"
                | b"instanceof"
                | b"typeof"
                | b"keyof"
                | b"interface"
                | b"class"
                | b"satisfies"
        ),
        Lang::JavaScript => matches!(word, b"extends" | b"instanceof" | b"class"),
        Lang::Python => matches!(word, b"except" | b"class"),
        _ => matches!(
            word,
            b"extends" | b"implements" | b"instanceof" | b"struct" | b"class" | b"interface"
        ),
    };
    let value_kw = !word.is_empty()
        && match lang {
            Lang::Rust => {
                matches!(
                    word,
                    b"let"
                        | b"match"
                        | b"in"
                        | b"if"
                        | b"while"
                        | b"return"
                        | b"ref"
                        | b"move"
                        | b"break"
                        | b"continue"
                        | b"await"
                ) || (word == b"for" && kw != b"impl")
            }
            Lang::Kotlin => matches!(
                word,
                b"val"
                    | b"var"
                    | b"in"
                    | b"when"
                    | b"if"
                    | b"while"
                    | b"return"
                    | b"throw"
                    | b"by"
                    | b"do"
                    | b"else"
            ),
            Lang::TypeScript | Lang::JavaScript => {
                matches!(
                    word,
                    b"const"
                        | b"let"
                        | b"var"
                        | b"return"
                        | b"await"
                        | b"yield"
                        | b"in"
                        | b"of"
                        | b"case"
                        | b"throw"
                        | b"delete"
                        | b"void"
                        | b"if"
                        | b"while"
                        | b"else"
                        | b"do"
                ) || (js && word == b"typeof")
            }
            Lang::Python => matches!(
                word,
                b"in"
                    | b"not"
                    | b"and"
                    | b"or"
                    | b"if"
                    | b"while"
                    | b"return"
                    | b"yield"
                    | b"await"
                    | b"del"
                    | b"assert"
                    | b"elif"
                    | b"for"
                    | b"lambda"
                    | b"global"
                    | b"nonlocal"
                    | b"is"
                    | b"as"
                    | b"else"
                    | b"with"
                    | b"print"
            ),
            _ => false,
        };
    // 1. calls: `foo(`, `new Foo`, `foo<T>(`, trailing lambda / struct literal in expression position
    if after == b'(' || (lme > lms && line[lme - 1] == b'(') {
        // `foo(`; or the match itself ends with the paren (`foo\(` patterns)
        return HitKind::Call;
    }
    if !rust && !py && !kotlin && (ends_kw(head, b"new") || ends_kw(head, b"await new")) {
        return HitKind::Call;
    }
    let generic_lang = rust || ts || kotlin;
    if generic_lang && after_tight == b'<' && !matches!(after2, b' ' | b'\t' | b'0'..=b'9' | b'=') {
        // `foo<T>(x)` is a call with type arguments; `Foo<T>` alone is a type
        let is_call = close_angle(line, lme)
            .map(|c| greeg_lang::trim_start(&line[c..]).first() == Some(&b'('))
            .unwrap_or(false);
        return if is_call {
            HitKind::Call
        } else {
            HitKind::Type
        };
    }
    let value_pos = value_kw && !ends_kw(head, b"return");
    let literal_lang = (rust && !rust_block_head) || (kotlin && !decl_line);
    if after == b'{' && literal_lang && !type_kw && !value_pos {
        let expr_pos = head.is_empty()
            || double_colon
            || (prev == b'='
                && !(ends_sym(b"==")
                    || ends_sym(b"!=")
                    || ends_sym(b"<=")
                    || ends_sym(b">=")
                    || ends_sym(b"=>")))
            || matches!(prev, b'(' | b',' | b'.' | b'[' | b'!' | b'|')
            || ends_kw(head, b"return");
        if expr_pos && !(head.is_empty() && block_keyword_line(line)) {
            return HitKind::Call;
        }
    }
    // 2. value-position keywords: `let mut X`, `for x in X`, `match X`, `return X`
    if value_kw {
        return member_or_ident(prev_tight);
    }
    // 3. type contexts
    if type_kw {
        return HitKind::Type;
    }
    // supertype lists: Kotlin `class A : B, C {`, TS `implements B, C {`, Python `class A(B, C):`
    if prev == b',' && decl_line {
        let in_list = if py {
            open_bracket(head) == Some(b'(')
        } else {
            memchr::memmem::find(head, b" : ").is_some()
                || memchr::memmem::find(head, b" implements ").is_some()
                || memchr::memmem::find(head, b" extends ").is_some()
        };
        if in_list {
            return HitKind::Type;
        }
    }
    if py && prev == b'(' && decl_line {
        return HitKind::Type;
    }
    // Rust reference / pointer / lifetime prefixes: strip them and look further back
    if rust {
        let mut h = head;
        let mut stripped = false;
        loop {
            let t = trim_end_ws(h);
            if ends_kw(t, b"mut") || ends_kw(t, b"dyn") {
                h = &t[..t.len() - 3];
                stripped = true;
                continue;
            }
            if ends_kw(t, b"const") {
                h = &t[..t.len() - 5];
                stripped = true;
                continue;
            }
            let w = last_word(t);
            if !w.is_empty() && t.len() > w.len() && t[t.len() - w.len() - 1] == b'\'' {
                h = &t[..t.len() - w.len() - 1];
                stripped = true;
                continue;
            }
            if t.ends_with(b"&") || t.ends_with(b"*") {
                // `a & b` / `a * b` (spaced on both sides) is a binary operator, not a prefix
                let spaced = t.len() >= 2
                    && matches!(t[t.len() - 2], b' ' | b'\t')
                    && lms > 0
                    && matches!(line[lms - 1], b' ' | b'\t');
                if spaced && !stripped {
                    return member_or_ident(prev_tight);
                }
                h = &t[..t.len() - 1];
                stripped = true;
                continue;
            }
            break;
        }
        if stripped {
            let t = trim_end_ws(h);
            let w = last_word(t);
            let generic = t.ends_with(b"<")
                || (t.ends_with(b",")
                    && open_bracket(t).is_none()
                    && memchr::memchr(b'<', t).is_some());
            let type_ctx = (t.ends_with(b":") && !t.ends_with(b"::"))
                || t.ends_with(b"->")
                || generic
                || (kw == b"fn" && (t.ends_with(b"(") || t.ends_with(b",")))
                || matches!(w, b"impl" | b"dyn" | b"as" | b"for" | b"where");
            return if type_ctx {
                HitKind::Type
            } else {
                HitKind::Ident
            };
        }
        // `Semaphore::new`: an uppercase path qualifier is a type
        if after_tight == b':' && after2 == b':' && line[lms].is_ascii_uppercase() {
            return HitKind::Type;
        }
    }
    // `a: T` — annotation, or the value of a `key: value` pair in object/dict literals
    if prev == b':' && !double_colon && !ends_sym(b":=") {
        let is_type = if rust || kotlin {
            true
        } else {
            let key_head = trim_end_ws(&head[..head.len() - 1]);
            let key_is_string = key_head.ends_with(b"\"") || key_head.ends_with(b"'");
            match open_bracket(key_head) {
                Some(b'(') => !(js || key_is_string || (py && kw == b"lambda")),
                Some(_) => false,
                None => {
                    if js || key_is_string {
                        false
                    } else if py {
                        !matches!(
                            kw,
                            b"if"
                                | b"elif"
                                | b"else"
                                | b"for"
                                | b"while"
                                | b"try"
                                | b"except"
                                | b"finally"
                                | b"with"
                                | b"lambda"
                                | b"case"
                                | b"match"
                                | b"def"
                                | b"class"
                        )
                    } else {
                        // TS: `x: Foo;` (member/parameter annotation) vs `x: foo,` (object literal row)
                        let literal_row =
                            after == b',' && !line.contains(&b';') && !line.contains(&b'=');
                        !(matches!(kw, b"case" | b"default") || literal_row)
                    }
                }
            }
        };
        return if is_type {
            HitKind::Type
        } else {
            member_or_ident(prev_tight)
        };
    }
    if ends_sym(b"->") {
        return HitKind::Type;
    }
    // generics: `Foo<Bar>`, `Map<K, Bar>`, `Vec<Foo`; not `a<b` / `i < n`
    if generic_lang
        && prev_tight == b'<'
        && !matches!(after_tight, b' ' | b'\t' | b'0'..=b'9')
        && matches!(
            after,
            b'>' | b',' | b'<' | b'(' | b'[' | b'&' | b'\'' | 0 | b';'
        )
    {
        // `<` must hang off an identifier or `::`: `Vec<`, `::<`
        if head[..head.len() - 1]
            .last()
            .map(|&b| is_word_byte(b) || b == b':' || b == b'>')
            .unwrap_or(false)
        {
            return HitKind::Type;
        }
    }
    if generic_lang
        && (after == b'>' || after == b',')
        && let Some(lt) = memchr::memrchr(b'<', head)
        && lt > 0
        && (is_word_byte(head[lt - 1]) || head[lt - 1] == b':')
        && memchr::memrchr(b'(', head)
            .map(|lp| lt > lp)
            .unwrap_or(true)
        && !head[lt + 1..].contains(&b'>')
    {
        return HitKind::Type;
    }
    // Python subscripted generics: `List[Foo]`, `dict[str, Foo]`
    if py && (prev_tight == b'[' || (prev == b',' && open_bracket(head) == Some(b'['))) {
        let h = if prev_tight == b'[' {
            &head[..head.len() - 1]
        } else {
            &head[..memchr::memrchr(b'[', head).unwrap_or(0)]
        };
        let owner = last_word(trim_end_ws(h));
        if !owner.is_empty()
            && (owner[0].is_ascii_uppercase()
                || matches!(
                    owner,
                    b"list" | b"dict" | b"set" | b"tuple" | b"type" | b"frozenset"
                ))
        {
            return HitKind::Type;
        }
    }
    // property key: `{ Foo: 1 }`, `Foo: string;`, `readonly Foo: T`
    if !py && after == b':' && after2 != b':' && after2 != b'=' {
        let modifier = matches!(
            word,
            b"readonly"
                | b"private"
                | b"public"
                | b"protected"
                | b"static"
                | b"declare"
                | b"abstract"
                | b"override"
                | b"pub"
        );
        if matches!(prev, b'{' | b',')
            || modifier
            || (head.is_empty() && !matches!(kw, b"case" | b"default"))
        {
            return HitKind::Member;
        }
    }
    if prev_tight == b'.' || double_colon || (ts && ends_sym(b"?.")) {
        return HitKind::Member;
    }
    if generic_lang && prev_tight == b'<' && after_tight == b'>' {
        return HitKind::Type;
    }
    HitKind::Ident
}

/// A line whose first token is a block keyword with a trailing `{` (`else {`,
/// `unsafe {`): never a call.
fn block_keyword_line(line: &[u8]) -> bool {
    let t = greeg_lang::trim_start(line);
    let mut i = 0;
    while i < t.len() && is_word_byte(t[i]) {
        i += 1;
    }
    matches!(
        &t[..i],
        b"else" | b"try" | b"finally" | b"do" | b"loop" | b"unsafe" | b"async" | b"move" | b"init"
    )
}

fn noncode_kind(k: SpanKind) -> HitKind {
    match k {
        SpanKind::Comment => HitKind::Comment,
        SpanKind::Docstring => HitKind::Docstring,
        SpanKind::String => HitKind::Str,
    }
}

/// Kind of an occurrence outside comments and strings, from its line;
/// `in_code` tells which of its offsets are code.
fn classify_code(
    lang: Lang,
    line: &[u8],
    ms: usize,
    me: usize,
    in_code: impl Fn(usize) -> bool,
) -> HitKind {
    if greeg_lang::defs::is_def_name_on_line(lang, line, ms, me, in_code) {
        return HitKind::Def;
    }
    kind_by_context(lang, line, ms, me, 0, line)
}

/// Scan-mode classification of the occurrences in one file. Comment and
/// string spans come from lexing the file from its start up to `end`
/// (once, on first use), the same source the index's span tables are built
/// from, so a line inside a block comment or a multiline string is
/// classified by what encloses it. The rest of the rules read the line.
pub(crate) struct ScanKinds<'s> {
    lang: Lang,
    src: &'s [u8],
    end: usize,
    lexed: std::cell::OnceCell<Lexed>,
}

impl<'s> ScanKinds<'s> {
    pub(crate) fn new(lang: Lang, src: &'s [u8], end: usize) -> Self {
        ScanKinds {
            lang,
            src,
            end: end.min(src.len()),
            lexed: std::cell::OnceCell::new(),
        }
    }

    pub(crate) fn kind(&self, ms: u32, me: u32, ls: u32) -> HitKind {
        if !self.lang.has_grammar() {
            return HitKind::Ident;
        }
        let src = self.src;
        let ls = ls as usize;
        let le = memchr::memchr(b'\n', &src[ls..])
            .map(|k| ls + k)
            .unwrap_or(src.len());
        let window = self.end.max(le);
        let lexed = self.lexed.get_or_init(|| lex(self.lang, &src[..window]));
        if let Some(sp) = lexed.span_at(ms) {
            return noncode_kind(sp.kind);
        }
        let me = (me as usize).min(le);
        let in_code = |i: usize| lexed.span_at((ls + i) as u32).is_none();
        classify_code(self.lang, &src[ls..le], ms as usize - ls, me - ls, in_code)
    }
}

/// Precise classification with a file outline (used for shown files).
#[allow(clippy::too_many_arguments)]
fn classify_full(
    lang: Lang,
    src: &[u8],
    lexed: &Lexed,
    ol: &Outline,
    ms: u32,
    me: u32,
    line_start: u32,
    line: &[u8],
) -> (HitKind, Option<u32>) {
    if let Some(sp) = lexed.span_at(ms) {
        return (
            match sp.kind {
                SpanKind::Comment => HitKind::Comment,
                SpanKind::Docstring => HitKind::Docstring,
                SpanKind::String => HitKind::Str,
            },
            ol.enclosing(ms),
        );
    }
    if let Some(d) = ol.def_named_in(ms, me) {
        return (HitKind::Def, Some(d));
    }
    (
        kind_by_context(
            lang,
            src,
            ms as usize,
            me as usize,
            line_start as usize,
            line,
        ),
        ol.enclosing(ms),
    )
}

pub(crate) fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Score multiplier for a match equal to the query as a whole word: exact
/// definitions (the defined name *is* the query) rank above near-misses like
/// `spawn_blocking_on` (1.3), other exact matches 1.15.
pub fn exact_boost(kind: HitKind, exact: bool) -> f32 {
    if !exact {
        1.0
    } else if kind == HitKind::Def {
        1.3
    } else {
        1.15
    }
}

/// The match equals the pattern as a whole word, exact case.
pub(crate) fn is_exact(o: &Options, src: &[u8], ms: u32, me: u32) -> bool {
    !o.fixed_strings
        && !o.case_insensitive
        && src.get(ms as usize..me as usize) == Some(o.pattern.as_bytes())
        && (ms == 0 || !is_word_byte(src[ms as usize - 1]))
        && (me as usize >= src.len() || !is_word_byte(src[me as usize]))
}

pub(crate) struct Ctx<'a> {
    pub(crate) o: &'a Options,
    pub(crate) matcher: &'a RegexMatcher,
    pub(crate) stats: &'a StatsAcc,
    pub(crate) classify: bool,
    /// Apply `--kind` inside `process_file` (false when the index classifies afterwards).
    pub(crate) filter_kinds: bool,
    /// A ranked search read again: keep the first lines too, as a few-file
    /// answer shows every line its budget allows.
    pub(crate) refill: bool,
}

/// `--no-tests`, `--no-vendored` and `--no-generated`, on one file's flags.
pub(crate) fn excluded_by_flags(o: &Options, flags: FileFlags) -> bool {
    !o.all
        && (o.no_tests && flags.has(FileFlags::TEST)
            || o.no_vendored && flags.has(FileFlags::VENDORED)
            || o.no_generated
                && flags.has(FileFlags::GENERATED | FileFlags::MINIFIED | FileFlags::LOCKFILE))
}

/// Search one file, read from `below` (a tree and the path under it) or
/// else from `path` as named. `kind_of` classifies an occurrence from the
/// index's span tables; without it the scan rules do (`ScanKinds`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_file(
    cx: &Ctx,
    path: &Path,
    rel: Vec<u8>,
    below: Option<(&Arc<Tree>, &[u8])>,
    searcher: &mut Searcher,
    buf: &mut Vec<u8>,
    kind_of: Option<SpanKindOf>,
) -> Option<FileResult> {
    process_file_parts(cx, path, rel, below, searcher, buf, kind_of, None).map(|(f, _)| f)
}

/// Takes a part of a file's matches and the file's text.
pub(crate) type PartPut<'a> = dyn FnMut(FileResult, Part, &[u8]) + 'a;

/// [`process_file`], handing an unbudgeted file's matches to `put` in parts
/// of at most [`PART_LINES`] while it is searched; the last part is returned.
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_file_parts(
    cx: &Ctx,
    path: &Path,
    rel: Vec<u8>,
    below: Option<(&Arc<Tree>, &[u8])>,
    searcher: &mut Searcher,
    buf: &mut Vec<u8>,
    kind_of: Option<SpanKindOf>,
    put: Option<&mut PartPut>,
) -> Option<(FileResult, Part)> {
    let o = cx.o;
    cx.stats.searched.fetch_add(1, Relaxed);
    // Path-derived exclusions are cheap enough to apply before reading.
    let mut path_flags = FileFlags::default();
    let need_path_flags = !o.all && (o.no_tests || o.no_vendored || o.no_generated);
    if need_path_flags {
        path_flags = path_flags_of(&rel);
        if excluded_by_flags(o, path_flags) {
            return None;
        }
    }
    buf.clear();
    let t_read = Instant::now();
    let opened = open_retrying(&rel, || match below {
        Some((tree, sub)) => tree.open_file(sub),
        None => fs::File::open(path),
    });
    let f = match opened {
        Ok(f) => f,
        Err(e) => {
            cx.stats.fail(&rel, &e);
            return None;
        }
    };
    let read = (|| -> io::Result<bool> {
        use std::io::Read;
        // read at most max_filesize + 1 so oversized files are detected without a stat
        let limit = o.max_filesize.saturating_add(1);
        // the first block, plus a UTF-8 BOM, decides whether the file is binary
        let probe = limit.min(BINARY_PROBE as u64 + 3);
        (&f).take(probe).read_to_end(buf)?;
        let utf16 = matches!(Encoding::sniff(buf), Encoding::Utf16Le | Encoding::Utf16Be);
        let bom = if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        let binary = !utf16 && text_extent(&buf[bom..]).is_none();
        if !binary && buf.len() as u64 == probe {
            (&f).take(limit - probe).read_to_end(buf)?;
        }
        Ok(binary)
    })();
    let first_block_binary = match read {
        Ok(binary) => binary,
        Err(e) => {
            cx.stats.fail(&rel, &e);
            return None;
        }
    };
    cx.stats
        .read_ns
        .fetch_add(t_read.elapsed().as_nanos() as u64, Relaxed);
    if first_block_binary {
        let huge = buf.len() as u64 > o.max_filesize
            || f.metadata().is_ok_and(|m| m.len() > o.max_filesize);
        let counter = if huge {
            &cx.stats.huge
        } else {
            &cx.stats.binary
        };
        counter.fetch_add(1, Relaxed);
        return None;
    }
    if buf.len() as u64 > o.max_filesize {
        cx.stats.huge.fetch_add(1, Relaxed);
        return None;
    }
    let encoding = Encoding::sniff(buf);
    greeg_lang::transcode_utf16(buf);
    let src: &[u8] = buf;
    // A UTF-8 BOM is not part of the first line: search past it (offsets keep
    // indexing the whole buffer, which is what the index's span tables use).
    let bom = if src.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let Some((end, nul)) = text_extent(&src[bom..]) else {
        cx.stats.binary.fetch_add(1, Relaxed);
        return None;
    };
    if nul.is_some() {
        cx.stats.binary_tails.fetch_add(1, Relaxed);
    }
    let body = &src[bom..bom + end];
    let lang = Lang::from_path(path);
    // `-c` shows each file's count: one kept line marks the file as matched
    let count_only = o.mode == Mode::Count;
    // a ranked search sees every line, counts it and keeps the best
    let ranked = counts_every_line(o);
    let cap = if count_only {
        1
    } else if o.budget == 0 || ranked {
        usize::MAX
    } else {
        MAX_HITS_PER_FILE
    };
    // a matched file's flags, from its path and its content, and its prior
    let matched_file = std::cell::OnceCell::new();
    let file_of = || {
        *matched_file.get_or_init(|| {
            let mut flags = if need_path_flags {
                path_flags
            } else {
                path_flags_of(&rel)
            };
            flags.0 |= content_flags(&body[..body.len().min(65536)], src.len() as u64).0;
            (flags, file_prior(flags, &rel, o))
        })
    };
    let shown_kinds = std::cell::OnceCell::new();
    // a matched line, classified for display by lexing up to `lex_end`
    let score_line = |lh: LineHit, lex_end: usize| -> Option<Scored> {
        let ls = lh.line_start;
        let (ms, me) = lh.subs[lh.primary];
        let le = memchr::memchr(b'\n', &src[ls as usize..])
            .map(|k| ls as usize + k)
            .unwrap_or(src.len());
        if ms < ls || (ms as usize) > le {
            if std::env::var_os("GREEG_DEBUG").is_some() {
                eprintln!(
                    "greeg: offset mismatch in {} line {} ls={} le={} ms={} me={}",
                    greeg_index::rel::display(&rel),
                    lh.line,
                    ls,
                    le,
                    ms,
                    me
                );
            }
            return None;
        }
        let (flags, prior) = file_of();
        // a multi-line match (-U) is classified and displayed by its first line
        let me_line = (me as usize).min(le) as u32;
        let kind = match (lh.kind, kind_of) {
            (Some(k), _) => k,
            // the index classifies kept lines again, by the same tables
            (None, Some(k)) if ranked => k(src, ms, me, ls),
            _ if cx.classify && !flags.has(FileFlags::MINIFIED) => shown_kinds
                .get_or_init(|| ScanKinds::new(lang, src, lex_end))
                .kind(ms, me_line, ls),
            _ => HitKind::Ident,
        };
        let exact = is_exact(o, src, ms, me);
        let score = kind.weight() * prior * exact_boost(kind, exact);
        Some((lh, le, kind, exact, score))
    };
    let to_hit = |(lh, le, kind, exact, score): Scored| -> Hit {
        let ls = lh.line_start;
        let (ms, me) = lh.subs[lh.primary];
        let line_bytes = &src[ls as usize..le];
        let raw = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes).into();
        Hit {
            line: lh.line,
            line_start: ls,
            match_start: ms,
            match_end: me,
            submatches: several(lh.subs),
            kind,
            chain: Box::default(),
            def_idx: None,
            score,
            exact,
            raw,
        }
    };
    // a kind filter classifies every occurrence before the cap and the counts;
    // a minified file is never classified, so its lines are all identifiers
    let filtering = !o.kinds.is_empty() && (cx.filter_kinds || kind_of.is_some());
    let minified = filtering
        && content_flags(&body[..body.len().min(65536)], src.len() as u64).has(FileFlags::MINIFIED);
    let file_kinds = ScanKinds::new(lang, src, src.len());
    let filter_kind = |ms: u32, me: u32, ls: u32| match kind_of {
        _ if minified => HitKind::Ident,
        Some(k) => k(src, ms, me, ls),
        None => file_kinds.kind(ms, me, ls),
    };
    let meta_cell = std::cell::OnceCell::new();
    let meta = || {
        *meta_cell.get_or_init(|| {
            let md = f.metadata().ok();
            let size = md.as_ref().map(|m| m.len()).unwrap_or(src.len() as u64);
            let modified = md.and_then(|m| m.modified().ok());
            let mtime = modified
                .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let age_days = modified
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .map(|d| d.as_secs_f32() / 86400.0)
                .unwrap_or(365.0);
            (size, age_days, mtime)
        })
    };
    // an unbudgeted file hands its lines over in parts while it is searched
    let splitting = put.is_some() && !ranked && !count_only && o.budget == 0;
    let put = std::cell::RefCell::new(put);
    // lines kept back from a part: the next matches its after-context can reach
    let held_back = o.context.unwrap_or(o.after).clamp(1, PART_LINES / 2);
    let (started, excluded) = (std::cell::Cell::new(false), std::cell::Cell::new(false));
    let (sent, sent_lines) = (std::cell::Cell::new(0usize), std::cell::Cell::new(0usize));
    let file_total = std::cell::Cell::new(0usize);
    let shell = |hits: Vec<Hit>,
                 kinds: [u32; 9],
                 total_unfiltered: usize,
                 last: bool,
                 next_matches: Vec<u32>|
     -> (FileResult, Part) {
        let (flags, prior) = file_of();
        let (size, age_days, mtime) = meta();
        let first = sent.get() == 0;
        let part = Part {
            first,
            last,
            file_total: file_total.get(),
            next_matches,
        };
        let file = FileResult {
            rel: rel.clone(),
            path: path.to_path_buf(),
            lang,
            flags,
            size,
            age_days,
            mtime,
            prior,
            total: hits.len(),
            hits,
            total_unfiltered,
            kinds,
            dropped: None,
            defs: Vec::new(),
            refined: false,
            file_id: None,
            src: None,
            bom: bom as u32,
            searched: if first { body.len() as u64 } else { 0 },
            binary_offset: nul.map(|p| (bom + p) as u64),
            encoding,
            below: below.map(|(tree, sub)| (tree.clone(), sub.to_vec())),
        };
        (file, part)
    };
    // the file's matched lines, counted alone: a native `begin` shows them first
    let count_pass = || -> usize {
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .multi_line(o.multiline)
            .bom_sniffing(false);
        let mut counter = CollectSink::new(cx.matcher, lang, 1, false, o.multiline);
        counter.base = bom as u32;
        if filtering {
            counter.filter = Some((&filter_kind, &o.kinds));
        }
        let _ = sb.build().search_slice(cx.matcher, body, &mut counter);
        counter.total
    };
    let mut part_spill = |held: &mut Vec<LineHit>| {
        #[cfg(test)]
        cx.stats.max_held.fetch_max(held.len(), Relaxed);
        if !started.replace(true) {
            let (flags, _) = file_of();
            if flags.has(FileFlags::BINARY) {
                cx.stats.binary.fetch_add(1, Relaxed);
            }
            excluded.set(
                flags.has(FileFlags::BINARY) || need_path_flags && excluded_by_flags(o, flags),
            );
            if o.count_parts {
                file_total.set(count_pass());
            }
        }
        let take = held.len().saturating_sub(held_back);
        let next: Vec<u32> = held[take..].iter().map(|l| l.line).collect();
        let mut hits = Vec::with_capacity(take);
        let mut kinds = [0u32; 9];
        for lh in held.drain(..take) {
            if let Some(l) = score_line(lh, src.len()) {
                kinds[l.2.idx()] += 1;
                hits.push(to_hit(l));
            }
        }
        if excluded.get() || hits.is_empty() {
            return;
        }
        let n = hits.len();
        let (file, part) = shell(hits, kinds, n, false, next);
        sent.set(sent.get() + 1);
        sent_lines.set(sent_lines.get() + n);
        if let Some(put) = put.borrow_mut().as_mut() {
            put(file, part, src);
        }
    };
    let lead = if cx.refill { MAX_HITS_PER_FILE } else { 0 };
    let mut lines = Lines {
        held: Vec::new(),
        kinds: [0; 9],
        rank: ranked.then_some((lead, o.keep_lines)),
        dropped: Dropped::default(),
        near: Default::default(),
    };
    // a ranked search holds a bounded number of lines however many match
    let spilled = std::cell::Cell::new(Duration::ZERO);
    let mut spill = |hits: &mut Vec<LineHit>| {
        let t = Instant::now();
        // the last matched line is not known yet: lex the whole file
        for lh in hits.drain(..) {
            if let Some(l) = score_line(lh, src.len()) {
                lines.push(l);
            }
        }
        lines.prune(src);
        spilled.set(spilled.get() + t.elapsed());
    };
    // definition lines past the cap are kept in both backends (C10)
    let mut sink = CollectSink::new(
        cx.matcher,
        lang,
        cap,
        !count_only && !ranked && (cx.classify || kind_of.is_some()) && lang.has_grammar(),
        o.multiline,
    );
    if ranked {
        sink.max_per_line = 8;
        sink.spill_at = SPILL_LINES.max(lead + MAX_DEFS_PER_FILE + 2 * o.keep_lines);
        sink.spill = Some(&mut spill);
    }
    if splitting {
        sink.spill_at = PART_LINES;
        sink.spill = Some(&mut part_spill);
    }
    sink.base = bom as u32;
    sink.first_only = o.mode == Mode::Files;
    if filtering {
        sink.filter = Some((&filter_kind, &o.kinds));
    }
    let t_search = Instant::now();
    let r = searcher.search_slice(cx.matcher, body, &mut sink);
    let t_spilled = spilled.get();
    cx.stats.search_ns.fetch_add(
        t_search.elapsed().saturating_sub(t_spilled).as_nanos() as u64,
        Relaxed,
    );
    cx.stats
        .classify_ns
        .fetch_add(t_spilled.as_nanos() as u64, Relaxed);
    let searched = body.len() as u64;
    cx.stats.bytes.fetch_add(searched, Relaxed);
    if r.is_err() || sink.total == 0 {
        cx.stats.unqualified.fetch_add(sink.total_all, Relaxed);
        return None;
    }
    let CollectSink {
        hits: rest,
        total,
        total_all,
        ..
    } = sink;
    #[cfg(test)]
    cx.stats.max_held.fetch_max(rest.len(), Relaxed);
    if started.get() {
        if excluded.get() {
            return None;
        }
        let mut hits = Vec::with_capacity(rest.len());
        let mut kinds = [0u32; 9];
        for lh in rest {
            if let Some(l) = score_line(lh, src.len()) {
                kinds[l.2.idx()] += 1;
                hits.push(to_hit(l));
            }
        }
        let unfiltered = total_all.saturating_sub(sent_lines.get());
        return Some(shell(hits, kinds, unfiltered, true, Vec::new()));
    }
    let t_cls = Instant::now();
    // Only matched files pay for flags, metadata and classification.
    let (flags, prior) = file_of();
    if flags.has(FileFlags::BINARY) {
        cx.stats.binary.fetch_add(1, Relaxed);
        return None;
    }
    // the index excludes on the same content-derived flags
    if need_path_flags && excluded_by_flags(o, flags) {
        return None;
    }
    let (size, age_days, mtime) = meta();
    // classification for display: lexed up to the last matched line
    let shown_end = rest
        .last()
        .map(|h| h.subs[h.primary].1 as usize)
        .unwrap_or(0);
    for lh in rest {
        if let Some(l) = score_line(lh, shown_end) {
            lines.push(l);
        }
    }
    lines.prune(src);
    let Lines {
        held,
        kinds,
        mut dropped,
        near,
        ..
    } = lines;
    let hits: Vec<Hit> = held.into_iter().map(to_hit).collect();
    if crate::shape::identifier_query(o) {
        dropped.near_names = near
            .into_iter()
            .filter_map(|w| std::str::from_utf8(w).ok())
            .filter(|w| *w != o.pattern)
            .map(Box::from)
            .collect();
    }
    cx.stats
        .classify_ns
        .fetch_add(t_cls.elapsed().as_nanos() as u64, Relaxed);
    if hits.is_empty() {
        return None;
    }
    let file = FileResult {
        rel,
        path: path.to_path_buf(),
        lang,
        flags,
        size,
        age_days,
        mtime,
        prior,
        hits,
        total,
        total_unfiltered: total_all,
        kinds,
        dropped: (dropped.lines > 0).then(|| Box::new(dropped)),
        defs: Vec::new(),
        refined: false,
        file_id: None,
        src: None,
        bom: bom as u32,
        searched,
        binary_offset: nul.map(|p| (bom + p) as u64),
        encoding,
        below: below.map(|(tree, sub)| (tree.clone(), sub.to_vec())),
    };
    let part = Part {
        file_total: total,
        ..Part::default()
    };
    Some((file, part))
}

/// A ranked answer of at most three files shows every line its budget
/// allows: those files are read again, keeping their first lines as well.
pub(crate) fn refills<'a>(files: impl IntoIterator<Item = &'a FileResult>) -> bool {
    let mut n = 0;
    let mut dropped = false;
    for f in files {
        n += 1;
        dropped |= f.dropped.is_some();
    }
    dropped && n <= 3
}

/// A ranked search counts every matched line and keeps the best of them.
pub(crate) fn counts_every_line(o: &Options) -> bool {
    o.keep_lines > 0 && o.budget != 0 && !matches!(o.mode, Mode::Count | Mode::Files)
}

/// Matched lines a ranked search takes before it drops those it cannot keep.
const SPILL_LINES: usize = 4096;

/// A matched line, classified and scored: (line, its end, kind, whole word,
/// score).
type Scored = (LineHit, usize, HitKind, bool, f32);

/// One file's matched lines in line order, each counted by kind as it comes.
/// A ranked search holds only those it can still keep.
struct Lines<'s> {
    held: Vec<Scored>,
    kinds: [u32; 9],
    /// The lead and the lines per pool of a ranked search ([`kept_lines`]).
    rank: Option<(usize, usize)>,
    dropped: Dropped,
    /// The identifiers the dropped lines' matches lie in.
    near: std::collections::BTreeSet<&'s [u8]>,
}

impl<'s> Lines<'s> {
    fn push(&mut self, l: Scored) {
        self.kinds[l.2.idx()] += 1;
        self.held.push(l);
    }

    /// Drop the held lines a ranked search will not keep. A later line can
    /// only push a line out, so this keeps what one choice at the end would.
    fn prune(&mut self, src: &'s [u8]) {
        let Some((lead, per_pool)) = self.rank else {
            return;
        };
        let mut keep = kept_lines(&self.held, lead, per_pool).into_iter();
        let (d, near) = (&mut self.dropped, &mut self.near);
        self.held.retain(|(lh, le, _, exact, _)| {
            let kept = keep.next().unwrap_or(true);
            if !kept {
                d.lines += 1;
                d.exact += u32::from(*exact);
                let (ms, me) = lh.subs[lh.primary];
                let ls = lh.line_start as usize;
                if !*exact && let Some(w) = word_around(src, ls, *le, ms as usize, me as usize) {
                    near.insert(w);
                }
            }
            kept
        });
    }
}

/// Which matched lines a ranked search keeps: the first `lead`, the
/// definitions after them (up to [`MAX_DEFS_PER_FILE`]), and the best
/// `per_pool` of the whole-word matches and of the rest. Lines are
/// `(_, _, kind, whole word, score)` in line order.
fn kept_lines<T, U>(
    lines: &[(T, U, HitKind, bool, f32)],
    lead: usize,
    per_pool: usize,
) -> Vec<bool> {
    let mut keep: Vec<bool> = (0..lines.len()).map(|i| i < lead).collect();
    let mut defs = 0;
    for (i, l) in lines.iter().enumerate().skip(lead) {
        if l.2 == HitKind::Def && defs < MAX_DEFS_PER_FILE {
            keep[i] = true;
            defs += 1;
        }
    }
    for exact in [true, false] {
        let mut pool: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].3 == exact).collect();
        let better = |a: &usize, b: &usize| {
            lines[*b]
                .4
                .partial_cmp(&lines[*a].4)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cmp(b))
        };
        if per_pool < pool.len() {
            pool.select_nth_unstable_by(per_pool, better);
            pool.truncate(per_pool);
        }
        for i in pool {
            keep[i] = true;
        }
    }
    keep
}

/// The identifier around a match on the line `ls..le`; none for a match
/// that starts a line later (-U).
fn word_around(src: &[u8], ls: usize, le: usize, ms: usize, me: usize) -> Option<&[u8]> {
    let (mut s, mut e) = (ms, me.min(le));
    if s >= e {
        return None;
    }
    while s > ls && is_word_byte(src[s - 1]) {
        s -= 1;
    }
    while e < le && is_word_byte(src[e]) {
        e += 1;
    }
    Some(&src[s..e])
}

/// Clip a line around the match. Returns the text, whether it was clipped,
/// and the match range within the returned text.
pub fn clip_line(
    line: &[u8],
    ms: usize,
    me: usize,
    max_cols: usize,
) -> (Vec<u8>, bool, (usize, usize)) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let ms = ms.min(line.len());
    let me = me.clamp(ms, line.len());
    if max_cols == 0 || line.len() <= max_cols {
        return (line.to_vec(), false, (ms, me));
    }
    let window = max_cols.saturating_sub(4);
    let mlen = (me - ms).min(window);
    let lead = (window - mlen) / 2;
    let start = ms.saturating_sub(lead);
    let end = (start + window).min(line.len());
    let mut start = end.saturating_sub(window);
    let mut end = end;
    // whole UTF-8 characters at both edges, also where a long match is cut
    // (at most three continuation bytes, so other encodings lose no more)
    let continues = |i: usize| line.get(i).is_some_and(|b| b & 0xC0 == 0x80);
    for _ in 0..3 {
        if start < ms && continues(start) {
            start += 1;
        }
        if end > ms && continues(end) {
            end -= 1;
        }
    }
    let mut v = Vec::with_capacity(max_cols + 4);
    let mut shift = 0usize;
    if start > 0 {
        v.extend_from_slice("…".as_bytes());
        shift = "…".len();
    }
    v.extend_from_slice(&line[start..end]);
    if end < line.len() {
        v.extend_from_slice("…".as_bytes());
    }
    let tms = ms.saturating_sub(start) + shift;
    let tme = (me.min(end)).saturating_sub(start) + shift;
    (v, true, (tms, tme.max(tms)))
}

/// Full outline for one file: refine hit kinds, attach enclosing chains, fill
/// `defs` with the definitions the hits point at. Reads the file once and
/// keeps it in `f.src` for context extraction.
pub fn refine_file(f: &mut FileResult) {
    if f.refined || !f.lang.has_grammar() || f.flags.has(FileFlags::MINIFIED) {
        return;
    }
    let t_read = Instant::now();
    if f.source().is_none() {
        return;
    }
    let read_us = t_read.elapsed().as_micros();
    let Some(source) = f.src.as_ref() else { return };
    let full: &[u8] = &source.bytes;
    // Lex and outline a window around the hits, not the whole file: a hit
    // deep inside a 2.5 MB file must not cost 10 ms of parsing. The window
    // starts at a line boundary up to 512 KiB before the first hit (lexer
    // state is assumed "code" there; a block comment spanning that point is
    // the accepted inaccuracy) and ends 64 KiB after the last hit.
    const BEFORE: usize = 512 * 1024;
    const AFTER: usize = 64 * 1024;
    let first = f
        .hits
        .iter()
        .map(|h| h.line_start as usize)
        .min()
        .unwrap_or(0);
    let last = f
        .hits
        .iter()
        .map(|h| h.match_end as usize)
        .max()
        .unwrap_or(0)
        .min(full.len());
    let start = if first > BEFORE {
        let s = first - BEFORE;
        memchr::memchr(b'\n', &full[s..])
            .map(|k| s + k + 1)
            .unwrap_or(s)
    } else {
        0
    };
    let cut = (last + AFTER).min(full.len());
    let cut = if cut < full.len() {
        memchr::memchr(b'\n', &full[cut..])
            .map(|k| cut + k + 1)
            .unwrap_or(full.len())
    } else {
        full.len()
    };
    let window = &full[start..cut];
    let t_lex = Instant::now();
    let lexed = lex(f.lang, window);
    let lex_us = t_lex.elapsed().as_micros();
    let t_ol = Instant::now();
    let mut ol = outline(f.lang, window, &lexed);
    if std::env::var_os("GREEG_DEBUG").is_some() {
        eprintln!(
            "refine {} full={} window={} read={}us lex={}us outline={}us defs={}",
            f.rel_text(),
            full.len(),
            window.len(),
            read_us,
            lex_us,
            t_ol.elapsed().as_micros(),
            ol.defs.len()
        );
    }
    // shift window-relative offsets to absolute
    let base = start as u32;
    let line_base = source.line_of(base) - 1;
    for d in &mut ol.defs {
        d.start += base;
        d.end += base;
        d.name_start += base;
        d.name_end += base;
        d.line += line_base;
    }
    let src = full;
    let lexed = shift_lexed(lexed, base);
    let mut used: Vec<u32> = Vec::new();
    for h in &mut f.hits {
        if (h.match_start as usize) > src.len() {
            continue;
        }
        let ls = h.line_start as usize;
        let le = memchr::memchr(b'\n', &src[ls..])
            .map(|k| ls + k)
            .unwrap_or(src.len());
        let me = (h.match_end as usize).min(le) as u32;
        let (kind, di) = classify_full(
            f.lang,
            src,
            &lexed,
            &ol,
            h.match_start,
            me,
            h.line_start,
            &src[ls..le],
        );
        h.kind = kind;
        h.def_idx = di;
        if let Some(d) = di
            && !used.contains(&d)
        {
            used.push(d);
        }
    }
    used.sort_unstable();
    // Only the definitions the hits point at are materialized (chains included).
    let mut defs: Vec<DefSummary> = Vec::with_capacity(used.len());
    for &d in &used {
        let def = &ol.defs[d as usize];
        defs.push(DefSummary {
            name: String::from_utf8_lossy(&src[def.name_start as usize..def.name_end as usize])
                .into_owned(),
            kind: def.kind,
            line: def.line,
            start: def.start,
            end: def.end,
            chain: ol.chain(d, src),
            flags: 0,
        });
    }
    for h in &mut f.hits {
        if let Some(d) = h.def_idx {
            let i = used.binary_search(&d).ok().map(|i| i as u32);
            h.def_idx = i;
            h.chain = i
                .map(|i| defs[i as usize].chain.clone().into_boxed_slice())
                .unwrap_or_default();
        }
    }
    f.defs = defs;
    f.refined = true;
}

fn shift_lexed(mut l: Lexed, base: u32) -> Lexed {
    for sp in &mut l.spans {
        sp.start += base;
        sp.end += base;
    }
    for b in &mut l.braces {
        b.off += base;
    }
    l
}

/// Refine several files, using a few scoped threads when there are many.
/// (No rayon: spinning up its global pool costs more than the work here.)
pub fn refine(r: &mut ScanResult, indices: &[usize]) {
    let t = Instant::now();
    let mut idx: Vec<usize> = indices.to_vec();
    idx.sort_unstable();
    idx.dedup();
    idx.retain(|&i| !r.files[i].refined);
    let mut taken: Vec<(usize, FileResult)> = idx
        .iter()
        .map(|&i| (i, std::mem::replace(&mut r.files[i], FileResult::empty())))
        .collect();
    let n = taken.len();
    if n <= 3 {
        for (_, f) in taken.iter_mut() {
            refine_file(f);
        }
    } else {
        let threads = n.min(4);
        let chunk = n.div_ceil(threads);
        std::thread::scope(|sc| {
            for part in taken.chunks_mut(chunk) {
                sc.spawn(move || {
                    for (_, f) in part.iter_mut() {
                        refine_file(f);
                    }
                });
            }
        });
    }
    for (i, f) in taken {
        r.files[i] = f;
    }
    r.stats.refine_ms += t.elapsed().as_secs_f64() * 1e3;
}

/// Refine every file a batch at a time, handing each to `each` and then
/// dropping its source, so memory holds one batch of files, not all of them.
pub fn refine_each(r: &mut ScanResult, mut each: impl FnMut(&mut FileResult)) {
    const BATCH: usize = 256;
    let mut start = 0;
    while start < r.files.len() {
        let end = (start + BATCH).min(r.files.len());
        let idxs: Vec<usize> = (start..end).collect();
        refine(r, &idxs);
        for f in &mut r.files[start..end] {
            each(f);
            f.src = None;
        }
        start = end;
    }
}

/// A path a query could not open, read or list, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    /// The system's message, as `Permission denied (os error 13)`.
    pub reason: String,
    /// The resource it ran out of, when that is the failure.
    exhausted: Option<&'static str>,
}

impl Unreadable {
    pub fn new(rel: &[u8], reason: &str) -> Unreadable {
        Unreadable {
            rel: rel.to_vec(),
            reason: reason.to_string(),
            exhausted: None,
        }
    }
}

/// The error the system gave, when a walk wrapped it with the path it met it at.
fn system_error(e: &io::Error) -> &io::Error {
    let mut e = e;
    while e.raw_os_error().is_none()
        && let Some(inner) = e
            .get_ref()
            .and_then(|g| std::error::Error::source(g))
            .and_then(|s| s.downcast_ref::<io::Error>())
    {
        e = inner;
    }
    e
}

/// What `e`, an exhaustion error, ran out of.
fn resource(e: &io::Error) -> &'static str {
    match e.raw_os_error() {
        Some(libc::EMFILE) => "open files (EMFILE)",
        Some(libc::ENFILE) => "open files system-wide (ENFILE)",
        _ => "memory (ENOMEM)",
    }
}

/// The I/O failures in a walk error, each with the path it names.
fn walk_failures<'e>(
    err: &'e ignore::Error,
    path: Option<&'e Path>,
    out: &mut Vec<(Option<&'e Path>, &'e io::Error)>,
) {
    match err {
        ignore::Error::Partial(all) => all.iter().for_each(|e| walk_failures(e, path, out)),
        ignore::Error::WithLineNumber { err, .. } | ignore::Error::WithDepth { err, .. } => {
            walk_failures(err, path, out)
        }
        ignore::Error::WithPath { path, err } => walk_failures(err, Some(path), out),
        ignore::Error::Io(e) => out.push((path, e)),
        _ => {}
    }
}

/// Open a file, once more when the system is out of descriptors.
fn open_retrying(rel: &[u8], open: impl Fn() -> io::Result<fs::File>) -> io::Result<fs::File> {
    let attempt = || {
        #[cfg(test)]
        if let Some(e) = open_failure(rel) {
            return Err(e);
        }
        let _ = rel;
        open()
    };
    match attempt() {
        Err(e) if greeg_index::build::exhausted(&e) => {
            std::thread::sleep(Duration::from_millis(20));
            attempt()
        }
        r => r,
    }
}

/// An open failure tests inject, by the file's name.
#[cfg(test)]
fn open_failure(rel: &[u8]) -> Option<io::Error> {
    let raw = match greeg_index::rel::file_name(rel) {
        b"emfile-read.txt" => libc::EMFILE,
        b"eacces-read.txt" => libc::EACCES,
        _ => return None,
    };
    Some(io::Error::from_raw_os_error(raw))
}

/// What the queries of this run could not read, kept for the caller to print
/// once: a relaxed search reads the same tree again.
static UNREADABLE: Mutex<std::collections::BTreeMap<Vec<u8>, String>> =
    Mutex::new(std::collections::BTreeMap::new());

/// Remember the failures of an answer's scan for `take_unreadable`.
fn note_unreadable(stats: &Stats) {
    let mut seen = UNREADABLE.lock().unwrap();
    for u in &stats.unreadable {
        seen.entry(u.rel.clone())
            .or_insert_with(|| u.reason.clone());
    }
}

/// The first `limit` unreadable paths in path order, with how many more
/// there are; empties the record.
pub fn take_unreadable(limit: usize) -> (Vec<Unreadable>, usize) {
    let all = std::mem::take(&mut *UNREADABLE.lock().unwrap());
    let more = all.len().saturating_sub(limit);
    let shown = all
        .into_iter()
        .take(limit)
        .map(|(rel, reason)| Unreadable {
            rel,
            reason,
            exhausted: None,
        })
        .collect();
    (shown, more)
}

#[derive(Default)]
pub(crate) struct StatsAcc {
    /// The most match records held at once by one file of this search.
    #[cfg(test)]
    pub(crate) max_held: AtomicUsize,
    pub(crate) searched: AtomicUsize,
    pub(crate) bytes: std::sync::atomic::AtomicU64,
    pub(crate) binary: AtomicUsize,
    pub(crate) binary_tails: AtomicUsize,
    pub(crate) huge: AtomicUsize,
    /// Paths that could not be read, and the first failure from running out
    /// of descriptors or memory, which fails the query.
    unreadable: Mutex<Vec<Unreadable>>,
    exhausted: Mutex<Option<Unreadable>>,
    pub(crate) walked: AtomicUsize,
    pub(crate) matched: AtomicUsize,
    /// Matched lines of files where none had a requested kind.
    pub(crate) unqualified: AtomicUsize,
    pub(crate) classify_ns: std::sync::atomic::AtomicU64,
    pub(crate) read_ns: std::sync::atomic::AtomicU64,
    pub(crate) search_ns: std::sync::atomic::AtomicU64,
}

impl StatsAcc {
    /// Note that `rel` could not be opened, read or listed. A path that
    /// vanished since it was listed is not a failure.
    pub(crate) fn fail(&self, rel: &[u8], e: &io::Error) {
        let e = system_error(e);
        if e.kind() == io::ErrorKind::NotFound {
            return;
        }
        // An indexed file that has since become a symlink or a directory is
        // refused by `Tree`; a scan skips such entries without a word, so the
        // index path does too.
        let replaced = matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
            || (e.raw_os_error().is_none() && e.to_string() == "not a regular file");
        if replaced {
            return;
        }
        let failure = Unreadable {
            rel: rel.to_vec(),
            reason: e.to_string(),
            exhausted: greeg_index::build::exhausted(e).then(|| resource(e)),
        };
        if failure.exhausted.is_some() {
            self.exhausted.lock().unwrap().get_or_insert(failure);
        } else {
            self.unreadable.lock().unwrap().push(failure);
        }
    }

    /// Drop the unreadable paths noted so far; the exhaustion record stays.
    pub(crate) fn forget_unreadable(&self) {
        self.unreadable.lock().unwrap().clear();
    }

    /// Note the failures a walk met.
    pub(crate) fn fail_walk(&self, root: &Path, err: &ignore::Error) {
        let mut found = Vec::new();
        walk_failures(err, None, &mut found);
        for (path, e) in found {
            self.fail(&greeg_index::rel::of(root, path.unwrap_or(root)), e);
        }
    }

    /// Fail the query if it ran out of descriptors or memory: what it read
    /// is then not what is there.
    pub(crate) fn check_exhausted(&self) -> Result<()> {
        match &*self.exhausted.lock().unwrap() {
            Some(f) => anyhow::bail!(
                "{}: {}: ran out of {} while searching, so the answer would miss files; raise the limit (`ulimit -n`) and retry",
                greeg_index::rel::key(&f.rel),
                f.reason,
                f.exhausted.unwrap_or("resources")
            ),
            None => Ok(()),
        }
    }

    /// Add the time `other` spent, not its counts: the same files read again.
    pub(crate) fn add_times(&self, other: &StatsAcc) {
        for (to, from) in [
            (&self.read_ns, &other.read_ns),
            (&self.search_ns, &other.search_ns),
            (&self.classify_ns, &other.classify_ns),
        ] {
            to.fetch_add(from.load(Relaxed), Relaxed);
        }
    }
}

/// Read again the files that dropped lines, keeping their first lines too.
fn refill(cx: &Ctx, files: &mut [FileResult]) {
    let spare = StatsAcc::default();
    let again = Ctx {
        refill: true,
        stats: &spare,
        ..*cx
    };
    let mut sb = SearcherBuilder::new();
    sb.line_number(true)
        .multi_line(cx.o.multiline)
        .bom_sniffing(false);
    let (mut searcher, mut buf) = (sb.build(), Vec::new());
    for f in files.iter_mut().filter(|f| f.dropped.is_some()) {
        let (path, rel, below) = (f.path.clone(), f.rel.clone(), f.below.clone());
        let below = below.as_ref().map(|(t, sub)| (t, sub.as_slice()));
        if let Some(fr) = process_file(&again, &path, rel, below, &mut searcher, &mut buf, None) {
            *f = fr;
        }
    }
    cx.stats.add_times(&spare);
}

fn scan_once(o: &Options, bounds: &ScanBounds, out: Option<FileSink>) -> Result<ScanResult> {
    let t0 = Instant::now();
    let matcher = build_matcher(o)?;
    let threads = if o.threads == 0 {
        default_threads()
    } else {
        o.threads
    };
    let acc = StatsAcc::default();
    let classify =
        matches!(o.mode, Mode::Content | Mode::Outline | Mode::Block) || !o.kinds.is_empty();
    if classify {
        // compile the definition regexes while the walk starts
        std::thread::spawn(greeg_lang::defs::warm);
    }
    let cx = Ctx {
        o,
        matcher: &matcher,
        stats: &acc,
        classify,
        filter_kinds: true,
        refill: false,
    };
    // a streamed answer cannot be taken back: once a file went out, a failure
    // ends the run instead of answering again from a scan
    let streaming = out.is_some();
    let handed = std::cell::Cell::new(0usize);
    let mut out = out;
    let mut counted = |fr: FileResult, part: Part| -> Result<()> {
        handed.set(handed.get() + 1);
        match out.as_mut() {
            Some(sink) => sink(fr, part),
            None => Ok(()),
        }
    };
    let mut sink: Option<FileSink> = if streaming { Some(&mut counted) } else { None };
    let index_skipped: String = if !o.use_index {
        "not used".into()
    } else if o.no_ignore {
        // the documented value (references/JSON.md); --hidden alone no longer gets here
        "ignored or hidden files asked for".into()
    } else {
        // A panic anywhere in the index path degrades to scan mode: the answer
        // is still correct, one line goes to stderr, and the index is rebuilt
        // (unless --no-persist).
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let again: Option<FileSink> = match &mut sink {
                Some(s) => Some(&mut **s),
                None => None,
            };
            indexed::try_index(&cx, threads, t0, again)
        })) {
            Ok(Ok(Ok(r))) => return Ok(r),
            Ok(Ok(Err(why))) => why,
            Ok(Err(e)) if handed.get() > 0 => return Err(e),
            Ok(Err(e)) => {
                if std::env::var_os("GREEG_DEBUG").is_some() {
                    eprintln!("greeg: index unavailable: {e:#}");
                }
                if e.chain()
                    .any(|c| c.to_string() == greeg_index::NO_CACHE_DIR)
                {
                    greeg_index::NO_CACHE_DIR.into()
                } else {
                    "error".into()
                }
            }
            Err(_) if handed.get() > 0 => {
                indexed::mark_corrupt(o);
                anyhow::bail!(INCOMPLETE);
            }
            Err(_) => {
                indexed::note_panic(o, "answering from a scan");
                "internal error".into()
            }
        }
    };
    // the scan reads every path the declined index attempt failed on again
    acc.forget_unreadable();
    let root = &o.root;
    // what the walk finds below a root is read without following a symlink;
    // a root itself, named on the command line, is resolved as given
    let bases: Vec<(PathBuf, Arc<Tree>)> = walk_roots(o)
        .into_iter()
        .filter_map(|r| Some((r.clone(), Arc::new(Tree::open(&r).ok()?))))
        .collect();
    let bases = &bases;
    if let Some(sink) = sink {
        let stats = Stats {
            threads,
            source: "scan",
            index_skipped,
            ..Default::default()
        };
        let mut r = scan_streamed(&cx, threads, bounds, bases, sink, stats)?;
        acc.check_exhausted()?;
        finish_acc(&mut r.stats, &acc, t0);
        return Ok(r);
    }
    let out: Mutex<Vec<FileResult>> = Mutex::new(Vec::new());
    /// Per-thread results, flushed when full and on drop (walker threads end without notice).
    struct Local<'a> {
        v: Vec<FileResult>,
        out: &'a Mutex<Vec<FileResult>>,
    }
    impl Drop for Local<'_> {
        fn drop(&mut self) {
            if !self.v.is_empty() {
                self.out.lock().unwrap().append(&mut self.v);
            }
        }
    }
    walker(o, threads, bounds)?.run(|| {
        let mut sb = SearcherBuilder::new();
        // bom_sniffing(false): offsets must index the buffer we read (the
        // searcher would otherwise strip a UTF-8 BOM and shift every offset by 3).
        // `process_file` transcodes UTF-16 files and skips a UTF-8 BOM itself.
        // no binary detection: `process_file` searches only text
        sb.line_number(true)
            .multi_line(o.multiline)
            .bom_sniffing(false);
        let mut searcher = sb.build();
        let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut local = Local {
            v: Vec::new(),
            out: &out,
        };
        let cx = &cx;
        let bounds = *bounds;
        Box::new(move |entry| {
            let e = match entry {
                Ok(e) => e,
                Err(err) => {
                    cx.stats.fail_walk(root, &err);
                    return ignore::WalkState::Continue;
                }
            };
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                return ignore::WalkState::Continue;
            }
            if let Some(d) = bounds.deadline
                && Instant::now() > d
            {
                return ignore::WalkState::Quit;
            }
            let p = e.path();
            cx.stats.walked.fetch_add(1, Relaxed);
            let rel = greeg_index::rel::of(root, p);
            let below = if e.depth() == 0 {
                None
            } else {
                // the deepest root: a named path inside another is read as named
                let Some((base, tree)) = bases
                    .iter()
                    .filter(|(base, _)| p.starts_with(base))
                    .max_by_key(|(base, _)| base.components().count())
                else {
                    return ignore::WalkState::Continue;
                };
                let sub = std::os::unix::ffi::OsStrExt::as_bytes(
                    p.strip_prefix(base).unwrap_or(p).as_os_str(),
                );
                Some((tree, sub))
            };
            if let Some(fr) = process_file(cx, p, rel, below, &mut searcher, &mut buf, None) {
                let n = cx.stats.matched.fetch_add(1, Relaxed) + 1;
                local.v.push(fr);
                if local.v.len() >= 64 {
                    local.out.lock().unwrap().append(&mut local.v);
                }
                if bounds.max_matched > 0 && n >= bounds.max_matched {
                    return ignore::WalkState::Quit;
                }
            }
            ignore::WalkState::Continue
        })
    });
    acc.check_exhausted()?;
    let mut files = out.into_inner().unwrap();
    if refills(&files) {
        refill(&cx, &mut files);
    }
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut stats = Stats {
        files_walked: acc.walked.load(Relaxed),
        threads,
        source: "scan",
        index_skipped,
        ..Default::default()
    };
    finish_stats(&mut stats, &files, o, &acc, t0);
    Ok(ScanResult {
        opts: o.clone(),
        files,
        stats,
        rung: Rung::Exact,
        ignored_only: None,
        ignored_partial: false,
        related_index: Vec::new(),
    })
}

/// A scan written as it goes: files are read in path order, while the walk
/// goes on, and each is handed to `sink` once those before it are.
fn scan_streamed(
    cx: &Ctx,
    threads: usize,
    bounds: &ScanBounds,
    bases: &[(PathBuf, Arc<Tree>)],
    sink: FileSink,
    mut stats: Stats,
) -> Result<ScanResult> {
    let o = cx.o;
    // (path, where its rel begins, the root it lies below; None for a root
    // named as a file): one allocation per file
    type Found = (Box<[u8]>, u32, Option<u32>);
    let found_at = |p: &Path, depth: usize| -> Option<Found> {
        let base = if depth == 0 {
            None
        } else {
            // the deepest root: a named path inside another is read as named
            let i = (0..bases.len())
                .filter(|&i| p.starts_with(&bases[i].0))
                .max_by_key(|&i| bases[i].0.components().count())?;
            Some(i as u32)
        };
        use std::os::unix::ffi::OsStrExt;
        let bytes = p.as_os_str().as_bytes();
        let rel = p.strip_prefix(&o.root).unwrap_or(p).as_os_str().as_bytes();
        Some((bytes.into(), (bytes.len() - rel.len()) as u32, base))
    };
    let reader = || {
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .multi_line(o.multiline)
            .bom_sniffing(false);
        (sb.build(), Vec::<u8>::with_capacity(256 * 1024))
    };
    let read = |(searcher, buf): &mut (Searcher, Vec<u8>),
                (bytes, at, base): Found,
                put: &mut dyn FnMut((FileResult, Part))| {
        let p = greeg_index::rel::as_path(&bytes);
        let rel = bytes[at as usize..].to_vec();
        let below = base.map(|i| {
            let (b, tree) = &bases[i as usize];
            let sub =
                std::os::unix::ffi::OsStrExt::as_bytes(p.strip_prefix(b).unwrap_or(p).as_os_str());
            (tree, sub)
        });
        let mut part = |f, part, _: &[u8]| put((f, part));
        let last = process_file_parts(cx, p, rel, below, searcher, buf, None, Some(&mut part));
        if let Some(last) = last {
            cx.stats.matched.fetch_add(1, Relaxed);
            put(last);
        }
    };
    let mut emit = |(fr, part): (FileResult, Part)| -> Result<()> {
        add_part_stats(&mut stats, &fr, part.first, o);
        sink(fr, part)
    };
    let roots = walk_roots(o);
    if roots.len() == 1 {
        // one root: a walk sorted by name within each directory is path
        // order, so files are read while the walk goes on
        let mut wb = walk_builder(o, threads, bounds)?;
        wb.sort_by_file_name(|a, b| {
            use std::os::unix::ffi::OsStrExt;
            a.as_bytes().cmp(b.as_bytes())
        });
        let stopped = AtomicBool::new(false);
        std::thread::scope(|sc| {
            // batches, so the hand-over costs little per file
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<Found>>(64);
            let stopped = &stopped;
            sc.spawn(move || {
                let mut batch = Vec::with_capacity(ordered::CHUNK);
                for e in wb.build() {
                    let e = match e {
                        Ok(e) => e,
                        Err(err) => {
                            cx.stats.fail_walk(&o.root, &err);
                            continue;
                        }
                    };
                    if stopped.load(Relaxed) {
                        return;
                    }
                    if !e.file_type().is_some_and(|t| t.is_file()) {
                        continue;
                    }
                    cx.stats.walked.fetch_add(1, Relaxed);
                    batch.extend(found_at(e.path(), e.depth()));
                    if batch.len() == ordered::CHUNK && tx.send(std::mem::take(&mut batch)).is_err()
                    {
                        return;
                    }
                }
                let _ = tx.send(batch);
            });
            let files = rx.into_iter().flatten();
            ordered::run_parts(
                files,
                threads,
                threads * 4,
                stopped,
                reader,
                read,
                &mut emit,
            )
        })?;
    } else {
        let found: Mutex<Vec<Found>> = Mutex::new(Vec::new());
        walker(o, threads, bounds)?.run(|| {
            let found = &found;
            let found_at = &found_at;
            Box::new(move |entry| {
                let e = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        cx.stats.fail_walk(&o.root, &err);
                        return ignore::WalkState::Continue;
                    }
                };
                if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    return ignore::WalkState::Continue;
                }
                cx.stats.walked.fetch_add(1, Relaxed);
                if let Some(f) = found_at(e.path(), e.depth()) {
                    found.lock().unwrap().push(f);
                }
                ignore::WalkState::Continue
            })
        });
        let mut found = found.into_inner().unwrap();
        found.sort_by(|a, b| shape::path_order(&a.0[a.1 as usize..], &b.0[b.1 as usize..]));
        ordered::run_parts(
            found.into_iter(),
            threads,
            threads * 4,
            &AtomicBool::new(false),
            reader,
            read,
            &mut emit,
        )?;
    }
    stats.files_walked = cx.stats.walked.load(Relaxed);
    Ok(ScanResult {
        opts: o.clone(),
        files: Vec::new(),
        stats,
        rung: Rung::Exact,
        ignored_only: None,
        ignored_partial: false,
        related_index: Vec::new(),
    })
}

/// Where a streamed answer goes, one matched file at a time in path order.
///
/// A file with many matches comes as several calls, its parts in line order.
pub type FileSink<'a> = &'a mut dyn FnMut(FileResult, Part) -> Result<()>;

/// A streamed answer that failed after some of it was written.
pub const INCOMPLETE: &str = "the index failed a check after output started; output is incomplete (the index will be rebuilt)";

/// Finish a `Stats` from per-file results (shared by scan and index paths).
pub(crate) fn finish_stats(
    stats: &mut Stats,
    files: &[FileResult],
    o: &Options,
    acc: &StatsAcc,
    t0: Instant,
) {
    for f in files {
        add_file_stats(stats, f, o);
    }
    finish_acc(stats, acc, t0);
}

/// Count one matched file into `stats`.
pub(crate) fn add_file_stats(stats: &mut Stats, f: &FileResult, o: &Options) {
    add_part_stats(stats, f, true, o);
}

/// Count one part of a matched file into `stats`: the file itself once.
pub(crate) fn add_part_stats(stats: &mut Stats, f: &FileResult, first: bool, o: &Options) {
    stats.files_matched += usize::from(first);
    stats.total_hits += f.total;
    stats.total_unfiltered += f.total_unfiltered;
    for k in 0..9 {
        stats.by_kind[k] += f.kinds[k] as usize;
    }
    if f.flags.demoted() && !o.all {
        stats.demoted_files += usize::from(first);
        stats.demoted_hits += f.total;
    }
    if f.flags.has(FileFlags::MINIFIED) {
        stats.minified_hits += f.total;
    }
}

/// Finish a `Stats` from the counters every reader thread added to.
pub(crate) fn finish_acc(stats: &mut Stats, acc: &StatsAcc, t0: Instant) {
    stats.total_unfiltered += acc.unqualified.load(Relaxed);
    stats.files_searched = acc.searched.load(Relaxed);
    stats.bytes_searched = acc.bytes.load(Relaxed);
    stats.skipped_binary = acc.binary.load(Relaxed);
    stats.binary_tails = acc.binary_tails.load(Relaxed);
    stats.skipped_huge = acc.huge.load(Relaxed);
    let mut unreadable = acc.unreadable.lock().unwrap().clone();
    unreadable.sort_by(|a, b| a.rel.cmp(&b.rel));
    stats.unreadable = unreadable;
    stats.elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    stats.cpu_read_ms = acc.read_ns.load(Relaxed) as f64 / 1e6;
    stats.cpu_search_ms = acc.search_ns.load(Relaxed) as f64 / 1e6;
    stats.cpu_classify_ms = acc.classify_ns.load(Relaxed) as f64 / 1e6;
    #[cfg(test)]
    {
        stats.max_held = acc.max_held.load(Relaxed);
    }
}

/// Is the pattern a bare identifier (so name-based rungs apply)?
fn is_plain_word(p: &str) -> bool {
    !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Does the path argument look like a glob (`*`, `?`, `[`)?
pub fn looks_like_glob(p: &Path) -> bool {
    p.to_string_lossy()
        .bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// C13: a positional path with glob metacharacters that does not exist on disk
/// is a `-g GLOB`. Returns the rewritten options when any path was converted.
pub fn normalize_paths(o: &Options) -> Option<Options> {
    if !o.paths.iter().any(|p| looks_like_glob(p) && !p.exists()) {
        return None;
    }
    let mut o2 = o.clone();
    o2.paths.clear();
    for p in &o.paths {
        if looks_like_glob(p) && !p.exists() {
            o2.globs
                .push(p.to_string_lossy().trim_start_matches("./").to_string());
        } else {
            o2.paths.push(p.clone());
        }
    }
    Some(o2)
}

/// An exact search written as it goes: each matched file is handed to
/// `sink` in path order, and the result holds the counts, no files. Used for
/// `--budget 0`, whose answer is every match.
pub fn scan_streamed_exact(o: &Options, sink: FileSink) -> Result<ScanResult> {
    let r = scan_streamed_once(o, sink)?;
    note_unreadable(&r.stats);
    Ok(r)
}

fn scan_streamed_once(o: &Options, sink: FileSink) -> Result<ScanResult> {
    let normalized = normalize_paths(o);
    let o = normalized.as_ref().unwrap_or(o);
    if let Some(p) = o.paths.iter().find(|p| !p.exists()) {
        anyhow::bail!("{}: No such file or directory (os error 2)", p.display());
    }
    scan_once(o, &ScanBounds::default(), Some(sink))
}

/// Search under the selected policy; only discovery may climb the escalation ladder.
pub fn scan(o: &Options) -> Result<ScanResult> {
    let r = scan_ladder(o)?;
    note_unreadable(&r.stats);
    Ok(r)
}

fn scan_ladder(o: &Options) -> Result<ScanResult> {
    let normalized = normalize_paths(o);
    let o = normalized.as_ref().unwrap_or(o);
    if let Some(p) = o.paths.iter().find(|p| !p.exists()) {
        // ripgrep reports a missing path and exits 2
        anyhow::bail!("{}: No such file or directory (os error 2)", p.display());
    }
    let plain = ScanBounds::default();
    let mut r = scan_once(o, &plain, None)?;
    if r.stats.total_hits > 0 || o.matching == MatchingPolicy::Exact {
        return Ok(r);
    }
    let mut elapsed = r.stats.elapsed_ms;
    let asked = o;
    // One check per command: when the first answer's check found nothing
    // changed, the rungs below read the index it settled. Deferred changes
    // (hidden or ignored files and directories too) are not in the index,
    // so then each rung checks again.
    let checked = (r.stats.source != "scan"
        && r.stats.fresh_method != "none"
        && r.stats.fresh_changed == 0
        && !r.stats.fresh_pending)
        .then_some((
            r.stats.fresh_method,
            r.stats.fresh_ms,
            r.stats.fresh_stat_pass_age_s,
        ));
    let settled;
    let o = match checked {
        Some(_) => {
            settled = Options {
                fresh: greeg_index::fresh::Mode::None,
                ..o.clone()
            };
            &settled
        }
        None => o,
    };
    let reuse = |r: &mut ScanResult| {
        if let Some((method, ms, age)) = checked
            && r.stats.source != "scan"
        {
            r.stats.fresh_method = method;
            r.stats.fresh_ms = ms;
            r.stats.fresh_stat_pass_age_s = age;
        }
    };
    if o.word {
        let mut o2 = o.clone();
        o2.word = false;
        let mut r2 = scan_once(&o2, &plain, None)?;
        reuse(&mut r2);
        elapsed += r2.stats.elapsed_ms;
        if r2.stats.total_hits > 0 {
            r2.rung = Rung::NoWord;
            r2.stats.elapsed_ms = elapsed;
            return Ok(r2);
        }
        r = r2;
    }
    if !o.case_insensitive {
        let mut o2 = o.clone();
        o2.case_insensitive = true;
        o2.word = false;
        let mut r2 = scan_once(&o2, &plain, None)?;
        reuse(&mut r2);
        elapsed += r2.stats.elapsed_ms;
        if r2.stats.total_hits > 0 {
            r2.rung = Rung::CaseInsensitive;
            r2.stats.elapsed_ms = elapsed;
            return Ok(r2);
        }
        r = r2;
    }
    // rungs 3 and 4 need the symbol names
    if o.use_index && !o.no_ignore && !o.hidden && (o.fixed_strings || is_plain_word(&o.pattern)) {
        let threads = if o.threads == 0 {
            default_threads()
        } else {
            o.threads
        };
        let names = indexed::or_on_panic(o, None, || {
            let op = indexed::open_fresh(o, threads)
                .ok()
                .flatten()
                .filter(|op| op.idx.has_symbols())?;
            let toks = greeg_index::symtab::split_tokens(&o.pattern);
            if toks.len() >= 2 {
                let alts = op.idx.names_with_tokens(&toks, 8);
                if !alts.is_empty() {
                    return Some((alts.clone(), Rung::SplitTokens(alts)));
                }
            }
            if o.pattern.len() >= 4 {
                let d = if o.pattern.len() < 8 { 1 } else { 2 };
                let alts: Vec<String> = op
                    .idx
                    .fuzzy_names(&o.pattern, d, 6)
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect();
                if !alts.is_empty() {
                    return Some((alts.clone(), Rung::Fuzzy(alts)));
                }
            }
            None
        });
        if let Some((alts, rung)) = names {
            let mut o2 = o.clone();
            o2.pattern = alts
                .iter()
                .map(|a| greeg_index::plan::escape(a))
                .collect::<Vec<_>>()
                .join("|");
            o2.fixed_strings = false;
            o2.word = true;
            o2.case_insensitive = false;
            let mut r2 = scan_once(&o2, &plain, None)?;
            reuse(&mut r2);
            elapsed += r2.stats.elapsed_ms;
            if r2.stats.total_hits > 0 {
                r2.rung = rung;
                r2.stats.elapsed_ms = elapsed;
                r2.opts = asked.clone();
                return Ok(r2);
            }
        }
    }
    // rung 5: ignored/hidden files, counted only, bounded (never `.git/`, 50 ms, 200 files)
    if !o.no_ignore || !o.hidden {
        let mut o2 = o.clone();
        o2.no_ignore = true;
        o2.hidden = true;
        o2.mode = Mode::Count;
        o2.budget = 0;
        o2.use_index = false;
        let bounds = ScanBounds {
            deadline: Some(Instant::now() + Duration::from_millis(50)),
            skip_git: true,
            max_matched: 200,
        };
        let r2 = scan_once(&o2, &bounds, None)?;
        elapsed += r2.stats.elapsed_ms;
        if r2.stats.total_hits > 0 {
            r.ignored_only = Some((r2.stats.files_matched, r2.stats.total_hits));
            r.ignored_partial =
                r2.stats.files_matched >= bounds.max_matched || r2.stats.elapsed_ms >= 50.0;
            r.rung = Rung::Ignored;
        }
    }
    r.stats.elapsed_ms = elapsed;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grep_searcher::BinaryDetection;

    #[test]
    fn a_nul_past_the_first_read_ends_the_text_at_its_line() {
        let mut b = vec![b'x'; BINARY_PROBE + 10];
        b[100] = b'\n';
        assert_eq!(text_extent(&b), Some((b.len(), None)));
        b[BINARY_PROBE - 1] = 0;
        assert_eq!(text_extent(&b), None);
        b[BINARY_PROBE - 1] = b'x';
        b[BINARY_PROBE] = 0;
        assert_eq!(text_extent(&b), Some((101, Some(BINARY_PROBE))));
        b[100] = b'x';
        assert_eq!(text_extent(&b), Some((0, Some(BINARY_PROBE))));
        assert_eq!(text_extent(b""), Some((0, None)));
    }

    #[test]
    fn a_session_focus_on_a_non_utf8_path_is_near_its_directory() {
        let focus = vec![greeg_index::rel::key(b"d\xfe/x.rs").into_owned()];
        assert_eq!(near_weight(b"d\xfe/y.rs", &focus), 1.0);
        assert_eq!(near_weight(b"other/deep/z.rs", &focus), 0.7);
        assert_eq!(near_weight(b"src/a.rs", &["src/b.rs".to_string()]), 1.0);
    }

    fn opts(pattern: &str) -> Options {
        Options {
            pattern: pattern.to_string(),
            ..Default::default()
        }
    }

    fn search(
        o: &Options,
        src: &[u8],
        lang: Lang,
        cap: usize,
        keep_defs: bool,
    ) -> CollectSink<'static> {
        let m: &'static RegexMatcher = Box::leak(Box::new(build_matcher(o).unwrap()));
        let mut sink = CollectSink::new(m, lang, cap, keep_defs, o.multiline);
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .multi_line(o.multiline)
            .bom_sniffing(false);
        sb.build().search_slice(m, src, &mut sink).unwrap();
        sink
    }

    #[test]
    fn a_ranked_file_keeps_its_lead_its_definitions_and_the_best_of_each_pool() {
        use HitKind::*;
        // (_, _, kind, whole word, score), in line order
        let lines = [
            ((), (), Comment, true, 0.25),
            ((), (), Call, true, 0.69),
            ((), (), Def, false, 1.0),
            ((), (), Call, false, 0.6),
            ((), (), Call, true, 0.69),
            ((), (), Ident, false, 0.4),
        ];
        // a tie goes to the earlier line
        assert_eq!(
            kept_lines(&lines, 0, 1),
            [false, true, true, false, false, false]
        );
        assert_eq!(
            kept_lines(&lines, 2, 2),
            [true, true, true, true, true, false]
        );
        assert_eq!(
            kept_lines(&lines, 0, 0),
            [false, false, true, false, false, false]
        );
        assert_eq!(kept_lines(&lines, 0, 9), [true; 6]);
    }

    /// Lines past the first spill compete with those held: the kept lines
    /// and the counts are those of one choice over every line.
    #[test]
    fn a_ranked_file_past_a_spill_keeps_the_best_of_all_its_lines() {
        let mut src = Vec::new();
        let mut add = |n: usize, line: &[u8]| {
            for _ in 0..n {
                src.extend_from_slice(line);
            }
        };
        add(5000, b"let v = foo_x;\n");
        add(100, b"// foo here\n");
        add(1, b"fn foo() {}\n");
        add(20, b"    foo();\n");
        add(9000, b"let v = foo_x;\n");
        let p = tmp_file("spilled.rs", &src);
        let mut o = opts("foo");
        o.keep_lines = RANKED_LINES;
        let f = run_process(&o, &p).unwrap();
        let lines: Vec<u32> = f.hits.iter().map(|h| h.line).collect();
        let expected: Vec<u32> = (1..=16).chain([5101]).chain(5102..=5116).collect();
        assert_eq!(lines, expected);
        assert_eq!(f.total, 14_121);
        let d = f.dropped.as_deref().unwrap();
        assert_eq!((d.lines, d.exact), (14_121 - 32, 105));
        assert_eq!(&*d.near_names, [Box::from("foo_x")]);
        let k = |kind: HitKind| f.kinds[kind.idx()];
        use HitKind::*;
        assert_eq!(
            (k(Ident), k(Comment), k(Def), k(Call)),
            (14_000, 100, 1, 20)
        );
    }

    /// Reading a few files again counts its time, not the files or bytes.
    #[test]
    fn a_refill_adds_its_time_not_its_files() {
        let p = tmp_file("refill.rs", "x foo;\n".repeat(100).as_bytes());
        let mut o = opts("foo");
        o.keep_lines = RANKED_LINES;
        let mut files = vec![run_process(&o, &p).unwrap()];
        assert_eq!(files[0].hits.len(), RANKED_LINES);
        let matcher = build_matcher(&o).unwrap();
        let acc = StatsAcc::default();
        let cx = Ctx {
            o: &o,
            matcher: &matcher,
            stats: &acc,
            classify: true,
            filter_kinds: true,
            refill: false,
        };
        refill(&cx, &mut files);
        assert_eq!(files[0].hits.len(), MAX_HITS_PER_FILE);
        assert!(acc.read_ns.load(Relaxed) > 0);
        assert!(acc.search_ns.load(Relaxed) > 0);
        assert_eq!(acc.searched.load(Relaxed), 0);
        assert_eq!(acc.bytes.load(Relaxed), 0);
    }

    /// A kept hit stays small: one match range is stored inline, and the
    /// enclosing chain, the extra ranges and the line are exact-size boxes.
    #[test]
    fn hits_are_compact() {
        assert!(
            std::mem::size_of::<Hit>() <= 80,
            "{}",
            std::mem::size_of::<Hit>()
        );
        let p = tmp_file("compact.rs", b"x foo foo\nfoo\n");
        let hits = run_process(&opts("foo"), &p).unwrap().hits;
        let subs: Vec<Vec<(u32, u32)>> = hits.iter().map(|h| h.raw_submatches()).collect();
        assert_eq!(subs, [vec![(2, 5), (6, 9)], vec![(0, 3)]]);
        assert!(hits[1].submatches.is_empty());
    }

    /// A hit's display line is what collection used to store: the line
    /// trimmed at the start, without `\r`, clipped around the match.
    #[test]
    fn display_is_the_clipped_line() {
        let lines: [&[u8]; 5] = [
            b"    let handle = spawn_blocking(move || work());",
            b"\tcall(spawn_blocking)\r",
            "        // é é é spawn_blocking é é é é é é é é é é é é é é é é é".as_bytes(),
            b"spawn_blocking",
            b"   \r",
        ];
        for line in lines {
            let raw = line.strip_suffix(b"\r").unwrap_or(line).to_vec();
            let ms = raw
                .windows(14)
                .position(|w| w == b"spawn_blocking")
                .unwrap_or(0);
            let me = (ms + 14).min(raw.len());
            let h = Hit {
                line: 1,
                line_start: 100,
                match_start: 100 + ms as u32,
                match_end: 100 + me as u32,
                submatches: Box::default(),
                kind: HitKind::Ident,
                chain: Box::default(),
                def_idx: None,
                score: 1.0,
                exact: true,
                raw: raw.into(),
            };
            for cols in [0, 10, 20, 24, 30, 60] {
                let lead = line.len() - greeg_lang::trim_start(line).len().min(line.len());
                let (want, clipped, _) = clip_line(
                    &line[lead..],
                    ms.saturating_sub(lead),
                    me.saturating_sub(lead),
                    cols,
                );
                let (got, got_clipped) = h.display(cols);
                assert_eq!(
                    (&*got, got_clipped),
                    (&want[..], clipped),
                    "{line:?} {cols}"
                );
                assert_eq!(h.clipped(cols), clipped, "{line:?} {cols}");
            }
        }
    }

    /// A clipped window starts and ends on whole characters: no half of a
    /// multi-byte character is written.
    #[test]
    fn clip_line_keeps_whole_characters() {
        let line = format!("let s = \"{}\"; x", "é".repeat(100)).into_bytes();
        let x = line.len() - 1;
        for max in 20..60 {
            for (ms, me) in [(x, x + 1), (0, 3), (21, 23)] {
                let (t, c, (ts, te)) = clip_line(&line, ms, me, max);
                assert!(c);
                let s = std::str::from_utf8(&t).expect("whole characters");
                assert!(!s.contains('\u{fffd}'));
                assert_eq!(&t[ts..te], &line[ms..me]);
            }
        }
    }

    /// A match wider than the window is cut on a whole character too.
    #[test]
    fn clip_line_cuts_a_long_match_on_whole_characters() {
        let line = format!("let s = \"{}\"; x", "é".repeat(100)).into_bytes();
        let (ms, me) = (8, line.len() - 3);
        for max in 20..60 {
            let (t, c, (ts, te)) = clip_line(&line, ms, me, max);
            assert!(c);
            let s = std::str::from_utf8(&t).expect("whole characters");
            assert!(!s.contains('\u{fffd}'));
            assert!(line[ms..me].starts_with(&t[ts..te]));
        }
    }

    #[test]
    fn clip_line_short_and_long() {
        let (t, c, m) = clip_line(b"let x = foo();\r", 8, 11, 200);
        assert_eq!(t, b"let x = foo();");
        assert!(!c);
        assert_eq!(m, (8, 11));
        let long: Vec<u8> = (0..300).map(|i| b'a' + (i % 26) as u8).collect();
        let (t, c, (ms, me)) = clip_line(&long, 150, 153, 40);
        assert!(c);
        assert!(t.starts_with("…".as_bytes()) && t.ends_with("…".as_bytes()));
        assert_eq!(&t[ms..me], &long[150..153]);
        assert!(t.len() <= 40 + 2 * "…".len());
        // match at the start: no leading marker
        let (t, _, (ms, _)) = clip_line(&long, 0, 3, 40);
        assert!(!t.starts_with("…".as_bytes()));
        assert_eq!(ms, 0);
        // zero means never clip
        let (t, c, _) = clip_line(&long, 0, 3, 0);
        assert_eq!(t.len(), 300);
        assert!(!c);
    }

    #[test]
    fn sink_groups_submatches_per_line() {
        let src = b"foo foo\nbar\nfoo\n";
        let s = search(&opts("foo"), src, Lang::Rust, 64, false);
        assert_eq!(s.total, 2);
        assert_eq!(s.hits.len(), 2);
        assert_eq!(
            s.hits[0],
            LineHit {
                line: 1,
                line_start: 0,
                subs: vec![(0, 3), (4, 7)],
                primary: 0,
                kind: None,
            }
        );
        assert_eq!(
            s.hits[1],
            LineHit {
                line: 3,
                line_start: 12,
                subs: vec![(12, 15)],
                primary: 0,
                kind: None,
            }
        );
    }

    #[test]
    fn a_qualifying_occurrence_fits_the_per_line_limit() {
        // ten commented occurrences are seen before the call qualifies the line
        let src: &'static [u8] = b"/* n n n n n n n n n n */ n();\n";
        let o = opts("n");
        let m: &'static RegexMatcher = Box::leak(Box::new(build_matcher(&o).unwrap()));
        let kinds = ScanKinds::new(Lang::Rust, src, src.len());
        let kind_of = |ms: u32, me: u32, ls: u32| kinds.kind(ms, me, ls);
        let want = [HitKind::Call];
        let mut sink = CollectSink::new(m, Lang::Rust, 64, false, false);
        sink.filter = Some((&kind_of, &want));
        let mut sb = SearcherBuilder::new();
        sb.line_number(true);
        sb.build().search_slice(m, src, &mut sink).unwrap();
        assert_eq!((sink.total, sink.total_all), (1, 1));
        let h = &sink.hits[0];
        assert_eq!(h.subs.len(), sink.max_per_line, "{h:?}");
        assert_eq!(h.kind, Some(HitKind::Call));
        assert_eq!(&src[h.subs[h.primary].0 as usize..][..3], b"n()");
    }

    #[test]
    fn a_definition_after_a_multiline_string_closes_is_a_definition() {
        let src: &[u8] = b"let s = \"a\nb\"; mod m { fn inner() {} }\n";
        let ms = src.windows(5).position(|w| w == b"inner").unwrap() as u32;
        let ls = src.iter().position(|&b| b == b'\n').unwrap() as u32 + 1;
        let kinds = ScanKinds::new(Lang::Rust, src, src.len());
        assert_eq!(kinds.kind(ms, ms + 5, ls), HitKind::Def);
    }

    #[test]
    fn sink_multiline_records_each_match_line() {
        let src = b"a\nrespond(\nx)\nfoo\nrespond(\ny\n";
        let mut o = opts(r"respond\(\n");
        o.multiline = true;
        let s = search(&o, src, Lang::Kotlin, 64, false);
        assert_eq!(s.total, 2);
        assert_eq!(
            s.hits.iter().map(|h| h.line).collect::<Vec<_>>(),
            vec![2, 5]
        );
        assert_eq!(s.hits[0].line_start, 2);
        assert_eq!(s.hits[0].subs, vec![(2, 11)]);
        assert_eq!(s.hits[1].line_start, 18);
        // a block spanning three lines with two matches on different lines
        let src = b"x1\nab\ncd\nx2\nab\n";
        let mut o = opts(r"(?s)ab\ncd|x\d");
        o.multiline = true;
        let s = search(&o, src, Lang::Rust, 64, false);
        assert_eq!(
            s.hits.iter().map(|h| h.line).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(s.total, 3);
    }

    #[test]
    fn sink_keeps_definitions_beyond_cap() {
        let mut src = Vec::new();
        for _ in 0..70 {
            src.extend_from_slice(b"    spawn();\n");
        }
        src.extend_from_slice(b"pub fn spawn() {}\n");
        for _ in 0..3 {
            src.extend_from_slice(b"    spawn();\n");
        }
        let s = search(&opts("spawn"), &src, Lang::Rust, 64, true);
        assert_eq!(s.total, 74);
        assert_eq!(s.hits.len(), 65);
        assert_eq!(s.hits[64].line, 71);
        assert_eq!(s.defs_kept, 1);
        // without def retention the definition is lost
        let s = search(&opts("spawn"), &src, Lang::Rust, 64, false);
        assert_eq!(s.hits.len(), 64);
    }

    #[test]
    fn sink_first_only_stops() {
        let src = b"foo\nfoo\nfoo\n";
        let m: &'static RegexMatcher = Box::leak(Box::new(build_matcher(&opts("foo")).unwrap()));
        let mut sink = CollectSink::new(m, Lang::Rust, 64, false, false);
        sink.first_only = true;
        let mut sb = SearcherBuilder::new();
        sb.line_number(true);
        sb.build().search_slice(m, src, &mut sink).unwrap();
        assert_eq!(sink.total, 1);
        assert_eq!(sink.hits.len(), 1);
    }

    fn tmp_file(name: &str, content: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("greeg-query-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, content).unwrap();
        p
    }

    fn run_process(o: &Options, path: &Path) -> Option<FileResult> {
        let matcher = build_matcher(o).unwrap();
        let acc = StatsAcc::default();
        let cx = Ctx {
            o,
            matcher: &matcher,
            stats: &acc,
            classify: true,
            filter_kinds: true,
            refill: false,
        };
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .multi_line(o.multiline)
            .bom_sniffing(false);
        let mut searcher = sb.build();
        let mut buf = Vec::new();
        process_file(
            &cx,
            path,
            path.file_name().unwrap().as_encoded_bytes().to_vec(),
            None,
            &mut searcher,
            &mut buf,
            None,
        )
    }

    /// `-c` counts every matched line but keeps one, not each line's text:
    /// a million-hit count no longer holds a million hits.
    #[test]
    fn count_mode_counts_without_keeping_lines() {
        let mut src = Vec::new();
        for _ in 0..5000 {
            src.extend_from_slice(b"    spawn(); spawn();\n");
        }
        src.extend_from_slice(b"pub fn spawn() {}\n");
        let p = tmp_file("count.rs", &src);
        let mut o = opts("spawn");
        o.mode = Mode::Count;
        o.budget = 0;
        let f = run_process(&o, &p).unwrap();
        assert_eq!(f.total, 5001);
        assert_eq!(f.hits.len(), 1);
        // with --kind, the count is still of the kind's lines
        o.kinds = vec![HitKind::Def];
        let f = run_process(&o, &p).unwrap();
        assert_eq!((f.total, f.total_unfiltered, f.hits.len()), (1, 5001, 1));
    }

    #[test]
    fn kind_filter_totals_are_consistent() {
        let mut src = Vec::new();
        for _ in 0..70 {
            src.extend_from_slice(b"    spawn();\n");
        }
        src.extend_from_slice(b"pub fn spawn() {}\n");
        let p = tmp_file("kinds.rs", &src);
        let mut o = opts("spawn");
        o.kinds = vec![HitKind::Def];
        let f = run_process(&o, &p).unwrap();
        assert_eq!(f.total, 1);
        assert_eq!(f.total_unfiltered, 71);
        assert_eq!(f.hits.len(), 1);
        assert_eq!(f.hits[0].kind, HitKind::Def);
        assert_eq!(f.hits[0].line, 71);
        assert!(
            (f.hits[0].score - 1.0 * 0.8 * 1.3).abs() < 1e-5,
            "exact definitions get 1.3x"
        );
        let o = opts("spawn");
        let f = run_process(&o, &p).unwrap();
        assert_eq!(f.total, 71);
        assert_eq!(f.hits.len(), 65);
    }

    #[test]
    fn bom_is_not_part_of_the_first_line() {
        let p = tmp_file("bom.rs", b"\xEF\xBB\xBFfoo bar\nfoo\n");
        let o = opts("^foo");
        let f = run_process(&o, &p).unwrap();
        assert_eq!(f.total, 2);
        assert_eq!(f.hits[0].line, 1);
        assert_eq!(&*f.hits[0].raw, b"foo bar");
        assert_eq!(f.hits[0].column(), 0);
        assert_eq!(f.hits[0].line_start, 3);
    }

    #[test]
    fn nul_after_8k_counts_as_binary() {
        let mut src = vec![b'a'; 9000];
        src.extend_from_slice(b"\nfoo\n\0\n");
        let p = tmp_file("bin.txt", &src);
        let o = opts("foo");
        let matcher = build_matcher(&o).unwrap();
        let acc = StatsAcc::default();
        let cx = Ctx {
            o: &o,
            matcher: &matcher,
            stats: &acc,
            classify: false,
            filter_kinds: true,
            refill: false,
        };
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .bom_sniffing(false);
        let mut searcher = sb.build();
        let mut buf = Vec::new();
        assert!(
            process_file(
                &cx,
                &p,
                "bin.txt".into(),
                None,
                &mut searcher,
                &mut buf,
                None
            )
            .is_none()
        );
        assert_eq!(acc.binary.load(Relaxed), 1);
    }

    /// `process_file` on `p` with `o`, returning its result, stats and buffer.
    fn process_with_stats(o: &Options, p: &Path) -> (Option<FileResult>, StatsAcc, Vec<u8>) {
        let matcher = build_matcher(o).unwrap();
        let acc = StatsAcc::default();
        let mut buf = Vec::new();
        let res = {
            let cx = Ctx {
                o,
                matcher: &matcher,
                stats: &acc,
                classify: false,
                filter_kinds: true,
                refill: false,
            };
            let mut sb = SearcherBuilder::new();
            sb.line_number(true)
                .binary_detection(BinaryDetection::quit(0))
                .bom_sniffing(false);
            let mut searcher = sb.build();
            let name = p.file_name().unwrap().as_encoded_bytes().to_vec();
            process_file(&cx, p, name, None, &mut searcher, &mut buf, None)
        };
        (res, acc, buf)
    }

    #[test]
    fn binary_first_block_stops_the_read_without_a_size_limit() {
        let mut src = vec![0u8];
        src.resize(1 + (1 << 20), b'a');
        let p = tmp_file("bin-head.img", &src);
        let mut o = opts("a");
        o.max_filesize = u64::MAX;
        let (res, acc, buf) = process_with_stats(&o, &p);
        assert!(res.is_none());
        assert_eq!(acc.binary.load(Relaxed), 1);
        assert!(
            buf.len() <= BINARY_PROBE + 3,
            "read {} bytes of a binary file",
            buf.len()
        );
    }

    #[test]
    fn binary_file_over_the_limit_counts_as_huge() {
        let mut src = vec![0u8];
        src.resize(2048, b'a');
        let p = tmp_file("bin-huge.img", &src);
        let mut o = opts("a");
        o.max_filesize = 1024;
        let (res, acc, _) = process_with_stats(&o, &p);
        assert!(res.is_none());
        assert_eq!(acc.huge.load(Relaxed), 1);
        assert_eq!(acc.binary.load(Relaxed), 0);
    }

    #[test]
    fn binary_file_over_a_limit_past_the_first_block_counts_as_huge() {
        let mut src = vec![0u8];
        src.resize(4 * BINARY_PROBE, b'a');
        let p = tmp_file("bin-huge-past-probe.img", &src);
        let mut o = opts("a");
        o.max_filesize = 2 * BINARY_PROBE as u64;
        let (res, acc, buf) = process_with_stats(&o, &p);
        assert!(res.is_none());
        assert_eq!(acc.huge.load(Relaxed), 1, "binary file over the limit");
        assert_eq!(acc.binary.load(Relaxed), 0);
        assert!(
            buf.len() <= BINARY_PROBE + 3,
            "read {} bytes of a binary file",
            buf.len()
        );
    }

    #[test]
    fn text_match_after_the_first_block_is_found() {
        let mut src = vec![b'a'; BINARY_PROBE + 100];
        src.extend_from_slice(b"\nneedle\n");
        let p = tmp_file("long.txt", &src);
        let mut o = opts("needle");
        o.max_filesize = u64::MAX;
        let (res, acc, buf) = process_with_stats(&o, &p);
        let f = res.unwrap();
        assert_eq!(f.total, 1);
        assert_eq!(f.hits[0].line, 2);
        assert_eq!(buf.len(), src.len());
        assert_eq!(acc.binary.load(Relaxed), 0);
    }

    #[test]
    fn multiline_hits_survive_process_file() {
        let p = tmp_file("ml.kt", b"call.respond(\n    x)\nfoo\n");
        let mut o = opts(r"respond\(\n");
        o.multiline = true;
        let f = run_process(&o, &p).unwrap();
        assert_eq!(f.total, 1);
        assert_eq!(f.hits[0].line, 1);
        assert_eq!(&*f.hits[0].raw, b"call.respond(");
        assert_eq!(f.hits[0].kind, HitKind::Call);
    }

    #[test]
    fn mock_paths_are_demoted() {
        assert!(is_mock_path("tokio/src/fs/mocks.rs"));
        assert!(is_mock_path("src/__mocks__/fs.ts"));
        assert!(is_mock_path("lib/stubs/client.py"));
        assert!(is_mock_path("test/Fakes/FakeClock.kt"));
        assert!(!is_mock_path("src/mockingbird.rs"));
        assert!(!is_mock_path("src/runtime/task/join.rs"));
        assert_eq!(
            loc_weight(FileFlags::default(), "tokio/src/fs/mocks.rs", false),
            0.45
        );
        assert_eq!(
            loc_weight(FileFlags::default(), "tokio/src/fs/mocks.rs", true),
            1.0
        );
    }

    #[test]
    fn glob_paths_become_globs() {
        let mut o = opts("x");
        o.paths = vec![PathBuf::from("django/db/**"), PathBuf::from(".")];
        let n = normalize_paths(&o).unwrap();
        assert_eq!(n.globs, vec!["django/db/**".to_string()]);
        assert_eq!(n.paths, vec![PathBuf::from(".")]);
        assert!(normalize_paths(&opts("x")).is_none());
    }

    #[test]
    fn source_lines() {
        let s = Source::new(b"a\nbb\r\nccc".to_vec());
        assert_eq!(s.line_count(), 3);
        assert_eq!(s.line(1), Some(&b"a"[..]));
        assert_eq!(s.line(2), Some(&b"bb"[..]));
        assert_eq!(s.line(3), Some(&b"ccc"[..]));
        assert_eq!(s.line(4), None);
        assert_eq!(s.line_of(0), 1);
        assert_eq!(s.line_of(2), 2);
        assert_eq!(s.line_of(6), 3);
        assert_eq!(s.lines(2, 9).1.len(), 2);
        assert_eq!(s.end_line(0, 6), 2);
        assert_eq!(s.end_line(2, 9), 3);
    }

    /// (snippet, match, expected kind); the match is the first occurrence of `m`.
    fn check_table(lang: Lang, table: &[(&str, &str, HitKind)]) {
        let mut bad = Vec::new();
        for (line, m, want) in table {
            let ms = line.find(m).expect("match in snippet");
            let me = ms + m.len();
            let got =
                ScanKinds::new(lang, line.as_bytes(), line.len()).kind(ms as u32, me as u32, 0);
            if got != *want {
                bad.push(format!(
                    "{lang:?} {line:?} match {m:?}: got {got:?}, want {want:?}"
                ));
            }
        }
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn byte_rules_rust() {
        use HitKind::*;
        check_table(
            Lang::Rust,
            &[
                ("let mut count = 0;", "count", Ident),
                ("let x = &count;", "count", Ident),
                ("let m = a & b;", "b", Ident),
                ("match state {", "state", Ident),
                ("for x in items {", "items", Ident),
                ("while running {", "running", Ident),
                ("if ready {", "ready", Ident),
                ("if let Some(x) = self.next {", "next", Member),
                ("return Config { a: 1 };", "Config", Call),
                ("let c = Config { a: 1 };", "Config", Call),
                ("foo(Config { a: 1 })", "Config", Call),
                ("fn f(x: &Semaphore) -> Handle {", "Semaphore", Type),
                ("fn f(x: &Semaphore) -> Handle {", "Handle", Type),
                ("fn f(x: &'a mut Semaphore)", "Semaphore", Type),
                ("let s: Arc<Semaphore> = x;", "Semaphore", Type),
                ("impl Future for JoinHandle<T> {", "Future", Type),
                ("fn f(x: T) -> JoinHandle<T> {", "JoinHandle", Type),
                ("let v: Vec<u8> = Vec::new();", "new", Call),
                ("Semaphore::new(1)", "Semaphore", Type),
                ("let x = self.sem.acquire();", "sem", Member),
                ("if i<n {", "n", Ident),
                ("Box<dyn Error>", "Error", Type),
                ("x as usize", "usize", Type),
                ("use crate::sync::Semaphore;", "Semaphore", Import),
                ("pub struct Semaphore {", "Semaphore", Def),
                ("// a Semaphore", "Semaphore", Comment),
                ("let x = *const Foo;", "Foo", Ident),
                ("fn f(p: *const Foo)", "Foo", Type),
            ],
        );
    }

    #[test]
    fn byte_rules_kotlin() {
        use HitKind::*;
        check_table(
            Lang::Kotlin,
            &[
                ("class Foo : Bar {", "Bar", Type),
                ("class Foo(val x: Int) : Bar, Baz {", "Baz", Type),
                (
                    "fun f(call: ApplicationCall): Response {",
                    "ApplicationCall",
                    Type,
                ),
                ("fun f(call: ApplicationCall): Response {", "Response", Type),
                ("val x = Foo {", "Foo", Call),
                ("launch {", "launch", Call),
                ("list.forEach {", "forEach", Call),
                ("call.respond(x)", "respond", Call),
                ("call.respond(x)", "call", Ident),
                ("val client = HttpClient(CIO)", "HttpClient", Call),
                ("if (x is Foo) {", "Foo", Type),
                ("val y = x as Foo", "Foo", Type),
                ("when (state) {", "state", Ident),
                ("for (item in items) {", "items", Ident),
                ("val m: Map<String, Foo> = mapOf()", "Foo", Type),
                ("object : Runnable {", "Runnable", Type),
                (
                    "import io.ktor.server.application.ApplicationCall",
                    "ApplicationCall",
                    Import,
                ),
                ("val x = config.host", "host", Member),
                ("else {", "else", Ident),
            ],
        );
    }

    #[test]
    fn byte_rules_typescript() {
        use HitKind::*;
        check_table(
            Lang::TypeScript,
            &[
                ("class Foo extends Bar implements Baz {", "Bar", Type),
                ("class Foo extends Bar implements Baz {", "Baz", Type),
                ("const x = { key: value };", "value", Ident),
                ("const x = { key: value };", "key", Member),
                (
                    "return { node: createSourceFile(x) };",
                    "createSourceFile",
                    Call,
                ),
                ("return { node: sourceFile };", "sourceFile", Ident),
                (
                    "function f(node: Node, flags: ParseFlags): SourceFile {",
                    "Node",
                    Type,
                ),
                (
                    "function f(node: Node, flags: ParseFlags): SourceFile {",
                    "ParseFlags",
                    Type,
                ),
                (
                    "function f(node: Node, flags: ParseFlags): SourceFile {",
                    "SourceFile",
                    Type,
                ),
                ("let x: Map<string, Node> = new Map();", "Node", Type),
                ("const s = new SourceFile(x);", "SourceFile", Call),
                ("if (x instanceof Node) {", "Node", Type),
                ("const y = x as Node;", "Node", Type),
                ("readonly kind: SyntaxKind;", "SyntaxKind", Type),
                ("readonly kind: SyntaxKind;", "kind", Member),
                ("node.parent = x;", "parent", Member),
                ("if (i<n) {", "n", Ident),
                ("for (const x of nodes) {", "nodes", Ident),
                ("import { Node } from './types';", "Node", Import),
                (
                    "export function createSourceFile(x) {",
                    "createSourceFile",
                    Def,
                ),
                ("foo<T>(x)", "foo", Call),
                ("const t = typeof node;", "node", Type),
            ],
        );
    }

    #[test]
    fn byte_rules_javascript() {
        use HitKind::*;
        check_table(
            Lang::JavaScript,
            &[
                ("const x = { key: value };", "value", Ident),
                ("const x = { key: value };", "key", Member),
                ("class Foo extends Bar {", "Bar", Type),
                ("const s = new Server(x);", "Server", Call),
                ("if (x instanceof Node) {", "Node", Type),
                ("const t = typeof node;", "node", Ident),
                ("node.parent = x;", "parent", Member),
                ("return render(x);", "render", Call),
                ("return value;", "value", Ident),
                ("for (const x of nodes) {", "nodes", Ident),
                ("const { a, b } = props;", "props", Ident),
                ("case Foo:", "Foo", Ident),
                ("module.exports = { handler: handler };", "handler", Member),
                ("const fs = require('fs');", "require", Import),
            ],
        );
    }

    #[test]
    fn byte_rules_python() {
        use HitKind::*;
        check_table(
            Lang::Python,
            &[
                ("class Foo(Base):", "Base", Type),
                ("class Foo(Base, Mixin):", "Mixin", Type),
                (
                    "def get(self, request: HttpRequest) -> HttpResponse:",
                    "HttpRequest",
                    Type,
                ),
                (
                    "def get(self, request: HttpRequest) -> HttpResponse:",
                    "HttpResponse",
                    Type,
                ),
                ("x = {'key': value}", "value", Ident),
                ("x = {\"key\": Value}", "Value", Ident),
                ("x: Optional[Model] = None", "Optional", Type),
                ("x: Optional[Model] = None", "Model", Type),
                ("items: list[Item] = []", "Item", Type),
                ("qs = self.get_queryset()", "get_queryset", Call),
                ("qs = self.queryset", "queryset", Member),
                ("if x in items:", "items", Ident),
                ("for item in items:", "items", Ident),
                ("return HttpResponse(x)", "HttpResponse", Call),
                ("return response", "response", Ident),
                ("except ValueError:", "ValueError", Type),
                ("except (ValueError, TypeError):", "TypeError", Type),
                ("from django.db import models", "models", Import),
                ("def get_queryset(self):", "get_queryset", Def),
                ("if x is None:", "None", Ident),
                ("with open(f) as fh:", "fh", Ident),
                ("lambda x: x + 1", "x", Ident),
            ],
        );
    }

    /// A tree with `src/lib.rs` and 60 more files, indexed (enough files
    /// that one added file stays below the inline-apply threshold) and
    /// checked once, so the next check finds nothing changed.
    fn indexed_tree(name: &str) -> (PathBuf, Options) {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn helper_alpha() {}\n").unwrap();
        for i in 0..60 {
            std::fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let o = Options {
            root,
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: greeg_index::fresh::Mode::Auto,
            matching: MatchingPolicy::Discover,
            ..Default::default()
        };
        // directories written with the build can read as touched until a query records them
        indexed::open_fresh(&o, 1).unwrap().expect("index opened");
        (base, o)
    }

    fn scan_dir_with(name: &str, file: &str) -> Options {
        let root = std::env::temp_dir().join(format!("greeg-query-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("ok.txt"), "needle\n").unwrap();
        fs::write(root.join(file), "needle\n").unwrap();
        Options {
            pattern: "needle".into(),
            root: root.clone(),
            paths: vec![root],
            use_index: false,
            ..Default::default()
        }
    }

    /// A directory holding `big.txt` of 200,000 `x` lines, and options
    /// searching it for `x` without a budget.
    fn big_parts_tree(name: &str) -> Options {
        let root = std::env::temp_dir().join(format!("greeg-query-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let text: String = (0..200_000).map(|_| "x\n").collect();
        fs::write(root.join("big.txt"), text).unwrap();
        Options {
            pattern: "x".into(),
            root: root.clone(),
            paths: vec![root],
            use_index: false,
            budget: 0,
            ..Default::default()
        }
    }

    #[test]
    fn an_unbudgeted_file_is_handed_over_in_bounded_parts() {
        let o = Options {
            count_parts: true,
            ..big_parts_tree("parts")
        };
        let root = o.root.clone();
        let mut parts: Vec<(usize, Vec<u32>, Part)> = Vec::new();
        let r = scan_streamed_exact(&o, &mut |f, part| {
            parts.push((f.hits.len(), f.hits.iter().map(|h| h.line).collect(), part));
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(parts.iter().all(|(n, ..)| *n <= PART_LINES));
        let lines: Vec<u32> = parts
            .iter()
            .flat_map(|(_, l, _)| l.iter().copied())
            .collect();
        assert_eq!(lines, (1..=200_000).collect::<Vec<u32>>());
        assert_eq!((r.stats.files_matched, r.stats.total_hits), (1, 200_000));
        assert!(parts[0].2.first && parts.last().unwrap().2.last);
        assert!(parts.iter().all(|(.., p)| p.file_total == 200_000));
        assert!(r.stats.max_held > 0 && r.stats.max_held <= PART_LINES);
    }

    #[test]
    fn a_split_file_is_not_counted_again_unless_asked() {
        let o = big_parts_tree("parts-uncounted");
        let mut parts: Vec<Part> = Vec::new();
        let r = scan_streamed_exact(&o, &mut |_, part| {
            parts.push(part);
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&o.root);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.file_total == 0));
        assert_eq!((r.stats.files_matched, r.stats.total_hits), (1, 200_000));
    }

    #[test]
    fn running_out_of_descriptors_fails_the_scan() {
        let o = scan_dir_with("emfile", "emfile-read.txt");
        let e = scan(&o).unwrap_err().to_string();
        assert!(e.contains("emfile-read.txt"), "{e}");
        assert!(e.contains("open files (EMFILE)"), "{e}");
        let _ = fs::remove_dir_all(&o.root);
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_counted_and_the_scan_goes_on() {
        let o = scan_dir_with("eacces", "eacces-read.txt");
        let r = scan(&o).unwrap();
        assert_eq!(r.stats.unreadable.len(), 1);
        assert_eq!(r.stats.unreadable[0].rel, b"eacces-read.txt");
        assert_eq!(r.stats.files_matched, 1);
        let _ = fs::remove_dir_all(&o.root);
    }

    #[test]
    fn a_relaxed_search_checks_the_tree_once() {
        let (base, o) = indexed_tree("ladder-once");
        let o = Options {
            pattern: "helper_alpah".into(),
            word: true,
            ..o
        };
        let before = indexed::CHECKS.with(|c| c.get());
        let r = scan(&o).unwrap();
        let checks = indexed::CHECKS.with(|c| c.get()) - before;
        assert!(
            matches!(r.rung, Rung::SplitTokens(_) | Rung::Fuzzy(_)),
            "{:?}",
            r.rung
        );
        assert!(r.stats.total_hits > 0);
        assert_eq!(checks, 1);
        assert_eq!(r.stats.fresh_method, "stat");
        assert_ne!(r.stats.source, "scan");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_relaxed_search_checks_again_when_the_first_check_deferred_changes() {
        let (base, o) = indexed_tree("ladder-deferred");
        std::fs::write(o.root.join("src/late.rs"), "fn Zeta_Late() {}\n").unwrap();
        let o = Options {
            pattern: "zeta_late".into(),
            case_insensitive: false,
            smart_case: false,
            ..o
        };
        let r = scan(&o).unwrap();
        assert_eq!(r.rung, Rung::CaseInsensitive);
        assert!(r.files.iter().any(|f| f.rel == b"src/late.rs"));
        // the rung ran its own check, which found the file the index lacks
        assert!(r.stats.fresh_changed > 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_relaxed_search_checks_again_when_the_first_check_deferred_a_hidden_file() {
        let (base, o) = indexed_tree("ladder-hidden");
        std::fs::write(o.root.join("src/.late.rs"), "fn Hidden_Late() {}\n").unwrap();
        let o = Options {
            pattern: "hidden_late".into(),
            hidden: true,
            case_insensitive: false,
            smart_case: false,
            ..o
        };

        let r = scan(&o).unwrap();

        assert!(
            r.files.iter().any(|f| f.rel == b"src/.late.rs"),
            "the hidden file added after the build is missing: rung {:?}, files {:?}",
            r.rung,
            r.files
                .iter()
                .map(|f| String::from_utf8_lossy(&f.rel))
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
