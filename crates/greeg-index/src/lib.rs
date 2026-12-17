//! Persistent per-repository index (ARCHITECTURE.md): file table, file-level
//! trigram and word postings, delta segments, tombstones, freshness.
//!
//! Phase 1 (grams) and phase 2 (symbols, spans, graph). Everything on disk is little-endian,
//! fixed-layout, and read through `mmap` without deserialization.

pub mod build;
pub mod commit;
pub mod derive;
pub mod external;
pub mod failure;
pub mod format;
pub mod fresh;
pub mod gram;
pub mod ignores;
pub mod index;
pub mod integrity;
pub mod legacy;
pub mod lock;
pub mod persist;
pub mod plan;
pub mod private;
pub mod purge;
pub mod rel;
pub mod resolve;
pub mod skipped;
pub mod snapshot;
pub mod symtab;
pub mod tree;
pub mod words;

pub use index::Index;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The on-disk layout. Every change to what a build or refresh writes gets a
/// new number, released or not, so binaries of different layouts never share
/// files (`format_dir`); `layout_fingerprint_matches_format_version` enforces it.
pub const FORMAT_VERSION: u32 = 13;

/// Create an index directory and any missing parents owner-only (0700).
/// Existing directories are left as they are, never chmodded.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    persist::check()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Options that create files owner-only (0600); the caller adds the mode of
/// access and then calls [`owner_only`] on a file it created.
pub fn private_file() -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut o = std::fs::OpenOptions::new();
    o.mode(0o600);
    o
}

/// Set a file greeg just created to exactly 0600: the umask can remove bits
/// from the creation mode.
pub fn owner_only(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
}

/// Create or truncate a file greeg owns in an index directory, owner-only.
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    persist::check()?;
    let f = private_file()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    owner_only(&f)?;
    Ok(f)
}

/// Manifest: JSON, small, rewritten atomically on every publish/check.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The root as text, for display.
    pub root: String,
    /// The root this index was built for; an index is used only for it.
    #[serde(default)]
    pub root_id: RootId,
    /// Builds published in this directory so far.
    pub generation: u32,
    /// This build's random identity; its files live in `g-<epoch>/`
    /// (`snapshot.rs`), and every component header carries it.
    pub epoch: u64,
    /// Publication within the build: 1 after phase 1, 2 after phase 2.
    pub seq: u32,
    /// The publication sequence of each base component.
    pub components: snapshot::Components,
    /// Superseded entries, removed once their grace period is over.
    #[serde(default)]
    pub retired: Vec<snapshot::Retired>,
    /// The digest of every named file's trailer of block digests, by name
    /// (`integrity::root`): a reader verifies what it reads against these.
    #[serde(default)]
    pub roots: std::collections::BTreeMap<String, String>,
    pub phase1: bool,
    /// Symbols, spans and graph published (phase 2, ARCHITECTURE.md).
    #[serde(default)]
    pub phase2: bool,
    /// Built with `greeg index --phase1`: queries leave it without symbols.
    #[serde(default)]
    pub phase1_only: bool,
    #[serde(default)]
    pub symbols: u32,
    #[serde(default)]
    pub edges: u32,
    #[serde(default)]
    pub parse_fallbacks: u32,
    #[serde(default)]
    pub phase2_ms: f64,
    pub files: u32,
    pub dirs: u32,
    pub source_bytes: u64,
    pub built_unix_ms: u64,
    pub build_ms: f64,
    /// Peak resident set size of the build process, in bytes (0 = unknown).
    /// Recorded so the benchmark can gate on build memory, not only on time.
    #[serde(default)]
    pub peak_rss: u64,
    /// The phase-1 postings reached the byte budget and were merged through
    /// spill segments rather than in memory (`external.rs`).
    #[serde(default)]
    pub spilled: bool,
    /// FSEvents event id at publish or last successful check (macOS).
    pub fsevents_id: u64,
    /// The event database that id belongs to: the root device's
    /// (`fresh::fsevents_uuid`). Empty when unknown, as in manifests written
    /// before it was recorded: the FSEvents check then defers to the stat pass.
    #[serde(default)]
    pub fsevents_uuid: String,
    /// Last time the index was verified fresh (unix ms).
    pub verified_unix_ms: u64,
    /// Last time a stat pass checked the tree (unix ms); 0 = never, as in
    /// manifests written before it was recorded. FSEvents checks do not see
    /// a write to a file that stays open, so `fresh` bounds the time between
    /// stat passes (`STAT_PASS_INTERVAL`).
    #[serde(default)]
    pub stat_pass_unix_ms: u64,
    /// Number of delta segments currently applied.
    pub deltas: u32,
    pub tombstones: u32,
    /// `ignores::digest` when the walk ran. Empty in manifests written before
    /// it was recorded: those are not checked until their next full build.
    #[serde(default)]
    pub ignore_inputs: String,
    /// The `skipped` record for this index, relative to its directory. Empty
    /// in manifests written before it was recorded: coverage is then unknown.
    #[serde(default)]
    pub skipped: String,
    /// `STAMP_NO_INO` once a check found that this file system does not keep
    /// inode numbers; empty otherwise (`fresh::classify_all`).
    #[serde(default)]
    pub stamp_mode: String,
    /// `derive::derivation` of the build: an index derived otherwise rebuilds.
    #[serde(default)]
    pub derivation: String,
    /// `derive::language_keys`: the name of each language code in the file
    /// table.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Configuration files import resolution read besides those the file
    /// table tracks (`Resolver::config_inputs`), and `ignores::digest_paths`
    /// of them; empty until phase 2.
    #[serde(default)]
    pub resolver_files: Vec<String>,
    #[serde(default)]
    pub resolver_inputs: String,
    /// `Resolver::configured_names` of the build: file names a bare import
    /// can reach through configuration. `None` in an index built before they
    /// were recorded, where every bare import is resolved again.
    #[serde(default)]
    pub resolver_names: Option<Vec<String>>,
    /// Kotlin files deltas added or removed since the build: their importers
    /// were not resolved again (`fresh::reresolve`), so the graph may miss or
    /// keep edges to them.
    #[serde(default)]
    pub graph_changes: u32,
}

