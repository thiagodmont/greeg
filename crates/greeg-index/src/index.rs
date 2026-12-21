//! Read side: mmap the components and answer gram, symbol and span queries.

use crate::format::{self, FileRec, FilesView, GramsView, ImpRec, NONE, SymRec};
use crate::integrity::{self, Blocks};
use crate::plan::Q;
use crate::symtab::{DeltaGraphView, GraphView, SpansView, SymbolsView};
use crate::words::WordsView;
use crate::{Manifest, read_manifest};
use anyhow::{Context, Result, bail};
use greeg_lang::Lang;
use hashbrown::HashMap;
use memmap2::{Advice, Mmap};
use roaring::RoaringBitmap;
use std::borrow::Cow;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub struct Segment {
    /// Maps backing the views below (self-referential by construction; never
    /// moved out). The `'static` is internal: every accessor rebinds the view
    /// to `&self`.
    _maps: Vec<Mmap>,
    files: FilesView<'static>,
    grams: GramsView<'static>,
    symbols: Option<SymbolsView<'static>>,
    spans: Option<SpansView<'static>>,
    /// Word postings (ARCHITECTURE.md): whole-word queries read these instead of the grams.
    words: Option<WordsView<'static>>,
    /// Import edges and superseded ids (delta segments only).
    dgraph: Option<DeltaGraphView<'static>>,
    pub first_id: u32,
    pub n_files: u32,
    /// Absolute ids of files above `MAX_FILE`: no grams, always candidates.
    huge: RoaringBitmap,
    /// Absolute ids of tracked-only files (ignore files): never candidates.
    hidden: RoaringBitmap,
    corrupt: std::sync::atomic::AtomicBool,
    /// The blocks of its components verified as they are read
    /// (`integrity.rs`); empty for a segment verified whole when opened.
    blocks: Vec<Arc<Blocks>>,
}

fn open_file(path: &Path) -> Result<fs::File> {
    fs::File::open(path).with_context(|| format!("open {}", path.display()))
}

fn map(f: &fs::File, advice: Advice) -> Result<Mmap> {
    // SAFETY: index files are written once under a unique name and never
    // modified in place (ARCHITECTURE.md); a truncation during read would
    // SIGBUS, which nothing does.
    let m = unsafe { Mmap::map(f)? };
    let _ = m.advise(advice);
    Ok(m)
}

/// Map a component of snapshot `id`, check its header against it and its
/// trailer against the digest the manifest records for `name`. With
/// `eager`, every block is verified now; otherwise as it is read. Returns
/// the map, the body and its blocks.
fn map_checked(
    f: &fs::File,
    comp: u8,
    id: format::Ident,
    advice: Advice,
    manifest: &Manifest,
    name: &str,
    eager: bool,
) -> Result<(Mmap, &'static [u8], Arc<Blocks>)> {
    let m = map(f, advice)?;
    let parts = format::check_ident(&m, comp, id)?;
    let (body, blocks) = verify(&parts, f, manifest, name, eager)?;
    Ok((m, body, blocks))
}

/// Check a component's trailer against the digest the manifest records for
/// `name`, and with `eager` every block now.
fn verify(
    parts: &format::Parts<'_>,
    f: &fs::File,
    manifest: &Manifest,
    name: &str,
    eager: bool,
) -> Result<(&'static [u8], Arc<Blocks>)> {
    let (body, trailer) = (leak(parts.body), leak(parts.trailer));
    let want = manifest
        .roots
        .get(name)
        .with_context(|| format!("manifest records no digest for {name}"))?;
    if integrity::root(trailer) != *want {
        integrity::note_failed();
        bail!("{name}: block digests do not match the manifest");
    }
    let key = f
        .metadata()
        .ok()
        .map(|md| (want.clone(), md.dev(), md.ino()));
    let blocks = Blocks::new(body, trailer, parts.block as usize, key);
    if eager && !blocks.all() {
        bail!("{name}: a block does not match its digest");
    }
    Ok((body, blocks))
}

fn leak<'a>(b: &'a [u8]) -> &'static [u8] {
    // SAFETY: the Mmap is stored alongside and dropped after these views.
    unsafe { std::mem::transmute::<&'a [u8], &'static [u8]>(b) }
}

fn ids_bitmap(first_id: u32, local: &[u32]) -> RoaringBitmap {
    let mut b = RoaringBitmap::new();
    for &i in local {
        b.insert(first_id + i);
    }
    b
}

/// Parse a delta body: header, five sections, tombstone bitmap. Every slice is
/// checked so a truncated or corrupt file fails `Index::open` (→ rebuild)
/// instead of panicking or silently dropping tombstones.
struct DeltaParts {
    files: FilesView<'static>,
    grams: GramsView<'static>,
    symbols: Option<SymbolsView<'static>>,
    spans: Option<SpansView<'static>>,
    dgraph: Option<DeltaGraphView<'static>>,
    words: Option<WordsView<'static>>,
    first_id: u32,
    tomb: RoaringBitmap,
}

