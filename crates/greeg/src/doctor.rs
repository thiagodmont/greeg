//! `greeg doctor`: index health, freshness mode, language coverage, disk use, installed skill state.
//! `greeg lang check DIR`: validate runtime-loaded languages and measure coverage.

use crate::{Common, fmt_n, fmt_size};
use anyhow::Result;
use greeg_lang::{FileFlags, Lang, extra, sym};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

fn ago(unix_ms: u64) -> String {
    let now = greeg_index::now_ms();
    if unix_ms == 0 || now < unix_ms {
        return "never".into();
    }
    let s = (now - unix_ms) / 1000;
    if s < 60 {
        format!("{s} s ago")
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else if s < 86400 {
        format!("{} h ago", s / 3600)
    } else {
        format!("{} d ago", s / 86400)
    }
}

pub fn run(c: &Common) -> Result<()> {
    // the whole report, written once the index is closed
    let mut w: Vec<u8> = Vec::new();
    let root = c.root.clone().unwrap_or_else(|| PathBuf::from("."));
    let exe = std::env::current_exe().ok();
    let exe_size = exe
        .as_ref()
        .and_then(|e| std::fs::metadata(e).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    writeln!(
        w,
        "greeg {}  {} ({})",
        env!("CARGO_PKG_VERSION"),
        exe.as_ref()
            .map(|e| e.display().to_string())
            .unwrap_or_default(),
        fmt_size(exe_size)
    )?;
    let canon = std::fs::canonicalize(&root).unwrap_or(root.clone());
    writeln!(w, "root      {}", canon.display())?;
    let mut advice: Vec<String> = Vec::new();
    let dir = match greeg_index::index_dir(&root, c.index_dir.as_deref()) {
        Ok(dir) => dir,
        Err(e)
            if e.chain()
                .any(|c| c.to_string() == greeg_index::NO_CACHE_DIR) =>
        {
            writeln!(
                w,
                "index     no cache directory could be derived because HOME is unset or empty; searches scan"
            )?;
            write_extra(&mut w)?;
            write_skills(&mut w, &mut advice)?;
            write_advice(&mut w, &advice)?;
            let mut out = crate::stats::Tee(std::io::stdout().lock());
            out.write_all(&w)?;
            out.flush()?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let building = greeg_index::lock::marker_held(&dir, greeg_index::lock::Work::Build);
    let manifest = greeg_index::read_manifest(&dir);
    match &manifest {
        None => {
            writeln!(
                w,
                "index     none at {}{}",
                dir.display(),
                if building { " (build in progress)" } else { "" }
            )?;
            if !building && greeg_index::failure::read(&dir, &root).is_none() {
                advice.push("no index yet: the first query builds it in the background, or run `greeg index` now".into());
            }
        }
        Some(m) => {
            use greeg_index::format::{
                COMP_FILES, COMP_GRAMS, COMP_GRAPH, COMP_SPANS, COMP_SYMBOLS, COMP_WORDS,
            };
            let g = m.generation;
            let len = |name: String| std::fs::metadata(dir.join(name)).map_or(0, |md| md.len());
            let sz = |comp: u8| m.component(comp).map_or(0, |(name, _)| len(name));
            let (fb, gb, wb, sb, pb, grb) = (
                sz(COMP_FILES),
                sz(COMP_GRAMS),
                sz(COMP_WORDS),
                sz(COMP_SYMBOLS),
                sz(COMP_SPANS),
                sz(COMP_GRAPH),
            );
            let deltas: u64 = (1..=m.deltas).map(|n| len(m.delta(n))).sum();
            let total = fb + gb + wb + sb + pb + grb + deltas;
            writeln!(
                w,
                "index     {}  generation {}  format {}  built {} in {:.1} s{}{}",
                dir.display(),
                g,
                m.format,
                ago(m.built_unix_ms),
                m.build_ms / 1e3,
                if m.peak_rss > 0 {
                    format!(", peak RSS {}", fmt_size(m.peak_rss))
                } else {
                    String::new()
                },
                if building {
                    "  (rebuild in progress)"
                } else {
                    ""
                }
            )?;
            writeln!(
                w,
                "          phase 1 {} grams {}, words {} · phase 2 {} symbols {}, spans {}, graph {} · files {} · deltas {} · total {} ({:.2}× of {} source)",
                if m.phase1 { "✓" } else { "✗" },
                fmt_size(gb),
                fmt_size(wb),
                if m.phase2 {
                    "✓"
                } else {
                    "✗ (symbols pending)"
                },
                fmt_size(sb),
                fmt_size(pb),
                fmt_size(grb),
                fmt_size(fb),
                fmt_size(deltas),
                fmt_size(total),
                total as f64 / m.source_bytes.max(1) as f64,
                fmt_size(m.source_bytes)
            )?;
            writeln!(
                w,
                "          {} files · {} symbols · {} import edges · {} regex fallbacks · {} delta segments · {} tombstones · verified {}",
                fmt_n(m.files as usize),
                fmt_n(m.symbols as usize),
                fmt_n(m.edges as usize),
                fmt_n(m.parse_fallbacks as usize),
                m.deltas,
                m.tombstones,
                ago(m.verified_unix_ms)
            )?;
            if m.stamp_mode == greeg_index::STAMP_NO_INO {
                writeln!(
                    w,
                    "          freshness ignores inode numbers: this file system does not keep them, so an atomic replace that keeps size, mtime and ctime goes unseen"
                )?;
            }
            if m.deltas >= 12 {
                advice.push(format!("{} delta segments: a rebuild will be triggered at 16; `greeg index` compacts now", m.deltas));
            }
            if greeg_index::now_ms().saturating_sub(m.built_unix_ms) > 7 * 86400 * 1000
                && m.deltas > 0
            {
                advice.push("index is older than a week with deltas applied; `greeg index` rebuilds it with fresh PageRank (deltas keep edges but never recompute ranks)".into());
            }
            if m.phase1_only {
                advice.push("built with `--phase1` (grams only): `map` and `find` need the symbols `greeg index` adds".into());
            } else if !m.phase2 && !building {
                advice.push("phase 2 (symbols) never completed: the next query finishes it in the background (unless --no-persist, or a failed build backs off), or run `greeg index` now".into());
            }
            // freshness mode
            let fs_id = greeg_fsevents_id();
            let mode = if cfg!(target_os = "macos") && m.files >= 8000 && fs_id != 0 {
                "fsevents"
            } else {
                "stat"
            };
            writeln!(
                w,
                "freshness auto → {} ({} files{}; last check {})",
                mode,
                fmt_n(m.files as usize),
                if cfg!(target_os = "macos") {
                    if fs_id != 0 {
                        ", FSEvents available"
                    } else {
                        ", FSEvents unavailable"
                    }
                } else {
                    ""
                },
                ago(m.verified_unix_ms)
            )?;
            // languages from the file table
            if !c.no_index
                && let Ok(idx) = greeg_index::Index::open(&dir)
            {
                let mut per: BTreeMap<String, (usize, usize, bool)> = BTreeMap::new();
                for (_, rel, rec) in idx.live_files() {
                    let l = Lang::from_path(greeg_index::rel::as_path(rel));
                    let e = per
                        .entry(l.name().to_string())
                        .or_insert((0, 0, l.has_grammar()));
                    e.0 += 1;
                    if FileFlags(rec.flags).has(FileFlags::PARSE_ERRORS) {
                        e.1 += 1;
                    }
                }
                let mut v: Vec<_> = per.into_iter().collect();
                v.sort_by_key(|x| std::cmp::Reverse(x.1.0));
                let parts: Vec<String> = v
                    .iter()
                    .map(|(n, (files, errs, gram))| {
                        format!(
                            "{} {}{}",
                            n,
                            fmt_n(*files),
                            if *gram {
                                if *errs > 0 {
                                    format!(" (grammar ✓, {} fallbacks)", fmt_n(*errs))
                                } else {
                                    " (grammar ✓)".into()
                                }
                            } else {
                                String::new()
                            }
                        )
                    })
                    .collect();
                writeln!(w, "languages {}", parts.join(" · "))?;
            }
        }
    }
    if let Some(f) = greeg_index::failure::read_refresh(&dir, &root) {
        let now = greeg_index::now_ms();
        let next = if f.backing_off(now) {
            format!("in {} s", (f.retry_at() - now).div_ceil(1000))
        } else {
            "on the next query".into()
        };
        writeln!(
            w,
            "refresh   failed {} time(s) in a row, last {}: {}; background refreshes resume {next}",
            f.attempts,
            ago(f.at_unix_ms),
            f.error
        )?;
        advice.push(
            "the background refresh cannot publish changes: fix the cause (often a directory that cannot be written), then run `greeg index`"
                .into(),
        );
    }
    match greeg_index::failure::read(&dir, &root) {
        // while a build runs, the record is that build's
        Some(f) if building && f.attempts > 1 => writeln!(
            w,
            "build     running, after {} failed in a row",
            f.attempts - 1
        )?,
        Some(f) if !building => {
            let now = greeg_index::now_ms();
            let next = if f.backing_off(now) {
                format!("in {} s", (f.retry_at() - now).div_ceil(1000))
            } else {
                "on the next query".into()
            };
            writeln!(
                w,
                "build     failed {} time(s) in a row, last {}: {}; background builds resume {next}",
                f.attempts,
                ago(f.at_unix_ms),
                f.error
            )?;
            advice.push(
                "the background build fails: fix its cause, then run `greeg index` to build now"
                    .into(),
            );
        }
        _ => {}
    }
    // the index directory and its current generation: nothing is published
    // when either cannot be written
    if dir.is_dir() {
        let generation = manifest
            .as_ref()
            .map(|m| dir.join(greeg_index::snapshot::gen_dir(m.epoch)))
            .filter(|g| g.is_dir());
        let refused = std::iter::once(dir.clone())
            .chain(generation)
            .find_map(|d| greeg_index::writable(&d).err().map(|e| (d, e)));
        match refused {
            None => writeln!(w, "write     the index directory can be written")?,
            Some((d, e)) => {
                writeln!(
                    w,
                    "write     the index directory {} cannot be written ({e}); searches answer changed files from a scan",
                    d.display()
                )?;
                advice.push(format!(
                    "the index directory cannot be written: fix the permissions of {}, or point --index-dir at a directory you can write",
                    d.display()
                ));
            }
        }
    }
    write_extra(&mut w)?;
    // sessions
    let sdir = greeg_index::repo_of(&dir).join("session");
    let (n, bytes) = std::fs::read_dir(&sdir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .fold((0usize, 0u64), |(n, b), m| (n + 1, b + m.len()))
        })
        .unwrap_or((0, 0));
    writeln!(
        w,
        "sessions  {} files ({}) in {}",
        n,
        fmt_size(bytes),
        sdir.display()
    )?;
    write_skills(&mut w, &mut advice)?;
    if let Some(m) = &manifest
        && m.files == 0
    {
        advice.push("the index has no files: is --root right, or is everything gitignored?".into());
    }
    write_advice(&mut w, &advice)?;
    let mut out = crate::stats::Tee(std::io::stdout().lock());
    out.write_all(&w)?;
    out.flush()?;
    Ok(())
}

/// The `skill` line, with advice for a skill another version wrote; nothing
/// when no skill is installed.
fn write_skills(w: &mut impl Write, advice: &mut Vec<String>) -> Result<()> {
    let skills = crate::hook::skill_states();
    if !skills.is_empty() {
        use crate::hook_skill::State;
        let parts: Vec<String> = skills
            .iter()
            .map(|(agent, state)| {
                let state = match state {
                    Some(State::Current) => "current",
                    Some(State::Outdated) => "outdated",
                    Some(State::Edited) => "edited (left as it is)",
                    Some(State::Missing) => "none",
                    None => "unreadable (a regular UTF-8 file is required)",
                };
                format!("{agent} {state}")
            })
            .collect();
        writeln!(w, "skill     {}", parts.join(" · "))?;
        for (agent, state) in &skills {
            if *state == Some(State::Outdated) {
                advice.push(format!(
                    "the {agent} skill is from another greeg version: run `greeg hook {agent}` to update it"
                ));
            }
        }
    }
    Ok(())
}

fn write_advice(w: &mut impl Write, advice: &[String]) -> Result<()> {
    for a in advice {
        writeln!(w, "advice    {a}")?;
    }
    Ok(())
}

/// The `extra` line: the registered languages, or why there are none.
fn write_extra(w: &mut impl Write) -> Result<()> {
    let reg = extra::registry();
    if reg.is_empty() {
        writeln!(
            w,
            "extra     none ({})",
            extra::lang_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|why| why)
        )?;
    } else {
        let parts: Vec<String> = reg
            .iter()
            .enumerate()
            .map(|(i, l)| {
                format!(
                    "{} [{}] {}",
                    l.name,
                    l.extensions.join(","),
                    if sym::extra_ready(i as u8) {
                        "grammar ✓ query ✓"
                    } else {
                        "✗ (grammar or tags.scm unusable; run `greeg lang check`)"
                    }
                )
            })
            .collect();
        writeln!(w, "extra     {}", parts.join(" · "))?;
    }
    Ok(())
}

fn greeg_fsevents_id() -> u64 {
    #[cfg(target_os = "macos")]
    {
        greeg_fsevents::current_id()
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

/// `greeg lang check DIR`
pub fn lang_check(dir: &Path) -> Result<()> {
    let stdout = std::io::stdout();
    let mut w = stdout.lock();
    let reg = extra::registry();
    writeln!(
        w,
        "language dir: {}",
        extra::lang_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|why| why)
    )?;
    if reg.is_empty() {
        writeln!(
            w,
            "no extra languages registered (each needs a subdirectory with spec.toml, grammar.so|dylib and tags.scm)"
        )?;
        return Ok(());
    }
    for (i, l) in reg.iter().enumerate() {
        let ready = sym::extra_ready(i as u8);
        writeln!(
            w,
            "\n{}  extensions [{}]  symbol {}  dir {}  {}",
            l.name,
            l.extensions.join(","),
            l.symbol,
            l.dir.display(),
            if ready {
                "grammar ✓ query ✓"
            } else {
                "✗ grammar or tags.scm unusable"
            }
        )?;
        if !ready {
            continue;
        }
        let lang = Lang::Extra(i as u8);
        let mut files = 0usize;
        let mut fallbacks = 0usize;
        let mut errors = 0usize;
        let mut kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut noncode = 0usize;
        let mut imports = 0usize;
        let mut bytes = 0u64;
        let t0 = std::time::Instant::now();
        for e in ignore::WalkBuilder::new(dir).hidden(true).build().flatten() {
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false)
                || Lang::from_path(e.path()) != lang
            {
                continue;
            }
            let Ok(src) = std::fs::read(e.path()) else {
                continue;
            };
            if src.len() > 4 << 20 || src[..src.len().min(8192)].contains(&0) {
                continue;
            }
            files += 1;
            bytes += src.len() as u64;
            let ex = sym::extract(lang, false, &src);
            if !ex.tree_sitter {
                fallbacks += 1;
            }
            if ex.parse_errors {
                errors += 1;
            }
            for s in &ex.symbols {
                *kinds.entry(s.kind.name()).or_default() += 1;
            }
            noncode += ex.noncode.len();
            imports += ex.imports.len();
            if files >= 5000 {
                break;
            }
        }
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        if files == 0 {
            writeln!(w, "  no {} files under {}", l.name, dir.display())?;
            continue;
        }
        let ks: Vec<String> = kinds
            .iter()
            .map(|(k, n)| format!("{k} {}", fmt_n(*n)))
            .collect();
        writeln!(
            w,
            "  {} files, {} · {:.0} ms ({:.1} MB/s) · parse errors {} · fallbacks {} · noncode spans {} · imports {}",
            fmt_n(files),
            fmt_size(bytes),
            ms,
            bytes as f64 / 1e6 / (ms / 1e3).max(1e-9),
            errors,
            fallbacks,
            fmt_n(noncode),
            fmt_n(imports)
        )?;
        writeln!(
            w,
            "  symbols: {}",
            if ks.is_empty() {
                "none (check the @def.* captures in tags.scm)".to_string()
            } else {
                ks.join(", ")
            }
        )?;
    }
    Ok(())
}
