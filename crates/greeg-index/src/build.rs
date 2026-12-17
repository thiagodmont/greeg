//! Phase-1 build (ARCHITECTURE.md): walk, read with a small reader pool,
//! extract trigrams and words, merge per-thread maps, write roaring postings,
//! publish.

use crate::Index;
use crate::external;
use crate::format::{self, DirRec, FileRec, FileTable, NONE, is_ignore_file};
use crate::gram::{Dedup, fold_buf};
use crate::resolve::Resolver;
use crate::skipped::Skipped;
use crate::snapshot;
use crate::symtab::{DeltaGraphBuilder, FileExtract, GraphBuilder, SpanBuilder, SymBuilder};
use crate::tree::Tree;
use crate::words;
use crate::{Manifest, now_ms, read_manifest, write_manifest};
use anyhow::{Context, Result, bail};
use greeg_lang::sym;
use greeg_lang::{FileFlags, Lang, content_flags, path_flags};
use hashbrown::{HashMap, HashSet};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

pub const MAX_FILE: u64 = 4 << 20;

#[derive(Clone, Debug)]
pub struct BuildOpts {
    pub reader_threads: usize,
    pub quiet: bool,
    /// Stop after phase 1 (grams only).
    pub phase1_only: bool,
    /// Bytes of postings held across all workers before they spill to sorted
    /// segments (`external.rs`). Below it the build is the in-memory one.
    pub posting_budget: usize,
    /// Bytes per verified block of the base components (`integrity.rs`).
    pub block: usize,
}

impl Default for BuildOpts {
    fn default() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        BuildOpts {
            reader_threads: if cfg!(target_os = "macos") {
                cores.min(4)
            } else {
                cores
            },
            quiet: true,
            phase1_only: false,
            posting_budget: std::env::var("GREEG_BUILD_BUDGET_MB")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .map(|mb| mb << 20)
                .unwrap_or(external::DEFAULT_BUDGET),
            block: std::env::var("GREEG_BUILD_BLOCK_KIB")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&k| k > 0)
                .map(|k| k << 10)
                .unwrap_or(crate::integrity::BLOCK),
        }
    }
}

/// What a stat says about a file: its size, modification and change times,
/// inode and device. An edit that restores the size and mtime still moves the
/// ctime, and an atomic replace brings a new inode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub ino: u64,
    pub dev: u64,
}

impl Stamp {
    pub fn of(md: &fs::Metadata) -> Stamp {
        if fixed_identity() {
            return Stamp {
                size: md.len(),
                mtime_ns: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
                ..Default::default()
            };
        }
        Stamp {
            size: md.len(),
            mtime_ns: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
            ctime_ns: md.ctime() * 1_000_000_000 + md.ctime_nsec(),
            ino: md.ino(),
            dev: md.dev(),
        }
    }

    /// `of` for a stat made without `fs::Metadata` (`tree::Tree::stat`).
    // the field types differ between targets
    #[allow(clippy::unnecessary_cast)]
    pub fn of_stat(st: &crate::tree::Stat) -> Stamp {
        let stamp = Stamp {
            size: st.st_size as u64,
            mtime_ns: st.st_mtime as i64 * 1_000_000_000 + st.st_mtime_nsec as i64,
            ctime_ns: st.st_ctime as i64 * 1_000_000_000 + st.st_ctime_nsec as i64,
            ino: st.st_ino as u64,
            dev: st.st_dev as u64,
        };
        if fixed_identity() {
            return Stamp {
                size: stamp.size,
                mtime_ns: stamp.mtime_ns,
                ..Default::default()
            };
        }
        stamp
    }

    /// Equal, ignoring the inode and device when `no_ino`.
    pub fn same(&self, o: &Stamp, no_ino: bool) -> bool {
        self.size == o.size
            && self.mtime_ns == o.mtime_ns
            && self.ctime_ns == o.ctime_ns
            && (no_ino || (self.ino == o.ino && self.dev == o.dev))
    }

    /// A directory's entry list is unchanged: same mtime and change time
    /// (a restored mtime or a `chmod` moves the change time) and (unless
    /// `no_ino`) the same directory.
    pub fn same_dir(&self, o: &Stamp, no_ino: bool) -> bool {
        self.mtime_ns == o.mtime_ns
            && self.ctime_ns == o.ctime_ns
            && (no_ino || (self.ino == o.ino && self.dev == o.dev))
    }

    /// Differs only in inode or device.
    pub fn moved_only(&self, o: &Stamp) -> bool {
        self.same(o, true) && !self.same(o, false)
    }

    /// From when a write can no longer keep these timestamps, judged at
    /// `now_ns`, after the stat: 20 ms after the later of mtime and ctime for
    /// sub-second timestamps (coarse kernel clocks), 2 s when the file system
    /// records whole seconds. An mtime still ahead of `now_ns` was set, not
    /// written: a later write stamps the time it happens, which differs, so
    /// only the ctime counts then.
    pub fn trusted_from(&self, now_ns: i64) -> i64 {
        let whole = self.mtime_ns % 1_000_000_000 == 0 && self.ctime_ns % 1_000_000_000 == 0;
        let window = if whole { 2_000_000_000 } else { 20_000_000 };
        let mtime = if self.mtime_ns > now_ns {
            self.ctime_ns
        } else {
            self.mtime_ns
        };
        mtime.max(self.ctime_ns) + window
    }

    /// Read at `read_ns`, too soon for a later write to show in the stamp.
    pub fn racy(&self, read_ns: i64) -> bool {
        self.racy_at(read_ns, now_ns())
    }

    /// [`Stamp::racy`], judged at `now_ns`.
    pub fn racy_at(&self, read_ns: i64, now_ns: i64) -> bool {
        read_ns < self.trusted_from(now_ns)
    }
}

/// `GREEG_DEBUG_FIXED_STAMPS=1` records no change time, inode or device, so
/// the layout fingerprint test gets the same bytes on every machine.
pub(crate) fn fixed_identity() -> bool {
    static FIXED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FIXED.get_or_init(|| std::env::var_os("GREEG_DEBUG_FIXED_STAMPS").is_some())
}

pub(crate) fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub struct WalkedFile {
    pub rel: Vec<u8>,
    pub stamp: Stamp,
    pub dir: u32,
}

#[derive(Clone, Debug)]
pub struct WalkedDir {
    pub rel: Vec<u8>,
    pub stamp: Stamp,
}

/// A walker with scan-mode semantics (hidden skipped, ignore rules honoured)
/// that additionally yields ignore files (`.gitignore`, `.ignore`,
/// `.rgignore`) so the freshness check can see them change. They are stored
/// as tracked-only (`FileTable::hidden`) and never searched.
pub fn walker(path: &Path) -> ignore::WalkBuilder {
    walker_noting(path, None)
}

/// Paths a walker saw and left out for their hidden name.
pub(crate) type Noted = std::sync::Arc<Mutex<Vec<std::path::PathBuf>>>;

/// `walker` that also records the hidden entries it leaves out in `noted`.
/// The filter only sees entries no ignore rule excluded first.
pub(crate) fn walker_noting(path: &Path, noted: Option<Noted>) -> ignore::WalkBuilder {
    let mut wb = ignore::WalkBuilder::new(path);
    let owned = crate::owned_ids(None);
    wb.hidden(false).filter_entry(move |e| {
        if e.depth() == 0 {
            return true;
        }
        if crate::is_owned(&owned, e) {
            return false;
        }
        let name = e.file_name().as_bytes();
        let keep = !name.starts_with(b".")
            || (e.file_type().map(|t| t.is_file()).unwrap_or(false) && is_ignore_file(name));
        if !keep && let Some(n) = &noted {
            n.lock().unwrap().push(e.path().to_path_buf());
        }
        keep
    });
    wb
}

/// Walk `root` with the same ignore semantics as scan mode; returns files and
/// directories sorted by relative path, with the file's dir index resolved.
pub fn walk(root: &Path) -> Result<(Vec<WalkedFile>, Vec<WalkedDir>)> {
    walk_noting(root, None).map(|(files, dirs, _)| (files, dirs))
}

/// Out of descriptors or memory: what is read then is not what is there.
pub fn exhausted(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::OutOfMemory
        || matches!(
            e.raw_os_error(),
            Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
        )
}

/// What a walk below `root` could not read: the directories to list again
/// (`UNKNOWN` in the skipped record), whether it ran out of resources, and
/// whether an error named no path, so what it missed is unknown.
#[derive(Default)]
pub(crate) struct WalkErrors {
    pub unlisted: Unlisted,
    pub exhausted: bool,
    pub unplaced: bool,
}

impl WalkErrors {
    /// The walk may have missed files it cannot name: a build must not
    /// publish it, nor a check its changes.
    pub(crate) fn lost(&self) -> bool {
        self.exhausted || self.unplaced
    }

