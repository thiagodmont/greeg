//! Freshness (ARCHITECTURE.md): find what changed since the index was
//! published (stat pass, or FSEvents history on macOS), and apply changes as
//! a delta segment plus tombstones.

use crate::build::{Noted, Stamp, WalkErrors, WalkedDir, WalkedFile, build_delta, walker_noting};
use crate::format::{self, FileRec, NONE, is_ignore_file};
use crate::rel::{self, as_path, parent as parent_of};
use crate::skipped;
use crate::tree::{self, Tree};
use crate::{Index, now_ms, read_manifest, write_manifest};
use anyhow::Result;
use hashbrown::{HashMap, HashSet};
use roaring::RoaringBitmap;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    None,
    Stat,
    FsEvents,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        Some(match s {
            "auto" => Mode::Auto,
            "none" => Mode::None,
            "stat" => Mode::Stat,
            "fsevents" => Mode::FsEvents,
            _ => return None,
        })
    }
}

#[derive(Debug, Default)]
pub struct Changes {
    pub modified: Vec<(u32, WalkedFile)>,
    pub deleted: Vec<u32>,
    pub added: Vec<WalkedFile>,
    pub added_dirs: Vec<WalkedDir>,
    /// existing dirs whose mtime moved (recorded so the next check is quiet)
    pub touched_dirs: Vec<WalkedDir>,
    /// Known directories this check found gone or no longer a directory.
    /// `apply` records each with a zeroed stamp and a recheck mark, so one
    /// that comes back is listed again with its subdirectories.
    pub gone_dirs: Vec<Vec<u8>>,
    /// The skipped children of every directory listed again (`skipped.rs`).
    pub skipped: Vec<(Vec<u8>, skipped::Children)>,
    /// Why this change needs a full rebuild, when it does (`rebuild_reason`).
    pub rebuild: Option<RebuildReason>,
    pub method: &'static str,
    pub ms: f64,
    /// FSEvents id captured *before* the check ran, so edits made while the
    /// check was running are replayed by the next check (C15).
    pub fsevents_id: u64,
    /// The event database that id belongs to, read with it (`fsevents_uuid`).
    pub fsevents_uuid: String,
    /// When the check began to read the tree (unix ms): the manifest is
    /// verified as of then, so a change made during it is seen by the next check.
    pub checked_ms: u64,
    /// This check found that the file system does not keep inode numbers
    /// (`classify_all`); `apply` records it in the manifest.
    pub no_ino: bool,
    /// A stat failed for a reason other than "not found" (`gone`): what the
    /// check found cannot be told from what it could not read, so `apply`
    /// publishes nothing and the query is answered by a scan.
    pub unreliable: bool,
}

/// Why an index must be rebuilt rather than refreshed by a delta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildReason {
    /// An ignore file or input changed: which files the walk yields.
    IgnoreInputs,
    /// A file import resolution reads changed: edges of unchanged files.
    ResolverInputs,
    /// The index was derived by another version or language registry.
    Derivation,
    /// Too many changes or deltas for a delta to be cheaper.
    Threshold,
}

impl RebuildReason {
    pub fn name(self) -> &'static str {
        match self {
            RebuildReason::IgnoreInputs => "ignore-inputs",
            RebuildReason::ResolverInputs => "resolver-inputs",
            RebuildReason::Derivation => "derivation",
            RebuildReason::Threshold => "threshold",
        }
    }
}

/// Files import resolution reads by name: a change to one can move edges of
/// files that did not change.
pub const RESOLVER_FILES: [&[u8]; 8] = [
    b"tsconfig.json",
    b"jsconfig.json",
    b"package.json",
    b"pnpm-workspace.yaml",
    b"Cargo.toml",
    b"pyproject.toml",
    b"setup.py",
    b"setup.cfg",
];

impl Changes {
    /// Record that `rel` was added, modified or deleted.
    fn note(&mut self, rel: &[u8]) {
        let reason = if is_ignore_file(rel) {
            RebuildReason::IgnoreInputs
        } else if RESOLVER_FILES.contains(&rel::file_name(rel)) {
            RebuildReason::ResolverInputs
        } else {
            return;
        };
        self.rebuild.get_or_insert(reason);
    }

    pub fn is_empty(&self) -> bool {
        self.modified.is_empty()
            && self.deleted.is_empty()
            && self.added.is_empty()
            && self.added_dirs.is_empty()
            && self.touched_dirs.is_empty()
            && self.gone_dirs.is_empty()
            && self.skipped.is_empty()
    }
    pub fn count(&self) -> usize {
        self.modified.len() + self.added.len()
    }
}

/// FSEvents normally reports a 60–75k-file tree in 9–15 ms, but the daemon is intermittently slow
/// (135 ms+ in roughly 1 run in 10–30 on the reference machine, cause unknown); past this cutoff
/// the check falls through to the stat pass (≈ 41 ms on 66k files), bounding the worst case at
/// about 80 ms instead of 150 ms plus a stat pass.
pub const FSEVENTS_CUTOFF: Duration = Duration::from_millis(40);
/// [`FSEVENTS_CUTOFF`], or `GREEG_DEBUG_FSEVENTS_CUTOFF_MS` (tests that must
/// take the event path on a loaded machine).
#[cfg(target_os = "macos")]
fn fsevents_cutoff() -> Duration {
    std::env::var("GREEG_DEBUG_FSEVENTS_CUTOFF_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(FSEVENTS_CUTOFF, Duration::from_millis)
}

/// Under `Mode::Auto` on macOS, a stat pass answers in place of the event
/// check once the last one is older than this: the event check does not see a
/// write to a file that stays open until it is closed.
pub const STAT_PASS_INTERVAL: Duration = Duration::from_secs(60);

/// Is the stat pass recorded at `recorded` (unix ms) older than
/// `STAT_PASS_INTERVAL` at `now`? Never recorded (0) and recorded in the
/// future, left by a clock that stepped back, are both stale.
pub fn stat_pass_stale(recorded: u64, now: u64) -> bool {
    recorded == 0 || recorded > now || now - recorded > STAT_PASS_INTERVAL.as_millis() as u64
}

/// A check that found nothing rewrites `verified_unix_ms` at most this often.
pub const VERIFY_WRITE_MS: u64 = 1000;

struct Known<'a> {
    // (id, rel, rec)
    files: Vec<(u32, &'a [u8], &'a FileRec)>,
    // dir rel -> stamp (latest record wins)
    /// Each directory's stamp, and whether it must be listed again anyway.
    dirs: HashMap<&'a [u8], (Stamp, bool)>,
}

/// Known child names of one directory, kept apart by type: a path that
/// changes between file and directory is a new entry of the other type.
#[derive(Default)]
struct Kids<'a> {
    files: HashSet<&'a [u8]>,
    dirs: HashSet<&'a [u8]>,
}

impl<'a> Known<'a> {
    /// Known file names and directory names of each directory in `dirs`, in
    /// one pass over the file table.
    fn children_of<'d>(&self, dirs: &'d [(Vec<u8>, Stamp)]) -> HashMap<&'d [u8], Kids<'a>> {
        let mut out: HashMap<&'d [u8], Kids<'a>> = dirs
            .iter()
            .map(|(d, _)| (d.as_slice(), Kids::default()))
            .collect();
        for (_, r, _) in &self.files {
            if let Some(kids) = out.get_mut(parent_of(r)) {
                kids.files.insert(rel::file_name(r));
            }
        }
        for d in self.dirs.keys() {
            let name = rel::file_name(d);
            if !name.is_empty()
                && let Some(kids) = out.get_mut(parent_of(d))
            {
                kids.dirs.insert(name);
            }
        }
        out
    }
}

fn known(idx: &Index) -> Known<'_> {
    let mut files = Vec::with_capacity(idx.base.n_files as usize);
    files.extend(idx.tracked_files());
    let mut dirs: HashMap<&[u8], (Stamp, bool)> =
        HashMap::with_capacity(idx.base.files().dirs().len());
    for (_, seg) in idx.segments() {
        let fv = seg.files();
        for d in fv.dirs() {
            dirs.insert(fv.dir_path(d), (d.stamp(), d.recheck()));
        }
    }
    Known { files, dirs }
}

/// How a stat pass looks entries up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    /// [`Tree::stat`]: a symlink anywhere on the way is refused.
    Refusing,
    /// [`Tree::lstat`]: the pass checks the directories on the way itself,
    /// where refusing would open each of them.
    Leaf,
}

impl Lookup {
    fn of(tree: &Tree) -> Lookup {
        if tree.stat_is_one_call() {
            Lookup::Refusing
        } else {
            Lookup::Leaf
        }
    }
}

/// A stat error that says the entry is gone from where the index has it:
/// not found, a file on the way, a symlink on the way, or a path the tree
/// cannot hold. Any other (EACCES, EIO, ESTALE) says nothing about it.
fn gone(e: &std::io::Error) -> bool {
    match e.raw_os_error() {
        Some(n) => matches!(n, libc::ENOENT | libc::ENOTDIR | libc::ELOOP),
        None => e.kind() == std::io::ErrorKind::InvalidInput,
    }
}

/// A stat that failed for a reason other than [`gone`]: the entry may be
/// there or not.
#[derive(Clone, Copy, Debug)]
struct Unread;

/// What a stat found: the stamp, `Ok(None)` when the entry is gone.
type Seen = std::result::Result<Option<Stamp>, Unread>;

