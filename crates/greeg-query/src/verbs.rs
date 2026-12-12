//! Symbol verbs: `def`, `refs`, `callers`, `impls`,
//! `outline`, `map`, `impact`. Each verb returns plain data; rendering lives
//! in the CLI. All verbs work without an index (slower, via scan mode) except
//! `map`, which needs the symbol table.

use crate::indexed::{self, defs_of};
use crate::outcome::{NoGrammar, Outcome};
use crate::select::Selection;
use crate::{DefSummary, HitKind, Mode, Options, Rung, ScanResult, scan};
use anyhow::{Context, Result, bail};
use greeg_index::Index;
use greeg_index::index::SymId;
use greeg_index::symtab::{kind_from_code, kind_weight};
use greeg_index::tree::Tree;
use greeg_lang::sym::{SYM_EXPORTED, SYM_HAS_DOC, SYM_OBJ_MEMBER, SYM_TEST};
use greeg_lang::{DefKind, FileFlags, Lang};
use std::collections::BTreeMap;
use std::time::Instant;

/// One definition, fully described for output.
#[derive(Clone, Debug)]
pub struct DefEntry {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub line: u32,
    pub kind: DefKind,
    pub name: String,
    /// Enclosing chain, outermost first, excluding the symbol itself.
    pub chain: Vec<(DefKind, String)>,
    pub signature: String,
    pub doc: Option<String>,
    pub flags: u8,
    pub file_flags: FileFlags,
    pub supers: Vec<String>,
    pub score: f32,
    /// Reachability from the origin (1.0 direct import … 0.4 unrelated).
    pub reach: f32,
    /// What `score` multiplies, when the index ranked the definition.
    pub terms: Option<ScoreTerms>,
    pub start: u32,
    pub end: u32,
    pub file_id: Option<u32>,
    /// The file itself is the module (`sleep.rs`, `pkg/__init__.py`), line 1.
    pub file_module: bool,
}

#[derive(Debug, Default)]
pub struct DefResult {
    pub name: String,
    pub entries: Vec<DefEntry>,
    pub total: usize,
    pub source: &'static str,
    pub rung: Rung,
    pub elapsed_ms: f64,
    pub fresh: &'static str,
    /// Names suggested by the ladder when nothing matched exactly.
    pub suggestions: Vec<String>,
    /// Selected files over `--max-filesize` that no definition rule read.
    pub skipped_huge: usize,
    /// Selected files that no definition rule could read.
    pub skipped_unreadable: usize,
}

/// The live, selected files the index flagged `HUGE` (it holds no symbols for
/// them): those within `--max-filesize`, which the caller reads, and the count
/// above it, known from the record's size without a read.
fn huge_files(idx: &Index, sel: &Selection, o: &Options) -> (Vec<Vec<u8>>, usize) {
    let (mut within, mut over) = (Vec::new(), 0);
    for (_, seg) in idx.segments() {
        for id in seg.huge() {
            if !idx.is_live(id) || !selected(idx, sel, id) {
                continue;
            }
            let (Some(rec), Some(rel)) = (idx.rec(id), idx.path(id)) else {
                continue;
            };
            if rec.size > o.max_filesize {
                over += 1;
            } else {
                within.push(rel.to_vec());
            }
        }
    }
    (within, over)
}

fn loc_w(flags: FileFlags, rel: &[u8], all: bool) -> f32 {
    crate::loc_weight(flags, &greeg_index::rel::display(rel), all)
}

use greeg_index::rel::{as_path, parent as dir_of};

/// Import reachability: 1.0 direct, 0.8 within two hops,
/// 0.6 same directory, 0.4 otherwise. `origins` are file ids.
pub fn reach(idx: &Index, origins: &[u32], target: u32) -> f32 {
    if origins.is_empty() {
        return 0.6;
    }
    let trel = idx.path(target).unwrap_or_default();
    let target = idx.latest(target);
    let mut best = 0.4f32;
    for &o in origins {
        if o == target {
            return 1.0;
        }
        // edges follow edits: an edited origin or target keeps its imports
        let out = idx.out_edges(o);
        if out.contains(&target) {
            return 1.0;
        }
        for &mid in out.iter().take(64) {
            if idx.out_edges(mid).contains(&target) {
                best = best.max(0.8);
                break;
            }
        }
        // reverse direction: the target imports the origin (siblings that share code)
        if best < 0.8 && idx.in_edges(o).contains(&target) {
            best = best.max(0.8);
        }
        if dir_of(idx.path(o).unwrap_or_default()) == dir_of(trel) {
            best = best.max(0.6);
        }
    }
    best
}

/// Origin file ids for `--from` or the session focus.
pub fn origin_ids(idx: &Index, from: &[String]) -> Vec<u32> {
    let mut ids = Vec::new();
    if from.is_empty() {
        return ids;
    }
    // session focus holds `greeg_index::rel::key` forms
    for (id, rel, _) in idx.live_files() {
        let key = greeg_index::rel::key(rel);
        if from.iter().any(|f| f.trim_start_matches("./") == key) {
            ids.push(id);
        }
    }
    ids
}

/// Kind weight of a file module in `def` (`symtab::kind_weight` covers
/// symbols): below every symbol kind, so the file is the answer only when
/// nothing declares the name (scip-python and scip-typescript do not count a
/// module file as a definition; rust-analyzer does).
const FILE_MODULE_W: f32 = 0.3;

/// Signature and doc of a file module: the language's module keyword plus the
/// name, and the first line of a leading `//!` / `/*!` / `/**` comment or
/// module docstring.
fn module_signature_and_doc(src: &[u8], lang: Lang, name: &str) -> (String, Option<String>) {
    let kw = match lang {
        Lang::Rust => "mod",
        Lang::Kotlin => "file",
        _ => "module",
    };
    let mut doc = None;
    for line in src.split(|&b| b == b'\n').take(3) {
        let t = line.trim_ascii();
        if t.is_empty() || t.starts_with(b"#!") || t.starts_with(b"#![") || t.starts_with(b"# -*-")
        {
            continue;
        }
        let body = if let Some(r) = t.strip_prefix(b"//!") {
            r
        } else if let Some(r) = t.strip_prefix(b"/*!").or_else(|| t.strip_prefix(b"/**")) {
            r.split(|&b| b == b'*').next().unwrap_or(b"")
        } else if let Some(r) = t.strip_prefix(b"\"\"\"").or_else(|| t.strip_prefix(b"'''")) {
            r.split(|&b| b == b'"' || b == b'\'').next().unwrap_or(b"")
        } else {
            break;
        };
        let s = String::from_utf8_lossy(body.trim_ascii()).to_string();
        if !s.is_empty() {
            let cut: String = s.chars().take(120).collect();
            doc = Some(cut);
        }
        break;
    }
    (format!("{kw} {name}"), doc)
}

/// Signature line and doc first line for a definition at `start` in `src`.
fn signature_and_doc(
    idx: Option<(&Index, u32)>,
    src: &[u8],
    start: u32,
    flags: u8,
    lang: Lang,
) -> (String, Option<String>) {
    let s = start as usize;
    let le = memchr::memchr(b'\n', &src[s.min(src.len())..])
        .map(|k| s + k)
        .unwrap_or(src.len());
    let sig = String::from_utf8_lossy(src[s..le].trim_ascii()).to_string();
    let sig = if sig.len() > 200 {
        format!(
            "{}…",
            &sig[..sig.char_indices().nth(197).map(|(i, _)| i).unwrap_or(197)]
        )
    } else {
        sig
    };
    if flags & SYM_HAS_DOC == 0 {
        return (sig, None);
    }
    let doc_span = idx.and_then(|(idx, id)| {
        // comment right before the definition, or a Python docstring right after
        let mut probe = start.saturating_sub(1);
        let mut n = 0;
        while probe > 0 && n < 200 {
            if let Some((k, a, b)) = idx.noncode_at(id, probe) {
                if k == 0 || k == 2 {
                    // walk back over a block of consecutive line comments (`///` per line)
                    let (mut fa, fb) = (a, b);
                    let mut p = a;
                    while p > 0 {
                        let q = p - 1;
                        let c = src[q as usize];
                        if c == b'\n' || c == b' ' || c == b'\t' || c == b'\r' {
                            p = q;
                            continue;
                        }
                        match idx.noncode_at(id, q) {
                            Some((k2, a2, _))
                                if (k2 == 0 || k2 == 2)
                                    && src[q as usize..p as usize]
                                        .iter()
                                        .filter(|&&x| x == b'\n')
                                        .count()
                                        <= 1 =>
                            {
                                fa = a2;
                                p = a2;
                            }
                            _ => break,
                        }
                    }
                    return Some((fa, fb));
                }
                break;
            }
            let c = src[probe as usize];
            if !(c.is_ascii_whitespace()
                || c == b'#'
                || c == b'@'
                || c == b'['
                || c == b']'
                || c.is_ascii_alphanumeric()
                || c == b'_'
                || c == b'('
                || c == b')'
                || c == b'.'
                || c == b'='
                || c == b'"'
                || c == b',')
            {
                break;
            }
            probe -= 1;
            n += 1;
        }
        if lang == Lang::Python {
            let body = &src[s..src.len().min(s + 4096)];
            if let Some(q) =
                memchr::memmem::find(body, b"\"\"\"").or_else(|| memchr::memmem::find(body, b"'''"))
            {
                let a = s + q;
                if let Some((2, x, y)) = idx.noncode_at(id, a as u32) {
                    return Some((x, y));
                }
            }
        }
        None
    });
    let doc = doc_span.map(|(a, b)| doc_first_line(&src[a as usize..b as usize]));
    (sig, doc.filter(|d| !d.is_empty()))
}

fn doc_first_line(t: &[u8]) -> String {
    for line in t.split(|&b| b == b'\n') {
        let l = String::from_utf8_lossy(line);
        let l = l
            .trim()
            .trim_start_matches("/**")
            .trim_start_matches("/*!")
            .trim_start_matches("///")
            .trim_start_matches("//!")
            .trim_start_matches("/*")
            .trim_start_matches('*')
            .trim_start_matches('#')
            .trim_start_matches("\"\"\"")
            .trim_start_matches("'''")
            .trim_start_matches("r\"\"\"")
            .trim()
            .trim_end_matches("*/")
            .trim_end_matches("\"\"\"")
            .trim_end_matches("'''")
            .trim();
        if !l.is_empty() {
            return l.chars().take(120).collect();
        }
    }
    String::new()
}

/// Implementations kept (and extras, a fifth of it) under a budget.
const DESCRIBED_IMPLS: usize = 200;

/// Definitions ranked on metadata before any is described (read for its
/// signature); `--budget 0` describes them all.
const DESCRIBED_DEFS: usize = 256;

/// The factors of a definition's ranking score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScoreTerms {
    pub kind: f32,
    /// 1.0 exported, 0.85 not.
    pub exported: f32,
    /// 0.6 an object-literal member, 0.7 inside a function, 1.0 otherwise.
    pub nested: f32,
    /// Tests, mocks, vendored and generated files rank lower.
    pub location: f32,
    /// `0.6 + 0.4 × PageRank` of the file.
    pub rank: f32,
    pub reach: f32,
}

impl ScoreTerms {
    pub fn score(&self) -> f32 {
        self.kind * self.exported * self.nested * self.location * self.rank * self.reach
    }
}

