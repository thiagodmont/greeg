//! Index-backed search: plan → candidates → verify only those files, then
//! classify hits from the stored span tables. Falls back to
//! scan mode, saying why, when there is no usable index, spawning a
//! background build so the next query has one.

use crate::{
    Ctx, DefSummary, FileResult, Hit, HitKind, Mode, Options, Rung, ScanResult, Stats,
    kind_by_context,
};
use anyhow::{Context, Result};
use greeg_index::format::{NONE, SymRec};
use greeg_index::fresh::{self, Mode as Fresh};
use greeg_index::index::SymId;
use greeg_index::snapshot::Snapshot;
use greeg_index::symtab::kind_from_code;
use greeg_index::tree::Tree;
use greeg_index::{Index, lock, persist, plan, read_manifest};
use greeg_lang::sym::SYM_OBJ_MEMBER;
use greeg_lang::{DefKind, FileFlags, Lang};
use grep_searcher::SearcherBuilder;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Queued background work: (root, index dir, what). A full build wins over
/// the others when more than one is queued (`queued_over`).
static PENDING_BUILD: Mutex<Option<(PathBuf, PathBuf, Queued)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Queued {
    Build,
    /// A build for an index without symbols, unless one has published them
    /// by the time it would start.
    Symbols,
    /// The detached delta publish of an answer-first query.
    Refresh,
    /// A refresh that runs the stat pass whatever the index's usual check: a
    /// named file changed without an event, which the event check misses.
    StatRefresh,
}

/// What stays queued when `next` is queued over `queued`: a build over
/// everything, a symbols build over a refresh, a stat refresh over a plain one.
fn queued_over(queued: Option<Queued>, next: Queued) -> Queued {
    use Queued::*;
    match (queued, next) {
        (Some(Build), _) => Build,
        (Some(Symbols), Refresh | StatRefresh) => Symbols,
        (Some(StatRefresh), Refresh) => StatRefresh,
        (_, next) => next,
    }
}

/// Queue `what` for `root`, unless work that wins over it is queued already.
fn queue(root: &Path, dir: &Path, what: Queued) {
    if let Ok(mut g) = PENDING_BUILD.lock()
        && queued_over(g.as_ref().map(|(_, _, q)| *q), what) == what
    {
        *g = Some((root.to_path_buf(), dir.to_path_buf(), what));
    }
}

/// Queue a background build; it is started by `flush_pending_build` after the
/// answer is written, so the build's twelve threads never compete with the
/// scan that answers this query (measured: 0.2–0.4 s instead of 0.09 s on
/// django when the build started first).
pub fn spawn_build(root: &Path, dir: &Path) {
    if !persist::allowed() {
        return;
    }
    note_failed_build(root, dir);
    queue(root, dir, Queued::Build);
}

/// Queue a build that adds the symbols an index at phase 1 lacks.
fn spawn_symbols(root: &Path, dir: &Path) {
    if !persist::allowed() {
        return;
    }
    note_failed_build(root, dir);
    queue(root, dir, Queued::Symbols);
}

/// Say once, on stderr, that the last background build failed: searches
/// scan until one succeeds. Refresh records are told by `note_failed_refresh`.
fn note_failed_build(root: &Path, dir: &Path) {
    use greeg_index::{failure, lock};
    // while a build runs, the record is that build's
    if lock::marker_held(dir, lock::Work::Build) {
        return;
    }
    let Some(f) = failure::read(dir, root) else {
        return;
    };
    if !failure::claim_report(dir, &f) {
        return;
    }
    let now = greeg_index::now_ms();
    let next = if f.backing_off(now) {
        format!("the next in {} s", (f.retry_at() - now).div_ceil(1000))
    } else {
        "the next now".into()
    };
    eprintln!(
        "greeg: the background index build failed ({}); searches scan until one succeeds, {next}; `greeg doctor` has more",
        f.error
    );
}

/// Why an index that answers has no symbols, for the verbs that need them:
/// it was built without them, a build is running, this query started one,
/// or one waits on a failed build.
pub fn without_symbols(o: &Options, idx: &Index) -> &'static str {
    let Ok(dir) = greeg_index::index_dir(&o.root, o.index_dir.as_deref()) else {
        return "the index has no symbols yet; run `greeg index`";
    };
    if idx.manifest.phase1_only {
        "the index was built with `--phase1`; `greeg index` adds them"
    } else if !persist::allowed() {
        "the index build never finished its symbols, and --no-persist leaves it as it is; run `greeg index`"
    } else if lock::marker_held(&dir, lock::Work::Build) {
        "an index build is running in its directory; retry when it finishes"
    } else if backing_off(&o.root, &dir) {
        "the index has no symbols and its last build failed; `greeg doctor` shows why, `greeg index` builds now"
    } else {
        "the index has no symbols yet; a build is finishing it now, retry in a moment"
    }
}

/// The last build of `root` in `dir` failed, and the next waits.
fn backing_off(root: &Path, dir: &Path) -> bool {
    // while a build runs, the record is that build's, not a failure
    !greeg_index::lock::marker_held(dir, greeg_index::lock::Work::Build)
        && greeg_index::failure::read(dir, root)
            .is_some_and(|f| f.backing_off(greeg_index::now_ms()))
}

/// The last refresh of `root` in `dir` failed to publish, and the next waits.
/// A failed build does not hold refreshes back.
fn refresh_backing_off(root: &Path, dir: &Path) -> bool {
    greeg_index::failure::read_refresh(dir, root)
        .is_some_and(|f| f.backing_off(greeg_index::now_ms()))
}

/// Did `fresh::apply` fail because the directory refuses writes? Other
/// errors (a full disk, a corrupt generation) are not a read-only directory.
fn unwritable(dir: &Path, e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), PermissionDenied | ReadOnlyFilesystem))
        || greeg_index::writable(dir).is_err()
}

/// The directory `access(2)` refuses writes to: the index directory, else
/// its generation directory for `epoch`.
fn refusing_dir(dir: &Path, epoch: u64) -> Option<(PathBuf, std::io::Error)> {
    [
        dir.to_path_buf(),
        dir.join(greeg_index::snapshot::gen_dir(epoch)),
    ]
    .into_iter()
    .find_map(|d| greeg_index::writable(&d).err().map(|e| (d, e)))
}

/// Say once, on stderr, which directory cannot be written, so the changed
/// files are answered from a scan.
fn note_read_only(dir: &Path, epoch: u64, e: &anyhow::Error) {
    static NOTED: std::sync::Once = std::sync::Once::new();
    NOTED.call_once(|| {
        let (path, cause) = match refusing_dir(dir, epoch) {
            Some((path, io)) => (path, io.to_string()),
            None => (
                dir.to_path_buf(),
                e.chain()
                    .find_map(|c| c.downcast_ref::<std::io::Error>())
                    .map_or_else(|| format!("{e:#}"), |io| io.to_string()),
            ),
        };
        eprintln!(
            "greeg: cannot write the index directory {} ({cause}); answering from a scan",
            path.display()
        );
    });
}

/// Queue a detached `greeg index --refresh`: this query
/// answered around the changed files itself, and the delta is published after
/// the output so an edit never delays the search that follows it. With
/// `stat_pass`, the refresh runs the stat pass (`--stat-pass`): a named file
/// changed without an event, and the event check would not publish it.
pub fn spawn_refresh(root: &Path, dir: &Path, stat_pass: bool) {
    if !persist::allowed() {
        return;
    }
    let what = if stat_pass {
        Queued::StatRefresh
    } else {
        Queued::Refresh
    };
    note_failed_refresh(root, dir);
    queue(root, dir, what);
}

/// Say once, on stderr, that the last background refresh failed: changed
/// files are answered from disk until one succeeds.
fn note_failed_refresh(root: &Path, dir: &Path) {
    use greeg_index::failure;
    let Some(f) = failure::read_refresh(dir, root) else {
        return;
    };
    if !failure::claim_report(dir, &f) {
        return;
    }
    let now = greeg_index::now_ms();
    let next = if f.backing_off(now) {
        format!("the next in {} s", (f.retry_at() - now).div_ceil(1000))
    } else {
        "the next now".into()
    };
    eprintln!(
        "greeg: the background index refresh failed ({}); changed files are answered from disk until one succeeds, {next}; `greeg doctor` has more",
        f.error
    );
}

/// Start the queued build or refresh, if any (call once, after output is flushed).
pub fn flush_pending_build() {
    let pending = PENDING_BUILD.lock().ok().and_then(|mut g| g.take());
    let Some((root, dir, what)) = pending else {
        return;
    };
    // a build drops its marker after it publishes, so a manifest read after
    // the marker is seen free shows what a build published meanwhile
    if what == Queued::Symbols
        && (lock::marker_held(&dir, lock::Work::Build)
            || read_manifest(&dir).is_some_and(|m| m.phase2 || m.phase1_only))
    {
        return;
    }
    spawn_build_now(&root, &dir, what);
}

/// The arguments of the detached `greeg index` that does `what`.
fn index_args(root: &Path, dir: &Path, what: Queued) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "index".into(),
        "--root".into(),
        root.into(),
        "--index-dir".into(),
        dir.into(),
        "--quiet".into(),
    ];
    match what {
        Queued::Build | Queued::Symbols => {}
        Queued::Refresh => args.push("--refresh".into()),
        Queued::StatRefresh => args.extend(["--refresh".into(), "--stat-pass".into()]),
    }
    args
}

/// Is the work `what` already running? A held `BUILDING` marker covers every
/// kind (a running full build makes a refresh pointless). A held `REFRESHING`
/// one covers a plain refresh, and a stat refresh only while another stat
/// refresh holds the `STAT_WAITING` marker: otherwise it is spawned anyway,
/// and waits for the marker, because the running refresher may use the event
/// check, which misses the file the stat pass is for.
fn already_running(what: Queued, building: bool, refreshing: bool, stat_waiting: bool) -> bool {
    building || refreshing && (what == Queued::Refresh || stat_waiting)
}