/// Parallel lstat of `items`, returning per item its stamp, or `Ok(None)`
/// when missing or no longer of the `kind` the index holds (a regular file
/// replaced by a symlink reads as deleted, as a scan would skip it).
fn stat_many<T: Sync>(
    tree: Option<&Tree>,
    lookup: Lookup,
    items: &[T],
    rel: impl Fn(&T) -> &[u8] + Sync,
    kind: fn(&tree::Stat) -> bool,
    threads: usize,
) -> Vec<Seen> {
    let n = items.len();
    let mut out: Vec<Seen> = vec![Ok(None); n];
    // an entry the tree cannot reach without a symlink is gone
    let Some(tree) = tree.filter(|_| n > 0) else {
        return out;
    };
    let threads = threads.clamp(1, 8).min(n);
    let chunk = n.div_ceil(threads);
    std::thread::scope(|sc| {
        for (i, part) in out.chunks_mut(chunk).enumerate() {
            let items = &items[i * chunk..(i * chunk + part.len())];
            let rel = &rel;
            sc.spawn(move || {
                let mut dirs = tree::Dirs::default();
                for (o, it) in part.iter_mut().zip(items) {
                    let st = match lookup {
                        Lookup::Refusing => tree.stat(rel(it), &mut dirs),
                        Lookup::Leaf => tree.lstat(rel(it)),
                    };
                    *o = match st {
                        Ok(st) => Ok(Some(st).filter(kind).map(|st| Stamp::of_stat(&st))),
                        Err(e) if gone(&e) => Ok(None),
                        Err(_) => Err(Unread),
                    };
                }
            });
        }
    });
    out
}

/// A directory's subdirectories and regular files: (name, is_dir, stamp).
type Listed = Vec<(Vec<u8>, bool, Stamp)>;

/// List a directory with ignore rules (one level), returning (name, is_dir,
/// stamp) for subdirectories and regular files, what it skipped, and whether
/// it may have missed entries it cannot name (`WalkErrors::lost`).
fn list_dir(root: &Path, dir: &[u8]) -> (Listed, skipped::Children, bool) {
    let abs = if dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(as_path(dir))
    };
    let noted = Noted::default();
    let mut kept = HashSet::new();
    let mut out = Vec::new();
    let mut errors = WalkErrors::default();
    for e in walker_noting(&abs, Some(noted.clone()))
        .max_depth(Some(1))
        .parents(true)
        .build()
    {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                errors.note(root, &abs, &err);
                continue;
            }
        };
        if e.depth() == 0 {
            continue;
        }
        kept.insert(rel::of(root, e.path()));
        let Some(ft) = e.file_type() else { continue };
        if !ft.is_dir() && !ft.is_file() {
            continue;
        }
        let md = match e.metadata() {
            Ok(md) => md,
            Err(err) => {
                if let Some(io) = err.io_error() {
                    errors.note_entry(root, e.path(), io);
                }
                continue;
            }
        };
        let name = e.file_name().as_bytes().to_vec();
        out.push((name, ft.is_dir(), Stamp::of(&md)));
    }
    let noted = noted_rels(root, &noted);
    let kept: HashSet<&[u8]> = kept.iter().map(Vec::as_slice).collect();
    let hidden: HashSet<&[u8]> = noted.iter().map(Vec::as_slice).collect();
    let unlisted: HashSet<&[u8]> = errors.unlisted.iter().map(Vec::as_slice).collect();
    let skipped = skipped::list(root, &[dir], &kept, &hidden, &unlisted)
        .pop()
        .map(|(_, kids)| kids)
        .unwrap_or_default();
    (out, skipped, errors.lost())
}

fn noted_rels(root: &Path, noted: &Noted) -> Vec<Vec<u8>> {
    noted
        .lock()
        .unwrap()
        .iter()
        .map(|p| rel::of(root, p))
        .collect()
}

/// Recursively walk a new directory (ignore rules honoured) into added files/dirs.
fn walk_new_dir(root: &Path, dir: &[u8], dir_id: u32, ch: &mut Changes) {
    let abs = root.join(as_path(dir));
    let noted = Noted::default();
    let mut kept = HashSet::new();
    let mut walked = Vec::new();
    let mut errors = WalkErrors::default();
    for e in walker_noting(&abs, Some(noted.clone()))
        .parents(true)
        .build()
    {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                errors.note(root, &abs, &err);
                continue;
            }
        };
        let md = match e.metadata() {
            Ok(md) => md,
            Err(err) => {
                if let Some(io) = err.io_error() {
                    errors.note_entry(root, e.path(), io);
                }
                continue;
            }
        };
        let r = rel::of(root, e.path());
        kept.insert(r.clone());
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            walked.push(r.clone());
            ch.added_dirs.push(WalkedDir {
                rel: r,
                stamp: Stamp::of(&md),
            });
        } else if e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            ch.note(&r);
            ch.added.push(WalkedFile {
                rel: r,
                stamp: Stamp::of(&md),
                dir: dir_id,
            });
        }
    }
    let noted = noted_rels(root, &noted);
    let kept: HashSet<&[u8]> = kept.iter().map(Vec::as_slice).collect();
    let hidden: HashSet<&[u8]> = noted.iter().map(Vec::as_slice).collect();
    let dirs: Vec<&[u8]> = walked.iter().map(Vec::as_slice).collect();
    let unlisted: HashSet<&[u8]> = errors.unlisted.iter().map(Vec::as_slice).collect();
    ch.skipped
        .extend(skipped::list(root, &dirs, &kept, &hidden, &unlisted));
    ch.unreliable |= errors.lost();
}

/// Is the record out of date against the file's current stamp? A record
/// marked for a recheck is, whatever its stamp says.
fn stale(rec: &FileRec, st: &Stamp, no_ino: bool) -> bool {
    !st.same(&rec.stamp(), no_ino) || rec.stamp_flags & format::STAMP_RECHECK != 0
}

/// Record the stat outcome of one known file. A record marked for a recheck
/// counts as modified whatever its stamp says.
fn classify(ch: &mut Changes, id: u32, rel: &[u8], rec: &FileRec, s: Option<Stamp>, no_ino: bool) {
    match s {
        None => {
            ch.note(rel);
            ch.deleted.push(id);
        }
        Some(st) if stale(rec, &st, no_ino) => {
            ch.note(rel);
            ch.modified.push((
                id,
                WalkedFile {
                    rel: rel.to_vec(),
                    stamp: st,
                    dir: rec.dir,
                },
            ));
        }
        _ => {}
    }
}

/// Stat'ed files needed before a check concludes that the file system does
/// not keep inode numbers.
const NO_INO_MIN: usize = 16;

/// Classify every stat'ed file. When most of the `indexed` files differ from
/// their records only by inode or device, the file system does not keep inode numbers (some
/// network and FUSE mounts): the check stops comparing them rather than
/// re-extract the tree every time, and `apply` records `stamp_mode = "no-ino"`.
fn classify_all(
    ch: &mut Changes,
    mut no_ino: bool,
    files: &[(u32, &[u8], &FileRec)],
    st: Vec<Seen>,
    indexed: usize,
) -> bool {
    if !no_ino {
        let moved = files
            .iter()
            .zip(&st)
            .filter(|(f, s)| matches!(s, Ok(Some(s)) if s.moved_only(&f.2.stamp())))
            .count();
        if moved >= NO_INO_MIN && moved * 2 > indexed {
            no_ino = true;
            ch.no_ino = true;
        }
    }
    for ((id, rel, rec), s) in files.iter().zip(st) {
        match s {
            Ok(s) => classify(ch, *id, rel, rec, s, no_ino),
            Err(Unread) => ch.unreliable = true,
        }
    }
    no_ino
}

/// Full stat pass.
pub fn check_stat(idx: &Index, root: &Path, threads: usize) -> Changes {
    check_stat_with(idx, root, None, threads)
}

fn check_stat_with(idx: &Index, root: &Path, lookup: Option<Lookup>, threads: usize) -> Changes {
    let t = Instant::now();
    let checked_ms = now_ms();
    let tree = Tree::open(root);
    let unopened = matches!(&tree, Err(e) if !gone(e));
    let tree = tree.ok();
    let lookup = lookup.unwrap_or_else(|| tree.as_ref().map_or(Lookup::Refusing, Lookup::of));
    let (fsevents_id, fsevents_uuid) = fsevents_cursor(root);
    let k = known(idx);
    let mut ch = Changes {
        method: "stat",
        fsevents_id,
        fsevents_uuid,
        checked_ms,
        unreliable: unopened,
        ..Default::default()
    };
    let tree = tree.as_ref();
    let mut st = stat_many(tree, lookup, &k.files, |f| f.1, tree::is_file, threads);
    let mut dirs: Vec<(&[u8], (Stamp, bool))> = k.dirs.iter().map(|(p, m)| (*p, *m)).collect();
    // in path order: a stat pass that opens directories shares them, and a
    // directory comes before those below it
    dirs.sort_unstable_by_key(|d| d.0);
    let mut ds = stat_many(tree, lookup, &dirs, |d| d.0, tree::is_dir, threads);
    if lookup == Lookup::Leaf {
        drop_below_gone(&dirs, &mut ds, &k.files, &mut st);
    }
    // below a directory that is gone, a failed stat is a deletion
    ch.unreliable |= ds.iter().any(Result::is_err);
    let no_ino = classify_all(&mut ch, idx.no_ino(), &k.files, st, k.files.len());
    let mut changed_dirs: Vec<(Vec<u8>, Stamp)> = Vec::new();
    let mut gone_dirs: HashSet<&[u8]> = HashSet::new();
    for ((rel, old), s) in dirs.iter().zip(ds) {
        match s {
            Ok(Some(st)) if !st.same_dir(&old.0, no_ino) || old.1 => {
                changed_dirs.push((rel.to_vec(), st))
            }
            Ok(None) => {
                gone_dirs.insert(rel);
            }
            _ => {}
        }
    }
    let mut exhausted = false;
    add_dirs(
        &mut changed_dirs,
        listable_again(root, tree, idx.unlisted_dirs(), &mut exhausted),
    );
    ch.unreliable |= exhausted;
    relist_dirs(root, &k, &changed_dirs, &gone_dirs, &mut ch);
    record_gone(&k, &gone_dirs, &mut ch);
    ch.ms = t.elapsed().as_secs_f64() * 1e3;
    ch
}