/// A definition's ranking terms, from the index alone.
fn def_score(idx: &Index, s: SymId, fid: u32, rel: &[u8], all: bool, reach: f32) -> ScoreTerms {
    let Some(r) = idx.sym(s) else {
        return ScoreTerms {
            kind: 0.0,
            exported: 0.0,
            nested: 0.0,
            location: 0.0,
            rank: 0.0,
            reach,
        };
    };
    let fflags = FileFlags(idx.rec(fid).map(|r| r.flags).unwrap_or(0));
    let exported = if r.flags & SYM_EXPORTED != 0 {
        1.0
    } else {
        0.85
    };
    // a declaration inside a function body is a closure, not the
    // definition an agent asks for when a top-level one exists
    let nested = if r.flags & SYM_OBJ_MEMBER != 0 {
        // an object-literal member: usually an implementation of a typed member
        0.6
    } else if idx
        .sym_parent(s)
        .and_then(|p| idx.sym(p))
        .is_some_and(|p| matches!(kind_from_code(p.kind), DefKind::Function | DefKind::Method))
    {
        0.7
    } else {
        1.0
    };
    ScoreTerms {
        kind: kind_weight(r.kind),
        exported,
        nested,
        location: loc_w(fflags, rel, all),
        rank: 0.6 + 0.4 * idx.rank(fid),
        reach,
    }
}

/// Does the request select the indexed file `fid`?
fn selected(idx: &Index, sel: &Selection, fid: u32) -> bool {
    idx.rec(fid)
        .is_some_and(|r| sel.selects(idx.path(fid).unwrap_or_default(), FileFlags(r.flags)))
}

fn kind_filter_ok(kinds: &[HitKind], _k: DefKind) -> bool {
    kinds.is_empty() || kinds.contains(&HitKind::Def)
}

fn case_variant_names(idx: &Index, name: &str) -> Vec<String> {
    let Some(first) = name.chars().next() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (_, seg) in idx.segments() {
        if let Some(sv) = seg.symbols() {
            for prefix in [first.to_ascii_lowercase(), first.to_ascii_uppercase()] {
                for nid in sv.prefix_range(&prefix.to_string()) {
                    let candidate = sv.name(nid);
                    if candidate.eq_ignore_ascii_case(name) && !names.iter().any(|n| n == candidate)
                    {
                        names.push(candidate.to_string());
                    }
                }
            }
        }
    }
    names
}

/// The files holding `name` that have no grammar, from a word-bounded search
/// of every kind: no definition or call is ever classified in them.
pub fn no_grammar_matches(o: &Options, name: &str) -> Result<Option<NoGrammar>> {
    let mut so = o.clone();
    so.use_index &= !o.hidden;
    so.pattern = name.to_string();
    so.fixed_strings = true;
    so.word = true;
    so.kinds = Vec::new();
    so.matching = crate::MatchingPolicy::Exact;
    so.mode = Mode::Files;
    so.budget = 0;
    Ok(NoGrammar::of(&scan(&so)?.files))
}

/// `greeg def NAME`.
pub fn def(
    o: &Options,
    name: &str,
    from: &[String],
    want_kind: Option<DefKind>,
) -> Result<DefResult> {
    let t0 = Instant::now();
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    let mut res = DefResult {
        name: name.to_string(),
        ..Default::default()
    };
    let sel = Selection::new(o, Vec::new())?;
    if o.use_index
        && let Some(op) = indexed::open_fresh(o, threads)?
        && op.idx.has_symbols()
        // Fall back for truncated Unicode names; retain existing symbol/module results.
        && (name.is_ascii()
            || !op.idx.lookup(name).is_empty()
            || !op.idx.module_files(name, 1).is_empty())
        && let Some(also) = sel.coverage(&op.idx, op.pending.as_ref(), false)
    {
        let idx = &op.idx;
        res.source = "index";
        res.fresh = op.fresh_method;
        let selected = |fid: u32| selected(idx, &sel, fid);
        let mut syms = idx.lookup(name);
        let fold_case =
            o.case_insensitive || (o.smart_case && !name.chars().any(|c| c.is_uppercase()));
        if fold_case {
            for candidate in case_variant_names(idx, name) {
                if candidate != name {
                    syms.extend(idx.lookup(&candidate));
                }
            }
        }
        syms.retain(|s| selected(idx.sym_file(*s)));
        // the file that is the module: listed after every symbol; an agent
        // wants to open it when nothing else declares the name
        let mut file_mods = idx.module_files(name, usize::MAX);
        file_mods.retain(|&f| selected(f));
        let mut rung = Rung::Exact;
        if syms.is_empty() && file_mods.is_empty() && o.matching == crate::MatchingPolicy::Discover
        {
            // ladder over names: case-insensitive, split tokens, fuzzy
            let mut alts = case_variant_names(idx, name);
            if !alts.is_empty() {
                rung = Rung::CaseInsensitive;
            } else {
                let toks = greeg_index::symtab::split_tokens(name);
                if toks.len() >= 2 {
                    alts = idx.names_with_tokens(&toks, 8);
                    if !alts.is_empty() {
                        rung = Rung::SplitTokens(alts.clone());
                    }
                }
                if alts.is_empty() {
                    let d = if name.len() < 8 { 1 } else { 2 };
                    alts = idx
                        .fuzzy_names(name, d, 8)
                        .into_iter()
                        .map(|(n, _)| n)
                        .collect();
                    if !alts.is_empty() {
                        rung = Rung::Fuzzy(alts.clone());
                    }
                }
            }
            for a in &alts {
                syms.extend(
                    idx.lookup(a)
                        .into_iter()
                        .filter(|s| selected(idx.sym_file(*s))),
                );
            }
            res.suggestions = alts;
        }
        res.rung = rung;
        if let Some(wk) = want_kind {
            syms.retain(|s| idx.sym(*s).is_some_and(|r| kind_from_code(r.kind) == wk));
            if wk != DefKind::Module {
                file_mods.clear();
            }
        }
        res.total = syms.len() + file_mods.len();
        let origins = origin_ids(idx, from);
        // rank every eligible definition on metadata, then describe the best
        // ones: all of them without a budget
        let mut ranked: Vec<(f32, SymId, &[u8], u32, ScoreTerms)> = syms
            .iter()
            .filter_map(|s| {
                let r = idx.sym(*s)?;
                let fid = idx.sym_file(*s);
                let rel = idx.path(fid).unwrap_or_default();
                let rch = reach(idx, &origins, fid);
                let terms = def_score(idx, *s, fid, rel, o.all, rch);
                Some((terms.score(), *s, rel, r.line, terms))
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.2.cmp(b.2))
                .then(a.3.cmp(&b.3))
        });
        if o.budget != 0 {
            ranked.truncate(DESCRIBED_DEFS);
        }
        let mut entries: Vec<DefEntry> = Vec::with_capacity(ranked.len() + file_mods.len());
        for &(score, s, rel, _, terms) in &ranked {
            let Some(r) = idx.sym(s) else { continue };
            let fid = idx.sym_file(s);
            let rec = idx.rec(fid).context("file record")?;
            let chain: Vec<(DefKind, String)> = idx
                .sym_chain(s)
                .into_iter()
                .map(|(k, n)| (kind_from_code(k), n.to_string()))
                .collect();
            let chain = chain[..chain.len().saturating_sub(1)].to_vec();
            entries.push(DefEntry {
                rel: rel.to_vec(),
                line: r.line,
                kind: kind_from_code(r.kind),
                name: idx.sym_name(s).to_string(),
                chain,
                signature: String::new(),
                doc: None,
                flags: r.flags,
                file_flags: FileFlags(rec.flags),
                supers: idx.sym_supers(s).iter().map(|s| s.to_string()).collect(),
                score,
                reach: terms.reach,
                terms: Some(terms),
                start: r.start,
                end: r.end,
                file_id: Some(fid),
                file_module: false,
            });
        }
        for &fid in &file_mods {
            let rec = idx.rec(fid).context("file record")?;
            let fflags = FileFlags(rec.flags);
            let rel = idx.path(fid).unwrap_or_default().to_vec();
            let rch = reach(idx, &origins, fid);
            let terms = ScoreTerms {
                kind: FILE_MODULE_W,
                exported: 1.0,
                nested: 1.0,
                location: loc_w(fflags, &rel, o.all),
                rank: 0.6 + 0.4 * idx.rank(fid),
                reach: rch,
            };
            let score = terms.score();
            entries.push(DefEntry {
                rel,
                line: 1,
                kind: DefKind::Module,
                name: name.to_string(),
                chain: Vec::new(),
                signature: String::new(),
                doc: None,
                flags: SYM_EXPORTED,
                file_flags: fflags,
                supers: Vec::new(),
                score,
                reach: rch,
                terms: Some(terms),
                start: 0,
                end: rec.size.min(u32::MAX as u64) as u32,
                file_id: Some(fid),
                file_module: true,
            });
        }
        // selected files the index skipped, or flagged huge and so left without
        // symbols: found by the scan's definition rules
        let (huge_within, huge_over) = huge_files(idx, &sel, o);
        res.skipped_huge = huge_over;
        let mut also = also;
        also.extend(huge_within);
        if !also.is_empty() {
            let mut so = o.clone();
            so.paths = also
                .iter()
                .map(|r| o.root.join(as_path(r)))
                .filter(|p| p.is_file())
                .collect();
            so.use_index = false;
            so.matching = crate::MatchingPolicy::Exact;
            if !so.paths.is_empty() {
                let (found, _, _, skipped) = scan_defs(&so, name, want_kind)?;
                res.skipped_huge += skipped.huge;
                res.skipped_unreadable += skipped.unreadable;
                res.total += found.len();
                entries.extend(found);
            }
        }
        entries.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.rel.cmp(&b.rel))
                .then(a.line.cmp(&b.line))
        });
        // impl blocks are secondary: keep at most three unless they are all there is
        if entries.iter().any(|e| e.kind != DefKind::Impl) {
            let mut n_impl = 0;
            entries.retain(|e| {
                if e.kind == DefKind::Impl {
                    n_impl += 1;
                    n_impl <= 3
                } else {
                    true
                }
            });
        }
        // signatures and docs for the entries that will be shown (bounded)
        let show = if o.budget == 0 {
            entries.len()
        } else {
            (o.budget / 40).clamp(3, 40)
        };
        let mut cache: BTreeMap<Vec<u8>, (Vec<u8>, bool)> = BTreeMap::new();
        let tree = Tree::open(&o.root).ok();
        let mut gone = vec![false; entries.len()];
        for (i, e) in entries.iter_mut().take(show).enumerate() {
            let (src, current) = cache
                .entry(e.rel.clone())
                .or_insert_with(|| indexed_text(tree.as_ref(), idx, e.file_id, &e.rel));
            if src.is_empty() && *current {
                continue;
            }
            // a module file that is gone or unreadable now
            if e.file_module && src.is_empty() {
                gone[i] = true;
                continue;
            }
            if e.file_module {
                let (sig, doc) =
                    module_signature_and_doc(src, Lang::from_path(as_path(&e.rel)), &e.name);
                e.signature = sig;
                e.doc = doc;
                continue;
            }
            // changed since the index described it: find the definition again
            let mut spans = e.file_id.map(|id| (idx, id));
            if !*current {
                match relocate(src, &e.rel, &e.name, e.kind, None, e.line) {
                    Some((start, end, line)) => (e.start, e.end, e.line) = (start, end, line),
                    None => {
                        gone[i] = true;
                        continue;
                    }
                }
                spans = None;
            }
            if e.start as usize >= src.len() {
                continue;
            }
            let (sig, doc) = signature_and_doc(
                spans,
                src,
                e.start,
                e.flags,
                Lang::from_path(as_path(&e.rel)),
            );
            e.signature = sig;
            e.doc = doc;
        }
        entries.truncate(show.max(1));
        let mut i = 0;
        entries.retain(|_| {
            i += 1;
            !gone[i - 1]
        });
        res.total = res
            .total
            .saturating_sub(gone.iter().filter(|&&g| g).count());
        res.entries = entries;
        res.elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        return Ok(res);
    }
    // scan fallback: definition hits by regex
    let (mut entries, rung, source, skipped) = scan_defs(o, name, want_kind)?;
    res.skipped_huge = skipped.huge;
    res.skipped_unreadable = skipped.unreadable;
    res.source = source;
    res.rung = rung;
    res.total = entries.len();
    entries.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.rel.cmp(&b.rel))
    });
    let show = if o.budget == 0 {
        entries.len()
    } else {
        (o.budget / 40).clamp(3, 40)
    };
    entries.truncate(show.max(1));
    res.entries = entries;
    res.elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    Ok(res)
}