/// `Manifest::stamp_mode` when freshness no longer compares inode numbers.
pub const STAMP_NO_INO: &str = "no-ino";

/// A repository root's identity: its canonical path's bytes (hashed), device
/// and inode. A root replaced at the same path (a new clone) differs too.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootId {
    pub hash: String,
    pub dev: u64,
    pub ino: u64,
}

impl RootId {
    pub fn of(root: &Path) -> Option<RootId> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let real = std::fs::canonicalize(root).ok()?;
        let md = std::fs::metadata(&real).ok()?;
        Some(RootId {
            hash: blake3::hash(real.as_os_str().as_bytes()).to_hex()[..32].to_string(),
            dev: md.dev(),
            ino: md.ino(),
        })
    }
}

/// The user cache directory greeg owns: `~/Library/Caches/greeg` on macOS,
/// `$XDG_CACHE_HOME/greeg` or `~/.cache/greeg` elsewhere. Per-repo index
/// directories and the opt-in stats live under it.
pub fn cache_base() -> Result<PathBuf> {
    use greeg_lang::env::path_var;
    let home = || path_var("HOME").context(NO_CACHE_DIR);
    Ok(if cfg!(target_os = "macos") {
        home()?.join("Library/Caches/greeg")
    } else if let Some(x) = path_var("XDG_CACHE_HOME") {
        x.join("greeg")
    } else {
        home()?.join(".cache/greeg")
    })
}

/// Why `cache_base` failed; callers that report it match on this text.
pub const NO_CACHE_DIR: &str = "no cache directory: HOME is unset or empty";

/// The directory that holds everything greeg keeps for `root`: sessions, and
/// one index per layout and build in `v<N>-<key>/` (ARCHITECTURE.md).
/// `GREEG_INDEX_DIR` overrides it, as `--index-dir` does (`repo_dir`).
pub fn repo_dir_for(root: &Path) -> Result<PathBuf> {
    if let Some(d) = greeg_lang::env::path_var("GREEG_INDEX_DIR") {
        return Ok(d);
    }
    let real =
        std::fs::canonicalize(root).with_context(|| format!("canonicalize {}", root.display()))?;
    Ok(cache_base()?.join(repo_dir_name(&real)))
}