/// Record the known directories in `gone`, and those below them, as gone.
/// One already zeroed and marked for a recheck is not recorded again: it
/// would be a change on every later check.
fn record_gone(k: &Known, gone: &HashSet<&[u8]>, ch: &mut Changes) {
    if gone.is_empty() {
        return;
    }
    let mut rels: Vec<Vec<u8>> = k
        .dirs
        .iter()
        .filter(|(p, (stamp, recheck))| {
            (gone.contains(*p) || below(gone, p)) && !(*recheck && *stamp == Stamp::default())
        })
        .map(|(p, _)| p.to_vec())
        .collect();
    rels.sort_unstable();
    ch.gone_dirs = rels;
}

/// A leaf lookup follows a symlink swapped in for a directory on the way:
/// clear the stamps of the directories and files below a directory that is
/// gone or no longer a directory. `dirs` is in path order.
fn drop_below_gone<T>(
    dirs: &[(&[u8], T)],
    ds: &mut [Seen],
    files: &[(u32, &[u8], &FileRec)],
    st: &mut [Seen],
) {
    let mut gone: HashSet<&[u8]> = HashSet::new();
    for ((rel, _), s) in dirs.iter().zip(ds.iter_mut()) {
        if matches!(s, Ok(None)) || (!gone.is_empty() && below(&gone, rel)) {
            *s = Ok(None);
            gone.insert(rel);
        }
    }
    if gone.is_empty() {
        return;
    }
    for (f, s) in files.iter().zip(st) {
        if below(&gone, f.1) {
            *s = Ok(None);
        }
    }
}

/// Some directory on the way to `rel` is in `dirs`.
fn below(dirs: &HashSet<&[u8]>, rel: &[u8]) -> bool {
    let mut r = rel;
    while let Some(k) = r.iter().rposition(|&b| b == b'/') {
        r = &r[..k];
        if dirs.contains(r) {
            return true;
        }
    }
    false
}

/// Directories the index could not list that list now, with their stamps.
/// Nothing an FSEvents check reads names a directory a `chmod` made readable,
/// and its entries were never indexed; one still unlistable is no change.
/// `unlisted` is `idx.unlisted_dirs()`; each is looked up through `tree`,
/// which refuses a symlink on the way, and must list to the end. Running out
/// of descriptors or memory on the way sets `exhausted`: whether one lists
/// is then unknown.
fn listable_again(
    root: &Path,
    tree: Option<&Tree>,
    unlisted: Vec<Vec<u8>>,
    exhausted: &mut bool,
) -> Vec<(Vec<u8>, Stamp)> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    let mut on_way = tree::Dirs::default();
    let mut ok = |r: std::io::Result<()>| match r {
        Ok(()) => true,
        Err(e) => {
            *exhausted |= crate::build::exhausted(&e);
            false
        }
    };
    unlisted
        .into_iter()
        .filter_map(|d| {
            let st = tree.stat(&d, &mut on_way);
            let st = st.map_err(|e| ok(Err(e))).ok()?;
            if !tree::is_dir(&st) {
                return None;
            }
            let abs = if d.is_empty() {
                root.to_path_buf()
            } else {
                root.join(as_path(&d))
            };
            let rd = std::fs::read_dir(&abs).map_err(|e| ok(Err(e))).ok()?;
            for e in rd {
                if !ok(e.map(drop)) {
                    return None;
                }
            }
            Some((d, Stamp::of_stat(&st)))
        })
        .collect()
}

/// Add `again` to `changed_dirs`, once each.
fn add_dirs(changed_dirs: &mut Vec<(Vec<u8>, Stamp)>, again: Vec<(Vec<u8>, Stamp)>) {
    for d in again {
        if !changed_dirs.iter().any(|c| c.0 == d.0) {
            changed_dirs.push(d);
        }
    }
}

/// Re-list changed directories to find additions (files and subdirectories).
/// A listed directory is known when a directory record has its path; a listed
/// file, when a file record has its path. A known directory in `gone_dirs`
/// (directories this check found gone or no longer a directory) was replaced
/// while the check ran, and makes the check unreliable.
fn relist_dirs(
    root: &Path,
    k: &Known,
    changed_dirs: &[(Vec<u8>, Stamp)],
    gone_dirs: &HashSet<&[u8]>,
    ch: &mut Changes,
) {
    if changed_dirs.is_empty() {
        return;
    }
    let kids = k.children_of(changed_dirs);
    let dir_ids: HashMap<&[u8], u32> = k.files.iter().map(|f| (parent_of(f.1), f.2.dir)).collect();
    for (dir, new_stamp) in changed_dirs {
        ch.touched_dirs.push(WalkedDir {
            rel: dir.clone(),
            stamp: *new_stamp,
        });
        let known_kids = kids.get(dir.as_slice());
        let dir_id = *dir_ids.get(dir.as_slice()).unwrap_or(&0);
        let (listed, skipped, lost) = list_dir(root, dir);
        ch.unreliable |= lost;
        ch.skipped.push((dir.clone(), skipped));
        for (name, is_dir, stamp) in listed {
            let child_rel = rel::join(dir, &name);
            let known = known_kids.is_some_and(|kids| {
                if is_dir {
                    kids.dirs.contains(&name[..])
                } else {
                    kids.files.contains(&name[..])
                }
            });
            if known {
                // the stat pass may have kept its old files live: walking it
                // would add them a second time
                ch.unreliable |= is_dir && gone_dirs.contains(child_rel.as_slice());
                continue;
            }
            if is_dir {
                walk_new_dir(root, &child_rel, dir_id, ch);
            } else {
                ch.note(&child_rel);
                ch.added.push(WalkedFile {
                    rel: child_rel,
                    stamp,
                    dir: dir_id,
                });
            }
        }
    }
}

/// FSEvents-scoped check (macOS). Returns None when the log is unusable.
#[cfg(not(target_os = "macos"))]
pub fn check_fsevents(_idx: &Index, _root: &Path, _threads: usize) -> Option<Changes> {
    None
}

