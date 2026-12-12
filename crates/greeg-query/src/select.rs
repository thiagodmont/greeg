//! Request selection: one query's positional paths, globs, types and
//! exclusion flags, compiled once and applied to indexed files the way the
//! walker applies them in a scan. Every index-backed answer (text search and
//! symbol verbs) admits files through it before counting or ranking.

use crate::Options;
use anyhow::Result;
use greeg_index::Index;
use greeg_index::rel::as_path;
use greeg_index::skipped::{DIR, IGNORED, UNKNOWN};
use greeg_lang::FileFlags;
use ignore::overrides::Override;
use ignore::types::Types;

/// What a request reaches among the entries the index skipped.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    No,
    /// A file to read from disk alongside the indexed candidates.
    File,
    /// A directory the walk would enter: only a scan covers it.
    Dir,
    /// A hidden directory a `--hidden` walk enters: walked from disk.
    HiddenDir,
}

pub(crate) struct Selection<'a> {
    o: &'a Options,
    /// Root-relative positional paths; empty selects the whole root.
    paths: Vec<Vec<u8>>,
    overrides: Option<Override>,
    exclude_files: Option<Override>,
    dir_excludes: Option<Override>,
    types: Option<Types>,
}

impl<'a> Selection<'a> {
    pub(crate) fn new(o: &'a Options, paths: Vec<Vec<u8>>) -> Result<Self> {
        let overrides = if o.globs.is_empty() {
            None
        } else {
            let mut ob = ignore::overrides::OverrideBuilder::new(&o.root);
            for g in &o.globs {
                ob.add(g)?;
            }
            Some(ob.build()?)
        };
        let exclude_files = crate::exclude_files_override(o)?;
        let dir_excludes = crate::dir_excludes(o)?;
        let types = if o.types.is_empty() && o.types_not.is_empty() {
            None
        } else {
            Some(crate::build_types(o)?)
        };
        Ok(Selection {
            o,
            paths,
            overrides,
            exclude_files,
            dir_excludes,
            types,
        })
    }

    pub(crate) fn paths(&self) -> &[Vec<u8>] {
        &self.paths
    }

    /// Can this request select files the index leaves out? `--hidden` and
    /// `--no-ignore` always can; a positive glob can select hidden and
    /// ignored entries, and a type hidden files.
    pub(crate) fn widens(&self) -> bool {
        self.o.hidden
            || self.o.no_ignore
            || !self.o.types.is_empty()
            || self
                .overrides
                .as_ref()
                .is_some_and(|ov| ov.num_whitelists() > 0)
    }

    /// Does the request reach a skipped entry (`greeg_index::skipped`)?
    /// ripgrep checks an override glob before ignore rules and hidden names,
    /// and a type after ignore rules but before hidden names.
    pub(crate) fn reaches(&self, rel: &[u8], bits: u8) -> Reach {
        if bits & UNKNOWN != 0 {
            // children not listed: whatever the request selects there
            let inside = |p: &Vec<u8>| {
                rel.is_empty()
                    || p.is_empty()
                    || p.starts_with(rel) && p.get(rel.len()) == Some(&b'/')
            };
            let overlaps =
                crate::indexed::path_allowed(rel, &self.paths) || self.paths.iter().any(inside);
            return if overlaps { Reach::Dir } else { Reach::No };
        }
        if bits & DIR != 0 {
            let walked = crate::indexed::path_allowed(rel, &self.paths)
                && self
                    .overrides
                    .as_ref()
                    .is_some_and(|ov| ov.matched(as_path(rel), true).is_whitelist());
            return if walked { Reach::Dir } else { Reach::No };
        }
        let by_glob = match self
            .overrides
            .as_ref()
            .map(|ov| ov.matched(as_path(rel), false))
        {
            Some(m) if m.is_ignore() => return Reach::No,
            Some(m) => m.is_whitelist(),
            None => false,
        };
        let by_type = bits & IGNORED == 0
            && self
                .types
                .as_ref()
                .is_some_and(|t| t.matched(as_path(rel), false).is_whitelist());
        if (by_glob || by_type) && self.selects(rel, crate::path_flags_of(rel)) {
            Reach::File
        } else {
            Reach::No
        }
    }