/// Spawn `greeg index --root ROOT [--refresh [--stat-pass]]` detached, unless
/// the same work is already running (`already_running`).
fn spawn_build_now(root: &Path, dir: &Path, what: Queued) {
    use greeg_index::lock::{Work, marker_held};
    if !persist::allowed() {
        return;
    }
    let refresh = matches!(what, Queued::Refresh | Queued::StatRefresh);
    let _ = greeg_index::create_private_dir(dir);
    let refreshing = refresh && marker_held(dir, Work::Refresh);
    if already_running(
        what,
        marker_held(dir, Work::Build),
        refreshing,
        refreshing && what == Queued::StatRefresh && marker_held(dir, Work::StatWait),
    ) {
        return;
    }
    // a build that failed is not started again on every query
    if !refresh && backing_off(root, dir) {
        return;
    }
    // a refresh that cannot publish waits, and none starts when the
    // directory or the generation its delta goes to cannot be written (no
    // record could be kept there either)
    if refresh
        && (refresh_backing_off(root, dir)
            || refusing_dir(dir, read_manifest(dir).map_or(0, |m| m.epoch)).is_some())
    {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(root_abs) = fs::canonicalize(root) else {
        return;
    };
    // The markers above live in `dir`; the work must publish there too
    // (`--index-dir` names the repository directory that holds it).
    let Ok(dir_abs) = std::path::absolute(greeg_index::repo_of(dir)) else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(index_args(&root_abs, &dir_abs, what));
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _ = cmd.spawn();
}

/// How long a detached stat refresh waits for another refresher's marker.
const MARKER_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How often it tries the marker again.
const MARKER_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The detached step of an answer-first query (`greeg index --refresh`): run
/// the freshness check and publish the delta, or queue a full
/// build when the change set is past the inline threshold. With `stat_pass`
/// the check is the stat pass, whatever the index would pick. One refresher at
/// a time per index: the one that holds the `REFRESHING` marker. A stat pass
/// waits up to `MARKER_WAIT` for it, since nothing else will run it, holding
/// the `STAT_WAITING` marker so only one waits per index; a plain refresh
/// returns at once, the running refresher covers it.
pub fn refresh_now(root: &Path, dir: &Path, threads: usize, stat_pass: bool) -> Result<()> {
    use greeg_index::lock::{Work, marker_held, take_marker};
    // a stat pass that sees the marker held claims the slot at once, so the
    // queries that spawned it see the slot taken as early as possible
    if !(stat_pass && marker_held(dir, Work::Refresh))
        && let Some(_marker) = take_marker(dir, Work::Refresh)?
    {
        return refresh_inner(root, dir, threads, stat_pass);
    }
    if !stat_pass {
        return Ok(());
    }
    let Some(waiting) = take_marker(dir, Work::StatWait)? else {
        return Ok(());
    };
    let deadline = Instant::now() + MARKER_WAIT;
    let _marker = loop {
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(MARKER_POLL);
        if let Some(m) = take_marker(dir, Work::Refresh)? {
            break m;
        }
    };
    // the next stat refresh may queue while this one runs its pass
    drop(waiting);
    refresh_inner(root, dir, threads, stat_pass)
}

fn refresh_inner(root: &Path, dir: &Path, threads: usize, stat_pass: bool) -> Result<()> {
    let Ok(idx) = Index::open(dir) else {
        return Ok(()); // no index: the query queued a build
    };
    if !idx.built_for(root) {
        drop(idx);
        spawn_build_now(root, dir, Queued::Build);
        return Ok(());
    }
    let mode = refresh_mode(stat_pass, fresh::explicit_mode(&idx));
    let Some(ch) = fresh::check(&idx, root, mode, threads.clamp(1, 4)) else {
        return Ok(());
    };
    if ch.unreliable {
        return Ok(());
    }
    if fresh::needs_rebuild(&idx, &ch) {
        drop(idx);
        spawn_build_now(root, dir, Queued::Build);
        return Ok(());
    }
    // `apply` counts added and modified files only: a deletion publishes too
    let applied = fresh::apply(&idx, root, &ch).map(|n| n + ch.deleted.len());
    finish_refresh(root, dir, idx.manifest.snapshot(), applied)
}

/// Record what `fresh::apply` did for the refresh opened on `opened`. A
/// delta that published (`n > 0`) ends the back-off; `Ok(0)` is a stale
/// snapshot and proves nothing. A failure counts only while the manifest
/// still names `opened`: another writer's publish is not this refresh's fault.
fn finish_refresh(root: &Path, dir: &Path, opened: Snapshot, applied: Result<usize>) -> Result<()> {
    match applied.context("apply delta") {
        Ok(n) => {
            if n > 0 {
                greeg_index::failure::clear_refresh(dir, root);
            }
            Ok(())
        }
        Err(e) => {
            if read_manifest(dir).is_some_and(|m| m.snapshot() == opened) {
                // best effort: the directory may be what cannot be written
                let _ = greeg_index::failure::fail_refresh(dir, root, &format!("{e:#}"));
            }
            Err(e)
        }
    }
}

/// The check a detached refresh runs: the stat pass when asked for, else
/// the index's `usual` one.
fn refresh_mode(stat_pass: bool, usual: Fresh) -> Fresh {
    if stat_pass { Fresh::Stat } else { usual }
}

/// The snapshot this process last opened through `open_fresh`, so
/// `mark_corrupt` can tell the one that failed from one published since.
static OPENED: Mutex<Option<Snapshot>> = Mutex::new(None);
/// This process went into the index path: a panic after it may be the index's.
static ENTERED: AtomicBool = AtomicBool::new(false);
/// The index path panicked in this run: the index is not opened again.
static PANICKED: AtomicBool = AtomicBool::new(false);

/// Mark the snapshot unusable so the next query rebuilds (the rebuild retires
/// its directory), and start that rebuild now. Runs under the writer lock,
/// and only while the manifest still names the snapshot this process opened:
/// one a concurrent writer published since the failure is left alone (a
/// process that never opened an index marks unconditionally, e.g. after a
/// SIGBUS re-exec).
pub fn mark_corrupt(o: &Options) {
    let opened = *OPENED.lock().unwrap_or_else(|e| e.into_inner());
    mark_corrupt_opened(o, opened);
}

/// `mark_corrupt` for the snapshot `opened`.
fn mark_corrupt_opened(o: &Options, opened: Option<Snapshot>) {
    if !persist::allowed() {
        return;
    }
    let Ok(dir) = greeg_index::index_dir(&o.root, o.index_dir.as_deref()) else {
        return;
    };
    let Ok(_lock) = lock::writer(&dir) else {
        return;
    };
    if let Some(snap) = opened
        && let Some(m) = read_manifest(&dir)
        && m.snapshot() != snap
    {
        return;
    }
    let _ = greeg_index::snapshot::abandon(&dir);
    spawn_build(&o.root, &dir);
}

/// Say once that the index failed a check, and queue its rebuild.
fn note_corruption(o: &Options) {
    static NOTED: std::sync::Once = std::sync::Once::new();
    NOTED.call_once(|| {
        eprintln!(
            "greeg: index component failed its check; answering from a scan{}",
            if persist::allowed() {
                " and rebuilding the index"
            } else {
                ""
            }
        );
        mark_corrupt(o);
    });
}

/// Run a verb, from the index when it can. When a block of the index failed
/// its check meanwhile (`integrity::failed`), anything read from it may be
/// wrong: queue a rebuild and answer again without the index, before any
/// output.
///
/// A panic in the index path answers from a scan too, as search does.
pub fn answered<T>(o: &Options, f: impl Fn(&Options) -> Result<T>) -> Result<T> {
    debug_assert!(
        !greeg_index::commit::committed(),
        "a verb answered after output started"
    );
    let r = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(o))) {
        Ok(r) => r,
        Err(p) if !o.use_index || !ENTERED.load(Relaxed) => std::panic::resume_unwind(p),
        Err(p) => {
            let mut so = o.clone();
            so.use_index = false;
            // a panic in the scan too is the verb's, not the index's; only a
            // scan that answers shows the index was at fault
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&so)))
                .unwrap_or_else(|_| std::panic::resume_unwind(p));
            if r.is_ok() {
                note_panic(o, "answering from a scan");
            }
            return r;
        }
    };
    if !o.use_index || !greeg_index::integrity::failed() {
        return r;
    }
    note_corruption(o);
    let mut so = o.clone();
    so.use_index = false;
    f(&so)
}

/// `f`, which reads the index after the answer; a panic in the index path
/// gives `without`, what `f` gives without the index.
pub fn or_on_panic<T>(o: &Options, without: T, f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
        if !ENTERED.load(Relaxed) {
            std::panic::resume_unwind(p);
        }
        note_panic(o, "answering without it");
        without
    })
}

/// For a verb that has no answer without the index: a panic once the index
/// was opened is a [`Rebuilding`] error, not a crash.
pub fn index_only<T>(o: &Options, f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
        if !ENTERED.load(Relaxed) {
            std::panic::resume_unwind(p);
        }
        note_panic(o, "no answer without it");
        Err(Rebuilding {
            reason: "corrupt",
            estimate_ms: None,
            generation: 0,
        }
        .into())
    })
}

/// Say that the index path panicked, and queue a rebuild; once a run: the
/// index is not opened again after it.
pub fn note_panic(o: &Options, then: &str) {
    if PANICKED.swap(true, Relaxed) {
        return;
    }
    eprintln!(
        "greeg: internal error in the index path; {then}{}",
        if persist::allowed() {
            " and rebuilding the index"
        } else {
            ""
        }
    );
    mark_corrupt(o);
}

/// For a verb that has no answer without the index: when a check failed,
/// the rebuild it queued.
pub fn failed_check(o: &Options, idx: &Index) -> Option<Rebuilding> {
    if !idx.corrupt() && !greeg_index::integrity::failed() {
        return None;
    }
    note_corruption(o);
    Some(Rebuilding {
        reason: "corrupt",
        estimate_ms: Some(idx.manifest.build_ms as u64),
        generation: idx.manifest.generation,
    })
}

pub(crate) fn path_allowed(rel: &[u8], paths: &[Vec<u8>]) -> bool {
    if paths.is_empty() {
        return true;
    }
    paths.iter().any(|p| {
        p.is_empty()
            || p == b"."
            || rel == p
            || (rel.len() > p.len() && rel.starts_with(p) && rel[p.len()] == b'/')
    })
}

/// A positional path as a root-relative path (C1). Plain relative paths are
/// normalized textually; absolute paths and paths with `..` are canonicalized
/// against the root. `None` means the path is outside the root (or cannot be
/// resolved): the caller answers that query from a scan.
pub fn rel_of(root: &Path, p: &Path) -> Option<Vec<u8>> {
    use std::path::Component;
    let simple = p.is_relative()
        && !p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    if simple {
        let parts: Vec<&[u8]> = p
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.as_bytes()),
                _ => None,
            })
            .collect();
        return Some(parts.join(&b'/'));
    }
    let root_c = fs::canonicalize(root).ok()?;
    let pc = fs::canonicalize(p).ok()?;
    let rel = pc.strip_prefix(&root_c).ok()?;
    Some(rel.as_os_str().as_bytes().to_vec())
}

/// Result of opening the index for a query.
pub struct Opened {
    pub idx: Index,
    pub dir: PathBuf,
    pub fresh_method: &'static str,
    pub fresh_ms: f64,
    pub fresh_changed: usize,
    /// Whole seconds since the last stat pass, when the event check answered.
    pub fresh_stat_pass_age_s: Option<u64>,
    /// Changes found but not applied (`open_fresh_deferred`): the caller
    /// searches these files itself and a detached refresh publishes the delta.
    pub pending: Option<fresh::Changes>,
}