/// Refine every file of `r`, largest first from a shared queue, so a big file
/// never starts last and no file is left with a placeholder kind.
fn refine_all_largest_first(r: &mut ScanResult, threads: usize) {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let t = Instant::now();
    let mut order: Vec<usize> = (0..r.files.len())
        .filter(|&i| !r.files[i].refined)
        .collect();
    order.sort_by_key(|&i| std::cmp::Reverse(r.files[i].searched));
    let slots: Vec<Mutex<&mut crate::FileResult>> = r.files.iter_mut().map(Mutex::new).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..threads.clamp(1, order.len().max(1)) {
            sc.spawn(|| {
                while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut f = slots[i].lock().unwrap_or_else(|e| e.into_inner());
                    crate::refine_file(&mut f);
                    // the hits keep their own text: free the source now, so
                    // refining every file never holds them all at once
                    f.src = None;
                }
            });
        }
    });
    drop(slots);
    r.stats.refine_ms += t.elapsed().as_secs_f64() * 1e3;
}

/// Files a scan did not read.
struct Skipped {
    /// Over `--max-filesize`.
    huge: usize,
    /// Could not be opened or read, or lie in a directory that could not be listed.
    unreadable: usize,
}

/// Definitions of `name` found by a scan, unsorted, with the rung and source
/// that answered, and the files it did not read. Files the index would extract
/// symbols from are parsed; the definition rules answer for the rest.
/// Used by the scan fallback and by indexed `def` for skipped or huge files.
fn scan_defs(
    o: &Options,
    name: &str,
    want_kind: Option<DefKind>,
) -> Result<(Vec<DefEntry>, Rung, &'static str, Skipped)> {
    let exact = scan_defs_pass(o, name, want_kind, crate::MatchingPolicy::Exact)?;
    if !exact.0.is_empty() || o.matching != crate::MatchingPolicy::Discover {
        return Ok(exact);
    }
    let relaxed = scan_defs_pass(o, name, want_kind, o.matching)?;
    if relaxed.1 == Rung::Exact {
        return Ok(exact);
    }
    Ok(relaxed)
}

/// Symbols of one file named as `accept` says, as `def` entries; `None` when
/// the index would not extract the file, so the definition rules answer for it.
fn extracted_defs(
    f: &mut crate::FileResult,
    accept: &dyn Fn(&str) -> bool,
    all: bool,
    want_kind: Option<DefKind>,
) -> Option<Vec<DefEntry>> {
    if !greeg_index::build::wants_symbols(&f.rel, f.flags.0) {
        return None;
    }
    let (rel, lang, file_flags, file_id) = (f.rel.clone(), f.lang, f.flags, f.file_id);
    let src = &f.source()?.bytes;
    if src.len() as u64 > greeg_index::build::MAX_FILE {
        return None;
    }
    let display = greeg_index::rel::display(&rel);
    let ex = greeg_lang::sym::extract(lang, greeg_lang::sym::is_tsx(&display), src);
    let mut out = Vec::new();
    for s in &ex.symbols {
        let sym_name = ex.name(s, src);
        if !accept(sym_name) || want_kind.is_some_and(|wk| wk != s.kind) {
            continue;
        }
        let (signature, doc) = signature_and_doc(None, src, s.start, s.flags, lang);
        out.push(DefEntry {
            file_module: false,
            rel: rel.clone(),
            line: s.line,
            kind: s.kind,
            name: sym_name.to_string(),
            chain: symbol_chain(&ex, src, s),
            signature,
            doc,
            flags: s.flags,
            file_flags,
            supers: vec![],
            score: kind_weight(greeg_index::symtab::kind_code(s.kind))
                * loc_w(file_flags, &rel, all),
            reach: 0.6,
            terms: None,
            start: s.start,
            end: s.end,
            file_id,
        });
    }
    Some(out)
}

/// One matching pass of [`scan_defs`] under `policy`.
fn scan_defs_pass(
    o: &Options,
    name: &str,
    want_kind: Option<DefKind>,
    policy: crate::MatchingPolicy,
) -> Result<(Vec<DefEntry>, Rung, &'static str, Skipped)> {
    let mut so = o.clone();
    // hidden files hold no symbols: the verbs scan for --hidden
    so.use_index &= !o.hidden;
    so.use_index &= name.is_ascii();
    so.pattern = name.to_string();
    so.fixed_strings = true;
    so.word = true;
    so.kinds = vec![HitKind::Def];
    so.mode = Mode::Content;
    so.matching = policy;
    so.budget = 0;
    let mut r = scan(&so)?;
    let rung = r.rung.clone();
    let fold_case = o.case_insensitive || (o.smart_case && !name.chars().any(|c| c.is_uppercase()));
    let mut entries = Vec::new();
    // files whose symbols answered, so their definition-rule hits are left out
    let mut extracted: std::collections::HashSet<Vec<u8>> = Default::default();
    // the extractor truncates names at a non-ASCII byte, so the rules answer for those
    let rung_for_extraction = if name.is_ascii() {
        &rung
    } else {
        &Rung::Ignored
    };
    match rung_for_extraction {
        Rung::Exact if policy == crate::MatchingPolicy::Exact => {
            // the symbol extractor knows names the rules do not: read every file holding the name
            let mut fo = so.clone();
            fo.kinds = Vec::new();
            fo.mode = Mode::Files;
            let accept = |n: &str| {
                if fold_case {
                    n.to_lowercase() == name.to_lowercase()
                } else {
                    n == name
                }
            };
            // like `refine`, parse at most 200 files; the rules answer for the rest
            for mut f in scan(&fo)?.files.into_iter().take(SCAN_DEF_PARSE_LIMIT) {
                if let Some(found) = extracted_defs(&mut f, &accept, o.all, want_kind)
                    && !found.is_empty()
                {
                    extracted.insert(f.rel.clone());
                    entries.extend(found);
                }
            }
        }
        Rung::CaseInsensitive => {
            let accept = |n: &str| n.to_lowercase() == name.to_lowercase();
            extract_hit_files(
                &mut r,
                &accept,
                o.all,
                want_kind,
                &mut extracted,
                &mut entries,
            );
        }
        Rung::SplitTokens(alts) | Rung::Fuzzy(alts) => {
            let accept = |n: &str| alts.iter().any(|a| a == n);
            extract_hit_files(
                &mut r,
                &accept,
                o.all,
                want_kind,
                &mut extracted,
                &mut entries,
            );
        }
        Rung::Exact | Rung::NoWord | Rung::Ignored => {}
    }
    let relaxed_extraction = matches!(
        rung_for_extraction,
        Rung::CaseInsensitive | Rung::SplitTokens(_) | Rung::Fuzzy(_)
    );
    let idxs: Vec<usize> = (0..r.files.len())
        .filter(|&i| !extracted.contains(&r.files[i].rel))
        .take(200)
        .collect();
    crate::refine(&mut r, &idxs);
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    refine_all_largest_first(&mut r, threads);
    let source = if r.stats.source == "index" {
        "index (phase 1)"
    } else {
        "scan"
    };
    for (i, f) in r.files.iter().enumerate() {
        if extracted.contains(&f.rel) {
            continue;
        }
        // past the parse limit on a relaxed rung, the query is not the source's spelling
        let name_as_matched = relaxed_extraction && i >= SCAN_DEF_PARSE_LIMIT;
        for h in &f.hits {
            if h.kind != HitKind::Def {
                continue;
            }
            let (kind, chain, dstart, dend) = match h.def_idx.map(|d| &f.defs[d as usize]) {
                Some(d) => (
                    d.kind,
                    h.chain[..h.chain.len().saturating_sub(1)].to_vec(),
                    d.start,
                    d.end,
                ),
                None => (
                    DefKind::Function,
                    h.chain.to_vec(),
                    h.line_start,
                    h.match_end,
                ),
            };
            // a file that was never refined has no kinds to compare: keep its
            // hits as `fn`. A refined file's hit without a definition still
            // answers to the filter.
            if f.refined
                && let Some(wk) = want_kind
                && wk != kind
            {
                continue;
            }
            let _ = kind_filter_ok(&so.kinds, kind);
            entries.push(DefEntry {
                file_module: false,
                rel: f.rel.clone(),
                line: h.line,
                kind,
                name: if name_as_matched {
                    matched_word(h).unwrap_or_else(|| name.to_string())
                } else {
                    name.to_string()
                },
                chain,
                signature: String::from_utf8_lossy(&h.display(r.opts.max_columns).0).to_string(),
                doc: None,
                flags: 0,
                file_flags: f.flags,
                supers: vec![],
                score: h.score,
                reach: 0.6,
                terms: None,
                start: dstart,
                end: dend,
                file_id: None,
            });
        }
    }
    let skipped = Skipped {
        huge: r.stats.skipped_huge,
        unreadable: r.stats.unreadable.len(),
    };
    Ok((entries, rung, source, skipped))
}

/// The text of a hit's match, when it lies within the hit's line.
fn matched_word(h: &crate::Hit) -> Option<String> {
    let start = h.match_start.checked_sub(h.line_start)? as usize;
    let end = (h.match_end.checked_sub(h.line_start)? as usize).min(h.raw.len());
    let word = h.raw.get(start..end).filter(|w| !w.is_empty())?;
    Some(String::from_utf8_lossy(word).into_owned())
}

/// Files of a scan that `def` parses with the symbol extractor, like `refine`.
const SCAN_DEF_PARSE_LIMIT: usize = 200;

/// Extract the files of a scan's hits, noting which ones the extractor answered for.
fn extract_hit_files(
    r: &mut ScanResult,
    accept: &dyn Fn(&str) -> bool,
    all: bool,
    want_kind: Option<DefKind>,
    extracted: &mut std::collections::HashSet<Vec<u8>>,
    entries: &mut Vec<DefEntry>,
) {
    for f in r.files.iter_mut().take(SCAN_DEF_PARSE_LIMIT) {
        if let Some(found) = extracted_defs(f, accept, all, want_kind)
            && !found.is_empty()
        {
            extracted.insert(f.rel.clone());
            entries.extend(found);
        }
    }
}

/// `greeg refs NAME`: a word-bounded search, classified, plus the fraction of
/// hits reachable from a definition with confidence ≥ 0.8.
pub struct RefsResult {
    pub scan: ScanResult,
    /// The best definitions, as many as `def` lists at a small budget.
    pub defs: Vec<DefEntry>,
    /// Every definition found, listed or not.
    pub defs_total: usize,
    /// Hits (file idx, hit idx) whose file reaches a definition file with ≥ 0.8.
    pub resolved: usize,
    pub classified: usize,
    /// Matching files that no kind was classified in.
    pub no_grammar: Option<NoGrammar>,
}

