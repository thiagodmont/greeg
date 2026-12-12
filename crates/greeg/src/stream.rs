//! `--budget 0` written as it is found: each matched file is shaped and
//! written once the files before it are. A file hands its matches over in
//! parts of at most 1,024 match records while it is searched, so memory is
//! bounded by the files in flight, each holding at most 1,024 match records
//! plus its source bytes, and not by how many matches are printed.

use crate::{
    Common, Fmt, RgFile, RgPrinted, json_native, render_footer, render_parity_file, rg_json_part,
    rg_json_summary, stats, verbs_out,
};
use anyhow::Result;
use greeg_query::outcome::Outcome;
use greeg_query::session::Session;
use greeg_query::shape;
use greeg_query::{FileResult, MatchingPolicy, Mode, Options, Part, Rung, ScanResult, Source};
use std::collections::HashSet;
use std::io::{BufWriter, Write};
use std::time::Instant;

/// A split file's source, read by one part and handed to the next, so the
/// file is read at most once while it is written.
#[derive(Default)]
struct Carried(Option<Source>);

impl Carried {
    /// Gives a later part the source an earlier part read.
    fn lend(&mut self, fr: &mut FileResult, part: &Part) {
        if !part.first && fr.src.is_none() {
            fr.src = self.0.take();
        }
    }

    /// Takes the source back from a part that is not its file's last.
    fn keep(&mut self, fr: &mut FileResult, part: &Part) {
        self.0 = if part.last { None } else { fr.src.take() };
    }
}

/// An unbudgeted content answer streams: every match, in path order, with
/// nothing that needs the whole answer before its first byte.
pub(crate) fn applies(c: &Common, o: &Options) -> bool {
    o.budget == 0
        && o.mode == Mode::Content
        && o.max_bytes == 0
        && !c.explain
        && o.matching == MatchingPolicy::Exact
}

#[derive(Clone, Copy)]
enum Format {
    Text,
    Rg,
    Native,
}

/// What the files written so far add up to.
#[derive(Default)]
struct Written {
    files: usize,
    hits: usize,
    /// Each file's shaped estimate, footer included, and how many there were.
    est: usize,
    shaped: usize,
    first_file: bool,
    rg: RgPrinted,
    /// The file being written, across its parts.
    rg_file: RgFile,
    last_line: u32,
    /// For the session: the first files shown, context ranges, new files.
    keys: Vec<String>,
    ranges: Vec<(String, u32, u32, u64)>,
    new_files: usize,
}