    /// An error the walk that started at `start` yielded: for a directory
    /// it could not list, or an ignore file it could not read in one.
    pub(crate) fn note(&mut self, root: &Path, start: &Path, e: &ignore::Error) {
        fn leaves<'a>(
            e: &'a ignore::Error,
            path: Option<&'a Path>,
            f: &mut dyn FnMut(Option<&'a Path>, &'a ignore::Error),
        ) {
            match e {
                ignore::Error::Partial(es) => es.iter().for_each(|x| leaves(x, path, f)),
                ignore::Error::WithPath { path, err } => leaves(err, Some(path), f),
                ignore::Error::WithDepth { err, .. }
                | ignore::Error::WithLineNumber { err, .. } => leaves(err, path, f),
                _ => f(path, e),
            }
        }
        leaves(e, None, &mut |path, leaf| {
            let Some(io) = leaf.io_error() else { return };
            if exhausted(io) {
                self.exhausted = true;
            }
            // an error partway through a listing names no directory
            let Some(path) = path else {
                self.unplaced = true;
                return;
            };
            // ignore inputs outside the walk are tracked by their digest
            if !path.starts_with(start) {
                return;
            }
            let mut rel = crate::rel::of(root, path);
            if is_ignore_file(&rel) {
                rel = crate::rel::parent(&rel).to_vec();
            }
            self.unlisted.insert(rel);
        });
    }

    /// An entry at `path` whose metadata could not be read: its directory is
    /// listed again.
    pub(crate) fn note_entry(&mut self, root: &Path, path: &Path, e: &std::io::Error) {
        self.exhausted |= exhausted(e);
        let rel = crate::rel::of(root, path);
        self.unlisted.insert(crate::rel::parent(&rel).to_vec());
    }
}

/// `walk` that also lists what it skipped inside the directories it walked.
/// The listing runs on its own thread (it reads every directory again), so
/// a build overlaps it with extraction; join the handle before publishing.
pub fn walk_with_skipped(
    root: &Path,
) -> Result<(
    Vec<WalkedFile>,
    Vec<WalkedDir>,
    std::thread::JoinHandle<Skipped>,
)> {
    let noted = Noted::default();
    let (files, dirs, unlisted) = walk_noting(root, Some(noted.clone()))?;
    let noted: Vec<Vec<u8>> = noted
        .lock()
        .unwrap()
        .iter()
        .map(|p| crate::rel::of(root, p))
        .collect();
    let kept: Vec<Vec<u8>> = files
        .iter()
        .map(|f| f.rel.clone())
        .chain(dirs.iter().map(|d| d.rel.clone()))
        .collect();
    let n_files = files.len();
    let root = root.to_path_buf();
    let listing = std::thread::spawn(move || {
        let hidden: HashSet<&[u8]> = noted.iter().map(Vec::as_slice).collect();
        let dirs: Vec<&[u8]> = kept[n_files..].iter().map(Vec::as_slice).collect();
        let kept: HashSet<&[u8]> = kept.iter().map(Vec::as_slice).collect();
        let unlisted: HashSet<&[u8]> = unlisted.iter().map(Vec::as_slice).collect();
        let mut skipped = Skipped::default();
        skipped.update(&crate::skipped::list(
            &root, &dirs, &kept, &hidden, &unlisted,
        ));
        skipped
    });
    Ok((files, dirs, listing))
}

/// Directories a walk could not list, relative to its root.
type Unlisted = HashSet<Vec<u8>>;

/// The walk, and the directories it could not list. Running out of
/// descriptors or memory fails it: the files it misses would look ignored.
fn walk_noting(
    root: &Path,
    noted: Option<Noted>,
) -> Result<(Vec<WalkedFile>, Vec<WalkedDir>, Unlisted)> {
    type Files = Vec<(Vec<u8>, Stamp)>;
    let errors: Mutex<WalkErrors> = Mutex::default();
    let out: Mutex<(Files, Vec<WalkedDir>)> =
        Mutex::new((Vec::with_capacity(4096), Vec::with_capacity(512)));
    struct Local<'a> {
        f: Files,
        d: Vec<WalkedDir>,
        out: &'a Mutex<(Files, Vec<WalkedDir>)>,
    }
    impl Local<'_> {
        fn flush(&mut self) {
            let mut g = self.out.lock().unwrap();
            g.0.append(&mut self.f);
            g.1.append(&mut self.d);
        }
    }
    impl Drop for Local<'_> {
        fn drop(&mut self) {
            self.flush();
        }
    }
    let wb = walker_noting(root, noted).build_parallel();
    let errors_ref = &errors;
    wb.run(|| {
        let mut local = Local {
            f: Vec::new(),
            d: Vec::new(),
            out: &out,
        };
        Box::new(move |entry| {
            let e = match entry {
                Ok(e) => e,
                Err(err) => {
                    errors_ref.lock().unwrap().note(root, root, &err);
                    return ignore::WalkState::Continue;
                }
            };
            let rel = crate::rel::of(root, e.path());
            let md = match e.metadata() {
                Ok(md) => md,
                Err(err) => {
                    if let Some(io) = err.io_error() {
                        errors_ref.lock().unwrap().note_entry(root, e.path(), io);
                    }
                    return ignore::WalkState::Continue;
                }
            };
            match e.file_type() {
                Some(t) if t.is_dir() => local.d.push(WalkedDir {
                    rel,
                    stamp: Stamp::of(&md),
                }),
                Some(t) if t.is_file() => local.f.push((rel, Stamp::of(&md))),
                _ => {}
            }
            if local.f.len() + local.d.len() >= 512 {
                local.flush();
            }
            ignore::WalkState::Continue
        })
    });
    let errors = errors.into_inner().unwrap();
    if errors.exhausted {
        bail!(
            "ran out of open files or memory while walking {}: an index would miss files; raise the limit (`ulimit -n`) and retry",
            root.display()
        );
    }
    if errors.unplaced {
        bail!(
            "a directory under {} could not be read to the end: an index would miss files",
            root.display()
        );
    }
    let (mut files, mut dirs) = out.into_inner().unwrap();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.sort_by(|a, b| a.rel.cmp(&b.rel));
    let files: Vec<WalkedFile> = {
        let dir_index: HashMap<&[u8], u32> = dirs
            .iter()
            .enumerate()
            .map(|(i, d)| (d.rel.as_slice(), i as u32))
            .collect();
        files
            .into_iter()
            .map(|(rel, stamp)| {
                let dir = *dir_index.get(crate::rel::parent(&rel)).unwrap_or(&0);
                WalkedFile { rel, stamp, dir }
            })
            .collect()
    };
    Ok((files, dirs, errors.unlisted))
}

/// Per-file extraction record.
pub struct Extracted {
    pub flags: FileFlags,
    pub grams: Vec<u32>,
    /// What the read saw; `None` when the file was not read.
    pub read: Option<Capture>,
    /// Why a read failed, when one did.
    pub unread: Option<Unread>,
}

const EXHAUSTED_READ: &str = "ran out of open files or memory while reading the tree: an index would miss files; raise the limit (`ulimit -n`) and retry";

/// Why a file the walk saw could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    /// As it is (gone, no permission, not a regular file): a scan skips it too.
    Skipped,
    /// A failure that may pass (`EIO`, `ESTALE`): the next check reads it again.
    Retry,
    /// Out of descriptors or memory: a build fails rather than publish.
    Exhausted,
}

impl Unread {
    fn of(e: &std::io::Error) -> Unread {
        if exhausted(e) {
            return Unread::Exhausted;
        }
        match e.raw_os_error() {
            None => Unread::Skipped,
            Some(
                libc::ENOENT
                | libc::ENOTDIR
                | libc::ELOOP
                | libc::EACCES
                | libc::EPERM
                | libc::EISDIR
                | libc::ENXIO,
            ) => Unread::Skipped,
            Some(_) => Unread::Retry,
        }
    }
}

/// The stamp of a file as it was read: taken from the open descriptor before
/// the read, so it describes the bytes indexed.
#[derive(Clone, Copy, Debug)]
pub struct Capture {
    pub stamp: Stamp,
    /// The file changed during the read, or since the walk saw it.
    pub changed: bool,
    /// The stamp was too recent to trust (`Stamp::racy`): the hash of the
    /// bytes read, for a build to verify once the timestamps have moved on.
    pub racy: Option<blake3::Hash>,
}