pub fn refs(o: &Options, name: &str, kinds: &[HitKind]) -> Result<RefsResult> {
    let (o, fresh) = settle(o)?;
    refs_settled(&o, fresh, name, kinds)
}

/// [`indexed::settled`] with the verb's thread count.
fn settle(o: &Options) -> Result<(Options, &'static str)> {
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    indexed::settled(o, threads)
}

/// `refs` on options [`settle`] returned, which ran the check (`fresh`).
fn refs_settled(
    o: &Options,
    fresh: &'static str,
    name: &str,
    kinds: &[HitKind],
) -> Result<RefsResult> {
    let mut so = o.clone();
    so.use_index &= !o.hidden;
    so.pattern = name.to_string();
    so.fixed_strings = true;
    so.word = true;
    so.kinds = kinds.to_vec();
    so.mode = Mode::Content;
    let mut scan_r = scan(&so)?;
    if scan_r.stats.source != "scan" {
        scan_r.stats.fresh_method = fresh;
    }
    let mut d = o.clone();
    d.matching = crate::MatchingPolicy::Exact;
    d.budget = 400;
    // a failed lookup must not read as "no definitions": retry it from a scan,
    // whose definitions carry no file ids to classify hits by
    let (found, scanned) = match def(&d, name, &[], None) {
        Ok(f) => (f, false),
        Err(_) => {
            let mut s = d.clone();
            s.use_index = false;
            (def(&s, name, &[], None)?, true)
        }
    };
    let (defs, defs_total) = (found.entries, found.total);
    let no_grammar = if kinds.is_empty() {
        NoGrammar::of(&scan_r.files)
    } else if scan_r.stats.total_hits == 0 {
        no_grammar_matches(o, name)?
    } else {
        None
    };
    let (mut resolved, mut classified) = (0usize, 0usize);
    if let Some(op) = if o.use_index && !scanned {
        indexed::open_fresh(&d, 1).ok().flatten()
    } else {
        None
    } && op.idx.has_symbols()
    {
        let def_ids: Vec<u32> = defs.iter().filter_map(|e| e.file_id).collect();
        for f in &scan_r.files {
            let Some(fid) = f.file_id else { continue };
            classified += f.hits.len();
            if reach(&op.idx, &def_ids, fid) >= 0.8 {
                resolved += f.hits.len();
            }
        }
    }
    Ok(RefsResult {
        scan: scan_r,
        defs,
        defs_total,
        resolved,
        classified,
        no_grammar,
    })
}

/// One calling function (`callers`).
#[derive(Clone, Debug)]
pub struct Caller {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub chain: Vec<(DefKind, String)>,
    pub def_line: u32,
    pub count: usize,
    pub lines: Vec<u32>,
    pub file_flags: FileFlags,
    pub score: f32,
    /// Depth-2: functions that call this caller (names only).
    pub called_by: Vec<String>,
}

pub struct CallersResult {
    /// Of the call-site search; the caller renders it per function.
    pub outcome: Outcome,
    pub name: String,
    pub callers: Vec<Caller>,
    pub total_hits: usize,
    pub files: usize,
    pub source: &'static str,
    pub elapsed_ms: f64,
    pub rung: Rung,
}

/// First 12 distinct names calling `cname`, in file order, and whether a 13th
/// exists. Refines in batches and stops once the 13th name is found.
fn called_by_names(r: &mut ScanResult, cname: &str) -> (Vec<String>, bool) {
    const BATCH: usize = 64;
    const KEEP: usize = 12;
    let mut names: Vec<String> = Vec::new();
    let mut start = 0;
    while start < r.files.len() {
        let end = (start + BATCH).min(r.files.len());
        let idxs: Vec<usize> = (start..end).collect();
        crate::refine(r, &idxs);
        for f in &r.files[start..end] {
            for h in &f.hits {
                if (h.kind == HitKind::Call || h.kind == HitKind::Member)
                    && let Some((_, n)) = h.chain.last()
                    && n != cname
                    && !names.contains(n)
                {
                    if names.len() == KEEP {
                        return (names, true);
                    }
                    names.push(n.clone());
                }
            }
        }
        for f in &mut r.files[start..end] {
            f.src = None;
        }
        start = end;
    }
    (names, false)
}

pub fn callers(o: &Options, name: &str, depth: usize) -> Result<CallersResult> {
    let t0 = Instant::now();
    let mut so = o.clone();
    so.use_index &= !o.hidden;
    so.pattern = name.to_string();
    so.fixed_strings = true;
    so.word = true;
    so.kinds = vec![HitKind::Call, HitKind::Member];
    so.mode = Mode::Content;
    so.budget = 0;
    let mut r = scan(&so)?;
    let mut map: BTreeMap<(Vec<u8>, Option<u32>), Caller> = BTreeMap::new();
    let mut total = 0usize;
    crate::refine_each(&mut r, |f| {
        if !f.lang.has_grammar() {
            return;
        }
        for h in &f.hits {
            if h.kind != HitKind::Call && h.kind != HitKind::Member {
                continue;
            }
            total += 1;
            // key by the enclosing *function-like* symbol (walk out of nested blocks is implicit: chains end at the innermost def)
            let (chain, def_line) = match h.def_idx.map(|d| &f.defs[d as usize]) {
                Some(d) => (
                    if d.chain.is_empty() {
                        h.chain.to_vec()
                    } else {
                        d.chain.clone()
                    },
                    d.line,
                ),
                None => (Vec::new(), h.line),
            };
            let e = map
                .entry((f.rel.clone(), h.def_idx))
                .or_insert_with(|| Caller {
                    rel: f.rel.clone(),
                    chain,
                    def_line,
                    count: 0,
                    lines: Vec::new(),
                    file_flags: f.flags,
                    score: f.prior,
                    called_by: Vec::new(),
                });
            e.count += 1;
            if e.lines.len() < 8 {
                e.lines.push(h.line);
            }
        }
    });
    let mut callers: Vec<Caller> = map.into_values().collect();
    callers.sort_by(|a, b| {
        (b.score * (1.0 + (b.count as f32).ln()))
            .partial_cmp(&(a.score * (1.0 + (a.count as f32).ln())))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.rel.cmp(&b.rel))
    });
    let mut capped = false;
    if depth >= 2 {
        let mut seen: Vec<String> = Vec::new();
        for c in callers.iter_mut().take(12) {
            let Some((_, cname)) = c.chain.last() else {
                continue;
            };
            if cname == name || seen.contains(cname) {
                continue;
            }
            seen.push(cname.clone());
            let mut so2 = so.clone();
            so2.pattern = cname.clone();
            so2.matching = crate::MatchingPolicy::Exact;
            if let Ok(mut r2) = scan(&so2) {
                let (names, more) = called_by_names(&mut r2, cname);
                capped |= more;
                c.called_by = names;
            }
        }
        // callers past the twelfth that would have been expanded
        capped |= callers.iter().skip(12).any(|c| {
            c.chain
                .last()
                .is_some_and(|(_, n)| n != name && !seen.contains(n))
        });
    }
    let no_grammar = if callers.is_empty() {
        no_grammar_matches(o, name)?
    } else {
        None
    };
    Ok(CallersResult {
        outcome: Outcome {
            capped: capped.then_some("called by: first 12 callers, 12 names each"),
            ..Outcome::of_search(&r, 0).with_no_grammar(no_grammar)
        },
        name: name.to_string(),
        files: r.files.len(),
        callers,
        total_hits: total,
        source: r.stats.source,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
        rung: r.rung.clone(),
    })
}

pub struct ImplsResult {
    pub name: String,
    /// From the symbol table's supertype lists, best first.
    pub direct: Vec<DefEntry>,
    /// Every eligible direct implementation (`direct` keeps the best
    /// `DESCRIBED_IMPLS` unless the budget is unlimited).
    pub direct_total: usize,
    /// Type-position hits on definition lines that the resolver did not tie to a supertype list.
    pub extras: Vec<DefEntry>,
    pub extras_total: usize,
    pub source: &'static str,
    pub fresh: &'static str,
    pub elapsed_ms: f64,
    /// Files over `--max-filesize` that the type-position scan did not read.
    pub skipped_huge: usize,
    /// Files the type-position scan could not read.
    pub skipped_unreadable: usize,
}

/// Definitions whose parsed supertypes include `name`, read from the files
/// the index would extract symbols from: its implementors, for a scan.
fn implementors_of(
    files: &mut [crate::FileResult],
    name: &str,
    all: bool,
    threads: usize,
) -> Vec<DefEntry> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // largest first, so a big file never starts last
    let mut order: Vec<usize> = (0..files.len())
        .filter(|&i| greeg_index::build::wants_symbols(&files[i].rel, files[i].flags.0))
        .collect();
    order.sort_by_key(|&i| std::cmp::Reverse(files[i].searched));
    let slots: Vec<Mutex<&mut crate::FileResult>> = files.iter_mut().map(Mutex::new).collect();
    let next = AtomicUsize::new(0);
    let mut out = Vec::new();
    std::thread::scope(|sc| {
        let workers: Vec<_> = (0..threads.clamp(1, order.len().max(1)))
            .map(|_| {
                sc.spawn(|| {
                    let mut found = Vec::new();
                    while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let mut f = slots[i].lock().unwrap_or_else(|e| e.into_inner());
                        found.extend(implementors_in(&mut f, name, all));
                    }
                    found
                })
            })
            .collect();
        for w in workers {
            out.extend(w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
        }
    });
    out
}

/// The enclosing symbols of `s`, outermost first.
fn symbol_chain(
    ex: &greeg_lang::sym::Extract,
    src: &[u8],
    s: &greeg_lang::sym::Symbol,
) -> Vec<(DefKind, String)> {
    let mut chain = Vec::new();
    let mut cur = s.parent;
    while let Some(c) = cur {
        let cs = &ex.symbols[c as usize];
        chain.push((cs.kind, ex.name(cs, src).to_string()));
        cur = cs.parent;
    }
    chain.reverse();
    chain
}

fn implementors_in(f: &mut crate::FileResult, name: &str, all: bool) -> Vec<DefEntry> {
    let (rel, lang, file_flags, file_id) = (f.rel.clone(), f.lang, f.flags, f.file_id);
    let Some(src) = f.source() else {
        return Vec::new();
    };
    let src = &src.bytes;
    if src.len() as u64 > greeg_index::build::MAX_FILE {
        return Vec::new();
    }
    let display = greeg_index::rel::display(&rel);
    let ex = greeg_lang::sym::extract(lang, greeg_lang::sym::is_tsx(&display), src);
    let text = |(a, b): (u32, u32)| &src[a as usize..b as usize];
    let mut out = Vec::new();
    for s in &ex.symbols {
        if !s.supers.iter().any(|&sp| text(sp) == name.as_bytes()) {
            continue;
        }
        let chain = symbol_chain(&ex, src, s);
        let (signature, doc) = signature_and_doc(None, src, s.start, s.flags, lang);
        out.push(DefEntry {
            file_module: false,
            rel: rel.clone(),
            line: s.line,
            kind: s.kind,
            name: ex.name(s, src).to_string(),
            chain,
            signature,
            doc,
            flags: s.flags,
            file_flags,
            supers: s
                .supers
                .iter()
                .map(|&sp| String::from_utf8_lossy(text(sp)).into_owned())
                .collect(),
            score: kind_weight(greeg_index::symtab::kind_code(s.kind))
                * loc_w(file_flags, &rel, all)
                * 0.8,
            reach: 0.6,
            terms: None,
            start: s.start,
            end: s.end,
            file_id,
        });
    }
    out
}