    /// The skipped files this request selects besides the indexed ones, or
    /// `None` when only a scan covers it: `--no-ignore`, `--hidden` unless
    /// `walk_hidden`, a skipped directory it would enter, or an index without
    /// the record (a background build then records it). With `walk_hidden`,
    /// a `--hidden` request also gets the hidden files the index skipped, the
    /// files under the hidden directories it skipped (walked as a scan walks
    /// them) and the tracked-only ignore files. `pending` holds changes found
    /// but not yet published.
    pub(crate) fn coverage(
        &self,
        idx: &Index,
        pending: Option<&greeg_index::fresh::Changes>,
        walk_hidden: bool,
    ) -> Option<Vec<Vec<u8>>> {
        if self.o.no_ignore || self.o.hidden && !walk_hidden {
            return None;
        }
        if !self.widens() {
            return Some(Vec::new());
        }
        let Some(mut sk) = idx.skipped() else {
            crate::indexed::spawn_build(&self.o.root, &idx.dir);
            return None;
        };
        if let Some(ch) = pending {
            sk.update(&ch.skipped);
        }
        let mut also = Vec::new();
        for (rel, bits) in sk.entries() {
            let reach = if self.o.hidden {
                self.reaches_hidden(&rel, bits)
            } else {
                self.reaches(&rel, bits)
            };
            match reach {
                Reach::No => {}
                Reach::File => also.push(rel),
                Reach::Dir => return None,
                Reach::HiddenDir => also.extend(self.walk_hidden_dir(&rel)?),
            }
        }
        if self.o.hidden {
            // ignore files are indexed tracked-only, never searched, and hidden
            also.extend(
                idx.tracked_files()
                    .filter(|(_, rel, _)| greeg_index::format::is_ignore_file(rel))
                    .map(|(_, rel, _)| rel.to_vec()),
            );
            also.sort_unstable();
            also.dedup();
        }
        Some(also)
    }

    /// `reaches` for a `--hidden` request: a hidden entry no ignore rule
    /// excluded is searched as a scan would search it.
    fn reaches_hidden(&self, rel: &[u8], bits: u8) -> Reach {
        if bits & (UNKNOWN | IGNORED) != 0 {
            return self.reaches(rel, bits);
        }
        if bits & DIR == 0 {
            // `admit` applies the paths, globs and types
            return Reach::File;
        }
        let excluded = self
            .overrides
            .as_ref()
            .is_some_and(|ov| ov.matched(as_path(rel), true).is_ignore());
        let inside = |p: &Vec<u8>| p.starts_with(rel) && p.get(rel.len()) == Some(&b'/');
        let wanted =
            crate::indexed::path_allowed(rel, &self.paths) || self.paths.iter().any(inside);
        if excluded || !wanted {
            Reach::No
        } else {
            Reach::HiddenDir
        }
    }

    /// The files under a skipped hidden directory, walked with the scan's
    /// own walker (ancestor ignore files, globs, types). `None` when a part
    /// of it cannot be read: a scan reports that.
    fn walk_hidden_dir(&self, rel: &[u8]) -> Option<Vec<Vec<u8>>> {
        let mut o = self.o.clone();
        o.paths = vec![o.root.join(as_path(rel))];
        let wb = crate::walk_builder(&o, 1, &crate::ScanBounds::default()).ok()?;
        let mut files = Vec::new();
        for e in wb.build() {
            let e = e.ok()?;
            if e.file_type().is_some_and(|t| t.is_file()) {
                files.push(greeg_index::rel::of(&o.root, e.path()));
            }
        }
        Some(files)
    }

    /// Whether the request selects `rel`: ripgrep precedence, where an
    /// override glob decides first (a whitelist wins over types) and ignore
    /// globs also apply to every ancestor directory, as the walker would
    /// prune them; then the exclusion flags.
    ///
    /// A named operand and its ancestors are never filtered, as the walker
    /// never filters a root; under `from_grep` the globs apply to them too,
    /// as grep's `--include`/`--exclude`/`--exclude-dir` do.
    pub(crate) fn selects(&self, rel: &[u8], flags: FileFlags) -> bool {
        let admitted = if self.paths.is_empty() {
            self.filters_pass(rel, None)
        } else {
            self.paths
                .iter()
                .filter(|p| crate::indexed::path_allowed(rel, std::slice::from_ref(p)))
                .any(|p| {
                    let root = (!p.is_empty() && p != b".").then_some(p.len());
                    self.filters_pass(rel, root)
                })
        };
        admitted && !crate::excluded_by_flags(self.o, flags)
    }