/// Open the index for `o.root`, run the freshness check and apply deltas.
/// `Ok(None)` means no usable index (a background build was spawned when
/// possible), no cache directory to hold one, or that a rebuild is needed
/// for this query.
pub fn open_fresh(o: &Options, threads: usize) -> Result<Option<Opened>> {
    match open_fresh_with(o, threads, false, &mut || {}) {
        Ok(r) => Ok(r.ok()),
        Err(e)
            if e.chain()
                .any(|c| c.to_string() == greeg_index::NO_CACHE_DIR) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Options for a verb that reads the index more than once. A search answers
/// the files the freshness check finds changed from disk, for its own answer
/// only; a later read that skips the check would see their old spans. So the
/// check runs here and its deltas are applied: the reads that follow skip it
/// and still see the changes. Without a usable index they scan. Also returns
/// the check's method, for the outcome.
pub fn settled(o: &Options, threads: usize) -> Result<(Options, &'static str)> {
    let mut s = o.clone();
    if !o.use_index || o.fresh == Fresh::None {
        return Ok((s, if o.use_index { "none" } else { "" }));
    }
    match open_fresh(o, threads)? {
        Some(op) => {
            s.fresh = Fresh::None;
            Ok((s, op.fresh_method))
        }
        None => {
            s.use_index = false;
            Ok((s, ""))
        }
    }
}

/// `open_fresh` for a search (answer first), with the reason when the index
/// cannot answer: changes below
/// the rebuild threshold are returned in `pending` instead of being applied,
/// and a detached `greeg index --refresh` is queued for after the output.
/// Verbs keep `open_fresh`: they need the symbols of the changed files.
pub fn open_fresh_deferred(o: &Options, threads: usize) -> Result<Result<Opened, Rebuilding>> {
    open_fresh_with(o, threads, true, &mut || {})
}

/// The check to run again after another writer republished: the same mode,
/// with `Auto` pinned to one method (the other writer's walk may predate the
/// change this query saw).
fn retry_mode(idx: &Index, mode: Fresh) -> Fresh {
    match mode {
        Fresh::Auto => fresh::explicit_mode(idx),
        m => m,
    }
}

/// No index answer: a build of it is queued, for `reason`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rebuilding {
    /// `fresh::RebuildReason::name`, `no-index`, `other-root`, `corrupt`,
    /// `no-persist` when changes would have to be published first, or
    /// `unreadable` when the check could not stat part of the tree (no
    /// build is queued), `build-failed` while a failed build backs off, or
    /// `read-only` when the index directory cannot be written (nothing is
    /// queued).
    pub reason: &'static str,
    /// How long the build it replaces took, when there was one.
    pub estimate_ms: Option<u64>,
    /// That build's generation (0 when none).
    pub generation: u32,
}

impl std::fmt::Display for Rebuilding {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.reason == "build-failed" && persist::allowed() {
            return f.write_str(
                "the index cannot answer this: its last build failed (reason: build-failed) and the next waits; `greeg doctor` shows why, `greeg index` builds now",
            );
        }
        if self.reason == "read-only" {
            return f.write_str(
                "the index cannot answer this: the index directory cannot be written (reason: read-only), so changes cannot be published; `greeg doctor` shows the directory",
            );
        }
        if self.reason == "unreadable" {
            return f.write_str(
                "the index cannot answer this: its freshness check could not read part of the tree (reason: unreadable); retry once it is readable, or run `greeg index` to rebuild without it",
            );
        }
        if !persist::allowed() {
            return write!(
                f,
                "the index cannot answer this (reason: {}) and --no-persist leaves it as it is; retry without --no-persist, or run `greeg index`",
                self.reason
            );
        }
        match self.estimate_ms {
            Some(ms) => write!(
                f,
                "the import graph is being rebuilt (reason: {}, about {}s); retry, or run `greeg index`",
                self.reason,
                ms.div_ceil(1000).max(1)
            ),
            None => write!(
                f,
                "the index is being built (reason: {}); retry in a moment, or run `greeg index`",
                self.reason
            ),
        }
    }
}

impl std::error::Error for Rebuilding {}

/// A graph verb waits for a rebuild when the last build took less than this.
pub const GRAPH_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// `open_fresh` for a verb that needs the index's graph. When a rebuild is
/// needed and the last build took under [`GRAPH_WAIT`], it starts that
/// rebuild now and waits for it (not under `--fresh none`); otherwise, or when
/// the wait runs out, the error is a [`Rebuilding`].
pub fn open_for_graph(o: &Options, threads: usize) -> Result<Opened> {
    let rb = match open_fresh_with(o, threads, false, &mut || {})? {
        Ok(op) => return Ok(op),
        Err(rb) => rb,
    };
    let quick = rb
        .estimate_ms
        .is_some_and(|ms| ms < GRAPH_WAIT.as_millis() as u64);
    let dir = greeg_index::index_dir(&o.root, o.index_dir.as_deref())?;
    // no build starts while a failed one backs off: there is nothing to wait for
    if o.fresh == Fresh::None
        || rb.reason == "read-only"
        || !quick
        || !persist::allowed()
        || backing_off(&o.root, &dir)
    {
        return Err(rb.into());
    }
    flush_pending_build();
    let deadline = Instant::now() + GRAPH_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
        if read_manifest(&dir).is_some_and(|m| m.generation != rb.generation && m.phase2) {
            if let Ok(op) = open_fresh_with(o, threads, false, &mut || {})? {
                return Ok(op);
            }
            break;
        }
    }
    Err(rb.into())
}

#[cfg(test)]
thread_local! {
    /// The working-tree checks `open_fresh_with` ran on this thread.
    pub(crate) static CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The refresh `open_fresh_with` last queued on this thread.
    static QUEUED: std::cell::Cell<Option<Queued>> = const { std::cell::Cell::new(None) };
    /// Drop what the check found, as an event check that saw no event would.
    static HIDE_CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `open_fresh` with a hook run between the freshness check and the delta
/// publish: a no-op in production, a racing writer in tests. `Err` names
/// the rebuild queued instead.
fn open_fresh_with(
    o: &Options,
    threads: usize,
    defer: bool,
    before_apply: &mut dyn FnMut(),
) -> Result<std::result::Result<Opened, Rebuilding>> {
    if PANICKED.load(Relaxed) {
        return Ok(Err(Rebuilding {
            reason: "corrupt",
            estimate_ms: None,
            generation: 0,
        }));
    }
    ENTERED.store(true, Relaxed);
    let dir = greeg_index::index_dir(&o.root, o.index_dir.as_deref())?;
    let mut idx = match Index::open(&dir) {
        Ok(i) if i.built_for(&o.root) => i,
        Ok(i) => {
            spawn_build(&o.root, &dir);
            return Ok(Err(Rebuilding {
                reason: "other-root",
                estimate_ms: None,
                generation: i.manifest.generation,
            }));
        }
        Err(_) => {
            let corrupt = greeg_index::integrity::failed();
            if corrupt {
                note_corruption(o);
            } else {
                spawn_build(&o.root, &dir);
            }
            let reason = if corrupt {
                "corrupt"
            } else if backing_off(&o.root, &dir) {
                "build-failed"
            } else {
                "no-index"
            };
            return Ok(Err(Rebuilding {
                reason,
                estimate_ms: None,
                generation: read_manifest(&dir).map_or(0, |m| m.generation),
            }));
        }
    };
    let rebuilding = |idx: &Index, reason: &'static str| Rebuilding {
        reason,
        estimate_ms: Some(idx.manifest.build_ms as u64),
        generation: idx.manifest.generation,
    };
    let t_fresh = Instant::now();
    let stat_threads = threads.clamp(1, 4);
    let mut fresh_method = "none";
    let mut fresh_changed = 0;
    let mut pending = None;
    let mut mode = o.fresh;
    // A delta is published only against the manifest it was computed from
    // (`fresh::apply` returns 0 when a build or another query republished in
    // between). The reopened index may then lack the change this query saw,
    // so check it once more; bounded so two writers cannot ping-pong.
    for attempt in 0..2 {
        let Some(mut ch) = fresh::check(&idx, &o.root, mode, stat_threads) else {
            break;
        };
        #[cfg(test)]
        if HIDE_CHECK.with(|h| h.get()) {
            ch.modified.clear();
            ch.added.clear();
            ch.deleted.clear();
        }
        // a file named on the command line may be held open by a writer, which
        // moves its stamp without an event: it is stat'd whatever the method
        let named: Vec<Vec<u8>> = o.paths.iter().filter_map(|p| rel_of(&o.root, p)).collect();
        let checked = ch.modified.len();
        fresh::stat_named(&idx, &o.root, &named, &mut ch);
        let named_changed = ch.modified.len() > checked;
        #[cfg(test)]
        CHECKS.with(|c| c.set(c.get() + 1));
        fresh_method = ch.method;
        fresh_changed = ch.count() + ch.deleted.len();
        // nothing is queued: the next check that reads the tree publishes
        if ch.unreliable {
            return Ok(Err(Rebuilding {
                reason: "unreadable",
                estimate_ms: None,
                generation: idx.manifest.generation,
            }));
        }
        if let Some(reason) = fresh::rebuild_reason(&idx, &ch) {
            spawn_build(&o.root, &dir);
            return Ok(Err(rebuilding(&idx, reason.name())));
        }
        if ch.is_empty() {
            if persist::allowed() {
                let _ = fresh::apply(&idx, &o.root, &ch); // refresh the stamp and event id
            }
            break;
        }
        if defer {
            // the event check may not see what only the named stat found
            spawn_refresh(&o.root, &dir, named_changed);
            #[cfg(test)]
            QUEUED.with(|q| {
                q.set(Some(if named_changed {
                    Queued::StatRefresh
                } else {
                    Queued::Refresh
                }))
            });
            pending = Some(ch);
            break;
        }
        // the changed files have no symbols in the index: a scan answers
        if !persist::allowed() {
            return Ok(Err(rebuilding(&idx, "no-persist")));
        }
        before_apply();
        // the directory cannot be written: no build or refresh could publish
        // either, so the changed files are answered from a scan
        let applied = match fresh::apply(&idx, &o.root, &ch) {
            Ok(n) => n,
            Err(e) if unwritable(&dir, &e) => {
                note_read_only(&dir, idx.manifest.epoch, &e);
                return Ok(Err(rebuilding(&idx, "read-only")));
            }
            Err(e) => return Err(e.context("apply delta")),
        };
        // `apply` counts added and modified files only: a deletion publishes too
        if applied > 0 || !ch.deleted.is_empty() {
            greeg_index::failure::clear_refresh(&dir, &o.root);
        }
        idx = Index::open(&dir)?;
        // a build for another root may have published in between
        if !idx.built_for(&o.root) {
            spawn_build(&o.root, &dir);
            return Ok(Err(rebuilding(&idx, "other-root")));
        }
        if applied > 0 || attempt > 0 {
            break;
        }
        mode = retry_mode(&idx, mode);
    }
    // a builder that died between its two publications left no symbols, and
    // nothing else would finish them (a running build holds the marker)
    if !idx.manifest.phase2 && !idx.manifest.phase1_only {
        spawn_symbols(&o.root, &dir);
    }
    *OPENED.lock().unwrap_or_else(|e| e.into_inner()) = Some(idx.manifest.snapshot());
    // the age of the last stat pass is shown when events answered; none is
    // recorded (0) or one from the future has no age
    let recorded = idx.manifest.stat_pass_unix_ms;
    let now = greeg_index::now_ms();
    let fresh_stat_pass_age_s = (fresh_method == "fsevents" && recorded != 0 && recorded <= now)
        .then(|| (now - recorded) / 1000);
    // a phase-1-only index answers gram queries; symbols arrive when the build finishes
    Ok(Ok(Opened {
        idx,
        dir,
        fresh_method,
        fresh_ms: t_fresh.elapsed().as_secs_f64() * 1e3,
        fresh_changed,
        fresh_stat_pass_age_s,
        pending,
    }))
}