pub fn impls(o: &Options, name: &str) -> Result<ImplsResult> {
    let t0 = Instant::now();
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    let mut direct = Vec::new();
    let mut direct_total = 0;
    let mut source = "scan";
    let mut fresh = "";
    let mut have: std::collections::HashSet<(Vec<u8>, u32)> = Default::default();
    let sel = Selection::new(o, Vec::new())?;
    if o.use_index
        && let Some(op) = indexed::open_fresh(o, threads)?
        && op.idx.has_symbols()
        // skipped files hold no symbols; the type-position scan below reads them
        && sel.coverage(&op.idx, op.pending.as_ref(), false).is_some()
    {
        let idx = &op.idx;
        source = "index";
        fresh = op.fresh_method;
        let mut cache: BTreeMap<Vec<u8>, (Vec<u8>, bool)> = BTreeMap::new();
        let tree = Tree::open(&o.root).ok();
        // rank every eligible implementation before reading any source
        let mut found: Vec<(f32, SymId)> = idx
            .implementors(name)
            .into_iter()
            .filter(|s| selected(idx, &sel, idx.sym_file(*s)))
            .filter_map(|s| {
                let r = idx.sym(s)?;
                let fid = idx.sym_file(s);
                let fflags = FileFlags(idx.rec(fid).map(|r| r.flags).unwrap_or(0));
                let rel = idx.path(fid).unwrap_or_default();
                Some((
                    kind_weight(r.kind) * loc_w(fflags, rel, o.all) * (0.6 + 0.4 * idx.rank(fid)),
                    s,
                ))
            })
            .collect();
        direct_total = found.len();
        have.extend(
            found.iter().filter_map(|&(_, s)| {
                Some((idx.path(idx.sym_file(s))?.to_vec(), idx.sym(s)?.line))
            }),
        );
        found.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(
                    idx.path(idx.sym_file(a.1))
                        .cmp(&idx.path(idx.sym_file(b.1))),
                )
        });
        if o.budget != 0 {
            found.truncate(DESCRIBED_IMPLS);
        }
        let query = name;
        for (_, s) in found {
            let Some(r) = idx.sym(s) else { continue };
            let fid = idx.sym_file(s);
            let rel = idx.path(fid).unwrap_or_default().to_vec();
            let fflags = FileFlags(idx.rec(fid).map(|r| r.flags).unwrap_or(0));
            let chain: Vec<(DefKind, String)> = idx
                .sym_chain(s)
                .into_iter()
                .map(|(k, n)| (kind_from_code(k), n.to_string()))
                .collect();
            let chain = chain[..chain.len().saturating_sub(1)].to_vec();
            let name = idx.sym_name(s).to_string();
            let kind = kind_from_code(r.kind);
            let (src, current) = cache
                .entry(rel.clone())
                .or_insert_with(|| indexed_text(tree.as_ref(), idx, Some(fid), &rel));
            // changed since the index described it: find the definition again
            let (start, end, line, spans) = if *current {
                (r.start, r.end, r.line, Some((idx, fid)))
            } else if let Some((start, end, line)) =
                relocate(src, &rel, &name, kind, Some(query), r.line)
            {
                // the scan's extras below are told apart by line
                have.insert((rel.clone(), line));
                (start, end, line, None)
            } else {
                direct_total = direct_total.saturating_sub(1);
                continue;
            };
            let (sig, doc) = if (start as usize) < src.len() {
                signature_and_doc(spans, src, start, r.flags, Lang::from_path(as_path(&rel)))
            } else {
                (String::new(), None)
            };
            let score =
                kind_weight(r.kind) * loc_w(fflags, &rel, o.all) * (0.6 + 0.4 * idx.rank(fid));
            direct.push(DefEntry {
                file_module: false,
                rel,
                line,
                kind,
                name,
                chain,
                signature: sig,
                doc,
                flags: r.flags,
                file_flags: fflags,
                supers: idx.sym_supers(s).iter().map(|x| x.to_string()).collect(),
                score,
                reach: 0.6,
                terms: None,
                start,
                end,
                file_id: Some(fid),
            });
        }
        direct.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.rel.cmp(&b.rel))
        });
    }
    // a scan reads implementations from the files that mention the name;
    // both backends list type-position hits on definition lines as extras
    let mut so = o.clone();
    so.use_index &= !o.hidden;
    so.pattern = name.to_string();
    so.fixed_strings = true;
    so.word = true;
    // a kind filter classifies every hit, minified files included
    so.kinds = if source == "index" {
        vec![HitKind::Type]
    } else {
        HitKind::ALL.to_vec()
    };
    so.mode = Mode::Content;
    so.budget = 0;
    so.matching = crate::MatchingPolicy::Exact;
    let scanned = match scan(&so) {
        Ok(r) => Some(r),
        Err(_) if source == "index" => None,
        Err(e) => return Err(e),
    };
    let mut extras = Vec::new();
    let mut skipped_huge = 0;
    let mut skipped_unreadable = 0;
    if let Some(mut r) = scanned {
        skipped_huge = r.stats.skipped_huge;
        skipped_unreadable = r.stats.unreadable.len();
        if source == "scan" {
            direct = implementors_of(&mut r.files, name, o.all, threads);
            direct_total = direct.len();
            have.extend(direct.iter().map(|d| (d.rel.clone(), d.line)));
            direct.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.rel.cmp(&b.rel))
            });
            if o.budget != 0 {
                direct.truncate(DESCRIBED_IMPLS);
            }
        }
        let idxs: Vec<usize> = (0..r.files.len())
            .filter(|&i| r.files[i].hits.iter().any(|h| h.kind == HitKind::Type))
            .take(200)
            .collect();
        crate::refine(&mut r, &idxs);
        for f in &r.files {
            for h in &f.hits {
                if h.kind != HitKind::Type {
                    continue;
                }
                let lang = f.lang;
                let (line, _) = h.display(r.opts.max_columns);
                let Some((ns, ne)) = greeg_lang::defs::def_name_on_line(lang, &line) else {
                    continue;
                };
                let dname = String::from_utf8_lossy(&line[ns..ne]).to_string();
                if dname == name || have.contains(&(f.rel.clone(), h.line)) {
                    continue;
                }
                let kind = h
                    .def_idx
                    .map(|d| f.defs[d as usize].kind)
                    .unwrap_or(DefKind::Class);
                if !kind.is_container() && kind != DefKind::TypeAlias {
                    continue;
                }
                extras.push(DefEntry {
                    file_module: false,
                    rel: f.rel.clone(),
                    line: h.line,
                    kind,
                    name: dname,
                    chain: h.chain[..h.chain.len().saturating_sub(1)].to_vec(),
                    signature: String::from_utf8_lossy(&line).to_string(),
                    doc: None,
                    flags: 0,
                    file_flags: f.flags,
                    supers: vec![name.to_string()],
                    score: h.score,
                    reach: 0.6,
                    terms: None,
                    start: h.line_start,
                    end: h.match_end,
                    file_id: f.file_id,
                });
            }
        }
        extras.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.rel.cmp(&b.rel))
        });
    }
    let extras_total = extras.len();
    if o.budget != 0 {
        extras.truncate(DESCRIBED_IMPLS / 5);
    }
    Ok(ImplsResult {
        name: name.to_string(),
        direct,
        direct_total,
        extras,
        extras_total,
        source,
        fresh,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
        skipped_huge,
        skipped_unreadable,
    })
}

pub struct OutlineResult {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub defs: Vec<DefSummary>,
    pub imports: Vec<String>,
    pub source: &'static str,
    /// The freshness check an index answer ran; empty when the file was read.
    pub fresh: &'static str,
    pub lang: Lang,
    pub elapsed_ms: f64,
    pub parse_errors: bool,
    /// The file is code with no grammar: it has no symbols to list.
    pub no_grammar: Option<NoGrammar>,
    /// The file is over `--max-filesize`: it was not parsed.
    pub skipped_huge: usize,
}

/// `greeg outline FILE`: the definitions of one file as a tree.
pub fn outline(o: &Options, file: &str) -> Result<OutlineResult> {
    let t0 = Instant::now();
    let rel = file.trim_start_matches("./").as_bytes().to_vec();
    let path = o.root.join(as_path(&rel));
    let lang = Lang::from_path(&path);
    let no_grammar = (lang == Lang::None)
        .then(|| NoGrammar::of_paths(std::iter::once(rel.as_slice())))
        .flatten();
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    if o.use_index
        && let Some(op) = indexed::open_fresh(o, threads)?
        && op.idx.has_symbols()
    {
        let idx = &op.idx;
        if let Some((id, _, rec)) = idx.live_files().find(|(_, r, _)| *r == rel)
            // the index answers only when its huge flag agrees with `--max-filesize`:
            // a scan parses a huge file that fits, and skips any file over the limit
            && FileFlags(rec.flags).has(FileFlags::HUGE) == (rec.size > o.max_filesize)
        {
            let defs = defs_of(idx, id);
            let imports: Vec<String> = idx
                .imports_of(id)
                .iter()
                .map(|i| idx.import_raw(id, i).to_string())
                .collect();
            return Ok(OutlineResult {
                rel,
                defs,
                imports,
                source: "index",
                fresh: op.fresh_method,
                lang,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
                parse_errors: FileFlags(rec.flags).has(FileFlags::PARSE_ERRORS),
                no_grammar,
                skipped_huge: usize::from(FileFlags(rec.flags).has(FileFlags::HUGE)),
            });
        }
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > o.max_filesize) {
        return Ok(OutlineResult {
            rel,
            defs: Vec::new(),
            imports: Vec::new(),
            source: "scan",
            fresh: "",
            lang,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
            parse_errors: false,
            no_grammar,
            skipped_huge: 1,
        });
    }
    let src = greeg_lang::read_text(&path).with_context(|| format!("read {}", path.display()))?;
    if no_grammar.is_some() {
        return Ok(OutlineResult {
            rel,
            defs: Vec::new(),
            imports: Vec::new(),
            source: "scan",
            fresh: "",
            lang,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
            parse_errors: false,
            no_grammar,
            skipped_huge: 0,
        });
    }
    if !lang.has_grammar() {
        bail!("{file}: no grammar for this file type");
    }
    let ex = greeg_lang::sym::extract(lang, greeg_lang::sym::is_tsx(file), &src);
    let mut defs: Vec<DefSummary> = Vec::with_capacity(ex.symbols.len());
    for (i, s) in ex.symbols.iter().enumerate() {
        let mut chain = Vec::new();
        let mut cur = Some(i as u32);
        while let Some(c) = cur {
            let cs = &ex.symbols[c as usize];
            chain.push((cs.kind, ex.name(cs, &src).to_string()));
            cur = cs.parent;
        }
        chain.reverse();
        defs.push(DefSummary {
            name: ex.name(s, &src).to_string(),
            kind: s.kind,
            line: s.line,
            start: s.start,
            end: s.end,
            chain,
            flags: s.flags,
        });
    }
    let imports = ex.imports.iter().map(|i| i.module.clone()).collect();
    Ok(OutlineResult {
        rel,
        defs,
        imports,
        source: if ex.tree_sitter { "parse" } else { "regex" },
        fresh: "",
        lang,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
        parse_errors: ex.parse_errors,
        no_grammar: None,
        skipped_huge: 0,
    })
}

