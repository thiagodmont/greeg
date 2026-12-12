//! Reproduced defects. Each test asserts the intended behavior; an open
//! defect's test is ignored, and CI fails when an ignored test here starts
//! passing, so a fix must remove its `#[ignore]`. Fixed ones stay as
//! regressions.
//!
//! List them with `cargo test --test known_gaps -- --ignored`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_greeg");
static N: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    index: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn w(p: &Path, body: impl AsRef<[u8]>) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

impl Fixture {
    /// A directory this fixture creates itself, so `Drop` never removes one
    /// left behind by another run.
    fn allocate_base() -> PathBuf {
        loop {
            let base = std::env::temp_dir().join(format!(
                "greeg-gaps-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&base) {
                Ok(()) => return base,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create fixture: {e}"),
            }
        }
    }

    fn new(files: &[(&str, &str)]) -> Self {
        let base = Self::allocate_base();
        let root = base.join("tree");
        let index = base.join("index");
        fs::create_dir_all(root.join(".git/info")).unwrap();
        for (name, body) in files {
            w(&root.join(name), body);
        }
        Fixture { base, root, index }
    }

    /// Enough untouched files that one edit stays below the rebuild
    /// threshold and exercises the incremental path.
    fn with_filler(files: &[(&str, &str)]) -> Self {
        let f = Fixture::new(files);
        for i in 0..100 {
            w(
                &f.root.join(format!("filler/f{i:03}.txt")),
                format!("filler {i}\n"),
            );
        }
        f
    }

    fn command(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("GREEG_CONFIG_DIR", "/dev/null/greeg-config")
            .env_remove("GREEG_BUDGET");
        c.current_dir(&self.root)
            .env("HOME", self.base.join("home"))
            .env("XDG_CACHE_HOME", self.base.join("cache"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("GREEG_STATS", "0")
            .env("GREEG_INDEX_DIR", &self.index)
            .env_remove("GREEG_SESSION")
            .env_remove("RIPGREP_CONFIG_PATH");
        c
    }

    /// This layout's index files, inside the chosen index directory.
    fn layout(&self) -> PathBuf {
        greeg_index::format_dir(&self.index)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .args(["--no-session", "--index-dir"])
            .arg(&self.index)
            .output()
            .expect("run greeg")
    }

    fn scan(&self, args: &[&str]) -> Output {
        let mut a = args.to_vec();
        a.push("--no-index");
        self.run(&a)
    }

    fn indexed(&self) -> &Self {
        let o = self
            .command()
            .args(["index", "--quiet", "--index-dir"])
            .arg(&self.index)
            .output()
            .expect("build index");
        assert!(o.status.success(), "index: {o:?}");
        self
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Paths from a `def` answer, in order.
fn def_paths(o: &Output) -> Vec<String> {
    stdout(o)
        .lines()
        .skip(1)
        .take_while(|l| !l.starts_with("next:"))
        .filter(|l| !l.starts_with(' '))
        .map(|l| l.split("  ").next().unwrap().to_string())
        .collect()
}

#[test]
fn indexed_definitions_honor_request_filters() {
    let f = Fixture::new(&[
        ("src/lib.rs", "pub fn needle() {}\n"),
        ("src/lib.py", "def needle():\n    pass\n"),
        ("tests/test.rs", "pub fn needle() {}\n"),
    ]);
    f.indexed();
    for (flags, want) in [
        (vec!["--no-tests"], vec!["src/lib.py", "src/lib.rs"]),
        (vec!["-t", "py"], vec!["src/lib.py"]),
        (vec!["-g", "src/lib.py"], vec!["src/lib.py"]),
    ] {
        let mut args = vec!["def", "needle", "--budget", "0"];
        args.extend(&flags);
        let mut indexed = def_paths(&f.run(&args));
        let mut scanned = def_paths(&f.scan(&args));
        indexed.sort();
        scanned.sort();
        assert_eq!(scanned, want, "scan {flags:?}");
        assert_eq!(indexed, want, "index {flags:?}");
    }
}

#[test]
fn indexed_implementors_and_map_honor_request_filters() {
    let f = Fixture::new(&[
        (
            "src/lib.rs",
            "pub trait Shape {}\npub struct A;\nimpl Shape for A {}\n",
        ),
        ("src/b.rs", "pub struct B;\nimpl crate::Shape for B {}\n"),
        ("tests/t.rs", "pub struct T;\nimpl Shape for T {}\n"),
    ]);
    f.indexed();
    for (flags, want) in [
        (vec!["--no-tests"], vec!["src/b.rs", "src/lib.rs"]),
        (vec!["-g", "!src/b.rs"], vec!["src/lib.rs", "tests/t.rs"]),
    ] {
        let mut args = vec!["impls", "Shape", "--json=greeg"];
        args.extend(&flags);
        let out = stdout(&f.run(&args));
        let mut got: Vec<&str> = want.iter().copied().filter(|w| out.contains(w)).collect();
        got.sort();
        assert_eq!(got, want, "impls {flags:?}: {out}");
        let excluded = ["src/b.rs", "src/lib.rs", "tests/t.rs"]
            .into_iter()
            .find(|p| !want.contains(p))
            .unwrap();
        assert!(!out.contains(excluded), "impls {flags:?}: {out}");

        let mut args = vec!["map", "--json=greeg"];
        args.extend(&flags);
        let out = stdout(&f.run(&args));
        assert!(!out.contains(excluded), "map {flags:?}: {out}");
        assert!(want.iter().all(|w| out.contains(w)), "map {flags:?}: {out}");
    }
}

#[test]
fn kind_filters_apply_before_the_retained_hit_cap() {
    let late = format!("{}fn late() {{ marker(); }}\n", "// marker\n".repeat(70));
    let f = Fixture::new(&[("src/late.rs", &late)]);
    f.indexed();
    let args = ["marker", "--kind", "call", "-l"];
    for o in [f.run(&args), f.scan(&args)] {
        assert_eq!(
            (o.status.code(), stdout(&o)),
            (Some(0), "src/late.rs\n".into())
        );
    }
    // ranked output finds it too, rather than blaming ignore rules
    let ranked = f.run(&["marker", "--kind", "call"]);
    assert_eq!(ranked.status.code(), Some(0), "{ranked:?}");
    assert!(!stdout(&ranked).contains("--no-ignore"), "{ranked:?}");
}

#[test]
fn a_call_after_a_same_line_comment_is_found() {
    let f = Fixture::new(&[("b.rs", "fn f() { /* target */ target(); }\n")]);
    f.indexed();
    let args = ["target", "--kind", "call", "--budget", "0"];
    for o in [f.run(&args), f.scan(&args)] {
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        assert!(stdout(&o).contains("b.rs:1:"), "{o:?}");
    }
}

#[test]
fn spans_are_never_cut_from_bytes_they_do_not_describe() {
    let f = Fixture::new(&[(
        "a.rs",
        "fn other() {}\n\n/// Doc.\npub fn target(a: u32) -> u32 {\n    a + 1\n}\npub trait Shape {}\nstruct S;\nimpl Shape for S {}\n",
    )]);
    f.indexed();
    // the index is not told: `--fresh none` answers from its spans
    w(
        &f.root.join("a.rs"),
        "// two new\n// lines\nfn other() {}\n\n/// Doc.\npub fn target(a: u32) -> u32 {\n    a + 2\n}\npub trait Shape {}\nstruct S;\nimpl Shape for S {}\n",
    );
    let def = f.run(&["def", "target", "--mode", "block", "--fresh", "none"]);
    let out = stdout(&def);
    assert!(
        out.contains("  6 fn  pub fn target(a: u32) -> u32 {"),
        "{out}"
    );
    assert!(out.contains("  7      a + 2"), "{out}");
    let impls = stdout(&f.run(&["impls", "Shape", "--fresh", "none"]));
    assert!(impls.contains("11"), "the impl is on line 11 now: {impls}");
    assert!(!impls.contains("pub trait Shape"), "{impls}");
    // its doc comes from the index's comment spans: none, rather than another line
    assert!(!out.contains("\"Doc"), "{out}");
}

#[test]
fn definitions_a_changed_file_no_longer_has_are_left_out() {
    let f = Fixture::new(&[
        (
            "a.rs",
            "pub trait Shape {}\npub trait Other {}\nstruct S;\nimpl Shape for S {}\n",
        ),
        ("b.rs", "pub fn target() {}\n"),
        ("c.rs", "pub fn target() {}\n"),
    ]);
    f.indexed();
    let impls = f.run(&["impls", "Shape", "--fresh", "none", "--json=greeg"]);
    let out = stdout(&impls);
    assert!(
        out.contains("\"a.rs\"") && out.contains("\"direct\":1"),
        "{out}"
    );
    // S implements Other now, and b.rs is gone; the index is not told
    w(
        &f.root.join("a.rs"),
        "pub trait Shape {}\npub trait Other {}\nstruct S;\nimpl Other for S {}\n",
    );
    fs::remove_file(f.root.join("b.rs")).unwrap();
    let impls = f.run(&["impls", "Shape", "--fresh", "none", "--json=greeg"]);
    let out = stdout(&impls);
    assert_eq!(impls.status.code(), Some(1), "{impls:?}");
    assert!(
        !out.contains("\"a.rs\"") && out.contains("\"direct\":0"),
        "{out}"
    );
    let def = f.run(&["def", "target", "--fresh", "none", "--json=greeg"]);
    let out = stdout(&def);
    assert!(!out.contains("b.rs") && out.contains("c.rs"), "{out}");
    assert!(out.contains("\"total\":1"), "{out}");
}

#[test]
fn a_line_that_defines_and_calls_a_name_counts_as_both() {
    let f = Fixture::new(&[("a.rs", "fn x() { x(); }\nfn main() {\n    x();\n}\n")]);
    f.indexed();
    for (kind, lines) in [("def", "a.rs:1\n"), ("call", "a.rs:2\n")] {
        let args = ["-c", "x", "--kind", kind];
        for o in [f.run(&args), f.scan(&args)] {
            assert_eq!(stdout(&o), lines, "{kind}: {o:?}");
        }
    }
}

#[test]
fn a_filtered_first_request_does_not_narrow_the_index() {
    let f = Fixture::new(&[
        ("a.rs", "fn needle() {}\n"),
        ("b.py", "def needle():\n    pass\n"),
    ]);
    // no index yet: this request answers from a scan and queues the build
    assert_eq!(stdout(&f.run(&["-t", "py", "-l", "needle"])), "b.py\n");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f.layout().join("manifest").exists() || f.layout().join("BUILDING").exists() {
        assert!(Instant::now() < deadline, "the queued build did not finish");
        std::thread::sleep(Duration::from_millis(50));
    }
    let args = ["-l", "needle", "--budget", "0", "--sort", "path", "--stats"];
    let later = f.run(&args);
    assert_eq!(stdout(&later), "a.rs\nb.py\n", "{later:?}");
    assert!(
        String::from_utf8_lossy(&later.stderr).contains("greeg: index"),
        "answered from the index: {later:?}"
    );
}

#[test]
fn multiline_comment_text_is_not_a_call_in_scan_mode() {
    let f = Fixture::new(&[("a.rs", "/*\nneedle();\n*/\nfn f() {}\n")]);
    let call = f.scan(&["needle", "--kind", "call", "--budget", "0"]);
    assert_eq!(
        (call.status.code(), stdout(&call)),
        (Some(1), String::new())
    );
    let comment = f.scan(&["needle", "--kind", "comment", "--budget", "0"]);
    assert!(stdout(&comment).contains("a.rs:2:"), "{comment:?}");
}

#[test]
fn kind_counts_and_multiline_noncode_agree_across_backends() {
    let late = format!("{}fn late() {{ marker(); }}\n", "// marker\n".repeat(70));
    let f = Fixture::new(&[
        ("src/late.rs", &late),
        (
            "doc.py",
            "def f():\n    \"\"\"\n    marker()\n    \"\"\"\n    marker()\n",
        ),
    ]);
    f.indexed();
    for (args, want) in [
        (vec!["-c", "marker"], vec!["doc.py:2", "src/late.rs:71"]),
        (
            vec!["-c", "marker", "--kind", "call"],
            vec!["doc.py:1", "src/late.rs:1"],
        ),
        (
            vec!["-c", "marker", "--kind", "comment"],
            vec!["src/late.rs:70"],
        ),
        (
            vec!["-c", "marker", "--kind", "docstring"],
            vec!["doc.py:1"],
        ),
    ] {
        for o in [f.run(&args), f.scan(&args)] {
            assert_eq!(listed(&o), want, "{args:?}: {o:?}");
        }
    }
}

/// Found by fuzzing: a stray `}` before a `use` group's `{` in broken Rust
/// stopped the index build and `outline` with an internal error.
#[test]
fn a_broken_use_group_does_not_stop_the_index_build() {
    let f = Fixture::new(&[
        (
            "bad.rs",
            "use std '{4 }se std '{ size: u32 new() -> S { }\n}\n",
        ),
        ("ok.rs", "pub fn fine() {}\n"),
    ]);
    f.indexed();
    let o = f.run(&["outline", "bad.rs"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let o = f.run(&["def", "fine"]);
    assert!(stdout(&o).contains("ok.rs"), "{o:?}");
}

#[test]
fn a_definition_after_many_uses_is_shown_by_both_backends() {
    let body = format!("{}fn marker() {{}}\n", "// marker\n".repeat(70));
    let f = Fixture::new(&[("src/late.rs", &body)]);
    f.indexed();
    for o in [
        f.run(&["marker", "--json=greeg"]),
        f.scan(&["marker", "--json=greeg"]),
    ] {
        assert!(stdout(&o).contains(r#"{"line":71,"#), "{o:?}");
    }
}

/// 70 comment lines, then 30 calls: past the first 64 lines a search kept.
fn calls_after_comments() -> String {
    let mut body = String::from("fn main() {\n");
    for j in 0..70 {
        body += &format!("// foo note {j}\n");
    }
    for j in 0..30 {
        body += &format!("    foo(); // c{j}\n");
    }
    body + "}\n"
}

#[test]
fn facet_counts_include_the_lines_a_ranked_search_drops() {
    let body = calls_after_comments();
    let names: Vec<String> = (0..20).map(|i| format!("src/m{i:02}.rs")).collect();
    let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), body.as_str())).collect();
    let f = Fixture::new(&files);
    f.indexed();
    for o in [f.run(&["foo"]), f.scan(&["foo"])] {
        let out = stdout(&o);
        let first = out.lines().next().unwrap_or_default();
        assert_eq!(
            first, "foo  2,000 hits · 20 files · call 600 comment 1,400",
            "{o:?}"
        );
        // the best lines lie past the first 64
        assert!(out.contains("  72 call  foo(); // c0"), "{o:?}");
    }
    for o in [
        f.run(&["foo", "--json=greeg"]),
        f.scan(&["foo", "--json=greeg"]),
    ] {
        assert!(
            stdout(&o).contains(r#""by_kind":[["call",600],["comment",1400]]"#),
            "{o:?}"
        );
    }
}

#[test]
fn a_few_file_answer_keeps_its_first_lines_and_its_best() {
    let f = Fixture::new(&[("src/m.rs", &calls_after_comments())]);
    f.indexed();
    let args = ["foo", "src/m.rs", "--budget", "5000"];
    for o in [f.run(&args), f.scan(&args)] {
        let out = stdout(&o);
        assert!(out.starts_with("src/m.rs\n  72 call"), "{o:?}");
        // the first 64 lines and the 16 best calls; the rest are counted by kind
        assert!(out.contains("  65 comment  // foo note 63\n"), "{o:?}");
        assert!(out.contains("  +20 more (14 call, 6 comment)\n"), "{o:?}");
        assert!(out.contains("80/100 hits · 1/1 files"), "{o:?}");
    }
}

#[test]
fn a_rerun_after_sigbus_keeps_arguments_after_a_double_dash() {
    let f = Fixture::new(&[("a.txt", "-dashneedle here\n")]);
    f.indexed();
    let o = f
        .command()
        .env("GREEG_DEBUG_SIGBUS", "1")
        .args(["--no-session", "--index-dir"])
        .arg(&f.index)
        .args(["--", "-dashneedle"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(stdout(&o).contains("a.txt"), "{o:?}");
}

const RERUN: &str = "answering from a scan and rebuilding the index";

/// A fault once the answer has started reaching stdout is not recovered by
/// running again: that would print the rows already written a second time.
#[test]
fn recovery_after_output_started_does_not_repeat_rows() {
    let files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("f{i:02}.txt"), format!("rowneedle {i}\n")))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let f = Fixture::new(&refs);
    f.indexed();
    let o = f
        .command()
        .env("GREEG_DEBUG_SIGBUS", "after-output")
        .args([
            "--no-session",
            "--budget",
            "0",
            "--sort",
            "path",
            "rowneedle",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("output is incomplete"), "{err}");
    assert!(!err.contains(RERUN), "{err}");
    let rows: Vec<&str> = std::str::from_utf8(&o.stdout).unwrap().lines().collect();
    let mut unique = rows.clone();
    unique.dedup();
    assert_eq!(rows, unique, "a row was printed twice");
    assert!(!rows.is_empty() && rows.len() <= 40, "{rows:?}");
}

/// `--budget 0` streams from the index: a failed check before the first file
/// is written answers again from a scan, one after it ends the run as
/// incomplete, without repeating a row.
#[test]
#[cfg(debug_assertions)]
fn a_streamed_answer_recovers_only_before_its_first_file() {
    let files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("f{i:02}.txt"), format!("rowneedle {i}\n")))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let run = |at: &str| {
        let f = Fixture::new(&refs);
        f.indexed();
        f.command()
            .env("GREEG_DEBUG_STREAM_CHECK", at)
            .args(["--no-session", "--budget", "0", "rowneedle"])
            .output()
            .unwrap()
    };
    let o = run("first");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(err.contains(RERUN), "{err}");
    assert_eq!(stdout(&o).lines().count(), 40, "{o:?}");

    let o = run("later");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("output is incomplete"), "{err}");
    assert!(!err.contains(RERUN), "{err}");
    let rows: Vec<&str> = std::str::from_utf8(&o.stdout).unwrap().lines().collect();
    let mut unique = rows.clone();
    unique.dedup();
    assert_eq!(rows, unique, "a row was printed twice");
    assert!(!rows.is_empty() && rows.len() < 40, "{rows:?}");
}

/// A failed check seen only after the last file was written, or with none
/// written, still counts: no file written answers again from a scan, some
/// written ends the run as incomplete.
#[test]
#[cfg(debug_assertions)]
fn a_streamed_answer_counts_a_check_failed_after_its_last_file() {
    let files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("f{i:02}.txt"), format!("rowneedle {i}\n")))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str()))
        .collect();
    let run = |pattern: &str| {
        let f = Fixture::new(&refs);
        f.indexed();
        f.command()
            .env("GREEG_DEBUG_STREAM_CHECK", "end")
            .args(["--no-session", "--budget", "0", pattern])
            .output()
            .unwrap()
    };
    let o = run("rowneedle");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("output is incomplete"), "{err}");
    assert_eq!(stdout(&o).lines().count(), 40, "{o:?}");