    /// The glob and type checks for `rel` below an operand of `root` bytes
    /// (`None`: the whole root). Components above the operand, and the
    /// operand itself, are exempt. Under `from_grep` the operand is checked as
    /// grep does: a named file against every glob, a named directory only
    /// against a directory-only glob (`--exclude-dir`); its parents never.
    /// Types never apply to an operand.
    fn filters_pass(&self, rel: &[u8], root: Option<usize>) -> bool {
        let from_grep = self.o.from_grep;
        // `--exclude-files` skips files only, never a directory of that name
        if (from_grep || root != Some(rel.len()))
            && let Some(ov) = &self.exclude_files
            && ov.matched(as_path(rel), false).is_ignore()
        {
            return false;
        }
        let mut decided = false;
        if let Some(ov) = &self.overrides {
            if from_grep || root != Some(rel.len()) {
                let m = ov.matched(as_path(rel), false);
                if m.is_ignore() {
                    return false;
                }
                decided = m.is_whitelist();
            }
            let mut end = 0;
            while let Some(k) = rel[end..].iter().position(|&b| b == b'/') {
                end += k;
                let dir = as_path(&rel[..end]);
                match root {
                    Some(n) if end < n => {}
                    Some(n) if end == n => {
                        if from_grep
                            && self
                                .dir_excludes
                                .as_ref()
                                .is_some_and(|d| d.matched(dir, true).is_ignore())
                        {
                            return false;
                        }
                    }
                    _ => {
                        if ov.matched(dir, true).is_ignore() {
                            return false;
                        }
                    }
                }
                end += 1;
            }
        }
        if !decided
            && root != Some(rel.len())
            && let Some(t) = &self.types
            && t.matched(as_path(rel), false).is_ignore()
        {
            return false;
        }
        true
    }

    /// A selected, searchable file's prior order: source 0, demoted 2,
    /// minified 3.
    pub(crate) fn admit(&self, rel: &[u8], flags: FileFlags) -> Option<u8> {
        if flags.has(FileFlags::BINARY) || !self.selects(rel, flags) {
            return None;
        }
        Some(if flags.has(FileFlags::MINIFIED) {
            3
        } else if flags.demoted() {
            2
        } else {
            0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unlisted_directory_needs_the_scan_where_the_request_reaches_it() {
        let o = Options {
            globs: vec!["*.rs".into()],
            ..Default::default()
        };
        let whole = Selection::new(&o, Vec::new()).unwrap();
        assert_eq!(whole.reaches(b"src", UNKNOWN), Reach::Dir);
        let docs = Selection::new(&o, vec![b"docs".to_vec()]).unwrap();
        assert_eq!(docs.reaches(b"src", UNKNOWN), Reach::No);
        assert_eq!(docs.reaches(b"", UNKNOWN), Reach::Dir);
        assert_eq!(docs.reaches(b"docs/a", UNKNOWN), Reach::Dir);
    }

    fn selects_with(o: &Options, paths: &[&[u8]], rel: &[u8]) -> bool {
        let sel = Selection::new(o, paths.iter().map(|p| p.to_vec()).collect()).unwrap();
        sel.selects(rel, FileFlags::default())
    }

    #[test]
    fn a_glob_does_not_apply_to_a_named_directory_but_applies_below_it() {
        let o = Options {
            globs: vec!["!src/".into()],
            ..Default::default()
        };
        assert!(selects_with(&o, &[b"src"], b"src/a.rs"));
        let o = Options {
            globs: vec!["!x/".into()],
            ..Default::default()
        };
        assert!(!selects_with(&o, &[b"src"], b"src/x/a.rs"));
    }

    #[test]
    fn a_glob_or_type_does_not_apply_to_a_named_file() {
        let o = Options {
            globs: vec!["*.rs".into()],
            ..Default::default()
        };
        assert!(selects_with(&o, &[b"Cargo.toml"], b"Cargo.toml"));
        assert!(!selects_with(&o, &[b"src"], b"src/b.py"));
        let o = Options {
            types: vec!["py".into()],
            ..Default::default()
        };
        assert!(selects_with(&o, &[b"src/a.rs"], b"src/a.rs"));
    }

    #[test]
    fn from_grep_applies_the_globs_to_named_paths() {
        let o = Options {
            globs: vec!["*.rs".into()],
            from_grep: true,
            ..Default::default()
        };
        assert!(!selects_with(&o, &[b"src/b.py"], b"src/b.py"));
        let o = Options {
            globs: vec!["!src/".into()],
            from_grep: true,
            ..Default::default()
        };
        assert!(!selects_with(&o, &[b"src"], b"src/a.rs"));
    }

    #[test]
    fn from_grep_exclude_dir_ignores_the_parents_of_a_named_file() {
        let o = Options {
            globs: vec!["!py/".into()],
            from_grep: true,
            ..Default::default()
        };
        assert!(selects_with(&o, &[b"py/b.py"], b"py/b.py"));
    }

    #[test]
    fn from_grep_exclude_glob_does_not_apply_to_a_named_directory() {
        let o = Options {
            globs: vec!["!*.d".into()],
            from_grep: true,
            ..Default::default()
        };
        assert!(selects_with(&o, &[b"conf.d"], b"conf.d/x.txt"));
    }
}