/// Lines of a definition body (or a window), as `show` and `def --mode block`
/// print them.
#[derive(Clone, Debug)]
pub struct Body {
    pub first: u32,
    pub lines: Vec<Vec<u8>>,
    /// The line the body (or window) runs to; past the last line shown when cut.
    pub last: u32,
    /// Cut by the token budget.
    pub clipped: bool,
}

/// Bodies longer than this are cut unless `--budget 0` asks for everything.
pub const BODY_CAP: u32 = 200;
/// Lines each way when no definition encloses the asked line.
pub const WINDOW: u32 = 20;

/// An indexed file's text now, read below the root without following a
/// symlink, and whether the index's spans still describe it: its stamp is the
/// recorded one (no file id: found by a scan, current). An indexed file that
/// cannot be read is empty and not current.
fn indexed_text(
    tree: Option<&Tree>,
    idx: &Index,
    file_id: Option<u32>,
    rel: &[u8],
) -> (Vec<u8>, bool) {
    let Some((mut v, stamp)) = tree.and_then(|t| t.read_stamped(rel).ok()) else {
        return (Vec::new(), file_id.is_none());
    };
    let current = file_id.is_none_or(|id| {
        idx.rec(id).is_some_and(|r| {
            r.stamp_flags & greeg_index::format::STAMP_RECHECK == 0 && r.stamp() == stamp
        })
    });
    greeg_lang::transcode_utf16(&mut v);
    (v, current)
}

/// Where `src` defines `name` as `kind` now (one of whose supertypes is
/// `supertype`, when given), nearest to `line`: its `(start, end, line)`, or
/// `None` when it no longer does.
fn relocate(
    src: &[u8],
    rel: &[u8],
    name: &str,
    kind: DefKind,
    supertype: Option<&str>,
    line: u32,
) -> Option<(u32, u32, u32)> {
    let tsx = greeg_lang::sym::is_tsx(&String::from_utf8_lossy(rel));
    let ex = greeg_lang::sym::extract(Lang::from_path(as_path(rel)), tsx, src);
    ex.symbols
        .iter()
        .filter(|s| s.kind == kind && ex.name(s, src) == name)
        .filter(|s| {
            supertype.is_none_or(|t| {
                s.supers
                    .iter()
                    .any(|&(a, b)| src.get(a as usize..b as usize) == Some(t.as_bytes()))
            })
        })
        .min_by_key(|s| s.line.abs_diff(line))
        .map(|s| (s.start, s.end, s.line))
}

/// Read one indexed file for bodies, below the root without following a
/// symlink.
/// A constant or module-level variable that a definition's body names.
#[derive(Clone, Debug)]
pub struct Read {
    pub name: String,
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub line: u32,
    pub kind: DefKind,
}

/// Values listed per body; more are left out.
pub const READS: usize = 12;
/// Definitions a name may have elsewhere and still be listed.
const READ_DEFS: usize = 3;

/// A body asked about in [`reads`]: its file, the file's flags, the
/// definition's own name, and the body.
pub type BodyOf<'a> = (&'a [u8], FileFlags, &'a str, &'a Body);

/// For each body, the constants and module-level variables it names, from
/// the index (none without one). A name counts when it is defined in the
/// body's own file; from another file, when it is written as a constant
/// (`SECRET_KEY`) and has at most [`READ_DEFS`] definitions, all of them
/// such values, so a common word does not pull in unrelated ones.
/// Definitions in test, generated and vendored files count only for a body
/// in one, and declaration files (`.d.ts`) define no values.
pub fn reads(o: &Options, bodies: &[Option<BodyOf>]) -> Result<Vec<Vec<Read>>> {
    let none = vec![Vec::new(); bodies.len()];
    if !o.use_index || bodies.iter().all(Option::is_none) {
        return Ok(none);
    }
    indexed::or_on_panic(o, Ok(none.clone()), || reads_indexed(o, bodies, none))
}

fn reads_indexed(
    o: &Options,
    bodies: &[Option<BodyOf>],
    mut out: Vec<Vec<Read>>,
) -> Result<Vec<Vec<Read>>> {
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    // the definitions were just read from a fresh index
    let mut ro = o.clone();
    ro.fresh = greeg_index::fresh::Mode::None;
    let Some(op) = indexed::open_fresh(&ro, threads)? else {
        return Ok(out);
    };
    let idx = &op.idx;
    if !idx.has_symbols() {
        return Ok(out);
    }
    for (b, found) in bodies.iter().zip(&mut out) {
        let Some((rel, flags, own, body)) = b else {
            continue;
        };
        let aside = flags.has(ASIDE);
        let mut seen: Vec<&[u8]> = Vec::new();
        for line in &body.lines {
            for word in identifiers(line) {
                if found.len() >= READS {
                    break;
                }
                if word == own.as_bytes() || seen.contains(&word) {
                    continue;
                }
                seen.push(word);
                let Ok(name) = std::str::from_utf8(word) else {
                    continue;
                };
                found.extend(values_named(idx, name, rel, aside));
            }
        }
        found.truncate(READS);
    }
    Ok(out)
}

fn constant_style(name: &str) -> bool {
    name.bytes().any(|c| c.is_ascii_uppercase()) && !name.bytes().any(|c| c.is_ascii_lowercase())
}

