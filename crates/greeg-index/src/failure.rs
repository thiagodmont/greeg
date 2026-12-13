//! The last failed build (`BUILD_FAILED`, beside the build marker): queries
//! back off instead of starting the same build again on every call, and
//! `doctor` shows why. A build writes it when it starts, so one that is
//! killed counts too, and removes it when it succeeds. While the build
//! marker is held, the record describes the build still running. Refresh
//! failures have a file of their own (`REFRESH_FAILED`), so a refresh never
//! removes or replaces a build's record.

use crate::{create_private, format, now_ms, persist};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

const NAME: &str = "BUILD_FAILED";
const REFRESH_NAME: &str = "REFRESH_FAILED";
/// A query told the user about the record whose [`BuildFailure::key`]
/// follows: one file per record, made with `create_new`, so one query does.
const REPORTED: &str = "BUILD_FAILED.reported.";
const REFRESH_REPORTED: &str = "REFRESH_FAILED.reported.";
/// What a build that has not finished says.
pub const UNFINISHED: &str = "the build did not finish";
/// The wait after the first failure, doubled after each one up to [`MAX_MS`].
const FIRST_MS: u64 = 30_000;
const MAX_MS: u64 = 3_600_000;
/// The error text kept, in bytes.
const MAX_ERROR: usize = 500;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BuildFailure {
    pub error: String,
    pub at_unix_ms: u64,
    /// Failed builds in a row.
    pub attempts: u32,
    /// The root the builds were for: an `--index-dir` can serve several.
    pub root: String,
    /// A refresh could not publish its delta, not a build that failed: a
    /// refresh failure backs off refreshes only, and a build may still run.
    #[serde(default)]
    pub refresh: bool,
}

impl BuildFailure {
    /// When a background build may start again (unix ms).
    pub fn retry_at(&self) -> u64 {
        let wait = FIRST_MS
            .saturating_mul(1 << self.attempts.saturating_sub(1).min(16))
            .min(MAX_MS);
        self.at_unix_ms.saturating_add(wait)
    }

    /// Is `now` inside the back-off window? Not when the record is from the
    /// future, left by a clock that stepped back.
    pub fn backing_off(&self, now: u64) -> bool {
        self.at_unix_ms <= now && now < self.retry_at()
    }

    fn key(&self) -> String {
        let root = blake3::hash(self.root.as_bytes()).to_hex();
        format!("{}.{}.{}", self.at_unix_ms, self.attempts, &root[..16])
    }
}

/// How a root is named in the record.
fn root_name(root: &Path) -> String {
    std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The record in `dir` for builds of `root`, if one failed last.
pub fn read(dir: &Path, root: &Path) -> Option<BuildFailure> {
    read_file(dir, root, NAME).filter(|f| !f.refresh)
}

/// The record in `dir` for refreshes of `root`, if one failed last.
pub fn read_refresh(dir: &Path, root: &Path) -> Option<BuildFailure> {
    read_file(dir, root, REFRESH_NAME)
}

fn read_file(dir: &Path, root: &Path, name: &str) -> Option<BuildFailure> {
    let f: BuildFailure = serde_json::from_slice(&std::fs::read(dir.join(name)).ok()?).ok()?;
    (f.root == root_name(root)).then_some(f)
}

/// A build of `root` in `dir` starts: it counts as failed until it says
/// otherwise. An error means `dir` cannot be written, so the build cannot
/// publish either. Nothing is written under `--no-persist`.
pub fn begin(dir: &Path, root: &Path) -> anyhow::Result<()> {
    let attempts = read(dir, root).map_or(0, |f| f.attempts).saturating_add(1);
    write(dir, root, UNFINISHED, attempts, false)
}

/// The build `begin` recorded failed with `error`.
pub fn fail(dir: &Path, root: &Path, error: &str) -> anyhow::Result<()> {
    let attempts = read(dir, root).map_or(1, |f| f.attempts);
    write(dir, root, error, attempts, false)
}

/// A refresh of `root` in `dir` could not publish its delta: refreshes back
/// off like builds do, builds are not held back. Only `REFRESH_FAILED` is
/// written, so a build's record and its attempt count stay as they are.
pub fn fail_refresh(dir: &Path, root: &Path, error: &str) -> anyhow::Result<()> {
    let attempts = read_refresh(dir, root).map_or(1, |f| f.attempts.saturating_add(1));
    write(dir, root, error, attempts, true)
}

/// Remove the refresh record of `root`: a refresh published. Another root's
/// record in the same directory stays.
pub fn clear_refresh(dir: &Path, root: &Path) {
    if read_refresh(dir, root).is_some() {
        remove_refresh(dir);
    }
}

fn remove_refresh(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(REFRESH_NAME));
    remove_claims(dir, REFRESH_REPORTED, None);
}