/// The index's answer, or why it cannot give one (scan mode answers).
pub(crate) fn try_index(
    cx: &Ctx,
    threads: usize,
    t0: Instant,
    sink: Option<crate::FileSink>,
) -> Result<Result<ScanResult, String>> {
    let o = cx.o;
    let op = match open_fresh_deferred(o, threads)? {
        Ok(op) => op,
        Err(r) => return Ok(Err(r.reason.to_string())),
    };
    let idx = &op.idx;
    let mut stats = Stats {
        threads,
        source: "index",
        fresh_method: op.fresh_method,
        fresh_ms: op.fresh_ms,
        fresh_changed: op.fresh_changed,
        fresh_stat_pass_age_s: op.fresh_stat_pass_age_s,
        fresh_pending: op.pending.is_some(),
        ..Default::default()
    };

    // plan: whole-word queries open only the files that hold the word (the
    // word postings); everything else takes the trigram plan
    let casei =
        o.case_insensitive || (o.smart_case && !o.pattern.chars().any(|c| c.is_uppercase()));
    let q = plan::plan(&o.pattern, o.fixed_strings, casei)?;
    let identifier = o.budget != 0
        && !matches!(o.mode, Mode::Files | Mode::Count)
        && crate::shape::identifier_query(o);
    let wq = plan::word_plan(&o.pattern, o.fixed_strings, casei, o.word, identifier);
    stats.files_walked = idx.live_count() as usize;
    // answer first: files the freshness check found changed
    // are searched from disk below with scan-mode classification, their
    // indexed versions leave the candidates, and the delta is published after
    // the output by the detached refresh `open_fresh_deferred` queued
    let mut extras: Vec<(Vec<u8>, u32)> = Vec::new(); // (rel, superseded id or NONE)
    if let Some(ch) = &op.pending {
        for (id, w) in &ch.modified {
            extras.push((w.rel.clone(), *id));
        }
        for w in &ch.added {
            extras.push((w.rel.clone(), NONE));
        }
        stats.fresh_deferred = extras.len() + ch.deleted.len();
    }

    // filters: paths, globs, types, flag exclusions
    let mut paths: Vec<Vec<u8>> = Vec::with_capacity(o.paths.len());
    // ripgrep prints paths as given: an absolute (or `..`) positional path is
    // shown as that prefix plus the remainder, not root-relative
    let mut display: Vec<Option<Vec<u8>>> = Vec::with_capacity(o.paths.len());
    for p in &o.paths {
        match rel_of(&o.root, p) {
            Some(rel) => {
                // ripgrep searches a file named on the command line whatever
                // the ignore rules say; the index only holds walked files, so
                // an ignored or hidden one is answered by scan mode
                if p.is_file()
                    && !extras.iter().any(|(r, _)| *r == rel)
                    && !idx.live_files().any(|(_, r, _)| r == rel)
                {
                    return Ok(Err(format!(
                        "an unindexed file named {}",
                        greeg_index::rel::display(&rel)
                    )));
                }
                // likewise a hidden or ignored directory: the walk enters it
                if p.is_dir()
                    && !rel.is_empty()
                    && !idx.has_dir(&rel)
                    && !op
                        .pending
                        .as_ref()
                        .is_some_and(|ch| ch.added_dirs.iter().any(|d| d.rel == rel))
                {
                    return Ok(Err(format!(
                        "an unindexed directory named {}",
                        greeg_index::rel::display(&rel)
                    )));
                }
                let mut given = p.as_os_str().as_bytes();
                while let [rest @ .., b'/'] = given {
                    given = rest;
                }
                let mut plain = given;
                while let [b'.', b'/', rest @ ..] = plain {
                    plain = rest;
                }
                display.push(
                    if plain == rel.as_slice() || rel.is_empty() && matches!(given, b"." | b"") {
                        None
                    } else {
                        Some(given.to_vec())
                    },
                );
                paths.push(rel);
            }
            None => {
                return Ok(Err(format!(
                    "a path outside the index root or not resolvable: {}",
                    greeg_index::rel::display(p.as_os_str().as_bytes())
                )));
            }
        }
    }
    let sel = crate::select::Selection::new(o, paths)?;
    // files the index skipped that this request selects are read from disk
    // like changed ones; anything else it selects needs the scan
    let Some(also) = sel.coverage(idx, op.pending.as_ref(), true) else {
        return Ok(Err("files the index skipped".into()));
    };
    extras.extend(also.into_iter().map(|rel| (rel, NONE)));
    // a bare identifier whose word postings leave no indexed file in the
    // searched scope holding the whole word: its near-misses (`zeta` inside
    // `zeta_new`) are this rung's answer, as before the word postings, so the
    // trigram plan opens them instead of the ladder climbing to a mislabelled
    // case-insensitive rung
    let mut wq = wq;
    if identifier
        && !o.word
        && let Some(alts) = wq.as_deref()
        && !idx.word_candidates(alts).iter().any(|id| {
            let superseded = op.pending.as_ref().is_some_and(|ch| {
                ch.deleted.contains(&id) || ch.modified.iter().any(|(m, _)| *m == id)
            });
            !superseded
                && idx.rec(id).is_some_and(|rec| {
                    sel.admit(idx.path(id).unwrap_or_default(), FileFlags(rec.flags))
                        .is_some()
                })
        })
    {
        wq = None;
    }
    stats.plan = match &wq {
        Some(alts) => format!(
            "words {:?} · {q:?}",
            alts.iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
        ),
        None => format!("{q:?}"),
    };
    let mut cands = idx.candidates_with(&q, wq.as_deref());
    let related_index = if identifier && wq.is_some() {
        idx.words_containing(&o.pattern, 4)
    } else {
        Vec::new()
    };
    if let Some(ch) = &op.pending {
        for (id, _) in &ch.modified {
            cands.remove(*id);
        }
        for id in &ch.deleted {
            cands.remove(*id);
        }
    }
    let display_rel = |rel: &[u8]| -> Option<Vec<u8>> {
        let paths = sel.paths();
        let i = paths
            .iter()
            .position(|p| path_allowed(rel, std::slice::from_ref(p)))?;
        let d = display[i].as_ref()?;
        Some(if rel == paths[i] {
            d.clone()
        } else if paths[i].is_empty() {
            greeg_index::rel::join(d, rel)
        } else {
            greeg_index::rel::join(d, &rel[paths[i].len() + 1..])
        })
    };
    // (prio, id or NONE for a changed file read from disk, superseded id, rel)
    let mut entries: Vec<(u8, u32, u32, &[u8])> =
        Vec::with_capacity(cands.len() as usize + extras.len());
    for id in cands.iter() {
        let Some(rec) = idx.rec(id) else { continue };
        let rel = idx.path(id).unwrap_or_default();
        if let Some(prio) = sel.admit(rel, FileFlags(rec.flags)) {
            entries.push((prio, id, NONE, rel));
        }
    }
    for (rel, prev) in &extras {
        if let Some(prio) = sel.admit(rel, crate::path_flags_of(rel)) {
            entries.push((prio, NONE, *prev, rel.as_slice()));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.3.cmp(b.3)));
    stats.candidates = entries.len();

    // verify candidates with the reader pool; classify from the index when it has symbols
    let use_spans = idx.has_symbols() && cx.classify;
    let cx_idx = Ctx {
        o,
        matcher: cx.matcher,
        stats: cx.stats,
        classify: cx.classify && !use_spans,
        filter_kinds: !use_spans,
        refill: false,
    };
    // a changed file has no spans yet: line-local classification, as in a scan
    let cx_scan = Ctx {
        o,
        matcher: cx.matcher,
        stats: cx.stats,
        classify: cx.classify,
        filter_kinds: true,
        refill: false,
    };
    // a few-file answer reads its files again, counted apart
    let spare = crate::StatsAcc::default();
    let refill = (
        Ctx {
            refill: true,
            stats: &spare,
            ..cx_idx
        },
        Ctx {
            refill: true,
            stats: &spare,
            ..cx_scan
        },
    );
    let cx = &cx_idx;
    let cx_scan = &cx_scan;
    // indexed paths are read below the root, never through a symlink
    let tree = Arc::new(Tree::open(&o.root)?);
    let tree = &tree;
    let root = &o.root;
    let n_threads = threads.clamp(1, 8).min(entries.len().max(1));
    let reader = || {
        let mut sb = SearcherBuilder::new();
        sb.line_number(true)
            .multi_line(o.multiline)
            .bom_sniffing(false);
        (sb.build(), Vec::<u8>::with_capacity(256 * 1024))
    };
    // candidate `i`, verified: its result when it matched
    let verify_as = |again: bool,
                     (searcher, buf): &mut (grep_searcher::Searcher, Vec<u8>),
                     i: usize,
                     mut put: Option<&mut dyn FnMut(FileResult, crate::Part)>|
     -> Option<(FileResult, crate::Part)> {
        let (cx, cx_scan) = if again {
            (&refill.0, &refill.1)
        } else {
            (cx, cx_scan)
        };
        let (_, id, prev, rel) = &entries[i];
        let changed = *id == NONE;
        let path: PathBuf = root.join(greeg_index::rel::as_path(rel));
        // an indexed file classifies from its span tables; one
        // without them, like a changed file, by the scan rules
        // (a huge file holds none, whatever the limit: the scan rules read it)
        let spans = if use_spans
            && !changed
            && !idx
                .rec(*id)
                .is_some_and(|r| FileFlags(r.flags).has(FileFlags::HUGE))
        {
            idx.symbols_of(*id)
        } else {
            None
        };
        let lang = Lang::from_path(&path);
        let fid = *id;
        let by_index = spans.map(|(_, syms)| {
            move |src: &[u8], ms: u32, me: u32, ls: u32| {
                classify_at(idx, fid, syms, lang, src, ms, me, ls).0
            }
        });
        // a part dropped by the kind filter is not sent: the first sent is first
        let sent = std::cell::Cell::new(false);
        let finish = |fr: &mut FileResult, buf: &[u8]| {
            if !changed {
                fr.file_id = Some(*id);
            }
            if let Some(d) = display_rel(rel) {
                fr.rel = d;
            }
            let t = Instant::now();
            if spans.is_some() {
                classify_from_index(idx, *id, fr, o, buf);
            }
            // PageRank term of the prior: 0.8 was the
            // placeholder; an edited file keeps its rank, a new one is neutral
            let rank = if !changed {
                idx.rank(*id)
            } else if *prev != NONE {
                idx.rank(*prev)
            } else {
                0.5
            };
            let k = (0.6 + 0.4 * rank) / 0.8;
            fr.prior *= k;
            for h in &mut fr.hits {
                h.score *= k;
            }
            cx.stats
                .classify_ns
                .fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        };
        let streaming = put.is_some();
        let mut part_put = |mut fr: FileResult, mut part: crate::Part, src: &[u8]| {
            finish(&mut fr, src);
            if fr.hits.is_empty() {
                return;
            }
            part.first = !sent.replace(true);
            if let Some(put) = put.as_mut() {
                put(fr, part);
            }
        };
        if let Some((mut fr, mut part)) = crate::process_file_parts(
            if changed || use_spans && spans.is_none() {
                cx_scan
            } else {
                cx
            },
            &path,
            rel.to_vec(),
            Some((tree, rel)),
            searcher,
            buf,
            by_index.as_ref().map(|f| f as crate::SpanKindOf),
            streaming.then_some(&mut part_put as &mut crate::PartPut),
        ) {
            finish(&mut fr, buf);
            part.first = !sent.get();
            (!fr.hits.is_empty()).then_some((fr, part))
        } else {
            None
        }
    };
    let verify = |st: &mut (grep_searcher::Searcher, Vec<u8>), i: usize| {
        verify_as(false, st, i, None).map(|(f, _)| f)
    };
    if let Some(sink) = sink {
        let order = stream_order(&entries, &display_rel);
        let run = Stream {
            idx,
            o,
            threads: n_threads,
            acc: cx.stats,
            t0,
        };
        let verify_parts =
            |st: &mut (grep_searcher::Searcher, Vec<u8>),
             i: usize,
             put: &mut dyn FnMut((FileResult, crate::Part))| {
                let mut part = |f, p| put((f, p));
                if let Some(last) = verify_as(false, st, i, Some(&mut part)) {
                    put(last);
                }
            };
        return run.go(&order, reader, verify_parts, sink, stats, related_index);
    }
    let out: Mutex<Vec<(usize, FileResult)>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for _ in 0..n_threads {
            sc.spawn(|| {
                let mut r = reader();
                let mut local: Vec<(usize, FileResult)> = Vec::new();
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= entries.len() {
                        break;
                    }
                    if let Some(fr) = verify(&mut r, i) {
                        local.push((i, fr));
                    }
                }
                if !local.is_empty() {
                    out.lock().unwrap().append(&mut local);
                }
            });
        }
    });
    let mut found = out.into_inner().unwrap();
    if crate::refills(found.iter().map(|(_, f)| f)) {
        let mut r = reader();
        for (i, f) in &mut found {
            if f.dropped.is_some()
                && let Some((again, _)) = verify_as(true, &mut r, *i, None)
            {
                *f = again;
            }
        }
        cx.stats.add_times(&spare);
    }
    let mut files: Vec<FileResult> = found.into_iter().map(|(_, f)| f).collect();
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    cx.stats.check_exhausted()?;
    crate::finish_stats(&mut stats, &files, o, cx.stats, t0);
    if idx.corrupt() || greeg_index::integrity::failed() {
        // bytes the build did not write were read: nothing above is trusted
        note_corruption(o);
        return Ok(Err("corrupt".into()));
    }
    Ok(Ok(ScanResult {
        opts: o.clone(),
        files,
        stats,
        rung: Rung::Exact,
        ignored_only: None,
        ignored_partial: false,
        related_index,
    }))
}