pub(crate) fn run(
    c: &Common,
    o: &Options,
    fmt: Fmt,
    session: Option<&Session>,
    t0: Instant,
) -> Result<()> {
    greeg_index::commit::stream();
    let format = if !c.json() {
        Format::Text
    } else if c.json_rg() {
        Format::Rg
    } else {
        Format::Native
    };
    // only a native `begin` shows a split file's count before its lines
    let counted;
    let o = if let Format::Native = format {
        counted = Options {
            count_parts: true,
            ..o.clone()
        };
        &counted
    } else {
        o
    };
    let repeats = session.map_or(0, |s| s.repeats(o));
    let seen: Option<HashSet<&str>> = session.filter(|_| repeats >= 2).map(|s| s.seen_files());
    let stdout = std::io::stdout();
    let mut w = BufWriter::with_capacity(64 * 1024, stats::Tee(stdout.lock()));
    if let Format::Native = format {
        json_native::header(&mut w, "search")?;
    }
    let mut done = Written {
        first_file: true,
        ..Default::default()
    };
    // one result, reused: each file is shaped alone
    let mut one = ScanResult {
        opts: o.clone(),
        files: Vec::with_capacity(1),
        stats: Default::default(),
        rung: Rung::Exact,
        ignored_only: None,
        ignored_partial: false,
        related_index: Vec::new(),
    };
    let mut carried = Carried::default();
    let mut sink = |mut fr: FileResult, part: Part| -> Result<()> {
        carried.lend(&mut fr, &part);
        one.files.clear();
        one.files.push(fr);
        let rep = shape::shape(&mut one);
        if o.precise {
            greeg_query::precise::apply(&mut one, &rep);
        }
        done.shaped += 1;
        // a split file's header is charged with its first part only
        let repeated: usize = if part.first {
            0
        } else {
            rep.files
                .iter()
                .map(|sf| shape::header_cost(&one, sf.file))
                .sum()
        };
        done.est += rep.footer.est_tokens.saturating_sub(repeated);
        done.files += if part.first { rep.files.len() } else { 0 };
        done.hits += rep.footer.hits_shown;
        for sf in &rep.files {
            let f = &one.files[sf.file];
            match format {
                Format::Text => render_parity_file(
                    &mut w,
                    f,
                    sf,
                    &part,
                    fmt,
                    &mut done.first_file,
                    &mut done.last_line,
                )?,
                Format::Rg => {
                    rg_json_part(&mut w, &one, sf, &part, &mut done.rg_file, &mut done.rg)?
                }
                Format::Native => json_native::search_part(
                    &mut w,
                    &one,
                    rep.layout,
                    sf,
                    &part,
                    &mut done.last_line,
                )?,
            }
            if session.is_some() {
                let key = greeg_index::rel::key(&f.rel).into_owned();
                if part.first && seen.as_ref().is_some_and(|s| !s.contains(key.as_str())) {
                    done.new_files += 1;
                }
                for sh in &sf.hits {
                    if let Some((first, lines)) = sh.context.as_ref().filter(|(_, l)| !l.is_empty())
                        && done.ranges.len() < 128
                    {
                        let last = first + lines.len() as u32 - 1;
                        done.ranges.push((key.clone(), *first, last, f.mtime));
                    }
                }
                if done.keys.len() < 64 && done.keys.last() != Some(&key) {
                    done.keys.push(key);
                }
            }
        }
        carried.keep(&mut one.files[0], &part);
        Ok(())
    };
    let mut result = greeg_query::scan_streamed_exact(o, &mut sink)?;
    let t_scan = t0.elapsed();
    // the counts come from the scan; what was shown, from the files written
    let mut report = shape::shape(&mut result);
    let base = report.footer.est_tokens;
    report.footer.est_tokens = base + (done.est - done.shaped * base);
    report.footer.files_shown = done.files;
    report.footer.hits_shown = done.hits;
    if let Some(s) = session {
        s.loop_hint_counted(o, repeats, done.new_files, &mut report);
    }
    let mut err = Vec::new();
    match format {
        Format::Text => render_footer(
            &mut err,
            &result,
            &report,
            report.footer.est_tokens,
            fmt,
            false,
        )?,
        Format::Rg => rg_json_summary(&mut w, &result.stats, &done.rg)?,
        Format::Native => json_native::search_footer(&mut w, &result, &report)?,
    }
    w.flush()?;
    drop(w);
    if !err.is_empty() {
        std::io::stderr().write_all(&err)?;
        stats::observe(&err);
    }
    if let Some(s) = session {
        s.record_parts(o, result.stats.total_hits, done.keys, done.ranges);
    }
    if c.stats {
        let s = &result.stats;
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
                "greeg: fresh {} {:.1} ms ({} changed) · plan {}",
                s.fresh_method, s.fresh_ms, s.fresh_changed, s.plan
            );
        }
        eprintln!(
            "greeg: streamed {:.1} ms · total {:.1} ms · cpu: read {:.1} search {:.1} classify {:.1} ms",
            t_scan.as_secs_f64() * 1e3,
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
            shape_ms: None,
            source: Some(result.stats.source.to_string()),
            hits: Some(result.stats.total_hits),
            files: Some(result.stats.files_matched),
            exit: 0,
        },
        &Outcome::of_answer(&result, &report.footer),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_split_file_is_read_once_while_it_is_written() {
        let root = std::env::temp_dir().join(format!("greeg-stream-carry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let big = root.join("big.txt");
        fs::write(&big, "x\n".repeat(5000)).unwrap();
        let o = Options {
            pattern: "x".into(),
            root: root.clone(),
            paths: vec![root.clone()],
            use_index: false,
            budget: 0,
            context: Some(1),
            ..Default::default()
        };
        let mut one = ScanResult {
            opts: o.clone(),
            files: Vec::with_capacity(1),
            stats: Default::default(),
            rung: Rung::Exact,
            ignored_only: None,
            ignored_partial: false,
            related_index: Vec::new(),
        };
        let mut carried = Carried::default();
        let (mut parts, mut with_context) = (0usize, true);
        greeg_query::scan_streamed_exact(&o, &mut |mut fr, part| {
            carried.lend(&mut fr, &part);
            one.files.clear();
            one.files.push(fr);
            let rep = shape::shape(&mut one);
            if part.first {
                fs::remove_file(&big).unwrap();
            }
            parts += 1;
            with_context &= rep
                .files
                .iter()
                .all(|sf| sf.hits.iter().all(|sh| sh.context.is_some()));
            carried.keep(&mut one.files[0], &part);
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&root);
        assert!(parts > 1);
        assert!(with_context);
    }
}