/// Remove both records: a build in `dir` succeeded.
pub fn clear(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(NAME));
    remove_claims(dir, REPORTED, None);
    remove_refresh(dir);
}

/// Claim the telling of `f`: true for the one query that should say so. A
/// file of its own, so this never writes over a record a build has replaced
/// or removed since. Never under `--no-persist`, which would say it each time;
/// true when the claim cannot be written, so the failure is still told.
pub fn claim_report(dir: &Path, f: &BuildFailure) -> bool {
    if !persist::allowed() {
        return false;
    }
    let prefix = if f.refresh {
        REFRESH_REPORTED
    } else {
        REPORTED
    };
    let name = format!("{prefix}{}", f.key());
    match crate::private_file()
        .write(true)
        .create_new(true)
        .open(dir.join(&name))
    {
        Ok(_) => {
            remove_claims(dir, prefix, Some(&name));
            true
        }
        Err(e) => e.kind() != std::io::ErrorKind::AlreadyExists,
    }
}

/// Remove the claims that start with `prefix`, other than `keep`.
fn remove_claims(dir: &Path, prefix: &str, keep: Option<&str>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && Some(&*name) != keep {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn write(dir: &Path, root: &Path, error: &str, attempts: u32, refresh: bool) -> anyhow::Result<()> {
    let mut error = error.replace(['\n', '\r'], " ");
    if error.len() > MAX_ERROR {
        let mut end = MAX_ERROR;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        error.truncate(end);
        error.push('…');
    }
    let f = BuildFailure {
        error,
        at_unix_ms: now_ms(),
        attempts,
        root: root_name(root),
        refresh,
    };
    let name = if refresh { REFRESH_NAME } else { NAME };
    write_file(dir, name, &serde_json::to_vec(&f)?)
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
    if !persist::allowed() {
        return Ok(());
    }
    let path = dir.join(name);
    let tmp = format::tmp_path(&path);
    create_private(&tmp)?.write_all(bytes)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_up_to_an_hour_and_a_clock_step_back_ends_it() {
        let f = |attempts| BuildFailure {
            at_unix_ms: 1_000_000,
            attempts,
            ..Default::default()
        };
        assert_eq!(f(1).retry_at(), 1_030_000);
        assert_eq!(f(2).retry_at(), 1_060_000);
        assert_eq!(f(3).retry_at(), 1_120_000);
        assert_eq!(f(u32::MAX).retry_at(), 1_000_000 + MAX_MS);
        assert!(f(1).backing_off(1_029_999));
        assert!(!f(1).backing_off(1_030_000));
        assert!(!f(1).backing_off(999_999), "from the future");
    }

    fn scratch(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("greeg-failure-{tag}-{}", std::process::id()));
        let root = d.join("a");
        std::fs::create_dir_all(&root).unwrap();
        clear(&d);
        (d, root)
    }

    #[test]
    fn a_refresh_failure_is_marked_and_a_build_failure_is_not() {
        let (d, root) = scratch("refresh");
        begin(&d, &root).unwrap();
        fail(&d, &root, "boom").unwrap();
        assert!(!read(&d, &root).unwrap().refresh);
        clear_refresh(&d, &root);
        assert!(read(&d, &root).is_some(), "a build failure stays");
        clear(&d);
        fail_refresh(&d, &root, "denied").unwrap();
        assert!(read(&d, &root).is_none());
        assert!(read_refresh(&d, &root).unwrap().refresh);
        fail_refresh(&d, &root, "denied").unwrap();
        assert_eq!(read_refresh(&d, &root).unwrap().attempts, 2);
        clear_refresh(&d, &root);
        assert!(read_refresh(&d, &root).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_refresh_never_removes_or_replaces_a_builds_record() {
        let (d, root) = scratch("interleave");
        fail_refresh(&d, &root, "denied").unwrap();
        begin(&d, &root).unwrap();
        clear_refresh(&d, &root);
        assert_eq!(read(&d, &root).unwrap().error, UNFINISHED);
        assert!(read_refresh(&d, &root).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refresh_and_build_attempts_are_counted_apart() {
        let (d, root) = scratch("counts");
        begin(&d, &root).unwrap();
        fail(&d, &root, "boom").unwrap();
        begin(&d, &root).unwrap();
        fail(&d, &root, "boom").unwrap();
        fail_refresh(&d, &root, "denied").unwrap();
        fail_refresh(&d, &root, "denied").unwrap();
        begin(&d, &root).unwrap();
        assert_eq!(read(&d, &root).unwrap().attempts, 3);
        let r = read_refresh(&d, &root).unwrap();
        assert_eq!(r.attempts, 2);
        assert!(r.refresh);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_build_record_and_a_refresh_record_are_claimed_apart() {
        let (d, root) = scratch("claims");
        let build = BuildFailure {
            at_unix_ms: 5,
            attempts: 1,
            root: root_name(&root),
            ..Default::default()
        };
        let refresh = BuildFailure {
            refresh: true,
            ..build.clone()
        };
        assert!(claim_report(&d, &build));
        assert!(claim_report(&d, &refresh));
        assert!(!claim_report(&d, &build), "the refresh claim left it");
        assert!(!claim_report(&d, &refresh));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_build_success_clears_both_records_and_a_refresh_only_its_own() {
        let (d, root) = scratch("clear-both");
        begin(&d, &root).unwrap();
        fail_refresh(&d, &root, "denied").unwrap();
        claim_report(&d, &read(&d, &root).unwrap());
        claim_report(&d, &read_refresh(&d, &root).unwrap());
        clear_refresh(&d, &root);
        assert!(read(&d, &root).is_some(), "the build record stays");
        fail_refresh(&d, &root, "denied").unwrap();
        clear(&d);
        assert!(read(&d, &root).is_none());
        assert!(read_refresh(&d, &root).is_none());
        assert!(
            !std::fs::read_dir(&d)
                .unwrap()
                .flatten()
                .any(|e| { e.file_name().to_string_lossy().contains(".reported.") })
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_record_counts_failures_in_a_row_for_its_root_and_a_success_clears_it() {
        let d = std::env::temp_dir().join(format!("greeg-failure-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (root, other) = (d.join("a"), d.join("b"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        clear(&d);
        begin(&d, &root).unwrap();
        assert_eq!(read(&d, &root).unwrap().error, UNFINISHED);
        fail(&d, &root, "first\nline").unwrap();
        begin(&d, &root).unwrap();
        fail(&d, &root, &"x".repeat(2000)).unwrap();
        let f = read(&d, &root).unwrap();
        assert_eq!(f.attempts, 2);
        assert!(f.error.len() <= MAX_ERROR + '…'.len_utf8());
        assert!(read(&d, &other).is_none(), "another root's builds");
        assert!(claim_report(&d, &f));
        assert!(!claim_report(&d, &f), "told once");
        begin(&d, &root).unwrap();
        assert!(
            claim_report(&d, &read(&d, &root).unwrap()),
            "a newer record"
        );
        clear(&d);
        assert!(read(&d, &root).is_none());
        assert!(
            !std::fs::read_dir(&d)
                .unwrap()
                .flatten()
                .any(|e| { e.file_name().to_string_lossy().starts_with(REPORTED) })
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