/// Lets tests act while a file is being read, by its name.
#[cfg(test)]
fn read_hook(tree: &Tree, rel: &[u8]) {
    let path = &tree.path().join(crate::rel::as_path(rel));
    if path.ends_with("changes-during-read.txt") {
        fs::write(path, "omega\n").unwrap();
    } else if path.ends_with("slow-read.txt") {
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}

/// A read failure tests inject, by the file's name.
#[cfg(test)]
fn read_failure(rel: &[u8]) -> Option<std::io::Error> {
    let raw = match crate::rel::file_name(rel) {
        b"eio-read.txt" => libc::EIO,
        b"emfile-read.txt" => libc::EMFILE,
        _ => return None,
    };
    Some(std::io::Error::from_raw_os_error(raw))
}

/// Read `rel` (at most `MAX_FILE + 1` bytes) into `buf`, sized from the
/// walk's size so the read needs one allocation and no probing.
fn read_file(tree: &Tree, rel: &[u8], walk: &Stamp, buf: &mut Vec<u8>) -> std::io::Result<Capture> {
    use std::io::Read;
    buf.clear();
    buf.reserve((walk.size as usize).min(MAX_FILE as usize + 1) + 1);
    #[cfg(test)]
    if let Some(e) = read_failure(rel) {
        return Err(e);
    }
    let f = tree.open_file(rel)?;
    let started = now_ns();
    let before = Stamp::of(&f.metadata()?);
    (&f).take(MAX_FILE + 1).read_to_end(buf)?;
    #[cfg(test)]
    read_hook(tree, rel);
    let after = Stamp::of(&f.metadata()?);
    // the inode is compared only on the one descriptor: a path's stat and a
    // descriptor's can disagree on it where inode numbers are not kept, and
    // a replacement since the walk moves the ctime anyway
    let changed = !before.same(&after, false) || !before.same(walk, true);
    let racy = !changed && before.racy(started);
    Ok(Capture {
        stamp: before,
        changed,
        racy: racy.then(|| blake3::hash(buf)),
    })
}

/// The stamp and `STAMP_*` flags to record for a file the walk saw as
/// `walk`. A file that was not read keeps the walk's stamp, checked against
/// `walked_ns`, a time no later than the walk's stat, and is read again by
/// the next check when its read may yet succeed.
pub(crate) fn recorded(
    walk: &Stamp,
    read: Option<&Capture>,
    unread: Option<Unread>,
    walked_ns: i64,
) -> (Stamp, u8) {
    let (stamp, recheck) = match read {
        Some(c) => (c.stamp, c.changed || c.racy.is_some()),
        None => (*walk, unread == Some(Unread::Retry) || walk.racy(walked_ns)),
    };
    (stamp, if recheck { format::STAMP_RECHECK } else { 0 })
}

pub(crate) fn file_rec(
    (path_off, path_len): (u32, u16),
    rel: &[u8],
    dir: u32,
    flags: u16,
    rank: u16,
    (stamp, stamp_flags): (Stamp, u8),
) -> FileRec {
    FileRec {
        path_off,
        path_len,
        lang: Lang::from_path(crate::rel::as_path(rel)).code(),
        stamp_flags,
        dir,
        flags,
        rank,
        size: stamp.size,
        mtime_ns: stamp.mtime_ns,
        ctime_ns: stamp.ctime_ns,
        ino: stamp.ino,
        dev: stamp.dev,
    }
}

/// A directory's record, listed at `listed_ns` or later.
pub(crate) fn dir_rec((path_off, path_len): (u32, u16), stamp: &Stamp, listed_ns: i64) -> DirRec {
    DirRec {
        path_off,
        path_len,
        // a gone directory has no stamp to trust: it is listed when it returns
        flags: if *stamp == Stamp::default() || stamp.racy(listed_ns) {
            format::STAMP_RECHECK as u16
        } else {
            0
        },
        mtime_ns: stamp.mtime_ns,
        ctime_ns: stamp.ctime_ns,
        ino: stamp.ino,
        dev: stamp.dev,
    }
}

/// Settle a racy capture (`Capture::racy`): once its timestamps can no
/// longer be reused, re-read the file and clear the doubt when its stamp and
/// bytes still match what was indexed; otherwise it stays `changed`, for the
/// next check to re-extract. Waits at most `max_wait_ns`; a longer wait (a
/// file system with whole-second timestamps, inside a query) leaves the
/// capture racy.
fn settle_racy(tree: &Tree, rel: &[u8], c: &mut Capture, max_wait_ns: i64, buf: &mut Vec<u8>) {
    use std::io::Read;
    let Some(hash) = c.racy else { return };
    let now = now_ns();
    let wait = c.stamp.trusted_from(now) - now;
    if wait > max_wait_ns {
        return;
    }
    if wait > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(wait as u64));
    }
    let same = (|| {
        let f = tree.open_file(rel).ok()?;
        let now = Stamp::of(&f.metadata().ok()?);
        buf.clear();
        (&f).take(MAX_FILE + 1).read_to_end(buf).ok()?;
        Some(now.same(&c.stamp, true) && blake3::hash(buf) == hash)
    })()
    .unwrap_or(false);
    c.changed |= !same;
    c.racy = None;
}

/// A build waits out whole-second timestamps too; a query's delta does not.
const BUILD_RACY_WAIT: i64 = 2_000_000_000;
const DELTA_RACY_WAIT: i64 = 25_000_000;

/// Read one file and extract its grams and flags. `buf` and `dd` are reused.
pub fn extract_file(
    tree: &Tree,
    rel: &[u8],
    walk: &Stamp,
    buf: &mut Vec<u8>,
    dd: &mut Dedup,
    grams: &mut Vec<u32>,
) -> Extracted {
    extract_file_with(tree, rel, walk, buf, dd, grams, |_, _| ()).0
}

/// `extract_file`, calling `hook(rel, bytes)` on the unfolded content before
/// gram extraction so a second extractor (symbols) needs no second read.
fn extract_file_with<T: Default>(
    tree: &Tree,
    rel: &[u8],
    walk: &Stamp,
    buf: &mut Vec<u8>,
    dd: &mut Dedup,
    grams: &mut Vec<u32>,
    hook: impl FnOnce(&[u8], &[u8]) -> T,
) -> (Extracted, T) {
    let mut flags = path_flags(&crate::rel::display(rel));
    grams.clear();
    if walk.size > MAX_FILE {
        flags.set(FileFlags::HUGE);
        return (
            Extracted {
                flags,
                grams: Vec::new(),
                read: None,
                unread: None,
            },
            T::default(),
        );
    }
    // ignore files are read only for their stamp: they are never searched
    let (read, unread) = match read_file(tree, rel, walk, buf) {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(Unread::of(&e))),
    };
    if read.is_none() || is_ignore_file(rel) {
        return (
            Extracted {
                flags,
                grams: Vec::new(),
                read,
                unread,
            },
            T::default(),
        );
    }
    greeg_lang::transcode_utf16(buf);
    let cf = content_flags(&buf[..buf.len().min(65536)], buf.len() as u64);
    flags.0 |= cf.0;
    if flags.has(FileFlags::BINARY | FileFlags::HUGE) {
        return (
            Extracted {
                flags,
                grams: Vec::new(),
                read,
                unread: None,
            },
            T::default(),
        );
    }
    let t = hook(rel, buf);
    fold_buf(buf);
    dd.extract(buf, grams);
    (
        Extracted {
            flags,
            grams: std::mem::take(grams),
            read,
            unread: None,
        },
        t,
    )
}

/// Add the words of `src` to `sink` for file `id`, deduplicated per file: the
/// words of one file arrive together, so a word already carrying `id` last was
/// seen in this file. Ids need not be globally monotonic (a worker takes
/// whichever chunk rayon hands it), which is why the dedup is per key and the
/// lists are sorted before they are serialized.
fn push_words(sink: &mut external::Sink<Vec<u8>>, src: &[u8], id: u32) {
    words::for_each_word(src, |w| sink.push_bytes(w, id));
}

/// Add the words of `src` to a plain map for `id`, for the delta path: a delta
/// holds the files of one edit burst, so it is never near the build budget and
/// has no reason to spill.
fn push_words_map(map: &mut HashMap<Vec<u8>, Vec<u32>>, src: &[u8], id: u32) {
    words::for_each_word(src, |w| match map.get_mut(w) {
        Some(v) => {
            if v.last() != Some(&id) {
                v.push(id);
            }
        }
        None => {
            map.insert(w.to_vec(), vec![id]);
        }
    });
}

/// Sorted (word, document count, serialized bitmap) entries of a word map.
fn word_entries(map: HashMap<Vec<u8>, Vec<u32>>) -> Vec<(Vec<u8>, u32, Vec<u8>)> {
    let mut entries: Vec<(Vec<u8>, Vec<u32>)> = map.into_iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    entries
        .into_iter()
        .map(|(w, v)| {
            let (c, b) = posting_bytes(v);
            (w, c, b)
        })
        .collect()
}

/// Serialize one posting list the way both components want it: a roaring
/// bitmap over the file ids, with the document count beside it.
fn posting_bytes(mut v: Vec<u32>) -> (u32, Vec<u8>) {
    v.sort_unstable();
    v.dedup();
    let bm = RoaringBitmap::from_sorted_iter(v.iter().copied()).unwrap();
    let mut out = Vec::with_capacity(bm.serialized_size());
    bm.serialize_into(&mut out).unwrap();
    (v.len() as u32, out)
}

/// How many entries the merge hands to rayon at a time. Large enough that the
/// parallel serialization has work, small enough that the batch is a rounding
/// error against the budget.
const MERGE_BATCH: usize = 4096;
/// The in-memory path's batch: its posting lists are all held already, so a
/// larger batch costs only its bitmaps, and enters rayon less often.
const MEMORY_BATCH: usize = 1 << 16;

/// Hand every key's document count and serialized bitmap to `add`, in
/// ascending key order, from whichever shape the workers ended in. `Memory`
/// merges the worker maps and sorts; `Segments` is the streaming k-way merge.
/// Either way a batch ([`MEMORY_BATCH`] entries in memory, [`MERGE_BATCH`]
/// from segments) is serialized in parallel and handed over before the next,
/// so no more than a batch of bitmaps is held beside what `add` keeps.
fn postings_into<K: external::Key>(
    p: external::Postings<K>,
    mut add: impl FnMut(K, u32, &[u8]),
) -> Result<()> {
    let mut serialize = |batch: Vec<(K, Vec<u32>)>| {
        let done: Vec<(K, u32, Vec<u8>)> = batch
            .into_par_iter()
            .map(|(k, v)| {
                let (c, b) = posting_bytes(v);
                (k, c, b)
            })
            .collect();
        for (k, c, b) in done {
            add(k, c, &b);
        }
    };
    match p {
        external::Postings::Memory(mut maps) => {
            maps.sort_by_key(|m| std::cmp::Reverse(m.len()));
            let mut merged = maps.pop().unwrap_or_default();
            for m in maps {
                for (k, mut v) in m {
                    merged.entry(k).or_default().append(&mut v);
                }
            }
            let mut entries: Vec<(K, Vec<u32>)> = merged.into_iter().collect();
            entries.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut it = entries.into_iter();
            loop {
                let batch: Vec<(K, Vec<u32>)> = it.by_ref().take(MEMORY_BATCH).collect();
                if batch.is_empty() {
                    break;
                }
                serialize(batch);
            }
            Ok(())
        }
        external::Postings::Segments(segs) => {
            external::stream_batches::<K>(&segs, MERGE_BATCH, |batch| {
                serialize(batch);
                Ok(())
            })
        }
    }
}