fn parse_delta(body: &'static [u8]) -> Result<DeltaParts> {
    let hb = body
        .get(..format::DELTA_HEADER)
        .context("delta header truncated")?;
    let h: Vec<usize> = (0..8)
        .map(|i| u32::from_le_bytes(hb[i * 4..i * 4 + 4].try_into().unwrap()) as usize)
        .collect();
    let first_id = h[0] as u32;
    let mut off: usize = format::DELTA_HEADER;
    let mut section = |len: usize, what: &str| -> Result<&'static [u8]> {
        let b = body
            .get(off..off.checked_add(len).context("delta section overflow")?)
            .with_context(|| format!("delta {what} section truncated"))?;
        off += len;
        Ok(b)
    };
    let fb = section(h[2], "files")?;
    let gb = section(h[3], "grams")?;
    let sb = section(h[4], "symbols")?;
    let pb = section(h[5], "spans")?;
    let db = section(h[6], "graph")?;
    let wb = section(h[7], "words")?;
    let tb = body.get(off..).context("delta tombstones truncated")?;
    let tomb = RoaringBitmap::deserialize_from(tb).context("delta tombstone bitmap corrupt")?;
    let files = FilesView::parse(fb, None)?;
    if files.len() != h[1] {
        bail!("delta file count mismatch");
    }
    let grams = GramsView::parse(gb, None)?;
    let symbols = if sb.is_empty() {
        None
    } else {
        Some(SymbolsView::parse(sb, None)?)
    };
    let spans = if pb.is_empty() {
        None
    } else {
        Some(SpansView::parse(pb, None)?)
    };
    let dgraph = if db.is_empty() {
        None
    } else {
        let g = DeltaGraphView::parse(db)?;
        if g.n as usize != h[1] {
            bail!("delta graph file count mismatch");
        }
        Some(g)
    };
    let words = if wb.is_empty() {
        None
    } else {
        Some(WordsView::parse(wb, None)?)
    };
    Ok(DeltaParts {
        files,
        grams,
        symbols,
        spans,
        dgraph,
        words,
        first_id,
        tomb,
    })
}

impl Segment {
    pub fn files(&self) -> &FilesView<'_> {
        &self.files
    }
    pub fn grams(&self) -> &GramsView<'_> {
        &self.grams
    }
    pub fn symbols(&self) -> Option<&SymbolsView<'_>> {
        self.symbols.as_ref()
    }
    pub fn spans(&self) -> Option<&SpansView<'_>> {
        self.spans.as_ref()
    }
    pub fn rec(&self, id: u32) -> Option<&FileRec> {
        self.files.rec(id.checked_sub(self.first_id)? as usize)
    }
    pub fn path(&self, id: u32) -> Option<&[u8]> {
        self.rec(id).map(|r| self.files.path(r))
    }
    /// Every searchable id of the segment (tracked-only files excluded).
    pub fn all(&self) -> RoaringBitmap {
        let mut b = RoaringBitmap::new();
        b.insert_range(self.first_id..self.first_id + self.n_files);
        b -= &self.hidden;
        b
    }
    pub fn huge(&self) -> &RoaringBitmap {
        &self.huge
    }
    pub fn hidden(&self) -> &RoaringBitmap {
        &self.hidden
    }
    /// Posting list for a gram; `None` when the gram is absent. A list that
    /// fails to deserialize marks the segment corrupt and reads as "every
    /// file", which keeps the candidate set a superset.
    fn posting(&self, key: u32) -> Option<(u32, RoaringBitmap)> {
        let i = self.grams.find(key)?;
        let bytes = self.grams.posting_bytes(i);
        match RoaringBitmap::deserialize_from(bytes) {
            Ok(bm) => Some((self.grams.count(i), bm)),
            Err(_) => {
                self.corrupt
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Some((self.n_files, self.all()))
            }
        }
    }
    pub fn corrupt(&self) -> bool {
        self.corrupt.load(std::sync::atomic::Ordering::Relaxed)
            || self.blocks.iter().any(|b| b.bad())
    }
    /// Union of the word postings of `alts` (ARCHITECTURE.md); `None` when this
    /// segment has no word section. An absent word contributes nothing; an
    /// unreadable posting list reads as every file, as for grams.
    pub fn eval_words(&self, alts: &[Vec<u8>]) -> Option<RoaringBitmap> {
        let wv = self.words.as_ref()?;
        let mut acc = RoaringBitmap::new();
        for w in alts {
            let Some(i) = wv.find(w) else { continue };
            match RoaringBitmap::deserialize_from(wv.posting_bytes(i)) {
                Ok(bm) => acc |= bm,
                Err(_) => {
                    self.corrupt
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    return Some(self.all());
                }
            }
        }
        Some(acc)
    }
    /// Evaluate a plan against this segment. `None` = every file (All).
    pub fn eval(&self, q: &Q) -> Option<RoaringBitmap> {
        match q {
            Q::All => None,
            Q::None => Some(RoaringBitmap::new()),
            Q::Gram(g) => Some(self.posting(*g).map(|(_, b)| b).unwrap_or_default()),
            Q::And(v) => {
                // rarest first; grams that prune nothing are skipped (ARCHITECTURE.md)
                let total = self.n_files.max(1);
                let mut lists: Vec<(u32, u32)> = Vec::new(); // (count, key)
                let mut subs: Vec<&Q> = Vec::new();
                for x in v {
                    match x {
                        Q::Gram(g) => match self.grams.find(*g) {
                            Some(i) => lists.push((self.grams.count(i), *g)),
                            None => return Some(RoaringBitmap::new()),
                        },
                        other => subs.push(other),
                    }
                }
                lists.sort_unstable();
                let mut acc: Option<RoaringBitmap> = None;
                for (n, (count, key)) in lists.iter().enumerate() {
                    if n >= 6 || (n > 0 && *count as u64 * 2 > total as u64) {
                        break;
                    }
                    let (_, bm) = self.posting(*key)?;
                    match acc.as_mut() {
                        None => acc = Some(bm),
                        Some(a) => *a &= bm,
                    }
                    if acc.as_ref().map(|a| a.is_empty()).unwrap_or(false) {
                        return acc;
                    }
                }
                for s in subs {
                    if let Some(bm) = self.eval(s) {
                        match acc.as_mut() {
                            None => acc = Some(bm),
                            Some(a) => *a &= bm,
                        }
                    }
                }
                acc
            }
            Q::Or(v) => {
                let mut acc = RoaringBitmap::new();
                for x in v {
                    acc |= self.eval(x)?;
                }
                Some(acc)
            }
        }
    }
}