/// Candidates in the order a streamed answer prints them: by shown path.
fn stream_order(
    entries: &[(u8, u32, u32, &[u8])],
    display_rel: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
) -> Vec<usize> {
    let mut keyed: Vec<(Vec<u8>, usize)> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (display_rel(e.3).unwrap_or_else(|| e.3.to_vec()), i))
        .collect();
    keyed.sort_by(|a, b| crate::shape::path_order(&a.0, &b.0));
    keyed.into_iter().map(|(_, i)| i).collect()
}

/// A streamed index answer: what verifying its candidates needs.
struct Stream<'a> {
    idx: &'a Index,
    o: &'a Options,
    threads: usize,
    acc: &'a crate::StatsAcc,
    t0: Instant,
}

impl Stream<'_> {
    /// Verify the candidates in `order` and hand each matched file to `sink`
    /// once those before it are written. Each is handed over only while every
    /// block read so far passed its check: a failure before the first falls
    /// back to a scan, a later one ends the answer as incomplete.
    fn go<S>(
        &self,
        order: &[usize],
        reader: impl Fn() -> S + Sync,
        verify: impl Fn(&mut S, usize, &mut dyn FnMut((FileResult, crate::Part))) + Sync,
        sink: crate::FileSink,
        mut stats: Stats,
        related_index: Vec<(String, usize)>,
    ) -> Result<Result<ScanResult, String>> {
        let (idx, o) = (self.idx, self.o);
        // fault injection for the recovery tests: a check that fails at the
        // first file handed over (`first`), at the second (`later`), or after
        // the last candidate, as one that does not match can (`end`); never
        // in a release build
        let inject = cfg!(debug_assertions)
            .then(|| std::env::var("GREEG_DEBUG_STREAM_CHECK").ok())
            .flatten();
        let injected = |emitted: usize| match inject.as_deref() {
            Some("first") => true,
            Some("later") => emitted > 0,
            _ => false,
        };
        let failed = || idx.corrupt() || greeg_index::integrity::failed();
        let (mut emitted, mut stopped) = (0usize, false);
        let r = crate::ordered::run_parts(
            order.iter().copied(),
            self.threads,
            self.threads * 4,
            &AtomicBool::new(false),
            reader,
            verify,
            &mut |(fr, part)| {
                if failed() || injected(emitted) {
                    stopped = true;
                    anyhow::bail!("an index component failed its check");
                }
                crate::add_part_stats(&mut stats, &fr, part.first, o);
                emitted += usize::from(part.first);
                sink(fr, part)
            },
        );
        // a check can fail on a candidate that does not match, after the
        // last file handed over or before any
        if stopped || failed() || inject.as_deref() == Some("end") {
            if emitted == 0 {
                note_corruption(o);
                return Ok(Err("corrupt".into()));
            }
            mark_corrupt(o);
            anyhow::bail!(crate::INCOMPLETE);
        }
        r?;
        self.acc.check_exhausted()?;
        crate::finish_acc(&mut stats, self.acc, self.t0);
        Ok(Ok(ScanResult {
            opts: o.clone(),
            files: Vec::new(),
            stats,
            rung: Rung::Exact,
            ignored_only: None,
            ignored_partial: false,
            related_index,
        }))
    }
}

fn chain_of(idx: &Index, s: SymId) -> Vec<(DefKind, String)> {
    idx.sym_chain(s)
        .into_iter()
        .map(|(k, n)| (kind_from_code(k), n.to_string()))
        .collect()
}

/// Definition summaries of a file from the index.
pub fn defs_of(idx: &Index, id: u32) -> Vec<DefSummary> {
    let Some((first, syms)) = idx.symbols_of(id) else {
        return Vec::new();
    };
    syms.iter()
        .enumerate()
        .map(|(i, s)| {
            let sid = SymId {
                seg: first.seg,
                idx: first.idx + i as u32,
            };
            DefSummary {
                name: idx.sym_name(sid).to_string(),
                kind: kind_from_code(s.kind),
                line: s.line,
                start: s.start,
                end: s.end,
                chain: chain_of(idx, sid),
                flags: s.flags,
            }
        })
        .collect()
}

/// Classify every hit of `f` (index file `id`) from the span tables, attach
/// chains and definitions, apply `--kind`, and rescore.
pub(crate) fn classify_from_index(
    idx: &Index,
    id: u32,
    f: &mut FileResult,
    o: &Options,
    src: &[u8],
) {
    let Some((first, syms)) = idx.symbols_of(id) else {
        return;
    };
    let mut kinds = [0u32; 9];
    let mut hits: Vec<Hit> = Vec::with_capacity(f.hits.len());
    for mut h in f.hits.drain(..) {
        let (kind, di) = classify_at(
            idx,
            id,
            syms,
            f.lang,
            src,
            h.match_start,
            h.match_end,
            h.line_start,
        );
        if !o.kinds.is_empty() && !o.kinds.contains(&kind) {
            continue;
        }
        h.kind = kind;
        h.def_idx = di;
        h.chain = di
            .map(|d| {
                chain_of(
                    idx,
                    SymId {
                        seg: first.seg,
                        idx: first.idx + d,
                    },
                )
                .into_boxed_slice()
            })
            .unwrap_or_default();
        h.score = kind.weight() * f.prior * crate::exact_boost(kind, h.exact);
        kinds[kind.idx()] += 1;
        hits.push(h);
    }
    f.hits = hits;
    // a ranked search counted every line by the same tables
    if !crate::counts_every_line(o) {
        f.kinds = kinds;
    }
    // Only the definitions the hits point at are materialized (a file can hold
    // thousands of symbols; building every summary cost ~100 µs per file).
    let mut used: Vec<u32> = f.hits.iter().filter_map(|h| h.def_idx).collect();
    used.sort_unstable();
    used.dedup();
    let mut defs: Vec<DefSummary> = Vec::with_capacity(used.len());
    for &d in &used {
        let s = &syms[d as usize];
        let sid = SymId {
            seg: first.seg,
            idx: first.idx + d,
        };
        defs.push(DefSummary {
            name: idx.sym_name(sid).to_string(),
            kind: kind_from_code(s.kind),
            line: s.line,
            start: s.start,
            end: s.end,
            chain: Vec::new(),
            flags: s.flags,
        });
    }
    for h in &mut f.hits {
        if let Some(d) = h.def_idx {
            h.def_idx = used.binary_search(&d).ok().map(|i| i as u32);
        }
    }
    f.defs = defs;
    f.refined = true;
}