/// Build phase 1 into `dir`. Returns the manifest written.
pub fn build(root: &Path, dir: &Path, opts: &BuildOpts) -> Result<Manifest> {
    // fault injection for the failed-build tests
    if std::env::var_os("GREEG_DEBUG_BUILD_FAIL").is_some() {
        bail!("build failed on request (GREEG_DEBUG_BUILD_FAIL)");
    }
    let t0 = Instant::now();
    crate::create_private_dir(dir)?;
    crate::write_owner(dir)?;
    // before the walk: a root replaced during the build must not match it
    let root_id = crate::RootId::of(root).context("root identity")?;
    let tree = Tree::open(root).context("open the root")?;
    let (fsevents_id, fsevents_uuid) = crate::fresh::fsevents_cursor(root);
    // before the walk, so a change made during it shows up at the next check
    let ignore_inputs = crate::ignores::digest(root);
    let walked_ns = now_ns();
    let (walked, dirs, skipped) = walk_with_skipped(root)?;
    AFTER_WALK.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f()
        }
    });
    let walk_ms = t0.elapsed().as_secs_f64() * 1e3;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.reader_threads)
        .build()?;
    let source_bytes = std::sync::atomic::AtomicU64::new(0);
    type Flags = Vec<(u32, u16, Option<Capture>, Option<Unread>)>;
    // Postings accumulate against a byte budget shared across the workers and
    // spill to sorted segments when it is reached (`external.rs`, which
    // carries the measurements). A tree that never reaches it never spills
    // and takes the in-memory path unchanged.
    let scratch = external::Scratch::new(dir)?;
    // one accumulator per chunk, and every chunk's accumulator stays alive
    // until the merge, so the budget divides by the chunk count and not by the
    // thread count: the ceiling is what is held at once, not what is running.
    let n_chunks = (opts.reader_threads * 4).max(1);
    let per_chunk = (opts.posting_budget / n_chunks).max(64 << 10);
    type Parts = (
        Flags,
        Vec<external::Part<u32>>,
        Vec<external::Part<Vec<u8>>>,
    );
    let (flags_by_id, gram_parts, word_parts): Parts = pool.install(|| {
        // one accumulator per chunk (a few per thread), not per rayon split:
        // each carries a 2 MiB dedup bitset and a 32k-entry map
        let chunk = walked.len().div_ceil(n_chunks).max(1);
        walked
            .par_chunks(chunk)
            .enumerate()
            .map(|(ci, ws)| -> Result<_> {
                let mut fl: Flags = Vec::with_capacity(ws.len());
                let mut sink: external::Sink<u32> =
                    external::Sink::new(&scratch.dir, "g", ci, per_chunk, 1 << 15);
                let mut wsink: external::Sink<Vec<u8>> =
                    external::Sink::new(&scratch.dir, "w", ci, per_chunk, 1 << 14);
                let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
                let mut dd = Dedup::new();
                let mut grams: Vec<u32> = Vec::with_capacity(8192);
                for (j, w) in ws.iter().enumerate() {
                    let id = (ci * chunk + j) as u32;
                    // words come from the unfolded bytes (case-sensitive keys),
                    // deduplicated per file by the last id pushed
                    let (ex, ()) = extract_file_with(
                        &tree,
                        &w.rel,
                        &w.stamp,
                        &mut buf,
                        &mut dd,
                        &mut grams,
                        |_, src| push_words(&mut wsink, src, id),
                    );
                    if !ex.grams.is_empty() {
                        source_bytes
                            .fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    for &g in &ex.grams {
                        sink.push(&g, id);
                    }
                    grams = ex.grams;
                    if ex.unread == Some(Unread::Exhausted) {
                        bail!(EXHAUSTED_READ);
                    }
                    fl.push((id, ex.flags.0, ex.read, ex.unread));
                    // only ever between files: a file's postings must not be
                    // split across a spill, or the per-file dedup breaks
                    sink.spill_if_full()?;
                    wsink.spill_if_full()?;
                }
                Ok((fl, vec![sink.finish()?], vec![wsink.finish()?]))
            })
            .try_reduce(
                || (Vec::new(), Vec::new(), Vec::new()),
                |(mut fa, mut ma, mut wa), (mut fb, mut mb, mut wb)| {
                    fa.append(&mut fb);
                    ma.append(&mut mb);
                    wa.append(&mut wb);
                    Ok((fa, ma, wa))
                },
            )
    })?;
    let extract_ms = t0.elapsed().as_secs_f64() * 1e3 - walk_ms;

    // postings: merged, serialized and released one component at a time, so
    // the peak carries one component's entries and one component's bytes
    // rather than both components' of each, and nothing survives into phase 2
    let gram_postings = external::collect(gram_parts, &scratch.dir, "g")?;
    let word_postings = external::collect(word_parts, &scratch.dir, "w")?;
    let spilled = matches!(gram_postings, external::Postings::Segments(_))
        || matches!(word_postings, external::Postings::Segments(_));
    let mut grams = format::GramsBuilder::default();
    postings_into(gram_postings, |k, c, b| grams.push(k, c, b))?;
    let n_grams = grams.len();
    let grams = grams.finish();
    let mut words = words::WordsBuilder::default();
    postings_into(word_postings, |k: Vec<u8>, c, b| words.push(&k, c, b))?;
    let n_words = words.len();
    let words = words.finish();
    drop(scratch);

    // file table
    let mut ft = FileTable::default();
    let mut flags_sorted = flags_by_id;
    flags_sorted.sort_unstable_by_key(|(id, _, _, _)| *id);
    let mut again = Vec::new();
    for (id, _, c, _) in &mut flags_sorted {
        if let Some(c) = c {
            settle_racy(
                &tree,
                &walked[*id as usize].rel,
                c,
                BUILD_RACY_WAIT,
                &mut again,
            );
        }
    }
    for (i, w) in walked.iter().enumerate() {
        let at = ft.intern(&w.rel);
        let (flags, read, unread) = flags_sorted
            .get(i)
            .map(|(_, f, r, u)| (*f, r.as_ref(), *u))
            .unwrap_or((0, None, None));
        let rec = file_rec(
            at,
            &w.rel,
            w.dir,
            flags,
            0,
            recorded(&w.stamp, read, unread, walked_ns),
        );
        ft.push_file(&w.rel, rec);
    }
    for d in &dirs {
        let at = ft.intern(&d.rel);
        ft.dirs.push(dir_rec(at, &d.stamp, walked_ns));
    }

    // publish under the writer lock into this build's own directory:
    // components, then the manifest; the previous build's directory, deltas
    // included, is retired (`snapshot.rs`), so readers of the old manifest
    // can still open all of it
    let lock = crate::lock::writer(dir)?;
    let previous = read_manifest(dir);
    let generation = previous.as_ref().map(|m| m.generation + 1).unwrap_or(1);
    let epoch = snapshot::new_epoch(previous.as_ref(), generation);
    crate::create_private_dir(&dir.join(snapshot::gen_dir(epoch)))?;
    let mut m = Manifest {
        format: crate::FORMAT_VERSION,
        epoch,
        seq: snapshot::SEQ_PHASE1,
        components: snapshot::Components {
            files: snapshot::SEQ_PHASE1,
            grams: snapshot::SEQ_PHASE1,
            words: snapshot::SEQ_PHASE1,
            ..Default::default()
        },
        ..Default::default()
    };
    let id = format::Ident {
        epoch,
        seq: snapshot::SEQ_PHASE1,
    };
    let mut roots = std::collections::BTreeMap::new();
    let mut publish = |comp: u8, body: &[&[u8]]| -> Result<()> {
        let name = m.named(comp, snapshot::SEQ_PHASE1);
        let root = format::write_atomic_pieces(&dir.join(&name), comp, id, body, opts.block)?;
        roots.insert(name, root);
        Ok(())
    };
    publish(format::COMP_GRAMS, &grams.pieces())?;
    drop(grams);
    publish(format::COMP_WORDS, &words.pieces())?;
    drop(words);
    publish(format::COMP_FILES, &[&ft.serialize()])?;
    let skipped = skipped
        .join()
        .map_err(|_| anyhow::anyhow!("listing skipped entries panicked"))?;
    let skipped_name = m.named(format::COMP_SKIPPED, snapshot::SEQ_PHASE1);
    roots.insert(
        skipped_name.clone(),
        skipped.write(&dir.join(&skipped_name), id)?,
    );
    let now = now_ms();
    let (retired, due) = snapshot::retire(
        previous
            .as_ref()
            .map(|p| &p.retired[..])
            .unwrap_or_default(),
        previous.iter().map(|p| snapshot::gen_dir(p.epoch)),
        now,
    );
    m = Manifest {
        root: root.to_string_lossy().into_owned(),
        root_id,
        generation,
        retired,
        roots,
        phase1: true,
        phase2: false,
        phase1_only: opts.phase1_only,
        symbols: 0,
        edges: 0,
        parse_fallbacks: 0,
        phase2_ms: 0.0,
        files: walked.len() as u32,
        dirs: dirs.len() as u32,
        source_bytes: source_bytes.load(std::sync::atomic::Ordering::Relaxed),
        built_unix_ms: now_ms(),
        build_ms: t0.elapsed().as_secs_f64() * 1e3,
        peak_rss: crate::peak_rss_bytes().unwrap_or(0),
        spilled,
        fsevents_id,
        fsevents_uuid,
        // what the walk saw, not what changed while the build ran
        verified_unix_ms: (walked_ns / 1_000_000) as u64,
        deltas: 0,
        tombstones: 0,
        ignore_inputs,
        skipped: skipped_name,
        // the file system does not change with a rebuild
        stamp_mode: previous.map(|m| m.stamp_mode).unwrap_or_default(),
        derivation: crate::derive::derivation().to_string(),
        languages: crate::derive::language_keys(),
        ..m
    };
    write_manifest(dir, &m)?;
    snapshot::clean(dir, &m, &due, true, now);
    crate::legacy::clean(crate::repo_of(dir), now_ms());
    drop(lock);
    if !opts.quiet {
        eprintln!(
            "greeg index: {} files, {} dirs, {:.1} MB source; walk {:.0} ms, extract {:.0} ms, total {:.0} ms; {} grams, {} words; {} postings, peak RSS {}",
            walked.len(),
            dirs.len(),
            m.source_bytes as f64 / 1e6,
            walk_ms,
            extract_ms,
            m.build_ms,
            n_grams,
            n_words,
            if spilled { "spilled" } else { "in-memory" },
            crate::fmt_bytes(m.peak_rss)
        );
    }
    AFTER_PHASE1.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f()
        }
    });
    if opts.phase1_only {
        return Ok(m);
    }
    phase2(root, dir, &mut ft, &walked, &mut m, opts)?;
    Ok(m)
}