/// A symbol reference: which segment, and the segment-local symbol id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SymId {
    pub seg: u8,
    pub idx: u32,
}

pub struct Index {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub base: Segment,
    pub deltas: Vec<Segment>,
    pub tomb: RoaringBitmap,
    /// Opened with every other component, mapped on first use: a rebuild
    /// that removes the file leaves this reader its snapshot's graph.
    graph_file: Option<fs::File>,
    graph: OnceLock<Option<(Mmap, GraphView<'static>)>>,
    /// The graph failed its check when first used.
    graph_bad: std::sync::atomic::AtomicBool,
    /// Delta file id → id of the version it superseded (from the delta graph sections).
    prev: HashMap<u32, u32>,
    /// Superseded id → the delta file id that replaced it.
    next: HashMap<u32, u32>,
    /// The `skipped` record, mapped at open like every component, so a
    /// rebuild that removes it does not leave this reader without it.
    skipped: Option<Mmap>,
}

impl Index {
    /// Whether this index was built for `root`: a directory shared by two
    /// roots (`--index-dir`) never answers for, or takes changes from, the other.
    pub fn built_for(&self, root: &Path) -> bool {
        crate::RootId::of(root).is_some_and(|r| r == self.manifest.root_id)
    }

    /// Freshness ignores inode numbers on this index's file system.
    pub fn no_ino(&self) -> bool {
        self.manifest.stamp_mode == crate::STAMP_NO_INO
    }

    /// Open the snapshot the manifest names. A snapshot published while this
    /// runs (a component gone, or of another build) is retried, at most
    /// `snapshot::OPEN_ATTEMPTS` times; a failure on a snapshot that did not
    /// change is corruption.
    pub fn open(dir: &Path) -> Result<Index> {
        Self::open_with(dir, &mut || {})
    }

    /// `open`, running `between` after each manifest read: a racing writer in
    /// tests.
    #[doc(hidden)]
    pub fn open_with(dir: &Path, between: &mut dyn FnMut()) -> Result<Index> {
        crate::commit::assert_open();
        crate::commit::inject("index");
        crate::commit::inject_panic();
        let mut attempt = 0;
        loop {
            let manifest = read_manifest(dir).context("no usable index manifest")?;
            let snap = manifest.snapshot();
            between();
            match Self::open_snapshot(dir, manifest) {
                Ok(idx) => return Ok(idx),
                Err(e) => {
                    attempt += 1;
                    let changed = read_manifest(dir).is_some_and(|m| m.snapshot() != snap);
                    if !changed || attempt >= crate::snapshot::OPEN_ATTEMPTS {
                        return Err(e);
                    }
                }
            }
        }
    }