    let o = run("rowneedle 99");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(RERUN), "{o:?}");
    assert!(o.stdout.is_empty(), "{o:?}");
}

/// The streamed check's fault injection is for tests: a release build
/// ignores it.
#[test]
#[cfg(not(debug_assertions))]
fn a_release_build_ignores_the_stream_check_injection() {
    let f = Fixture::new(&[("a.txt", "rowneedle\n")]);
    f.indexed();
    let o = f
        .command()
        .env("GREEG_DEBUG_STREAM_CHECK", "first")
        .args(["--no-session", "--budget", "0", "rowneedle"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(!String::from_utf8_lossy(&o.stderr).contains(RERUN), "{o:?}");
}

/// A process recovers from a fault at most once: a fault in the run that
/// recovers ends it with exit 2, not another run.
#[test]
fn recovery_happens_at_most_once() {
    let f = Fixture::new(&[("a.txt", "onceneedle\n")]);
    f.indexed();
    let o = f
        .command()
        .env("GREEG_DEBUG_SIGBUS", "every-run")
        .args(["--no-session", "onceneedle"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert_eq!(err.matches(RERUN).count(), 1, "{err}");
    assert!(err.contains("a mapped file changed while in use"), "{err}");
    assert!(o.stdout.is_empty(), "{o:?}");
}

/// `doctor` reads the index too: a fault there is recovered from before
/// any of its report is printed, so no line appears twice.
#[test]
fn a_doctor_report_is_printed_once_after_a_fault() {
    let f = Fixture::new(&[("a.rs", "fn doctorneedle() {}\n")]);
    f.indexed();
    let o = f
        .command()
        .env("GREEG_DEBUG_SIGBUS", "index")
        .arg("doctor")
        .output()
        .unwrap();
    let out = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(out.matches("\nroot ").count(), 1, "{out}");
    assert!(String::from_utf8_lossy(&o.stderr).contains(RERUN), "{o:?}");
}

/// A run that has read stdin cannot be run again: its input is gone.
#[test]
fn a_run_that_read_stdin_is_not_run_again() {
    use std::io::Write;
    let f = Fixture::new(&[]);
    let mut child = f
        .command()
        .env("GREEG_DEBUG_SIGBUS", "after-stdin")
        .args(["--no-session", "stdinneedle"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdinneedle\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(!err.contains(RERUN), "{err}");
    assert!(err.contains("a mapped file changed while in use"), "{err}");
    assert!(o.stdout.is_empty(), "{o:?}");
}

/// A block that fails its check is found before anything is printed: the
/// answer is the scan's, printed once.
#[test]
fn a_digest_failure_before_output_answers_from_a_scan() {
    let f = Fixture::new(&[
        ("a.txt", "digestneedle one\n"),
        ("b.txt", "digestneedle two\n"),
        ("c.txt", "other\n"),
    ]);
    f.indexed();
    assert!(
        mutate(&f, "words.", b"digestneedle") > 0,
        "no dictionary holds the word"
    );
    let args = ["--budget", "0", "--sort", "path", "-w", "digestneedle"];
    let o = f.run(&args);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(stdout(&o), stdout(&f.scan(&args)));
    assert_eq!(err.matches("failed its check").count(), 1, "{err}");
}

#[test]
fn a_relaxed_answer_exits_1_in_every_search_verb() {
    let f = Fixture::new(&[(
        "a.rs",
        "pub fn load_config() {}\nfn b() { load_config(); }\n",
    )]);
    f.indexed();
    for verb in [
        vec![],
        vec!["def"],
        vec!["refs"],
        vec!["callers"],
        vec!["impact"],
    ] {
        for name in ["load_confiq", "LOAD_CONFIG"] {
            let mut args = verb.clone();
            args.push(name);
            let o = f.run(&args);
            // the relaxed answer is still printed, and says what matched
            assert_eq!(o.status.code(), Some(1), "{args:?}: {o:?}");
            let out = stdout(&o);
            assert!(
                out.contains("load_config") || out.contains("matched "),
                "{args:?}: {o:?}"
            );
        }
        let mut args = verb.clone();
        args.push("load_config");
        assert_eq!(f.run(&args).status.code(), Some(0), "{args:?}");
    }
}

#[test]
fn json_footers_carry_one_outcome() {
    let f = Fixture::new(&[(
        "a.rs",
        "pub fn load_config() {}\nfn b() { load_config(); }\n",
    )]);
    f.indexed();
    for args in [
        vec!["load_config", "--json=greeg"],
        vec!["def", "load_config", "--json=greeg"],
        vec!["refs", "load_config", "--json=greeg"],
        vec!["callers", "load_config", "--json=greeg"],
        vec!["impls", "Nothing", "--json=greeg"],
        vec!["impact", "load_config", "--json=greeg"],
    ] {
        let o = f.run(&args);
        let footer: serde_json::Value = stdout(&o)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .rfind(|v| v["type"] == "footer")
            .unwrap_or_else(|| panic!("{args:?}: {o:?}"));
        let oc = &footer["data"]["outcome"];
        assert_eq!(oc["exit"], o.status.code().unwrap(), "{args:?}: {footer}");
        assert!(
            oc["total"].as_u64().unwrap() >= oc["shown"].as_u64().unwrap(),
            "{footer}"
        );
        assert_eq!(oc["complete"], oc["total"] == oc["shown"], "{footer}");
        for k in ["exact", "rung", "source", "fresh"] {
            assert!(!oc[k].is_null(), "{args:?}: {k} in {footer}");
        }
    }
}

#[cfg(unix)]
#[test]
fn output_that_cannot_be_written_fails_in_every_format() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    let body: String = (0..5000)
        .map(|i| format!("fn f{i}() {{ needle(); }}\n"))
        .collect();
    let f = Fixture::new(&[("a.rs", &body)]);
    f.indexed();
    for args in [
        vec!["needle", "--budget", "0"],
        vec!["needle", "--json=greeg"],
        vec!["-n", "needle"],
        vec!["refs", "needle", "--budget", "0"],
    ] {
        let run = |stdout: std::process::Stdio| {
            f.command()
                .args(&args)
                .args(["--no-session", "--index-dir"])
                .arg(&f.index)
                .stdin(std::process::Stdio::null())
                .stdout(stdout)
                .stderr(std::process::Stdio::piped())
                .output()
                .unwrap()
        };
        // a write error: exit 2 and why
        let mut c = f.command();
        c.args(&args)
            .args(["--no-session", "--index-dir"])
            .arg(&f.index)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        stdout_fails_to_write(&mut c, &f.base.join("out"));
        let o = c.output().unwrap();
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        assert!(!o.stderr.is_empty(), "{args:?}: {o:?}");
        // the reader went away: SIGPIPE, quietly. Shut for writing rather
        // than closing a pipe's reader, which a concurrently spawned test
        // process can inherit (see cli.rs)
        let (writer, _reader) = UnixStream::pair().unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let o = run(OwnedFd::from(writer).into());
        // an answer that was not delivered is never reported as success
        assert_eq!(o.status.signal(), Some(libc::SIGPIPE), "{args:?}: {o:?}");
        assert!(o.stderr.is_empty(), "{args:?}: {o:?}");
    }
}

/// Writes to stdout fail past its first byte (EFBIG): stdout is a regular
/// file and the run may write files of one byte at most.
#[cfg(unix)]
fn stdout_fails_to_write(c: &mut Command, file: &Path) {
    use std::os::unix::process::CommandExt;
    c.stdout(fs::File::create(file).unwrap());
    // SAFETY: only async-signal-safe calls between fork and exec
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            // a finite inherited hard limit cannot be raised: lower both
            let one = libc::rlimit {
                rlim_cur: 1,
                rlim_max: 1,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &one) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[test]
fn scan_excludes_header_marked_generated_files() {
    let f = Fixture::new(&[(
        "src/auto.rs",
        "// Code generated by generator. DO NOT EDIT.\npub fn generatedneedle() {}\n",
    )]);
    f.indexed();
    let args = ["generatedneedle", "--no-generated", "--budget", "0"];
    for o in [f.run(&args), f.scan(&args)] {
        assert_eq!((o.status.code(), stdout(&o)), (Some(1), String::new()));
    }
}

#[test]
fn filtered_hits_do_not_suggest_ignore_flags() {
    let f = Fixture::new(&[
        (
            "src/auto.rs",
            "// @generated DO NOT EDIT\npub fn generatedneedle() {}\n",
        ),
        ("tests/t.rs", "fn t() { testneedle(); }\n"),
        ("src/c.rs", "// commentneedle\n"),
    ]);
    f.indexed();
    for args in [
        vec!["generatedneedle", "--no-generated"],
        vec!["testneedle", "--no-tests"],
        vec!["testneedle", "-t", "py"],
        vec!["commentneedle", "--kind", "call"],
    ] {
        for o in [f.run(&args), f.scan(&args)] {
            assert_eq!(o.status.code(), Some(1), "{args:?}: {o:?}");
            assert!(!stdout(&o).contains("--no-ignore"), "{args:?}: {o:?}");
            // the kind filter, not the ignore rules, removed the match
            if args.contains(&"--kind") {
                let all = format!("{}{}", stdout(&o), String::from_utf8_lossy(&o.stderr));
                assert!(all.contains("none of the requested kinds"), "{o:?}");
            }
        }
    }
}

#[test]
fn unlimited_definitions_are_complete() {
    let body: String = (0..300)
        .map(|i| format!("mod m{i} {{\n    pub fn crowded() {{}}\n}}\n"))
        .collect();
    let f = Fixture::new(&[("many.rs", &body)]);
    f.indexed();
    for o in [
        f.run(&["def", "crowded", "--budget", "0", "--json=greeg"]),
        f.scan(&["def", "crowded", "--budget", "0", "--json=greeg"]),
    ] {
        let defs = stdout(&o).matches(r#""type":"def""#).count();
        assert_eq!(defs, 300, "{}", stdout(&o).lines().last().unwrap_or(""));
    }
}

#[test]
fn unlimited_implementations_are_complete_and_totals_are_eligible() {
    let body: String = (0..250)
        .map(|i| format!("pub struct S{i};\nimpl Crowd for S{i} {{}}\n"))
        .collect();
    let f = Fixture::new(&[
        ("src/lib.rs", "pub trait Crowd {}\n"),
        ("src/many.rs", &body),
    ]);
    f.indexed();
    let json = stdout(&f.run(&["impls", "Crowd", "--budget", "0", "--json=greeg"]));
    assert_eq!(
        json.matches(r#""confidence":"high""#).count(),
        250,
        "{json}"
    );
    assert!(json.contains(r#""direct":250"#), "{json}");
    // a budget limits what is shown, never the total
    let text = stdout(&f.run(&["impls", "Crowd"]));
    assert!(text.contains("250 implementations"), "{text}");

    // the total counts what the kind selects, not every definition of the name
    let def = stdout(&f.run(&["def", "S7", "--def-kind", "struct", "--json=greeg"]));
    assert!(def.contains(r#""total":1"#), "{def}");
}

#[test]
fn scan_definitions_nested_on_one_line_are_found() {
    let f = Fixture::new(&[("one.rs", "mod m { pub fn nested() {} }\n")]);
    f.indexed();
    for o in [f.run(&["def", "nested"]), f.scan(&["def", "nested"])] {
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        assert!(stdout(&o).contains("one.rs"), "{o:?}");
    }
}

#[test]
fn json_symbol_verbs_exit_1_without_results() {
    let f = Fixture::new(&[("a.rs", "fn x() {}\n")]);
    f.indexed();
    for verb in ["def", "refs", "callers", "impls", "impact"] {
        let text = f.run(&[verb, "zzz_nothing"]);
        let json = f.run(&[verb, "zzz_nothing", "--json=greeg"]);
        assert_eq!(text.status.code(), Some(1), "{verb} text");
        assert_eq!(json.status.code(), Some(1), "{verb} --json");
    }
}

#[test]
fn hidden_files_requested_explicitly_are_found_through_the_index() {
    let f = Fixture::new(&[
        (".hidden.rs", "pub fn hiddenneedle() {}\n"),
        ("a.rs", "fn a() {}\n"),
    ]);
    f.indexed();
    for args in [
        vec!["def", "hiddenneedle", "--hidden"],
        vec!["hiddenneedle", "-g", ".hidden.rs"],
    ] {
        let scanned = f.scan(&args);
        assert_eq!(scanned.status.code(), Some(0), "scan {args:?}");
        let indexed = f.run(&args);
        assert_eq!(
            indexed.status.code(),
            Some(0),
            "index {args:?}: {indexed:?}"
        );
        assert!(stdout(&indexed).contains(".hidden.rs"), "{indexed:?}");
    }
}

/// Sorted `-l` output.
fn listed(o: &Output) -> Vec<String> {
    let mut v: Vec<String> = stdout(o).lines().map(str::to_string).collect();
    v.sort();
    v
}

fn skipping_fixture() -> Fixture {
    Fixture::new(&[
        (".gitignore", "target/\n*.log\nsrc/gen.rs\n.env\n"),
        ("src/lib.rs", "fn a() { skipneedle(); }\n"),
        ("src/gen.rs", "fn skipneedle() {}\n"),
        (".hidden.rs", "fn skipneedle() {}\n"),
        (".env", "skipneedle\n"),
        ("x.log", "skipneedle\n"),
        ("target/t.rs", "skipneedle\n"),
        (".github/w.yml", "skipneedle\n"),
    ])
}

const SKIPPING_REQUESTS: &[&[&str]] = &[
    &[],
    &["-g", "*.rs"],
    &["-t", "rust"],
    &["-g", "*.log"],
    &["-g", ".env"],
    &["-g", "*"],
    &["-g", "!src/**"],
    &["-t", "rust", "-g", "!.hidden.rs"],
    &["target"],
    &[".github"],
    &["--hidden"],
];

fn assert_matches_scan(f: &Fixture, extra: &[&str]) {
    for req in SKIPPING_REQUESTS {
        let mut args = vec!["-l", "skipneedle"];
        args.extend(*req);
        let scanned = listed(&f.scan(&args));
        assert_eq!(listed(&f.run(&args)), scanned, "{args:?}");
        if extra.is_empty() {
            continue;
        }
        // what was added after the build is found the same way
        let mut args = vec!["-l", "addedneedle"];
        args.extend(*req);
        assert_eq!(listed(&f.run(&args)), listed(&f.scan(&args)), "{args:?}");
    }
    for want in extra {
        let args = ["-l", "addedneedle", "-g", want];
        assert_eq!(listed(&f.run(&args)), vec![want.to_string()], "{args:?}");
    }
}

#[test]
fn requests_that_select_skipped_files_answer_like_a_scan() {
    let f = skipping_fixture();
    f.indexed();
    let expect = |args: &[&str], want: &[&str]| {
        let mut a = vec!["-l", "skipneedle"];
        a.extend(args);
        assert_eq!(listed(&f.scan(&a)), want, "scan {a:?}");
    };
    // ripgrep: a positive glob selects hidden and ignored files, a type hidden ones
    expect(&["-g", "*.rs"], &[".hidden.rs", "src/gen.rs", "src/lib.rs"]);
    expect(&["-t", "rust"], &[".hidden.rs", "src/lib.rs"]);
    expect(&["target"], &["target/t.rs"]);
    assert_matches_scan(&f, &[]);

    // skipped entries created after the build: first answered while the
    // refresh is pending, then from the published delta
    w(&f.root.join(".added.rs"), "fn addedneedle() {}\n");
    w(&f.root.join("added.log"), "addedneedle\n");
    assert_matches_scan(&f, &[".added.rs", "added.log"]);
    std::thread::sleep(Duration::from_secs(1));
    assert_matches_scan(&f, &[".added.rs", "added.log"]);
}

#[test]
fn symbol_verbs_find_definitions_in_selected_skipped_files() {
    let f = skipping_fixture();
    f.indexed();
    for args in [
        vec!["def", "skipneedle", "-g", ".hidden.rs"],
        vec!["def", "skipneedle", "-g", "src/gen.rs"],
        vec!["def", "skipneedle", "--no-ignore"],
    ] {
        let o = f.run(&args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {o:?}");
        let want = if args.contains(&"--no-ignore") {
            "src/gen.rs"
        } else {
            args[3]
        };
        assert!(stdout(&o).contains(want), "{args:?}: {o:?}");
    }
    // a type reaches the hidden file, not the ignored one; the index still
    // answers for everything else
    let def = stdout(&f.run(&["def", "skipneedle", "-t", "rust", "--budget", "0"]));
    assert!(
        def.contains(".hidden.rs") && !def.contains("src/gen.rs"),
        "{def}"
    );
    let map = stdout(&f.run(&["map", "-t", "rust", "--json=greeg"]));
    assert!(
        map.contains(".hidden.rs") && !map.contains("src/gen.rs"),
        "{map}"
    );
    let map = f.run(&["map", "--hidden"]);
    assert_eq!(map.status.code(), Some(2), "{map:?}");
}

#[test]
fn an_index_without_a_skipped_record_is_not_trusted_to_cover_a_request() {
    let f = skipping_fixture();
    f.indexed();
    let manifest = f.layout().join("manifest");
    let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    m.as_object_mut().unwrap().remove("skipped");
    fs::write(&manifest, m.to_string()).unwrap();
    let args = ["-l", "skipneedle", "-g", "*.rs"];
    assert_eq!(
        listed(&f.run(&args)),
        [".hidden.rs", "src/gen.rs", "src/lib.rs"]
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_replacing_an_indexed_file_is_not_followed() {
    let f = Fixture::with_filler(&[("a.txt", "plain\n")]);
    f.indexed();
    let outside = f.base.join("outside.txt");
    w(&outside, "symlinkneedle\n");
    fs::remove_file(f.root.join("a.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, f.root.join("a.txt")).unwrap();
    let args = ["--fresh", "stat", "--budget", "0", "symlinkneedle"];
    assert_eq!(f.scan(&args).status.code(), Some(1));
    let o = f.run(&args);
    assert_eq!((o.status.code(), stdout(&o)), (Some(1), String::new()));
    // a symlink added after the build is not indexed either
    std::os::unix::fs::symlink(&outside, f.root.join("added.txt")).unwrap();
    let o = f.run(&args);
    assert_eq!((o.status.code(), stdout(&o)), (Some(1), String::new()));
}

#[cfg(unix)]
#[test]
fn a_fifo_replacing_an_indexed_file_does_not_block_the_search() {
    let f = Fixture::with_filler(&[("a.txt", "fifoneedle\n")]);
    f.indexed();
    let path = f.root.join("a.txt");
    fs::remove_file(&path).unwrap();
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let mut child = f
        .command()
        .args([
            "--fresh",
            "stat",
            "--budget",
            "0",
            "--no-session",
            "--index-dir",
        ])
        .arg(&f.index)
        .arg("fifoneedle")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("search blocked on a FIFO");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let o = child.wait_with_output().unwrap();
    assert_eq!((o.status.code(), stdout(&o)), (Some(1), String::new()));
}

#[cfg(unix)]
#[test]
fn a_symlinked_ancestor_directory_is_not_followed() {
    let f = Fixture::with_filler(&[("src/a.rs", "fn plain() {}\n")]);
    f.indexed();
    let outside = f.base.join("outside");
    w(&outside.join("a.rs"), "fn ancestorneedle() {}\n");
    fs::remove_dir_all(f.root.join("src")).unwrap();
    std::os::unix::fs::symlink(&outside, f.root.join("src")).unwrap();
    for args in [
        &["--fresh", "stat", "--budget", "0", "ancestorneedle"][..],
        &["--fresh", "stat", "def", "ancestorneedle"],
        &[
            "--fresh",
            "stat",
            "def",
            "--mode",
            "block",
            "ancestorneedle",
        ],
        &["--fresh", "stat", "refs", "ancestorneedle"],
    ] {
        assert_eq!(f.scan(args).status.code(), Some(1), "{args:?}");
        // a verb names what it looked for, but no file from outside
        let o = f.run(args);
        assert_eq!(
            (o.status.code(), stdout(&o).contains("a.rs")),
            (Some(1), false),
            "{args:?}: {o:?}"
        );
    }
}

/// A path named on the command line is resolved as given, symlinks
/// included, as ripgrep resolves it; only what lies below it is read
/// without following one.
#[cfg(unix)]
#[test]
fn explicit_symlink_paths_follow_the_documented_policy() {
    let f = Fixture::with_filler(&[("src/a.rs", "fn plain() {}\n")]);
    let outside = f.base.join("outside");
    w(&outside.join("b.rs"), "fn explicitneedle() {}\n");
    w(&outside.join("deep/c.rs"), "fn explicitneedle() {}\n");
    std::os::unix::fs::symlink(&outside, f.root.join("linked")).unwrap();
    f.indexed();
    for args in [
        &[
            "--budget",
            "0",
            "--sort",
            "path",
            "explicitneedle",
            "linked",
        ][..],
        &[
            "--budget",
            "0",
            "--sort",
            "path",
            "explicitneedle",
            "linked/deep/c.rs",
        ],
    ] {
        for o in [f.run(args), f.scan(args)] {
            assert_eq!(o.status.code(), Some(0), "{args:?}: {o:?}");
            assert!(
                stdout(&o).contains("c.rs:1:fn explicitneedle"),
                "{args:?}: {o:?}"
            );
        }
    }
    // an unnamed symlinked directory is not walked
    let o = f.run(&["--budget", "0", "explicitneedle"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
}

#[test]
fn a_same_size_edit_with_restored_mtime_is_visible() {
    let f = Fixture::with_filler(&[("a.txt", "alpha_unique\n")]);
    f.indexed();
    let path = f.root.join("a.txt");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "bravo_unique\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let o = f.run(&["--fresh", "stat", "--budget", "0", "bravo_unique"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.txt:1:bravo_unique\n".into())
    );
}

/// An editor's save-by-rename brings a new inode even when size and mtime
/// match the old file.
#[test]
fn an_atomic_replace_with_the_same_size_and_mtime_is_visible() {
    let f = Fixture::with_filler(&[("a.txt", "alpha_unique\n")]);
    f.indexed();
    let path = f.root.join("a.txt");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let tmp = f.root.join("a.txt.new");
    fs::write(&tmp, "bravo_unique\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&tmp)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    fs::rename(&tmp, &path).unwrap();
    let o = f.run(&["--fresh", "stat", "--budget", "0", "bravo_unique"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.txt:1:bravo_unique\n".into())
    );
}

#[test]
fn git_info_exclude_changes_the_indexed_file_set() {
    let f = Fixture::with_filler(&[("a.txt", "excludedneedle\n"), ("b.txt", "globalneedle\n")]);
    f.indexed();
    let search = |pattern: &str| {
        let args = ["--fresh", "stat", "--budget", "0", pattern];
        let (o, scanned) = (f.run(&args), f.scan(&args));
        assert_eq!(o.status.code(), scanned.status.code(), "{pattern}: {o:?}");
        stdout(&o)
    };
    let exclude = f.root.join(".git/info/exclude");
    w(&exclude, "a.txt\n");
    assert_eq!(search("excludedneedle"), "");
    fs::remove_file(&exclude).unwrap();
    assert_eq!(search("excludedneedle"), "a.txt:1:excludedneedle\n");
    w(&f.base.join("config/git/ignore"), "b.txt\n");
    assert_eq!(search("globalneedle"), "");
}

/// A small tree rebuilds within the wait, so the answer comes from the new
/// graph rather than an exit 2.
#[test]
fn a_resolver_config_edit_is_not_answered_from_stale_edges() {
    let tsconfig = |target: &str| {
        format!(r#"{{"compilerOptions":{{"baseUrl":".","paths":{{"@x":["{target}"]}}}}}}"#)
    };
    let f = Fixture::with_filler(&[
        ("tsconfig.json", &tsconfig("old.ts")),
        (
            "main.ts",
            "import { x } from \"@x\";\nexport const y = x;\n",
        ),
        ("old.ts", "export const x = 1;\n"),
        ("new.ts", "export const x = 2;\n"),
    ]);
    f.indexed();
    w(&f.root.join("tsconfig.json"), tsconfig("new.ts"));
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let imported_by = |file: &str| {
        stdout(&o)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "file" && v["data"]["path"]["text"] == file)
            .map(|v| v["data"]["imported_by"].as_u64().unwrap())
    };
    assert_eq!(
        (imported_by("old.ts"), imported_by("new.ts")),
        (Some(0), Some(1)),
        "{o:?}"
    );
}

#[test]
fn graph_verbs_wait_for_a_short_rebuild() {
    let f = Fixture::with_filler(&[
        ("a.rs", "pub fn alpha() {}\n"),
        ("b.rs", "pub fn bravo() {}\n"),
    ]);
    f.indexed();
    // an ignore-input change needs a rebuild; this tree's is well under the
    // wait, so the answer must come from the new index, not exit 2
    w(&f.root.join(".git/info/exclude"), "b.rs\n");
    let o = f.run(&["--fresh", "stat", "map", "."]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let out = stdout(&o);
    assert!(out.contains("a.rs") && !out.contains("b.rs"), "{out}");
}

/// `map --json` counts importers per file.
fn imported_by(o: &Output, file: &str) -> Option<u64> {
    stdout(o)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["type"] == "file" && v["data"]["path"]["text"] == file)
        .map(|v| v["data"]["imported_by"].as_u64().unwrap())
}

/// A configuration outside the indexed files (here an ignored
/// `node_modules` package named by `extends`) still decides the edges.
#[test]
fn a_tsconfig_extends_target_outside_the_tree_invalidates_the_graph() {
    let base = |target: &str| {
        format!(r#"{{"compilerOptions":{{"baseUrl":"../../..","paths":{{"@x":["{target}"]}}}}}}"#)
    };
    let f = Fixture::with_filler(&[
        (".gitignore", "node_modules/\n"),
        ("tsconfig.json", r#"{"extends":"@cfg/base/tsconfig.json"}"#),
        ("node_modules/@cfg/base/tsconfig.json", &base("old.ts")),
        (
            "main.ts",
            "import { x } from \"@x\";\nexport const y = x;\n",
        ),
        ("old.ts", "export const x = 1;\n"),
        ("new.ts", "export const x = 2;\n"),
    ]);
    f.indexed();
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(
        (imported_by(&o, "old.ts"), imported_by(&o, "new.ts")),
        (Some(1), Some(0)),
        "{o:?}"
    );
    w(
        &f.root.join("node_modules/@cfg/base/tsconfig.json"),
        base("new.ts"),
    );
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(
        (imported_by(&o, "old.ts"), imported_by(&o, "new.ts")),
        (Some(0), Some(1)),
        "{o:?}"
    );
}

/// Symbols come from the grammars registered when the index was built: a
/// new extra language rebuilds it rather than leaving its files as they were
/// extracted without it.
#[test]
fn adding_an_extra_language_does_not_reuse_symbols_from_another_grammar() {
    let f = Fixture::with_filler(&[("a.foo", "fn alpha() {}\n")]);
    f.indexed();
    let generation = || greeg_index::read_manifest(&f.layout()).map(|m| m.generation);
    assert_eq!(generation(), Some(1));
    // an unchanged registry reuses the index
    assert_eq!(
        f.run(&["--fresh", "stat", "-l", "alpha"]).status.code(),
        Some(0)
    );
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(generation(), Some(1));
    w(
        &f.base.join("home/.config/greeg/lang/foo/spec.toml"),
        "name = \"foo\"\nextensions = [\"foo\"]\n",
    );
    let o = f.run(&["--fresh", "stat", "-l", "alpha"]);
    assert_eq!(stdout(&o), "a.foo\n", "{o:?}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while generation() != Some(2) {
        assert!(Instant::now() < deadline, "no rebuild: {:?}", generation());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A file added since the graph was built is resolved against its unchanged
/// importers; a Kotlin file is not, and the graph says so.
#[test]
fn a_graph_discloses_files_added_since_it_was_built() {
    let f = Fixture::with_filler(&[
        ("main.py", "import util\nimport helpers\n"),
        ("util.py", "def helper():\n    pass\n"),
        ("app/Main.kt", "package app\n\nfun main() {}\n"),
    ]);
    f.indexed();
    let map = |o: &Output| -> Vec<serde_json::Value> {
        stdout(o)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect()
    };
    let changes = |o: &Output| {
        map(o)
            .into_iter()
            .find(|v| v["type"] == "footer")
            .map(|v| v["data"]["graph_changes"].clone())
    };
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(changes(&o), Some(serde_json::json!(0)), "{o:?}");
    w(&f.root.join("helpers.py"), "def help():\n    pass\n");
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(changes(&o), Some(serde_json::json!(0)), "{o:?}");
    let helpers = map(&o)
        .into_iter()
        .find(|v| v["type"] == "file" && v["data"]["path"]["text"] == "helpers.py")
        .map(|v| v["data"]["imported_by"].clone());
    assert_eq!(helpers, Some(serde_json::json!(1)), "{o:?}");
    w(
        &f.root.join("app/Extra.kt"),
        "package app\n\nfun extra() {}\n",
    );
    let o = f.run(&["--fresh", "stat", "--json=greeg", "map", "."]);
    assert_eq!(changes(&o), Some(serde_json::json!(1)), "{o:?}");
    let text = stdout(&f.run(&["--fresh", "stat", "map", "."]));
    assert!(
        text.contains("1 Kotlin file added or removed since the graph was built"),
        "{text}"
    );
}

#[test]
fn a_corrupted_dictionary_never_gives_an_authoritative_empty_answer() {
    let f = Fixture::new(&[("a.txt", "alpha_unique\n")]);
    f.indexed();
    assert!(
        mutate(&f, "words.", b"alpha_unique") > 0,
        "no dictionary holds the word"
    );
    let o = f.run(&["--budget", "0", "-w", "alpha_unique"]);
    assert_ne!(
        o.status.code(),
        Some(1),
        "authoritative empty answer: {o:?}"
    );
    if o.status.code() == Some(0) {
        assert_eq!(stdout(&o), "a.txt:1:alpha_unique\n");
    }
}

/// Flip the first byte of `needle` in every component named `prefix*.bin`
/// of the current build; returns how many files changed.
fn mutate(f: &Fixture, prefix: &str, needle: &[u8]) -> usize {
    let mut mutated = 0;
    for p in component_files(f, prefix) {
        let mut bytes = fs::read(&p).unwrap();
        let Some(at) = bytes.windows(needle.len()).position(|w| w == needle) else {
            continue;
        };
        bytes[at] ^= 0x20;
        fs::write(&p, bytes).unwrap();
        mutated += 1;
    }
    mutated
}

/// The files `prefix*.bin` of the build the manifest names.
fn component_files(f: &Fixture, prefix: &str) -> Vec<PathBuf> {
    let m = greeg_index::read_manifest(&f.layout()).expect("an index");
    let dir = f.layout().join(greeg_index::snapshot::gen_dir(m.epoch));
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.starts_with(prefix) && name.ends_with(".bin")
        })
        .collect();
    v.sort();
    v
}

/// A posting list changed so that it still decodes, but names another file
/// (`{0}` becomes `{1}`), lengths unchanged: the file still matches.
#[test]
fn a_corrupted_posting_list_never_removes_a_match() {
    let f = Fixture::new(&[("a.txt", "alpha_unique beta\n"), ("b.txt", "gamma\n")]);
    f.indexed();
    let files = component_files(&f, "words.");
    assert_eq!(files.len(), 1, "one word dictionary");
    let mut bytes = fs::read(&files[0]).unwrap();
    // the word section's layout (`words.rs`): the first posting is the first
    // word's, alpha_unique's, a one-container roaring list whose single value
    // follows its 16-byte descriptor
    let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
    let body = 48;
    let (n, arena) = (u32_at(&bytes, body), u32_at(&bytes, body + 4));
    let mut off = 16 + (n + 1) * 4;
    off = (off + arena + 7) & !7;
    off = (off + n * 4 + 7) & !7;
    let postings = body + off + (n + 1) * 8;
    assert_eq!(
        u32_at(&bytes, postings),
        12346,
        "a roaring list without runs"
    );
    assert_eq!(bytes[postings + 16], 0, "the list holds file 0");
    bytes[postings + 16] = 1;
    fs::write(&files[0], bytes).unwrap();
    let o = f.run(&["--budget", "0", "-w", "alpha_unique"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.txt:1:alpha_unique beta\n".to_string()),
        "{o:?}"
    );
}

/// A changed byte in a symbol name, lengths unchanged, never hides the
/// definition.
#[test]
fn a_corrupted_symbol_name_never_hides_a_definition() {
    let f = Fixture::new(&[("lib.rs", "pub fn alpha_helper() {}\n")]);
    f.indexed();
    assert!(
        mutate(&f, "symbols.", b"alpha_helper") > 0,
        "no symbol table holds the name"
    );
    let o = f.run(&["def", "alpha_helper"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(stdout(&o).contains("lib.rs"), "{o:?}");
}

/// `map` has no answer without the index: a graph that fails its check ends
/// in exit 2 naming the rebuild, never a map from its bytes.
#[test]
fn a_corrupted_graph_is_never_mapped() {
    let f = Fixture::new(&[
        ("src/main.rs", "mod util;\nfn main() { util::helper(); }\n"),
        ("src/util.rs", "pub fn helper() {}\n"),
    ]);
    f.indexed();
    let graphs = component_files(&f, "graph.");
    assert_eq!(graphs.len(), 1, "one graph");
    let mut bytes = fs::read(&graphs[0]).unwrap();
    let last = bytes.len() - 1;
    // the trailer's last digest byte: the file keeps its shape
    bytes[last] ^= 0x01;
    fs::write(&graphs[0], bytes).unwrap();
    let o = f.run(&["--json=greeg", "--fresh", "none", "map"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    let out = stdout(&o);
    // the header and the footer, no dir or file record
    let types: Vec<String> = out
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["type"].to_string())
        .collect();
    assert_eq!(types, [r#""greeg""#, r#""footer""#], "{out}");
    assert!(out.contains(r#""reason":"corrupt""#), "{out}");
}

#[cfg(unix)]
#[test]
fn a_backslash_in_a_file_name_is_preserved() {
    let f = Fixture::new(&[("a\\b.txt", "pathneedle\n")]);
    f.indexed();
    let args = ["--budget", "0", "pathneedle"];
    for o in [f.run(&args), f.scan(&args)] {
        assert_eq!(
            (o.status.code(), stdout(&o)),
            (Some(0), "a\\b.txt:1:pathneedle\n".into())
        );
    }
}

/// JSON keeps a line that is not UTF-8 as `{"bytes"}`, with its submatch
/// offsets (F12b).
#[test]
fn json_output_preserves_invalid_utf8_content() {
    let f = Fixture::new(&[]);
    w(&f.root.join("bad.txt"), b"inv\xffneedle\n");
    let o = f.scan(&["--json=greeg", "needle", "bad.txt"]);
    assert_eq!(o.status.code(), Some(0));
    let out = stdout(&o);
    assert!(!out.contains('\u{FFFD}'), "{out}");
    // the line without its terminator
    assert!(
        out.contains(r#""text":{"bytes":"aW52/25lZWRsZQ=="}"#),
        "{out}"
    );
    assert!(out.contains(r#""submatches":[[4,10]]"#), "{out}");
}

/// Every output that reproduces file content keeps bytes that are not UTF-8:
/// context lines, `--budget 0` text, and `show`, `refs` and `impact` JSON.
#[test]
fn file_content_that_is_not_utf8_survives_every_output() {
    let f = Fixture::new(&[]);
    w(
        &f.root.join("bad.rs"),
        b"fn needle() {}\n// inv\xff needle\nfn other() {\n    needle(); // \xff\n}\n",
    );
    let json = |args: &[&str]| {
        let o = f.scan(args);
        let out = stdout(&o);
        assert!(!out.contains('\u{FFFD}'), "{args:?}: {out}");
        assert!(out.contains(r#"{"bytes":"#), "{args:?}: {out}");
    };
    json(&["--json=greeg", "-A", "1", "fn needle", "bad.rs"]);
    json(&["show", "bad.rs:2", "--json=greeg"]);
    json(&["refs", "needle", "--json=greeg"]);
    json(&["impact", "needle", "--json=greeg"]);
    let o = f.scan(&["--budget", "0", "inv", "bad.rs"]);
    assert!(
        o.stdout.windows(2).any(|w| w == b"v\xff"),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
}

#[test]
fn detached_builds_use_the_explicit_index_dir() {
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let o = f
        .command()
        .env_remove("GREEG_INDEX_DIR")
        .args(["--no-session", "--index-dir"])
        .arg(&f.index)
        .arg("needle")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let manifest = f.layout().join("manifest");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !manifest.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(manifest.exists(), "no index published in --index-dir");
    for default in ["home", "cache"] {
        let dir = f.base.join(default);
        assert!(
            !dir.exists(),
            "background build wrote under {}",
            dir.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn index_files_are_private_under_a_permissive_umask() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let permissive = |mut c: Command| {
        // SAFETY: umask is async-signal-safe and touches only the child.
        unsafe {
            c.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        c.output().unwrap()
    };
    let private_below = |dir: &Path, root_mode: u32| {
        let mode = |p: &Path| {
            fs::symlink_metadata(p)
                .ok()
                .map(|m| m.permissions().mode() & 0o777)
        };
        assert_eq!(mode(dir), Some(root_mode), "{}", dir.display());
        let mut stack: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        while let Some(p) = stack.pop() {
            // a temporary file can be renamed away between listing and stat
            let Some(m) = mode(&p) else { continue };
            assert_eq!(m & 0o077, 0, "{} is {m:o}", p.display());
            if let Ok(entries) = fs::read_dir(&p) {
                stack.extend(entries.flatten().map(|e| e.path()));
            }
        }
    };
    let f = Fixture::with_filler(&[("a.rs", "fn needle() {}\n")]);
    let mut c = f.command();
    c.args(["index", "--quiet", "--index-dir"]).arg(&f.index);
    assert!(permissive(c).status.success());
    // an edit publishes a delta segment in its own directory
    w(&f.root.join("a.rs"), "fn needle() { edited(); }\n");
    let mut c = f.command();
    c.args(["--fresh", "stat", "--no-session", "--index-dir"])
        .arg(&f.index)
        .arg("edited");
    assert_eq!(permissive(c).status.code(), Some(0));
    // wait for the detached refresh to publish the delta and finish
    let published = || {
        greeg_index::read_manifest(&f.layout()).is_some_and(|m| m.deltas > 0)
            && !f.layout().join("REFRESHING").exists()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !published() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(published(), "no delta published");
    private_below(&f.index, 0o700);

    // an existing directory someone else chose is used, not chmodded
    let chosen = f.base.join("chosen");
    fs::create_dir(&chosen).unwrap();
    fs::set_permissions(&chosen, fs::Permissions::from_mode(0o755)).unwrap();
    let mut c = f.command();
    c.args(["index", "--quiet", "--index-dir"]).arg(&chosen);
    assert!(permissive(c).status.success());
    private_below(&chosen, 0o755);
}

/// greeg's default cache and repository directories are tightened to 0700
/// when greeg writes, so files an older release left readable cannot be
/// reached by other users; a directory someone chose keeps its mode.
#[cfg(unix)]
#[test]
fn legacy_index_directories_become_private_without_chmodding_chosen_ones() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let open = |p: &Path| fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let base = if cfg!(target_os = "macos") {
        f.base.join("home/Library/Caches/greeg")
    } else {
        f.base.join("cache/greeg")
    };
    // what an older release left: a readable cache with a readable index
    let other = base.join("other-0123456789abcdef");
    fs::create_dir_all(&other).unwrap();
    w(&other.join("files.3.bin"), "legacy");
    open(&base);
    open(&other);
    let index = || {
        let mut c = f.command();
        c.env_remove("GREEG_INDEX_DIR").args(["index", "--quiet"]);
        assert!(c.output().unwrap().status.success());
    };
    index();
    assert_eq!(mode(&base), 0o700);
    assert_eq!(mode(&other), 0o755, "only reached through the cache");
    let repo = fs::read_dir(&base)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p != &other)
        .expect("a repository directory");
    assert_eq!(mode(&repo), 0o700);
    // a repository directory an older release made readable
    open(&base);
    open(&repo);
    index();
    assert_eq!((mode(&base), mode(&repo)), (0o700, 0o700));
}

/// Every file under `base` except the searched tree: path, mode, length,
/// modification time and a hash of the contents.
fn owned_state(base: &Path, skip: &Path) -> Vec<(PathBuf, u32, u64, i128, u64)> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p == skip {
                continue;
            }
            let m = fs::symlink_metadata(&p).unwrap();
            let mut h = std::collections::hash_map::DefaultHasher::new();
            if m.is_dir() {
                stack.push(p.clone());
            } else if m.is_file() {
                fs::read(&p).unwrap().hash(&mut h);
            }
            let mtime = m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128;
            out.push((p, m.mode(), m.len(), mtime, h.finish()));
        }
    }
    out.sort();
    out
}

/// `--no-persist` (or `GREEG_NO_PERSIST=1`) writes nothing greeg owns: no
/// index, manifest stamp, delta, corruption mark, session, statistic or
/// detached build, whether the query misses, errs, recovers or answers
/// around an edit; commands that exist to write refuse.
#[cfg(unix)]
#[test]
fn no_persist_leaves_every_owned_directory_unchanged() {
    let f = Fixture::with_filler(&[("a.rs", "pub fn needle() {}\nfn caller() { needle(); }\n")]);
    let np = |args: &[&str]| {
        let mut c = f.command();
        c.env("GREEG_STATS", "1").arg("--no-persist").args(args);
        c.output().unwrap()
    };
    let settled = || {
        // long enough for a detached build or refresh to have written
        std::thread::sleep(Duration::from_secs(1));
        owned_state(&f.base, &f.root)
    };

    // a miss with no index: answered by a scan, nothing created
    let before = owned_state(&f.base, &f.root);
    let o = np(&["-l", "needle"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.rs\n".into()),
        "{o:?}"
    );
    let o = np(&["def", "needle"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let mut c = f.command();
    c.env("GREEG_NO_PERSIST", "1")
        .env("GREEG_STATS", "1")
        .arg("needle");
    assert_eq!(c.output().unwrap().status.code(), Some(0));
    assert_eq!(settled(), before, "a miss wrote");

    // warm queries, an edit, an error and a failed check
    f.indexed();
    assert!(mutate(&f, "words.", b"corruptword") == 0);
    w(&f.root.join("b.rs"), "fn checked() { corruptword(); }\n");
    let o = f.command().args(["index", "--quiet"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(mutate(&f, "words.", b"corruptword") > 0);
    let before = settled();
    for args in [
        &["-l", "needle"][..],
        &["def", "needle"],
        &["refs", "needle"],
        &["callers", "needle"],
        &["outline", "a.rs"],
    ] {
        let o = np(args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {o:?}");
    }
    let o = np(&["-l", "corruptword"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "b.rs\n".into()),
        "{o:?}"
    );
    w(
        &f.root.join("a.rs"),
        "pub fn needle() {}\nfn fresh_word() {}\n",
    );
    let o = np(&["-l", "fresh_word"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.rs\n".into()),
        "{o:?}"
    );
    let o = np(&["def", "fresh_word"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(stdout(&o).contains("a.rs"), "{o:?}");
    // the graph of the edited file would have to be published first
    let o = np(&["map", "."]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("--no-persist"),
        "{o:?}"
    );
    assert_eq!(np(&["("]).status.code(), Some(2));
    let o = np(&["index", "--quiet"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("--no-persist"),
        "{o:?}"
    );
    assert_eq!(settled(), before, "a query wrote");

    // the same query without it records a session, a statistic and a stamp
    let mut c = f.command();
    c.env("GREEG_STATS", "1").args(["-l", "fresh_word"]);
    assert!(c.output().unwrap().status.success());
    assert_ne!(settled(), before);
}

/// `greeg purge` lists what greeg keeps and removes nothing; `--yes` removes
/// only what greeg wrote, keeps what is in use and never a chosen directory.
#[cfg(unix)]
#[test]
fn purge_previews_and_removes_only_owned_paths() {
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let base = if cfg!(target_os = "macos") {
        f.base.join("home/Library/Caches/greeg")
    } else {
        f.base.join("cache/greeg")
    };
    let greeg = |args: &[&str]| {
        let mut c = f.command();
        c.env_remove("GREEG_INDEX_DIR")
            .env("GREEG_STATS", "1")
            .args(args);
        c.output().unwrap()
    };
    // past the racy window: no directory is listed again by a refresh
    settle(&f.root);
    assert!(greeg(&["index", "--quiet"]).status.success());
    assert_eq!(greeg(&["needle"]).status.code(), Some(0));
    let old = base.join("tokio-fedcba9876543210");
    w(
        &old.join("manifest"),
        r#"{"format":5,"generation":2,"verified_unix_ms":1}"#,
    );
    w(&old.join("files.2.bin"), "legacy");
    w(&base.join("other-0123456789abcdef/manifest"), "{}");
    w(&base.join("mine.txt"), "mine\n");
    let repo = fs::read_dir(&base)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("tree-")
        })
        .expect("the repository directory");
    w(&repo.join("notes.txt"), "mine\n");

    let before = owned_state(&f.base, &f.root);
    let o = greeg(&["purge"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let listed = stdout(&o);
    for p in [
        greeg_index::format_dir(&repo),
        repo.join("session"),
        old.clone(),
        base.join("stats"),
    ] {
        assert!(listed.contains(&*p.to_string_lossy()), "{p:?} in {listed}");
    }
    assert!(
        !listed.contains("other-") && !listed.contains("mine.txt"),
        "{listed}"
    );
    assert_eq!(owned_state(&f.base, &f.root), before, "a preview removed");

    // a build holding the index keeps it
    let lock = greeg_index::format_dir(&repo).join("LOCK");
    let held = fs::File::options().write(true).open(&lock).unwrap();
    held.lock().unwrap();
    let o = greeg(&["purge", "--yes"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(stdout(&o).contains("in use"), "{o:?}");
    assert!(lock.exists());
    drop(held);
    let o = greeg(&["purge", "--yes"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let mut left: Vec<String> = fs::read_dir(&base)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    let repo_name = repo.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(
        left,
        ["mine.txt", "other-0123456789abcdef", repo_name.as_str()]
    );
    assert_eq!(fs::read_dir(&repo).unwrap().count(), 1, "notes.txt stays");

    // a chosen directory keeps itself; --no-persist refuses to remove
    f.indexed();
    let o = f.run(&["--no-persist", "purge", "--yes"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(f.layout().exists());
    let o = f.run(&["purge", "--yes"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(f.index.exists() && !f.layout().exists());
}

/// Other layouts' and builds' indexes go once nothing has verified them for
/// two weeks; a recently verified one, sessions and the chosen directory stay.
#[test]
fn legacy_indexes_go_once_unverified_for_two_weeks() {
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let old = greeg_index::now_ms() - greeg_index::legacy::UNVERIFIED_MS - 1;
    let recent = greeg_index::now_ms();
    w(
        &f.index.join("manifest"),
        format!(r#"{{"format":5,"generation":2,"verified_unix_ms":{old}}}"#),
    );
    for name in ["LOCK", "files.2.bin", "grams.2.bin", "delta/0001.bin"] {
        w(&f.index.join(name), "");
    }
    w(&f.index.join("session/s.jsonl"), "{}\n");
    // `v<N>` as 0.8.0 wrote it: this layout number, another build
    for (n, verified) in [(6, old), (7, recent), (greeg_index::FORMAT_VERSION, old)] {
        let v = f.index.join(format!("v{n}"));
        w(&v.join("OWNER"), format!("greeg 0.8.0 {n}\n"));
        w(
            &v.join("manifest"),
            format!(r#"{{"format":{n},"verified_unix_ms":{verified}}}"#),
        );
    }
    let mut c = f.command();
    c.args(["index", "--quiet"]);
    assert!(c.output().unwrap().status.success());
    let mut left: Vec<String> = fs::read_dir(&f.index)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["session", &greeg_index::layout_name(), "v7"]);
}

/// greeg's own directories inside the tree it searches, a chosen index
/// directory or the cache when the tree is the home directory, are neither
/// indexed nor searched, and their writes are not changes to the tree (N5).
#[test]
fn greeg_directories_inside_the_root_are_left_out() {
    let f = Fixture::with_filler(&[("a.rs", "fn needle() {}\n")]);
    let chosen = f.root.join("idx");
    let setups: [(&str, Vec<(&str, PathBuf)>); 2] = [
        (
            "an index directory",
            vec![("GREEG_INDEX_DIR", chosen.clone())],
        ),
        (
            "the cache",
            vec![
                ("HOME", f.root.clone()),
                ("XDG_CACHE_HOME", f.root.join("cache")),
            ],
        ),
    ];
    for (what, env) in setups {
        let run = |args: &[&str]| {
            let mut c = f.command();
            c.env_remove("GREEG_INDEX_DIR");
            for (k, v) in &env {
                c.env(k, v);
            }
            c.args(args).arg("--no-session").output().unwrap()
        };
        let o = run(&["index", "--quiet"]);
        assert!(o.status.success(), "{what}: {o:?}");
        let o = run(&["index", "--check"]);
        let text = format!("{}{}", stdout(&o), String::from_utf8_lossy(&o.stderr));
        assert!(
            text.contains("modified 0 deleted 0 added 0") && text.contains("rebuild none"),
            "{what}: {text}"
        );
        for mode in [&[][..], &["--no-index"][..]] {
            let mut args = vec!["-l", "greeg"];
            args.extend_from_slice(mode);
            let o = run(&args);
            assert_eq!(
                (o.status.code(), stdout(&o)),
                (Some(1), String::new()),
                "{what} {mode:?}: {o:?}"
            );
        }
        let o = run(&["--json=greeg", "-c", "needle"]);
        assert!(stdout(&o).contains("\"a.rs\""), "{what}: {o:?}");
        // a directory no setting names is the tree's own
        let _ = fs::remove_dir_all(&chosen);
    }
}

/// An index whose walk kept a directory that is now greeg's own, as indexes
/// built before such directories were left out did, no longer answers with
/// its files.
#[test]
fn an_index_holding_greeg_directories_is_rebuilt() {
    let f = Fixture::with_filler(&[("a.rs", "fn needle() {}\n"), ("idx/old.txt", "needle\n")]);
    let o = f.run(&["index", "--quiet"]);
    assert!(o.status.success(), "{o:?}");
    // the same index, with idx/ now greeg's own
    let o = f
        .command()
        .env("GREEG_INDEX_DIR", f.root.join("idx"))
        .args(["-l", "needle", "--no-session", "--index-dir"])
        .arg(&f.index)
        .output()
        .unwrap();
    assert_eq!(stdout(&o), "a.rs\n", "{o:?}");
}

/// An index directory that is the tree itself would put greeg's files among
/// the tree's, so it is refused; a search still answers from a scan.
#[test]
fn an_index_directory_that_is_the_tree_is_refused() {
    let f = Fixture::with_filler(&[("a.rs", "fn needle() {}\n")]);
    let run = |args: &[&str]| {
        f.command()
            .args(args)
            .args(["--no-session", "--index-dir", "."])
            .output()
            .unwrap()
    };
    let o = run(&["index", "--quiet"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("is the tree it indexes"),
        "{o:?}"
    );
    let o = run(&["-l", "needle"]);
    assert_eq!(
        (o.status.code(), stdout(&o)),
        (Some(0), "a.rs\n".into()),
        "{o:?}"
    );
    let kept: Vec<_> = fs::read_dir(&f.root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with('v'))
        .collect();
    assert!(kept.is_empty(), "{kept:?}");
}

/// A NUL byte ends the search of a file found by walking, as in ripgrep, so
/// no match after it is reported, and the matches before it are kept.
#[test]
fn a_nul_past_64_kib_ends_the_search() {
    let f = Fixture::new(&[]);
    let mut body = b"needle\n".to_vec();
    body.extend([b'x'; 200_000]);
    body.extend(b"\n\0\nneedle after\n");
    w(&f.root.join("far.txt"), body);
    f.indexed();
    for o in [
        f.scan(&["--budget", "0", "needle"]),
        f.run(&["--budget", "0", "needle"]),
    ] {
        let out = stdout(&o);
        assert!(!out.contains("needle after"), "{out}");
        assert!(out.starts_with("far.txt:1:needle\n"), "{out}");
    }
}

/// The `BUILDING` marker of a build that died, however young, does not hold
/// up the next build.
#[test]
fn a_dead_builds_marker_does_not_hold_up_the_next_build() {
    use std::os::unix::fs::DirBuilderExt;
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let dir = f.layout();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    fs::write(dir.join("BUILDING"), "flock 99999\n").unwrap();
    let o = f
        .command()
        .args(["index", "--index-dir"])
        .arg(&f.index)
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(
        !String::from_utf8_lossy(&o.stderr).contains("another build is running"),
        "{o:?}"
    );
    assert!(greeg_index::read_manifest(&dir).is_some(), "built");
    assert!(!dir.join("BUILDING").exists(), "released");
}

/// A build that still runs holds its marker, however long it has run: a
/// second one does not start.
#[test]
fn a_running_build_is_not_joined_however_long_it_runs() {
    use std::os::unix::fs::DirBuilderExt;
    let f = Fixture::new(&[("a.rs", "fn needle() {}\n")]);
    let dir = f.layout();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let owner = fs::File::create(dir.join("BUILDING")).unwrap();
    owner.lock().unwrap();
    owner
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    let o = f
        .command()
        .args(["index", "--index-dir"])
        .arg(&f.index)
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("another build is running"),
        "{o:?}"
    );
    assert!(
        greeg_index::read_manifest(&dir).is_none(),
        "not built twice"
    );
    drop(owner);
}

/// Wait out the racy window of what was just written under `root` (20 ms, or
/// 2 s where the file system keeps whole seconds), so a build lists its
/// directories late enough to trust their stamps.
fn settle(root: &Path) {
    use std::os::unix::fs::MetadataExt;
    let whole = fs::metadata(root).unwrap().ctime_nsec() == 0;
    std::thread::sleep(std::time::Duration::from_millis(if whole {
        2100
    } else {
        50
    }));
}

/// A file one byte over the 4 MiB default, with the match on its last line.
fn huge_fixture() -> Fixture {
    let mut body = vec![b'x'; (4 << 20) + 1 - 19];
    body.extend(b"\nfn hugeneedle() {}");
    assert_eq!(body.len(), (4 << 20) + 1);
    let f = Fixture::new(&[]);
    w(&f.root.join("huge.rs"), body);
    f
}

fn match_lines(o: &Output) -> Vec<String> {
    stdout(o)
        .lines()
        .filter(|l| l.contains("\"type\":\"match\""))
        .map(str::to_string)
        .collect()
}

/// ripgrep has no size limit and its summary cannot disclose a skipped file,
/// so `--json=rg` searches any size unless `--max-filesize` is given.
#[test]
fn json_rg_searches_files_over_4_mib_in_both_backends() {
    let f = huge_fixture();
    let scan = f.scan(&["hugeneedle", "--json=rg"]);
    assert_eq!(scan.status.code(), Some(0), "{}", stdout(&scan));
    let m = match_lines(&scan);
    assert_eq!(m.len(), 1, "{m:?}");
    assert!(
        m[0].contains("huge.rs") && m[0].contains("\"line_number\":2"),
        "{m:?}"
    );
    assert!(stdout(&scan).contains("\"matches\":1"));
    let idx = f.indexed().run(&["hugeneedle", "--json=rg"]);
    assert_eq!(idx.status.code(), Some(0), "{}", stdout(&idx));
    assert_eq!(match_lines(&idx), m);
}

#[test]
fn json_rg_keeps_an_explicit_max_filesize() {
    let f = huge_fixture();
    let args = ["hugeneedle", "--json=rg", "--max-filesize", "4194304"];
    let scan = f.scan(&args);
    f.indexed();
    let idx = f.run(&args);
    for o in [scan, idx] {
        assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
        assert!(match_lines(&o).is_empty());
    }
}

#[test]
fn text_search_keeps_the_4_mib_default() {
    let f = huge_fixture();
    let o = f.scan(&["hugeneedle"]);
    let all = format!("{}{}", stdout(&o), String::from_utf8_lossy(&o.stderr));
    assert_eq!(o.status.code(), Some(1), "{all}");
    assert!(all.contains("1 huge"), "{all}");
}

/// A file one byte over the 4 MiB default: a comment line, then a definition
/// on line 2 and a function calling it on line 3, then blank padding. The
/// padding keeps the file's head from reading as minified, which no verb
/// classifies at any limit.
fn huge_defs_fixture() -> Fixture {
    let mut body = b"// padding\nfn hugeneedle() {}\nfn hugecaller() { hugeneedle(); }\n".to_vec();
    body.resize((4 << 20) + 1, b'\n');
    assert_eq!(body.len(), (4 << 20) + 1);
    let f = Fixture::new(&[]);
    w(&f.root.join("huge.rs"), body);
    f
}

const RAISED: [&str; 2] = ["--max-filesize", "100000000"];

fn json_records(o: &Output, kind: &str) -> Vec<serde_json::Value> {
    stdout(o)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == kind)
        .map(|v| v["data"].clone())
        .collect()
}

fn footer(o: &Output) -> serde_json::Value {
    json_records(o, "footer").pop().expect("a footer record")
}

/// Both backends' answers to `args` with `--json`, scan first.
fn both(f: &Fixture, args: &[&str]) -> [Output; 2] {
    let mut a = args.to_vec();
    a.push("--json");
    [f.scan(&a), f.indexed().run(&a)]
}

fn skipped_huge(o: &Output) -> Option<u64> {
    footer(o)["skipped_huge"].as_u64()
}

#[test]
fn def_discloses_a_huge_file_in_both_backends() {
    let f = huge_defs_fixture();
    let text = [
        f.scan(&["def", "hugeneedle"]),
        f.indexed().run(&["def", "hugeneedle"]),
    ];
    for o in &text {
        assert_eq!(o.status.code(), Some(1), "{}", stdout(o));
        assert!(stdout(o).contains("skipped 1 huge file"), "{}", stdout(o));
    }
    for o in both(&f, &["def", "hugeneedle"]) {
        assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
        assert!(json_records(&o, "def").is_empty());
        assert_eq!(skipped_huge(&o), Some(1), "{}", stdout(&o));
    }
}

#[test]
fn footers_omit_skipped_huge_without_a_huge_file() {
    let f = Fixture::new(&[("a.rs", "fn small() { small(); }\n")]);
    f.indexed();
    for verb in [
        vec!["def", "small"],
        vec!["refs", "small"],
        vec!["callers", "small"],
        vec!["impls", "small"],
        vec!["outline", "a.rs"],
    ] {
        let mut a = verb.clone();
        a.push("--json");
        for o in [f.scan(&a), f.run(&a)] {
            assert!(footer(&o).get("skipped_huge").is_none(), "{verb:?}");
        }
    }
}

#[test]
fn raised_limit_def_finds_a_huge_file_definition_in_both_backends() {
    let f = huge_defs_fixture();
    let mut args = vec!["def", "hugeneedle"];
    args.extend(RAISED);
    let mut found = Vec::new();
    for o in both(&f, &args) {
        assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
        let defs = json_records(&o, "def");
        assert_eq!(defs.len(), 1, "{}", stdout(&o));
        assert_eq!(defs[0]["path"]["text"], "huge.rs");
        assert_eq!(defs[0]["line"], 2);
        assert_eq!(defs[0]["kind"], "fn");
        assert_eq!(skipped_huge(&o), None);
        found.push(
            defs.iter()
                .map(|d| {
                    (
                        d["path"]["text"].clone(),
                        d["line"].clone(),
                        d["kind"].clone(),
                    )
                })
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(found[0], found[1]);
}

#[test]
fn refs_and_callers_disclose_a_huge_file_in_both_backends() {
    let f = huge_defs_fixture();
    for verb in ["refs", "callers"] {
        for o in both(&f, &[verb, "hugeneedle"]) {
            let out = stdout(&o);
            assert_eq!(footer(&o)["outcome"]["total"], 0, "{verb}: {out}");
            assert_eq!(skipped_huge(&o), Some(1), "{verb}: {out}");
        }
    }
}

#[test]
fn impls_discloses_a_huge_file_in_both_backends() {
    let f = huge_defs_fixture();
    for o in both(&f, &["impls", "hugeneedle"]) {
        assert_eq!(skipped_huge(&o), Some(1), "{}", stdout(&o));
    }
}

#[test]
fn raised_limit_refs_classify_a_huge_file_by_the_scan_rules() {
    let f = huge_defs_fixture();
    let mut args = vec!["refs", "hugeneedle"];
    args.extend(RAISED);
    let mut seen = Vec::new();
    for o in both(&f, &args) {
        let hits: Vec<(String, u64, String)> = json_records(&o, "ref")
            .iter()
            .map(|r| {
                (
                    r["path"]["text"].as_str().unwrap().to_string(),
                    r["line"].as_u64().unwrap(),
                    r["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            hits,
            [
                ("huge.rs".to_string(), 2, "def".to_string()),
                ("huge.rs".to_string(), 3, "call".to_string())
            ],
            "{}",
            stdout(&o)
        );
        seen.push(hits);
    }
    assert_eq!(seen[0], seen[1]);
}

#[test]
fn raised_limit_callers_lists_the_function_in_a_huge_file() {
    let f = huge_defs_fixture();
    let mut args = vec!["callers", "hugeneedle"];
    args.extend(RAISED);
    for o in both(&f, &args) {
        let c = json_records(&o, "caller");
        assert_eq!(c.len(), 1, "{}", stdout(&o));
        assert_eq!(c[0]["path"]["text"], "huge.rs");
        assert_eq!(c[0]["symbol"], "hugecaller");
        assert_eq!(c[0]["lines"], serde_json::json!([3]));
    }
}

#[test]
fn outline_honors_max_filesize_in_both_backends() {
    let f = huge_defs_fixture();
    for o in both(&f, &["outline", "huge.rs"]) {
        assert!(json_records(&o, "symbol").is_empty(), "{}", stdout(&o));
        assert_eq!(skipped_huge(&o), Some(1), "{}", stdout(&o));
    }
    let mut args = vec!["outline", "huge.rs"];
    args.extend(RAISED);
    for o in both(&f, &args) {
        let syms: Vec<(String, u64)> = json_records(&o, "symbol")
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().unwrap().to_string(),
                    s["line"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            syms,
            [("hugeneedle".to_string(), 2), ("hugecaller".to_string(), 3)],
            "{}",
            stdout(&o)
        );
        assert_eq!(skipped_huge(&o), None);
    }
}

fn outline_symbols(o: &Output) -> Vec<(String, u64)> {
    json_records(o, "symbol")
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_string(),
                s["line"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn callers_classifies_every_matching_file() {
    let names: Vec<String> = (0..=400).map(|i| format!("src/c{i:03}.rs")).collect();
    let bodies: Vec<String> = (0..=400)
        .map(|i| format!("fn caller_{i}() {{ target(1); }}\n"))
        .collect();
    let mut files: Vec<(&str, &str)> = names
        .iter()
        .zip(&bodies)
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    files.push(("src/t.rs", "pub fn target(_: u32) {}\n"));
    let f = Fixture::new(&files);
    f.indexed();

    let scan = f.scan(&["callers", "target", "--budget", "0"]);
    let text = stdout(&scan);
    assert!(!text.contains("(top level)"), "{text}");
    assert!(text.contains("401 call sites in 401 functions"), "{text}");

    let rows = |o: &Output| stdout(o).lines().skip(1).collect::<Vec<_>>().join("\n");
    let indexed = f.run(&["callers", "target", "--budget", "0"]);
    assert_eq!(rows(&indexed), rows(&scan));

    let json = f.scan(&["callers", "target", "--budget", "0", "--json=greeg"]);
    let callers = json_records(&json, "caller");
    assert_eq!(callers.len(), 401);
    assert!(
        callers
            .iter()
            .all(|c| c["symbol"].as_str().is_some_and(|s| !s.is_empty()))
    );
}

#[test]
fn depth_two_callers_read_every_file_of_a_callers_search() {
    let mut files: Vec<(String, String)> = (0..=60)
        .map(|i| {
            (
                format!("u/f{i:02}.rs"),
                "fn same() { hub(); }\n".to_string(),
            )
        })
        .collect();
    files.push(("zz.rs".into(), "fn other() { hub(); }\n".into()));
    files.push((
        "hub.rs".into(),
        "fn hub() { target(); }\npub fn target() {}\n".into(),
    ));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let f = Fixture::new(&refs);
    let o = f.scan(&[
        "callers",
        "target",
        "--depth",
        "2",
        "--budget",
        "0",
        "--json=greeg",
    ]);
    let hub = json_records(&o, "caller")
        .into_iter()
        .find(|c| c["symbol"].as_str().is_some_and(|s| s.ends_with("hub")))
        .unwrap_or_else(|| panic!("{}", stdout(&o)));
    let by = hub["called_by"].to_string();
    assert!(by.contains("same") && by.contains("other"), "{by}");
    assert_eq!(footer(&o)["outcome"]["complete"], true);
}

/// Thirteen functions call `target`, one more than depth 2 expands.
fn thirteen_callers_fixture() -> Fixture {
    let files: Vec<(String, String)> = (0..13)
        .map(|i| {
            (
                format!("f{i:02}.rs"),
                format!("fn c{i}() {{ target(); }}\nfn d{i}() {{ c{i}(); }}\n"),
            )
        })
        .chain([("t.rs".to_string(), "pub fn target() {}\n".to_string())])
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    Fixture::new(&refs)
}

#[test]
fn impact_says_when_its_depth_two_callers_left_names_out() {
    let f = thirteen_callers_fixture();
    for o in both(&f, &["impact", "target", "--budget", "0"]) {
        assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
        let oc = footer(&o)["outcome"].clone();
        assert_eq!(oc["complete"], false, "{oc}");
        assert_eq!(oc["truncated_by"], "cap", "{oc}");
    }
    let text = [
        f.scan(&["impact", "target", "--budget", "0"]),
        f.indexed().run(&["impact", "target", "--budget", "0"]),
    ];
    for o in &text {
        assert!(
            stdout(o).contains("called by: first 12 callers, 12 names each"),
            "{}",
            stdout(o)
        );
    }
}

#[test]
fn depth_two_callers_say_when_a_fixed_limit_left_names_out() {
    let f = thirteen_callers_fixture();

    let o = f.scan(&[
        "callers",
        "target",
        "--depth",
        "2",
        "--budget",
        "0",
        "--json=greeg",
    ]);
    assert_eq!(o.status.code(), Some(0));
    let oc = footer(&o)["outcome"].clone();
    assert_eq!(oc["complete"], false, "{oc}");
    assert_eq!(oc["truncated_by"], "cap", "{oc}");

    let o = f.scan(&["callers", "target", "--depth", "2", "--budget", "0"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        stdout(&o).contains("called by: first 12 callers, 12 names each"),
        "{}",
        stdout(&o)
    );

    let o = f.scan(&[
        "callers",
        "target",
        "--depth",
        "1",
        "--budget",
        "0",
        "--json=greeg",
    ]);
    assert_eq!(o.status.code(), Some(0));
    let oc = footer(&o)["outcome"].clone();
    assert_eq!(oc["complete"], true, "{oc}");
    assert!(oc["truncated_by"].is_null(), "{oc}");
}

#[test]
fn outline_honors_a_lowered_max_filesize_under_the_index_cap_in_both_backends() {
    let mut body = b"// padding\nfn bigneedle() {}\nfn bigcaller() { bigneedle(); }\n".to_vec();
    body.resize(50_000, b'\n');
    let f = Fixture::new(&[]);
    w(&f.root.join("big.rs"), body);
    for o in both(&f, &["outline", "big.rs", "--max-filesize", "1000"]) {
        assert!(json_records(&o, "symbol").is_empty(), "{}", stdout(&o));
        assert_eq!(skipped_huge(&o), Some(1), "{}", stdout(&o));
    }
    let mut seen = Vec::new();
    for o in both(&f, &["outline", "big.rs"]) {
        let syms = outline_symbols(&o);
        assert_eq!(
            syms,
            [("bigneedle".to_string(), 2), ("bigcaller".to_string(), 3)],
            "{}",
            stdout(&o)
        );
        assert_eq!(skipped_huge(&o), None, "{}", stdout(&o));
        seen.push(syms);
    }
    assert_eq!(seen[0], seen[1]);
}

const KIND_ENUM: &str = "pub enum Kind {\n    Round,\n    Flat { sides: u32 },\n}\n";

/// (path, line, kind, container) of every `def` record, sorted.
fn def_places(o: &Output) -> Vec<(String, u64, String, String)> {
    let mut v: Vec<_> = json_records(o, "def")
        .iter()
        .map(|d| {
            (
                d["path"]["text"].as_str().unwrap_or_default().to_string(),
                d["line"].as_u64().unwrap_or(0),
                d["kind"].as_str().unwrap_or_default().to_string(),
                d["container"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn scan_def_finds_an_enum_variant() {
    let f = Fixture::new(&[("src/kind.rs", KIND_ENUM)]);
    let scanned = f.scan(&["def", "Round", "--json=greeg"]);
    assert_eq!(scanned.status.code(), Some(0), "{}", stdout(&scanned));
    let defs = json_records(&scanned, "def");
    assert_eq!(defs.len(), 1, "{}", stdout(&scanned));
    assert_eq!(defs[0]["path"]["text"], "src/kind.rs");
    assert_eq!(defs[0]["line"], 2);
    assert_eq!(defs[0]["container"], "Kind");
    let indexed = f.indexed().run(&["def", "Round", "--json=greeg"]);
    assert_eq!(defs[0]["kind"], json_records(&indexed, "def")[0]["kind"]);
}

#[test]
fn scan_def_filters_extracted_symbols_by_their_kind() {
    let f = Fixture::new(&[("src/kind.rs", KIND_ENUM)]);
    let none = f.scan(&["def", "Round", "--def-kind", "struct", "--json=greeg"]);
    assert!(json_records(&none, "def").is_empty(), "{}", stdout(&none));
    let one = f.scan(&["def", "Kind", "--def-kind", "enum", "--json=greeg"]);
    assert_eq!(json_records(&one, "def").len(), 1, "{}", stdout(&one));
}

#[test]
fn scan_def_matches_the_index_on_extracted_names() {
    let f = Fixture::new(&[
        (
            "shapes.rs",
            "pub enum Kind {\n    Round,\n    Flat { sides: u32 },\n}\npub struct Shape {\n    pub width: u32,\n    height: u32,\n}\n",
        ),
        (
            "config.py",
            "class Config:\n    retries = 3\n    label: str = \"x\"\n\nlimit: int = 10\ndouble = lambda x: x * 2\n\ndef configure(\n    a,\n    b,\n):\n    return a\n",
        ),
        (
            "emitter.ts",
            "export interface Emitter {\n  on(event: string): void;\n  title: string;\n}\nexport abstract class Base {\n  abstract run(): void;\n  count = 0;\n  emit(event: string, payload = defaults()) {\n    return payload;\n  }\n}\n",
        ),
        (
            "points.kt",
            "class Point(val x: Int, var y: Int) {\n    constructor(v: Int) : this(v, v)\n}\nclass Wide(\n    val a: Int,\n    val b: Int,\n)\n",
        ),
    ]);
    f.indexed();
    for file in ["shapes.rs", "config.py", "emitter.ts", "points.kt"] {
        let outline = f.run(&["outline", file, "--json=greeg"]);
        let mut names: Vec<String> = json_records(&outline, "symbol")
            .iter()
            .map(|s| s["name"].as_str().unwrap_or_default().to_string())
            .collect();
        names.sort();
        names.dedup();
        assert!(!names.is_empty(), "{file}: {}", stdout(&outline));
        for name in names {
            let args = ["def", &name, "--json=greeg", "--budget", "0"];
            let (indexed, scanned) = (def_places(&f.run(&args)), def_places(&f.scan(&args)));
            assert!(!indexed.is_empty(), "{file} {name}");
            assert_eq!(scanned, indexed, "{file} {name}: scan vs index");
        }
    }
}

#[test]
fn scan_def_relaxed_rung_reports_the_extracted_symbol() {
    let f = Fixture::new(&[
        ("a.rs", "struct LoadConfig {}\n"),
        ("b.rs", "fn caller() { load_config_x(); }\n"),
    ]);
    let o = f.scan(&[
        "def",
        "loadconfig",
        "--matching",
        "discover",
        "--json=greeg",
    ]);
    assert_eq!(
        footer(&o)["outcome"]["rung"],
        "case-insensitive",
        "{}",
        stdout(&o)
    );
    let defs = json_records(&o, "def");
    assert_eq!(defs.len(), 1, "{}", stdout(&o));
    assert_eq!(defs[0]["name"], "LoadConfig");
}

/// 250 files defining a `pub` `LoadConfig`, which only the extractor flags as exported.
fn relaxed_rung_def_over_250_files() -> Fixture {
    let f = Fixture::new(&[]);
    for i in 0..250 {
        w(
            &f.root.join(format!("src/f{i:03}.rs")),
            "pub struct LoadConfig {}\n",
        );
    }
    f
}

const RELAXED_DEF_ARGS: &[&str] = &[
    "def",
    "loadconfig",
    "--matching",
    "discover",
    "--budget",
    "0",
    "--json=greeg",
];

#[test]
fn scan_def_relaxed_rung_parses_at_most_200_files() {
    let f = relaxed_rung_def_over_250_files();
    let o = f.scan(RELAXED_DEF_ARGS);
    assert_eq!(
        footer(&o)["outcome"]["rung"],
        "case-insensitive",
        "{}",
        stdout(&o)
    );
    let defs = json_records(&o, "def");
    let parsed = defs
        .iter()
        .filter(|d| {
            d["flags"]
                .as_array()
                .is_some_and(|f| f.contains(&"exported".into()))
        })
        .count();
    assert_eq!((defs.len(), parsed), (250, 200), "{}", stdout(&o));
}

#[test]
fn scan_def_relaxed_rung_names_files_past_the_parse_limit_as_written() {
    let f = relaxed_rung_def_over_250_files();
    let o = f.scan(RELAXED_DEF_ARGS);
    let defs = json_records(&o, "def");
    let names: std::collections::BTreeSet<_> = defs.iter().map(|d| d["name"].to_string()).collect();
    assert_eq!(defs.len(), 250, "{}", stdout(&o));
    assert_eq!(
        names,
        ["\"LoadConfig\"".to_string()].into(),
        "{}",
        stdout(&o)
    );
}

#[test]
fn a_scan_refines_every_file_so_a_kind_filter_keeps_all_definitions() {
    let files: Vec<(String, &str)> = (0..250)
        .map(|i| (format!("src/m{i:03}.rs"), "pub struct Dup;\n"))
        .collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
    let f = Fixture::new(&refs);
    f.indexed();
    for o in [
        f.run(&[
            "def",
            "Dup",
            "--def-kind",
            "struct",
            "--budget",
            "0",
            "--json=greeg",
        ]),
        f.scan(&[
            "def",
            "Dup",
            "--def-kind",
            "struct",
            "--budget",
            "0",
            "--json=greeg",
        ]),
    ] {
        let defs = stdout(&o).matches(r#""type":"def""#).count();
        assert_eq!(defs, 250, "{}", stdout(&o).lines().last().unwrap_or(""));
    }
}

#[test]
fn a_kind_filter_keeps_a_definition_in_a_file_that_is_never_refined() {
    let f = Fixture::new(&[("src/m.min.js", "class Hidden {}\n")]);
    let o = f.run(&[
        "def",
        "Hidden",
        "--def-kind",
        "struct",
        "--budget",
        "0",
        "--no-index",
    ]);
    assert!(stdout(&o).contains("src/m.min.js"), "{}", stdout(&o));
    assert_eq!(o.status.code(), Some(0));
}

/// `(path, line, kind)` of each `def` record, in output order.
fn def_triples(o: &Output) -> Vec<(serde_json::Value, serde_json::Value, serde_json::Value)> {
    json_records(o, "def")
        .iter()
        .map(|d| {
            (
                d["path"]["text"].clone(),
                d["line"].clone(),
                d["kind"].clone(),
            )
        })
        .collect()
}

/// A file one byte over the 4 MiB default holding `body` on its first lines,
/// padded with blank lines so the index flags it huge.
fn huge_file_fixture(path: &str, body: &[u8]) -> Fixture {
    let mut bytes = body.to_vec();
    bytes.resize((4 << 20) + 1, b'\n');
    assert_eq!(bytes.len(), (4 << 20) + 1);
    let f = Fixture::new(&[]);
    w(&f.root.join(path), bytes);
    f
}

#[test]
fn indexed_def_kind_keeps_an_unrefined_hit_in_a_huge_file_as_in_a_scan() {
    let f = huge_file_fixture("src/big.min.js", b"// padding\nclass HugeHidden {}\n");
    f.indexed();
    let mut args = vec!["def", "HugeHidden", "--def-kind", "struct", "--budget", "0"];
    args.extend(RAISED);
    let mut found = Vec::new();
    for o in both(&f, &args) {
        assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
        let defs = def_triples(&o);
        assert_eq!(
            defs,
            [("src/big.min.js".into(), 2.into(), "fn".into())],
            "{}",
            stdout(&o)
        );
        found.push(defs);
    }
    assert_eq!(found[0], found[1]);
}

#[test]
fn indexed_def_kind_filters_a_refined_huge_file_as_in_a_scan() {
    let f = huge_file_fixture("huge.rs", b"// padding\npub struct HugeDup;\n");
    f.indexed();
    let mut args = vec!["def", "HugeDup", "--def-kind", "struct", "--budget", "0"];
    args.extend(RAISED);
    for o in both(&f, &args) {
        assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
        assert_eq!(
            def_triples(&o),
            [("huge.rs".into(), 2.into(), "struct".into())],
            "{}",
            stdout(&o)
        );
    }
}

#[test]
fn indexed_def_kind_drops_a_refined_huge_file_of_another_kind_as_in_a_scan() {
    let f = huge_file_fixture("huge.rs", b"// padding\npub struct HugeDup;\n");
    f.indexed();
    let mut args = vec!["def", "HugeDup", "--def-kind", "enum", "--budget", "0"];
    args.extend(RAISED);
    for o in both(&f, &args) {
        assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
        assert!(json_records(&o, "def").is_empty(), "{}", stdout(&o));
    }
}