/// `<name>-<16 hex>` for a canonical root. The hash covers the path's bytes,
/// so roots that differ only in bytes that are not UTF-8 stay apart; for a
/// UTF-8 path it is the name releases before 0.8 used.
fn repo_dir_name(real: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let hex = blake3::hash(real.as_os_str().as_bytes()).to_hex();
    let name = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into());
    format!("{}-{}", sanitize(&name), &hex[..16])
}

/// This build's index inside a repository directory. Other layouts' and
/// other builds' files, including the top-level files of releases before
/// 0.8, are never read; `legacy::clean` removes them once they go unverified.
pub fn format_dir(repo: &Path) -> PathBuf {
    repo.join(layout_name())
}

/// `v<FORMAT_VERSION>-<derive::build_key>`.
pub fn layout_name() -> String {
    format!("v{FORMAT_VERSION}-{}", derive::build_key())
}

/// The repository directory an index directory from `format_dir` belongs to.
pub fn repo_of(index_dir: &Path) -> &Path {
    index_dir.parent().unwrap_or(index_dir)
}

/// `repo_dir_for`, or the directory `--index-dir` named.
/// Refused when it is `root` itself: greeg's files would sit among the tree's.
pub fn repo_dir(root: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dir = match explicit {
        Some(d) => d.to_path_buf(),
        None => repo_dir_for(root)?,
    };
    if let (Ok(d), Ok(r)) = (std::fs::metadata(&dir), std::fs::metadata(root))
        && (d.dev(), d.ino()) == (r.dev(), r.ino())
    {
        anyhow::bail!(
            "index directory {} is the tree it indexes; choose one inside it or outside it",
            dir.display()
        );
    }
    note_owned(&dir);
    Ok(dir)
}

/// Repository directories this process named (`owned_ids`).
static OWNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn note_owned(dir: &Path) {
    let mut owned = OWNED.lock().unwrap_or_else(|e| e.into_inner());
    if !owned.iter().any(|d| d == dir) {
        owned.push(dir.to_path_buf());
    }
}