    fn open_snapshot(dir: &Path, manifest: Manifest) -> Result<Index> {
        if !manifest.phase1 {
            bail!("index phase 1 not complete");
        }
        // every component the manifest names is opened before any is used,
        // so later removals cannot take part of the snapshot away
        let open = |comp: u8| -> Result<Option<(fs::File, format::Ident)>> {
            let Some((name, seq)) = manifest.component(comp) else {
                return Ok(None);
            };
            let id = format::Ident {
                epoch: manifest.epoch,
                seq,
            };
            Ok(Some((open_file(&dir.join(name))?, id)))
        };
        let need = |c: Option<(fs::File, format::Ident)>, what: &str| {
            c.with_context(|| format!("manifest names no {what}"))
        };
        let files_f = need(open(format::COMP_FILES)?, "file table")?;
        let grams_f = need(open(format::COMP_GRAMS)?, "grams")?;
        let words_f = need(open(format::COMP_WORDS)?, "words")?;
        let (symbols_f, spans_f, graph_f) = if manifest.phase2 {
            (
                Some(need(open(format::COMP_SYMBOLS)?, "symbols")?),
                Some(need(open(format::COMP_SPANS)?, "spans")?),
                Some(need(open(format::COMP_GRAPH)?, "graph")?),
            )
        } else {
            (None, None, None)
        };
        let delta_fs = (1..=manifest.deltas)
            .map(|n| {
                let p = dir.join(manifest.delta(n));
                Ok((open_file(&p)?, p, n))
            })
            .collect::<Result<Vec<_>>>()?;
        let skipped_f =
            crate::skipped::path(dir, &manifest.skipped).and_then(|p| open_file(&p).ok());
        // the graph is mapped on first use: check its header now
        let graph_file = match graph_f {
            Some((f, id)) => {
                let mut h = [0u8; format::HEADER_LEN];
                std::os::unix::fs::FileExt::read_exact_at(&f, &mut h, 0).context("graph header")?;
                format::check_ident_header(&h, f.metadata()?.len(), format::COMP_GRAPH, id)
                    .context("graph")?;
                Some(f)
            }
            None => None,
        };

        // the file table is read for every candidate; postings are touched sparsely
        let named = |comp: u8| manifest.component(comp).map(|(n, _)| n).unwrap_or_default();
        let (fmap, fbody, fblocks) = map_checked(
            &files_f.0,
            format::COMP_FILES,
            files_f.1,
            Advice::WillNeed,
            &manifest,
            &named(format::COMP_FILES),
            false,
        )?;
        let (gmap, gbody, gblocks) = map_checked(
            &grams_f.0,
            format::COMP_GRAMS,
            grams_f.1,
            Advice::Random,
            &manifest,
            &named(format::COMP_GRAMS),
            false,
        )?;
        let (wmap, wbody, wblocks) = map_checked(
            &words_f.0,
            format::COMP_WORDS,
            words_f.1,
            Advice::Random,
            &manifest,
            &named(format::COMP_WORDS),
            false,
        )?;
        let files = FilesView::parse(fbody, Some(fblocks.clone()))?;
        let grams = GramsView::parse(gbody, Some(gblocks.clone()))?;
        let words = Some(WordsView::parse(wbody, Some(wblocks.clone()))?);
        let n = files.len() as u32;
        let mut maps = vec![fmap, gmap, wmap];
        let mut blocks = vec![fblocks, gblocks, wblocks];
        let (mut symbols, mut spans) = (None, None);
        if let (Some((sf, sid)), Some((pf, pid))) = (symbols_f, spans_f) {
            let (smap, sbody, sblocks) = map_checked(
                &sf,
                format::COMP_SYMBOLS,
                sid,
                Advice::Random,
                &manifest,
                &named(format::COMP_SYMBOLS),
                false,
            )?;
            let (pmap, pbody, pblocks) = map_checked(
                &pf,
                format::COMP_SPANS,
                pid,
                Advice::Random,
                &manifest,
                &named(format::COMP_SPANS),
                false,
            )?;
            symbols = Some(SymbolsView::parse(sbody, Some(sblocks.clone()))?);
            spans = Some(SpansView::parse(pbody, Some(pblocks.clone()))?);
            maps.push(smap);
            maps.push(pmap);
            blocks.push(sblocks);
            blocks.push(pblocks);
        }
        let huge = ids_bitmap(0, files.huge());
        let hidden = ids_bitmap(0, files.hidden());
        let base = Segment {
            _maps: maps,
            files,
            grams,
            symbols,
            spans,
            words,
            dgraph: None,
            first_id: 0,
            n_files: n,
            huge,
            hidden,
            corrupt: Default::default(),
            blocks,
        };
        // only the deltas the manifest names, in order, each of this build;
        // verified whole, as they are small and read at once
        let mut deltas = Vec::with_capacity(manifest.deltas as usize);
        let mut tomb = RoaringBitmap::new();
        let mut next = n;
        let mut prev_map: HashMap<u32, u32> = HashMap::new();
        let mut next_map: HashMap<u32, u32> = HashMap::new();
        for (f, p, seq) in delta_fs {
            let id = format::Ident {
                epoch: manifest.epoch,
                seq,
            };
            let (map, body, _) = map_checked(
                &f,
                format::COMP_DELTA,
                id,
                Advice::WillNeed,
                &manifest,
                &manifest.delta(seq),
                true,
            )
            .with_context(|| format!("delta {}", p.display()))?;
            let DeltaParts {
                files,
                grams,
                symbols,
                spans,
                dgraph,
                words,
                first_id,
                tomb: t,
            } = parse_delta(body).with_context(|| format!("delta {}", p.display()))?;
            if first_id != next {
                bail!(
                    "delta {} starts at id {first_id}, expected {next}",
                    p.display()
                );
            }
            let n = files.len() as u32;
            next = first_id + n;
            tomb |= t;
            if let Some(g) = &dgraph {
                for (local, &old) in g.prev.iter().enumerate() {
                    if old != NONE {
                        let id = first_id + local as u32;
                        prev_map.insert(id, old);
                        next_map.insert(old, id);
                    }
                }
            }
            let huge = ids_bitmap(first_id, files.huge());
            let hidden = ids_bitmap(first_id, files.hidden());
            deltas.push(Segment {
                _maps: vec![map],
                files,
                grams,
                symbols,
                spans,
                words,
                dgraph,
                first_id,
                n_files: n,
                huge,
                hidden,
                corrupt: Default::default(),
                blocks: Vec::new(),
            });
        }
        // the record this snapshot names, verified whole; without one the
        // index's coverage is unknown and requests it would decide scan
        let skipped = skipped_f.and_then(|f| {
            let m = map(&f, Advice::Sequential).ok()?;
            // a record's sequence is the publication that wrote it
            let id = format::Ident {
                epoch: manifest.epoch,
                seq: u32::from_le_bytes(m.get(32..36)?.try_into().ok()?),
            };
            let parts = format::check_ident(&m, format::COMP_SKIPPED, id).ok()?;
            verify(&parts, &f, &manifest, &manifest.skipped, true).ok()?;
            Some(m)
        });
        Ok(Index {
            dir: dir.to_path_buf(),
            manifest,
            base,
            deltas,
            tomb,
            graph_file,
            graph: OnceLock::new(),
            graph_bad: Default::default(),
            prev: prev_map,
            next: next_map,
            skipped,
        })
    }

    /// Next free file id for a new delta segment.
    pub fn next_id(&self) -> u32 {
        self.deltas
            .last()
            .map(|d| d.first_id + d.n_files)
            .unwrap_or(self.base.n_files)
    }