fn identifiers(line: &[u8]) -> impl Iterator<Item = &[u8]> {
    line.split(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
        .filter(|w| w.len() >= 2 && !w[0].is_ascii_digit())
}

/// Files whose values count only for a body in one of them.
const ASIDE: u16 = FileFlags::TEST | FileFlags::GENERATED | FileFlags::VENDORED;

fn values_named(idx: &Index, name: &str, rel: &[u8], aside: bool) -> Vec<Read> {
    let mut syms = idx.lookup(name);
    syms.retain(|&s| {
        let f = idx.sym_file(s);
        !idx.path(f).unwrap_or_default().ends_with(b".d.ts")
            && (aside || idx.rec(f).is_some_and(|r| !FileFlags(r.flags).has(ASIDE)))
    });
    let value = |s: SymId| {
        let chain = idx.sym_chain(s);
        let Some(&(kind, _)) = chain.last() else {
            return false;
        };
        matches!(kind_from_code(kind), DefKind::Constant | DefKind::Variable)
            && chain[..chain.len() - 1]
                .iter()
                .all(|&(k, _)| matches!(kind_from_code(k), DefKind::Module | DefKind::Object))
    };
    let values: Vec<SymId> = syms.iter().copied().filter(|&s| value(s)).collect();
    let at = |s: SymId| idx.path(idx.sym_file(s)).unwrap_or_default();
    let local: Vec<SymId> = values.iter().copied().filter(|&s| at(s) == rel).collect();
    let keep = if !local.is_empty() {
        local
    } else if constant_style(name) && values.len() == syms.len() && values.len() <= READ_DEFS {
        values
    } else {
        Vec::new()
    };
    keep.into_iter()
        .filter_map(|s| {
            let r = idx.sym(s)?;
            Some(Read {
                name: name.to_string(),
                rel: at(s).to_vec(),
                line: r.line,
                kind: kind_from_code(r.kind),
            })
        })
        .collect()
}

pub fn source_of(o: &Options, rel: &[u8]) -> Result<crate::Source> {
    let mut bytes = Tree::open(&o.root)
        .and_then(|t| t.read(rel))
        .with_context(|| format!("read {}", greeg_index::rel::display(rel)))?;
    greeg_lang::transcode_utf16(&mut bytes);
    Ok(crate::Source::new(bytes))
}

/// Read a file named on the command line, resolved as given.
fn named_source(o: &Options, rel: &[u8]) -> Result<crate::Source> {
    let path = o.root.join(as_path(rel));
    let bytes = greeg_lang::read_text(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(crate::Source::new(bytes))
}

/// Lines `from..=to`, capped at [`BODY_CAP`] (lifted by `--budget 0`) and
/// charged against `est` up to `o.budget`; at least three lines are kept.
pub fn body(o: &Options, src: &crate::Source, from: u32, to: u32, est: &mut usize) -> Body {
    let cap = if o.budget == 0 { u32::MAX } else { BODY_CAP };
    let from = from.max(1);
    // a trailing newline does not start a line (ripgrep prints nothing after it)
    let n = src.line_count();
    let n = if src.bytes.ends_with(b"\n") {
        n.saturating_sub(1)
    } else {
        n
    };
    let last = to.min(n).max(from);
    let stop = last.min(from.saturating_add(cap - 1));
    let (first, all) = src.lines(from, stop);
    let mut lines = Vec::with_capacity(all.len());
    let mut clipped = false;
    for (i, l) in all.into_iter().enumerate() {
        let cost = crate::tokens::code(&l) + 2;
        if o.budget > 0 && i >= 3 && *est + cost > o.budget {
            clipped = true;
            break;
        }
        *est += cost;
        lines.push(l);
    }
    Body {
        first,
        lines,
        last,
        clipped,
    }
}

/// One location's answer: the innermost definition enclosing the line, or
/// [`WINDOW`] lines each way when nothing does (a file without a grammar, a
/// line between definitions).
#[derive(Clone, Debug)]
pub struct ShowItem {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub asked: u32,
    pub def: Option<DefSummary>,
    pub body: Body,
}

pub struct ShowResult {
    pub items: Vec<ShowItem>,
    pub source: &'static str,
    /// The freshness check an index answer ran; empty when the file was read.
    pub fresh: &'static str,
    pub elapsed_ms: f64,
}

/// `greeg show FILE:LINE …`: the whole definition around a line, so a search
/// hit turns into one exact read instead of a guessed `sed -n` range.
pub fn show(o: &Options, locs: &[(String, u32)]) -> Result<ShowResult> {
    let t0 = Instant::now();
    let parsed = |rel: &str| Lang::from_path(&o.root.join(rel)).has_grammar();
    // one check answers every location; text files never read the index
    let (settled, fresh) = if locs.iter().any(|(f, _)| parsed(f.trim_start_matches("./"))) {
        settle(o)?
    } else {
        (o.clone(), "")
    };
    let mut items = Vec::with_capacity(locs.len());
    // (source, fresh) of each location
    let mut read: Vec<(&'static str, &'static str)> = Vec::with_capacity(locs.len());
    let mut est = 0usize;
    for (file, asked) in locs {
        let rel = file.trim_start_matches("./");
        let src = named_source(o, rel.as_bytes())?;
        let asked = (*asked).clamp(1, src.line_count().max(1));
        let defs = if parsed(rel) {
            // a file named on the command line is always parsed, whatever its size
            let named = Options {
                max_filesize: u64::MAX,
                ..settled.clone()
            };
            let ol = outline(&named, rel)?;
            read.push(match ol.source {
                "index" => ("index", fresh),
                s => (s, ol.fresh),
            });
            ol.defs
        } else {
            read.push(("text", ""));
            Vec::new()
        };
        // innermost: of the definitions enclosing the line, the one that starts last
        let mut best: Option<(DefSummary, u32)> = None;
        for d in defs {
            let end = src.end_line(d.start, d.end);
            if d.line <= asked
                && asked <= end
                && best.as_ref().is_none_or(|(b, _)| d.line >= b.line)
            {
                best = Some((d, end));
            }
        }
        let (def, from, to) = match best {
            Some((d, end)) => {
                let from = d.line;
                (Some(d), from, end)
            }
            None => (None, asked.saturating_sub(WINDOW).max(1), asked + WINDOW),
        };
        let body = body(o, &src, from, to, &mut est);
        items.push(ShowItem {
            rel: rel.as_bytes().to_vec(),
            asked,
            def,
            body,
        });
    }
    let (source, fresh) = combined_source(&read);
    Ok(ShowResult {
        items,
        source,
        fresh,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
    })
}

/// One source for answers read in several places: theirs when they agree,
/// otherwise `text`. An index answer reports its weakest freshness check.
fn combined_source(read: &[(&'static str, &'static str)]) -> (&'static str, &'static str) {
    let Some(&(source, _)) = read.first() else {
        return ("text", "");
    };
    if read.iter().any(|&(s, _)| s != source) {
        return ("text", "");
    }
    let strength = |m: &str| match m {
        "none" => 0,
        _ => 1,
    };
    let fresh = read
        .iter()
        .map(|&(_, f)| f)
        .min_by_key(|f| strength(f))
        .unwrap_or("");
    (source, fresh)
}

/// One file in a `map`.
#[derive(Clone, Debug)]
pub struct MapFile {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub rank: f32,
    pub symbols: usize,
    pub by_kind: Vec<(DefKind, usize)>,
    /// Top exported symbols (kind, name).
    pub top: Vec<(DefKind, String)>,
    pub flags: FileFlags,
    pub imported_by: usize,
}

#[derive(Clone, Debug)]
pub struct MapDir {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub files: usize,
    pub symbols: usize,
    pub rank: f32,
    pub top_files: Vec<Vec<u8>>,
}

pub struct MapResult {
    pub dir: String,
    pub files_total: usize,
    pub symbols_total: usize,
    pub dirs: Vec<MapDir>,
    pub files: Vec<MapFile>,
    pub elapsed_ms: f64,
    pub source: &'static str,
    /// The freshness check the index ran.
    pub fresh: &'static str,
    /// Kotlin files added or removed since the graph was built, whose
    /// importers were not resolved again (`Manifest::graph_changes`).
    pub graph_changes: u32,
}

/// Count a file in its immediate subdirectory under `prefix`, if any.
fn count_in_dir(
    dirs: &mut BTreeMap<Vec<u8>, MapDir>,
    prefix: &[u8],
    rel: &[u8],
    symbols: usize,
    rank: f32,
) {
    let Some(k) = rel[prefix.len()..].iter().position(|&b| b == b'/') else {
        return;
    };
    let sub = &rel[..prefix.len() + k];
    let d = dirs.entry(sub.to_vec()).or_insert_with(|| MapDir {
        rel: sub.to_vec(),
        files: 0,
        symbols: 0,
        rank: 0.0,
        top_files: Vec::new(),
    });
    d.files += 1;
    d.symbols += symbols;
    d.rank = d.rank.max(rank);
    if d.top_files.len() < 3 {
        d.top_files.push(rel.to_vec());
    }
}

/// `greeg map [DIR]`: the most important files and subdirectories by PageRank.
pub fn map(o: &Options, dir: &str) -> Result<MapResult> {
    let t0 = Instant::now();
    let threads = if o.threads == 0 {
        crate::default_threads()
    } else {
        o.threads
    };
    let dir = dir
        .trim_start_matches("./")
        .trim_end_matches('/')
        .trim_end_matches('.')
        .to_string();
    if !o.use_index {
        bail!("`map` needs the index");
    }
    let op = indexed::open_for_graph(o, threads)?;
    let idx = &op.idx;
    if !idx.has_symbols() {
        bail!(
            "`map` needs the symbol table: {}",
            indexed::without_symbols(o, idx)
        );
    }
    let sel = Selection::new(o, Vec::new())?;
    let Some(also) = sel.coverage(idx, op.pending.as_ref(), false) else {
        bail!(
            "`map` summarizes the index, which cannot cover this request: --hidden, --no-ignore, a glob that selects a hidden or ignored directory, or an index still recording what it skips (retry in a moment)"
        );
    };
    let prefix = if dir.is_empty() {
        Vec::new()
    } else {
        format!("{dir}/").into_bytes()
    };
    let mut files: Vec<MapFile> = Vec::new();
    let mut dirs: BTreeMap<Vec<u8>, MapDir> = BTreeMap::new();
    let mut symbols_total = 0usize;
    for (id, rel, rec) in idx.live_files() {
        let flags = FileFlags(rec.flags);
        if !rel.starts_with(&prefix) || !sel.selects(rel, flags) {
            continue;
        }
        let (first, syms) = idx
            .symbols_of(id)
            .unwrap_or((SymId { seg: 0, idx: 0 }, &[]));
        let n = syms.len();
        symbols_total += n;
        let rank = idx.rank(id);
        count_in_dir(&mut dirs, &prefix, rel, n, rank);
        if n == 0
            && !flags.has(FileFlags::PARSE_ERRORS)
            && !Lang::from_path(as_path(rel)).has_grammar()
        {
            continue;
        }
        let mut by_kind: BTreeMap<u8, usize> = BTreeMap::new();
        let mut top: Vec<(f32, DefKind, String)> = Vec::new();
        for (i, s) in syms.iter().enumerate() {
            *by_kind.entry(s.kind).or_default() += 1;
            if s.parent == greeg_index::format::NONE && s.flags & SYM_TEST == 0 {
                let w = kind_weight(s.kind)
                    * if s.flags & SYM_EXPORTED != 0 {
                        1.0
                    } else {
                        0.7
                    };
                let name = idx
                    .sym_name(SymId {
                        seg: first.seg,
                        idx: first.idx + i as u32,
                    })
                    .to_string();
                if !top
                    .iter()
                    .any(|(_, k, n)| *k == kind_from_code(s.kind) && *n == name)
                {
                    top.push((w, kind_from_code(s.kind), name));
                }
            }
        }
        top.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.2.cmp(&b.2))
        });
        top.truncate(5);
        let imported_by = idx.in_edges(id).len();
        files.push(MapFile {
            rel: rel.to_vec(),
            rank,
            symbols: n,
            by_kind: by_kind
                .into_iter()
                .map(|(k, c)| (kind_from_code(k), c))
                .collect(),
            top: top.into_iter().map(|(_, k, n)| (k, n)).collect(),
            flags,
            imported_by,
        });
    }
    // selected files the index skipped: no symbols or rank are known
    for rel in also.iter().filter(|r| r.starts_with(&prefix)) {
        count_in_dir(&mut dirs, &prefix, rel, 0, 0.0);
        if Lang::from_path(as_path(rel)).has_grammar() {
            files.push(MapFile {
                rel: rel.clone(),
                rank: 0.0,
                symbols: 0,
                by_kind: Vec::new(),
                top: Vec::new(),
                flags: crate::path_flags_of(rel),
                imported_by: 0,
            });
        }
    }
    let files_total = files.len();
    files.sort_by(|a, b| {
        (b.rank * loc_w(b.flags, &b.rel, o.all))
            .partial_cmp(&(a.rank * loc_w(a.flags, &a.rel, o.all)))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.rel.cmp(&b.rel))
    });
    let mut dirs: Vec<MapDir> = dirs.into_values().collect();
    dirs.sort_by(|a, b| {
        b.rank
            .partial_cmp(&a.rank)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.rel.cmp(&b.rel))
    });
    if let Some(rb) = indexed::failed_check(o, idx) {
        return Err(rb.into());
    }
    Ok(MapResult {
        dir,
        files_total,
        symbols_total,
        dirs,
        files,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
        source: "index",
        fresh: op.fresh_method,
        graph_changes: idx.manifest.graph_changes,
    })
}

/// `greeg impact NAME`: the files that use NAME, graded by evidence.
pub struct ImpactFile {
    /// Root-relative path bytes (`greeg_index::rel`).
    pub rel: Vec<u8>,
    pub kinds: Vec<(HitKind, usize)>,
    pub flags: FileFlags,
    pub hits: usize,
    /// Sample lines (line, text).
    pub sample: Vec<(u32, Vec<u8>)>,
}

pub struct ImpactResult {
    /// Of the reference search the impact is read from.
    pub outcome: Outcome,
    pub name: String,
    pub defs: Vec<DefEntry>,
    pub defs_total: usize,
    /// A call, type use or import in a file that imports a definition's file.
    pub likely: Vec<ImpactFile>,
    /// Any other use in source.
    pub possible: Vec<ImpactFile>,
    /// Tests, demoted files, files without a grammar, comments and strings.
    pub review: Vec<ImpactFile>,
    /// The index's import graph linked files to definitions; a scan has none.
    pub import_graph: bool,
    pub callers: CallersResult,
    pub total_hits: usize,
    pub elapsed_ms: f64,
}

pub fn impact(o: &Options, name: &str) -> Result<ImpactResult> {
    let t0 = Instant::now();
    // the references, the graph and the callers read the index after one check
    let (o, fresh) = &settle(o)?;
    let mut so = o.clone();
    so.use_index &= !o.hidden;
    so.budget = 0;
    let r = refs_settled(&so, fresh, name, &[])?;
    let io = o.clone();
    let graph = if o.use_index && r.scan.stats.source != "scan" {
        indexed::open_fresh(&io, 1)
            .ok()
            .flatten()
            .filter(|op| op.idx.has_symbols())
    } else {
        None
    };
    let defined_in = match &graph {
        Some(op) => definition_files(&op.idx, o, name),
        None => Default::default(),
    };
    // whether a module imports a definition's file, shared by its importers
    let mut via = std::collections::HashMap::new();
    let mut linked = |file: Option<u32>| match (&graph, file) {
        (Some(op), Some(id)) => imports_definition(&op.idx, &defined_in, &mut via, id),
        _ => false,
    };
    let (mut likely, mut possible, mut review) = (Vec::new(), Vec::new(), Vec::new());
    let mut total = 0usize;
    let cols = r.scan.opts.max_columns;
    for f in &r.scan.files {
        let mut kinds: BTreeMap<HitKind, usize> = BTreeMap::new();
        for h in &f.hits {
            *kinds.entry(h.kind).or_default() += 1;
        }
        total += f.total;
        let is_test = f.flags.has(FileFlags::TEST);
        let strong = kinds.contains_key(&HitKind::Call)
            || kinds.contains_key(&HitKind::Type)
            || kinds.contains_key(&HitKind::Import);
        let weak = kinds.contains_key(&HitKind::Member) || kinds.contains_key(&HitKind::Ident);
        let mut sample: Vec<(u32, Vec<u8>)> = f
            .hits
            .iter()
            .filter(|h| !matches!(h.kind, HitKind::Comment | HitKind::Str | HitKind::Docstring))
            .take(3)
            .map(|h| (h.line, h.display(cols).0.into_owned()))
            .collect();
        if sample.is_empty() {
            sample = f
                .hits
                .iter()
                .take(2)
                .map(|h| (h.line, h.display(cols).0.into_owned()))
                .collect();
        }
        let entry = ImpactFile {
            rel: f.rel.clone(),
            kinds: kinds.into_iter().collect(),
            flags: f.flags,
            hits: f.total,
            sample,
        };
        if is_test || f.flags.demoted() || !f.lang.has_grammar() {
            review.push(entry);
        } else if strong && linked(f.file_id) {
            likely.push(entry);
        } else if strong || weak {
            possible.push(entry);
        } else {
            review.push(entry);
        }
    }
    let mut co = o.clone();
    co.matching = crate::MatchingPolicy::Exact;
    let callers = callers(&co, name, 2)?;
    Ok(ImpactResult {
        outcome: Outcome {
            capped: callers.outcome.capped,
            ..Outcome::of_search(&r.scan, 0)
        },
        name: name.to_string(),
        defs: r.defs,
        defs_total: r.defs_total,
        likely,
        possible,
        review,
        import_graph: graph.is_some(),
        callers,
        total_hits: total,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1e3,
    })
}