/// (device, inode) of the directories greeg keeps its data in, those that
/// exist: the cache, `GREEG_INDEX_DIR`, `extra`, and every repository
/// directory this process named. Walks leave them out, so an index inside
/// the tree it indexes never holds its own files and no search reads them.
pub fn owned_ids(extra: Option<&Path>) -> Vec<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut ids: Vec<(u64, u64)> = owned_dirs(extra)
        .iter()
        .filter_map(|d| std::fs::metadata(d).ok())
        .filter(|m| m.is_dir())
        .map(|m| (m.dev(), m.ino()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn owned_dirs(extra: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = OWNED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    dirs.extend(cache_base().ok());
    dirs.extend(greeg_lang::env::path_var("GREEG_INDEX_DIR"));
    dirs.extend(extra.map(Path::to_path_buf));
    dirs
}

/// The owned directories inside the canonical `root`, relative to it, the
/// outermost only.
pub(crate) fn owned_inside(root: &Path) -> Vec<PathBuf> {
    let mut rels: Vec<PathBuf> = owned_dirs(None)
        .iter()
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .filter_map(|d| d.strip_prefix(root).ok().map(Path::to_path_buf))
        .filter(|r| !r.as_os_str().is_empty())
        .collect();
    rels.sort();
    let mut outer: Vec<PathBuf> = Vec::new();
    for r in rels {
        if !outer.iter().any(|o| r.starts_with(o)) {
            outer.push(r);
        }
    }
    outer
}

/// Is the walked entry `e` one of the `owned` directories? Only a directory
/// whose inode matches pays a `stat`.
pub fn is_owned(owned: &[(u64, u64)], e: &ignore::DirEntry) -> bool {
    use std::os::unix::fs::MetadataExt;
    !owned.is_empty()
        && e.file_type().is_some_and(|t| t.is_dir())
        && e.ino()
            .is_some_and(|ino| owned.iter().any(|&(_, i)| i == ino))
        && e.metadata()
            .is_ok_and(|m| owned.contains(&(m.dev(), m.ino())))
}

/// Where this layout's index for `root` lives.
pub fn index_dir(root: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    Ok(format_dir(&repo_dir(root, explicit)?))
}

pub fn index_dir_for(root: &Path) -> Result<PathBuf> {
    index_dir(root, None)
}

/// Mark an index directory as greeg's own (`OWNER`, 0600), so cleanup and
/// purge can tell it from anything else. Kept once written.
pub fn write_owner(dir: &Path) -> Result<()> {
    let path = dir.join("OWNER");
    if path.exists() {
        return Ok(());
    }
    let tmp = format::tmp_path(&path);
    create_private(&tmp)?
        .write_all(format!("greeg {} {FORMAT_VERSION}\n", env!("CARGO_PKG_VERSION")).as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect()
}

/// Peak resident set size of this process, in bytes, or `None` if the kernel
/// will not say. `getrusage(RUSAGE_SELF).ru_maxrss` is a high-water mark that
/// never falls, so it is the build's peak and not its current use; the units
/// differ by platform (bytes on macOS, kilobytes on Linux).
///
/// Above 1 MiB the build reads through `mmap`, and those pages are
/// file-backed and reclaimable, so on a tree of large files this overstates
/// what the process actually holds. Every corpus greeg is measured on is
/// small files, where the two agree.
pub fn peak_rss_bytes() -> Option<u64> {
    // SAFETY: `getrusage` only writes the `rusage` it is given.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return None;
    }
    let raw = ru.ru_maxrss as u64;
    Some(if cfg!(target_os = "macos") {
        raw
    } else {
        raw * 1024
    })
}

/// `123.4 MB`-style rendering of a byte count, binary units as everywhere
/// else greeg prints a size (`greeg doctor`'s `fmt_size`), so the build line
/// and the doctor line agree on the same number.
pub fn fmt_bytes(n: u64) -> String {
    let mb = n as f64 / 1048576.0;
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Can files be created in `dir`? Asks `access(2)` with `W_OK | X_OK` (a
/// directory needs search permission too) and writes nothing, so the error is
/// the OS's (`EACCES`, `EROFS`, `ENOENT`).
pub fn writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `c` is a NUL-terminated path that outlives the call.
    if unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub fn read_manifest(dir: &Path) -> Option<Manifest> {
    let s = std::fs::read(dir.join("manifest")).ok()?;
    let m: Manifest = serde_json::from_slice(&s).ok()?;
    if m.format != FORMAT_VERSION {
        return None;
    }
    Some(m)
}

/// Rewrite the manifest atomically. Callers hold the writer lock (`lock::writer`).
pub fn write_manifest(dir: &Path, m: &Manifest) -> Result<()> {
    let tmp = format::tmp_path(&dir.join("manifest"));
    create_private(&tmp)?.write_all(&serde_json::to_vec_pretty(m)?)?;
    std::fs::rename(&tmp, dir.join("manifest"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writable_asks_the_os_without_writing() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes anywhere
        }
        let d = std::env::temp_dir().join(format!("greeg-writable-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(writable(&d).is_ok());
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o500)).unwrap();
        let e = writable(&d).unwrap_err();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o600)).unwrap();
        let unsearchable = writable(&d);
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            unsearchable.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn utf8_roots_keep_the_directory_names_of_earlier_releases() {
        let real = Path::new("/home/dev/my repo");
        let lossy = blake3::hash(real.to_string_lossy().as_bytes()).to_hex();
        assert_eq!(repo_dir_name(real), format!("my_repo-{}", &lossy[..16]));
    }

    #[test]
    fn non_utf8_roots_get_distinct_index_directories() {
        use std::os::unix::ffi::OsStrExt;
        let a = Path::new(std::ffi::OsStr::from_bytes(b"/src/r\xff"));
        let b = Path::new(std::ffi::OsStr::from_bytes(b"/src/r\xfe"));
        assert_eq!(a.to_string_lossy(), b.to_string_lossy());
        assert_ne!(repo_dir_name(a), repo_dir_name(b));
    }
}