    pub fn segment_for(&self, id: u32) -> Option<&Segment> {
        if id < self.base.n_files {
            return Some(&self.base);
        }
        self.deltas
            .iter()
            .find(|d| id >= d.first_id && id < d.first_id + d.n_files)
    }
    /// Segment index (0 = base) for a file id.
    pub fn seg_index(&self, id: u32) -> Option<u8> {
        if id < self.base.n_files {
            return Some(0);
        }
        self.deltas
            .iter()
            .position(|d| id >= d.first_id && id < d.first_id + d.n_files)
            .map(|i| i as u8 + 1)
    }
    pub fn segment(&self, seg: u8) -> &Segment {
        if seg == 0 {
            &self.base
        } else {
            &self.deltas[seg as usize - 1]
        }
    }
    pub fn segments(&self) -> impl Iterator<Item = (u8, &Segment)> {
        std::iter::once((0u8, &self.base)).chain(
            self.deltas
                .iter()
                .enumerate()
                .map(|(i, d)| (i as u8 + 1, d)),
        )
    }

    /// The file's root-relative path bytes (`crate::rel`).
    pub fn path(&self, id: u32) -> Option<&[u8]> {
        self.segment_for(id)?.path(id)
    }
    pub fn rec(&self, id: u32) -> Option<&FileRec> {
        self.segment_for(id)?.rec(id)
    }
    pub fn is_live(&self, id: u32) -> bool {
        !self.tomb.contains(id) && self.segment_for(id).is_some()
    }
    /// What the walk left out, when this index recorded it.
    pub fn skipped(&self) -> Option<crate::skipped::Skipped> {
        crate::skipped::Skipped::from_file_bytes(self.skipped.as_deref()?)
    }

    /// The directories the walk could not list (`skipped::UNKNOWN`).
    pub fn unlisted_dirs(&self) -> Vec<Vec<u8>> {
        self.skipped
            .as_deref()
            .map(crate::skipped::unknown_dirs)
            .unwrap_or_default()
    }

    /// Is `rel` a directory the index walked?
    pub fn has_dir(&self, rel: &[u8]) -> bool {
        self.segments().any(|(_, seg)| {
            let fv = seg.files();
            fv.dirs().iter().any(|d| fv.dir_path(d) == rel)
        })
    }

    pub fn has_symbols(&self) -> bool {
        self.base.symbols.is_some()
    }
    /// Any segment hit an unreadable posting list during this query.
    pub fn corrupt(&self) -> bool {
        self.segments().any(|(_, s)| s.corrupt())
            || self.graph_bad.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Live file ids matching the plan: (base ∪ deltas) minus tombstones.
    /// Huge files have no grams and are always included so verification opens
    /// them (and counts them when they exceed the query's size limit).
    pub fn candidates(&self, q: &Q) -> RoaringBitmap {
        self.candidates_with(q, None)
    }

    /// `candidates`, answering from the word postings wherever a segment has
    /// them when `words` names the whole-word alternatives of the pattern
    /// (`plan::word_plan`); the trigram plan covers the rest.
    pub fn candidates_with(&self, q: &Q, words: Option<&[Vec<u8>]>) -> RoaringBitmap {
        let seg_cands = |seg: &Segment| -> RoaringBitmap {
            if let Some(alts) = words
                && let Some(bm) = seg.eval_words(alts)
            {
                return bm;
            }
            seg.eval(q).unwrap_or_else(|| seg.all())
        };
        let mut acc = seg_cands(&self.base);
        acc |= &self.base.huge;
        for d in &self.deltas {
            acc |= seg_cands(d);
            acc |= &d.huge;
        }
        acc -= &self.tomb;
        acc
    }

    /// Live files holding any of `alts` as a whole word, from the word postings
    /// alone (no huge files, no trigram fallback): empty when no indexed file
    /// has the word.
    pub fn word_candidates(&self, alts: &[Vec<u8>]) -> RoaringBitmap {
        let mut acc = RoaringBitmap::new();
        for (_, seg) in self.segments() {
            if let Some(bm) = seg.eval_words(alts) {
                acc |= bm;
            }
        }
        acc -= &self.tomb;
        acc
    }

    /// Indexed words that contain `needle` as a strict substring, with their
    /// document counts, most files first: the `related` line of a bare
    /// identifier query, without opening a file. One `memmem` pass over each
    /// segment's dictionary.
    pub fn words_containing(&self, needle: &str, limit: usize) -> Vec<(String, usize)> {
        let nb = needle.as_bytes();
        if nb.is_empty() {
            return Vec::new();
        }
        let finder = memchr::memmem::Finder::new(nb);
        let mut counts: HashMap<&[u8], usize> = HashMap::new();
        for (_, seg) in self.segments() {
            let Some((word_off, arena, wcounts)) = seg.words.as_ref().and_then(|w| w.dictionary())
            else {
                continue;
            };
            for h in finder.find_iter(arena) {
                let Some(i) = crate::words::word_at_offset(word_off, h) else {
                    continue;
                };
                // the hit must lie inside this word, and the word must be longer
                if h + nb.len() > word_off[i + 1] as usize {
                    continue;
                }
                let w = &arena[word_off[i] as usize..word_off[i + 1] as usize];
                if w == nb {
                    continue;
                }
                *counts.entry(w).or_default() += wcounts[i] as usize;
            }
        }
        let mut v: Vec<(String, usize)> = counts
            .into_iter()
            .map(|(w, c)| (String::from_utf8_lossy(w).into_owned(), c))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.truncate(limit);
        v
    }

    /// One pass over every segment's dictionary: `pick` chooses words by their
    /// bytes, and `take` gets each chosen word's file ids (tombstoned ids
    /// included). An unreadable dictionary or list marks its segment corrupt.
    pub fn scan_words<T>(
        &self,
        mut pick: impl FnMut(&[u8]) -> Option<T>,
        mut take: impl FnMut(T, &mut dyn Iterator<Item = u32>),
    ) {
        let corrupt = |seg: &Segment| {
            seg.corrupt
                .store(true, std::sync::atomic::Ordering::Relaxed)
        };
        for (_, seg) in self.segments() {
            let Some(wv) = seg.words.as_ref() else {
                continue;
            };
            let Some((word_off, arena, _)) = wv.dictionary() else {
                corrupt(seg);
                continue;
            };
            for (i, ends) in word_off.windows(2).enumerate() {
                let Some(w) = arena.get(ends[0] as usize..ends[1] as usize) else {
                    corrupt(seg);
                    break;
                };
                let Some(t) = pick(w) else { continue };
                match RoaringBitmap::deserialize_from(wv.posting_bytes(i)) {
                    Ok(bm) => take(t, &mut bm.into_iter()),
                    Err(_) => corrupt(seg),
                }
            }
        }
    }

    /// All live (searchable) file ids.
    pub fn live(&self) -> RoaringBitmap {
        self.candidates(&Q::All)
    }

    /// Number of live files, without materializing the set.
    pub fn live_count(&self) -> u64 {
        let mut dead = self.tomb.clone();
        for (_, seg) in self.segments() {
            dead |= &seg.hidden;
        }
        self.segments().map(|(_, s)| s.n_files as u64).sum::<u64>() - dead.len()
    }

    /// Iterate live (id, rel path, rec) in id order.
    pub fn live_files(&self) -> impl Iterator<Item = (u32, &[u8], &FileRec)> + '_ {
        self.live().into_iter().filter_map(move |id| {
            let seg = self.segment_for(id)?;
            let rec = seg.rec(id)?;
            Some((id, seg.files().path(rec), rec))
        })
    }