/// An empty directory beside the index for one FSEvents read, removed after
/// (`.tmp`: the orphan sweep removes one a crash leaves).
#[cfg(target_os = "macos")]
struct Cookie(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Cookie {
    fn new(dir: &Path) -> Option<Cookie> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .subsec_nanos();
        let p = dir.join(format!("fsevents-{}-{nanos}.tmp", std::process::id()));
        std::fs::create_dir(&p).ok()?;
        match std::fs::canonicalize(&p) {
            Ok(c) => Some(Cookie(c)),
            Err(_) => {
                let _ = std::fs::remove_dir(&p);
                None
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Cookie {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// FSEvents-scoped check (macOS). Returns None when the log is unusable.
#[cfg(target_os = "macos")]
pub fn check_fsevents(idx: &Index, root: &Path, threads: usize) -> Option<Changes> {
    let m = &idx.manifest;
    // an id from another event database, or one it has not given yet (a
    // copied or restored index, a reset database), names no events
    let (fsevents_id, fsevents_uuid) = fsevents_cursor(root);
    if m.fsevents_id == 0
        || m.fsevents_id > fsevents_id
        || m.fsevents_uuid.is_empty()
        || m.fsevents_uuid != fsevents_uuid
    {
        return None;
    }
    let t = Instant::now();
    let checked_ms = now_ms();
    let abs_root = std::fs::canonicalize(root).ok()?;
    // a root that is not UTF-8 cannot be named to FSEvents: the stat pass runs
    let root_s = abs_root.to_str()?;
    // the read waits for an event of its own, written beside the index (not
    // in the tree); without writes, the stat pass runs
    if !crate::persist::allowed() {
        return None;
    }
    let cookie = Cookie::new(&idx.dir)?;
    let dirs = greeg_fsevents::changed_dirs_since(
        idx.manifest.fsevents_id,
        root_s,
        cookie.0.to_str()?,
        fsevents_cutoff(),
    )?;
    let mut ch = Changes {
        method: "fsevents",
        fsevents_id,
        fsevents_uuid,
        checked_ms,
        ..Default::default()
    };
    // no event names a directory a change of access made listable, so the
    // ones the build could not list are tried; before `known`, which is the
    // cost of the whole index
    let unlisted = idx.unlisted_dirs();
    // a process that holds a file open writes to it without an event until it
    // closes it: the files the deltas hold are stat'd on every check
    let delta_files: Vec<(u32, &[u8], &FileRec)> = idx.delta_files().collect();
    if dirs.is_empty() && unlisted.is_empty() && delta_files.is_empty() {
        ch.ms = t.elapsed().as_secs_f64() * 1e3;
        return Some(ch);
    }
    let tree = Tree::open(&abs_root).ok()?;
    let mut exhausted = false;
    let again = listable_again(root, Some(&tree), unlisted, &mut exhausted);
    ch.unreliable |= exhausted;
    if dirs.is_empty() && again.is_empty() && delta_files.is_empty() {
        ch.ms = t.elapsed().as_secs_f64() * 1e3;
        return Some(ch);
    }
    if dirs.is_empty() && again.is_empty() {
        let st = stat_many(
            Some(&tree),
            Lookup::Refusing,
            &delta_files,
            |f| f.1,
            tree::is_file,
            threads,
        );
        let indexed = idx.base.n_files as usize + delta_files.len();
        classify_all(&mut ch, idx.no_ino(), &delta_files, st, indexed);
        ch.ms = t.elapsed().as_secs_f64() * 1e3;
        return Some(ch);
    }
    // only the full pass checks the directories on the way for a leaf lookup
    if Lookup::of(&tree) == Lookup::Leaf {
        return None;
    }
    let k = known(idx);
    // the cookie's directory is named when a cookie comes or goes
    let cookie_dir = cookie.0.parent().map(|p| p.as_os_str().as_bytes());
    // relative dir set
    let mut rels: HashSet<Vec<u8>> = HashSet::new();
    for d in &dirs {
        let Some(r) = event_rel(root_s.as_bytes(), d) else {
            if cookie_dir.is_some_and(|c| event_rel(c, d) == Some(&[])) {
                continue;
            }
            // another spelling of the root (`/System/Volumes/Data/…`): the
            // stat pass answers, and the event id stays where it was
            return None;
        };
        // events on paths outside the index (ignored dirs) still matter when they are
        // new: their parent appears too, so only known dirs and the root are listed.
        rels.insert(r.to_vec());
    }
    // known dirs whose entry list moved: a rename or removal of a subdirectory
    // reports only the parent, so every known file below it is re-stat'd too
    let mut changed_dirs = Vec::new();
    let mut moved: HashSet<&[u8]> = HashSet::new();
    let mut gone_dirs: HashSet<&[u8]> = HashSet::new();
    let mut on_way = tree::Dirs::default();
    for r in &rels {
        let Some((old, recheck)) = k.dirs.get(r.as_slice()) else {
            continue;
        };
        match tree.stat(r, &mut on_way) {
            Ok(st) if !tree::is_dir(&st) => {
                gone_dirs.insert(r.as_slice());
            }
            Ok(st) => {
                let st = Stamp::of_stat(&st);
                // an event names the directory, but a racy listing's stamp may not show it
                if !st.same_dir(old, idx.no_ino()) || *recheck {
                    changed_dirs.push((r.clone(), st));
                    moved.insert(r.as_slice());
                }
            }
            Err(e) if !gone(&e) => ch.unreliable = true,
            Err(_) => {
                gone_dirs.insert(r.as_slice());
            }
        }
    }
    let under_moved = |rel: &[u8]| -> bool {
        if moved.is_empty() {
            return false;
        }
        if moved.contains(&b""[..]) {
            return true;
        }
        let mut end = rel.len();
        while let Some(k) = rel[..end].iter().rposition(|&b| b == b'/') {
            if moved.contains(&rel[..k]) {
                return true;
            }
            end = k;
        }
        false
    };
    // a directory swapped in by rename keeps its path: stat every known
    // directory below one whose entries moved
    let mut below_moved: Vec<(&[u8], (Stamp, bool))> = k
        .dirs
        .iter()
        .filter(|(p, _)| !rels.contains(**p) && under_moved(p))
        .map(|(p, m)| (*p, *m))
        .collect();
    below_moved.sort_unstable_by_key(|d| d.0);
    let ds = stat_many(
        Some(&tree),
        Lookup::Refusing,
        &below_moved,
        |d| d.0,
        tree::is_dir,
        threads,
    );
    let mut moved_dirs = Vec::new();
    for ((rel, old), s) in below_moved.iter().zip(ds) {
        match s {
            Ok(Some(st)) if !st.same_dir(&old.0, idx.no_ino()) || old.1 => {
                moved_dirs.push((rel.to_vec(), st))
            }
            Ok(None) => {
                gone_dirs.insert(rel);
            }
            Ok(_) => {}
            Err(Unread) => ch.unreliable = true,
        }
    }
    changed_dirs.extend(moved_dirs);
    // stat files whose parent dir changed, or that live below a dir whose entries moved,
    // and the files the deltas hold
    let files: Vec<(u32, &[u8], &FileRec)> = k
        .files
        .iter()
        .filter(|f| rels.contains(parent_of(f.1)) || under_moved(f.1) || f.0 >= idx.base.n_files)
        .copied()
        .collect();
    let st = stat_many(
        Some(&tree),
        Lookup::Refusing,
        &files,
        |f| f.1,
        tree::is_file,
        threads,
    );
    classify_all(&mut ch, idx.no_ino(), &files, st, k.files.len());
    add_dirs(&mut changed_dirs, again);
    relist_dirs(root, &k, &changed_dirs, &gone_dirs, &mut ch);
    record_gone(&k, &gone_dirs, &mut ch);
    ch.ms = t.elapsed().as_secs_f64() * 1e3;
    Some(ch)
}

/// `path`, a directory an event names, relative to `root`; `None` when it is
/// neither the root nor below it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn event_rel<'a>(root: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    fn trim(mut p: &[u8]) -> &[u8] {
        while let [rest @ .., b'/'] = p {
            p = rest;
        }
        p
    }
    match trim(path).strip_prefix(trim(root))? {
        [] => Some(&[]),
        [b'/', rest @ ..] => Some(rest),
        _ => None,
    }
}

/// The check to run for an explicit choice of method: a retry after
/// another writer published, or the detached refresh of an answer-first
/// query. FSEvents on large macOS trees, else the stat pass.
pub fn explicit_mode(idx: &Index) -> Mode {
    // a stale stat pass runs now: it is the check that sees a file held open
    // by a writer, and publishing it records the pass
    if cfg!(target_os = "macos")
        && idx.base.n_files >= 8000
        && !stat_pass_stale(idx.manifest.stat_pass_unix_ms, now_ms())
    {
        Mode::FsEvents
    } else {
        Mode::Stat
    }
}

/// Decide and run the check for `mode`. `threads` is the stat pool size.
pub fn check(idx: &Index, root: &Path, mode: Mode, threads: usize) -> Option<Changes> {
    let mut ch = check_tree(idx, root, mode, threads)?;
    let m = &idx.manifest;
    if !m.ignore_inputs.is_empty() && m.ignore_inputs != crate::ignores::digest(root) {
        ch.rebuild.get_or_insert(RebuildReason::IgnoreInputs);
    }
    if m.derivation != crate::derive::derivation() {
        ch.rebuild.get_or_insert(RebuildReason::Derivation);
    }
    if !m.resolver_inputs.is_empty()
        && m.resolver_inputs != crate::ignores::digest_under(root, &m.resolver_files)
    {
        ch.rebuild.get_or_insert(RebuildReason::ResolverInputs);
    }
    if ch.rebuild.is_none() && !(ch.added.is_empty() && ch.deleted.is_empty()) {
        reresolve(idx, root, &mut ch);
    }
    Some(ch)
}

/// Stat each of `rels`, paths the caller names that the index holds live, and
/// add to `ch.modified` those whose stamp differs from their record and that
/// `ch` does not already list. A process that holds a file open changes it
/// without an event, and a check that reads only events does not see it.
pub fn stat_named(idx: &Index, root: &Path, rels: &[Vec<u8>], ch: &mut Changes) {
    if rels.is_empty() {
        return;
    }
    // one pass over the index, whatever the number of names
    let wanted: HashSet<&[u8]> = rels.iter().map(|r| r.as_slice()).collect();
    let held: HashMap<&[u8], (u32, &FileRec)> = idx
        .live_files()
        .filter(|(_, r, _)| wanted.contains(r))
        .map(|(id, r, rec)| (r, (id, rec)))
        .collect();
    for rel in rels {
        let Some(&(id, rec)) = held.get(rel.as_slice()) else {
            continue;
        };
        if ch.modified.iter().any(|(m, _)| *m == id) || ch.deleted.contains(&id) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(root.join(as_path(rel))) else {
            continue;
        };
        if !md.is_file() {
            continue;
        }
        let st = Stamp::of(&md);
        if stale(rec, &st, idx.no_ino()) {
            ch.note(rel);
            ch.modified.push((
                id,
                WalkedFile {
                    rel: rel.clone(),
                    stamp: st,
                    dir: rec.dir,
                },
            ));
        }
    }
}

/// Add to `ch.modified` the unchanged files whose imports resolve to another
/// file once `ch` adds and deletes files, so the delta extracts them again
/// and their edges match a clean build. Resolution reads only the stored
/// module and the file set; Kotlin's is not repeated (`graph_changes`).
fn reresolve(idx: &Index, root: &Path, ch: &mut Changes) {
    use greeg_lang::Lang;
    let deleted: HashSet<u32> = ch.deleted.iter().copied().collect();
    let modified: HashSet<u32> = ch.modified.iter().map(|(id, _)| *id).collect();
    let skip = |id: u32| deleted.contains(&id) || modified.contains(&id);
    let changed: Vec<&str> = ch
        .added
        .iter()
        .map(|w| &w.rel[..])
        .chain(ch.deleted.iter().filter_map(|&id| idx.path(id)))
        .filter_map(|r| std::str::from_utf8(r).ok())
        .collect();
    let configured = idx.manifest.resolver_names.as_deref();
    let reach = Reach::of(&changed, configured, |dir| {
        idx.live_files()
            .any(|(_, rel, _)| rel.starts_with(dir.as_bytes()))
    });
    let candidates: Vec<(u32, &str, Lang)> = idx
        .live_files()
        .filter(|(id, _, _)| !idx.imports_of(*id).is_empty() && !skip(*id))
        .filter_map(|(id, rel, _)| {
            let rel = std::str::from_utf8(rel).ok()?;
            let lang = Lang::from_path(Path::new(rel));
            idx.imports_of(id)
                .iter()
                .any(|im| reach.may_move(lang, rel, idx.import_raw(id, im)))
                .then_some((id, rel, lang))
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let next = idx.next_id();
    let mut rels: Vec<(u32, &str)> = idx
        .live_files()
        .filter(|(id, _, _)| !deleted.contains(id))
        .filter_map(|(id, rel, _)| Some((id, std::str::from_utf8(rel).ok()?)))
        .collect();
    rels.extend(
        ch.added
            .iter()
            .enumerate()
            .filter_map(|(i, w)| Some((next + i as u32, std::str::from_utf8(&w.rel).ok()?))),
    );
    let path_of = |id: u32| -> Option<&[u8]> {
        if id >= next {
            ch.added.get((id - next) as usize).map(|w| &w.rel[..])
        } else {
            idx.path(id)
        }
    };
    let resolver = crate::resolve::Resolver::new(root, &rels, std::iter::empty());
    let mut again = Vec::new();
    for (id, rel, lang) in candidates {
        let ctx = resolver.file_ctx(lang, rel);
        let moved = idx.imports_of(id).iter().any(|im| {
            let module = idx.import_raw(id, im);
            if !reach.may_move(lang, rel, module) {
                return false;
            }
            let now = resolver
                .resolve_module(lang, rel, &ctx, module, false)
                .first()
                .and_then(|&t| path_of(t));
            let was = (im.target != NONE)
                .then(|| idx.latest(im.target))
                .filter(|&t| idx.is_live(t) && !deleted.contains(&t))
                .and_then(|t| idx.path(t));
            now != was
        });
        if moved && let Some(rec) = idx.rec(id) {
            again.push((
                id,
                WalkedFile {
                    rel: rel.as_bytes().to_vec(),
                    stamp: rec.stamp(),
                    dir: rec.dir,
                },
            ));
        }
    }
    ch.modified.extend(again);
}

/// A JS import's name without the extension resolution may swap for another.
fn js_stem(name: &str) -> &str {
    [".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .find_map(|e| name.strip_suffix(e))
        .unwrap_or(name)
}

/// Which stored imports a set of added and deleted files can move, per
/// language. Resolution probes paths built from an import's module; an
/// import none of whose probes is a changed file resolves as before. Where a
/// probe's name does not come from the module text, every import is resolved.
#[derive(Default)]
struct Reach<'a> {
    py: Names<'a>,
    rs: Names<'a>,
    js: Names<'a>,
    /// A bare JS or TS import (an alias or package name) may reach a changed
    /// file through configuration, whatever it names.
    bare: bool,
}

#[derive(Default)]
enum Names<'a> {
    #[default]
    None,
    Some(HashSet<&'a str>),
    All,
}

impl<'a> Names<'a> {
    fn add(&mut self, name: &'a str) {
        match self {
            Names::None => *self = Names::Some(HashSet::from_iter([name])),
            Names::Some(s) => {
                s.insert(name);
            }
            Names::All => {}
        }
    }
    fn any<'b>(&self, mut names: impl Iterator<Item = &'b str>) -> bool {
        match self {
            Names::None => false,
            Names::Some(s) => names.any(|n| s.contains(n)),
            Names::All => true,
        }
    }
}

impl<'a> Reach<'a> {
    /// `configured`: the build's `Manifest::resolver_names`. `has_dir(d)`:
    /// does a live path start with `d` (ending in `/`)?
    fn of(
        changed: &[&'a str],
        configured: Option<&[String]>,
        has_dir: impl Fn(&str) -> bool,
    ) -> Self {
        let mut r = Reach::default();
        for &p in changed {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            let parent = dir.rsplit('/').next().unwrap_or("");
            if let Some(stem) = name.strip_suffix(".py") {
                // `pkg/__init__.py` also answers imports that name no file
                if name == "__init__.py" {
                    r.py = Names::All;
                } else {
                    r.py.add(stem);
                }
            }
            if let Some(stem) = name.strip_suffix(".rs") {
                // `lib.rs`, `mod.rs` and `main.rs`, or `x.rs` beside a
                // directory `x/`, are probed for a module's own directory
                let dir_named = if dir.is_empty() {
                    format!("{stem}/")
                } else {
                    format!("{dir}/{stem}/")
                };
                if matches!(name, "lib.rs" | "mod.rs" | "main.rs") || has_dir(&dir_named) {
                    r.rs = Names::All;
                } else {
                    r.rs.add(stem);
                }
            }
            // a JS or TS import may name any file: as written, without its
            // extension, or as its directory's index
            r.js.add(name);
            if let Some((stem, ext)) = name.rsplit_once('.')
                && matches!(
                    ext,
                    "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts"
                )
            {
                r.js.add(stem.strip_suffix(".d").unwrap_or(stem));
                r.js.add(stem);
            }
            if name.starts_with("index.") {
                r.js.add(parent);
            }
        }
        r.bare = match configured {
            None => !changed.is_empty(),
            Some(names) => names
                .iter()
                .any(|n| n == "*" || r.js.any([n.as_str(), js_stem(n)].into_iter())),
        };
        r
    }

    /// Can an import of `module` in the `lang` file `from` resolve to
    /// another file?
    fn may_move(&self, lang: greeg_lang::Lang, from: &str, module: &str) -> bool {
        use greeg_lang::Lang;
        match lang {
            Lang::Python => self.py.any(module.split('.')),
            Lang::Rust => self.rs.any(module.split("::")),
            Lang::JavaScript | Lang::TypeScript => {
                if module.starts_with('/') || module.starts_with("node:") {
                    return false;
                }
                let relative = matches!(module, "." | "..")
                    || module.starts_with("./")
                    || module.starts_with("../");
                let last = module.rsplit('/').next().unwrap_or("");
                if relative && matches!(last, "" | "." | "..") {
                    // a directory named by the importer's path
                    use crate::resolve::{dir_of, join, normalize};
                    let dir = normalize(&join(dir_of(from), module));
                    return self.js.any(dir.rsplit('/').take(1));
                }
                if !relative && self.bare {
                    return true;
                }
                // a relative import, an alias ending in `*`, `baseUrl` and a
                // package's subpath all probe the module's own last name
                self.js.any([last, js_stem(last)].into_iter())
            }
            _ => false,
        }
    }
}

fn check_tree(idx: &Index, root: &Path, mode: Mode, threads: usize) -> Option<Changes> {
    match mode {
        Mode::None => None,
        Mode::Stat => Some(check_stat(idx, root, threads)),
        Mode::FsEvents => {
            check_fsevents(idx, root, threads).or_else(|| Some(check_stat(idx, root, threads)))
        }
        Mode::Auto => {
            // FSEvents costs ~10 ms of stream setup regardless of tree size; the
            // stat pass is cheaper below a few thousand files (measured 0.8 ms at 849).
            if cfg!(target_os = "macos")
                && idx.base.n_files >= 8000
                && !stat_pass_stale(idx.manifest.stat_pass_unix_ms, now_ms())
                && let Some(c) = check_fsevents(idx, root, threads)
            {
                return Some(c);
            }
            Some(check_stat(idx, root, threads))
        }
    }
}

/// Was the index verified within `window` ms before `now`? A stamp from the
/// future, left by a clock that stepped back, was not.
fn verified_within(verified: u64, now: u64, window: u64) -> bool {
    verified <= now && now - verified < window
}

/// Does the on-disk manifest still describe the index `idx` was opened from?
fn same_index(idx: &Index, cur: &crate::Manifest) -> bool {
    cur.snapshot() == idx.manifest.snapshot()
}

/// Apply changes as a new delta segment; update the manifest. Returns the
/// number of files re-extracted. Runs under the writer lock and re-reads the
/// manifest first: if a build or another query republished since `idx` was
/// opened, the delta (computed against stale ids) is skipped and 0 is
/// returned; the caller reopens the index either way. With no change to
/// publish it only refreshes the verification stamp, and only when the lock
/// is free at once: a busy lock returns 0 and leaves the stamp as it is.
pub fn apply(idx: &Index, root: &Path, ch: &Changes) -> Result<usize> {
    if ch.unreliable {
        return Ok(0);
    }
    let (fsid, uuid) = if ch.fsevents_id != 0 {
        (ch.fsevents_id, ch.fsevents_uuid.clone())
    } else {
        fsevents_cursor(root)
    };
    // a stored id the FSEvents check refuses is replaced at once
    let m0 = &idx.manifest;
    let cursor_moves = fsid != 0 && (m0.fsevents_id > fsid || m0.fsevents_uuid != uuid);
    if ch.is_empty() {
        let now = now_ms();
        // nothing to publish: refresh the verification stamp, at most once per second
        // a stat pass is recorded even then, once the recorded one is older
        // than the throttle: `STAT_PASS_INTERVAL` is read from it
        let stat_due = ch.method == "stat"
            && !verified_within(idx.manifest.stat_pass_unix_ms, now, VERIFY_WRITE_MS);
        if !ch.no_ino
            && !cursor_moves
            && !stat_due
            && verified_within(idx.manifest.verified_unix_ms, now, VERIFY_WRITE_MS)
        {
            return Ok(0);
        }
        // readers never wait on a writer: a busy lock leaves the stamp to a
        // later check
        let Some(_lock) = crate::lock::try_writer(&idx.dir)? else {
            return Ok(0);
        };
        let Some(mut m) = read_manifest(&idx.dir) else {
            return Ok(0);
        };
        if !same_index(idx, &m) {
            return Ok(0);
        }
        // never a stamp from the future, even if the clock stepped back
        m.verified_unix_ms = m.verified_unix_ms.max(ch.checked_ms).min(now);
        if ch.method == "stat" {
            m.stat_pass_unix_ms = ch.checked_ms.min(now);
        }
        if fsid != 0 {
            m.fsevents_id = fsid;
            m.fsevents_uuid = uuid;
        }
        if ch.no_ino {
            m.stamp_mode = crate::STAMP_NO_INO.into();
        }
        // an idle index drops what the last publication superseded here
        let (retired, due) = crate::snapshot::retire(&m.retired, [], now);
        m.retired = retired;
        write_manifest(&idx.dir, &m)?;
        crate::snapshot::clean(&idx.dir, &m, &due, false, now);
        return Ok(0);
    }
    let first_id = idx.next_id();
    let mut files: Vec<WalkedFile> = Vec::with_capacity(ch.modified.len() + ch.added.len());
    let mut prev: Vec<u32> = Vec::with_capacity(files.capacity());
    let mut tomb = RoaringBitmap::new();
    for (id, w) in &ch.modified {
        tomb.insert(*id);
        prev.push(*id);
        files.push(w.clone());
    }
    for id in &ch.deleted {
        tomb.insert(*id);
    }
    for w in &ch.added {
        prev.push(NONE);
        files.push(w.clone());
    }
    let mut dirs: Vec<WalkedDir> = ch.added_dirs.clone();
    dirs.extend(ch.touched_dirs.iter().cloned());
    dirs.extend(ch.gone_dirs.iter().map(|rel| WalkedDir {
        rel: rel.clone(),
        stamp: Stamp::default(),
    }));
    // extraction runs outside the lock; only the publish is serialized
    // the check listed the directories after it began
    let listed_ns = ch.checked_ms as i64 * 1_000_000;
    let body = build_delta(idx, root, first_id, &files, &prev, &dirs, listed_ns, &tomb)?;
    // a delta built from bytes that failed their check is not published
    if idx.corrupt() {
        return Ok(0);
    }
    // an index without the record stays without it: coverage unknown
    let skipped = if ch.skipped.is_empty() {
        None
    } else {
        idx.skipped().and_then(|mut s| {
            let before = s.clone();
            s.update(&ch.skipped);
            (s != before).then_some(s)
        })
    };
    let _lock = crate::lock::writer(&idx.dir)?;
    let Some(mut m) = read_manifest(&idx.dir) else {
        return Ok(0);
    };
    if !same_index(idx, &m) {
        return Ok(0);
    }
    let n = idx.deltas.len() as u32 + 1;
    let id = format::Ident {
        epoch: m.epoch,
        seq: n,
    };
    // not fsynced: a torn delta fails `Index::open` and rebuilds, and the
    // F_FULLFSYNC was 4–5 ms of every post-edit query (M10)
    let root = format::write_atomic_with(
        &idx.dir.join(m.delta(n)),
        format::COMP_DELTA,
        id,
        &body,
        crate::integrity::BLOCK,
        false,
    )?;
    m.roots.insert(m.delta(n), root);
    let now = now_ms();
    let mut superseded = Vec::new();
    if let Some(s) = skipped {
        let name = m.delta_skipped(n);
        let root = s.write(&idx.dir.join(&name), id)?;
        m.roots.insert(name.clone(), root);
        let old = std::mem::replace(&mut m.skipped, name);
        m.roots.remove(&old);
        superseded.push(old);
    }
    let (retired, due) = crate::snapshot::retire(&m.retired, superseded, now);
    m.retired = retired;
    m.deltas = n;
    m.tombstones += tomb.len() as u32;
    let membership = ch.added.iter().map(|w| &w.rel[..]);
    let gone = ch.deleted.iter().filter_map(|&id| idx.path(id));
    m.graph_changes += membership
        .chain(gone)
        .filter(|r| not_resolved_again(r))
        .count() as u32;
    if ch.no_ino {
        m.stamp_mode = crate::STAMP_NO_INO.into();
    }
    m.verified_unix_ms = ch.checked_ms.min(now_ms());
    if ch.method == "stat" {
        m.stat_pass_unix_ms = ch.checked_ms.min(now_ms());
    }
    if fsid != 0 {
        m.fsevents_id = fsid;
        m.fsevents_uuid = uuid;
    }
    write_manifest(&idx.dir, &m)?;
    crate::snapshot::clean(&idx.dir, &m, &due, false, now);
    crate::legacy::clean(crate::repo_of(&idx.dir), now_ms());
    Ok(files.len())
}

/// The current FSEvents id and the UUID of the event database of `root`'s
/// device, which ids belong to; `(0, "")` off macOS, and the UUID is empty
/// when the device has none.
pub(crate) fn fsevents_cursor(root: &Path) -> (u64, String) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        let uuid = std::fs::metadata(root)
            .ok()
            .and_then(|m| greeg_fsevents::device_uuid(m.dev()))
            .unwrap_or_default();
        (greeg_fsevents::current_id(), uuid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = root;
        (0, String::new())
    }
}

/// Files whose importers `reresolve` does not resolve again when they are
/// added or deleted.
fn not_resolved_again(rel: &[u8]) -> bool {
    greeg_lang::Lang::from_path(as_path(rel)) == greeg_lang::Lang::Kotlin
}

/// Should a full rebuild be spawned instead of applying inline?
pub fn needs_rebuild(idx: &Index, ch: &Changes) -> bool {
    rebuild_reason(idx, ch).is_some()
}

/// Why `ch` needs a full rebuild of `idx`, if it does.
pub fn rebuild_reason(idx: &Index, ch: &Changes) -> Option<RebuildReason> {
    ch.rebuild.or_else(|| {
        (ch.count() > 2000
            || idx.deltas.len() >= 16
            || (idx.tomb.len() + ch.count() as u64) * 20 > idx.base.n_files as u64)
            .then_some(RebuildReason::Threshold)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_stat_pass_is_stale_when_never_run_old_or_from_the_future() {
        let now = 10_000_000;
        assert!(stat_pass_stale(0, now));
        assert!(stat_pass_stale(now - 61_000, now));
        assert!(stat_pass_stale(now + 5_000, now));
        assert!(!stat_pass_stale(now - 1_000, now));
    }

    #[test]
    fn an_event_path_is_relative_to_the_root_only_below_it() {
        fn rel<'a>(root: &str, path: &'a str) -> Option<&'a [u8]> {
            event_rel(root.as_bytes(), path.as_bytes())
        }
        assert_eq!(rel("/r/tree", "/r/tree/a/b/"), Some(&b"a/b"[..]));
        assert_eq!(rel("/r/tree", "/r/tree/"), Some(&b""[..]));
        assert_eq!(rel("/r/tree", "/r/tree"), Some(&b""[..]));
        assert_eq!(rel("/", "/a/"), Some(&b"a"[..]));
        assert_eq!(rel("/r/tree", "/r/treehouse/a/"), None);
        assert_eq!(rel("/r/tree", "/r/"), None);
        // FSEvents names the short spelling of a root given through the Data volume
        assert_eq!(
            rel("/System/Volumes/Data/Users/u/p", "/Users/u/p/src/"),
            None
        );
    }

    #[test]
    fn only_not_found_errors_mean_a_file_is_gone() {
        let os = std::io::Error::from_raw_os_error;
        for e in [libc::ENOENT, libc::ENOTDIR, libc::ELOOP] {
            assert!(gone(&os(e)), "{e}");
        }
        for e in [
            libc::EACCES,
            libc::EPERM,
            libc::EIO,
            libc::ESTALE,
            libc::EINVAL,
        ] {
            assert!(!gone(&os(e)), "{e}");
        }
        assert!(gone(
            &tree::Tree::open(Path::new("/"))
                .unwrap()
                .lstat(b"../x")
                .unwrap_err()
        ));
    }

    #[test]
    fn only_imports_a_changed_file_can_answer_are_resolved_again() {
        use greeg_lang::Lang::{JavaScript, Python, Rust, TypeScript};
        let dirs = ["src/net/"];
        let reach = |changed: &[&'static str]| Reach::of(changed, None, |d| dirs.contains(&d));
        let r = reach(&["src/other.rs", "pkg/util.py", "web/lib/index.ts"]);
        assert!(r.may_move(Rust, "web/app/main.ts", "crate::other::Thing"));
        assert!(!r.may_move(Rust, "web/app/main.ts", "super::Thing"));
        assert!(r.may_move(Python, "web/app/main.ts", "pkg.util"));
        assert!(r.may_move(Python, "web/app/main.ts", "..util"));
        assert!(!r.may_move(Python, "web/app/main.ts", "pkg.other"));
        assert!(r.may_move(TypeScript, "web/app/main.ts", "../lib"));
        assert!(r.may_move(TypeScript, "web/app/main.ts", "./index.js"));
        assert!(!r.may_move(TypeScript, "web/app/main.ts", "./other"));
        // `.` and `..` name a directory by the importer's path
        assert!(r.may_move(JavaScript, "web/lib/x.ts", "."));
        assert!(r.may_move(JavaScript, "web/lib/sub/y.ts", ".."));
        assert!(!r.may_move(JavaScript, "web/app/main.ts", "."));
        assert!(!r.may_move(JavaScript, "web/app/main.ts", ".."));
        // without the names configuration fixes, any bare import may move
        for m in ["@app/x", "react", ""] {
            assert!(r.may_move(JavaScript, "web/app/main.ts", m), "{m}");
        }
        let r = reach(&["types/x.d.ts"]);
        assert!(r.may_move(TypeScript, "web/app/main.ts", "./x"));
        assert!(
            !r.may_move(Rust, "web/app/main.ts", "crate::x")
                && !r.may_move(Python, "web/app/main.ts", "x")
        );
        // probed for a module's own directory, whatever the module says
        for changed in ["src/net.rs", "src/a/mod.rs", "lib.rs"] {
            assert!(
                reach(&[changed]).may_move(Rust, "web/app/main.ts", "super::Thing"),
                "{changed}"
            );
        }
        assert!(reach(&["pkg/__init__.py"]).may_move(Python, "web/app/main.ts", "."));
        assert!(!reach(&["notes.md"]).may_move(Python, "web/app/main.ts", "notes"));
        assert!(
            !r.may_move(TypeScript, "web/app/main.ts", "node:fs")
                && !r.may_move(TypeScript, "web/app/main.ts", "/abs")
        );

        // with the names configuration fixes, a bare import is resolved
        // again only when it or the configuration can name a changed file
        let with = |changed: &[&'static str], names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            Reach::of(changed, Some(&names), |_| false).may_move(
                TypeScript,
                "web/app/main.ts",
                "@x",
            )
        };
        assert!(!with(&["notes.md"], &[]));
        assert!(!with(&["src/other.ts"], &["impl.ts"]));
        assert!(with(&["src/x/impl.ts"], &["impl.ts"]));
        assert!(with(&["dist/start.ts"], &["start.js"]));
        assert!(with(&["packages/a/src/index.ts"], &["index", "main"]));
        assert!(with(&["notes.md"], &["*"]));
        let names = Vec::new();
        let r = Reach::of(&["src/react.ts"], Some(&names), |_| false);
        assert!(
            r.may_move(TypeScript, "web/app/main.ts", "react")
                && r.may_move(TypeScript, "web/app/main.ts", "@app/react")
        );
        assert!(!r.may_move(TypeScript, "web/app/main.ts", "vue"));
    }

    #[test]
    fn inode_only_changes_switch_to_no_ino_mode_only_when_most_files_show_them() {
        let stamp = |ino: u64| Stamp {
            size: 10,
            mtime_ns: 1_000,
            ctime_ns: 2_000,
            ino,
            dev: 1,
        };
        let rec = |ino: u64| FileRec {
            size: 10,
            mtime_ns: 1_000,
            ctime_ns: 2_000,
            ino,
            dev: 1,
            ..bytemuck::Zeroable::zeroed()
        };
        let recs: Vec<FileRec> = (0..20).map(rec).collect();
        let files: Vec<(u32, &[u8], &FileRec)> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| (i as u32, &b"f"[..], r))
            .collect();

        // every inode moved and nothing else: inode numbers are not kept
        let mut ch = Changes::default();
        assert!(classify_all(
            &mut ch,
            false,
            &files,
            (0..20).map(|i| Ok(Some(stamp(i + 100)))).collect(),
            20
        ));
        assert!(ch.no_ino && ch.modified.is_empty());

        // three atomic replaces among stable inodes are changes
        let mut ch = Changes::default();
        let st = (0..20)
            .map(|i| Ok(Some(stamp(if i < 3 { i + 100 } else { i }))))
            .collect();
        assert!(!classify_all(&mut ch, false, &files, st, 20));
        assert!(!ch.no_ino);
        assert_eq!(
            ch.modified.iter().map(|m| m.0).collect::<Vec<_>>(),
            [0, 1, 2]
        );

        // a subset of the index, as FSEvents stats, is weighed against the
        // whole of it: moved inodes there are replacements
        let mut ch = Changes::default();
        assert!(!classify_all(
            &mut ch,
            false,
            &files,
            (0..20).map(|i| Ok(Some(stamp(i + 100)))).collect(),
            100
        ));
        assert!(!ch.no_ino && ch.modified.len() == 20);

        // a stat that failed for another reason is no deletion
        let mut ch = Changes::default();
        let st = (0..20)
            .map(|i| {
                if i == 4 {
                    Err(Unread)
                } else {
                    Ok(Some(stamp(i)))
                }
            })
            .collect();
        classify_all(&mut ch, false, &files, st, 20);
        assert!(ch.unreliable && ch.deleted.is_empty() && ch.modified.is_empty());

        // a recheck mark is a change even with an identical stamp
        let mut marked = recs.clone();
        marked[5].stamp_flags = format::STAMP_RECHECK;
        let files: Vec<(u32, &[u8], &FileRec)> = marked
            .iter()
            .enumerate()
            .map(|(i, r)| (i as u32, &b"f"[..], r))
            .collect();
        let mut ch = Changes::default();
        classify_all(
            &mut ch,
            false,
            &files,
            (0..20).map(|i| Ok(Some(stamp(i)))).collect(),
            20,
        );
        assert_eq!(ch.modified.iter().map(|m| m.0).collect::<Vec<_>>(), [5]);
    }
    use crate::build::{BuildOpts, build};
    use crate::format::NONE;

    fn tree(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("greeg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = base.join("index");
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        (base, root, dir)
    }

    #[test]
    fn a_reader_keeps_its_skipped_record_across_a_rebuild() {
        let (base, root, dir) = tree("skipped-rebuild");
        fs::write(root.join(".hidden.rs"), "fn h() {}\n").unwrap();
        fs::write(root.join("pkg/a.rs"), "fn a() {}\n").unwrap();
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let before = Index::open(&dir).unwrap();
        // the rebuild retires the previous build, and its grace period ends
        build(&root, &dir, &opts).unwrap();
        assert!(crate::snapshot::expire_retired(&dir) > 0);
        assert!(!dir.join(&before.manifest.skipped).exists());
        let sk = before.skipped().expect("record kept by the open index");
        assert!(sk.entries().any(|(rel, _)| rel == b".hidden.rs"));
        let _ = fs::remove_dir_all(&base);
    }

    /// A directory swapped for a symlink loses its files, and nothing below
    /// the symlink is indexed, however the stat pass looks entries up.
    #[test]
    fn a_directory_swapped_for_a_symlink_drops_its_files() {
        let (base, root, dir) = tree("swapped-dir");
        fs::create_dir_all(root.join("pkg/deep")).unwrap();
        fs::write(root.join("pkg/a.rs"), "fn a() {}\n").unwrap();
        fs::write(root.join("pkg/deep/b.rs"), "fn b() {}\n").unwrap();
        fs::write(root.join("top.rs"), "fn top() {}\n").unwrap();
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let idx = Index::open(&dir).unwrap();
        let outside = base.join("outside");
        fs::create_dir_all(outside.join("deep")).unwrap();
        for f in ["a.rs", "c.rs", "deep/b.rs", "deep/d.rs"] {
            fs::write(outside.join(f), "fn outside() {}\n").unwrap();
        }
        fs::rename(root.join("pkg"), base.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("pkg")).unwrap();
        let mut gone = [id_of(&idx, "pkg/a.rs"), id_of(&idx, "pkg/deep/b.rs")];
        gone.sort_unstable();
        for lookup in [Some(Lookup::Leaf), None] {
            let mut ch = check_stat_with(&idx, &root, lookup, 1);
            ch.deleted.sort_unstable();
            assert_eq!(ch.deleted, gone, "{lookup:?}");
            assert!(ch.modified.is_empty(), "{lookup:?}");
            let below = |rel: &[u8]| rel.starts_with(b"pkg/");
            assert!(!ch.added.iter().any(|f| below(&f.rel)), "{lookup:?}");
            assert!(!ch.added_dirs.iter().any(|d| below(&d.rel)), "{lookup:?}");
            assert!(!ch.touched_dirs.iter().any(|d| below(&d.rel)), "{lookup:?}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    /// A known directory gone at its stat and listed again was replaced
    /// while the check ran: the check publishes nothing rather than walk it
    /// as new beside its still-live files.
    #[test]
    fn a_directory_gone_then_listed_again_makes_the_check_unreliable() {
        let (base, root, dir) = tree("gone-relisted");
        fs::create_dir_all(root.join("d/sub")).unwrap();
        fs::write(root.join("d/g.txt"), "g\n").unwrap();
        fs::write(root.join("d/sub/f.txt"), "f\n").unwrap();
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let idx = Index::open(&dir).unwrap();
        let k = known(&idx);
        let changed_dirs = [(Vec::new(), Stamp::default())];
        let below = |rel: &[u8]| rel.starts_with(b"d/");

        let mut ch = Changes::default();
        relist_dirs(
            &root,
            &k,
            &changed_dirs,
            &HashSet::from([&b"d"[..]]),
            &mut ch,
        );
        assert!(ch.unreliable);
        assert!(!ch.added.iter().any(|f| below(&f.rel)));
        assert!(!ch.added_dirs.iter().any(|d| below(&d.rel)));
        assert_eq!(apply(&idx, &root, &ch).unwrap(), 0);
        let after = Index::open(&dir).unwrap();
        for rel in ["d/g.txt", "d/sub/f.txt"] {
            let live = after
                .live_files()
                .filter(|(_, r, _)| *r == rel.as_bytes())
                .count();
            assert_eq!(live, 1, "{rel}");
        }

        let mut ch = Changes::default();
        relist_dirs(&root, &k, &changed_dirs, &HashSet::new(), &mut ch);
        assert!(!ch.unreliable);
        assert!(!ch.added.iter().any(|f| below(&f.rel)));
        assert!(!ch.added_dirs.iter().any(|d| below(&d.rel)));
        let _ = fs::remove_dir_all(&base);
    }

    /// A directory moved out of the tree is recorded as gone, so that one
    /// moved back is listed again with its subdirectories.
    #[test]
    fn a_directory_moved_out_and_back_is_listed_again() {
        let (base, root, dir) = tree("moved-out-back");
        fs::create_dir_all(root.join("d/sub")).unwrap();
        fs::write(root.join("d/y.txt"), "y\n").unwrap();
        fs::write(root.join("d/sub/x.txt"), "x\n").unwrap();
        // past the racy window, so no listing stays marked for a recheck
        std::thread::sleep(std::time::Duration::from_millis(100));
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let idx = Index::open(&dir).unwrap();
        let out = base.join("out");
        fs::rename(root.join("d"), &out).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let ch = check_stat(&idx, &root, 1);
        assert_eq!(ch.gone_dirs, [b"d".to_vec(), b"d/sub".to_vec()]);
        assert!(!ch.is_empty());
        apply(&idx, &root, &ch).unwrap();

        let idx = Index::open(&dir).unwrap();
        let mut seen = 0;
        for (_, seg) in idx.segments() {
            let fv = seg.files();
            for d in fv.dirs() {
                if matches!(fv.dir_path(d), b"d" | b"d/sub") && d.recheck() {
                    assert_eq!(d.stamp(), Stamp::default());
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, 2);
        let ch = check_stat(&idx, &root, 1);
        assert!(ch.is_empty(), "{ch:?}");

        fs::rename(&out, root.join("d")).unwrap();
        let ch = check_stat(&idx, &root, 1);
        let mut added: Vec<_> = ch.added.iter().map(|w| w.rel.clone()).collect();
        added.sort();
        assert_eq!(added, [b"d/sub/x.txt".to_vec(), b"d/y.txt".to_vec()]);
        assert!(!ch.unreliable);
        let _ = fs::remove_dir_all(&base);
    }

    fn id_of(idx: &Index, rel: &str) -> u32 {
        let rel = rel.as_bytes();
        idx.live_files()
            .find(|(_, r, _)| *r == rel)
            .map(|(id, _, _)| id)
            .unwrap_or_else(|| panic!("{rel:?} not live"))
    }

    /// A record marked for a recheck is stale with an identical stamp, as
    /// `classify` and `stat_named` both judge it.
    #[test]
    fn a_recheck_mark_makes_a_record_stale_with_an_identical_stamp() {
        let st = Stamp {
            size: 10,
            mtime_ns: 1_000,
            ctime_ns: 2_000,
            ino: 7,
            dev: 1,
        };
        let mut rec = FileRec {
            size: 10,
            mtime_ns: 1_000,
            ctime_ns: 2_000,
            ino: 7,
            dev: 1,
            ..bytemuck::Zeroable::zeroed()
        };
        assert!(!stale(&rec, &st, false));
        rec.stamp_flags = format::STAMP_RECHECK;
        assert!(stale(&rec, &st, false));
    }

    /// `delta_files` is the delta part of `tracked_files`, tombstones left out.
    #[test]
    fn delta_files_are_the_tracked_files_past_the_base() {
        let (base, root, dir) = tree("delta-files");
        for i in 0..60 {
            fs::write(
                root.join(format!("pkg/f{i}.py")),
                format!("def f_{i}(): pass\n"),
            )
            .unwrap();
        }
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
        let idx = Index::open(&dir).unwrap();
        assert_eq!(idx.delta_files().count(), 0);
        std::thread::sleep(Duration::from_millis(20));
        fs::write(
            root.join("pkg/f1.py"),
            "def f_1(): pass\n\ndef one(): pass\n",
        )
        .unwrap();
        let idx = edit_and_apply(&idx, &root, &dir);
        let first = id_of(&idx, "pkg/f1.py");
        std::thread::sleep(Duration::from_millis(20));
        fs::write(
            root.join("pkg/f1.py"),
            "def f_1(): pass\n\ndef two(): pass\n",
        )
        .unwrap();
        let idx = edit_and_apply(&idx, &root, &dir);
        assert_eq!(idx.deltas.len(), 2);
        let ids: Vec<u32> = idx.delta_files().map(|f| f.0).collect();
        let expect: Vec<u32> = idx
            .tracked_files()
            .filter(|f| f.0 >= idx.base.n_files)
            .map(|f| f.0)
            .collect();
        assert_eq!(ids, expect);
        assert_eq!(ids.len(), 1);
        assert!(!ids.contains(&first), "the superseded id is tombstoned");
        let _ = fs::remove_dir_all(&base);
    }

    fn edit_and_apply(idx: &Index, root: &Path, dir: &Path) -> Index {
        let ch = check_stat(idx, root, 1);
        assert!(!ch.is_empty());
        assert!(!needs_rebuild(idx, &ch));
        assert!(apply(idx, root, &ch).unwrap() > 0);
        Index::open(dir).unwrap()
    }

    /// Edited files keep their rank and their import edges in both directions
    /// (ARCHITECTURE.md): the delta resolves imports against the base, and the
    /// base's edges to the superseded id follow the file to its new id.
    #[test]
    fn delta_keeps_rank_and_edges() {
        let (base, root, dir) = tree("delta-graph");
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        fs::write(
            root.join("pkg/a.py"),
            "from pkg.b import helper\n\ndef use():\n    helper()\n",
        )
        .unwrap();
        fs::write(root.join("pkg/b.py"), "def helper():\n    pass\n").unwrap();
        fs::write(root.join("pkg/c.py"), "from pkg.a import use\n").unwrap();
        // enough files that a few edits stay below the inline-apply threshold
        for i in 0..60 {
            fs::write(
                root.join(format!("pkg/f{i}.py")),
                format!("def filler_{i}():\n    pass\n"),
            )
            .unwrap();
        }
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
        let idx = Index::open(&dir).unwrap();
        assert!(idx.manifest.phase2);
        let (a0, b0, c0) = (
            id_of(&idx, "pkg/a.py"),
            id_of(&idx, "pkg/b.py"),
            id_of(&idx, "pkg/c.py"),
        );
        assert_eq!(idx.out_edges(a0).as_ref(), &[b0]);
        assert_eq!(idx.in_edges(b0).as_ref(), &[a0]);
        assert_eq!(idx.in_edges(a0).as_ref(), &[c0]);
        let rank_b = idx.rec(b0).unwrap().rank;
        assert!(rank_b > 0, "phase 2 ranks every file");

        // 1. edit the imported file: same rank, importers still reach it
        std::thread::sleep(Duration::from_millis(20));
        fs::write(
            root.join("pkg/b.py"),
            "def helper():\n    pass\n\ndef helper_two():\n    pass\n",
        )
        .unwrap();
        let idx = edit_and_apply(&idx, &root, &dir);
        let b1 = id_of(&idx, "pkg/b.py");
        assert_ne!(b1, b0);
        assert_eq!(idx.canon(b1), b0);
        assert_eq!(idx.latest(b0), b1);
        assert_eq!(idx.rec(b1).unwrap().rank, rank_b, "rank carried over");
        assert_eq!(
            idx.out_edges(a0).as_ref(),
            &[b1],
            "base edge follows the edit"
        );
        assert_eq!(idx.in_edges(b1).as_ref(), &[a0]);
        assert_eq!(idx.out_edges(b1).len(), 0);
        assert_eq!(idx.lookup("helper_two").len(), 1, "delta symbols");

        // 2. edit the importer to import elsewhere: its delta edges replace the base ones
        std::thread::sleep(Duration::from_millis(20));
        fs::write(root.join("pkg/a.py"), "from pkg.c import use\n").unwrap();
        let idx = edit_and_apply(&idx, &root, &dir);
        let a1 = id_of(&idx, "pkg/a.py");
        assert_eq!(
            idx.out_edges(a1).as_ref(),
            &[c0],
            "delta imports resolve against the base"
        );
        assert_eq!(idx.in_edges(b1).len(), 0, "the stale base edge is gone");
        let mut in_c: Vec<u32> = idx.in_edges(c0).to_vec();
        in_c.sort_unstable();
        assert_eq!(in_c, vec![a1]);
        // c still imports a, now at its new id
        assert_eq!(idx.out_edges(c0).as_ref(), &[a1]);
        assert_eq!(idx.in_edges(a1).as_ref(), &[c0]);

        // 3. a new file importing the twice-edited target: neutral rank, resolved edge
        std::thread::sleep(Duration::from_millis(20));
        fs::write(root.join("pkg/d.py"), "from pkg.b import helper_two\n").unwrap();
        let idx = edit_and_apply(&idx, &root, &dir);
        let d = id_of(&idx, "pkg/d.py");
        assert_eq!(idx.canon(d), d);
        assert_eq!(idx.rec(d).unwrap().rank, 0);
        assert_eq!(idx.out_edges(d).as_ref(), &[b1]);
        assert_eq!(idx.in_edges(b1).as_ref(), &[d]);
        assert_eq!(idx.manifest.deltas, 3);
        assert!(idx.deltas.iter().all(|s| s.n_files == 1));
        let _ = NONE;
        let _ = fs::remove_dir_all(&base);
    }
}