/// Kind and local definition index for one occurrence, from the span tables.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_at(
    idx: &Index,
    id: u32,
    syms: &[SymRec],
    lang: Lang,
    src: &[u8],
    ms: u32,
    me: u32,
    line_start: u32,
) -> (HitKind, Option<u32>) {
    if !lang.has_grammar() {
        return (HitKind::Ident, None);
    }
    let enclosing = || -> Option<u32> {
        let upto = syms.partition_point(|s| s.start <= ms);
        (0..upto)
            .rev()
            .find(|&i| syms[i].end > ms)
            .map(|i| i as u32)
    };
    if let Some((k, _, _)) = idx.noncode_at(id, ms) {
        let kind = match k {
            0 => HitKind::Comment,
            1 => HitKind::Str,
            _ => HitKind::Docstring,
        };
        return (kind, enclosing());
    }
    // definition name overlap: symbols are sorted by start; a name is within 512 bytes of its start
    let upto = syms.partition_point(|s| s.start < me);
    for i in (0..upto).rev() {
        let s = &syms[i];
        let ne = s.name_start + s.name_len as u32;
        if s.name_start < me && ms < ne {
            // an object-literal member implements a typed member: `member`, not `def`
            if s.flags & SYM_OBJ_MEMBER != 0 {
                return (HitKind::Member, Some(i as u32));
            }
            return (HitKind::Def, Some(i as u32));
        }
        if s.start + 512 < ms {
            break;
        }
    }
    if idx.import_at(id, ms).is_some() {
        return (HitKind::Import, enclosing());
    }
    let ls = line_start as usize;
    let le = memchr::memchr(b'\n', &src[ls..])
        .map(|k| ls + k)
        .unwrap_or(src.len());
    (
        kind_by_context(
            lang,
            src,
            ms as usize,
            (me as usize).min(le),
            ls,
            &src[ls..le],
        ),
        enclosing(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_says_the_index_directory_cannot_be_written() {
        let text = Rebuilding {
            reason: "read-only",
            estimate_ms: Some(10),
            generation: 1,
        }
        .to_string();
        assert!(text.contains("cannot be written"), "{text}");
        assert!(text.contains("doctor"), "{text}");
    }

    /// A verb's panic that its scan answer hits too is the verb's: it is
    /// raised as it is, and the index is not marked for rebuild.
    #[test]
    fn a_panic_the_scan_also_hits_is_not_the_index_s() {
        let base = std::env::temp_dir().join(format!("greeg-verb-panic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let o = Options {
            root: base.clone(),
            index_dir: Some(base.join("index")),
            ..Default::default()
        };
        ENTERED.store(true, Relaxed);
        let calls = AtomicUsize::new(0);
        let r = std::panic::catch_unwind(|| {
            answered(&o, |_| -> Result<()> {
                calls.fetch_add(1, Relaxed);
                panic!("the verb's own");
            })
        });
        assert!(r.is_err());
        assert_eq!(
            calls.load(Relaxed),
            2,
            "answered once from the index, once from a scan"
        );
        // marking the index would have created its directory
        assert!(!base.join("index").exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A file named on the command line is stat'd whatever the check found:
    /// a writer that holds it open moves its stamp without an event.
    #[test]
    fn a_named_file_whose_stamp_moved_is_answered_from_disk() {
        use greeg_index::build::{BuildOpts, build};
        use std::io::Write;
        let base = std::env::temp_dir().join(format!("greeg-named-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        let log = root.join("src/log.txt");
        fs::write(&log, "start\n").unwrap();
        for i in 0..60 {
            fs::write(root.join(format!("src/f{i}.txt")), "hay\n").unwrap();
        }
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Auto,
            pattern: "needle_open".into(),
            paths: vec![log.clone()],
            ..Default::default()
        };
        // directories written with the build can read as touched until a query records them
        open_fresh(&o, 1).unwrap().expect("index opened");
        // size and change time move, the modification time is put back
        let saved = base.join("saved");
        fs::write(&saved, "").unwrap();
        let touch = |from: &Path, to: &Path| {
            let st = std::process::Command::new("touch")
                .arg("-r")
                .arg(from)
                .arg(to)
                .status()
                .unwrap();
            assert!(st.success());
        };
        touch(&log, &saved);
        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(b"needle_open\n").unwrap();
        f.sync_data().unwrap();
        touch(&saved, &log);

        // the named-file stat finds it with no changes from the check
        let idx = Index::open(&dir).unwrap();
        let mut ch = fresh::Changes::default();
        fresh::stat_named(&idx, &root, &[b"src/log.txt".to_vec()], &mut ch);
        assert_eq!(ch.modified.len(), 1);
        assert_eq!(ch.modified[0].1.rel, b"src/log.txt");
        let mut again = fresh::Changes {
            modified: ch.modified.clone(),
            ..Default::default()
        };
        fresh::stat_named(&idx, &root, &[b"src/log.txt".to_vec()], &mut again);
        assert_eq!(
            again.modified.len(),
            1,
            "a file already listed is not added twice"
        );

        // the check sees no change, as the event check does not: only the
        // named-file stat finds it
        let deltas = read_manifest(&dir).unwrap().deltas;
        HIDE_CHECK.with(|h| h.set(true));
        QUEUED.with(|q| q.set(None));
        let op = open_fresh_deferred(&o, 1).unwrap().expect("index opened");
        let pending = op.pending.expect("the change is deferred");
        assert!(
            pending
                .modified
                .iter()
                .any(|(_, w)| w.rel == b"src/log.txt")
        );
        assert_eq!(
            QUEUED.with(|q| q.get()),
            Some(Queued::StatRefresh),
            "the detached refresh runs the stat pass"
        );
        assert_eq!(
            read_manifest(&dir).unwrap().deltas,
            deltas,
            "nothing is published before the answer"
        );
        let r = crate::scan(&o).unwrap();
        assert_eq!(r.stats.total_hits, 1);

        // a change the check found itself queues the plain refresh
        HIDE_CHECK.with(|h| h.set(false));
        QUEUED.with(|q| q.set(None));
        let unnamed = Options {
            paths: vec![],
            ..o.clone()
        };
        let op = open_fresh_deferred(&unnamed, 1)
            .unwrap()
            .expect("index opened");
        assert!(op.pending.is_some());
        assert_eq!(QUEUED.with(|q| q.get()), Some(Queued::Refresh));
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas);

        // the detached stat refresh publishes it: a search that does not name
        // the file finds it from the index
        refresh_now(&root, &dir, 1, true).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas + 1);
        HIDE_CHECK.with(|h| h.set(true));
        let r = crate::scan(&unnamed);
        HIDE_CHECK.with(|h| h.set(false));
        let r = r.unwrap();
        assert_eq!(r.stats.total_hits, 1);
        assert_eq!(r.files.len(), 1);
        assert!(r.files[0].file_id.is_some(), "read from the index");
        // the queued refresh must not leak into other tests as a real spawn
        let _ = PENDING_BUILD.lock().unwrap().take();
        drop(f);
        let _ = fs::remove_dir_all(&base);
    }

    /// A held `REFRESHING` marker skips a plain refresh only; `BUILDING` skips both.
    #[test]
    fn only_a_plain_refresh_is_skipped_while_refreshing() {
        use Queued::*;
        assert!(!already_running(StatRefresh, false, true, false));
        assert!(already_running(Refresh, false, true, false));
        assert!(already_running(Refresh, true, false, false));
        assert!(already_running(StatRefresh, true, false, false));
        assert!(!already_running(StatRefresh, false, false, false));
        // one stat refresh waits per index
        assert!(already_running(StatRefresh, false, true, true));
    }

    /// An index of `root` whose `src/log.txt` then changed in size with its
    /// modification time put back: only the stat pass publishes it.
    fn stat_only_change(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        let log = root.join("src/log.txt");
        fs::write(&log, "start\n").unwrap();
        for i in 0..60 {
            fs::write(root.join(format!("src/f{i}.txt")), "hay\n").unwrap();
        }
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let saved = base.join("saved");
        fs::write(&saved, "").unwrap();
        let touch = |from: &Path, to: &Path| {
            let st = std::process::Command::new("touch")
                .arg("-r")
                .arg(from)
                .arg(to)
                .status()
                .unwrap();
            assert!(st.success());
        };
        touch(&log, &saved);
        fs::write(&log, "start\nmore text\n").unwrap();
        touch(&saved, &log);
        (base, root, dir)
    }

    /// Wait, a few seconds at most, until a stat refresh holds `STAT_WAITING`.
    fn until_stat_waiting(dir: &Path) {
        use greeg_index::lock::{Work, marker_held};
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !marker_held(dir, Work::StatWait) {
            assert!(Instant::now() < deadline, "no stat refresh waits");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// While one stat refresh waits for `REFRESHING`, a second returns at
    /// once; the first publishes once the marker is free and lets its slot go.
    #[test]
    fn a_second_stat_refresh_returns_while_one_waits() {
        use greeg_index::lock::{Work, marker_held, take_marker};
        let (base, root, dir) = stat_only_change("stat-wait-one");
        let deltas = read_manifest(&dir).unwrap().deltas;
        let marker = take_marker(&dir, Work::Refresh).unwrap().expect("marker");
        let (r, d) = (root.clone(), dir.clone());
        let waiter = std::thread::spawn(move || refresh_now(&r, &d, 1, true));
        until_stat_waiting(&dir);

        let started = Instant::now();
        refresh_now(&root, &dir, 1, true).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas);

        drop(marker);
        waiter.join().unwrap().unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas + 1);
        assert!(!marker_held(&dir, Work::StatWait));
        let _ = fs::remove_dir_all(&base);
    }

    /// A stat refresh that never waited leaves the waiting slot to its holder.
    #[test]
    fn a_stat_refresh_that_never_waited_keeps_its_hands_off_the_slot() {
        use greeg_index::lock::{Work, marker_held, take_marker};
        let (base, root, dir) = stat_only_change("stat-wait-other");
        let deltas = read_manifest(&dir).unwrap().deltas;
        let waiting = take_marker(&dir, Work::StatWait).unwrap().expect("slot");
        refresh_now(&root, &dir, 1, true).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas + 1);
        assert!(marker_held(&dir, Work::StatWait));
        assert!(dir.join(Work::StatWait.name()).exists());
        drop(waiting);
        let _ = fs::remove_dir_all(&base);
    }

    /// A waiter whose try at `REFRESHING` fails lets the slot go as it returns.
    #[test]
    fn a_stat_refresh_that_fails_while_waiting_frees_the_slot() {
        use greeg_index::lock::{Work, marker_held, take_marker};
        let (base, root, dir) = stat_only_change("stat-wait-error");
        let marker = take_marker(&dir, Work::Refresh).unwrap().expect("marker");
        let (r, d) = (root.clone(), dir.clone());
        let waiter = std::thread::spawn(move || refresh_now(&r, &d, 1, true));
        until_stat_waiting(&dir);

        // a link in its place makes the next try an error
        let elsewhere = base.join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        let link = dir.join("REFRESHING.link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        fs::rename(&link, dir.join(Work::Refresh.name())).unwrap();

        assert!(waiter.join().unwrap().is_err());
        assert!(!marker_held(&dir, Work::StatWait));
        drop(marker);
        let _ = fs::remove_dir_all(&base);
    }

    /// A stat pass waits for a held `REFRESHING` marker and then publishes;
    /// a plain refresh returns at once and leaves the index alone.
    #[test]
    fn a_stat_refresh_waits_for_the_refreshing_marker() {
        use greeg_index::build::{BuildOpts, build};
        use greeg_index::lock::{Work, take_marker};
        let base = std::env::temp_dir().join(format!("greeg-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        let log = root.join("src/log.txt");
        fs::write(&log, "start\n").unwrap();
        for i in 0..60 {
            fs::write(root.join(format!("src/f{i}.txt")), "hay\n").unwrap();
        }
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        // size and change time move, the modification time is put back
        let saved = base.join("saved");
        fs::write(&saved, "").unwrap();
        let touch = |from: &Path, to: &Path| {
            let st = std::process::Command::new("touch")
                .arg("-r")
                .arg(from)
                .arg(to)
                .status()
                .unwrap();
            assert!(st.success());
        };
        touch(&log, &saved);
        fs::write(&log, "start\nmore text\n").unwrap();
        touch(&saved, &log);

        let deltas = read_manifest(&dir).unwrap().deltas;
        let marker = take_marker(&dir, Work::Refresh).unwrap().expect("marker");
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas);

        let (r, d) = (root.clone(), dir.clone());
        let waiter = std::thread::spawn(move || refresh_now(&r, &d, 1, true));
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(marker);
        waiter.join().unwrap().unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, deltas + 1);
        let _ = fs::remove_dir_all(&base);
    }

    /// A build wins over every refresh, and a stat refresh over a plain one,
    /// whichever was queued first.
    #[test]
    fn a_stat_refresh_is_not_replaced_by_a_plain_one() {
        use Queued::*;
        assert_eq!(queued_over(Some(StatRefresh), Refresh), StatRefresh);
        assert_eq!(queued_over(Some(Refresh), StatRefresh), StatRefresh);
        assert_eq!(queued_over(Some(Build), StatRefresh), Build);
        assert_eq!(queued_over(Some(Symbols), StatRefresh), Symbols);
        assert_eq!(queued_over(Some(StatRefresh), Symbols), Symbols);
        assert_eq!(queued_over(None, StatRefresh), StatRefresh);
    }

    /// Only a stat refresh asks the detached `greeg index` for the stat pass.
    #[test]
    fn only_a_stat_refresh_passes_stat_pass() {
        let args = |what| -> Vec<String> {
            index_args(Path::new("/r"), Path::new("/d"), what)
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect()
        };
        let stat = args(Queued::StatRefresh);
        let at = stat.iter().position(|a| a == "--refresh").unwrap();
        assert_eq!(stat[at + 1..], ["--stat-pass"]);
        assert_eq!(
            args(Queued::Refresh),
            [
                "index",
                "--root",
                "/r",
                "--index-dir",
                "/d",
                "--quiet",
                "--refresh"
            ]
        );
        assert_eq!(
            args(Queued::Build),
            ["index", "--root", "/r", "--index-dir", "/d", "--quiet"]
        );
    }

    /// A stat refresh runs the stat pass even where the index would use
    /// events; a plain refresh keeps the index's own check.
    #[test]
    fn a_stat_refresh_runs_the_stat_pass_over_events() {
        assert_eq!(refresh_mode(true, Fresh::FsEvents), Fresh::Stat);
        assert_eq!(refresh_mode(true, Fresh::Stat), Fresh::Stat);
        assert_eq!(refresh_mode(false, Fresh::FsEvents), Fresh::FsEvents);
        assert_eq!(refresh_mode(false, Fresh::Stat), Fresh::Stat);
    }

    /// A snapshot found corrupt is retired by the rebuild it queues, like any
    /// superseded build, instead of staying on disk as an orphan.
    #[test]
    fn a_corrupt_snapshot_is_retired_by_the_rebuild_it_queues() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-corrupt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn helper_alpha() {}\n").unwrap();
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            ..Default::default()
        };
        build(&root, &dir, &opts).unwrap();
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::None,
            ..Default::default()
        };
        let opened = open_fresh(&o, 1).unwrap().expect("index opened");
        let old = greeg_index::snapshot::gen_dir(opened.idx.manifest.epoch);
        // tests on other threads share the process's `OPENED`
        mark_corrupt_opened(&o, Some(opened.idx.manifest.snapshot()));
        assert!(Index::open(&dir).is_err(), "a corrupt snapshot is not used");
        // the queued rebuild
        build(&root, &dir, &opts).unwrap();
        let m = read_manifest(&dir).unwrap();
        assert!(m.retired.iter().any(|r| r.name == old), "{:?}", m.retired);
        assert!(greeg_index::snapshot::expire_retired(&dir) > 0);
        assert!(!dir.join(&old).exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A query whose delta was skipped because another writer republished in
    /// between must re-check the reopened index instead of answering from it.
    #[test]
    fn open_fresh_rechecks_when_apply_skipped() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-open-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { helper_alpha(); }\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn helper_alpha() {}\n").unwrap();
        // enough files that two edits stay below the inline-apply threshold (`needs_rebuild`)
        for i in 0..60 {
            fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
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
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Stat,
            ..Default::default()
        };

        // another query opened the index, then saw only the first edit
        let other = Index::open(&dir).unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() { helper_alpha(); omega_one(); }\n",
        )
        .unwrap();
        let other_ch = fresh::check(&other, &root, Fresh::Stat, 1).unwrap();
        assert_eq!(other_ch.modified.len(), 1);
        fs::write(
            root.join("src/lib.rs"),
            "pub fn helper_alpha() {}\npub fn omega_two() {}\n",
        )
        .unwrap();

        // this query sees both edits, but the other one publishes first
        let mut raced = false;
        let mut race = || {
            if !raced {
                raced = true;
                assert_eq!(fresh::apply(&other, &root, &other_ch).unwrap(), 1);
            }
        };
        let op = open_fresh_with(&o, 1, false, &mut race)
            .unwrap()
            .expect("index usable");
        assert!(raced);
        let m = read_manifest(&dir).unwrap();
        assert_eq!(
            m.deltas, 2,
            "the skipped delta must be recomputed against the reopened index"
        );
        assert_eq!(op.idx.manifest.deltas, 2);
        let hits = |pat: &str| -> Vec<String> {
            let q = plan::plan(pat, true, false).unwrap();
            let mut v: Vec<String> = op
                .idx
                .candidates(&q)
                .iter()
                .map(|id| String::from_utf8(op.idx.path(id).unwrap().to_vec()).unwrap())
                .collect();
            v.sort();
            v
        };
        assert_eq!(hits("omega_one"), ["src/main.rs"]);
        assert_eq!(hits("omega_two"), ["src/lib.rs"]);
        assert!(
            fresh::check(&op.idx, &root, Fresh::Stat, 1)
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A build for another root that publishes into a shared index
    /// directory while this query refreshes must not answer it, even when
    /// that root holds the same files with the same stamps.
    #[test]
    fn a_reopened_index_built_for_another_root_is_not_used() {
        use greeg_index::build::{BuildOpts, build};
        fn pin(dir: &Path) {
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    pin(&p);
                } else {
                    let f = fs::File::options().write(true).open(&p).unwrap();
                    f.set_modified(t).unwrap();
                }
            }
            fs::File::open(dir).unwrap().set_modified(t).unwrap();
        }
        let base = std::env::temp_dir().join(format!("greeg-other-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        let dir = greeg_index::format_dir(&base.join("index"));
        for root in [&a, &b] {
            // sibling roots outside a repository: their ignore inputs agree,
            // so only the root identity tells the two indexes apart
            fs::create_dir_all(root.join("src")).unwrap();
            for i in 0..60 {
                fs::write(
                    root.join(format!("src/f{i}.rs")),
                    format!("pub fn filler_{i}() {{}}\n"),
                )
                .unwrap();
            }
            fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
            pin(root);
        }
        let opts = BuildOpts {
            reader_threads: 1,
            quiet: true,
            phase1_only: true,
            ..Default::default()
        };
        build(&a, &dir, &opts).unwrap();
        // the same edit in both trees, with the same stamps; only the edited
        // file and its directory, since pinning moves a file's ctime
        for root in [&a, &b] {
            fs::write(root.join("src/main.rs"), "fn main() { edited(); }\n").unwrap();
            let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            let f = fs::File::options()
                .write(true)
                .open(root.join("src/main.rs"));
            f.unwrap().set_modified(t).unwrap();
            fs::File::open(root.join("src"))
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        let o = Options {
            root: a.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Stat,
            ..Default::default()
        };
        let mut race = || build(&b, &dir, &opts).map(|_| ()).unwrap();
        let r = open_fresh_with(&o, 1, false, &mut race).unwrap();
        assert_eq!(r.err().map(|rb| rb.reason), Some("other-root"));
        let _ = fs::remove_dir_all(&base);
    }

    /// A search after an edit answers from the changed files directly (old
    /// versions leave the candidates, deleted files vanish, new files appear)
    /// and leaves the delta to the detached refresh.
    #[test]
    fn deferred_delta_answers_first() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-deferred-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { helper_alpha(); }\n").unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn helper_alpha() {}\npub fn omega_gone() {}\n",
        )
        .unwrap();
        for i in 0..60 {
            fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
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
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Stat,
            pattern: "omega".to_string(),
            ..Default::default()
        };
        let rels = |r: &ScanResult| -> Vec<String> {
            r.files.iter().map(|f| f.rel_text().into_owned()).collect()
        };
        let r = crate::scan(&o).unwrap();
        assert_eq!(r.stats.source, "index");
        assert_eq!(rels(&r), ["src/lib.rs"]);
        assert_eq!(
            r.rung,
            Rung::Exact,
            "near-misses of a bare identifier answer on rung 1"
        );
        assert_eq!(r.stats.fresh_deferred, 0);

        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("src/main.rs"), "fn main() { omega_one(); }\n").unwrap();
        fs::remove_file(root.join("src/lib.rs")).unwrap();
        fs::write(root.join("src/new.rs"), "fn omega_two() {}\n").unwrap();

        let r = crate::scan(&o).unwrap();
        assert_eq!(r.stats.source, "index");
        assert_eq!(r.stats.fresh_deferred, 3, "modified + added + deleted");
        assert_eq!(rels(&r), ["src/main.rs", "src/new.rs"]);
        assert_eq!(r.files[0].hits[0].line, 1);
        assert!(
            r.files.iter().all(|f| f.file_id.is_none()),
            "read from disk, not the index"
        );
        assert_eq!(
            read_manifest(&dir).unwrap().deltas,
            0,
            "the delta is published after the answer, not before"
        );

        // the detached step
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, 1);
        let r = crate::scan(&o).unwrap();
        assert_eq!(r.stats.fresh_deferred, 0);
        assert_eq!(rels(&r), ["src/main.rs", "src/new.rs"]);
        assert!(r.files.iter().all(|f| f.file_id.is_some()));
        // the queued refresh must not leak into other tests as a real spawn
        let _ = PENDING_BUILD.lock().unwrap().take();
        let _ = fs::remove_dir_all(&base);
    }

    /// Whole-word queries plan from the word postings: only the files holding
    /// the word are opened, the near-misses come from the dictionary, and
    /// parity mode keeps the trigram plan.
    #[test]
    fn word_plan_opens_only_the_files_with_the_word() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-words-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/a.rs"), "fn alpha() {}\n").unwrap();
        fs::write(root.join("src/b.rs"), "fn alpha_beta() { alphabet(); }\n").unwrap();
        fs::write(
            root.join("src/c.rs"),
            "fn alphabet() {}\nfn other() { alpha(); }\n",
        )
        .unwrap();
        fs::write(root.join("src/d.rs"), "// nothing here\n").unwrap();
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
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::None,
            pattern: "alpha".to_string(),
            word: true,
            ..Default::default()
        };
        let rels = |r: &ScanResult| -> Vec<String> {
            r.files.iter().map(|f| f.rel_text().into_owned()).collect()
        };
        let r = crate::scan(&o).unwrap();
        assert!(
            r.stats.plan.starts_with("words [\"alpha\"]"),
            "{}",
            r.stats.plan
        );
        assert_eq!(r.stats.candidates, 2, "a.rs and c.rs hold the word");
        assert_eq!(rels(&r), ["src/a.rs", "src/c.rs"]);

        // a bare identifier in a ranked layout: the whole word, plus the
        // dictionary's near-misses with file counts
        let o2 = Options {
            word: false,
            ..o.clone()
        };
        let r = crate::scan(&o2).unwrap();
        assert!(r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        assert_eq!(rels(&r), ["src/a.rs", "src/c.rs"]);
        assert_eq!(
            r.related_index,
            vec![("alphabet".to_string(), 2), ("alpha_beta".to_string(), 1)]
        );

        // parity mode keeps ripgrep's substring semantics through the grams
        let o3 = Options {
            budget: 0,
            ..o2.clone()
        };
        let r = crate::scan(&o3).unwrap();
        assert!(!r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        assert_eq!(rels(&r), ["src/a.rs", "src/b.rs", "src/c.rs"]);
        assert!(r.related_index.is_empty());

        // an unindexed word opens nothing
        let o4 = Options {
            pattern: "gamma".to_string(),
            ..o.clone()
        };
        let r = crate::scan(&o4).unwrap();
        assert_eq!(r.stats.candidates, 0);
        assert!(r.files.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    /// A bare identifier the searched scope holds only inside longer
    /// identifiers is planned from trigrams, while a scope that holds the
    /// whole word keeps the word plan.
    #[test]
    fn scoped_bare_identifier_falls_back_to_trigrams() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-scoped-word-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a/one.rs"), "fn zeta() {}\n").unwrap();
        fs::write(
            root.join("b/two.rs"),
            "fn zeta_new() {}\nlet x = zeta_new();\n",
        )
        .unwrap();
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
        let o = |path: &str| Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::None,
            pattern: "zeta".to_string(),
            word: false,
            paths: vec![root.join(path)],
            ..Default::default()
        };
        let r = crate::scan(&o("b")).unwrap();
        assert!(!r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        assert_eq!(r.rung, Rung::Exact);
        let rels: Vec<String> = r.files.iter().map(|f| f.rel_text().into_owned()).collect();
        assert_eq!(rels.len(), 1);
        assert!(rels[0].ends_with("b/two.rs"), "{rels:?}");
        let r = crate::scan(&o("a")).unwrap();
        assert!(r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        let _ = fs::remove_dir_all(&base);
    }

    /// The delta a refresh publishes carries word postings: a whole-word query
    /// answers a word that exists only in the edited files from the delta, the
    /// superseded version's words are gone, and the dictionary's near-misses
    /// include the delta's words.
    #[test]
    fn delta_word_postings_answer_after_refresh() {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-delta-words-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { helper_alpha(); }\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn helper_alpha() {}\n").unwrap();
        for i in 0..60 {
            fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("src/main.rs"), "fn main() { zeta_new(); }\n").unwrap();
        fs::write(root.join("src/new.rs"), "fn zeta_other() {}\n").unwrap();
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, 1);

        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::None,
            pattern: "zeta_new".to_string(),
            word: true,
            ..Default::default()
        };
        let rels = |r: &ScanResult| -> Vec<String> {
            r.files.iter().map(|f| f.rel_text().into_owned()).collect()
        };
        let r = crate::scan(&o).unwrap();
        assert!(r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        assert_eq!(
            r.stats.candidates, 1,
            "the delta's postings name main.rs only"
        );
        assert_eq!(rels(&r), ["src/main.rs"]);
        assert!(r.files[0].file_id.is_some(), "answered from the delta");

        // the superseded main.rs held `helper_alpha`; its postings are tombstoned
        let r = crate::scan(&Options {
            pattern: "helper_alpha".to_string(),
            ..o.clone()
        })
        .unwrap();
        assert_eq!(r.stats.candidates, 1);
        assert_eq!(rels(&r), ["src/lib.rs"]);

        // a bare identifier no file holds as a whole word: the trigram plan
        // opens the near-misses on this rung (base and delta), no ladder climb
        let r = crate::scan(&Options {
            pattern: "zeta".to_string(),
            word: false,
            ..o.clone()
        })
        .unwrap();
        assert!(!r.stats.plan.starts_with("words"), "{}", r.stats.plan);
        assert_eq!(r.rung, Rung::Exact);
        assert_eq!(rels(&r), ["src/main.rs", "src/new.rs"]);
        assert!(r.related_index.is_empty());
        // Only discovery may retry a whole-word miss as a substring.
        let r = crate::scan(&Options {
            pattern: "zeta".to_string(),
            ..o.clone()
        })
        .unwrap();
        assert_eq!(r.rung, Rung::Exact);
        assert!(r.files.is_empty());
        let r = crate::scan(&Options {
            pattern: "zeta".to_string(),
            matching: crate::MatchingPolicy::Discover,
            ..o.clone()
        })
        .unwrap();
        assert_eq!(r.rung, Rung::NoWord);
        assert_eq!(rels(&r), ["src/main.rs", "src/new.rs"]);
        let _ = fs::remove_dir_all(&base);
    }

    /// One refresher per index: a `REFRESHING` marker its refresher holds
    /// locked makes `refresh_now` a no-op however old it is; one whose
    /// refresher died is taken over at once and removed.
    #[test]
    fn refresh_marker_serializes_refreshers() {
        use greeg_index::build::{BuildOpts, build};
        let base =
            std::env::temp_dir().join(format!("greeg-refresh-marker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        for i in 0..60 {
            fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join("src/f0.rs"), "pub fn filler_changed() {}\n").unwrap();
        let marker = dir.join("REFRESHING");
        let owner = fs::File::create(&marker).unwrap();
        owner.lock().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        owner.set_modified(old).unwrap();
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(
            read_manifest(&dir).unwrap().deltas,
            0,
            "a refresher that holds its marker owns the work"
        );
        assert!(marker.exists());
        // the owner died: its marker stays, young, but nobody holds it
        drop(owner);
        fs::write(&marker, "flock 1\n").unwrap();
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, 1);
        assert!(!marker.exists(), "released after the publish");
        // nothing pending: a second refresh publishes nothing and releases again
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, 1);
        assert!(!marker.exists());
        let _ = fs::remove_dir_all(&base);
    }

    /// A built index of 60 files under `base`, for the refresh-record tests.
    fn refresh_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        use greeg_index::build::{BuildOpts, build};
        let base = std::env::temp_dir().join(format!("greeg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        for i in 0..60 {
            fs::write(
                root.join(format!("src/f{i}.rs")),
                format!("pub fn filler_{i}() {{}}\n"),
            )
            .unwrap();
        }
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
        std::thread::sleep(std::time::Duration::from_millis(20));
        (base, root, dir)
    }

    #[test]
    fn a_refresh_that_publishes_clears_its_record_and_one_that_finds_nothing_does_not() {
        let (base, root, dir) = refresh_fixture("refresh-clears");
        greeg_index::failure::fail_refresh(&dir, &root, "denied").unwrap();
        refresh_now(&root, &dir, 1, false).unwrap();
        assert!(greeg_index::failure::read_refresh(&dir, &root).is_some());
        let before = read_manifest(&dir).unwrap().deltas;
        fs::write(root.join("src/f0.rs"), "pub fn filler_changed() {}\n").unwrap();
        refresh_now(&root, &dir, 1, false).unwrap();
        assert_eq!(read_manifest(&dir).unwrap().deltas, before + 1);
        assert!(greeg_index::failure::read_refresh(&dir, &root).is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_failed_apply_on_a_superseded_snapshot_records_nothing() {
        let (base, root, dir) = refresh_fixture("refresh-superseded");
        let m = read_manifest(&dir).unwrap();
        let stale = Snapshot {
            deltas: m.deltas + 7,
            ..m.snapshot()
        };
        let r = finish_refresh(&root, &dir, stale, Err(anyhow::anyhow!("boom")));
        assert!(r.is_err());
        assert!(greeg_index::failure::read_refresh(&dir, &root).is_none());
        let r = finish_refresh(&root, &dir, m.snapshot(), Err(anyhow::anyhow!("boom")));
        assert!(r.is_err());
        assert!(greeg_index::failure::read_refresh(&dir, &root).is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn an_inline_apply_clears_the_refresh_record_and_leaves_the_build_record() {
        let (base, root, dir) = refresh_fixture("inline-clears");
        greeg_index::failure::fail_refresh(&dir, &root, "denied").unwrap();
        greeg_index::failure::begin(&dir, &root).unwrap();
        fs::write(root.join("src/f0.rs"), "pub fn filler_changed() {}\n").unwrap();
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: Fresh::Stat,
            ..Default::default()
        };
        open_fresh_with(&o, 1, false, &mut || {})
            .unwrap()
            .expect("index usable");
        assert_eq!(read_manifest(&dir).unwrap().deltas, 1);
        assert!(greeg_index::failure::read_refresh(&dir, &root).is_none());
        assert!(greeg_index::failure::read(&dir, &root).is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn path_allowed_prefixes() {
        let p = vec![b"tokio/src".to_vec()];
        assert!(path_allowed(b"tokio/src/lib.rs", &p));
        assert!(path_allowed(b"tokio/src", &p));
        assert!(!path_allowed(b"tokio/src-old/lib.rs", &p));
        assert!(!path_allowed(b"tokio-util/src/lib.rs", &p));
        assert!(path_allowed(b"anything", &[]));
        assert!(path_allowed(b"anything", &[b".".to_vec()]));
        assert!(path_allowed(b"anything", &[Vec::new()]));
    }

    #[test]
    fn a_file_named_on_the_command_line_is_searched_even_when_ignored() {
        use crate::{Options, Rung};
        use greeg_index::build::{BuildOpts, build};
        let base =
            std::env::temp_dir().join(format!("greeg-explicit-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("tree");
        let dir = greeg_index::format_dir(&base.join("index"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "vendor/\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn keep() {}\n").unwrap();
        std::fs::write(root.join("vendor/dep.rs"), "pub fn needle_xyz() {}\n").unwrap();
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
        let o = Options {
            root: root.clone(),
            index_dir: Some(greeg_index::repo_of(&dir).to_path_buf()),
            fresh: greeg_index::fresh::Mode::None,
            pattern: "needle_xyz".into(),
            ..Default::default()
        };
        // Discovery counts ignored matches without returning them as hits.
        let r = crate::scan(&o).unwrap();
        assert_eq!(r.stats.total_hits, 0);
        assert!(r.ignored_only.is_none());
        let r = crate::scan(&Options {
            matching: crate::MatchingPolicy::Discover,
            ..o.clone()
        })
        .unwrap();
        assert_eq!(r.stats.total_hits, 0);
        assert!(r.ignored_only.is_some());
        // named on the command line, the file is searched (as ripgrep does), by scan mode
        let r = crate::scan(&Options {
            paths: vec![root.join("vendor/dep.rs")],
            ..o.clone()
        })
        .unwrap();
        assert_eq!(r.stats.total_hits, 1);
        assert_eq!(r.rung, Rung::Exact);
        assert!(
            r.files[0].rel.ends_with(b"vendor/dep.rs"),
            "{}",
            r.files[0].rel_text()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rel_of_handles_absolute_and_dotted_paths() {
        let dir = std::env::temp_dir().join(format!("greeg-rel-{}", std::process::id()));
        fs::create_dir_all(dir.join("src/sync")).unwrap();
        fs::write(dir.join("src/sync/a.rs"), "x").unwrap();
        assert_eq!(
            rel_of(&dir, &dir.join("src/sync")).as_deref(),
            Some(&b"src/sync"[..])
        );
        assert_eq!(
            rel_of(&dir, &dir.join("src/sync/a.rs")).as_deref(),
            Some(&b"src/sync/a.rs"[..])
        );
        assert_eq!(rel_of(&dir, &dir).as_deref(), Some(&b""[..]));
        assert_eq!(
            rel_of(&dir, Path::new("./src/sync/")).as_deref(),
            Some(&b"src/sync"[..])
        );
        assert_eq!(
            rel_of(&dir, Path::new("src/sync")).as_deref(),
            Some(&b"src/sync"[..])
        );
        assert_eq!(rel_of(&dir, Path::new(".")).as_deref(), Some(&b""[..]));
        // outside the root (or nonexistent): scan mode
        assert_eq!(rel_of(&dir, &std::env::temp_dir()), None);
        assert_eq!(rel_of(&dir, &dir.join("missing/../nowhere")), None);
        let abs = rel_of(&dir, &dir.join("src/sync")).unwrap();
        assert!(path_allowed(b"src/sync/a.rs", &[abs]));
    }
}