thread_local! {
    static AFTER_WALK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_PHASE1: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` after the walk of every build on this thread: a writer racing the
/// build in tests.
#[doc(hidden)]
pub fn after_walk_on_this_thread(f: Option<Box<dyn FnMut()>>) {
    AFTER_WALK.with(|h| *h.borrow_mut() = f);
}

/// Run `f` between the two publications of every build on this thread: a
/// reader racing phase 2 in tests.
#[doc(hidden)]
pub fn after_phase1_on_this_thread(f: Option<Box<dyn FnMut()>>) {
    AFTER_PHASE1.with(|h| *h.borrow_mut() = f);
}

/// Quantize a normalized rank (0..=1) into the file table.
pub fn quantize_rank(r: f32) -> u16 {
    1 + (r.clamp(0.0, 1.0) * 65534.0) as u16
}

/// Should this file go through stage B?
pub fn wants_symbols(rel: &[u8], flags: u16) -> bool {
    Lang::from_path(crate::rel::as_path(rel)).has_grammar()
        && !FileFlags(flags)
            .has(FileFlags::BINARY | FileFlags::HUGE | FileFlags::MINIFIED | FileFlags::LOCKFILE)
}

/// Read + extract one file for stage B. The flag says the file no longer
/// matches `recorded`, the stamp its phase-1 record holds, or was read too
/// soon for its stamp to tell.
pub fn extract_symbols(
    tree: &Tree,
    rel: &[u8],
    recorded: &Stamp,
    buf: &mut Vec<u8>,
) -> (Option<FileExtract>, bool) {
    extract_symbols_within(tree, rel, recorded, buf, None)
}

/// [`extract_symbols`], the parse charged to `budget` by the bytes it parses
/// (read now and transcoded, not the size phase 1 recorded).
fn extract_symbols_within(
    tree: &Tree,
    rel: &[u8],
    recorded: &Stamp,
    buf: &mut Vec<u8>,
    budget: Option<&ParseBudget>,
) -> (Option<FileExtract>, bool) {
    let Ok(read) = read_file(tree, rel, recorded, buf) else {
        return (None, true);
    };
    let recheck = read.changed || read.racy.is_some();
    greeg_lang::transcode_utf16(buf);
    if buf.len() as u64 > MAX_FILE || buf[..buf.len().min(8192)].contains(&0) {
        return (None, recheck);
    }
    let parse = || symbols_of_bytes(rel, buf);
    let ex = match budget {
        Some(b) => b.run(buf.len() as u64, parse),
        None => parse(),
    };
    (Some(ex), recheck)
}

fn symbols_of_bytes(rel: &[u8], src: &[u8]) -> FileExtract {
    let lang = Lang::from_path(crate::rel::as_path(rel));
    let ex = sym::extract(lang, sym::is_tsx(&crate::rel::display(rel)), src);
    FileExtract::from_extract(ex, src)
}

/// Source bytes parsed at once. A parse holds many times its file in syntax
/// tree, so large files on every core would set the build's peak; one file
/// of [`MAX_FILE`] parses alone.
const PARSE_BYTES_IN_FLIGHT: u64 = MAX_FILE;
/// Below this a file parses without asking: all cores' worth stays small.
const PARSE_UNMETERED: u64 = 256 << 10;

/// The share of a byte budget the parses running now hold.
struct ParseBudget {
    total: u64,
    left: std::sync::Mutex<u64>,
    freed: std::sync::Condvar,
}

impl ParseBudget {
    fn new(total: u64) -> Self {
        ParseBudget {
            total,
            left: std::sync::Mutex::new(total),
            freed: std::sync::Condvar::new(),
        }
    }

    /// Run `f` once `size` bytes of budget (at most all of it) are free.
    fn run<T>(&self, size: u64, f: impl FnOnce() -> T) -> T {
        if size < PARSE_UNMETERED {
            return f();
        }
        struct Held<'a>(&'a ParseBudget, u64);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                *self.0.left.lock().unwrap_or_else(|e| e.into_inner()) += self.1;
                self.0.freed.notify_all();
            }
        }
        let n = size.min(self.total);
        let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
        while *left < n {
            left = self.freed.wait(left).unwrap_or_else(|e| e.into_inner());
        }
        *left -= n;
        drop(left);
        let _held = Held(self, n);
        f()
    }
}

/// Phase 2 (ARCHITECTURE.md): parse every file with a grammar
/// on all cores, resolve imports, run PageRank, publish symbols/spans/graph
/// and republish the file table with ranks and parse flags.
fn phase2(
    root: &Path,
    dir: &Path,
    ft: &mut FileTable,
    walked: &[WalkedFile],
    m: &mut Manifest,
    opts: &BuildOpts,
) -> Result<()> {
    let t0 = Instant::now();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(cores).build()?;
    let tree = Tree::open(root).context("open the root")?;
    let todo: Vec<u32> = (0..ft.files.len())
        .filter(|&i| wants_symbols(&walked[i].rel, ft.files[i].flags))
        .map(|i| i as u32)
        .collect();
    let budget = ParseBudget::new(PARSE_BYTES_IN_FLIGHT);
    let extracts: Vec<(u32, (Option<FileExtract>, bool))> = pool.install(|| {
        sym::warm();
        todo.par_iter()
            .map_init(
                || Vec::<u8>::with_capacity(256 * 1024),
                |buf, &i| {
                    let w = &walked[i as usize];
                    let rec = ft.files[i as usize].stamp();
                    let ex = extract_symbols_within(&tree, &w.rel, &rec, buf, Some(&budget));
                    (i, ex)
                },
            )
            .collect()
    });
    // its threads' parsers keep what their largest parse needed
    drop(pool);
    let parse_ms = t0.elapsed().as_secs_f64() * 1e3;
    let mut by_file: Vec<Option<FileExtract>> = (0..ft.files.len()).map(|_| None).collect();
    let mut fallbacks = 0u32;
    for (i, (ex, changed)) in extracts {
        // parsed from other bytes than the phase-1 record describes
        if changed {
            ft.files[i as usize].stamp_flags |= format::STAMP_RECHECK;
        }
        if let Some(ex) = &ex {
            if !ex.tree_sitter {
                fallbacks += 1;
            }
            if ex.parse_errors || !ex.tree_sitter {
                ft.files[i as usize].flags |= FileFlags::PARSE_ERRORS;
            }
        }
        by_file[i as usize] = ex;
    }
    // resolve imports → graph; a path that is not UTF-8 is never named by
    // an import, so it neither resolves nor is resolved
    let rels: Vec<(u32, &str)> = walked
        .iter()
        .enumerate()
        .filter_map(|(i, w)| Some((i as u32, std::str::from_utf8(&w.rel).ok()?)))
        .collect();
    let kt = by_file.iter().enumerate().filter_map(|(i, ex)| {
        let ex = ex.as_ref()?;
        let pkg = ex.package.as_deref()?;
        Some((i as u32, pkg, ex.top_level_names().collect::<Vec<_>>()))
    });
    let resolver = Resolver::new(root, &rels, kt);
    drop(rels);
    // right after the reads: a later edit then differs from the digest
    let resolver_files = resolver.config_inputs().to_vec();
    let resolver_names = resolver.configured_names();
    let resolver_inputs = crate::ignores::digest_under(root, &resolver_files);
    let n = ft.files.len() as u32;
    let mut graph = GraphBuilder::new(n);
    let mut targets: Vec<Vec<u32>> = vec![Vec::new(); ft.files.len()];
    for (i, ex) in by_file.iter().enumerate() {
        let Some(ex) = ex else { continue };
        let Ok(rel) = std::str::from_utf8(&walked[i].rel) else {
            targets[i] = vec![NONE; ex.imports.len()];
            continue;
        };
        let lang = Lang::from_path(Path::new(rel));
        let ctx = resolver.file_ctx(lang, rel);
        let mut t = Vec::with_capacity(ex.imports.len());
        for im in &ex.imports {
            let ids = resolver.resolve_with(lang, rel, &ctx, im);
            t.push(ids.first().copied().unwrap_or(NONE));
            let w = (im.names.len().max(1) * 10).min(u16::MAX as usize) as u16;
            for id in ids {
                graph.add(i as u32, id, w);
            }
        }
        if lang == Lang::Kotlin
            && let Some(pkg) = &ex.package
        {
            for id in resolver.kotlin_package_peers(pkg, i as u32) {
                graph.add(i as u32, id, 1);
            }
        }
        targets[i] = t;
    }
    let n_edges = graph.n_edges();
    let (graph_body, rank) = graph.finish();
    for (i, f) in ft.files.iter_mut().enumerate() {
        f.rank = quantize_rank(rank[i]);
    }
    let resolve_ms = t0.elapsed().as_secs_f64() * 1e3 - parse_ms;
    drop(resolver);
    // symbols + spans
    let mut sb = SymBuilder::new(n);
    let mut pb = SpanBuilder::new(n);
    for i in 0..ft.files.len() {
        // both builders copy what they need out of the extract, so release it
        // here rather than holding every file's parse until the two bodies are
        // serialized: on rust-lang/rust that is 428k symbols kept alongside
        // the 40 MB they serialize into
        let ex = by_file[i].take();
        let t = std::mem::take(&mut targets[i]);
        sb.add_file(i as u32, ex.as_ref());
        pb.add_file(i as u32, ex.as_ref(), &t);
    }
    drop(targets);
    let n_symbols = sb.n_symbols() as u32;
    let sym_body = sb.finish(&|f| rank[f as usize]);
    let span_body = pb.finish();
    drop(by_file);
    // publish under the lock; queries may have applied deltas against this
    // generation meanwhile, so the manifest keeps their count
    let lock = crate::lock::writer(dir)?;
    let Some(cur) = read_manifest(dir) else {
        bail!("manifest vanished during phase 2")
    };
    if !cur.phase1 {
        bail!("index build {:016x} abandoned during phase 2", m.epoch);
    }
    if cur.epoch != m.epoch {
        bail!(
            "index build {:016x} superseded by {:016x} during phase 2",
            m.epoch,
            cur.epoch
        );
    }
    // new names beside phase 1's: a reader of the phase-1 manifest keeps
    // its own file table
    let id = format::Ident {
        epoch: m.epoch,
        seq: snapshot::SEQ_PHASE2,
    };
    // what the manifest names now, deltas published since phase 1 included
    let mut roots = cur.roots.clone();
    for (comp, body) in [
        (format::COMP_SYMBOLS, &sym_body[..]),
        (format::COMP_SPANS, &span_body[..]),
        (format::COMP_GRAPH, &graph_body[..]),
        (format::COMP_FILES, &ft.serialize()[..]),
    ] {
        let name = m.named(comp, snapshot::SEQ_PHASE2);
        let root = format::write_atomic(&dir.join(&name), comp, id, body, opts.block)?;
        roots.insert(name, root);
    }
    let now = now_ms();
    let phase1_files = cur.component(format::COMP_FILES).map(|(name, _)| name);
    if let Some(name) = &phase1_files {
        roots.remove(name);
    }
    let (retired, due) = snapshot::retire(&cur.retired, phase1_files, now);
    m.retired = retired;
    m.roots = roots;
    m.seq = snapshot::SEQ_PHASE2;
    m.components = snapshot::Components {
        files: snapshot::SEQ_PHASE2,
        symbols: snapshot::SEQ_PHASE2,
        spans: snapshot::SEQ_PHASE2,
        graph: snapshot::SEQ_PHASE2,
        ..cur.components
    };
    m.deltas = cur.deltas;
    m.tombstones = cur.tombstones;
    m.graph_changes = cur.graph_changes;
    m.resolver_inputs = resolver_inputs;
    m.resolver_files = resolver_files;
    m.resolver_names = Some(resolver_names);
    m.skipped = cur.skipped;
    m.verified_unix_ms = cur.verified_unix_ms;
    m.fsevents_id = cur.fsevents_id;
    m.fsevents_uuid = cur.fsevents_uuid.clone();
    m.phase2 = true;
    m.symbols = n_symbols;
    m.edges = n_edges as u32;
    m.parse_fallbacks = fallbacks;
    m.phase2_ms = t0.elapsed().as_secs_f64() * 1e3;
    m.build_ms += m.phase2_ms;
    // the high-water mark spans both phases, so this only ever grows
    m.peak_rss = m.peak_rss.max(crate::peak_rss_bytes().unwrap_or(0));
    write_manifest(dir, m)?;
    snapshot::clean(dir, m, &due, false, now);
    drop(lock);
    if !opts.quiet {
        eprintln!(
            "greeg index phase 2: {} files parsed on {} threads in {:.0} ms ({} regex fallbacks), resolve+rank {:.0} ms, {} symbols, {} edges, total {:.0} ms",
            todo.len(),
            cores,
            parse_ms,
            fallbacks,
            resolve_ms,
            n_symbols,
            n_edges,
            m.phase2_ms
        );
        eprintln!(
            "greeg index: done in {:.0} ms, peak RSS {}",
            m.build_ms,
            crate::fmt_bytes(m.peak_rss)
        );
    }
    Ok(())
}

/// Build a delta segment for `files` (absolute ids assigned by the caller,
/// starting at `first_id`). `prev[i]` is the id of the file version that
/// `files[i]` supersedes (`NONE` for a new file): its rank is carried over,
/// and `tomb` holds every id this delta retires. Imports are resolved against
/// the live base plus the delta's own files, so the edited files keep their
/// graph edges (ARCHITECTURE.md). Returns the serialized segment body.
#[allow(clippy::too_many_arguments)]
pub fn build_delta(
    idx: &Index,
    root: &Path,
    first_id: u32,
    files: &[WalkedFile],
    prev: &[u32],
    dirs: &[WalkedDir],
    gone_dirs: &[Vec<u8>],
    dirs_listed_ns: i64,
    tomb: &RoaringBitmap,
) -> Result<Vec<u8>> {
    // unread files (above the size cap) keep the check's stamp, judged
    // against this time
    let started_ns = now_ns();
    let tree = Tree::open(root).context("open the root")?;
    let mut buf = Vec::with_capacity(256 * 1024);
    let mut again = Vec::new();
    let mut dd = Dedup::new();
    let mut grams = Vec::with_capacity(8192);
    let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut wmap: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
    let mut ft = FileTable::default();
    let n = files.len() as u32;
    let mut sb = SymBuilder::new(n);
    let mut pb = SpanBuilder::new(n);
    let mut dg = DeltaGraphBuilder::new(n);
    let mut extracts: Vec<Option<FileExtract>> = Vec::with_capacity(files.len());
    let mut ranks: Vec<u16> = Vec::with_capacity(files.len());
    for (i, w) in files.iter().enumerate() {
        let id = first_id + i as u32;
        // one read serves both extractors: symbols see the unfolded bytes, then grams
        let (ex, fx) = extract_file_with(
            &tree,
            &w.rel,
            &w.stamp,
            &mut buf,
            &mut dd,
            &mut grams,
            |rel, src| {
                push_words_map(&mut wmap, src, id);
                let flags = path_flags(&crate::rel::display(rel)).0
                    | content_flags(&src[..src.len().min(65536)], src.len() as u64).0;
                if wants_symbols(rel, flags) {
                    Some(symbols_of_bytes(rel, src))
                } else {
                    None
                }
            },
        );
        for &g in &ex.grams {
            map.entry(g).or_default().push(id);
        }
        grams = ex.grams;
        let mut flags = ex.flags.0;
        if let Some(fx) = &fx
            && (fx.parse_errors || !fx.tree_sitter)
        {
            flags |= FileFlags::PARSE_ERRORS;
        }
        let prev_id = prev.get(i).copied().unwrap_or(NONE);
        dg.set_prev(i as u32, prev_id);
        // a modified file keeps the rank of the version it replaces; new files are neutral
        let rank = if prev_id == NONE {
            0
        } else {
            idx.rec(prev_id).map(|r| r.rank).unwrap_or(0)
        };
        ranks.push(rank);
        sb.add_file(i as u32, fx.as_ref());
        extracts.push(fx);
        if ex.unread == Some(Unread::Exhausted) {
            bail!(EXHAUSTED_READ);
        }
        let mut read = ex.read;
        if let Some(c) = &mut read {
            settle_racy(&tree, &w.rel, c, DELTA_RACY_WAIT, &mut again);
        }
        let at = ft.intern(&w.rel);
        let rec = file_rec(
            at,
            &w.rel,
            w.dir,
            flags,
            rank,
            recorded(&w.stamp, read.as_ref(), ex.unread, started_ns),
        );
        ft.push_file(&w.rel, rec);
    }
    // imports: resolve against live base files (minus this delta's tombstones)
    // plus the delta's own files, which shadow the versions they replace
    let needs_resolver = extracts
        .iter()
        .flatten()
        .any(|fx| !fx.imports.is_empty() || fx.package.is_some());
    let targets: Vec<Vec<u32>> =
        if needs_resolver {
            let mut rels: Vec<(u32, &str)> =
                Vec::with_capacity(idx.base.n_files as usize + files.len());
            rels.extend(
                idx.live_files()
                    .filter(|(id, _, _)| !tomb.contains(*id))
                    .filter_map(|(id, rel, _)| Some((id, std::str::from_utf8(rel).ok()?))),
            );
            rels.extend(files.iter().enumerate().filter_map(|(i, w)| {
                Some((first_id + i as u32, std::str::from_utf8(&w.rel).ok()?))
            }));
            let kt = extracts.iter().enumerate().filter_map(|(i, ex)| {
                let ex = ex.as_ref()?;
                let pkg = ex.package.as_deref()?;
                Some((
                    first_id + i as u32,
                    pkg,
                    ex.top_level_names().collect::<Vec<_>>(),
                ))
            });
            let resolver = Resolver::new(root, &rels, kt);
            let kt_base = KotlinBase::new(idx, tomb, &extracts);
            extracts
                .iter()
                .enumerate()
                .map(|(i, ex)| {
                    let Some(ex) = ex else {
                        return Vec::new();
                    };
                    let Ok(rel) = std::str::from_utf8(&files[i].rel) else {
                        return vec![NONE; ex.imports.len()];
                    };
                    let lang = Lang::from_path(Path::new(rel));
                    let ctx = resolver.file_ctx(lang, rel);
                    let me = first_id + i as u32;
                    let mut t = Vec::with_capacity(ex.imports.len());
                    for im in &ex.imports {
                        let mut ids = resolver.resolve_with(lang, rel, &ctx, im);
                        if ids.is_empty() && lang == Lang::Kotlin {
                            ids = kt_base.resolve(&im.module, im.wildcard, me);
                        }
                        t.push(ids.first().copied().unwrap_or(NONE));
                        let w = (im.names.len().max(1) * 10).min(u16::MAX as usize) as u16;
                        for id in ids {
                            dg.add(i as u32, id, w);
                        }
                    }
                    if lang == Lang::Kotlin
                        && let Some(pkg) = &ex.package
                    {
                        for id in resolver.kotlin_package_peers(pkg, me) {
                            dg.add(i as u32, id, 1);
                        }
                        for id in kt_base.peers(pkg, me) {
                            dg.add(i as u32, id, 1);
                        }
                    }
                    t
                })
                .collect()
        } else {
            extracts
                .iter()
                .map(|ex| vec![NONE; ex.as_ref().map(|f| f.imports.len()).unwrap_or(0)])
                .collect()
        };
    for (i, ex) in extracts.iter().enumerate() {
        pb.add_file(i as u32, ex.as_ref(), &targets[i]);
    }
    for d in dirs {
        let at = ft.intern(&d.rel);
        ft.dirs.push(dir_rec(at, &d.stamp, dirs_listed_ns));
    }
    // a directory found gone: a zeroed stamp that no sighting equals, marked
    // so the next check lists it again whatever it finds
    for rel in gone_dirs {
        let at = ft.intern(rel);
        let mut rec = dir_rec(at, &Stamp::default(), dirs_listed_ns);
        rec.flags = format::STAMP_RECHECK as u16;
        ft.dirs.push(rec);
    }
    let mut entries: Vec<(u32, u32, Vec<u8>)> = map
        .into_iter()
        .map(|(k, mut v)| {
            v.sort_unstable();
            let bm = RoaringBitmap::from_sorted_iter(v.iter().copied()).unwrap();
            let mut out = Vec::new();
            bm.serialize_into(&mut out).unwrap();
            (k, v.len() as u32, out)
        })
        .collect();
    entries.sort_unstable_by_key(|(k, _, _)| *k);
    let fb = ft.serialize();
    let gb = format::serialize_grams(&entries);
    let wb = words::serialize(&word_entries(wmap));
    let sbb = sb.finish(&|f| {
        ranks
            .get(f as usize)
            .filter(|&&r| r > 0)
            .map(|&r| (r - 1) as f32 / 65534.0)
            .unwrap_or(0.5)
    });
    let pbb = pb.finish();
    let gbb = dg.finish();
    let mut tb = Vec::new();
    tomb.serialize_into(&mut tb)?;
    let mut body = Vec::with_capacity(
        format::DELTA_HEADER
            + fb.len()
            + gb.len()
            + sbb.len()
            + pbb.len()
            + gbb.len()
            + wb.len()
            + tb.len(),
    );
    for x in [
        first_id,
        n,
        fb.len() as u32,
        gb.len() as u32,
        sbb.len() as u32,
        pbb.len() as u32,
        gbb.len() as u32,
        wb.len() as u32,
    ] {
        body.extend_from_slice(&x.to_le_bytes());
    }
    debug_assert_eq!(body.len(), format::DELTA_HEADER);
    body.extend_from_slice(&fb);
    body.extend_from_slice(&gb);
    body.extend_from_slice(&sbb);
    body.extend_from_slice(&pbb);
    body.extend_from_slice(&gbb);
    body.extend_from_slice(&wb);
    body.extend_from_slice(&tb);
    Ok(body)
}

/// Kotlin resolution against the base at delta time. The base does not store
/// packages, so `import a.b.C` is matched by a top-level symbol `C` in a live
/// Kotlin file whose directory ends with `a/b` (the source-root convention),
/// and `a.b.*` or same-package peers by the directory suffix alone.
struct KotlinBase<'a> {
    idx: &'a Index,
    tomb: &'a RoaringBitmap,
    /// Live base Kotlin files as (id, rel); empty when the delta has no Kotlin file.
    files: Vec<(u32, &'a str)>,
}

impl<'a> KotlinBase<'a> {
    fn new(idx: &'a Index, tomb: &'a RoaringBitmap, extracts: &[Option<FileExtract>]) -> Self {
        let wanted = extracts.iter().flatten().any(|fx| fx.package.is_some());
        let files = if wanted {
            idx.live_files()
                .filter(|(id, rel, _)| !tomb.contains(*id) && rel.ends_with(b".kt"))
                .filter_map(|(id, rel, _)| Some((id, std::str::from_utf8(rel).ok()?)))
                .collect()
        } else {
            Vec::new()
        };
        KotlinBase { idx, tomb, files }
    }
    fn dir_matches(rel: &str, pkg_path: &str) -> bool {
        let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        dir == pkg_path
            || (dir.len() > pkg_path.len()
                && dir.ends_with(pkg_path)
                && dir.as_bytes()[dir.len() - pkg_path.len() - 1] == b'/')
    }
    fn in_package(&self, pkg: &str, exclude: u32) -> Vec<u32> {
        let pkg_path = pkg.replace('.', "/");
        self.files
            .iter()
            .filter(|(id, rel)| *id != exclude && Self::dir_matches(rel, &pkg_path))
            .map(|(id, _)| *id)
            .collect()
    }
    fn resolve(&self, module: &str, wildcard: bool, me: u32) -> Vec<u32> {
        if self.files.is_empty() {
            return Vec::new();
        }
        if wildcard {
            return self.in_package(module, me);
        }
        // longest package prefix whose next segment is a top-level symbol
        let segs: Vec<&str> = module.split('.').collect();
        for k in (1..segs.len()).rev() {
            let pkg_path = segs[..k].join("/");
            let name = segs[k];
            let mut out: Vec<u32> = self
                .idx
                .lookup(name)
                .into_iter()
                .filter(|s| self.idx.sym_parent(*s).is_none())
                .map(|s| self.idx.sym_file(s))
                .filter(|&id| {
                    id != me
                        && !self.tomb.contains(id)
                        && self
                            .idx
                            .path(id)
                            .and_then(|rel| std::str::from_utf8(rel).ok())
                            .map(|rel| rel.ends_with(".kt") && Self::dir_matches(rel, &pkg_path))
                            .unwrap_or(false)
                })
                .collect();
            if !out.is_empty() {
                out.sort_unstable();
                out.dedup();
                return out;
            }
        }
        Vec::new()
    }
    /// Files sharing package `pkg` by directory suffix, capped as in the base build.
    fn peers(&self, pkg: &str, me: u32) -> Vec<u32> {
        let v = self.in_package(pkg, me);
        if v.len() <= 30 { v } else { Vec::new() }
    }
}

pub fn root_of(p: &Path) -> PathBuf {
    p.to_path_buf()
}

#[cfg(test)]
mod tests {
    #[test]
    fn large_parses_share_the_byte_budget() {
        use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
        let budget = super::ParseBudget::new(4 << 20);
        let (held, most, alone) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let sizes: Vec<u64> = (0..64u64)
            .map(|i| [1 << 20, 3 << 20, 9 << 20, 4 << 10][i as usize % 4])
            .collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .unwrap();
        pool.install(|| {
            use rayon::prelude::*;
            sizes.par_iter().for_each(|&size| {
                let n = if size < super::PARSE_UNMETERED {
                    0
                } else {
                    size.min(4 << 20)
                };
                budget.run(size, || {
                    let now = held.fetch_add(n, SeqCst) + n;
                    most.fetch_max(now, SeqCst);
                    if size > 4 << 20 && now == n {
                        alone.fetch_add(1, SeqCst);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    held.fetch_sub(n, SeqCst);
                });
            });
        });
        assert!(
            most.load(SeqCst) <= 4 << 20,
            "{} bytes at once",
            most.load(SeqCst)
        );
        // a file past the budget takes all of it
        assert_eq!(alone.load(SeqCst), 16);
        assert_eq!(held.load(SeqCst), 0);
    }

    use super::*;

    /// A directory this test creates itself, never one left by another run.
    fn temp(name: &str) -> std::path::PathBuf {
        for n in 0.. {
            let d =
                std::env::temp_dir().join(format!("greeg-stamp-{name}-{}-{n}", std::process::id()));
            match fs::create_dir(&d) {
                Ok(()) => return d,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create {}: {e}", d.display()),
            }
        }
        unreachable!()
    }

    #[test]
    fn stamps_too_recent_to_trust_depend_on_timestamp_resolution() {
        let fine = Stamp {
            mtime_ns: 5_000_000_123,
            ctime_ns: 5_000_000_456,
            ..Default::default()
        };
        assert!(fine.racy_at(5_010_000_000, 5_010_000_000));
        assert!(!fine.racy_at(5_030_000_000, 5_030_000_000));
        let whole = Stamp {
            mtime_ns: 5_000_000_000,
            ctime_ns: 5_000_000_000,
            ..Default::default()
        };
        assert!(whole.racy_at(6_500_000_000, 6_500_000_000));
        assert!(!whole.racy_at(7_000_000_001, 7_000_000_001));
        // `touch -t` into the future: the ctime says when it was set
        let ahead = Stamp {
            mtime_ns: 90_000_000_000,
            ..fine
        };
        assert!(ahead.racy_at(5_010_000_000, 5_010_000_000));
        assert!(!ahead.racy_at(5_030_000_000, 5_030_000_000));
        // a write between the read and the stat is not taken for a set mtime
        assert!(ahead.racy_at(5_030_000_000, 90_000_000_000));
        // a ctime ahead is a clock that stepped back: nothing to trust yet
        let back = Stamp {
            ctime_ns: 90_000_000_123,
            ..fine
        };
        assert!(back.racy_at(5_030_000_000, 5_030_000_000));
        assert_eq!(
            dir_rec((0, 0), &fine, 5_010_000_000).flags,
            format::STAMP_RECHECK as u16
        );
    }

    #[test]
    fn a_gone_directory_keeps_its_recheck_mark() {
        assert_eq!(
            dir_rec((0, 0), &Stamp::default(), 5_010_000_000).flags,
            format::STAMP_RECHECK as u16
        );
    }

    #[test]
    fn a_racy_capture_is_cleared_only_when_its_bytes_still_match() {
        let d = temp("racy");
        let p = d.join("a.txt");
        let tree = Tree::open(&d).unwrap();
        let mut buf = Vec::new();
        for (edit, changed) in [(false, false), (true, true)] {
            fs::write(&p, "alpha\n").unwrap();
            let walk = Stamp::of(&fs::symlink_metadata(&p).unwrap());
            let mut c = read_file(&tree, b"a.txt", &walk, &mut buf).unwrap();
            assert!(!c.changed);
            // racy if the read started within 20 ms of the write; a slow
            // machine may start it later
            c.racy = Some(blake3::hash(&buf));
            if edit {
                // same size, stamps put back: only the bytes tell
                let mt = fs::metadata(&p).unwrap().modified().unwrap();
                fs::write(&p, "bravo\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(mt)
                    .unwrap();
            }
            settle_racy(&tree, b"a.txt", &mut c, BUILD_RACY_WAIT, &mut buf);
            assert!(c.racy.is_none());
            assert_eq!(c.changed, changed, "edited: {edit}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_read_that_started_too_soon_after_a_write_is_racy_however_long_it_takes() {
        let d = temp("slow");
        let f = d.join("slow-read.txt");
        fs::write(&f, "alpha\n").unwrap();
        let walk = Stamp::of(&fs::symlink_metadata(&f).unwrap());
        // the hook sleeps past the trust window while the file is read
        let c = read_file(
            &Tree::open(&d).unwrap(),
            b"slow-read.txt",
            &walk,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(!c.changed && c.racy.is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn symbols_read_too_soon_after_a_write_are_rechecked() {
        let d = temp("symbols");
        let f = d.join("a.rs");
        fs::write(&f, "fn alpha() {}\n").unwrap();
        let recorded = Stamp::of(&fs::symlink_metadata(&f).unwrap());
        let (ex, recheck) = extract_symbols(
            &Tree::open(&d).unwrap(),
            b"a.rs",
            &recorded,
            &mut Vec::new(),
        );
        assert!(ex.is_some() && recheck);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_walk_stamp_that_differs_only_in_inode_is_not_a_change() {
        let d = temp("walk-ino");
        let f = d.join("a.txt");
        fs::write(&f, "alpha\n").unwrap();
        let walk = Stamp::of(&fs::symlink_metadata(&f).unwrap());
        let mut buf = Vec::new();
        let tree = Tree::open(&d).unwrap();
        let other_ino = Stamp {
            ino: walk.ino + 1,
            ..walk
        };
        assert!(
            !read_file(&tree, b"a.txt", &other_ino, &mut buf)
                .unwrap()
                .changed
        );
        let other_size = Stamp {
            size: walk.size + 1,
            ..walk
        };
        assert!(
            read_file(&tree, b"a.txt", &other_size, &mut buf)
                .unwrap()
                .changed
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn walk_errors_name_the_directory_and_tell_exhaustion_apart() {
        let root = Path::new("/r");
        let at = |path: &str, raw: i32| ignore::Error::WithPath {
            path: PathBuf::from(path),
            err: Box::new(ignore::Error::Io(std::io::Error::from_raw_os_error(raw))),
        };
        let mut e = WalkErrors::default();
        let deep = ignore::Error::WithDepth {
            depth: 2,
            err: Box::new(at("/r/a/b", libc::EACCES)),
        };
        e.note(root, root, &deep);
        assert!(!e.exhausted);
        e.note(
            root,
            root,
            &ignore::Error::Partial(vec![at("/r/c", libc::EIO), at("/r/d", libc::EMFILE)]),
        );
        assert!(e.exhausted);
        let mut got: Vec<&[u8]> = e.unlisted.iter().map(Vec::as_slice).collect();
        got.sort();
        assert_eq!(got, [&b"a/b"[..], b"c", b"d"]);
        let mut e = WalkErrors::default();
        e.note_entry(
            root,
            Path::new("/r/a/f.txt"),
            &std::io::Error::from_raw_os_error(libc::ENFILE),
        );
        assert!(e.exhausted && e.unlisted.contains(&b"a"[..]));

        // an ignore file names its directory; an error with no path, none
        let mut e = WalkErrors::default();
        e.note(root, root, &at("/r/a/.gitignore", libc::EIO));
        e.note(root, root, &at("/elsewhere/.gitignore", libc::EIO));
        assert!(!e.lost());
        assert_eq!(e.unlisted.iter().collect::<Vec<_>>(), [&b"a".to_vec()]);
        let unnamed = ignore::Error::WithDepth {
            depth: 3,
            err: Box::new(ignore::Error::Io(std::io::Error::from_raw_os_error(
                libc::EIO,
            ))),
        };
        e.note(root, root, &unnamed);
        assert!(e.lost() && !e.exhausted);
    }

    #[test]
    fn a_read_that_may_yet_succeed_is_rechecked_and_exhaustion_fails_the_build() {
        let d = temp("unread");
        let root = d.join("tree");
        let dir = d.join("index");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("eio-read.txt"), "alpha\n").unwrap();
        fs::write(root.join("steady.txt"), "steady\n").unwrap();
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        build(&root, &dir, &opts).unwrap();
        let idx = crate::Index::open(&dir).unwrap();
        let marked: Vec<&[u8]> = idx
            .live_files()
            .filter(|(_, _, r)| r.stamp_flags & format::STAMP_RECHECK != 0)
            .map(|(_, rel, _)| rel)
            .collect();
        assert_eq!(marked, [b"eio-read.txt"]);
        drop(idx);

        fs::write(root.join("emfile-read.txt"), "beta\n").unwrap();
        let _ = fs::remove_dir_all(&dir);
        let err = build(&root, &dir, &opts).unwrap_err();
        assert!(format!("{err:#}").contains("open files"), "{err:#}");
        assert!(crate::read_manifest(&dir).is_none(), "nothing published");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_changed_while_it_is_indexed_is_rechecked() {
        let d = temp("during");
        let root = d.join("tree");
        let dir = d.join("index");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("changes-during-read.txt"), "alpha\n").unwrap();
        fs::write(root.join("steady.txt"), "steady\n").unwrap();
        build(
            &root,
            &dir,
            &BuildOpts {
                reader_threads: 1,
                quiet: true,
                phase1_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let idx = crate::Index::open(&dir).unwrap();
        let marked: Vec<&[u8]> = idx
            .live_files()
            .filter(|(_, _, r)| r.stamp_flags & format::STAMP_RECHECK != 0)
            .map(|(_, rel, _)| rel)
            .collect();
        assert_eq!(marked, [b"changes-during-read.txt"]);
        let ch = crate::fresh::check(&idx, &root, crate::fresh::Mode::Stat, 1).unwrap();
        assert_eq!(
            ch.modified
                .iter()
                .map(|m| m.1.rel.as_slice())
                .collect::<Vec<_>>(),
            [b"changes-during-read.txt"]
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// Postings are roaring's serialized bytes on disk: a roaring release that
    /// writes them differently changes the index format.
    #[test]
    fn posting_bytes_are_pinned() {
        let sparse = (0..50).map(|i| i * 997);
        let dense = ((1 << 16)..(1 << 16) + 45_000).step_by(3);
        let run = (3 << 16)..(3 << 16) + 60_000;
        let ids: Vec<u32> = sparse.chain(dense).chain(run).collect();
        let (count, bytes) = posting_bytes(ids.clone());
        assert_eq!(count, 75_050);
        // no run containers: cookie 12346, three containers (key, cardinality - 1), offsets
        #[rustfmt::skip]
        let header: [u8; 32] = [
            58, 48, 0, 0, 3, 0, 0, 0,
            0, 0, 49, 0, 1, 0, 151, 58, 3, 0, 95, 234,
            32, 0, 0, 0, 132, 0, 0, 0, 132, 32, 0, 0,
        ];
        assert_eq!(bytes[..32], header);
        assert_eq!(bytes.len(), 16_516);
        assert_eq!(
            blake3::hash(&bytes).to_hex().as_str(),
            "09677b40837fd23e2259efebd5a86d2aef447b51a5a06a08f216502bb968bc34"
        );
        let back = RoaringBitmap::deserialize_from(&bytes[..]).unwrap();
        assert!(back.iter().eq(ids));
    }
}