/// Every file that defines `name` or is the module named so, folding case
/// as the search for uses does.
fn definition_files(idx: &Index, o: &Options, name: &str) -> std::collections::HashSet<u32> {
    let fold = o.case_insensitive || (o.smart_case && !name.chars().any(|c| c.is_uppercase()));
    let mut names = vec![name.to_string()];
    if fold {
        names.extend(case_variant_names(idx, name));
    }
    let mut files: std::collections::HashSet<u32> = names
        .iter()
        .flat_map(|n| idx.lookup(n))
        .map(|s| idx.latest(idx.sym_file(s)))
        .collect();
    let modules = if fold {
        idx.module_files_folded(name, usize::MAX)
    } else {
        idx.module_files(name, usize::MAX)
    };
    files.extend(modules.into_iter().map(|f| idx.latest(f)));
    files
}

/// `file` is a definition's file, imports one, or imports a module that does
/// (a re-export).
fn imports_definition(
    idx: &Index,
    defs: &std::collections::HashSet<u32>,
    via: &mut std::collections::HashMap<u32, bool>,
    file: u32,
) -> bool {
    let file = idx.latest(file);
    if defs.contains(&file) {
        return true;
    }
    let out = idx.out_edges(file);
    out.iter().any(|t| defs.contains(t))
        || out.iter().any(|&mid| {
            *via.entry(mid)
                .or_insert_with(|| idx.out_edges(mid).iter().any(|t| defs.contains(t)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use greeg_index::build::{BuildOpts, build};
    use greeg_index::fresh::Mode as Fresh;
    use std::fs;

    /// Module files follow symbols; generic file stems never match.
    #[test]
    fn def_lists_file_modules_after_symbols() {
        let base = std::env::temp_dir().join(format!("greeg-def-modules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src/net")).unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "//! crate root\nmod sleep;\nmod net;\npub fn run() { sleep::sleep(); }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/sleep.rs"),
            "//! Sleep future.\npub fn sleep() {}\n",
        )
        .unwrap();
        fs::write(root.join("src/net/mod.rs"), "pub fn connect() {}\n").unwrap();
        fs::write(
            root.join("pkg/__init__.py"),
            "\"\"\"The pkg package.\"\"\"\n",
        )
        .unwrap();
        // a file without a grammar is never a module
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/sleep.md"), "# sleep\n").unwrap();
        build(
            &root,
            &dir,
            &BuildOpts {
                reader_threads: 1,
                quiet: true,
                phase1_only: false,
                ..Default::default()
            },
        )
        .unwrap();
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::None,
            ..Default::default()
        };
        let d = |name: &str| def(&o, name, &[], None).unwrap();

        let r = d("sleep");
        assert_eq!(r.source, "index");
        let rows: Vec<(&str, u32, bool)> = r
            .entries
            .iter()
            .map(|e| (std::str::from_utf8(&e.rel).unwrap(), e.line, e.file_module))
            .collect();
        assert_eq!(
            rows,
            vec![("src/sleep.rs", 2, false), ("src/sleep.rs", 1, true)],
            "the symbol first, the file module last; `mod sleep;` is not a definition"
        );
        assert_eq!(r.total, 2);
        let m = &r.entries[1];
        assert_eq!(m.kind, DefKind::Module);
        assert_eq!(m.signature, "mod sleep");
        assert_eq!(m.doc.as_deref(), Some("Sleep future."));

        let r = d("net");
        let rows: Vec<(&str, bool)> = r
            .entries
            .iter()
            .map(|e| (std::str::from_utf8(&e.rel).unwrap(), e.file_module))
            .collect();
        assert_eq!(rows, vec![("src/net/mod.rs", true)]);

        let r = d("pkg");
        let rows: Vec<(&str, bool)> = r
            .entries
            .iter()
            .map(|e| (std::str::from_utf8(&e.rel).unwrap(), e.file_module))
            .collect();
        assert_eq!(rows, vec![("pkg/__init__.py", true)]);
        assert_eq!(r.entries[0].signature, "module pkg");
        assert_eq!(r.entries[0].doc.as_deref(), Some("The pkg package."));

        // a kind filter other than module drops the file entries
        let r = def(&o, "net", &[], Some(DefKind::Function)).unwrap();
        assert!(r.entries.iter().all(|e| !e.file_module));

        // generic stems and names with no module file
        for name in ["mod", "lib", "__init__", "connect"] {
            let r = d(name);
            assert!(
                r.entries.iter().all(|e| !e.file_module),
                "{name}: {:?}",
                r.entries.iter().map(|e| &e.rel).collect::<Vec<_>>()
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn show_prints_the_innermost_definition_or_a_window() {
        let base = std::env::temp_dir().join(format!("greeg-show-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/a.rs"),
            "// top\npub struct S {\n    x: u32,\n}\nimpl S {\n    pub fn m(&self) -> u32 {\n        let y = self.x;\n        y + 1\n    }\n}\nfn tail() {}\n",
        )
        .unwrap();
        let long: String = (0..250).map(|i| format!("    let v{i} = {i};\n")).collect();
        fs::write(root.join("src/long.rs"), format!("fn big() {{\n{long}}}\n")).unwrap();
        fs::write(root.join("notes.md"), "line\n".repeat(50)).unwrap();
        let o = Options {
            root: root.clone(),
            use_index: false,
            ..Default::default()
        };
        let one = |file: &str, line: u32, o: &Options| {
            let r = show(o, &[(file.to_string(), line)]).unwrap();
            assert_eq!(r.items.len(), 1);
            r.items.into_iter().next().unwrap()
        };
        // inside a method: the method, not the impl block around it
        let it = one("src/a.rs", 7, &o);
        assert_eq!(it.def.as_ref().map(|d| d.name.as_str()), Some("m"));
        assert_eq!(
            (it.body.first, it.body.last, it.body.lines.len()),
            (6, 9, 4)
        );
        assert_eq!(it.body.lines[0], b"    pub fn m(&self) -> u32 {");
        assert!(!it.body.clipped);
        // a comment above everything: a window, clamped to the file's last line
        let it = one("src/a.rs", 1, &o);
        assert!(it.def.is_none());
        assert_eq!((it.body.first, it.body.last), (1, 11));
        // no grammar: a window around the line
        let it = one("notes.md", 30, &o);
        assert!(it.def.is_none());
        assert_eq!(
            (it.body.first, it.body.last, it.body.lines.len()),
            (10, 50, 41)
        );
        // the default budget cuts first; a large one reaches the 200-line cap; 0 lifts it
        let it = one("src/long.rs", 100, &o);
        assert_eq!(it.def.as_ref().map(|d| d.name.as_str()), Some("big"));
        assert!(it.body.clipped && it.body.lines.len() < 200 && it.body.last == 252);
        let it = one(
            "src/long.rs",
            100,
            &Options {
                budget: 100_000,
                ..o.clone()
            },
        );
        assert_eq!(
            (it.body.first, it.body.last, it.body.lines.len()),
            (1, 252, 200)
        );
        assert!(!it.body.clipped);
        let all = one(
            "src/long.rs",
            100,
            &Options {
                budget: 0,
                ..o.clone()
            },
        );
        assert_eq!(all.body.lines.len(), 252);
        // the budget keeps at least three lines and says so
        let tight = one(
            "src/long.rs",
            100,
            &Options {
                budget: 10,
                ..o.clone()
            },
        );
        assert_eq!(tight.body.lines.len(), 3);
        assert!(tight.body.clipped);
        // several locations share one budget
        let r = show(
            &Options {
                budget: 60,
                ..o.clone()
            },
            &[("src/a.rs".into(), 7), ("src/long.rs".into(), 5)],
        )
        .unwrap();
        assert_eq!(r.items.len(), 2);
        assert!(
            r.items[1].body.clipped,
            "the second body pays for the first"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// Several locations share one working-tree check, and `--fresh none` runs none.
    #[test]
    fn show_checks_the_tree_once_for_all_its_locations() {
        let base = std::env::temp_dir().join(format!("greeg-show-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn first() -> u32 {\n    1\n}\n\npub fn second() -> u32 {\n    2\n}\n",
        )
        .unwrap();
        build(
            &root,
            &dir,
            &BuildOpts {
                reader_threads: 1,
                quiet: true,
                ..Default::default()
            },
        )
        .unwrap();
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Auto,
            ..Default::default()
        };
        let locs = [("src/lib.rs".to_string(), 2), ("src/lib.rs".to_string(), 6)];
        let checks = || indexed::CHECKS.with(|c| c.get());
        // directories written with the build can read as touched until a query records them
        indexed::open_fresh(&o, 1).unwrap().expect("index opened");

        let before = checks();
        let r = show(&o, &locs).unwrap();
        assert_eq!(checks() - before, 1);
        assert_eq!((r.source, r.fresh), ("index", "stat"));
        let names: Vec<_> = r
            .items
            .iter()
            .map(|it| it.def.as_ref().map(|d| d.name.as_str()))
            .collect();
        assert_eq!(names, [Some("first"), Some("second")]);

        let before = checks();
        let r = show(
            &Options {
                fresh: Fresh::None,
                ..o.clone()
            },
            &locs,
        )
        .unwrap();
        assert_eq!(checks(), before);
        assert_eq!(r.fresh, "none");
        let _ = fs::remove_dir_all(&base);
    }

    /// A depth-2 search stops refining once a 13th caller name turns up,
    /// and keeps the same first 12 names a full refinement would give.
    #[test]
    fn called_by_names_stop_at_the_thirteenth_name_without_changing_the_first_twelve() {
        let base = std::env::temp_dir().join(format!("greeg-called-by-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        fs::create_dir_all(root.join("src")).unwrap();
        for i in 0..200 {
            fs::write(
                root.join(format!("src/f{i:03}.rs")),
                format!("fn f{i:03}() {{ hub(); }}\n"),
            )
            .unwrap();
        }
        let o = Options {
            root: root.clone(),
            use_index: false,
            pattern: "hub".to_string(),
            fixed_strings: true,
            word: true,
            kinds: vec![HitKind::Call, HitKind::Member],
            matching: crate::MatchingPolicy::Exact,
            ..Default::default()
        };
        let mut r = scan(&o).unwrap();
        assert_eq!(r.files.len(), 200);

        let (names, more) = called_by_names(&mut r, "hub");
        assert_eq!(names.len(), 12);
        assert!(more, "a 13th distinct name exists");
        assert!(
            r.files.iter().any(|f| !f.refined),
            "files past the batch with the 13th name stay unrefined"
        );

        let idxs: Vec<usize> = (0..r.files.len()).collect();
        crate::refine(&mut r, &idxs);
        let mut all: Vec<String> = Vec::new();
        for f in &r.files {
            for h in &f.hits {
                if (h.kind == HitKind::Call || h.kind == HitKind::Member)
                    && let Some((_, n)) = h.chain.last()
                    && n != "hub"
                    && !all.contains(n)
                {
                    all.push(n.clone());
                }
            }
        }
        assert_eq!(all.len(), 200);
        assert_eq!(&all[..12], &names[..]);
        let _ = fs::remove_dir_all(&base);
    }
}