    /// Iterate every tracked, non-tombstoned file including tracked-only ones
    /// (ignore files), for the freshness check.
    pub fn tracked_files(&self) -> impl Iterator<Item = (u32, &[u8], &FileRec)> + '_ {
        self.segments().flat_map(move |(_, seg)| {
            let fv = seg.files();
            fv.recs().iter().enumerate().filter_map(move |(i, rec)| {
                let id = seg.first_id + i as u32;
                if self.tomb.contains(id) {
                    None
                } else {
                    Some((id, fv.path(rec), rec))
                }
            })
        })
    }

    /// The tracked, non-tombstoned files of the delta segments only: the
    /// files of `tracked_files` with an id past the base, without walking
    /// the base records.
    pub fn delta_files(&self) -> impl Iterator<Item = (u32, &[u8], &FileRec)> + '_ {
        self.deltas.iter().flat_map(move |seg| {
            let fv = seg.files();
            fv.recs().iter().enumerate().filter_map(move |(i, rec)| {
                let id = seg.first_id + i as u32;
                if self.tomb.contains(id) {
                    None
                } else {
                    Some((id, fv.path(rec), rec))
                }
            })
        })
    }

    // ---------------------------------------------------------------- symbols

    /// Symbols of a live file: (segment-local first symbol id, records).
    pub fn symbols_of(&self, id: u32) -> Option<(SymId, &[SymRec])> {
        let seg_i = self.seg_index(id)?;
        let seg = self.segment(seg_i);
        let sv = seg.symbols.as_ref()?;
        let (base, syms) = sv.symbols_of(id - seg.first_id);
        Some((
            SymId {
                seg: seg_i,
                idx: base,
            },
            syms,
        ))
    }
    pub fn sym(&self, s: SymId) -> Option<&SymRec> {
        self.segment(s.seg).symbols.as_ref()?.sym(s.idx)
    }
    pub fn sym_name(&self, s: SymId) -> &str {
        let seg = self.segment(s.seg);
        match (seg.symbols.as_ref(), self.sym(s)) {
            (Some(sv), Some(r)) => sv.name(r.name_id),
            _ => "",
        }
    }
    /// Absolute file id of a symbol.
    pub fn sym_file(&self, s: SymId) -> u32 {
        let seg = self.segment(s.seg);
        self.sym(s).map(|r| seg.first_id + r.file).unwrap_or(NONE)
    }
    pub fn sym_parent(&self, s: SymId) -> Option<SymId> {
        let r = self.sym(s)?;
        if r.parent == NONE {
            None
        } else {
            Some(SymId {
                seg: s.seg,
                idx: r.parent,
            })
        }
    }
    /// Names of supertypes of a symbol.
    pub fn sym_supers(&self, s: SymId) -> Vec<&str> {
        let seg = self.segment(s.seg);
        match (seg.symbols.as_ref(), self.sym(s)) {
            (Some(sv), Some(r)) => sv.supers_of(r).iter().map(|&n| sv.name(n)).collect(),
            _ => Vec::new(),
        }
    }
    /// Enclosing chain (outermost first) as (kind code, name).
    pub fn sym_chain(&self, s: SymId) -> Vec<(u8, &str)> {
        let mut v = Vec::new();
        let mut cur = Some(s);
        let mut guard = 0;
        while let Some(c) = cur {
            if let Some(r) = self.sym(c) {
                v.push((r.kind, self.sym_name(c)));
            }
            cur = self.sym_parent(c);
            guard += 1;
            if guard > 16 {
                break;
            }
        }
        v.reverse();
        v
    }
    /// Live symbols with exactly this name, best first per segment (base first).
    pub fn lookup(&self, name: &str) -> Vec<SymId> {
        let mut out = Vec::new();
        for (si, seg) in self.segments() {
            let Some(sv) = seg.symbols.as_ref() else {
                continue;
            };
            let Some(nid) = sv.find_name(name) else {
                continue;
            };
            for &idx in sv.syms_named(nid) {
                let Some(r) = sv.sym(idx) else { continue };
                if !self.tomb.contains(seg.first_id + r.file) {
                    out.push(SymId { seg: si, idx });
                }
            }
        }
        out
    }
    /// Innermost symbol containing byte `off` of file `id`.
    pub fn enclosing(&self, id: u32, off: u32) -> Option<SymId> {
        let seg_i = self.seg_index(id)?;
        let seg = self.segment(seg_i);
        let sv = seg.symbols.as_ref()?;
        sv.enclosing(id - seg.first_id, off)
            .map(|idx| SymId { seg: seg_i, idx })
    }
    /// Symbols whose supertypes include `name`.
    pub fn implementors(&self, name: &str) -> Vec<SymId> {
        let mut out = Vec::new();
        for (si, seg) in self.segments() {
            let Some(sv) = seg.symbols.as_ref() else {
                continue;
            };
            let Some(nid) = sv.find_name(name) else {
                continue;
            };
            for (idx, r) in sv.all_syms().iter().enumerate() {
                if r.super_len > 0
                    && sv.supers_of(r).contains(&nid)
                    && !self.tomb.contains(seg.first_id + r.file)
                {
                    out.push(SymId {
                        seg: si,
                        idx: idx as u32,
                    });
                }
            }
        }
        out
    }
    /// Name ids across segments that contain every split token of `tokens`; returns names.
    pub fn names_with_tokens(&self, tokens: &[String], limit: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (_, seg) in self.segments() {
            let Some(sv) = seg.symbols.as_ref() else {
                continue;
            };
            let mut acc: Option<Vec<u32>> = None;
            for t in tokens {
                let Some(ids) = sv.find_token(t) else {
                    acc = Some(Vec::new());
                    break;
                };
                acc = Some(match acc {
                    None => ids.to_vec(),
                    Some(a) => a
                        .iter()
                        .copied()
                        .filter(|x| ids.binary_search(x).is_ok())
                        .collect(),
                });
            }
            for nid in acc.unwrap_or_default() {
                let n = sv.name(nid).to_string();
                if !out.contains(&n) {
                    out.push(n);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }
    /// Names within Levenshtein distance `d` of `q` (bounded scan over the sorted name table).
    pub fn fuzzy_names(&self, q: &str, d: usize, limit: usize) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = Vec::new();
        let ql = q.len();
        for (_, seg) in self.segments() {
            let Some(sv) = seg.symbols.as_ref() else {
                continue;
            };
            for i in 0..sv.n_names() {
                let n = sv.name(i as u32);
                if n.len() + d < ql || n.len() > ql + d {
                    continue;
                }
                if let Some(dist) = levenshtein_bounded(q.as_bytes(), n.as_bytes(), d)
                    && dist > 0
                    && !out.iter().any(|(x, _)| x == n)
                {
                    out.push((n.to_string(), dist));
                }
            }
        }
        out.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        out.truncate(limit);
        out
    }

    // ---------------------------------------------------------------- spans

    /// Noncode span at (file, offset): (kind code 0 comment / 1 string / 2 docstring, start, end).
    pub fn noncode_at(&self, id: u32, off: u32) -> Option<(u8, u32, u32)> {
        let seg = self.segment_for(id)?;
        seg.spans.as_ref()?.noncode_at(id - seg.first_id, off)
    }
    pub fn import_at(&self, id: u32, off: u32) -> Option<&ImpRec> {
        let seg = self.segment_for(id)?;
        seg.spans.as_ref()?.import_at(id - seg.first_id, off)
    }
    pub fn imports_of(&self, id: u32) -> &[ImpRec] {
        match self.segment_for(id) {
            Some(seg) => seg
                .spans
                .as_ref()
                .map(|s| s.imports_of(id - seg.first_id))
                .unwrap_or(&[]),
            None => &[],
        }
    }
    pub fn import_raw(&self, id: u32, i: &ImpRec) -> &str {
        match self.segment_for(id) {
            Some(seg) => seg.spans.as_ref().map(|s| s.raw(i)).unwrap_or(""),
            None => "",
        }
    }

    // ---------------------------------------------------------------- graph

    pub fn graph(&self) -> Option<&GraphView<'_>> {
        crate::commit::assert_open();
        self.graph
            .get_or_init(|| {
                let (_, seq) = self.manifest.component(format::COMP_GRAPH)?;
                let id = format::Ident {
                    epoch: self.manifest.epoch,
                    seq,
                };
                // verified whole, on first use
                let checked = map_checked(
                    self.graph_file.as_ref()?,
                    format::COMP_GRAPH,
                    id,
                    Advice::WillNeed,
                    &self.manifest,
                    &self.manifest.component(format::COMP_GRAPH)?.0,
                    true,
                );
                let Ok((map, body, _)) = checked else {
                    self.graph_bad
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    return None;
                };
                let view = GraphView::parse(body).ok()?;
                Some((map, view))
            })
            .as_ref()
            .map(|(_, v)| v)
    }
    /// The oldest id in a file's version chain: the base id for a file that was
    /// edited since the build, else the id itself. Ids on one chain name the
    /// same path.
    pub fn canon(&self, mut id: u32) -> u32 {
        let mut guard = 0;
        while let Some(&p) = self.prev.get(&id) {
            id = p;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        id
    }
    /// The newest id in a file's version chain (live unless the file was deleted).
    pub fn latest(&self, mut id: u32) -> u32 {
        let mut guard = 0;
        while let Some(&n) = self.next.get(&id) {
            id = n;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        id
    }
    /// Live files imported by `id`: base edges for base files, the delta's
    /// own resolved edges for edited files, every target mapped to its newest
    /// live version. Borrows the CSR slice when no delta has been applied.
    pub fn out_edges(&self, id: u32) -> Cow<'_, [u32]> {
        let raw: &[u32] = if id < self.base.n_files {
            self.graph().map(|g| g.out(id)).unwrap_or(&[])
        } else {
            match self.segment_for(id) {
                Some(seg) => seg
                    .dgraph
                    .as_ref()
                    .map(|g| g.out(id - seg.first_id))
                    .unwrap_or(&[]),
                None => &[],
            }
        };
        if self.deltas.is_empty() {
            return Cow::Borrowed(raw);
        }
        let mut v: Vec<u32> = raw
            .iter()
            .map(|&t| self.latest(t))
            .filter(|&t| self.is_live(t))
            .collect();
        v.sort_unstable();
        v.dedup();
        Cow::Owned(v)
    }
    /// Live files importing `id`: base importers of its oldest version that
    /// were not edited since (their edited versions carry their own edges),
    /// plus every delta file whose edges reach any version of `id`.
    pub fn in_edges(&self, id: u32) -> Cow<'_, [u32]> {
        let root = self.canon(id);
        let base_in: &[u32] = if root < self.base.n_files {
            self.graph().map(|g| g.incoming(root)).unwrap_or(&[])
        } else {
            &[]
        };
        if self.deltas.is_empty() {
            return Cow::Borrowed(base_in);
        }
        let mut v: Vec<u32> = base_in
            .iter()
            .copied()
            .filter(|&f| self.is_live(f))
            .collect();
        for d in &self.deltas {
            if let Some(g) = &d.dgraph {
                for (local, to) in g.edges() {
                    let from = d.first_id + local;
                    if self.canon(to) == root && self.is_live(from) {
                        v.push(from);
                    }
                }
            }
        }
        v.sort_unstable();
        v.dedup();
        Cow::Owned(v)
    }
    /// Live files that *are* the module `name`: `…/name.ext` in a language
    /// with a grammar, or a directory module `…/name/{mod.rs,__init__.py,index.*}`.
    /// SCIP and agents both treat the file as the module's definition, so
    /// `def` lists them (ARCHITECTURE.md). Generic stems never match. One
    /// `memmem` pass over each segment's path arena, no per-file work.
    pub fn module_files(&self, name: &str, limit: usize) -> Vec<u32> {
        self.module_files_in(name, limit, false)
    }
    /// [`Self::module_files`], ignoring ASCII case.
    pub fn module_files_folded(&self, name: &str, limit: usize) -> Vec<u32> {
        self.module_files_in(&name.to_ascii_lowercase(), limit, true)
    }
    fn module_files_in(&self, name: &str, limit: usize, fold: bool) -> Vec<u32> {
        let mut out = Vec::new();
        if name.is_empty()
            || matches!(name, "mod" | "index" | "__init__" | "lib" | "main")
            || name.bytes().any(|b| b == b'/' || b == b'.')
        {
            return out;
        }
        let nb = name.as_bytes();
        let finder = memchr::memmem::Finder::new(nb);
        for (_, seg) in self.segments() {
            let fv = seg.files();
            let recs = fv.recs();
            let arena: Cow<[u8]> = if fold {
                Cow::Owned(fv.arena().to_ascii_lowercase())
            } else {
                Cow::Borrowed(fv.arena())
            };
            let arena = &arena[..];
            // overlapping hits: one straddling two paths must not hide a real one
            let mut from = 0;
            while let Some(off) = finder.find(&arena[from..]) {
                let h = from + off;
                from = h + 1;
                let after = h + nb.len();
                let Some(&sep) = arena.get(after) else {
                    continue;
                };
                if sep != b'.' && sep != b'/' {
                    continue;
                }
                // the file record holding this offset (records are in path order,
                // so their arena offsets ascend; directory paths between them fail
                // the range check)
                let i = recs.partition_point(|r| (r.path_off as usize) <= h);
                if i == 0 {
                    continue;
                }
                let r = &recs[i - 1];
                let (ps, pe) = (
                    r.path_off as usize,
                    r.path_off as usize + r.path_len as usize,
                );
                // the name and its separator lie inside this path, not the next one
                if after >= pe || (h > ps && arena[h - 1] != b'/') {
                    continue;
                }
                let rest = &arena[after..pe];
                let ok = if sep == b'.' {
                    !rest.contains(&b'/')
                        && Lang::from_path(crate::rel::as_path(fv.path(r))).has_grammar()
                } else {
                    matches!(
                        &rest[1..],
                        b"mod.rs"
                            | b"__init__.py"
                            | b"index.ts"
                            | b"index.tsx"
                            | b"index.js"
                            | b"index.jsx"
                            | b"index.mjs"
                            | b"index.cjs"
                    )
                };
                if !ok {
                    continue;
                }
                let id = seg.first_id + (i as u32 - 1);
                if self.is_live(id) && !seg.hidden().contains(id) && !out.contains(&id) {
                    out.push(id);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }
    /// Normalized PageRank of a file (0.5 when unknown).
    pub fn rank(&self, id: u32) -> f32 {
        match self.rec(id) {
            Some(r) if r.rank > 0 => (r.rank - 1) as f32 / 65534.0,
            _ => 0.5,
        }
    }
}

/// Levenshtein distance if ≤ `max`, else None (banded DP over bytes).
pub fn levenshtein_bounded(a: &[u8], b: &[u8], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(cur[j]);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let d = prev[b.len()];
    if d <= max { Some(d) } else { None }
}
