//! CLI contract and scan/index parity tests using isolated local fixtures.
//! No external corpus or ripgrep installation is required.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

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

fn w(p: &Path, body: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// A tree small enough to reason about and varied enough to exercise the
/// contract: two languages, a demoted test file, a vendored file, a generated
/// file, a binary file, an ignored directory, and identifiers that are
/// prefixes of one another (for `related`).
fn fixture() -> Fixture {
    let f = empty_fixture();
    let root = &f.root;

    w(
        &root.join("src/handler.rs"),
        "use crate::util::load_config;\n\
         \n\
         /// Handle one request.\n\
         pub fn handle_request(id: u32) -> u32 {\n\
         \x20   let cfg = load_config();\n\
         \x20   id + cfg\n\
         }\n\
         \n\
         pub fn handle_request_batch(ids: &[u32]) -> u32 {\n\
         \x20   ids.iter().map(|&i| handle_request(i)).sum()\n\
         }\n",
    );
    w(
        &root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n\
         \x20   // load_config reads nothing yet\n\
         \x20   7\n\
         }\n",
    );
    w(
        &root.join("app/views.py"),
        "def handle_request(request):\n\
         \x20   \"\"\"handle_request docstring.\"\"\"\n\
         \x20   return request\n",
    );
    w(
        &root.join("tests/test_handler.rs"),
        "#[test]\nfn handle_request_works() {\n    handle_request(1);\n}\n",
    );
    w(
        &root.join("vendor/lib/other.rs"),
        "pub fn handle_request() {}\n",
    );
    w(
        &root.join("src/generated/api.rs"),
        "// @generated DO NOT EDIT\npub fn handle_request() {}\n",
    );
    w(
        &root.join("docs/notes.md"),
        "handle_request is the entry.\n",
    );
    fs::write(root.join("bin.dat"), b"\x00\x01handle_request\x00").unwrap();
    w(&root.join("skipped/hidden.rs"), "fn handle_request() {}\n");
    w(&root.join(".gitignore"), "skipped/\n");
    f
}

/// An empty git work tree in a directory this fixture creates itself, so
/// `Drop` never removes one left behind by another run.
fn empty_fixture() -> Fixture {
    let base = loop {
        let base = std::env::temp_dir().join(format!(
            "greeg-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&base) {
            Ok(()) => break base,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("create fixture: {e}"),
        }
    };
    let root = base.join("tree");
    let index = base.join("index");
    // `.gitignore` only applies inside a git repository, as in ripgrep
    fs::create_dir_all(root.join(".git")).unwrap();
    Fixture { base, root, index }
}

/// greeg, isolated from the developer's config file (no file can exist under
/// `/dev/null`) and `GREEG_BUDGET`.
fn greeg() -> Command {
    let mut c = Command::new(BIN);
    c.env("GREEG_CONFIG_DIR", "/dev/null/greeg-config")
        .env_remove("GREEG_BUDGET");
    c
}

impl Fixture {
    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Output {
        greeg()
            .envs(env.iter().copied())
            .args(args)
            .arg("--no-session")
            .arg("--index-dir")
            .arg(&self.index)
            .current_dir(&self.root)
            .env("GREEG_STATS", "0")
            .env("GREEG_INDEX_DIR", &self.index)
            .output()
            .expect("run greeg")
    }

    /// stdout of a successful run, as text.
    fn out(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.code() == Some(0) || o.status.code() == Some(1),
            "greeg {args:?} exited {:?}\nstderr: {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// stdout of a run that could not read some path: exit status 2.
    fn out_unreadable(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert_eq!(
            o.status.code(),
            Some(2),
            "greeg {args:?} stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn err(&self, args: &[&str]) -> String {
        String::from_utf8_lossy(&self.run(args).stderr).into_owned()
    }

    /// Build the index and wait for it, so a test that wants the index path
    /// is not racing the background build.
    fn indexed(&self) -> &Self {
        // a build right after the fixture was written would list its
        // directories again at the first query
        settle(&self.root);
        let o = greeg()
            .args(["index", "--quiet", "--index-dir"])
            .arg(&self.index)
            .current_dir(&self.root)
            .env("GREEG_STATS", "0")
            .output()
            .expect("build index");
        assert!(o.status.success(), "index: {:?}", o.status);
        self
    }
}

/// `path:line` pairs from a parity-mode answer (`--budget 0`).
fn pairs(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, ':');
            let p = it.next()?;
            let n = it.next()?;
            n.parse::<u32>().ok()?;
            Some(format!("{p}:{n}"))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// the property: the index must not change the answer
// ---------------------------------------------------------------------------

/// The single assertion that catches most index bugs without pinning any
/// text: whatever the index does to candidate selection, ranking or freshness,
/// the set of matching lines must equal what a tree scan finds.
#[test]
fn an_indexed_answer_matches_a_scanned_one() {
    let f = fixture();
    f.indexed();
    for args in [
        vec!["handle_request"],
        vec!["-w", "handle_request"],
        vec!["-i", "HANDLE_REQUEST"],
        vec!["load_config"],
        vec!["-F", "fn handle_request(id: u32)"],
        vec!["handle_\\w+"],
        vec!["-t", "rs", "handle_request"],
        vec!["-g", "src/**", "handle_request"],
        vec!["--no-tests", "handle_request"],
        vec!["-x", "}"],
        vec!["nothing_matches_this"],
    ] {
        let mut indexed = args.clone();
        indexed.extend(["--budget", "0", "--no-ladder"]);
        let mut scanned = indexed.clone();
        scanned.push("--no-index");
        assert_eq!(
            pairs(&f.out(&indexed)),
            pairs(&f.out(&scanned)),
            "indexed and scanned answers differ for {args:?}"
        );
    }
}

/// ripgrep never filters a path named on the command line, only what is
/// below it: an indexed answer must agree with a scan on that.
#[test]
fn filters_do_not_apply_to_a_named_path_on_either_backend() {
    let f = empty_fixture();
    w(&f.root.join("src/a.rs"), "needle here\n");
    w(&f.root.join("src/b.py"), "needle there\n");
    w(&f.root.join("Cargo.toml"), "needle = 1\n");
    f.indexed();
    let both = |args: &[&str]| {
        let mut indexed = args.to_vec();
        indexed.push("--no-ladder");
        let mut scanned = indexed.clone();
        scanned.push("--no-index");
        let (i, s) = (f.run(&indexed), f.run(&scanned));
        assert_eq!(i.stdout, s.stdout, "{args:?}");
        assert_eq!(i.status.code(), s.status.code(), "{args:?}");
        (
            String::from_utf8_lossy(&i.stdout).into_owned(),
            i.status.code(),
        )
    };
    let (out, code) = both(&[
        "--budget",
        "0",
        "-g",
        "*.rs",
        "-e",
        "needle",
        "Cargo.toml",
        "src",
    ]);
    assert!(out.contains("Cargo.toml:1:needle = 1"), "{out}");
    assert!(out.contains("src/a.rs:1:needle here"), "{out}");
    assert_eq!(code, Some(0));
    let (out, code) = both(&["-l", "-t", "py", "-e", "needle", "src/a.rs"]);
    assert_eq!((out.as_str(), code), ("src/a.rs\n", Some(0)));
    let (out, code) = both(&["-l", "-g", "!src/", "-e", "needle", "src"]);
    assert_eq!((out.as_str(), code), ("src/a.rs\nsrc/b.py\n", Some(0)));
}

/// The same property across an edit: the freshness check must fold the
/// changed file in, whether or not the index was built before it.
#[test]
fn an_edit_is_visible_to_an_indexed_search() {
    let f = fixture();
    f.indexed();
    w(
        &f.root.join("src/late.rs"),
        "pub fn handle_request_late() -> u32 { 1 }\n",
    );
    let out = f.out(&["--budget", "0", "--no-ladder", "handle_request_late"]);
    assert!(out.contains("src/late.rs"), "new file missing:\n{out}");
    assert_eq!(
        pairs(&out),
        pairs(&f.out(&[
            "--budget",
            "0",
            "--no-ladder",
            "--no-index",
            "handle_request_late"
        ])),
    );
}

/// A path that changes between file and directory is indexed as what it is
/// now: the check finds the new entry under a name it already knew.
#[test]
fn a_path_that_changes_type_is_found_by_an_indexed_search() {
    let f = empty_fixture();
    w(&f.root.join("x/conf"), "needle_a\n");
    w(&f.root.join("y/mod/inner.txt"), "needle_a\n");
    f.indexed();
    fs::remove_file(f.root.join("x/conf")).unwrap();
    w(&f.root.join("x/conf/inner.txt"), "needle_b\n");
    fs::remove_dir_all(f.root.join("y/mod")).unwrap();
    w(&f.root.join("y/mod"), "needle_b\n");
    let args = ["-l", "--no-ladder", "needle_b"];
    let o = f.run(&args);
    let plain = f.run(&["-l", "--no-ladder", "--no-index", "needle_b"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(o.status.code(), plain.status.code());
    assert_eq!(o.stdout, plain.stdout);
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "x/conf/inner.txt\ny/mod\n"
    );
}

// ---------------------------------------------------------------------------
// footer contract
// ---------------------------------------------------------------------------

/// "A whole answer ... ends with just `N hits · M files`".
#[test]
fn a_complete_answer_has_a_terse_footer() {
    let f = fixture();
    let out = f.out(&["load_config", "src/util.rs"]);
    let footer = out
        .lines()
        .rfind(|l| l.contains(" hits · "))
        .unwrap_or_else(|| panic!("no footer in:\n{out}"));
    assert!(
        !footer.contains('/'),
        "a complete answer must not print shown/total: {footer:?}"
    );
    assert!(
        !footer.contains("tokens"),
        "a complete answer must not print the token estimate: {footer:?}"
    );
    assert!(
        !footer.contains("demoted"),
        "nothing was demoted here: {footer:?}"
    );
}

/// "`no hits` is bare" — when nothing was skipped. The fixture holds a binary
/// file, so the honest footer names it; searching only the text tree gives the
/// bare line. Both shapes are pinned here because the difference is the whole
/// rule.
#[test]
fn an_empty_answer_is_bare() {
    let f = fixture();
    // A ready index must not change these scan-specific footer assertions.
    f.indexed();
    let o = f.run(&["--no-index", "--no-ladder", "zzz_no_such_identifier", "src"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(1), "no match must exit 1");
    assert_eq!(
        out.lines().find(|l| !l.is_empty()).unwrap_or(""),
        "no hits",
        "with nothing skipped, the footer is the bare line, got:\n{out}"
    );
    assert!(
        !out.contains("escalation ladder"),
        "--no-ladder means the ladder never ran, so it cannot have failed:\n{out}"
    );
    // with a binary file in scope the footer says so, and says it once: the
    // zero terms are dropped
    let whole = f.out(&["--no-index", "--no-ladder", "zzz_no_such_identifier"]);
    let first = whole.lines().find(|l| !l.is_empty()).unwrap();
    assert_eq!(first, "no hits · skipped 1 binary", "{whole}");
}

/// When the budget cuts the answer, the footer must say so rather than look
/// complete: shown/total, and the token estimate.
#[test]
fn a_truncated_answer_says_what_was_cut() {
    let f = fixture();
    let out = f.out(&["--budget", "60", "handle_request"]);
    let footer = out
        .lines()
        .rfind(|l| l.contains(" hits · "))
        .unwrap_or_else(|| panic!("no footer in:\n{out}"));
    assert!(
        footer.contains('/'),
        "a cut answer must print shown/total: {footer:?}"
    );
    assert!(
        footer.contains("tokens"),
        "a cut answer must print the estimate: {footer:?}"
    );
}

/// Test, vendored and generated files are demoted, never hidden, and the
/// footer accounts for them.
#[test]
fn demoted_files_are_counted_not_hidden() {
    let f = fixture();
    let all = f.out(&["--budget", "0", "--no-ladder", "handle_request"]);
    for p in [
        "tests/test_handler.rs",
        "vendor/lib/other.rs",
        "src/generated/api.rs",
    ] {
        assert!(all.contains(p), "{p} must still be searched:\n{all}");
    }
    // a scan counts the skipped binary file, so its answer is not complete and
    // the footer names the demoted files; the index never holds that file
    let footer = f.err(&["--budget", "0", "--no-index", "handle_request"]);
    assert!(
        footer.contains("demoted"),
        "the footer must account for the demoted files: {footer:?}"
    );
    // ...and --no-tests removes them from the answer entirely
    let no_tests = f.out(&[
        "--budget",
        "0",
        "--no-ladder",
        "--no-tests",
        "handle_request",
    ]);
    assert!(!no_tests.contains("tests/test_handler.rs"), "{no_tests}");
    assert!(no_tests.contains("src/handler.rs"), "{no_tests}");
}

/// A binary file is skipped and the footer says how many, rather than
/// silently answering as if the tree held only text.
#[test]
fn a_skipped_binary_file_is_reported() {
    let f = fixture();
    let out = f.out(&["handle_request"]);
    assert!(
        !out.contains("bin.dat"),
        "binary content must not print:\n{out}"
    );
    let footer = out.lines().rfind(|l| l.contains(" hits · ")).unwrap();
    assert!(
        footer.contains("skipped 1 binary"),
        "the footer must count the skipped binary: {footer:?}"
    );
}

// ---------------------------------------------------------------------------
// ranked layout
// ---------------------------------------------------------------------------

/// A row that *is* a definition links to its parent, never to itself:
/// `handle_request  ‹ handle_request` is noise.
#[test]
fn a_definition_row_never_names_itself() {
    let f = fixture();
    for line in f.out(&["handle_request"]).lines() {
        if let Some((row, container)) = line.split_once('‹') {
            let name = container.trim();
            assert!(
                !(row.contains(" def ") && row.contains(&format!("fn {name}"))),
                "a definition row names its own definition: {line:?}"
            );
        }
    }
}

/// A bare identifier answers about the whole word; the longer identifiers
/// that contain it are named on `related` instead of taking answer rows.
#[test]
fn a_bare_identifier_answers_about_the_whole_word() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["handle_request"]);
    let related = out
        .lines()
        .find(|l| l.trim_start().starts_with("related"))
        .unwrap_or_else(|| panic!("no `related` line in:\n{out}"));
    assert!(
        related.contains("handle_request_batch"),
        "the longer identifier belongs on `related`: {related:?}"
    );
    assert!(
        !out.contains("handle_request_batch(ids"),
        "the longer identifier must not take an answer row:\n{out}"
    );
}

/// A bare identifier held only inside longer identifiers in the searched
/// scope is answered from those near-misses on the `exact` rung, as a scan
/// does, even when another file outside the scope holds the whole word.
#[test]
fn a_scoped_bare_identifier_falls_back_to_near_misses() {
    let f = empty_fixture();
    w(&f.root.join("a/one.rs"), "fn zeta() {}\n");
    w(
        &f.root.join("b/two.rs"),
        "fn zeta_new() {}\nlet x = zeta_new();\n",
    );
    f.indexed();

    let o = f.run(&["--matching", "exact", "--fresh", "stat", "zeta", "b"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(text.contains("b/two.rs"), "{text}");
    assert!(text.contains("fn zeta_new"), "{text}");
    assert!(text.contains("let x = zeta_new"), "{text}");
    let o = f.run(&[
        "--matching",
        "exact",
        "--fresh",
        "stat",
        "--json=greeg",
        "zeta",
        "b",
    ]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let footer = json_footer(&o.stdout);
    assert_eq!(footer["data"]["outcome"]["rung"], "exact");

    let cases: [&[&str]; 4] = [
        &["zeta", "b"],
        &["-g", "two.rs", "zeta"],
        &["-t", "rust", "zeta", "b"],
        &["--json=greeg", "zeta", "b"],
    ];
    for args in cases {
        let json = args.contains(&"--json=greeg");
        let run = |extra: &[&str]| {
            let mut a = args.to_vec();
            a.extend(extra);
            f.run(&a)
        };
        let indexed = run(&[]);
        assert_eq!(indexed.status.code(), Some(0), "{args:?}: {indexed:?}");
        let out = String::from_utf8_lossy(&indexed.stdout).into_owned();
        if json {
            let footer = json_footer(&indexed.stdout);
            assert_eq!(footer["data"]["outcome"]["rung"], "exact", "{args:?}");
            assert_eq!(footer["data"]["outcome"]["complete"], true, "{args:?}");
        } else {
            assert!(!out.contains("matched case-insensitive"), "{args:?}\n{out}");
        }
        assert!(out.contains("zeta_new();"), "{args:?}\n{out}");
        assert!(out.contains("fn zeta_new"), "{args:?}\n{out}");
        // same matches as a scan, compared in parity mode
        let parity = ["--budget", "0", "--no-ladder"];
        let plain: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| *a != "--json=greeg")
            .collect();
        let mut ia = plain.clone();
        ia.extend(parity);
        let mut sa = ia.clone();
        sa.push("--no-index");
        let (i, s) = (f.out(&ia), f.out(&sa));
        assert_eq!(pairs(&i), pairs(&s), "{args:?}");
        assert_eq!(
            pairs(&i),
            BTreeSet::from(["b/two.rs:1".to_string(), "b/two.rs:2".to_string()]),
            "{args:?}"
        );
        // the default budget plans from words, so compare that run too
        let mut ja = plain.clone();
        ja.push("--json=greeg");
        let mut js = ja.clone();
        js.push("--no-index");
        let (ji, js) = (f.run(&ja), f.run(&js));
        let (ji, js) = (match_lines(&ji.stdout), match_lines(&js.stdout));
        assert!(!ji.is_empty(), "{args:?}");
        assert_eq!(ji, js, "{args:?}");
    }
}

/// The `path:line` of every match record in a `--json=greeg` run.
fn match_lines(stdout: &[u8]) -> BTreeSet<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["type"] == "match")
        .map(|r| format!("{}:{}", r["data"]["path"]["text"], r["data"]["line_number"]))
        .collect()
}

/// The footer record of a `--json=greeg` run.
fn json_footer(stdout: &[u8]) -> serde_json::Value {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|r| r["type"] == "footer")
        .expect("a footer record")
}

// ---------------------------------------------------------------------------
// rg-shaped streams
// ---------------------------------------------------------------------------

/// `-l` and `-c` are pipe-safe: bare paths / `path:count` on stdout, footer
/// on stderr, never truncated by the budget. The hook rewrites
/// `rg -l … | xargs …`, so anything else on stdout breaks the pipe.
#[test]
fn files_and_count_modes_keep_ripgreps_shape() {
    let f = fixture();
    let l = f.out(&["-l", "handle_request"]);
    assert!(!l.is_empty());
    for line in l.lines() {
        assert!(
            f.root.join(line).exists(),
            "-l stdout must be bare paths, got {line:?}"
        );
    }
    assert!(
        f.err(&["-l", "handle_request"]).contains("hits"),
        "the -l footer belongs on stderr"
    );
    let c = f.out(&["-c", "handle_request"]);
    for line in c.lines() {
        let (p, n) = line.rsplit_once(':').unwrap_or_else(|| panic!("{line:?}"));
        assert!(f.root.join(p).exists(), "{line:?}");
        assert!(n.parse::<u32>().unwrap() > 0, "{line:?}");
    }
}

/// `--budget 0` is parity mode: `path:line:text` in path order, nothing else
/// on stdout.
#[test]
fn budget_zero_is_ripgrep_shaped_and_path_ordered() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["--budget", "0", "--no-ladder", "handle_request"]);
    let paths: Vec<&str> = out.lines().filter_map(|l| l.split(':').next()).collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "parity mode is path-ordered:\n{out}");
    assert!(
        out.lines().all(|l| l
            .split(':')
            .nth(1)
            .is_some_and(|n| n.parse::<u32>().is_ok())),
        "every parity-mode row is path:line:text:\n{out}"
    );
}

// A nonzero exit cannot prevent a pipeline from consuming incorrect stdout.
#[test]
fn machine_modes_do_not_emit_relaxed_matches() {
    let f = fixture();
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        for mode in [
            vec!["-l"],
            vec!["-c"],
            vec!["--mode", "files"],
            vec!["--mode", "count"],
            vec!["--budget", "0"],
        ] {
            for query in [
                vec!["LOAD_CONFIG"],
                vec!["-w", "load_conf"],
                vec!["LoadConfig"],
                vec!["load_confiq"],
            ] {
                let args: Vec<_> = backend.iter().chain(&mode).chain(&query).copied().collect();
                let out = f.run(&args);
                assert_eq!(out.status.code(), Some(1), "{args:?}");
                assert!(out.stdout.is_empty(), "{args:?}: {:?}", out.stdout);
                assert!(
                    !String::from_utf8_lossy(&out.stderr).contains("after the escalation ladder")
                );
            }
        }
        for query in ["LOAD_CONFIG", "LoadConfig", "load_confiq"] {
            let mut args = backend.clone();
            args.extend(["--json=greeg", query]);
            let out = f.run(&args);
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            let records: Vec<serde_json::Value> = String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert!(!records.iter().any(|r| r["type"] == "match"), "{args:?}");
            let footer = records.iter().find(|r| r["type"] == "footer").unwrap();
            assert_eq!(footer["data"]["outcome"]["total"], 0);
            assert_eq!(footer["data"]["outcome"]["rung"], "exact");
        }
    }
}

#[test]
fn matching_policy_is_explicit_and_keeps_the_legacy_opt_out() {
    let f = fixture();
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut exact = backend.clone();
        exact.extend(["--matching", "exact", "LOAD_CONFIG"]);
        let out = f.run(&exact);
        assert_eq!(out.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("src/util.rs"));

        let mut legacy = backend.clone();
        legacy.extend(["--no-ladder", "LOAD_CONFIG"]);
        assert_eq!(f.run(&legacy).stdout, out.stdout);

        for mode in [
            vec!["-l"],
            vec!["-c"],
            vec!["--budget", "0"],
            vec!["--json=greeg"],
        ] {
            let mut args = backend.clone();
            args.extend(mode);
            args.extend(["--matching", "discover", "LOAD_CONFIG"]);
            let out = f.run(&args);
            assert_eq!(out.status.code(), Some(1), "relaxed matches still exit 1");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("src/util.rs"),
                "{args:?}"
            );
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(all.contains("case-insensitive"), "{args:?}: {all}");
        }
    }
    for args in [
        vec!["--matching", "discover", "--no-ladder", "load_config"],
        vec!["--no-ladder", "--matching", "exact", "load_config"],
        vec!["--matching", "unknown", "load_config"],
    ] {
        let out = f.run(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn exact_policy_preserves_requested_case_and_word_semantics() {
    let f = fixture();
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        for flags in [
            vec!["-i", "LOAD_CONFIG"],
            vec!["-w", "load_config"],
            vec!["-S", "load_config"],
        ] {
            let mut args = backend.clone();
            args.extend(flags);
            args.extend(["-l", "--sort", "path"]);
            let default = f.run(&args);
            assert_eq!(default.status.code(), Some(0), "{args:?}");
            args.extend(["--matching", "exact"]);
            assert_eq!(default.stdout, f.run(&args).stdout);
            args.pop();
            args.push("discover");
            assert_eq!(default.stdout, f.run(&args).stdout);
            assert_eq!(
                String::from_utf8(default.stdout).unwrap(),
                "src/handler.rs\nsrc/util.rs\n"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// exit codes and flags
// ---------------------------------------------------------------------------

#[test]
fn exit_codes_follow_ripgrep() {
    let f = fixture();
    assert_eq!(
        f.run(&["handle_request"]).status.code(),
        Some(0),
        "match → 0"
    );
    assert_eq!(
        f.run(&["--no-ladder", "zzz_no_such_identifier"])
            .status
            .code(),
        Some(1),
        "no match → 1"
    );
    assert_eq!(
        f.run(&["handle_request", "no/such/path.rs"]).status.code(),
        Some(2),
        "unreadable path → 2"
    );
    assert_eq!(f.run(&["("]).status.code(), Some(2), "bad regex → 2");
}

/// A flag greeg cannot honour must fail loudly rather than answer without it:
/// `-a`/`-uuu` ask for binary files the index never holds.
#[test]
fn flags_that_cannot_be_honoured_are_rejected() {
    let f = fixture();
    for args in [
        vec!["-a", "handle_request"],
        vec!["--text", "handle_request"],
        vec!["-uuu", "handle_request"],
    ] {
        let o = f.run(&args);
        assert_eq!(o.status.code(), Some(2), "{args:?} must exit 2");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("binary"), "{args:?} must say why: {err:?}");
    }
    // -u and -uu widen the file set, not the bytes, and stay supported
    let o = f.run(&["-uu", "--budget", "0", "--no-ladder", "handle_request"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("skipped/hidden.rs"),
        "-uu must reach the ignored directory"
    );
}

/// Cosmetic ripgrep flags are accepted and ignored, because the output they
/// ask for is the output greeg gives. The hook depends on this.
#[test]
fn cosmetic_flags_are_accepted() {
    let f = fixture();
    let plain = f.out(&["--budget", "0", "--no-ladder", "handle_request"]);
    for extra in [
        vec!["-N"],
        vec!["-H"],
        vec!["--no-heading"],
        vec!["--column"],
        vec!["--color", "never"],
        vec!["--trim"],
    ] {
        let mut args = extra.clone();
        args.extend(["--budget", "0", "--no-ladder", "handle_request"]);
        assert_eq!(f.out(&args), plain, "{extra:?} changed the answer");
    }
}

/// A file named on the command line is searched even when the ignore rules
/// hide it: ripgrep does not filter its roots, and neither does greeg.
#[test]
fn an_explicit_path_beats_the_ignore_rules() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["--budget", "0", "handle_request", "skipped/hidden.rs"]);
    assert!(
        out.contains("skipped/hidden.rs"),
        "an explicitly named ignored file must be searched:\n{out}"
    );
}

// ---------------------------------------------------------------------------
// verbs
// ---------------------------------------------------------------------------

/// `def` finds the definition and prefers the source one over the demoted
/// copies in tests, vendor and generated code.
#[test]
fn def_prefers_the_source_definition() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["def", "load_config"]);
    assert!(out.contains("src/util.rs"), "{out}");
    let first = out
        .lines()
        .find(|l| l.contains(".rs") || l.contains(".py"))
        .unwrap_or_else(|| panic!("no rows in:\n{out}"));
    assert!(
        !first.contains("vendor/") && !first.contains("tests/"),
        "a demoted definition ranked first: {first:?}"
    );
}

#[test]
fn def_exact_honors_case_flags_on_both_backends() {
    let f = fixture();
    w(
        &f.root.join("src/case_variants.rs"),
        "pub fn LOAD_CONFIG() {}\npub fn café() {}\npub fn CAFÉ() {}\n",
    );
    w(
        &f.root.join("src/módulo.rs"),
        "//! Module without a named definition.\n",
    );
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        for (flags, name, expected) in [
            (vec!["-i"], "Load_Config", 2),
            (vec!["-i"], "load_config", 2),
            (vec!["-S"], "load_config", 2),
            (vec!["-S"], "LOAD_CONFIG", 1),
            (vec!["-i", "-s"], "Load_Config", 0),
            (vec!["-S", "-s"], "Load_Config", 0),
            (vec![], "load_config", 1),
            (vec!["-i"], "LoadConfig", 0),
            (vec!["-i"], "load_confiq", 0),
            (vec!["-i"], "café", 2),
            (vec!["-S"], "café", 2),
            (vec!["-S"], "CAFÉ", 1),
        ] {
            let mut args = vec!["def", name, "--matching", "exact"];
            args.extend(&backend);
            args.extend(flags);
            let out = f.run(&args);
            assert_eq!(
                out.status.code(),
                Some(if expected == 0 { 1 } else { 0 }),
                "{args:?}"
            );
            assert!(out.stderr.is_empty(), "{args:?}: {:?}", out.stderr);
            args.push("--json=greeg");
            let out = f.run(&args);
            let records: Vec<serde_json::Value> = String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                records.iter().filter(|r| r["type"] == "def").count(),
                expected,
                "{args:?}: {records:?}"
            );
            let footer = &records.last().unwrap()["data"];
            assert_eq!(footer["outcome"]["rung"], "exact", "{args:?}");
            assert_eq!(footer["suggestions"], serde_json::json!([]));
            assert_eq!(
                footer["outcome"]["source"],
                if backend[0] == "--no-index" || !name.is_ascii() {
                    "scan"
                } else {
                    "index"
                }
            );
        }
    }
    let module = f.run(&["def", "módulo", "--matching", "exact", "--json=greeg"]);
    assert!(String::from_utf8_lossy(&module.stdout).contains("src/módulo.rs"));
}

/// `show FILE:LINE` prints the definition enclosing a line, whole — the read
/// the agent would otherwise guess at with `sed -n`.
#[test]
fn show_prints_the_enclosing_definition() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["show", "src/handler.rs:6"]);
    assert!(out.contains("pub fn handle_request(id: u32)"), "{out}");
    assert!(out.contains("id + cfg"), "the whole body:\n{out}");
    assert!(
        !out.contains("handle_request_batch"),
        "only the enclosing definition:\n{out}"
    );
}

/// `refs` groups by kind, and the call in another file is one of them.
#[test]
fn refs_finds_the_call_site() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["refs", "load_config"]);
    assert!(
        out.contains("src/handler.rs"),
        "the caller is missing:\n{out}"
    );
    assert!(
        out.contains("src/util.rs"),
        "the definition is missing:\n{out}"
    );
}

/// The escalation ladder reports the rung it used rather than answering as if
/// the query had matched as asked.
#[test]
fn the_ladder_reports_the_rung_it_used() {
    let f = fixture();
    f.indexed();
    let out = f.out(&["LOAD_CONFIG"]);
    assert!(
        out.contains("src/util.rs"),
        "the ladder should find it:\n{out}"
    );
    assert!(
        out.contains("case-insensitive"),
        "the footer must name the rung:\n{out}"
    );
}

/// stdin is searched like ripgrep when it is a pipe, with no footer.
#[test]
fn stdin_is_searched_like_ripgrep() {
    use std::io::Write;
    use std::process::Stdio;
    let mut c = greeg()
        .args(["--no-session", "alpha"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GREEG_STATS", "0")
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(b"alpha\nbeta\n").unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "alpha");
}

/// `--max-bytes` keeps stdin's first lines and says so on stderr.
#[test]
fn stdin_keeps_the_lines_max_bytes_allows() {
    use std::io::Write;
    use std::process::Stdio;
    let mut c = greeg()
        .args(["--no-session", "--max-bytes", "20", "alpha"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GREEG_STATS", "0")
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all("alpha 1\nalpha 2\nalpha 3\nalpha 4\n".as_bytes())
        .unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout), "alpha 1\nalpha 2\n");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("2/4 hits") && err.contains("cut by --max-bytes"),
        "{err}"
    );
    assert_eq!(o.status.code(), Some(0));
}

#[test]
fn stdin_with_utf8_bom_matches_anchored_first_line() {
    use std::io::Write;
    use std::process::Stdio;
    let mut c = greeg()
        .args(["--no-session", "^foo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GREEG_STATS", "0")
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(b"\xEF\xBB\xBFfoo bar\nfoo baz\n")
        .unwrap();
    let o = c.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("foo bar"), "{out}");
    assert!(out.contains("foo baz"), "{out}");
    assert_eq!(o.status.code(), Some(0));
}

#[test]
fn stdin_does_not_silently_accept_discovery() {
    use std::io::Write;
    use std::process::Stdio;
    for flags in [
        vec![],
        vec!["--matching", "exact"],
        vec!["--matching", "discover"],
    ] {
        let mut child = greeg()
            .args(["--no-session", "ALPHA"])
            .args(&flags)
            .env("GREEG_STATS", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        if !flags.contains(&"discover") {
            input.write_all(b"alpha\n").unwrap();
        }
        drop(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.status.code(),
            Some(if flags.contains(&"discover") { 2 } else { 1 })
        );
    }
}

#[cfg(unix)]
#[test]
fn output_failure_overrides_an_exact_match() {
    use std::process::Stdio;

    let f = fixture();
    let mut c = greeg();
    c.args(["--no-session", "--no-index", "-l", "load_config", "."])
        .current_dir(&f.root)
        .env("GREEG_STATS", "0")
        .stderr(Stdio::piped());
    stdout_fails_to_write(&mut c, &f.base.join("out"));
    let output = c.output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!output.stderr.is_empty());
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
            let one = libc::rlimit {
                rlim_cur: 1,
                rlim_max: libc::RLIM_INFINITY,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &one) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// `greeg … | head`: the reader leaving ends the run as it ends grep, by
/// SIGPIPE and without a message; not a success, since nothing was delivered.
#[cfg(unix)]
#[test]
fn a_closed_reader_ends_the_run_quietly() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    let f = fixture();
    // Shut the socket for writing instead of closing the reader: on macOS
    // `pair()` sets close-on-exec after creating the descriptors, so a test
    // spawning concurrently can inherit the reader and keep the pipe whole.
    let (writer, _reader) = UnixStream::pair().unwrap();
    writer.shutdown(std::net::Shutdown::Write).unwrap();
    let output = greeg()
        .args(["--no-session", "--no-index", "-l", "load_config", "."])
        .current_dir(&f.root)
        .env("GREEG_STATS", "0")
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGPIPE), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

// ---------------------------------------------------------------------------
// index identity
// ---------------------------------------------------------------------------

/// Every file under `dir` outside `skip`, relative path → bytes.
fn files_under(dir: &Path, skip: &[&Path]) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if skip.iter().any(|s| p.starts_with(s)) {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((
                    p.strip_prefix(dir).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

fn generation(layout: &Path) -> u64 {
    let m: serde_json::Value =
        serde_json::from_slice(&fs::read(layout.join("manifest")).unwrap()).unwrap();
    m["generation"].as_u64().unwrap()
}

/// Releases before 0.8 keep their index at the top of the directory. This
/// build lives in its own `v<N>-<key>/` beside it and never touches those
/// files, so an old and a new binary on one repository neither rebuild nor
/// delete each other's index.
#[test]
fn an_older_layout_in_the_same_directory_is_left_alone() {
    let f = fixture();
    w(&f.index.join("manifest"), r#"{"format":5,"generation":3}"#);
    w(
        &f.index.join("files.3.bin"),
        "an older release's file table",
    );
    w(&f.index.join("grams.2.bin"), "an older generation");
    w(&f.index.join("delta/0001.bin"), "an older delta");
    let layout = greeg_index::format_dir(&f.index);
    let session = f.index.join("session");
    let before = files_under(&f.index, &[&layout, &session]);
    f.indexed();
    let built = generation(&layout);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let args = ["--fresh", "stat", "--budget", "0", "load_config"];
    let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "load_config"]));
    assert_eq!(pairs(&f.out(&args)), scanned);
    assert_eq!(pairs(&f.out(&args)), scanned);
    assert_eq!(generation(&layout), built, "a query rebuilt the index");
    assert_eq!(files_under(&f.index, &[&layout, &session]), before);
    let owner = fs::read_to_string(layout.join("OWNER")).unwrap();
    assert_eq!(
        owner,
        format!(
            "greeg {} {}\n",
            env!("CARGO_PKG_VERSION"),
            greeg_index::FORMAT_VERSION
        )
    );
}

/// An index directory shared by two roots (`--index-dir`) answers only for
/// the root it was built for, even with freshness checks off.
#[test]
fn an_index_built_for_another_root_is_not_used() {
    let a = fixture();
    a.indexed();
    let b = fixture();
    w(&b.root.join("src/only_b.rs"), "fn bravo_only() {}\n");
    let o = greeg()
        .args([
            "--no-session",
            "--fresh",
            "none",
            "--budget",
            "0",
            "bravo_only",
        ])
        .arg("--index-dir")
        .arg(&a.index)
        .current_dir(&b.root)
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    assert_eq!(
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).into_owned()
        ),
        (Some(0), "src/only_b.rs:1:fn bravo_only() {}\n".into()),
        "{o:?}"
    );
}

/// `greeg index --check` from another root refuses the index instead of
/// publishing that root's changes into it.
#[test]
fn a_check_from_another_root_leaves_the_index_alone() {
    let a = fixture();
    a.indexed();
    let layout = greeg_index::format_dir(&a.index);
    let before = files_under(&layout, &[]);
    let b = fixture();
    w(&b.root.join("src/only_b.rs"), "fn bravo_only() {}\n");
    let o = greeg()
        .args(["index", "--check", "--index-dir"])
        .arg(&a.index)
        .current_dir(&b.root)
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    assert!(!o.status.success(), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("built for another root"),
        "{o:?}"
    );
    assert_eq!(files_under(&layout, &[]), before);
}

/// Write `names` (raw bytes, `/`-separated) below `root`, each holding `body`.
fn byte_tree(root: &Path, names: &[&[u8]], body: &str) {
    use std::os::unix::ffi::OsStrExt;
    for n in names {
        let p = root.join(std::ffi::OsStr::from_bytes(n));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
}

/// The `path` of every `event` line of a JSON answer, sorted (`--sort`
/// does not apply to JSON).
fn json_paths(stdout: &[u8], event: &str) -> Vec<serde_json::Value> {
    let mut v: Vec<serde_json::Value> = String::from_utf8(stdout.to_vec())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == event)
        .map(|v| v["data"]["path"].clone())
        .collect();
    v.sort_by_key(|p| p.to_string());
    v
}

/// Which backend answered, from the JSON footer's outcome.
fn source(stdout: &[u8]) -> String {
    let last: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(stdout).lines().last().unwrap()).unwrap();
    last["data"]["outcome"]["source"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn file_lists_name_every_path_byte_for_byte() {
    let f = empty_fixture();
    let mut names: Vec<&[u8]> = vec![
        b"a\\b.txt",
        b"-lead.txt",
        b"co:lon.txt",
        b"tab\tname.txt",
        b"new\nline.txt",
        b"sp ace.txt",
        b"back\\slash/in.txt",
        "caf\u{e9}.txt".as_bytes(),
    ];
    byte_tree(&f.root, &names, "pathneedle\n");
    names.sort();
    let listed: Vec<u8> = names.iter().flat_map(|n| [*n, b"\n"].concat()).collect();
    let parity: Vec<u8> = names
        .iter()
        .flat_map(|n| [*n, b":1:pathneedle\n"].concat())
        .collect();
    f.indexed();
    for backend in [&[][..], &["--no-index"][..]] {
        let run = |args: &[&str]| {
            let o = f.run(&[args, backend].concat());
            assert_eq!(o.status.code(), Some(0), "{args:?} {backend:?}: {o:?}");
            o.stdout
        };
        assert_eq!(
            run(&["-l", "--sort", "path", "pathneedle"]),
            listed,
            "{backend:?}"
        );
        assert_eq!(
            run(&["--budget", "0", "--sort", "path", "pathneedle"]),
            parity,
            "{backend:?}"
        );
        let json = run(&["--json=greeg", "pathneedle"]);
        let want: Vec<serde_json::Value> = names
            .iter()
            .map(|n| serde_json::json!({"text": std::str::from_utf8(n).unwrap()}))
            .collect();
        let mut want = want;
        want.sort_by_key(|p| p.to_string());
        assert_eq!(json_paths(&json, "begin"), want, "{backend:?}");
        assert_eq!(
            source(&json),
            if backend.is_empty() { "index" } else { "scan" }
        );
        // headers are read, not reopened: control bytes are escaped there
        let ranked = String::from_utf8(run(&["pathneedle"])).unwrap();
        assert!(ranked.contains("\ntab\\x09name.txt\n"), "{ranked}");
        assert!(ranked.contains("\nnew\\x0Aline.txt\n"), "{ranked}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_non_utf8_file_name_round_trips_through_the_index() {
    let f = empty_fixture();
    byte_tree(&f.root, &[b"caf\xff.txt", b"d\xfe/x.txt"], "needle\n");
    // enough other files that one edit is refreshed, not rebuilt
    for i in 0..100 {
        w(&f.root.join(format!("filler/f{i:03}.txt")), "filler\n");
    }
    f.indexed();
    for backend in [&[][..], &["--no-index"][..]] {
        let run = |args: &[&str]| f.run(&[args, backend].concat()).stdout;
        assert_eq!(
            run(&["--budget", "0", "--sort", "path", "needle"]),
            b"caf\xff.txt:1:needle\nd\xfe/x.txt:1:needle\n",
            "{backend:?}"
        );
        assert_eq!(
            run(&["-l", "--sort", "path", "needle"]),
            b"caf\xff.txt\nd\xfe/x.txt\n"
        );
        let json = run(&["--json=greeg", "needle"]);
        assert_eq!(
            json_paths(&json, "begin"),
            [
                serde_json::json!({"bytes": "Y2Fm/y50eHQ="}),
                serde_json::json!({"bytes": "ZP4veC50eHQ="})
            ]
        );
        assert_eq!(
            source(&json),
            if backend.is_empty() { "index" } else { "scan" }
        );
        let ranked = String::from_utf8(run(&["needle"])).unwrap();
        assert!(ranked.contains("caf\\xFF.txt\n"), "{ranked}");
    }
    // an edit is answered from disk, then from the delta it published
    std::thread::sleep(std::time::Duration::from_millis(300));
    byte_tree(&f.root, &[b"caf\xff.txt"], "needle\nfreshterm\n");
    for _ in 0..2 {
        assert_eq!(
            f.run(&["--budget", "0", "freshterm"]).stdout,
            b"caf\xff.txt:2:freshterm\n"
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let json = f.run(&["--json=greeg", "freshterm"]).stdout;
    assert_eq!(source(&json), "index");
    assert_eq!(
        json_paths(&json, "begin"),
        [serde_json::json!({"bytes": "Y2Fm/y50eHQ="})]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn skipped_entries_with_non_utf8_names_keep_coverage_known() {
    let f = empty_fixture();
    byte_tree(&f.root, &[b".h\xff.txt", b"seen.txt"], "needle\n");
    f.indexed();
    let args = ["--json=greeg", "-g", "*.txt", "needle"];
    let json = f.run(&args).stdout;
    assert_eq!(source(&json), "index", "the skipped record lists the name");
    assert_eq!(
        json_paths(&json, "begin"),
        json_paths(
            &f.run(&[&args[..], &["--no-index"]].concat()).stdout,
            "begin"
        )
    );
    assert_eq!(json_paths(&json, "begin").len(), 2);
}

#[test]
fn verb_json_paths_name_the_file_exactly() {
    let f = empty_fixture();
    let names: Vec<(&[u8], serde_json::Value)> = vec![
        (b"tab\tdefs.rs", serde_json::json!({"text": "tab\tdefs.rs"})),
        // APFS refuses names that are not UTF-8
        #[cfg(target_os = "linux")]
        (b"caf\xff.rs", serde_json::json!({"bytes": "Y2Fm/y5ycw=="})),
    ];
    for (n, _) in &names {
        byte_tree(&f.root, &[n], "pub fn exact_path_fn() {}\n");
    }
    f.indexed();
    for backend in [&[][..], &["--no-index"][..]] {
        let o = f.run(&[&["def", "exact_path_fn", "--json=greeg"][..], backend].concat());
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        let mut want: Vec<_> = names.iter().map(|(_, p)| p.clone()).collect();
        want.sort_by_key(|p| p.to_string());
        let mut got: Vec<serde_json::Value> = String::from_utf8(o.stdout)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "def")
            .map(|v| v["data"]["path"].clone())
            .collect();
        got.sort_by_key(|p| p.to_string());
        assert_eq!(got, want, "{backend:?}");
    }
}

/// Several `-F -e` literals are escaped before they are joined into one regex,
/// so `>`, `->` and non-ASCII symbols keep their literal meaning.
#[test]
fn fixed_literals_joined_with_e_match_literally() {
    let f = empty_fixture();
    w(
        &f.root.join("a.rs"),
        "fn f(x: &T) -> u8 { 0 }\nlet g = |x| => x;\nif a <= b { }\nlet v: Vec<u8> = Vec::new();\n",
    );
    w(&f.root.join("b.txt"), "word only\n");
    f.indexed();
    let cases: [(&[&str], &str); 3] = [
        (&["-F", "-e", "Vec<u8>", "-e", "zzz", "-l"], "a.rs\n"),
        (&["-F", "-e", "->", "-e", "=>", "-l"], "a.rs\n"),
        (&["-F", "-e", "a—b", "-e", "word", "-l"], "b.txt\n"),
    ];
    for backend in [&[][..], &["--no-index"][..]] {
        for (args, want) in cases {
            let o = f.run(&[args, backend].concat());
            assert_eq!(o.status.code(), Some(0), "{args:?} {backend:?}: {o:?}");
            assert_eq!(
                String::from_utf8(o.stdout).unwrap(),
                want,
                "{args:?} {backend:?}"
            );
        }
    }
}

/// A build killed at any point never changes an answer: the next query
/// answers as a scan does, including files added since, and the next build
/// publishes.
#[test]
fn a_build_killed_partway_never_changes_an_answer() {
    let f = empty_fixture();
    for i in 0..3000 {
        w(
            &f.root.join(format!("d{:02}/f{i:04}.rs", i % 40)),
            &format!(
                "pub fn f{i}() -> u32 {{\n    {i}\n}}\n// needle {}\n",
                i % 7
            ),
        );
    }
    let answers = |f: &Fixture| {
        let scan = f.out(&["-l", "--sort", "path", "needle 3", "--no-index"]);
        let indexed = f.out(&["-l", "--sort", "path", "needle 3"]);
        (scan, indexed)
    };
    for (round, delay_ms) in [0u64, 2, 5, 10, 20, 40, 80, 160].into_iter().enumerate() {
        w(&f.root.join(format!("new/n{round}.rs")), "// needle 3\n");
        let mut build = greeg()
            .args(["index", "--quiet", "--no-session", "--index-dir"])
            .arg(&f.index)
            .current_dir(&f.root)
            .env("GREEG_STATS", "0")
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        let _ = build.kill();
        build.wait().unwrap();
        let (scan, indexed) = answers(&f);
        assert!(scan.contains(&format!("new/n{round}.rs")), "{scan}");
        assert_eq!(indexed, scan, "killed after {delay_ms} ms");
    }
    f.indexed();
    let (scan, indexed) = answers(&f);
    assert_eq!(indexed, scan, "after a full build");
    let check = f.run(&["index", "--check"]);
    let text = String::from_utf8_lossy(&check.stdout).into_owned()
        + &String::from_utf8_lossy(&check.stderr);
    assert!(text.contains("rebuild none"), "{text}");
}

fn json_rg(f: &Fixture, args: &[&str]) -> (Option<i32>, String) {
    let mut a = vec!["--json=rg", "--no-index"];
    a.extend_from_slice(args);
    let o = f.run(&a);
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

/// The summary without its elapsed times, which no two runs share.
fn without_elapsed(line: &str) -> String {
    let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
    let d = &mut v["data"];
    d.as_object_mut().unwrap().shift_remove("elapsed_total");
    d["stats"].as_object_mut().unwrap().shift_remove("elapsed");
    v.to_string()
}

/// `--json=rg` writes ripgrep's records and nothing else, in ripgrep's
/// coordinates: past a UTF-8 BOM, in UTF-16 decoded, with `{"bytes"}` for a
/// line that is not UTF-8. The expected records are ripgrep 15's output.
#[test]
fn json_rg_writes_ripgreps_records() {
    let f = empty_fixture();
    fs::write(f.root.join("a.txt"), "a needle\nb\nneedle needle\n").unwrap();
    fs::write(f.root.join("bad.txt"), b"inv\xffneedle\n").unwrap();
    fs::write(f.root.join("bom.txt"), b"\xef\xbb\xbfx\nneedle\n").unwrap();
    fs::write(
        f.root.join("u16.txt"),
        b"\xff\xfen\x00e\x00e\x00d\x00l\x00e\x00\n\x00",
    )
    .unwrap();
    let (code, out) = json_rg(
        &f,
        &[
            "-B", "1", "needle", "a.txt", "bad.txt", "bom.txt", "u16.txt",
        ],
    );
    assert_eq!(code, Some(0));
    let lines: Vec<&str> = out.lines().collect();
    let want = [
        r#"{"type":"begin","data":{"path":{"text":"a.txt"}}}"#,
        r#"{"type":"match","data":{"path":{"text":"a.txt"},"lines":{"text":"a needle\n"},"line_number":1,"absolute_offset":0,"submatches":[{"match":{"text":"needle"},"start":2,"end":8}]}}"#,
        r#"{"type":"context","data":{"path":{"text":"a.txt"},"lines":{"text":"b\n"},"line_number":2,"absolute_offset":9,"submatches":[]}}"#,
        r#"{"type":"match","data":{"path":{"text":"a.txt"},"lines":{"text":"needle needle\n"},"line_number":3,"absolute_offset":11,"submatches":[{"match":{"text":"needle"},"start":0,"end":6},{"match":{"text":"needle"},"start":7,"end":13}]}}"#,
        r#"{"type":"end","data":{"path":{"text":"a.txt"},"binary_offset":null,"stats":{"elapsed":{"secs":0,"nanos":0,"human":"0.000000s"},"searches":1,"searches_with_match":1,"bytes_searched":25,"bytes_printed":584,"matched_lines":2,"matches":3}}}"#,
        r#"{"type":"begin","data":{"path":{"text":"bad.txt"}}}"#,
        r#"{"type":"match","data":{"path":{"text":"bad.txt"},"lines":{"bytes":"aW52/25lZWRsZQo="},"line_number":1,"absolute_offset":0,"submatches":[{"match":{"text":"needle"},"start":4,"end":10}]}}"#,
        r#"{"type":"end","data":{"path":{"text":"bad.txt"},"binary_offset":null,"stats":{"elapsed":{"secs":0,"nanos":0,"human":"0.000000s"},"searches":1,"searches_with_match":1,"bytes_searched":11,"bytes_printed":239,"matched_lines":1,"matches":1}}}"#,
        r#"{"type":"begin","data":{"path":{"text":"bom.txt"}}}"#,
        r#"{"type":"context","data":{"path":{"text":"bom.txt"},"lines":{"text":"x\n"},"line_number":1,"absolute_offset":0,"submatches":[]}}"#,
        r#"{"type":"match","data":{"path":{"text":"bom.txt"},"lines":{"text":"needle\n"},"line_number":2,"absolute_offset":2,"submatches":[{"match":{"text":"needle"},"start":0,"end":6}]}}"#,
        r#"{"type":"end","data":{"path":{"text":"bom.txt"},"binary_offset":null,"stats":{"elapsed":{"secs":0,"nanos":0,"human":"0.000000s"},"searches":1,"searches_with_match":1,"bytes_searched":9,"bytes_printed":358,"matched_lines":1,"matches":1}}}"#,
        r#"{"type":"begin","data":{"path":{"text":"u16.txt"}}}"#,
        r#"{"type":"match","data":{"path":{"text":"u16.txt"},"lines":{"text":"needle\n"},"line_number":1,"absolute_offset":0,"submatches":[{"match":{"text":"needle"},"start":0,"end":6}]}}"#,
        r#"{"type":"end","data":{"path":{"text":"u16.txt"},"binary_offset":null,"stats":{"elapsed":{"secs":0,"nanos":0,"human":"0.000000s"},"searches":1,"searches_with_match":1,"bytes_searched":7,"bytes_printed":229,"matched_lines":1,"matches":1}}}"#,
    ];
    assert_eq!(lines[..want.len()], want[..], "{out}");
    assert_eq!(lines.len(), want.len() + 1, "{out}");
    assert_eq!(
        without_elapsed(lines[want.len()]),
        r#"{"data":{"stats":{"bytes_printed":1410,"bytes_searched":52,"matched_lines":5,"matches":6,"searches":4,"searches_with_match":4}},"type":"summary"}"#
    );
    assert!(
        lines[want.len()].starts_with(r#"{"data":{"elapsed_total":{"human":"#),
        "{out}"
    );
}

/// `--json=rg` keeps ripgrep's semantics: every match whatever the budget,
/// `-l` and `-c` as text, exit 1 without a match; `--budget`, commands and
/// `-U`, whose records it cannot match, refuse it.
#[test]
fn json_rg_keeps_ripgreps_semantics() {
    let f = empty_fixture();
    let body: String = (0..400).map(|i| format!("needle {i}\n")).collect();
    fs::write(f.root.join("a.txt"), body).unwrap();
    let (code, out) = json_rg(&f, &["needle"]);
    assert_eq!(code, Some(0));
    assert_eq!(out.matches(r#""type":"match""#).count(), 400);
    assert!(
        !out.contains(r#""type":"footer""#) && !out.contains(r#""kind""#),
        "{out}"
    );
    assert_eq!(json_rg(&f, &["-l", "needle"]), (Some(0), "a.txt\n".into()));
    assert_eq!(
        json_rg(&f, &["-c", "needle"]),
        (Some(0), "a.txt:400\n".into())
    );
    let (code, out) = json_rg(&f, &["zzz"]);
    assert_eq!(code, Some(1));
    assert!(
        out.starts_with(r#"{"data":"#) && out.lines().count() == 1,
        "{out}"
    );
    for args in [
        &["--budget", "10", "needle"][..],
        &["def", "needle"][..],
        &["-U", "needle"][..],
    ] {
        let (code, out) = json_rg(&f, args);
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}");
    }
}

/// `--json=rg` keeps every occurrence on a line, and its `bytes_searched`
/// leaves out a file skipped as binary, as ripgrep does, in both backends.
#[test]
fn json_rg_counts_every_occurrence_and_only_searched_bytes() {
    let f = empty_fixture();
    let line = ["needle"; 10].join(" ") + "\n";
    fs::write(f.root.join("a.txt"), &line).unwrap();
    let mut near = b"needle\n".to_vec();
    near.extend([b'x'; 9000]);
    near.extend(b"\n\0\n");
    fs::write(f.root.join("near.txt"), near).unwrap();
    f.indexed();
    for backend in [&["--no-index"][..], &[][..]] {
        let mut args = vec!["--json=rg", "needle"];
        args.extend_from_slice(backend);
        let out = f.out(&args);
        assert_eq!(
            out.matches(r#"{"match":{"text":"needle"}"#).count(),
            10,
            "{out}"
        );
        assert!(
            out.contains(
                r#""bytes_searched":70,"bytes_printed":719,"matched_lines":1,"matches":10}"#
            ),
            "{out}"
        );
        assert!(
            out.contains(r#""stats":{"bytes_printed":719,"bytes_searched":70,"#),
            "{out}"
        );
    }
}

/// A NUL past the first 64 KiB ends a file's search at the start of its
/// line: the matches before it are kept and the output says where it stopped,
/// in both backends, with `-U`, and on stdin. A NUL within 64 KiB skips the
/// file.
#[test]
fn a_late_nul_ends_the_search_and_says_where() {
    let f = empty_fixture();
    let fill = format!("{}\n", "x".repeat(79)).repeat(2600);
    let at = |t: &str| (7 + fill.len() + t.len()) as u64;
    let late = format!("needle\n{fill}\0\nneedle after\n");
    fs::write(f.root.join("far.txt"), &late).unwrap();
    fs::write(f.root.join("bom.txt"), format!("\u{feff}{late}")).unwrap();
    fs::write(
        f.root.join("same.txt"),
        format!("needle\n{fill}needle \0\nneedle after\n"),
    )
    .unwrap();
    fs::write(
        f.root.join("early.txt"),
        format!("needle\n{}\0\nneedle after\n", &fill[..20_000]),
    )
    .unwrap();
    let warn = |p: &str, off: u64| {
        format!(
            "{p}WARNING: stopped searching binary file after match (found \"\\0\" byte around offset {off})\n"
        )
    };
    let (far, same) = (at(""), at("needle "));
    f.indexed();
    for backend in [&["--no-index"][..], &[][..]] {
        let run = |args: &[&str]| {
            let mut a = args.to_vec();
            a.extend_from_slice(backend);
            let o = f.run(&a);
            assert_eq!(o.status.code(), Some(0), "{args:?} {o:?}");
            String::from_utf8(o.stdout).unwrap()
        };
        let text = format!(
            "bom.txt:1:needle\n{}far.txt:1:needle\n{}same.txt:1:needle\n{}",
            warn("bom.txt: ", far),
            warn("far.txt: ", far),
            warn("same.txt: ", same)
        );
        assert_eq!(run(&["--budget", "0", "needle"]), text);
        assert_eq!(run(&["--budget", "0", "-U", "needle"]), text);
        assert_eq!(run(&["-c", "needle"]), "bom.txt:1\nfar.txt:1\nsame.txt:1\n");
        assert_eq!(run(&["-l", "needle"]), "bom.txt\nfar.txt\nsame.txt\n");
        let footer = run(&["needle"]);
        assert!(
            footer.contains("skipped 1 binary, 3 binary tails"),
            "{footer}"
        );

        let ends = |dialect: &str| -> Vec<(String, u64, u64)> {
            json_lines(&run(&[dialect, "needle"]))
                .into_iter()
                .filter(|r| r["type"] == "end")
                .map(|r| {
                    let d = &r["data"];
                    (
                        d["path"]["text"].as_str().unwrap().to_string(),
                        d["binary_offset"].as_u64().unwrap(),
                        d["stats"]["bytes_searched"].as_u64().unwrap(),
                    )
                })
                .collect()
        };
        // searched up to the start of the NUL's line, which is where `far` is
        assert_eq!(
            ends("--json=rg"),
            [
                ("bom.txt".into(), far, far),
                ("far.txt".into(), far, far),
                ("same.txt".into(), same, far)
            ]
        );
        // greeg's offsets count a UTF-8 BOM
        let want = [
            ("bom.txt".to_string(), far + 3),
            ("far.txt".into(), far),
            ("same.txt".into(), same),
        ];

        let native = json_lines(&run(&["--json=greeg", "needle"]));
        let begins: Vec<(String, u64)> = native
            .iter()
            .filter(|r| r["type"] == "begin")
            .map(|r| {
                let d = &r["data"];
                (
                    d["path"]["text"].as_str().unwrap().to_string(),
                    d["binary_offset"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(begins, want);
        let footer = &native.last().unwrap()["data"];
        assert_eq!(
            (&footer["skipped_binary"], &footer["binary_tails"]),
            (&serde_json::json!(1), &serde_json::json!(3))
        );
    }

    use std::io::Write;
    use std::process::Stdio;
    let mut c = greeg()
        .args(["--no-session", "needle"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GREEG_STATS", "0")
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(late.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(
        (o.status.code(), String::from_utf8(o.stdout).unwrap()),
        (Some(0), format!("needle\n{}", warn("", far)))
    );
}

/// A file without a late NUL has no `binary_offset`, in any dialect.
#[test]
fn a_text_file_has_no_binary_offset() {
    let f = empty_fixture();
    fs::write(f.root.join("a.txt"), "needle\n").unwrap();
    let out = f.out(&["--json=rg", "--no-index", "needle"]);
    assert!(out.contains(r#""binary_offset":null"#), "{out}");
    assert!(!out.contains("binary_tails"), "{out}");
    let out = f.out(&["--json=greeg", "--no-index", "needle"]);
    assert!(!out.contains("binary_offset"), "{out}");
    assert!(!out.contains("binary_tails"), "{out}");
}

/// The first 64 KiB start after a UTF-8 BOM, as in ripgrep, which strips the
/// BOM before its first read.
#[test]
fn a_bom_does_not_count_toward_the_first_64_kib() {
    let f = empty_fixture();
    for (name, nul) in [("skipped.txt", 65_535), ("tail.txt", 65_536)] {
        let mut body =
            format!("needle\n{}", format!("{}\n", "x".repeat(79)).repeat(900)).into_bytes();
        body[nul] = 0;
        let mut file = b"\xef\xbb\xbf".to_vec();
        file.extend(body);
        fs::write(f.root.join(name), file).unwrap();
    }
    f.indexed();
    for backend in ["--no-index", "--fresh=stat"] {
        assert_eq!(f.out(&["-l", "needle", backend]), "tail.txt\n");
    }
}

/// `impact` cuts its callers to the budget: the outcome counts them, says the
/// answer is incomplete, and text says how many were left out, in every
/// format and both backends. JSON is larger than text, so it gets a larger
/// budget for the same kind of cut.
#[test]
fn impact_counts_the_callers_it_leaves_out() {
    let f = empty_fixture();
    let mut src = String::from("pub fn target() {}\n");
    for i in 0..5 {
        src.push_str(&format!("pub fn caller{i}() {{\n    target();\n}}\n"));
    }
    w(&f.root.join("src/lib.rs"), &src);
    f.indexed();
    for backend in [&["--no-index"][..], &["--fresh", "stat"][..]] {
        let run = |extra: &[&str]| {
            let mut a = vec!["impact", "target"];
            a.extend_from_slice(extra);
            a.extend_from_slice(backend);
            f.out(&a)
        };
        let native = json_lines(&run(&["--json=greeg", "--budget", "600"]));
        assert_eq!(native[1]["data"]["callers"].as_array().unwrap().len(), 4);
        let footer = &native.last().unwrap()["data"];
        assert_eq!(footer["files"], 1, "{footer}");
        assert_eq!(footer["callers_total"], 5, "{footer}");
        let oc = &footer["outcome"];
        assert_eq!(
            (&oc["total"], &oc["shown"], &oc["complete"]),
            (
                &serde_json::json!(6),
                &serde_json::json!(5),
                &serde_json::json!(false)
            ),
            "{backend:?} {oc}"
        );

        let text = run(&["--budget", "300"]);
        assert!(text.contains("\n  +2 more\n"), "{text}");
        assert!(text.ends_with("\n3/5 callers · raise --budget\n"), "{text}");
    }
}

/// `definitions_total` counts every definition, not the few listed.
#[test]
fn refs_and_impact_count_every_definition() {
    let f = empty_fixture();
    for i in 0..40 {
        w(
            &f.root.join(format!("src/m{i}.rs")),
            "pub fn target() {}\npub fn user() {\n    target();\n}\n",
        );
    }
    f.indexed();
    for backend in [&["--no-index"][..], &["--fresh", "stat"][..]] {
        for verb in ["refs", "impact"] {
            let mut a = vec![verb, "target", "--json=greeg"];
            a.extend_from_slice(backend);
            let records = json_lines(&f.out(&a));
            let footer = &records.last().unwrap()["data"];
            assert_eq!(footer["definitions_total"], 40, "{a:?} {footer}");
        }
        let mut a = vec!["impact", "target"];
        a.extend_from_slice(backend);
        let text = f.out(&a);
        assert!(text.contains(" · 40 definitions"), "{backend:?} {text}");
    }
}

/// `outline`, `show` and `map` report the freshness check their index
/// answer ran, as every other verb does.
#[test]
fn file_verbs_report_their_freshness_check() {
    let f = empty_fixture();
    w(&f.root.join("src/lib.rs"), "pub fn alpha() {\n    1;\n}\n");
    f.indexed();
    for args in [
        &["outline", "src/lib.rs"][..],
        &["show", "src/lib.rs:2"][..],
        &["map", "src"][..],
        &["find", "alpha"][..],
    ] {
        let mut a = args.to_vec();
        a.extend(["--json=greeg", "--fresh", "stat"]);
        let oc = &json_lines(&f.out(&a)).last().unwrap()["data"]["outcome"].clone();
        assert_eq!(
            (&oc["source"], &oc["fresh"]),
            (&serde_json::json!("index"), &serde_json::json!("stat")),
            "{args:?} {oc}"
        );
    }
    let mut a = vec!["outline", "src/lib.rs", "--json=greeg", "--no-index"];
    let oc = &json_lines(&f.out(&a)).last().unwrap()["data"]["outcome"].clone();
    assert_eq!(oc["fresh"], "", "{oc}");
    a[0] = "show";
    a[1] = "src/lib.rs:2";
    let oc = &json_lines(&f.out(&a)).last().unwrap()["data"]["outcome"].clone();
    assert_eq!(oc["fresh"], "", "{oc}");
}

/// `show` with several locations reports one source for all of them, in any
/// order: `index` only when every location came from the index.
#[test]
fn show_reports_the_source_of_every_location() {
    let f = empty_fixture();
    w(&f.root.join("src/lib.rs"), "pub fn alpha() {\n    1;\n}\n");
    w(&f.root.join("notes.md"), "one\ntwo\n");
    f.indexed();
    let outcome = |locs: &[&str]| {
        let mut a = vec!["show"];
        a.extend_from_slice(locs);
        a.extend(["--json=greeg", "--fresh", "stat"]);
        let oc = json_lines(&f.out(&a)).last().unwrap()["data"]["outcome"].clone();
        (oc["source"].clone(), oc["fresh"].clone())
    };
    let text = (serde_json::json!("text"), serde_json::json!(""));
    assert_eq!(outcome(&["src/lib.rs:2", "notes.md:1"]), text);
    assert_eq!(outcome(&["notes.md:1", "src/lib.rs:2"]), text);
    assert_eq!(
        outcome(&["src/lib.rs:2", "src/lib.rs:1"]),
        (serde_json::json!("index"), serde_json::json!("stat"))
    );
}

/// A tree where every command can be cut by a small budget.
fn outcome_fixture() -> Fixture {
    let f = empty_fixture();
    let mut lib = String::from(
        "pub trait Shape {\n    fn area(&self) -> u32;\n}\npub fn target() -> u32 {\n    1\n}\n",
    );
    for i in 0..8 {
        lib.push_str(&format!(
            "pub fn caller{i}() -> u32 {{\n    target()\n}}\npub struct S{i};\nimpl Shape for S{i} {{\n    fn area(&self) -> u32 {{\n        target()\n    }}\n}}\n"
        ));
    }
    w(&f.root.join("src/lib.rs"), &lib);
    w(
        &f.root.join("src/user.rs"),
        "use crate::target;\npub fn user() -> u32 {\n    target()\n}\n",
    );
    for i in 0..8 {
        w(
            &f.root.join(format!("src/a{i}.rs")),
            "pub fn target() -> u32 {\n    2\n}\n",
        );
    }
    f.indexed();
    f
}

/// Every verb's text fits its budget: `--budget 1` gives the floor (header,
/// counts, outcome), and any budget at or above the floor's estimated tokens
/// bounds the answer; below it, the answer is the floor.
#[test]
fn verb_text_fits_its_budget() {
    let f = outcome_fixture();
    let est = |b: &[u8]| greeg_query::tokens::estimate(b);
    let queries: [&[&str]; 9] = [
        &["def", "target"],
        &["refs", "target"],
        &["callers", "target"],
        &["impls", "Shape"],
        &["impact", "target"],
        &["outline", "src/lib.rs"],
        &["show", "src/lib.rs:12", "src/lib.rs:20"],
        &["map", "src"],
        &["find", "target", "shape"],
    ];
    for backend in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        for q in queries {
            if backend == ["--no-index"] && matches!(q[0], "map" | "find") {
                continue;
            }
            let run = |budget: usize| {
                let mut a: Vec<String> = q.iter().map(|s| s.to_string()).collect();
                a.extend(backend.iter().map(|s| s.to_string()));
                a.extend(["--budget".to_string(), budget.to_string()]);
                let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
                f.run(&a).stdout
            };
            let floor = run(1);
            for budget in [20, 40, 60, 80, 120, 160, 240, 320, 480, 640, 1000] {
                let out = run(budget);
                if budget < est(&floor) {
                    assert_eq!(
                        String::from_utf8_lossy(&out),
                        String::from_utf8_lossy(&floor),
                        "{q:?} {backend:?} budget {budget} below the floor"
                    );
                } else {
                    assert!(
                        est(&out) <= budget,
                        "{q:?} {backend:?} budget {budget}: ~{} tokens\n{}",
                        est(&out),
                        String::from_utf8_lossy(&out)
                    );
                }
            }
        }
    }
}

/// JSON records without the fields that vary from run to run.
fn stable_records(out: &[u8]) -> Vec<serde_json::Value> {
    fn strip(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(m) => {
                m.retain(|k, _| !k.starts_with("elapsed") && k != "est_tokens");
                m.values_mut().for_each(strip);
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    out.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut v = serde_json::from_slice(l).unwrap();
            strip(&mut v);
            v
        })
        .collect()
}

/// JSON fits its budget by its own size, and its footer
/// says when the budget cut it.
#[test]
fn json_fits_its_budget() {
    let f = outcome_fixture();
    let est = |b: &[u8]| greeg_query::tokens::estimate(b);
    let queries: [&[&str]; 10] = [
        &["target"],
        &["def", "target"],
        &["refs", "target"],
        &["callers", "target"],
        &["impls", "Shape"],
        &["impact", "target"],
        &["outline", "src/lib.rs"],
        &["show", "src/lib.rs:12", "src/lib.rs:20"],
        &["map", "src"],
        &["find", "target", "shape"],
    ];
    let dialect = "--json=greeg";
    for backend in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        for q in queries {
            if backend == ["--no-index"] && matches!(q[0], "map" | "find") {
                continue;
            }
            let run = |budget: usize| {
                let mut a: Vec<String> = q.iter().map(|s| s.to_string()).collect();
                a.extend(backend.iter().map(|s| s.to_string()));
                a.extend([dialect.to_string(), "--budget".into(), budget.to_string()]);
                let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
                f.run(&a).stdout
            };
            let floor_out = run(1);
            let floor = est(&floor_out);
            for budget in [40, 80, 160, 320, 640, 1000, 2000, 4000] {
                let out = run(budget);
                let ctx = || format!("{q:?} {backend:?} {dialect} budget {budget}");
                // elapsed times move the floor's size by a few tokens
                let is_floor = stable_records(&out) == stable_records(&floor_out);
                if budget < floor {
                    assert!(is_floor, "{}", ctx());
                } else if !is_floor {
                    assert!(
                        est(&out) <= budget,
                        "{}: ~{} tokens\n{}",
                        ctx(),
                        est(&out),
                        String::from_utf8_lossy(&out)
                    );
                }
                let last = out.split(|&b| b == b'\n').rfind(|l| !l.is_empty()).unwrap();
                let footer: serde_json::Value = serde_json::from_slice(last).unwrap();
                let oc = &footer["data"]["outcome"];
                // `show` is also incomplete when it clips a body
                let cut = oc["complete"] == false;
                let all_shown = oc["shown"].as_u64() >= oc["total"].as_u64();
                if !all_shown {
                    assert!(cut, "{}", ctx());
                }
                // `impact` runs depth-2 `callers`, whose fixed limit the
                // fixture's 17 callers exceed
                let capped = q[0] == "impact" && all_shown;
                // every answer grows past its floor when the budget allows
                if budget == 4000 {
                    assert!(!is_floor && est(&out) > floor, "{}", ctx());
                }
                assert_eq!(
                    oc["truncated_by"],
                    if capped {
                        serde_json::json!("cap")
                    } else if cut {
                        serde_json::json!("budget")
                    } else {
                        serde_json::Value::Null
                    },
                    "{}",
                    ctx()
                );
            }
        }
    }
}

/// A verb cut by both limits names both: raising `--max-bytes` alone
/// would still leave out what the budget cut.
#[test]
fn a_cut_names_every_limit_that_cut_it() {
    let f = empty_fixture();
    let mut src = String::from("pub fn long() {\n");
    for i in 0..80 {
        src.push_str(&format!("    let value_{i} = {i};\n"));
    }
    src.push_str("}\n");
    w(&f.root.join("src/lib.rs"), &src);
    f.indexed();
    let show = |extra: &[&str]| {
        let mut a = vec!["show", "src/lib.rs:1"];
        a.extend_from_slice(extra);
        f.out(&a)
    };
    let budgeted = show(&["--budget", "300"]);
    assert!(budgeted.contains("(raise --budget)"), "{budgeted}");
    let cap = (budgeted.len() * 2 / 3).to_string();
    let both = show(&["--budget", "300", "--max-bytes", &cap]);
    assert!(both.contains("(raise --budget and --max-bytes)"), "{both}");
    let bytes = show(&["--budget", "0", "--max-bytes", &cap]);
    assert!(bytes.contains("(raise --max-bytes)"), "{bytes}");
}

/// `--max-bytes` bounds stdout in every format: the answer fits, stays whole
/// records, and says the ceiling cut it; a ceiling below its floor is an error.
#[test]
fn max_bytes_bounds_stdout() {
    let f = outcome_fixture();
    let queries: [&[&str]; 14] = [
        &["target"],
        &["target", "--budget", "0"],
        &["target", "-l"],
        &["target", "-c"],
        &["-w", "target", "-C", "2"],
        &["def", "target"],
        &["refs", "target"],
        &["callers", "target"],
        &["impls", "Shape"],
        &["impact", "target"],
        &["outline", "src/lib.rs"],
        &["show", "src/lib.rs:12", "src/lib.rs:20"],
        &["map", "src"],
        &["find", "target", "shape"],
    ];
    // random ceilings, seeded so a failure reproduces, plus both ends
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut ceilings: Vec<usize> = (0..8)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            40 + (seed % 8000) as usize
        })
        .chain([1, 1 << 20])
        .collect();
    ceilings.sort_unstable();
    let mut byte_cuts = 0;
    for format in ["--json=greeg", "--color=never"] {
        let json = format.starts_with("--json");
        for q in queries {
            let run = |cap: Option<usize>| {
                let mut a: Vec<String> = q.iter().map(|s| s.to_string()).collect();
                a.extend(["--fresh".into(), "stat".into(), format.into()]);
                if let Some(cap) = cap {
                    a.extend(["--max-bytes".into(), cap.to_string()]);
                }
                let a: Vec<&str> = a.iter().map(|s| s.as_str()).collect();
                f.run(&a)
            };
            let whole = run(None);
            assert!(whole.status.success(), "{q:?} {format}");
            let same = |a: &[u8], b: &[u8]| {
                if json {
                    stable_records(a) == stable_records(b)
                } else {
                    a == b
                }
            };
            let mut fitted = false;
            for cap in ceilings.iter().copied() {
                let out = run(Some(cap));
                let ctx = format!("{q:?} {format} --max-bytes {cap}");
                if !out.status.success() {
                    assert!(!fitted, "{ctx}: a smaller ceiling fitted");
                    assert_eq!(out.status.code(), Some(2), "{ctx}");
                    assert!(out.stdout.is_empty(), "{ctx}");
                    let err = String::from_utf8_lossy(&out.stderr);
                    assert!(err.contains("is below the"), "{ctx}: {err}");
                    continue;
                }
                fitted = true;
                assert!(out.stdout.len() <= cap, "{ctx}: {} bytes", out.stdout.len());
                let text = std::str::from_utf8(&out.stdout).expect("whole characters");
                let cut = !same(&out.stdout, &whole.stdout);
                if json {
                    for line in text.lines() {
                        serde_json::from_str::<serde_json::Value>(line)
                            .unwrap_or_else(|e| panic!("{ctx}: {e}: {line}"));
                    }
                    let last = text.lines().last().unwrap();
                    let footer: serde_json::Value = serde_json::from_str(last).unwrap();
                    let oc = &footer["data"]["outcome"];
                    if oc.is_object() {
                        let by_bytes = oc["truncated_by"] == "bytes";
                        assert_eq!(by_bytes, cut, "{ctx}: {last}");
                        if by_bytes {
                            assert_eq!(oc["complete"], false, "{ctx}");
                        }
                    }
                } else if cut {
                    assert!(
                        text.is_empty() || text.ends_with('\n'),
                        "{ctx}: text cut inside a line: {text:?}"
                    );
                    let all = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
                    assert!(all.contains("--max-bytes"), "{ctx}: {all}");
                }
                byte_cuts += usize::from(cut);
            }
            assert!(fitted, "{q:?} {format}: no ceiling fitted");
        }
    }
    assert!(byte_cuts > 30, "{byte_cuts} byte cuts");
}

/// A ceiling a little above the whole answer keeps it whole: its timings
/// are measured at their widest, not at the width they happen to print.
#[test]
fn max_bytes_a_little_above_the_answer_keeps_it_whole() {
    let f = empty_fixture();
    for i in 0..40 {
        w(&f.root.join(format!("f{i:02}.txt")), "needle\n");
    }
    // both answers from the index, not a scan racing its background build
    f.indexed();
    for budget in ["0", "100000"] {
        let run = |cap: Option<String>| {
            let mut a = vec![
                "needle",
                "--fresh",
                "stat",
                "--json=greeg",
                "--budget",
                budget,
            ];
            if let Some(cap) = &cap {
                a.extend(["--max-bytes", cap]);
            }
            f.run(&a)
        };
        let whole = run(None);
        assert!(whole.status.success(), "--budget {budget}");
        // the slack covers the answer's own timings at their widest (their
        // printed width varies by run)
        let out = run(Some((whole.stdout.len() + 400).to_string()));
        assert!(out.status.success(), "--budget {budget}");
        assert_eq!(
            stable_records(&out.stdout),
            stable_records(&whole.stdout),
            "--budget {budget}"
        );
    }
}

/// A cut made by `--max-bytes` alone does not ask for a bigger budget: the
/// budget showed every hit, so raising it cannot restore any.
#[test]
fn a_byte_cut_suggests_a_bigger_budget_only_when_the_budget_cut() {
    let f = empty_fixture();
    for i in 0..5 {
        let pad = "x".repeat(60);
        w(
            &f.root.join(format!("m{i}.rs")),
            &format!("fn f{i}() {{ let needle_{i} = {i}; /* {pad} */ }}\n"),
        );
    }
    let footer = |cap: Option<&str>| {
        let mut a = vec!["needle", "--fresh", "stat", "--json=greeg"];
        if let Some(cap) = cap {
            a.extend(["--max-bytes", cap]);
        }
        let o = f.run(&a);
        let last = String::from_utf8_lossy(&o.stdout)
            .lines()
            .last()
            .map(String::from);
        last.map(|l| serde_json::from_str::<serde_json::Value>(&l).unwrap()["data"].clone())
    };
    let hints = |d: &serde_json::Value| d["hints"].as_array().cloned().unwrap_or_default();
    let budget_hint = |d: &serde_json::Value| {
        hints(d)
            .iter()
            .any(|h| h.as_str().is_some_and(|h| h.starts_with("--budget")))
    };
    let whole = footer(None).unwrap();
    assert_eq!(whole["outcome"]["complete"], true);
    assert!(!budget_hint(&whole), "{whole}");
    let mut cut = 0;
    for cap in (200..1500).step_by(25) {
        let Some(d) = footer(Some(&cap.to_string())) else {
            continue;
        };
        if d["outcome"]["truncated_by"] == "bytes" {
            cut += 1;
            assert!(!budget_hint(&d), "--max-bytes {cap}: {:?}", hints(&d));
        }
    }
    assert!(cut > 0);
}

/// An empty verb answer is bounded by `--max-bytes` like any other.
#[test]
fn max_bytes_bounds_empty_verb_answers() {
    let f = outcome_fixture();
    for q in [
        ["def", "absent_name"],
        ["refs", "absent_name"],
        ["callers", "absent_name"],
        ["impls", "AbsentShape"],
        ["impact", "absent_name"],
    ] {
        let run = |cap: &str| f.run(&[q[0], q[1], "--fresh", "stat", "--max-bytes", cap]);
        let (whole, tiny) = (run("1048576"), run("1"));
        let ctx = format!("{q:?}");
        assert!(!whole.stdout.is_empty(), "{ctx}");
        assert_eq!(tiny.status.code(), Some(2), "{ctx}");
        assert!(
            tiny.stdout.is_empty(),
            "{ctx}: {:?}",
            String::from_utf8_lossy(&tiny.stdout)
        );
        assert!(
            String::from_utf8_lossy(&tiny.stderr).contains("is below the"),
            "{ctx}"
        );
    }
}

/// A `def` that finds only near names fits their list to the budget too.
#[test]
fn def_suggestions_fit_the_budget() {
    let f = empty_fixture();
    let mut src = String::new();
    for i in 0..30u32 {
        let name: String = "targetname"
            .chars()
            .enumerate()
            .map(|(k, c)| {
                if i >> k & 1 == 1 {
                    c.to_ascii_uppercase()
                } else {
                    c
                }
            })
            .collect();
        src.push_str(&format!("pub fn {name}() -> u32 {{\n    {i}\n}}\n"));
    }
    w(&f.root.join("src/lib.rs"), &src);
    f.indexed();
    let est = |b: &[u8]| greeg_query::tokens::estimate(b);
    let run = |budget: &str| {
        f.run(&[
            "def",
            "TARGETNAME",
            "--def-kind",
            "class",
            "--budget",
            budget,
        ])
        .stdout
    };
    // `--budget 0` turns the ladder off; a large budget keeps every suggestion
    let all = run("100000");
    assert!(
        String::from_utf8_lossy(&all).contains("closest names: "),
        "{}",
        String::from_utf8_lossy(&all)
    );
    let floor = run("1");
    assert!(est(&floor) < est(&all));
    for budget in [20, 40, 60, 80] {
        let out = run(&budget.to_string());
        if budget >= est(&floor) {
            assert!(est(&out) <= budget, "{}", String::from_utf8_lossy(&out));
        }
    }
}

/// `--budget` wins, then `GREEG_BUDGET`, then the level `greeg budget` saved,
/// then 2000. A saved level never makes `--json=rg` refuse to run.
#[test]
fn budget_levels_set_the_default() {
    let f = empty_fixture();
    for i in 0..200 {
        w(
            &f.root.join(format!("src/m{i}.rs")),
            &format!("pub fn caller_{i}() -> u32 {{\n    target_value({i})\n}}\n"),
        );
    }
    f.indexed();
    let config = f.base.join("config");
    let dir = config.as_os_str();
    let run = |args: &[&str], extra: &[(&str, &std::ffi::OsStr)]| {
        let mut env = vec![("GREEG_CONFIG_DIR", dir)];
        env.extend_from_slice(extra);
        f.run_env(args, &env)
    };
    let text = |o: Output| String::from_utf8_lossy(&o.stdout).into_owned();
    let search = |budget: Option<&str>, extra: &[(&str, &std::ffi::OsStr)]| {
        let mut a = vec!["refs", "target_value"];
        if let Some(b) = budget {
            a.extend(["--budget", b]);
        }
        text(run(&a, extra))
    };
    let at = |n: &str| search(Some(n), &[]);
    assert_ne!(at("1000"), at("2000"), "the fixture must be cut at 1000");

    assert!(text(run(&["budget"], &[])).starts_with("budget 2000 (medium) · default"));
    assert_eq!(search(None, &[]), at("2000"));

    let o = run(&["budget", "low"], &[]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        fs::read_to_string(config.join("config.toml"))
            .unwrap()
            .contains("budget = 1000")
    );
    assert!(text(run(&["budget"], &[])).starts_with("budget 1000 (low) · "));
    assert_eq!(search(None, &[]), at("1000"));
    assert_eq!(
        search(Some("medium"), &[]),
        at("2000"),
        "--budget overrides it"
    );
    let high = std::ffi::OsStr::new("high");
    assert_eq!(
        search(None, &[("GREEG_BUDGET", high)]),
        at("5000"),
        "GREEG_BUDGET overrides it"
    );
    let rg = run(&["target_value", "--json=rg"], &[]);
    assert_eq!(
        rg.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rg.stderr)
    );

    let none = text(run(&["budget", "none"], &[]));
    assert!(none.contains("every match"), "{none}");
    assert_eq!(search(None, &[]), at("0"));

    let bad = run(&["target_value", "--budget", "lots"], &[]);
    assert_eq!(bad.status.code(), Some(2));
    let lots = std::ffi::OsStr::new("lots");
    let o = run(&["budget"], &[("GREEG_BUDGET", lots)]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("ignoring GREEG_BUDGET"));

    // a pattern spelled like the command is a search: no hits, exit 1
    let o = run(&["-e", "budget", "--budget", "0"], &[]);
    assert_eq!(
        o.status.code(),
        Some(1),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.stdout.is_empty());

    // `--budget` is this run's budget, also for `greeg budget`, which saves
    // only its argument
    assert!(
        text(run(&["budget", "--budget", "low"], &[])).starts_with("budget 1000 (low) · --budget")
    );
    assert_eq!(
        run(&["budget", "high", "--budget", "low"], &[])
            .status
            .code(),
        Some(2)
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let o = run(
            &["budget"],
            &[("GREEG_BUDGET", std::ffi::OsStr::from_bytes(b"\xff"))],
        );
        assert!(String::from_utf8_lossy(&o.stderr).contains("not valid UTF-8"));
    }
    // a level written by hand as a TOML string
    fs::write(config.join("config.toml"), "budget = 'high'\n").unwrap();
    assert_eq!(search(None, &[]), at("5000"));
}

/// The last line of a text answer that states its outcome, before `next:`.
fn outcome_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|l| !l.is_empty() && !l.starts_with("next:"))
        .filter(|l| {
            l.contains("raise --budget")
                || l.contains("matched ")
                || l.contains("index not checked for changes")
                || l.contains(" hits")
        })
}

/// Every text answer states its outcome as `--json=greeg` does: the same
/// exit status; cut results counted shown/total with how to get the rest;
/// a relaxed match named; an index answer that skipped the freshness check
/// said so. A complete, exact, checked verb answer adds no outcome line.
#[test]
fn text_states_its_outcome_as_json_does() {
    let f = outcome_fixture();
    let cases: &[&[&str]] = &[
        &["target"],
        &["target", "--budget", "100"],
        &["targte"],
        &["zzz_none"],
        &["def", "target"],
        &["def", "target", "--budget", "100"],
        &["def", "targte"],
        &["def", "zzz_none"],
        &["refs", "target"],
        &["refs", "target", "--budget", "150"],
        &["refs", "target", "--budget", "0"],
        &["callers", "target"],
        &["callers", "target", "--budget", "50"],
        &["impls", "Shape"],
        &["impls", "Shape", "--budget", "50"],
        &["impact", "target"],
        &["impact", "target", "--budget", "300"],
        &["outline", "src/lib.rs"],
        &["outline", "src/lib.rs", "--budget", "50"],
        &["show", "src/lib.rs:5"],
        &["map", "src"],
        &["map", "src", "--budget", "50"],
        &["find", "target", "shape"],
        &["find", "target", "shape", "--budget", "50"],
    ];
    for backend in [
        &["--no-index"][..],
        &["--fresh", "stat"][..],
        &["--fresh", "none"][..],
    ] {
        for case in cases {
            if matches!(case[0], "map" | "find") && backend[0] == "--no-index" {
                continue;
            }
            let mut args = case.to_vec();
            args.extend_from_slice(backend);
            let t = f.run(&args);
            let text = String::from_utf8_lossy(&t.stdout).into_owned()
                + &String::from_utf8_lossy(&t.stderr);
            args.push("--json=greeg");
            let j = f.run(&args);
            let records = json_lines(&String::from_utf8_lossy(&j.stdout));
            let footer = &records.last().unwrap()["data"];
            let oc = &footer["outcome"];
            let ctx = format!("{args:?}\n{text}\n{oc}");
            assert_eq!(t.status.code(), j.status.code(), "{ctx}");
            let line = outcome_line(&text);
            let verb = match case[0] {
                v @ ("def" | "refs" | "callers" | "impls" | "impact" | "outline" | "show"
                | "map" | "find") => v,
                _ => "search",
            };

            let unchecked = backend.contains(&"none") && oc["source"] != "scan";
            assert_eq!(
                text.contains("index not checked for changes"),
                unchecked,
                "{ctx}"
            );
            if unchecked {
                assert!(
                    line.is_some_and(|l| l.contains("index not checked")),
                    "{ctx}"
                );
            }

            let found_nothing = text.contains("no definition found")
                || text.contains("no hits")
                || text.contains("no references");
            let relaxed = t.status.code() == Some(1) && !found_nothing;
            if relaxed {
                assert!(line.is_some_and(|l| l.contains("matched ")), "{ctx}");
            }

            let (shown, total) = (oc["shown"].as_u64().unwrap(), oc["total"].as_u64().unwrap());
            // a small budget must cut, or the checks below would pass vacuously
            if args.windows(2).any(|a| a[0] == "--budget" && a[1] != "0") {
                assert!(
                    text.lines()
                        .any(|l| l.trim_start().starts_with('+') && l.contains(" more"))
                        || line.is_some_and(|l| l.contains('/')),
                    "a small budget must cut: {ctx}"
                );
            }
            let cut_marker = text
                .lines()
                .any(|l| l.trim_start().starts_with('+') && l.contains(" more"));
            match verb {
                // search JSON is shaped by the budget as text is
                "search" if shown < total => {
                    let l = line.unwrap_or_else(|| panic!("no outcome line: {ctx}"));
                    assert!(l.contains(&format!("{shown}/{total} ")), "{ctx}");
                }
                // each format counts the rows it fits; `refs` text folds
                // imports into one line
                "def" | "callers" | "outline" | "impls" | "refs" if cut_marker => {
                    let l = line.unwrap_or_else(|| panic!("no outcome line: {ctx}"));
                    let unit = match verb {
                        "def" => "definitions",
                        "callers" => "callers",
                        "outline" => "symbols",
                        "impls" => "implementations",
                        _ => "hits",
                    };
                    assert!(l.contains(&format!("/{total} {unit}")), "{ctx}");
                    assert!(l.contains("raise --budget"), "{ctx}");
                }
                "map" if cut_marker => {
                    let l = line.unwrap_or_else(|| panic!("no outcome line: {ctx}"));
                    assert!(
                        l.contains(&format!("/{} files", footer["files_total"])),
                        "{ctx}"
                    );
                    assert!(
                        l.contains("raise --budget or narrow the directory"),
                        "{ctx}"
                    );
                }
                // `find` keeps its best files and counts every file holding a piece
                "find" if shown < total => {
                    let l = line.unwrap_or_else(|| panic!("no outcome line: {ctx}"));
                    assert!(l.contains(&format!("{shown}/{total} files")), "{ctx}");
                    assert!(l.contains("raise --budget or add words"), "{ctx}");
                }
                "impact" if cut_marker => {
                    let l = line.unwrap_or_else(|| panic!("no outcome line: {ctx}"));
                    assert!(
                        l.contains(&format!("/{} callers", footer["callers_total"])),
                        "{ctx}"
                    );
                    assert!(l.contains("raise --budget"), "{ctx}");
                }
                _ if verb != "search" && !relaxed && !unchecked => {
                    assert!(
                        line.is_none(),
                        "complete answers add no outcome line: {ctx}"
                    );
                    assert!(!cut_marker, "{ctx}");
                }
                _ => {}
            }
            if cut_marker && verb != "search" {
                assert!(line.is_some_and(|l| l.contains("raise --budget")), "{ctx}");
            }
        }
    }
}

/// `impact` grades each referring file by its evidence: a call, type use or
/// import is `likely affected` only when the file imports a file defining
/// the name, directly or through one module. A use without that link, or a
/// member or bare-name use, is `possible`. A scan has no import graph, so
/// nothing is likely there, and the answer says so.
#[test]
fn impact_grades_files_by_evidence() {
    let f = empty_fixture();
    for (path, body) in [
        (
            "src/lib.rs",
            "pub mod defs;\npub mod reexport;\npub mod direct;\npub mod via;\npub mod unlinked;\npub mod member;\n",
        ),
        ("src/defs.rs", "pub fn target() -> u32 {\n    1\n}\n"),
        ("src/reexport.rs", "pub use crate::defs::target;\n"),
        (
            "src/direct.rs",
            "use crate::defs::target;\npub fn a() -> u32 {\n    target()\n}\n",
        ),
        (
            "src/via.rs",
            "use crate::reexport::target;\npub fn b() -> u32 {\n    target()\n}\n",
        ),
        (
            "src/unlinked.rs",
            "pub fn c() -> u32 {\n    other::target()\n}\n",
        ),
        (
            "src/member.rs",
            "pub fn d(x: &crate::X) -> u32 {\n    x.target\n}\n",
        ),
        (
            "tests/t.rs",
            "#[test]\nfn t() {\n    fixture::defs::target();\n}\n",
        ),
    ] {
        w(&f.root.join(path), body);
    }
    f.indexed();
    let groups = |backend: &[&str]| {
        let mut a = vec!["impact", "target", "--json=greeg"];
        a.extend_from_slice(backend);
        let records = json_lines(&f.out(&a));
        assert_eq!(records[0]["data"]["schema"], 2);
        let d = records[1]["data"].clone();
        let paths = |k: &str| -> Vec<String> {
            let mut v: Vec<String> = d[k]
                .as_array()
                .unwrap_or_else(|| panic!("{k}: {d}"))
                .iter()
                .map(|r| r["path"]["text"].as_str().unwrap().to_string())
                .collect();
            v.sort();
            v
        };
        (
            paths("likely"),
            paths("possible"),
            paths("review"),
            d["import_graph"].clone(),
        )
    };
    let (likely, possible, review, graph) = groups(&["--fresh", "stat"]);
    assert_eq!(
        (likely, possible, review, graph),
        (
            vec![
                "src/direct.rs".to_string(),
                "src/reexport.rs".into(),
                "src/via.rs".into()
            ],
            vec!["src/member.rs".to_string(), "src/unlinked.rs".into()],
            vec!["src/defs.rs".to_string(), "tests/t.rs".into()],
            serde_json::json!(true)
        )
    );
    let (likely, possible, _, graph) = groups(&["--no-index"]);
    assert!(likely.is_empty(), "{likely:?}");
    assert_eq!(possible.len(), 5, "{possible:?}");
    assert_eq!(graph, false);

    let text = f.out(&["impact", "target", "--fresh", "stat"]);
    assert!(text.contains("\nLIKELY AFFECTED (3 files"), "{text}");
    assert!(text.contains("\nPOSSIBLE (2 files"), "{text}");
    assert!(text.contains("\ncallers by name ("), "{text}");
    assert!(!text.contains("BREAK"), "{text}");
    let scan = f.out(&["impact", "target", "--no-index"]);
    assert!(
        scan.lines().next().unwrap().contains("no import graph"),
        "{scan}"
    );
    assert!(!scan.contains("LIKELY AFFECTED"), "{scan}");
}

/// A scan lists the implementations the index lists, with the same
/// confidence: both read supertypes from the parse, not from the text.
#[test]
fn impls_agree_between_scan_and_index() {
    let f = empty_fixture();
    w(
        &f.root.join("src/lib.rs"),
        "pub trait Shape {\n    fn area(&self) -> u32;\n}\npub struct S0;\nimpl Shape for S0 {\n    fn area(&self) -> u32 {\n        1\n    }\n}\npub struct S1;\nimpl crate::Shape for S1 {\n    fn area(&self) -> u32 {\n        1\n    }\n}\npub trait Round: Shape {}\npub fn take(_x: &dyn Shape) {}\n",
    );
    w(
        &f.root.join("src/m.py"),
        "class Base:\n    pass\n\n\nclass Kid(Base):\n    pass\n",
    );
    w(
        &f.root.join("src/m.ts"),
        "export interface Base {}\nexport class K implements Base {}\nexport function g(b: Base) {}\n",
    );
    // the index extracts no symbols from a minified file
    w(&f.root.join("src/m.min.js"), "class M extends Base {}\n");
    f.indexed();
    let found = |name: &str, backend: &[&str]| {
        let mut a = vec!["impls", name, "--json=greeg"];
        a.extend_from_slice(backend);
        let mut v: Vec<String> = json_lines(&f.out(&a))
            .iter()
            .filter(|r| r["type"] == "impl")
            .map(|r| {
                let d = &r["data"];
                format!(
                    "{}:{} {} {} {}",
                    d["path"]["text"].as_str().unwrap(),
                    d["line"],
                    d["kind"].as_str().unwrap(),
                    d["name"].as_str().unwrap(),
                    d["confidence"].as_str().unwrap()
                )
            })
            .collect();
        v.sort();
        v
    };
    for (name, want) in [
        (
            "Shape",
            vec![
                "src/lib.rs:11 impl S1 high",
                "src/lib.rs:16 trait Round high",
                "src/lib.rs:5 impl S0 high",
            ],
        ),
        (
            "Base",
            vec![
                "src/m.min.js:1 class M low",
                "src/m.py:5 class Kid high",
                "src/m.ts:2 class K high",
            ],
        ),
    ] {
        assert_eq!(found(name, &["--fresh", "stat"]), want, "index {name}");
        assert_eq!(found(name, &["--no-index"]), want, "scan {name}");
    }
}

/// Case folding finds a module that defines the name, so its importers are
/// linked with `-i` as they are without it.
#[test]
fn impact_folds_case_for_module_definitions() {
    let f = empty_fixture();
    w(
        &f.root.join("src/lib.rs"),
        "pub mod target;\npub mod user;\n",
    );
    w(
        &f.root.join("src/target.rs"),
        "pub fn other() -> u32 {\n    1\n}\n",
    );
    w(
        &f.root.join("src/user.rs"),
        "use crate::target;\npub fn u() -> u32 {\n    target::other()\n}\n",
    );
    f.indexed();
    for args in [&["target"][..], &["-i", "Target"][..]] {
        let mut a = vec!["impact"];
        a.extend_from_slice(args);
        a.extend(["--json=greeg", "--fresh", "stat"]);
        let d = json_lines(&f.out(&a))[1]["data"].clone();
        let likely: Vec<&str> = d["likely"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"]["text"].as_str().unwrap())
            .collect();
        assert!(likely.contains(&"src/user.rs"), "{args:?} {d}");
    }
}

/// A context line never carries a UTF-8 BOM, as a matched line never does.
#[test]
fn a_context_line_after_a_bom_holds_only_its_text() {
    let f = empty_fixture();
    fs::write(f.root.join("bom.txt"), b"\xef\xbb\xbfx\nneedle\n").unwrap();
    let run = |dialect: &str| f.out(&[dialect, "--no-index", "-B", "1", "needle", "bom.txt"]);
    let out = run("--json=greeg");
    assert!(
        out.contains(r#"{"line":1,"byte_offset":3,"text":{"text":"x"}}"#),
        "{out}"
    );
    let out = run("--json=rg");
    assert!(
        out.contains(r#""lines":{"text":"x\n"},"line_number":1,"absolute_offset":0"#),
        "{out}"
    );
}

/// `--sort path` orders as `rg --sort path` does: by name within each
/// directory, so `a/x` comes before `a-b/x`.
#[test]
fn path_order_follows_names_within_each_directory() {
    let f = empty_fixture();
    for p in ["a/x.txt", "a-b/x.txt", "a.txt"] {
        w(&f.root.join(p), "needle\n");
    }
    f.indexed();
    for backend in [&["--no-index"][..], &[][..]] {
        let mut args = vec!["-l", "--sort", "path", "needle"];
        args.extend_from_slice(backend);
        assert_eq!(f.out(&args), "a/x.txt\na-b/x.txt\na.txt\n", "{backend:?}");
    }
}

fn json_lines(out: &str) -> Vec<serde_json::Value> {
    out.lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

/// `--json=greeg` search records, schema 2: a header, then per file a
/// `begin` stating encoding and coordinates and its lines without their
/// terminators, offsets in those coordinates, content as `{"text"}` or
/// `{"bytes"}`.
#[test]
fn json_greeg_search_records_follow_schema_2() {
    let f = empty_fixture();
    fs::write(f.root.join("a.txt"), "a needle\nb\r\nneedle needle\n").unwrap();
    fs::write(f.root.join("bad.txt"), b"inv\xffneedle\n").unwrap();
    fs::write(f.root.join("bom.txt"), b"\xef\xbb\xbfx\nneedle\n").unwrap();
    fs::write(
        f.root.join("u16.txt"),
        b"\xff\xfen\x00e\x00e\x00d\x00l\x00e\x00\n\x00",
    )
    .unwrap();
    let args = [
        "--json=greeg",
        "--no-index",
        "--budget",
        "0",
        "-B",
        "1",
        "needle",
    ];
    let mut records = json_lines(&f.out(&args));
    let footer = records.pop().unwrap();
    for r in &mut records {
        r["data"].as_object_mut().unwrap().shift_remove("score");
    }
    let got: Vec<String> = records.iter().map(|r| r.to_string()).collect();
    let header = format!(
        r#"{{"type":"greeg","data":{{"schema":2,"dialect":"greeg","command":"search","version":"{}"}}}}"#,
        env!("CARGO_PKG_VERSION")
    );
    let want = [
        header.as_str(),
        r#"{"type":"begin","data":{"path":{"text":"a.txt"},"encoding":"utf-8","coordinates":"bytes","file_flags":[],"matched_lines":2}}"#,
        r#"{"type":"match","data":{"line":1,"byte_offset":0,"text":{"text":"a needle"},"submatches":[[2,8]],"kind":"ident","symbol":null,"clipped":false}}"#,
        r#"{"type":"context","data":{"line":2,"byte_offset":9,"text":{"text":"b"}}}"#,
        r#"{"type":"match","data":{"line":3,"byte_offset":12,"text":{"text":"needle needle"},"submatches":[[0,6],[7,13]],"kind":"ident","symbol":null,"clipped":false}}"#,
        r#"{"type":"begin","data":{"path":{"text":"bad.txt"},"encoding":"utf-8","coordinates":"bytes","file_flags":[],"matched_lines":1}}"#,
        r#"{"type":"match","data":{"line":1,"byte_offset":0,"text":{"bytes":"aW52/25lZWRsZQ=="},"submatches":[[4,10]],"kind":"ident","symbol":null,"clipped":false}}"#,
        r#"{"type":"begin","data":{"path":{"text":"bom.txt"},"encoding":"utf-8-bom","coordinates":"bytes","file_flags":[],"matched_lines":1}}"#,
        r#"{"type":"context","data":{"line":1,"byte_offset":3,"text":{"text":"x"}}}"#,
        r#"{"type":"match","data":{"line":2,"byte_offset":5,"text":{"text":"needle"},"submatches":[[0,6]],"kind":"ident","symbol":null,"clipped":false}}"#,
        r#"{"type":"begin","data":{"path":{"text":"u16.txt"},"encoding":"utf-16le","coordinates":"decoded","file_flags":[],"matched_lines":1}}"#,
        r#"{"type":"match","data":{"line":1,"byte_offset":0,"text":{"text":"needle"},"submatches":[[0,6]],"kind":"ident","symbol":null,"clipped":false}}"#,
    ];
    assert_eq!(got, want);
    assert_eq!(footer["type"], "footer");
    assert_eq!(
        footer["data"]["outcome"].to_string(),
        r#"{"exit":0,"exact":true,"rung":"exact","total":5,"shown":5,"complete":true,"source":"scan","fresh":"","deferred":0,"truncated_by":null}"#
    );
    let files = |args: &[&str]| -> Vec<String> {
        json_lines(&f.out(args))
            .iter()
            .filter(|r| r["type"] == "file")
            .map(|r| r["data"].to_string())
            .collect()
    };
    assert_eq!(
        files(&["--json=greeg", "--no-index", "-c", "needle", "a.txt"]),
        [r#"{"path":{"text":"a.txt"},"count":2}"#]
    );
    assert_eq!(
        files(&["--json=greeg", "--no-index", "-l", "needle", "a.txt"]),
        [r#"{"path":{"text":"a.txt"}}"#]
    );
}

/// Every path in `v` is `{"text"}` or `{"bytes"}`, never a bare string.
fn assert_paths_are_text(v: &serde_json::Value, at: &str) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m {
                if k == "path" || k == "imported_by" && x.is_array() {
                    let items = x.as_array().cloned().unwrap_or_else(|| vec![x.clone()]);
                    for p in items {
                        let o = p.as_object().unwrap_or_else(|| panic!("{at}: {k} {p}"));
                        assert!(
                            o.len() == 1 && (o.contains_key("text") || o.contains_key("bytes")),
                            "{at}: {k} {p}"
                        );
                    }
                } else {
                    assert_paths_are_text(x, at);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| assert_paths_are_text(x, at)),
        _ => {}
    }
}

/// Every `--json=greeg` answer, search or verb, in both backends: a header
/// naming the command, `{"type","data"}` records only, paths as text, and a
/// footer last whose `outcome.exit` is the status the run returns.
#[test]
fn every_json_greeg_answer_is_typed_and_ends_with_its_outcome() {
    let f = empty_fixture();
    w(
        &f.root.join("src/lib.rs"),
        "pub trait Shape {}\npub struct Square;\nimpl Shape for Square {}\n\
         pub fn needle() -> u32 { 1 }\nfn caller() -> u32 { needle() }\n",
    );
    w(
        &f.root.join("src/use.rs"),
        "use crate::needle;\nfn more() { needle(); }\n",
    );
    f.indexed();
    let cases: &[&[&str]] = &[
        &["needle"],
        &["-C", "1", "needle"],
        &["-l", "needle"],
        &["-c", "needle"],
        &["--budget", "0", "needle"],
        &["absent_zzz"],
        &["NEEDLE"],
        &["def", "needle"],
        &["def", "absent_zzz"],
        &["refs", "needle"],
        &["callers", "needle"],
        &["impls", "Shape"],
        &["impls", "absent_zzz"],
        &["impact", "needle"],
        &["show", "src/lib.rs:5"],
        &["outline", "src/lib.rs"],
        &["map", "."],
        &["find", "needle", "shape"],
    ];
    for backend in [&["--no-index"][..], &[][..]] {
        for case in cases {
            // `map` reads the import graph, which only the index holds
            if matches!(case[0], "map" | "find") && !backend.is_empty() {
                continue;
            }
            let mut args = vec!["--json=greeg"];
            args.extend_from_slice(case);
            args.extend_from_slice(backend);
            let o = f.run(&args);
            let at = format!("{args:?}");
            let records = json_lines(&String::from_utf8_lossy(&o.stdout));
            let command = match case[0] {
                "def" | "refs" | "callers" | "impls" | "impact" | "show" | "outline" | "map"
                | "find" => case[0],
                _ => "search",
            };
            assert!(
                !records.is_empty(),
                "{at}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            assert_eq!(records[0]["type"], "greeg", "{at}");
            assert_eq!(records[0]["data"]["schema"], 2, "{at}");
            assert_eq!(records[0]["data"]["command"], command, "{at}");
            for r in &records {
                let m = r.as_object().unwrap();
                assert!(
                    m.len() == 2 && m["type"].is_string() && m["data"].is_object(),
                    "{at}: {r}"
                );
                assert_paths_are_text(r, &at);
            }
            let footer = records.last().unwrap();
            assert_eq!(footer["type"], "footer", "{at}");
            assert_eq!(
                footer["data"]["outcome"]["exit"].as_i64().map(|e| e as i32),
                o.status.code(),
                "{at}: {footer}"
            );
            assert_eq!(
                records.iter().filter(|r| r["type"] == "footer").count(),
                1,
                "{at}"
            );
        }
    }
}

/// `--json=greeg` reads stdin like a file, and commands that are not
/// answers refuse it.
#[test]
fn json_greeg_covers_stdin_and_refuses_other_commands() {
    use std::io::Write;
    use std::process::Stdio;
    let mut c = greeg()
        .args(["--no-session", "--json=greeg", "alpha"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GREEG_STATS", "0")
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(b"alpha\nbeta\n").unwrap();
    let o = c.wait_with_output().unwrap();
    let records = json_lines(&String::from_utf8_lossy(&o.stdout));
    assert_eq!(records[0]["data"]["command"], "search");
    assert_eq!(records[1]["data"]["path"]["text"], "<stdin>", "{records:?}");
    assert_eq!(records[2]["data"]["text"]["text"], "alpha", "{records:?}");
    let f = empty_fixture();
    for args in [
        &["stats", "--json=greeg"][..],
        &["index", "--json=greeg"][..],
    ] {
        let o = f.run(args);
        assert_eq!(
            (o.status.code(), o.stdout.is_empty()),
            (Some(2), true),
            "{args:?}"
        );
    }
}

/// Bare `--json` is `greeg` for searches and the verbs, and other commands
/// keep their own JSON. `--json=legacy` is refused before any work, naming
/// its replacement.
#[test]
fn bare_json_is_greeg_and_legacy_is_refused_with_its_replacement() {
    let f = empty_fixture();
    w(
        &f.root.join("src/lib.rs"),
        "pub fn needle() {}\nfn caller() { needle(); }\n",
    );
    f.indexed();
    let elapsed = |s: &str| -> String {
        s.lines()
            .map(|l| {
                let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
                if let Some(d) = v.get_mut("data").and_then(|d| d.as_object_mut()) {
                    // a JSON search's estimate counts the digits of its elapsed times
                    for k in ["elapsed_ms", "est_tokens"] {
                        d.shift_remove(k);
                    }
                }
                v.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    for args in [&["needle"][..], &["def", "needle"][..]] {
        let bare = f.run(&[&["--json"][..], args].concat());
        let greeg = f.run(&[&["--json=greeg"][..], args].concat());
        assert_eq!(bare.status.code(), Some(0), "{args:?}");
        assert_eq!(bare.status.code(), greeg.status.code(), "{args:?}");
        assert_eq!(
            elapsed(&String::from_utf8_lossy(&bare.stdout)),
            elapsed(&String::from_utf8_lossy(&greeg.stdout)),
            "{args:?}"
        );
        assert!(
            bare.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&bare.stderr)
        );
    }
    // commands with a report of their own keep it; stats prints a notice
    // instead when collection is off, never greeg's records
    let stats = f.run(&["stats", "--json"]);
    assert_eq!(stats.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&stats.stdout).contains(r#""type":"greeg""#));
    let status = f.run(&["--json", "index", "--status"]);
    assert_eq!(status.status.code(), Some(0));
    let first = serde_json::Deserializer::from_slice(&status.stdout)
        .into_iter::<serde_json::Value>()
        .next()
        .expect("a JSON value")
        .expect("index --status's own JSON");
    assert!(first.get("format").is_some(), "{first}");
    for cmd in ["stats", "index"] {
        assert_eq!(
            f.run(&["--json=greeg", cmd]).status.code(),
            Some(2),
            "{cmd}"
        );
    }
    let refusal = "--json=legacy was removed in 0.12.1; --json (greeg's records) replaces it";
    for args in [
        &["--json=legacy", "needle"][..],
        &["needle", "--json=legacy"][..],
        &["--json=legacy", "def", "needle"][..],
        &["--json=legacy", "--no-messages", "needle"][..],
        &["--json=legacy", "stats"][..],
        &["--json=legacy", "index", "--status"][..],
        // a later --json does not wash it out
        &["--json=legacy", "--json=rg", "needle"][..],
        &["--json=legacy", "--json", "def", "needle"][..],
    ] {
        let o = f.run(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(err.matches(refusal).count(), 1, "{args:?}: {err}");
    }
    // the same text as a pattern is a pattern
    let o = f.run(&["--budget", "0", "-e", "--json=legacy", "src"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
}

/// `--capabilities` is one JSON record whose commands and flags are the ones
/// the parser accepts, as each command's help lists them.
#[test]
fn capabilities_list_what_the_parser_accepts() {
    let o = greeg().arg("--capabilities").output().unwrap();
    assert!(o.status.success());
    let out = String::from_utf8(o.stdout).unwrap();
    assert_eq!(out.lines().count(), 1);
    let rec: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(rec["type"], "capabilities");
    let d = &rec["data"];
    assert_eq!(d["schema"], 1);
    let version = String::from_utf8(greeg().arg("--version").output().unwrap().stdout).unwrap();
    assert_eq!(
        version.trim(),
        format!("greeg {}", d["version"].as_str().unwrap())
    );
    assert_eq!(d["budget"]["default"], 2000);
    assert_eq!(d["budget"]["source"], "default");
    let global = d["global"].as_array().unwrap();
    for flag in ["--budget", "--max-bytes", "--json", "--help"] {
        assert!(global.contains(&flag.into()), "{flag}");
    }
    let search = d["search"]["flags"].as_array().unwrap();
    for flag in ["--capabilities", "--version"] {
        assert!(search.contains(&flag.into()), "{flag}");
    }
    // a command's own flag is listed even when a global flag shares its name
    let index = d["commands"]["index"]["flags"].as_array().unwrap();
    for flag in ["--root", "--index-dir", "--fresh", "--threads"] {
        assert!(index.contains(&flag.into()), "index {flag}");
    }
    // every listed flag and command is in its command's help, global flags in
    // all; every flag the help shows is listed by the command or one above it
    fn check(path: &mut Vec<String>, entry: &serde_json::Value, above: &[serde_json::Value]) {
        let mut args = path.clone();
        args.push("--help".into());
        let o = greeg().args(&args).output().unwrap();
        let help = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "{path:?}");
        let mut listed = above.to_vec();
        listed.extend(entry["flags"].as_array().unwrap().iter().cloned());
        for flag in &listed {
            let flag = flag.as_str().unwrap();
            assert!(help.contains(flag), "{path:?} lists {flag}:\n{help}");
        }
        for line in help.lines() {
            let opt = line.trim_start();
            let opt = opt
                .strip_prefix('-')
                .filter(|o| o.len() > 2 && o.as_bytes()[1] == b',')
                .map_or(opt, |o| o[2..].trim_start());
            if let Some(name) = opt.strip_prefix("--") {
                let flag = format!("--{}", name.split([' ', '=', '[', '<']).next().unwrap());
                assert!(
                    listed.contains(&flag.as_str().into()),
                    "{path:?} omits {flag}"
                );
            }
        }
        if let Some(commands) = entry["commands"].as_object() {
            for (name, sub) in commands {
                assert!(
                    help.contains(&format!("  {name} ")),
                    "{path:?} lists {name}:\n{help}"
                );
                path.push(name.clone());
                check(path, sub, &listed);
                path.pop();
            }
        }
    }
    check(&mut Vec::new(), &d["search"], global);
    let help = String::from_utf8(greeg().arg("--help").output().unwrap().stdout).unwrap();
    for (name, sub) in d["commands"].as_object().unwrap() {
        assert!(
            help.contains(&format!("  {name} ")),
            "lists {name}:\n{help}"
        );
        check(&mut vec![name.clone()], sub, global);
    }
    for extra in [&["foo"][..], &["--budget", "500"], &["-i"]] {
        let refused = greeg().arg("--capabilities").args(extra).output().unwrap();
        assert_eq!(refused.status.code(), Some(2), "{extra:?}");
        assert!(refused.stdout.is_empty(), "{extra:?}");
    }
}

/// Text explain lines escape control bytes in names, and say why the index
/// was skipped without repeating "not used".
#[test]
fn explain_text_is_safe_to_print() {
    let f = empty_fixture();
    w(&f.root.join("src/a\x1b[31mb.rs"), "fn target() {}\n");
    w(&f.root.join("src/plain.rs"), "fn target() {}\n");
    f.indexed();
    let err = f.err(&["target", "--no-index", "--explain"]);
    assert!(!err.contains('\x1b'), "{err:?}");
    assert!(err.contains("a\\x1B[31mb.rs"), "{err}");
    assert!(err.contains("source scan (index not used)"), "{err}");
    // a path outside the index root: the reason names it
    let outside = f.base.join("outside");
    w(&outside.join("o.rs"), "fn target() {}\n");
    let err = f.err(&["target", outside.to_str().unwrap(), "--explain"]);
    assert!(
        err.contains(&format!(
            "index not used: a path outside the index root or not resolvable: {}",
            outside.display()
        )),
        "{err}"
    );
}

/// `--explain` adds what a search was built from and changes nothing else:
/// its ranking terms multiply to each hit's score, and its counts are the
/// footer's.
#[test]
fn explain_says_what_a_search_was_built_from() {
    let f = outcome_fixture();
    let dialect = "--json=greeg";
    for backend in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["target", dialect];
        args.extend_from_slice(backend);
        let plain = f.run(&args);
        args.push("--explain");
        let o = f.run(&args);
        assert_eq!(o.status.code(), plain.status.code());
        let records: Vec<serde_json::Value> = String::from_utf8(o.stdout.clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let n = records.len();
        assert_eq!(records[n - 2]["type"], "explain", "{args:?}");
        let without: Vec<u8> = o
            .stdout
            .split_inclusive(|&b| b == b'\n')
            .filter(|l| !l.starts_with(br#"{"type":"explain""#))
            .flatten()
            .copied()
            .collect();
        assert_eq!(
            stable_records(&without),
            stable_records(&plain.stdout),
            "{args:?}"
        );
        let e = &records[n - 2]["data"];
        let oc = &records[n - 1]["data"]["outcome"];
        assert_eq!(e["source"], oc["source"], "{args:?}");
        assert_eq!(e["candidates"]["hits"], oc["total"], "{args:?}");
        if backend == ["--no-index"] {
            assert_eq!(e["index_skipped"], "not used");
            assert!(e["plan"].is_null() && e["fresh"].is_null());
        } else {
            assert!(e["index_skipped"].is_null());
            assert_eq!(e["fresh"]["method"], "stat");
        }
        let hits = e["ranking"]["hits"].as_array().unwrap();
        assert!(!hits.is_empty() && hits.len() <= 10);
        for h in hits {
            let product: f64 = ["kind_weight", "exact_boost", "prior"]
                .iter()
                .map(|k| h[*k].as_f64().unwrap())
                .product();
            let score = h["score"].as_f64().unwrap();
            assert!((product - score).abs() < 0.01, "{h}");
        }
    }
    // a byte ceiling holds: the record goes to stderr
    let capped = f.run(&["target", "--json=greeg", "--max-bytes", "4000", "--explain"]);
    assert!(capped.stdout.len() <= 4000);
    assert!(!String::from_utf8_lossy(&capped.stdout).contains(r#""type":"explain""#));
    let err: serde_json::Value = serde_json::from_slice(&capped.stderr).unwrap();
    assert_eq!(err["type"], "explain");
    let text = f.run(&["target", "--fresh", "stat"]);
    let explained = f.run(&["target", "--fresh", "stat", "--explain"]);
    assert_eq!(text.stdout, explained.stdout);
    let err = String::from_utf8_lossy(&explained.stderr);
    assert!(err.contains("explain: source index"), "{err}");
    assert!(err.contains("explain: score = kind weight"), "{err}");
    for refused in [
        &["index", "--explain"][..],
        &["target", "--json=rg", "--explain"],
    ] {
        let o = f.run(refused);
        assert_eq!(o.status.code(), Some(2), "{refused:?}");
        assert!(o.stdout.is_empty());
    }
}

/// A symbol verb's `--explain` adds one record and changes nothing else: in
/// text it goes to stderr, in JSON before the footer, and to stderr under a
/// byte ceiling. Its counts are the fixture's, and a definition's score terms
/// multiply to its score.
#[test]
fn explain_says_how_a_verb_answer_was_built() {
    let f = outcome_fixture();
    let queries: [(&[&str], serde_json::Value); 9] = [
        (&["def", "target"], serde_json::json!({"definitions": 9})),
        (
            &["refs", "target"],
            serde_json::json!({"definitions": 9, "files_searched": 10, "files_matched": 10, "hits": 27}),
        ),
        (
            &["callers", "target"],
            serde_json::json!({"depth": 1, "files": 2, "hits": 17, "callers": 17}),
        ),
        (
            &["impls", "Shape"],
            serde_json::json!({"direct": 8, "extras": 0}),
        ),
        (
            &["impact", "target"],
            serde_json::json!({"definitions": 9, "callers": 17, "hits": 27}),
        ),
        (
            &["outline", "src/lib.rs"],
            serde_json::json!({"symbols": 35, "imports": 0}),
        ),
        (
            &["show", "src/lib.rs:12", "src/lib.rs:20"],
            serde_json::json!({"locations": 2, "in_a_definition": 2}),
        ),
        (
            &["map", "src"],
            serde_json::json!({"files": 10, "symbols": 44}),
        ),
        (
            &["find", "target", "shape"],
            serde_json::json!({"terms": ["target", "shape"], "unknown": [], "files": 10}),
        ),
    ];
    let with = |q: &[&str], extra: &[&str]| {
        let mut a = q.to_vec();
        a.extend_from_slice(&["--fresh", "stat"]);
        a.extend_from_slice(extra);
        f.run(&a)
    };
    for (q, counts) in queries {
        let verb = q[0];
        let plain = with(q, &[]);
        let explained = with(q, &["--explain"]);
        assert_eq!(explained.status.code(), plain.status.code(), "{q:?}");
        assert_eq!(
            String::from_utf8_lossy(&explained.stdout),
            String::from_utf8_lossy(&plain.stdout),
            "{q:?}"
        );
        let err = String::from_utf8_lossy(&explained.stderr);
        assert!(
            err.contains(&format!("explain: {verb} · source")),
            "{q:?}\n{err}"
        );
        assert!(err.contains("explain: considered: "), "{q:?}\n{err}");

        let dialect = "--json=greeg";
        let plain = with(q, &[dialect]);
        let o = with(q, &[dialect, "--explain"]);
        assert_eq!(o.status.code(), plain.status.code(), "{q:?} {dialect}");
        let records: Vec<serde_json::Value> = String::from_utf8(o.stdout.clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let n = records.len();
        assert_eq!(records[n - 2]["type"], "explain", "{q:?} {dialect}");
        let e = &records[n - 2]["data"];
        assert_eq!(e["verb"], verb, "{q:?} {dialect}");
        let oc = &records[n - 1]["data"]["outcome"];
        for k in ["total", "shown", "source"] {
            assert_eq!(e[k], oc[k], "{q:?} {dialect} {k}");
        }
        for (k, n) in counts.as_object().unwrap() {
            assert_eq!(e["considered"][k], *n, "{q:?} {dialect} {k}");
        }
        if verb == "def" {
            assert_eq!(e["considered"]["definitions"], e["total"], "{e}");
        }
        let without: Vec<u8> = o
            .stdout
            .split_inclusive(|&b| b == b'\n')
            .filter(|l| !l.starts_with(br#"{"type":"explain""#))
            .flatten()
            .copied()
            .collect();
        assert_eq!(
            stable_records(&without),
            stable_records(&plain.stdout),
            "{q:?} {dialect}"
        );
        if verb == "def" {
            let defs = e["ranking"]["definitions"].as_array().unwrap();
            assert!(!defs.is_empty() && defs.len() <= 10, "{e}");
            for d in defs {
                let product: f64 = d["terms"]
                    .as_object()
                    .unwrap()
                    .values()
                    .map(|v| v.as_f64().unwrap())
                    .product();
                let score = d["score"].as_f64().unwrap();
                assert!((product - score).abs() < 0.01, "{d}");
            }
        }

        let capped = with(q, &["--json=greeg", "--max-bytes", "4000", "--explain"]);
        assert!(capped.stdout.len() <= 4000, "{q:?}");
        assert!(
            !String::from_utf8_lossy(&capped.stdout).contains(r#""type":"explain""#),
            "{q:?}"
        );
        let err: serde_json::Value = serde_json::from_slice(&capped.stderr).unwrap();
        assert_eq!(err["type"], "explain", "{q:?}");
    }
    // a body clipped to the budget is reported, though every location is shown
    let o = with(
        &["show", "src/lib.rs:12", "src/lib.rs:20"],
        &["--json=greeg", "--budget", "60", "--explain"],
    );
    let e: serde_json::Value = String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|r| r["type"] == "explain")
        .unwrap();
    let fit = &e["data"]["fit"];
    assert_eq!(fit["cut_by"], serde_json::json!(["budget"]), "{e}");
    assert!(
        fit["rows"].as_u64().unwrap() < fit["of"].as_u64().unwrap(),
        "{e}"
    );
    // nothing cut, no fit: an unlimited answer has no allowance to report
    let o = with(
        &["refs", "target"],
        &["--json=greeg", "--budget", "0", "--explain"],
    );
    let e: serde_json::Value = String::from_utf8(o.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|r| r["type"] == "explain")
        .unwrap();
    assert!(e["data"]["fit"].is_null(), "{e}");
    // a byte ceiling under no budget: rows kept, no allowance to cut from
    for q in [
        &["callers", "target"][..],
        &["impls", "Shape"],
        &["map", "src"],
    ] {
        let o = with(
            q,
            &[
                "--json=greeg",
                "--budget",
                "0",
                "--max-bytes",
                "900",
                "--explain",
            ],
        );
        let e: serde_json::Value = serde_json::from_slice(&o.stderr).unwrap();
        let fit = &e["data"]["fit"];
        assert_eq!(fit["cut_by"], serde_json::json!(["bytes"]), "{q:?} {e}");
        assert!(fit["rows"].is_u64() && fit["of"].is_null(), "{q:?} {e}");
    }
    let o = with(
        &["refs", "target"],
        &["--budget", "0", "--max-bytes", "900", "--explain"],
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(" rows to the byte ceiling"), "{err}");
    assert!(!err.contains(&usize::MAX.to_string()), "{err}");
}

/// Of `-i`, `-s` and `-S`, and of `-w` and `-x`, the last flag given wins, as
/// in ripgrep.
#[test]
fn the_last_case_or_boundary_flag_wins() {
    let f = empty_fixture();
    w(&f.root.join("a.txt"), "foo bar\nfoo\nFOO\nxfoo\n");
    let lines = |args: &[&str]| -> Vec<String> {
        let mut a = args.to_vec();
        a.extend(["--no-index", "--budget", "0"]);
        let mut v: Vec<String> = String::from_utf8(f.run(&a).stdout)
            .unwrap()
            .lines()
            .map(|l| l.rsplit(':').next().unwrap().to_string())
            .collect();
        v.sort();
        v
    };
    let all = ["FOO", "foo", "foo bar", "xfoo"];
    let lower = ["foo", "foo bar", "xfoo"];
    for (args, want) in [
        (&["-i", "-S", "FOO"][..], &["FOO"][..]),
        (&["-S", "-i", "FOO"], &all),
        (&["-i", "-s", "FOO"], &["FOO"]),
        (&["-s", "-i", "FOO"], &all),
        (&["-S", "-s", "foo"], &lower),
        (&["-s", "-S", "foo"], &all),
        (&["-w", "-x", "foo"], &["foo"]),
        (&["-x", "-w", "foo"], &["foo", "foo bar"]),
        // a repeated flag is accepted, as ripgrep accepts it
        (&["-i", "-i", "FOO"], &all),
        (&["-w", "-w", "foo"], &["foo", "foo bar"]),
    ] {
        assert_eq!(lines(args), want, "{args:?}");
    }
    // repeatable options still collect every value
    w(&f.root.join("b.rs"), "foo\n");
    let globs = f.run(&["foo", "-g", "*.txt", "-g", "*.rs", "--no-index", "-l"]);
    let mut files: Vec<&str> = std::str::from_utf8(&globs.stdout)
        .unwrap()
        .lines()
        .collect();
    files.sort();
    assert_eq!(files, ["a.txt", "b.rs"]);
}

/// A root spelled through the Data volume (`/System/Volumes/Data/…`), whose
/// events FSEvents reports under the short spelling: an edit is found.
#[cfg(target_os = "macos")]
#[test]
fn fsevents_finds_edits_below_a_root_spelled_through_the_data_volume() {
    let f = empty_fixture();
    filler(&f);
    w(&f.root.join("a/b/x.txt"), "old\n");
    let long = Path::new("/System/Volumes/Data").join(
        fs::canonicalize(&f.root)
            .unwrap()
            .strip_prefix("/")
            .unwrap(),
    );
    if !long.is_dir() {
        eprintln!("skipped: no Data volume spelling of {}", f.root.display());
        return;
    }
    let long = long.to_str().unwrap();
    settle(&f.root);
    let o = f.run(&["--root", long, "index", "--quiet"]);
    assert!(o.status.success(), "{o:?}");
    w(&f.root.join("a/b/x.txt"), "needle_xi\n");
    let cutoff = [(
        "GREEG_DEBUG_FSEVENTS_CUTOFF_MS",
        std::ffi::OsStr::new("5000"),
    )];
    let args = ["--root", long, "--fresh", "fsevents", "--json", "needle_xi"];
    let o = f.run_env(&args, &cutoff);
    let text = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{text}");
    assert!(text.contains("x.txt"), "{text}");
    assert!(text.contains(r#""source":"index""#), "{text}");
}

/// The FSEvents check answers edits made just before it from the event log,
/// and its statistics say so; when the log is unreliable (dropped events), the
/// stat pass answers. Every answer equals a scan's.
#[cfg(target_os = "macos")]
#[test]
fn fsevents_answers_edits_and_falls_back_to_stat_when_events_are_lost() {
    let f = empty_fixture();
    // edits stay under the delta threshold (5 % of files)
    for d in 0..40 {
        for i in 0..25 {
            let body = if (d + i) % 7 == 0 {
                "fn needle() {}\n"
            } else {
                "fn hay() {}\n"
            };
            w(&f.root.join(format!("d{d}/f{i}.rs")), body);
        }
    }
    for i in 0..3 {
        w(&f.root.join(format!("small/f{i}.rs")), "fn needle() {}\n");
    }
    f.indexed();
    let lines = |o: &Output| -> Vec<String> {
        let mut v: Vec<String> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        v.sort();
        v
    };
    let check = |round: usize, lost: bool| {
        let mut env: Vec<(&str, &std::ffi::OsStr)> = vec![(
            "GREEG_DEBUG_FSEVENTS_CUTOFF_MS",
            std::ffi::OsStr::new("5000"),
        )];
        if lost {
            env.push(("GREEG_DEBUG_FSEVENTS_LOST", std::ffi::OsStr::new("1")));
        }
        let o = f.run_env(
            &["needle", "--fresh", "fsevents", "--budget", "0", "--stats"],
            &env,
        );
        let scan = f.run(&["needle", "--no-index", "--budget", "0"]);
        assert_eq!(lines(&o), lines(&scan), "round {round}, lost {lost}");
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        let method = if lost { "stat" } else { "fsevents" };
        assert!(
            err.contains(&format!("fresh {method} ")),
            "round {round}, lost {lost}: {err}"
        );
    };
    // modify, add a directory, delete, rename a directory; each query runs
    // right after its edits
    w(&f.root.join("d1/f1.rs"), "fn needle() {}\n");
    w(&f.root.join("new/f.rs"), "fn needle() {}\n");
    fs::remove_file(f.root.join("d0/f0.rs")).unwrap();
    fs::rename(f.root.join("small"), f.root.join("small2")).unwrap();
    check(0, false);
    for round in 1..6 {
        w(&f.root.join(format!("d{round}/n.rs")), "fn needle() {}\n");
        let p = f.root.join(format!("d{}/f{round}.rs", round + 10));
        let body = fs::read_to_string(&p).unwrap();
        w(&p, &format!("{body}fn needle() {{}}\n"));
        check(round, false);
    }
    w(&f.root.join("d2/f2.rs"), "fn needle() {}\n");
    fs::remove_file(f.root.join("d3/f4.rs")).unwrap();
    check(6, true);
}

/// A directory renamed away and back is listed again with its
/// subdirectories: the answers match a scan after each step.
#[test]
fn a_directory_renamed_away_and_back_keeps_its_files_under_fresh_stat() {
    let f = empty_fixture();
    for i in 0..200 {
        w(&f.root.join(format!("pad/f{i}.rs")), "fn pad() {}\n");
    }
    w(&f.root.join("rn/one/a.txt"), "rn_mark\n");
    w(&f.root.join("rn/one/deep/b.txt"), "rn_mark\n");
    f.indexed();
    let both = "rn/one/a.txt\nrn/one/deep/b.txt\n";
    let from = f.root.join("rn/one");
    let to = f.root.join("rn/two");
    for (step, away) in [(0, true), (1, false)] {
        if away {
            fs::rename(&from, &to).unwrap();
        } else {
            fs::rename(&to, &from).unwrap();
        }
        let o = f.run(&["-l", "rn_mark", "--fresh", "stat", "--stats"]);
        let scan = f.run(&["-l", "rn_mark", "--no-index"]);
        assert_eq!(o.status.code(), Some(0), "step {step}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("fresh stat "), "step {step}: {err}");
        assert_eq!(o.stdout, scan.stdout, "step {step}");
        if !away {
            assert_eq!(String::from_utf8_lossy(&o.stdout), both);
        }
    }
}

/// Text written to a file a process still holds open raises no event until
/// the file is closed: a file named on the command line is stat'd, so the
/// indexed answer finds it while the writer runs.
#[cfg(target_os = "macos")]
#[test]
fn a_named_file_held_open_by_a_writer_is_found_under_fsevents() {
    let f = empty_fixture();
    filler(&f);
    w(&f.root.join("ho/log.txt"), "start\n");
    f.indexed();
    settle(&f.root);
    let mut writer = KillOnDrop(
        Command::new("sh")
            .args(["-c", "exec 3>>ho/log.txt; echo needle_open >&3; sleep 60"])
            .current_dir(&f.root)
            .spawn()
            .expect("start the writer"),
    );
    let log = f.root.join("ho/log.txt");
    for _ in 0..100 {
        if fs::read_to_string(&log).unwrap().contains("needle_open") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let cutoff = [(
        "GREEG_DEBUG_FSEVENTS_CUTOFF_MS",
        std::ffi::OsStr::new("2000"),
    )];
    let layout = greeg_index::format_dir(&f.index);
    let deltas = || greeg_index::read_manifest(&layout).unwrap().deltas;
    let before = deltas();
    let o = f.run_env(
        &["--fresh", "fsevents", "-c", "needle_open", "ho/log.txt"],
        &cutoff,
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "ho/log.txt:1");
    // the detached stat refresh publishes it while the writer still holds it
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while deltas() == before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let unnamed = f.run_env(&["--fresh", "fsevents", "-c", "needle_open"], &cutoff);
    let running = writer.0.try_wait().unwrap().is_none();
    assert!(running, "the writer held the file open throughout");
    assert!(deltas() > before, "the detached refresh published nothing");
    assert_eq!(unnamed.status.code(), Some(0), "{unnamed:?}");
    assert_eq!(
        String::from_utf8_lossy(&unnamed.stdout).trim(),
        "ho/log.txt:1"
    );
}

/// `greeg index --refresh --stat-pass`, the detached step of a search that
/// named a changed file, publishes what the stat pass finds; the flag is
/// internal and needs `--refresh`.
#[test]
fn index_refresh_with_the_stat_pass_publishes_a_change() {
    let f = fixture();
    filler(&f);
    f.indexed();
    let layout = greeg_index::format_dir(&f.index);
    let deltas = || greeg_index::read_manifest(&layout).unwrap().deltas;
    let before = deltas();
    w(&f.root.join("src/util.rs"), "pub fn needle_stat() {}\n");
    let o = f.run(&["index", "--refresh", "--stat-pass"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(deltas(), before + 1);

    let alone = f.run(&["index", "--stat-pass"]);
    assert_ne!(alone.status.code(), Some(0), "{alone:?}");
    let help = greeg().args(["index", "--help"]).output().unwrap();
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("stat-pass"));
}

/// `--explain` shows the age of the last stat pass when the event check
/// answered, and omits it when the stat pass did.
#[cfg(target_os = "macos")]
#[test]
fn explain_shows_the_age_of_the_last_stat_pass_when_events_answered() {
    let f = empty_fixture();
    filler(&f);
    f.indexed();
    let cutoff = [(
        "GREEG_DEBUG_FSEVENTS_CUTOFF_MS",
        std::ffi::OsStr::new("5000"),
    )];
    // the stat pass records when it ran
    let stat = f.err(&["hay", "--fresh", "stat", "--explain"]);
    assert!(stat.contains("fresh stat "), "{stat}");
    assert!(!stat.contains("stat pass"), "{stat}");
    let o = f.run_env(&["hay", "--fresh", "fsevents", "--explain"], &cutoff);
    let err = String::from_utf8_lossy(&o.stderr);
    let age = err
        .split_once("fresh fsevents (stat pass ")
        .and_then(|(_, rest)| rest.split_once(" s ago)"))
        .map(|(n, _)| n);
    assert!(age.is_some_and(|n| n.parse::<u64>().is_ok()), "{err}");
}

/// `find` ranks files for a question in plain words: the file whose path,
/// definitions and words hold its pieces comes first, a test file is demoted,
/// filters apply, and an edit since the build counts.
#[test]
fn find_ranks_files_for_a_question_in_plain_words() {
    let f = empty_fixture();
    w(
        &f.root.join("src/net/retry.rs"),
        "/// How long to wait before the next attempt.\n\
         pub fn backoff_delay(attempt: u32) -> u64 {\n    let retry_base = 50;\n    retry_base << attempt\n}\n",
    );
    w(
        &f.root.join("src/net/conn.rs"),
        "// a failed connect may retry later\npub fn connect() {}\n",
    );
    w(
        &f.root.join("tests/retry_backoff.rs"),
        "fn retry_backoff_grows() { let retry = 1; let backoff = retry; }\n",
    );
    w(
        &f.root.join("src/lib.rs"),
        "pub mod net;\npub fn unrelated() {}\n",
    );
    f.indexed();
    let files = |args: &[&str]| -> (Vec<String>, serde_json::Value) {
        let mut a = vec!["find", "--json=greeg", "--fresh", "stat"];
        a.extend_from_slice(args);
        let records = json_lines(&f.out(&a));
        let paths = records
            .iter()
            .filter(|r| r["type"] == "file")
            .map(|r| r["data"]["path"]["text"].as_str().unwrap().to_string())
            .collect();
        (paths, records.last().unwrap()["data"].clone())
    };

    let (paths, footer) = files(&["where is the RetryBackoff delay computed"]);
    assert_eq!(
        paths,
        [
            "src/net/retry.rs",
            "tests/retry_backoff.rs",
            "src/net/conn.rs"
        ],
        "{footer}"
    );
    assert_eq!(
        footer["terms"],
        serde_json::json!(["retry", "backoff", "delay", "computed"])
    );
    assert_eq!(footer["unknown"], serde_json::json!(["computed"]));
    assert_eq!(footer["outcome"]["exit"], 0);
    let text = f.out(&["find", "--fresh", "stat", "retry backoff delay"]);
    assert!(
        text.contains("src/net/retry.rs  retry backoff delay\n      fn backoff_delay:2"),
        "{text}"
    );
    assert!(
        text.contains("next: outline src/net/retry.rs | def backoff_delay"),
        "{text}"
    );

    let (paths, _) = files(&["-g", "!src/net/**", "retry backoff"]);
    assert_eq!(paths, ["tests/retry_backoff.rs"]);

    fs::remove_file(f.root.join("src/net/retry.rs")).unwrap();
    w(
        &f.root.join("src/wait.rs"),
        "pub fn backoff_delay() -> u64 { 1 }\n",
    );
    let (paths, _) = files(&["retry backoff delay"]);
    assert_eq!(
        paths,
        ["src/wait.rs", "tests/retry_backoff.rs", "src/net/conn.rs"]
    );

    let o = f.run(&["find", "--fresh", "stat", "zzqx_unheard"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("in no file: zzqx unheard"));
    let o = f.run(&["find", "how does it do that"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("`find` needs words"));
}

#[test]
fn a_definitions_body_lists_the_constants_and_settings_it_reads() {
    let f = empty_fixture();
    let root = &f.root;
    w(
        &root.join("conf/settings.py"),
        "SECRET_KEY = \"x\"\nTIMEOUT = 5\n",
    );
    w(&root.join("tests/settings.py"), "SECRET_KEY = \"test\"\n");
    w(&root.join("other/opts.py"), "options = 3\n");
    w(
        &root.join("app/sign.py"),
        "from conf import settings\n\
         LOCAL_SALT = \"salt\"\n\
         \n\
         def signer(salt=LOCAL_SALT):\n\
         \x20   return make(settings.SECRET_KEY, settings.TIMEOUT, options)\n\
         \n\
         def make(*a):\n\
         \x20   return a\n",
    );
    f.indexed();
    let out = f.out(&["def", "signer", "--mode", "block"]);
    let reads: Vec<&str> = out.lines().filter(|l| l.starts_with("  reads ")).collect();
    assert_eq!(
        reads,
        [
            "  reads LOCAL_SALT  app/sign.py:2  LOCAL_SALT = \"salt\"",
            "  reads SECRET_KEY  conf/settings.py:1  SECRET_KEY = \"x\"",
            "  reads TIMEOUT  conf/settings.py:2  TIMEOUT = 5",
        ],
        "{out}"
    );
    // without the index nothing is resolved, and nothing is claimed
    let scanned = f.out(&["def", "signer", "--mode", "block", "--no-index"]);
    assert!(!scanned.contains("  reads "), "{scanned}");
}

/// git in the fixture's tree, with an identity and no user configuration.
fn git(f: &Fixture, args: &[&str]) {
    let o = Command::new("git")
        .args(args)
        .current_dir(&f.root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .expect("run git");
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// A committed repository: two helpers in one file, their callers in another.
fn diff_fixture() -> Fixture {
    let f = empty_fixture();
    fs::remove_dir_all(f.root.join(".git")).unwrap();
    w(
        &f.root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n    7\n}\n\npub fn scale(x: u32) -> u32 {\n    x * 2\n}\n\npub fn tidy() -> u32 {\n    1\n}\n",
    );
    w(
        &f.root.join("src/app.rs"),
        "use crate::util::{load_config, scale};\n\npub fn run() -> u32 {\n    scale(load_config())\n}\n\npub fn tag() -> String {\n    format!(\"{}\", crate::util::tidy())\n}\n",
    );
    w(
        &f.root.join("tests/app.rs"),
        "#[test]\nfn config_loads() {\n    assert_eq!(load_config(), 7);\n}\n",
    );
    git(&f, &["init", "-q", "-b", "main"]);
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "base"]);
    f
}

/// `change` records as (name, change, from, [(path:line, kind, direct)]).
type Change = (String, String, String, Vec<(String, String, bool)>);

fn changes(out: &str) -> Vec<Change> {
    json_lines(out)
        .iter()
        .filter(|r| r["type"] == "change")
        .map(|r| {
            let d = &r["data"];
            let uses = d["uses"]
                .as_array()
                .unwrap()
                .iter()
                .map(|u| {
                    (
                        format!("{}:{}", u["path"]["text"].as_str().unwrap(), u["line"]),
                        u["kind"].as_str().unwrap().to_string(),
                        u["direct"].as_bool().unwrap(),
                    )
                })
                .collect();
            (
                d["name"].as_str().unwrap().to_string(),
                d["change"].as_str().unwrap().to_string(),
                d["from"].as_str().unwrap_or("").to_string(),
                uses,
            )
        })
        .collect()
}

#[test]
fn impact_diff_loads_a_path_with_a_space() {
    let f = diff_fixture();
    let p = f.root.join("src/sp ace.py");
    w(
        &p,
        "def py_old(a):\n    return a\n\ndef caller():\n    return py_old(1)\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "space"]);
    fs::write(&p, "def py_new2(a, b):\n    return a\n").unwrap();

    let o = f.run(&["impact", "--diff", "--json=greeg", "--budget", "0"]);
    assert_eq!(o.status.code(), Some(0));
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let got = changes(&out);
    let old = got
        .iter()
        .find(|c| c.0 == "py_old")
        .unwrap_or_else(|| panic!("py_old: {got:?}"));
    assert_eq!(old.1, "removed");
    // `caller` is deleted in the same edit, so its call is not in the current
    // tree and no use is reported
    assert!(old.3.is_empty(), "{:?}", old.3);
    let paths: Vec<String> = json_lines(&out)
        .iter()
        .filter(|r| r["type"] == "file")
        .map(|r| r["data"]["path"]["text"].as_str().unwrap().to_string())
        .collect();
    assert!(paths.contains(&"src/sp ace.py".to_string()), "{paths:?}");
    let ft = footer_of(&out)["data"].clone();
    assert!(ft.get("skipped_unreadable").is_none(), "{ft}");

    let text = f.out(&["impact", "--diff"]);
    assert!(!text.contains('\t'), "{text:?}");
    assert!(!text.contains("0 definitions changed"), "{text}");
}

#[test]
fn impact_diff_classifies_a_use_past_the_400th_file() {
    let f = diff_fixture();
    for i in 0..400 {
        w(
            &f.root.join(format!("s/a{i:03}.rs")),
            "pub const S: &str = \"target\";\n",
        );
    }
    w(&f.root.join("zz.rs"), "fn late() { target(1); }\n");
    w(&f.root.join("defs.rs"), "pub fn target(_: u32) {}\n");
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "many"]);
    w(
        &f.root.join("defs.rs"),
        "pub fn target(_: u32, _b: u32) {}\n",
    );

    let o = f.run(&["impact", "--diff", "--json=greeg", "--budget", "0"]);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let uses: Vec<serde_json::Value> = json_lines(&out)
        .iter()
        .filter(|r| r["type"] == "change")
        .flat_map(|r| r["data"]["uses"].as_array().unwrap().clone())
        .collect();
    let late = uses
        .iter()
        .find(|u| u["path"]["text"] == "zz.rs")
        .unwrap_or_else(|| panic!("zz.rs use: {}", &out[..out.len().min(2000)]));
    assert_eq!(late["container"], "late", "{late}");
}

#[test]
fn impact_diff_lists_a_removed_function_named_as_a_value() {
    let f = diff_fixture();
    w(
        &f.root.join("defs.py"),
        "class GoneError(Exception):\n    pass\n\ndef on_event(e):\n    pass\n",
    );
    w(
        &f.root.join("uses.py"),
        "from defs import GoneError, on_event\n\nbus.subscribe(on_event)\nhandlers = [on_event]\n\ntry:\n    run()\nexcept GoneError:\n    pass\n\nok = isinstance(x, GoneError)\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "py"]);
    f.indexed();
    fs::write(f.root.join("defs.py"), "").unwrap();

    for mode in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["impact", "--diff", "--json=greeg", "--budget", "0"];
        args.extend_from_slice(mode);
        let o = f.run(&args);
        assert_eq!(o.status.code(), Some(0), "{mode:?}");
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let got = changes(&out);
        let records: Vec<_> = json_lines(&out)
            .into_iter()
            .filter(|r| r["type"] == "change")
            .collect();
        let find = |name: &str| got.iter().find(|c| c.0 == name).unwrap();
        let total = |name: &str| {
            records.iter().find(|r| r["data"]["name"] == name).unwrap()["data"]["uses_total"]
                .as_u64()
                .unwrap()
        };
        let ev = find("on_event");
        for line in ["uses.py:3", "uses.py:4"] {
            assert!(
                ev.3.contains(&(line.into(), "ident".into(), true)),
                "{mode:?}: {ev:?}"
            );
        }
        assert_eq!(total("on_event"), 3, "{mode:?}: {ev:?}");
        let gone = find("GoneError");
        assert!(
            gone.3
                .contains(&("uses.py:11".into(), "ident".into(), true)),
            "{mode:?}: {gone:?}"
        );
        assert!(gone.3.iter().any(|u| u.0 == "uses.py:8"), "{gone:?}");
        assert_eq!(total("GoneError"), 3, "{mode:?}: {gone:?}");
        for c in [ev, gone] {
            let at: Vec<_> = c.3.iter().filter(|u| u.0 == "uses.py:1").collect();
            assert_eq!(at.len(), 1, "{mode:?}: {c:?}");
            assert_eq!(at[0].1, "import", "{mode:?}: {c:?}");
        }

        let mut targs = vec!["impact", "--diff"];
        targs.extend_from_slice(mode);
        let text = f.out(&targs);
        let at = text.find("named as a value").expect(&text);
        assert!(text[at..].contains("bus.subscribe(on_event)"), "{text}");
        assert!(text[at..].contains("isinstance(x, GoneError)"), "{text}");
        assert!(
            text.contains("3 uses of on_event in 1 file to update"),
            "{text}"
        );
        assert!(!text.contains("no uses of on_event"), "{text}");
        assert!(!text.contains("no use of on_event"), "{text}");
    }
}

/// The uses of `name` in the `change` records of a `--json=greeg` answer, and
/// its `uses_total`.
fn uses_of(out: &str, name: &str) -> (Vec<(String, String, bool)>, u64) {
    let uses = changes(out)
        .into_iter()
        .find(|c| c.0 == name)
        .unwrap_or_else(|| panic!("{name}: {out}"))
        .3;
    let total = json_lines(out)
        .iter()
        .find(|r| r["type"] == "change" && r["data"]["name"] == name)
        .unwrap()["data"]["uses_total"]
        .as_u64()
        .unwrap();
    (uses, total)
}

#[test]
fn impact_diff_skips_locals_named_like_a_removed_method() {
    let f = diff_fixture();
    w(
        &f.root.join("box.py"),
        "class Box:\n    def items(self):\n        return []\n",
    );
    w(
        &f.root.join("walk.py"),
        "def walk(items):\n    for item in items:\n        print(item)\n    return items\n",
    );
    w(
        &f.root.join("src/machine.rs"),
        "pub struct Machine;\n\nimpl Machine {\n    pub fn state(&self) -> u8 {\n        0\n    }\n}\n",
    );
    w(
        &f.root.join("src/step.rs"),
        "pub fn step(state: u8) -> u8 {\n    match state {\n        0 => 1,\n        _ => 0,\n    }\n}\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "methods"]);
    f.indexed();
    fs::write(f.root.join("box.py"), "class Box:\n    pass\n").unwrap();
    fs::write(
        f.root.join("src/machine.rs"),
        "pub struct Machine;\n\nimpl Machine {}\n",
    )
    .unwrap();

    for mode in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["impact", "--diff", "--json=greeg", "--budget", "0"];
        args.extend_from_slice(mode);
        let out = f.out(&args);
        for name in ["items", "state"] {
            let (uses, total) = uses_of(&out, name);
            assert!(uses.iter().all(|u| u.1 != "ident"), "{mode:?}: {uses:?}");
            assert_eq!(total, 0, "{mode:?}: {name}: {uses:?}");
        }
        let mut targs = vec!["impact", "--diff"];
        targs.extend_from_slice(mode);
        let text = f.out(&targs);
        assert!(text.contains("method"), "{mode:?}: {text}");
        assert!(!text.contains("named as a value"), "{mode:?}: {text}");
    }
}

#[test]
fn impact_diff_skips_bindings_of_a_removed_function_name() {
    let f = diff_fixture();
    w(
        &f.root.join("defs.py"),
        "def count(xs):\n    return len(xs)\n",
    );
    w(
        &f.root.join("uses.py"),
        "from defs import count\n\ncount = 0\nfor count in range(3):\n    pass\nwith open(p) as count:\n    pass\nbus.subscribe(count)\ncount = row[\"count\"]\ncount = 0  # count so far\ncount = self.count\ncount = count([])\n",
    );
    w(
        &f.root.join("src/tally.rs"),
        "pub fn count() -> u8 {\n    0\n}\n",
    );
    w(
        &f.root.join("src/sum.rs"),
        "pub fn sum() -> u8 {\n    let mut count = 0;\n    1\n}\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "count"]);
    f.indexed();
    fs::write(f.root.join("defs.py"), "").unwrap();
    fs::write(f.root.join("src/tally.rs"), "").unwrap();

    for mode in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["impact", "--diff", "--json=greeg", "--budget", "0"];
        args.extend_from_slice(mode);
        let out = f.out(&args);
        let records: Vec<_> = changes(&out)
            .into_iter()
            .filter(|c| c.0 == "count")
            .collect();
        assert!(!records.is_empty(), "{mode:?}: {out}");
        for c in &records {
            for line in [
                "uses.py:3",
                "uses.py:4",
                "uses.py:6",
                "uses.py:9",
                "uses.py:10",
                "src/sum.rs:2",
            ] {
                assert!(c.3.iter().all(|u| u.0 != line), "{mode:?}: {line}: {c:?}");
            }
        }
        let (uses, total) = uses_of(&out, "count");
        assert!(
            uses.contains(&("uses.py:8".into(), "ident".into(), true)),
            "{mode:?}: {uses:?}"
        );
        assert!(
            uses.contains(&("uses.py:1".into(), "import".into(), true)),
            "{mode:?}: {uses:?}"
        );
        // past the binding, the line counts as its other occurrence
        assert!(
            uses.contains(&("uses.py:11".into(), "member".into(), false)),
            "{mode:?}: {uses:?}"
        );
        assert!(
            uses.contains(&("uses.py:12".into(), "call".into(), true)),
            "{mode:?}: {uses:?}"
        );
        assert_eq!(total, 4, "{mode:?}: {uses:?}");
    }
}

#[test]
fn impact_diff_counts_value_uses_past_the_site_cap() {
    let f = diff_fixture();
    w(&f.root.join("defs.py"), "def cb(x):\n    return x\n");
    let mut calls = String::new();
    for i in 0..398 {
        calls.push_str(&format!("y{i} = cb({i})\n"));
    }
    w(&f.root.join("calls.py"), &calls);
    w(&f.root.join("values.py"), &"xs = [cb]\n".repeat(5));
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "cap"]);
    fs::write(f.root.join("defs.py"), "").unwrap();

    let text = f.out(&["impact", "--diff", "--budget", "0"]);
    assert!(text.contains("5 uses of cb named as a value"), "{text}");
}

#[test]
fn impact_diff_lists_a_removed_unit_struct_named_as_a_value() {
    let f = diff_fixture();
    w(&f.root.join("src/gone.rs"), "pub struct Gone;\n");
    w(
        &f.root.join("src/make.rs"),
        "pub fn make() {\n    let _g = Gone;\n}\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "unit"]);
    f.indexed();
    fs::write(f.root.join("src/gone.rs"), "").unwrap();

    for mode in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["impact", "--diff", "--json=greeg", "--budget", "0"];
        args.extend_from_slice(mode);
        let out = f.out(&args);
        let got = changes(&out);
        let gone = got.iter().find(|c| c.0 == "Gone").unwrap();
        assert!(
            gone.3
                .contains(&("src/make.rs:2".into(), "ident".into(), true)),
            "{mode:?}: {gone:?}"
        );
        let total = json_lines(&out)
            .iter()
            .find(|r| r["type"] == "change" && r["data"]["name"] == "Gone")
            .unwrap()["data"]["uses_total"]
            .as_u64()
            .unwrap();
        assert!(total >= 1, "{mode:?}");
        let mut targs = vec!["impact", "--diff"];
        targs.extend_from_slice(mode);
        let text = f.out(&targs);
        assert!(!text.contains("no uses of Gone"), "{text}");
    }
}

#[test]
fn impact_diff_lists_changed_definitions_and_the_uses_to_update() {
    let f = diff_fixture();
    f.indexed();
    // staged: a new parameter; unstaged: a rename and a body change; untracked:
    // a new file that already calls the new name
    let util = f.root.join("src/util.rs");
    let text = fs::read_to_string(&util).unwrap();
    fs::write(
        &util,
        text.replace("pub fn scale(x: u32)", "pub fn scale(x: u32, by: u32)"),
    )
    .unwrap();
    git(&f, &["add", "src/util.rs"]);
    let text = fs::read_to_string(&util).unwrap();
    fs::write(
        &util,
        text.replace("pub fn load_config()", "pub fn read_config()")
            .replace("    1\n", "    0 + 1\n"),
    )
    .unwrap();
    w(
        &f.root.join("src/fresh.rs"),
        "pub fn fresh() -> u32 {\n    crate::util::read_config()\n}\n",
    );

    for mode in [&["--fresh", "stat"][..], &["--no-index"][..]] {
        let mut args = vec!["impact", "--diff", "--json=greeg", "--budget", "0"];
        args.extend_from_slice(mode);
        let o = f.run(&args);
        assert_eq!(o.status.code(), Some(0), "{mode:?}");
        let got = changes(&String::from_utf8_lossy(&o.stdout));
        let find = |name: &str| {
            got.iter()
                .find(|c| c.0 == name)
                .unwrap_or_else(|| panic!("{name}: {got:?}"))
        };
        let read = find("read_config");
        assert_eq!(
            (read.1.as_str(), read.2.as_str()),
            ("renamed", "load_config"),
            "{mode:?}"
        );
        assert_eq!(
            read.3,
            [
                ("src/app.rs:1".into(), "import".into(), true),
                ("src/app.rs:4".into(), "call".into(), true),
                ("tests/app.rs:3".into(), "call".into(), true),
            ],
            "{mode:?}: the new file's call of the new name is not a use"
        );
        let scale = find("scale");
        assert_eq!(scale.1, "signature");
        assert!(
            scale
                .3
                .contains(&("src/app.rs:4".into(), "call".into(), true)),
            "{scale:?}"
        );
        assert!(
            scale
                .3
                .contains(&("src/app.rs:1".into(), "import".into(), false)),
            "an import stays valid: {scale:?}"
        );
        let tidy = find("tidy");
        assert_eq!(tidy.1, "body");
        assert_eq!(
            tidy.3,
            [("src/app.rs:8".into(), "call".into(), false)],
            "a call in a format string counts; a body change breaks nothing"
        );
        assert_eq!(find("fresh").1, "added");
    }

    // text names each change and the uses to update
    let text = f.out(&["impact", "--diff"]);
    assert!(text.contains("renamed from load_config"), "{text}");
    assert!(
        text.contains("3 uses of load_config in 2 files to update"),
        "{text}"
    );
    assert!(text.contains("src/fresh.rs  untracked"), "{text}");

    // --staged: only the staged signature change
    let staged = changes(&f.out(&[
        "impact",
        "--diff",
        "--staged",
        "--json=greeg",
        "--budget",
        "0",
    ]));
    assert_eq!(
        staged.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        ["scale"]
    );

    // committed changes against an older revision; nothing against HEAD
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "change"]);
    let o = f.run(&["impact", "--diff"]);
    assert_eq!(o.status.code(), Some(1), "nothing changed since HEAD");
    assert!(String::from_utf8_lossy(&o.stdout).contains("no changes"));
    let since = changes(&f.out(&[
        "impact",
        "--diff",
        "HEAD~1",
        "--json=greeg",
        "--budget",
        "0",
    ]));
    assert!(
        since
            .iter()
            .any(|c| c.0 == "read_config" && c.1 == "renamed"),
        "{since:?}"
    );
    // a side branch from the base: diffed directly, its own file reads as
    // deleted; from the merge base, only this branch's changes show
    git(&f, &["switch", "-q", "-c", "side", "HEAD~1"]);
    w(&f.root.join("src/side.rs"), "pub fn side_only() {}\n");
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "side"]);
    git(&f, &["switch", "-q", "main"]);
    let files = |rev: &str| -> Vec<(String, String)> {
        json_lines(&f.out(&["impact", "--diff", rev, "--json=greeg", "--budget", "0"]))
            .iter()
            .filter(|r| r["type"] == "file")
            .map(|r| {
                (
                    r["data"]["path"]["text"].as_str().unwrap().to_string(),
                    r["data"]["status"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    assert!(files("side").contains(&("src/side.rs".into(), "deleted".into())));
    let since_fork = files("side...");
    assert!(
        !since_fork.iter().any(|(p, _)| p == "src/side.rs"),
        "{since_fork:?}"
    );
    assert!(
        since_fork.contains(&("src/util.rs".into(), "modified".into())),
        "{since_fork:?}"
    );
}

#[test]
fn impact_diff_outside_git_or_with_a_bad_revision_fails() {
    let f = empty_fixture();
    fs::remove_dir_all(f.root.join(".git")).unwrap();
    w(&f.root.join("a.rs"), "fn a() {}\n");
    let o = f.run(&["impact", "--diff"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("not inside a git work tree"));
    let f = diff_fixture();
    let o = f.run(&["impact", "--diff", "no-such-rev"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown revision no-such-rev"));
    let o = f.run(&["impact", "--staged"]);
    assert_eq!(o.status.code(), Some(2), "--staged needs --diff");
}

/// `refs` and `impact` read the index more than once. After an edit the
/// first read answers the changed file from disk; the later ones (the
/// definition lookup, the callers) must see it too, not the index's old
/// spans, which put `tidy`'s definition inside its old body.
#[test]
fn verbs_that_read_the_index_twice_see_an_edited_file() {
    // with other files the edit is a delta; alone it rebuilds the index and
    // the verbs scan meanwhile
    for others in [20, 0] {
        let f = empty_fixture();
        for i in 0..others {
            w(
                &f.root.join(format!("src/m{i}.rs")),
                &format!("pub fn m{i}() {{}}\n"),
            );
        }
        w(
            &f.root.join("src/util.rs"),
            "pub fn scale(x: u32) -> u32 {\n    x * 2\n}\n\npub fn tidy() -> u32 {\n    1\n}\n\npub fn user() -> u32 {\n    tidy()\n}\n",
        );
        f.indexed();
        // the same lines, shifted by the bytes of a longer signature
        w(
            &f.root.join("src/util.rs"),
            "pub fn scale(x: u32, by: u32, extra: u32) -> u32 {\n    x * 2\n}\n\npub fn tidy() -> u32 {\n    1\n}\n\npub fn user() -> u32 {\n    tidy()\n}\n",
        );
        let impact = f.out(&["impact", "tidy", "--fresh", "stat"]);
        let callers = &impact[impact.find("callers by name").expect(&impact)..];
        assert!(callers.contains("9  user ×1"), "{others}: {impact}");
        assert!(
            !callers.contains("tidy ×1"),
            "{others}: a definition is not its own caller: {impact}"
        );
        assert!(!impact.contains("not checked"), "{others}: {impact}");
        let refs = f.out(&["refs", "tidy", "--fresh", "stat"]);
        assert!(
            refs.contains("defined at  src/util.rs:5"),
            "{others}: {refs}"
        );
    }
}

/// `greeg foo index` used to build an index and `greeg foo budget none` to
/// save a config value: a subcommand after a pattern is refused before
/// anything runs, and both spellings that search a path of that name work.
#[test]
fn a_subcommand_after_a_pattern_is_refused_and_writes_nothing() {
    let f = empty_fixture();
    for dir in ["index", "stats", "budget", "purge", "man"] {
        w(&f.root.join(dir).join("a.txt"), "foo here\n");
    }
    let (config, stats) = (f.base.join("config"), f.base.join("stats"));
    fs::create_dir_all(&config).unwrap();
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .current_dir(&f.root)
            .env("GREEG_CONFIG_DIR", &config)
            .env("GREEG_INDEX_DIR", &f.index)
            .env("GREEG_STATS_DIR", &stats)
            .env("GREEG_STATS", "1")
            .env("HOME", f.base.join("home"))
            .env("XDG_CACHE_HOME", f.base.join("cache"))
            .env_remove("GREEG_BUDGET")
            .env_remove("GREEG_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap()
    };
    for args in [
        &["foo", "index"][..],
        &["foo", "budget", "none"],
        &["foo", "stats", "enable"],
        &["foo", "purge", "--yes"],
        &["foo", "hook", "claude"],
        &["foo", "man"],
        &["foo", "def", "x"],
        &["-l", "foo", "index"],
    ] {
        let out = run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let name = args
            .iter()
            .find(|a| !a.starts_with('-') && **a != "foo")
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        assert!(
            stderr.contains(&format!("greeg PATTERN -- {name}")),
            "{args:?}: {stderr}"
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "{args:?}");
        assert!(!f.index.exists() && !stats.exists(), "{args:?}");
    }
    for args in [
        &["--no-session", "-l", "foo", "--", "index"][..],
        &["--no-session", "-l", "foo", "./index"],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("index/a.txt"),
            "{args:?}: {out:?}"
        );
    }
}

/// A tree with hidden files and directories for `--hidden`: nested hidden
/// entries, ignore rules inside and above a hidden directory, an ignored
/// hidden file, a binary file and `.git/` content, each holding `needle`.
fn hidden_fixture() -> Fixture {
    let f = empty_fixture();
    let r = &f.root;
    w(&r.join("src/a.rs"), "fn needle() {}\n");
    w(&r.join(".env.example"), "NEEDLE=needle\n");
    w(&r.join(".github/workflows/ci.yml"), "run: needle\n");
    w(&r.join(".github/workflows/gen.yml"), "run: needle\n");
    w(&r.join(".github/.nested/.deeper/x.txt"), "needle here\n");
    w(&r.join(".github/.gitignore"), "skipme.txt\n");
    w(&r.join(".github/skipme.txt"), "needle\n");
    w(&r.join(".ignored-hidden.txt"), "needle\n");
    fs::write(r.join(".github/bin.dat"), b"\x00needle\x00").unwrap();
    w(&r.join(".git/needle.txt"), "needle in git\n");
    w(
        &r.join(".gitignore"),
        "# needle\n.ignored-hidden.txt\n.github/workflows/gen.yml\n",
    );
    f
}

/// `--hidden` answers from the index (hidden entries read or walked from
/// disk) and gives what a scan gives, in every output mode.
#[test]
fn hidden_searches_use_the_index_and_match_a_scan() {
    let f = hidden_fixture();
    f.indexed();
    let compare = |f: &Fixture, label: &str| {
        for args in [
            vec!["-l", "--sort", "path", "needle"],
            vec!["-c", "--sort", "path", "needle"],
            vec!["--budget", "0", "--no-ladder", "needle"],
            vec!["--no-ladder", "needle"],
            vec!["-l", "--sort", "path", "-g", "!.git/", "needle"],
            vec!["-l", "--sort", "path", "-g", "*.yml", "needle"],
            vec!["-l", "--sort", "path", "-t", "yaml", "needle"],
            vec!["-l", "--sort", "path", "needle", ".github"],
            vec!["-l", "--sort", "path", "needle", "src", ".github/.nested"],
            vec!["--json=rg", "needle"],
        ] {
            let mut indexed = vec!["--hidden"];
            indexed.extend(&args);
            let mut scanned = indexed.clone();
            scanned.push("--no-index");
            let (i, s) = (f.run(&indexed), f.run(&scanned));
            assert_eq!(i.status.code(), s.status.code(), "{label} {args:?}");
            let text = |o: &Output| {
                let out = String::from_utf8_lossy(&o.stdout).into_owned();
                if args[0] == "--json=rg" {
                    out.lines()
                        .filter(|l| l.contains("\"type\":\"match\""))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else if args[0] == "-l" || args[0] == "-c" {
                    out
                } else {
                    pairs(&out).into_iter().collect::<Vec<_>>().join("\n")
                }
            };
            assert_eq!(text(&i), text(&s), "{label} {args:?}");
            // a path naming an unindexed (hidden) directory is scanned on its own;
            // --json=rg takes no --explain
            if args.iter().any(|a| a.starts_with(".github")) || args[0] == "--json=rg" {
                continue;
            }
            let explain = f.err(&[&indexed[..], &["--explain"]].concat());
            assert!(
                explain.contains("source index") && !explain.contains("index not used"),
                "{label} {args:?}: {explain}"
            );
        }
    };
    compare(&f, "built");
    let all = f.out(&["--hidden", "-l", "--sort", "path", "-g", "!.git/", "needle"]);
    assert_eq!(
        all,
        ".env.example\n.github/.nested/.deeper/x.txt\n.github/workflows/ci.yml\n.gitignore\nsrc/a.rs\n"
    );
    // edits after the build: a hidden file changed, one created, one deleted, a new hidden directory
    w(&f.root.join(".env.example"), "nothing\n");
    w(&f.root.join(".github/new.txt"), "needle\n");
    fs::remove_file(f.root.join(".github/.nested/.deeper/x.txt")).unwrap();
    w(&f.root.join(".newdir/y.txt"), "needle\n");
    compare(&f, "edited");
}

/// The symbol verbs keep the scan for `--hidden`: hidden files have no
/// symbols in the index, and their text-search fallback must not take the
/// index path that `--hidden` searches now use.
#[test]
fn symbol_verbs_scan_for_hidden() {
    let f = hidden_fixture();
    f.indexed();
    for verb in [
        ["def", "needle"],
        ["refs", "needle"],
        ["callers", "needle"],
        ["impls", "needle"],
        ["impact", "needle"],
    ] {
        let out = f.out(&[verb[0], verb[1], "--hidden", "--json"]);
        assert!(out.contains("\"source\":\"scan\""), "{verb:?}: {out}");
    }
}

/// `impact --diff` scans for `--hidden` too, and says so.
#[test]
fn impact_diff_scans_for_hidden() {
    let f = diff_fixture();
    // a committed hidden caller, found only by a --hidden search
    w(
        &f.root.join(".tools/use.rs"),
        "fn tool() -> u32 {\n    load_config()\n}\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "hidden caller"]);
    f.indexed();
    w(
        &f.root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n    8\n}\n\npub fn scale(x: u32) -> u32 {\n    x * 2\n}\n\npub fn tidy() -> u32 {\n    1\n}\n",
    );
    // the first queries after an edit fold it into the index, or queue a
    // rebuild that answers a moment later
    let plain = (0..100)
        .map(|i| {
            if i > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            f.out(&["impact", "--diff", "--json=greeg", "--budget", "0"])
        })
        .find(|o| o.contains("\"source\":\"index\""))
        .expect("impact --diff never answered from the index");
    assert!(!plain.contains(".tools/use.rs"), "{plain}");
    let out = f.out(&[
        "impact",
        "--diff",
        "--json=greeg",
        "--budget",
        "0",
        "--hidden",
    ]);
    assert!(out.contains("\"source\":\"scan\""), "{out}");
    assert!(out.contains("\"text\":\".tools/use.rs\""), "{out}");
}

/// A module name that ends one path and runs into the next one in path order
/// (`a/foo`, `bar.rs`) is no module file: `def foobar` finds nothing.
#[test]
fn a_module_name_straddling_two_paths_is_no_match() {
    let f = empty_fixture();
    w(&f.root.join("a/foo"), "x\n");
    w(&f.root.join("bar.rs"), "fn z() {}\n");
    assert!(f.run(&["index"]).status.success());
    for args in [&["def", "foobar"][..], &["def", "-i", "FOOBAR"]] {
        let out = f.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(stdout.contains("no definition found"), "{args:?}: {stdout}");
    }
}

/// A panic in the index path answers from a scan, for every verb that has one,
/// and is a rebuild error (exit 2) for those that have none: never exit 101.
#[test]
fn a_panic_in_the_index_path_never_ends_a_verb_with_101() {
    let f = diff_fixture();
    f.indexed();
    w(
        &f.root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n    8\n}\n\npub fn scale(x: u32) -> u32 {\n    x * 2\n}\n\npub fn tidy() -> u32 {\n    1\n}\n",
    );
    let panic = [("GREEG_DEBUG_PANIC", std::ffi::OsStr::new("1"))];
    let scanned: &[&[&str]] = &[
        &["load_config"],
        // no hits: the relaxed rungs read the index's names after the answer
        &["load_confg"],
        &["def", "load_config"],
        &["refs", "load_config"],
        &["callers", "load_config"],
        &["impls", "load_config"],
        &["impact", "load_config"],
        &["impact", "--diff"],
        &["outline", "src/util.rs"],
        &["show", "src/util.rs:2"],
    ];
    // what agents read (text) and the JSON records
    let modes: [&[&str]; 2] = [&[], &["--json=greeg", "--budget", "0"]];
    for (args, mode) in scanned
        .iter()
        .flat_map(|a| modes.iter().map(move |m| (a, m)))
    {
        let args = [args, &["--no-persist"][..], mode].concat();
        let out = f.run_env(&args, &panic);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "{args:?}: {out:?}"
        );
        assert!(
            stderr.contains("internal error in the index path"),
            "{args:?}: {stderr}"
        );
        assert!(
            !stdout.contains("\"source\":\"index\""),
            "{args:?}: {stdout}"
        );
        let scan = f.out(&[&args[..], &["--no-index"]].concat());
        assert_eq!(timeless(&stdout), timeless(&scan), "{args:?}");
    }
    // block mode reads the index again after the answer, for its reads
    let args = ["def", "load_config", "--mode", "block", "--no-persist"];
    let out = f.run_env(&args, &panic);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let scan = f.out(&[&args[..], &["--no-index"]].concat());
    assert_eq!(String::from_utf8_lossy(&out.stdout), scan);
    for args in [&["map"][..], &["find", "load", "config"]] {
        let args = [args, &["--no-persist", "--json=greeg"][..]].concat();
        let out = f.run_env(&args, &panic);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(stdout.contains("\"rebuilding\""), "{args:?}: {stdout}");
    }
}

/// `text` without its `elapsed_ms` values.
fn timeless(text: &str) -> String {
    let mut parts = text.split("\"elapsed_ms\":");
    let mut out = parts.next().unwrap_or_default().to_string();
    for p in parts {
        out.push_str(p.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.'));
    }
    out
}

/// A verification stamp from the future (the wall clock stepped back) does not
/// let the index answer unchecked: an edit and a new file are found, as a scan
/// finds them.
#[test]
fn a_verification_stamp_from_the_future_is_not_trusted() {
    let f = fixture();
    f.indexed();
    let layout = greeg_index::format_dir(&f.index);
    let mut m = greeg_index::read_manifest(&layout).unwrap();
    m.verified_unix_ms = greeg_index::now_ms() + 3_600_000;
    greeg_index::write_manifest(&layout, &m).unwrap();
    w(
        &f.root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n    marker_zeta()\n}\n",
    );
    w(
        &f.root.join("src/new.rs"),
        "pub fn marker_zeta() -> u32 {\n    7\n}\n",
    );
    let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "marker_zeta"]));
    assert_eq!(scanned.len(), 2);
    let args = ["--fresh", "auto", "--budget", "0", "marker_zeta"];
    assert_eq!(pairs(&f.out(&args)), scanned);
}

/// The freshness checks to test a tree change under: the stat pass, and on
/// macOS the FSEvents read.
fn fresh_modes() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["stat", "fsevents"]
    } else {
        &["stat"]
    }
}

/// `pattern`'s `path:line` pairs under `--fresh mode`, from the index. FSEvents
/// may wait for its read as long as it must; on a machine too loaded even for
/// that, the stat pass answers, and this says so.
fn fresh_pairs(f: &Fixture, mode: &str, pattern: &str) -> BTreeSet<String> {
    let cutoff = [(
        "GREEG_DEBUG_FSEVENTS_CUTOFF_MS",
        std::ffi::OsStr::new("5000"),
    )];
    let args = ["--fresh", mode, "--budget", "0", "--json=greeg", pattern];
    let o = f.run_env(&args, &cutoff);
    assert!(matches!(o.status.code(), Some(0 | 1)), "{o:?}");
    let mut found = BTreeSet::new();
    let mut path = String::new();
    for l in String::from_utf8_lossy(&o.stdout).lines() {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        match v["type"].as_str() {
            Some("begin") => path = v["data"]["path"]["text"].as_str().unwrap().to_string(),
            Some("match") => {
                found.insert(format!("{path}:{}", v["data"]["line"]));
            }
            Some("footer") => {
                let oc = &v["data"]["outcome"];
                assert_eq!(oc["source"], "index", "{mode}: {l}");
                if oc["fresh"] != mode {
                    // under CI the event read is never this slow
                    assert!(std::env::var_os("CI").is_none(), "{mode}: {l}");
                    eprintln!("--fresh {mode} was answered by {}", oc["fresh"]);
                }
            }
            _ => {}
        }
    }
    found
}

/// Files enough that one change stays a delta, under the rebuild threshold.
fn filler(f: &Fixture) {
    for i in 0..40 {
        w(&f.root.join(format!("filler/f{i:02}.txt")), "hay\n");
    }
}

/// A file added while its directory's mtime is restored (`rsync -a`,
/// `tar x`, `cp -a`) is found: the directory's change time moved.
#[test]
fn an_entry_added_with_the_directory_mtime_restored_is_found() {
    for mode in fresh_modes() {
        let f = fixture();
        filler(&f);
        w(&f.root.join("d/old.txt"), "old\n");
        f.indexed();
        let d = f.root.join("d");
        let r = f.base.join("ref");
        let touch = |args: &[&std::ffi::OsStr]| {
            assert!(Command::new("touch").args(args).status().unwrap().success());
        };
        touch(&["-r".as_ref(), d.as_os_str(), r.as_os_str()]);
        w(&d.join("new.txt"), "needle_kappa\n");
        touch(&["-r".as_ref(), r.as_os_str(), d.as_os_str()]);
        let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "needle_kappa"]));
        assert_eq!(scanned.len(), 1);
        assert_eq!(fresh_pairs(&f, mode, "needle_kappa"), scanned, "{mode}");
    }
}

/// A directory unreadable when the index was built is listed once it is
/// readable: `chmod` moves its change time, not its mtime.
#[test]
fn a_directory_unreadable_at_build_is_indexed_once_readable() {
    use std::os::unix::fs::PermissionsExt;
    for mode in fresh_modes() {
        let f = fixture();
        filler(&f);
        let d = f.root.join("locked");
        w(&d.join("inner.txt"), "needle_lambda\n");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&d).is_ok() {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipped: this user reads a mode-000 directory (root)");
            return;
        }
        f.indexed();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "needle_lambda"]));
        assert_eq!(scanned.len(), 1);
        assert_eq!(fresh_pairs(&f, mode, "needle_lambda"), scanned, "{mode}");
    }
}

/// Files of a directory that was unreadable for a while are found once it is
/// readable again, whether or not the check in between dropped them.
#[test]
fn files_dropped_while_their_directory_was_unreadable_come_back() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let d = f.root.join("locked");
    w(&d.join("inner.txt"), "needle_mu\n");
    settle(&f.root);
    f.indexed();
    let args = ["--fresh", "stat", "--budget", "0", "needle_mu"];
    fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&d).is_ok() {
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipped: this user reads a mode-000 directory (root)");
        return;
    }
    // a verb's check while the directory is unreadable
    let _ = f.run(&["--fresh", "stat", "refs", "needle_mu"]);
    fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
    let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "needle_mu"]));
    assert_eq!(scanned.len(), 1);
    assert_eq!(pairs(&f.out(&args)), scanned);
}

/// A file the check cannot stat for a reason other than "not found" is not
/// deleted: a scan answers, and the index gains no tombstone and no newer
/// verification stamp.
#[test]
fn a_file_that_cannot_be_stat_ed_is_not_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    filler(&f);
    let d = f.root.join("locked");
    w(&d.join("inner.txt"), "needle_nu\n");
    w(&d.join("deep/more.txt"), "needle_nu\n");
    settle(&f.root);
    f.indexed();
    let manifest = || -> serde_json::Value {
        let o = f.run(&["--json", "index", "--status"]);
        serde_json::Deserializer::from_slice(&o.stdout)
            .into_iter::<serde_json::Value>()
            .next()
            .unwrap()
            .unwrap()
    };
    let before = manifest();
    // readable again whatever fails, so the fixture can be removed
    struct Unlock<'a>(&'a Path);
    impl Drop for Unlock<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let _unlock = Unlock(&d);
    fs::set_permissions(&d, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&d).is_ok() {
        eprintln!("skipped: this user reads a mode-000 directory (root)");
        return;
    }
    // past the window in which a check leaves the stamp as it is
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let scanned = pairs(&f.out_unreadable(&["--no-index", "--budget", "0", "needle_nu"]));
    let outcome = |args: &[&str]| -> serde_json::Value {
        let o = f.run(&[&["--fresh", "stat", "--json"][..], args].concat());
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|v| v["type"] == "footer")
            .expect("a footer")["data"]["outcome"]
            .clone()
    };
    let oc = outcome(&["--budget", "0", "needle_nu"]);
    assert_ne!(oc["source"], "index", "{oc}");
    assert_eq!(
        pairs(&f.out_unreadable(&["--fresh", "stat", "--budget", "0", "needle_nu"])),
        scanned
    );
    // a verb publishes its check before answering
    let _ = f.run(&["--fresh", "stat", "refs", "needle_nu"]);
    let _ = f.run(&["index", "--check", "--fresh", "stat"]);
    // map and find have no scan to fall back on
    for args in [&["map"][..], &["find", "needle"]] {
        let oc = outcome(args);
        assert_eq!(oc["exit"], 2, "{args:?}: {oc}");
        assert_eq!(oc["rebuilding"]["reason"], "unreadable", "{args:?}: {oc}");
    }
    let during = manifest();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(during["tombstones"], 0, "{during}");
    assert_eq!(during["deltas"], before["deltas"], "{during}");
    assert_eq!(
        during["verified_unix_ms"], before["verified_unix_ms"],
        "{during}"
    );
    let scanned = pairs(&f.out(&["--no-index", "--budget", "0", "needle_nu"]));
    assert_eq!(scanned.len(), 2);
    assert_eq!(
        pairs(&f.out(&["--fresh", "stat", "--budget", "0", "needle_nu"])),
        scanned
    );
    let oc = outcome(&["--budget", "0", "needle_nu"]);
    assert_eq!(oc["source"], "index", "{oc}");
    assert_eq!(manifest()["tombstones"], 0);
}

/// A build that runs out of file descriptors fails, or indexes every file:
/// never a subset published as complete.
#[test]
fn a_build_short_of_file_descriptors_fails_or_is_complete() {
    use std::os::unix::process::CommandExt;
    let f = empty_fixture();
    for d in 0..40 {
        for i in 0..100 {
            w(
                &f.root.join(format!("d{d:02}/f{i:03}.txt")),
                "needle_omicron\n",
            );
        }
    }
    settle(&f.root);
    let scanned = f.out(&["--no-index", "-l", "--sort", "path", "needle_omicron"]);
    assert_eq!(scanned.lines().count(), 4000);
    for limit in [14, 20] {
        let _ = fs::remove_dir_all(&f.index);
        let mut c = greeg();
        c.args(["index", "--quiet", "--index-dir"])
            .arg(&f.index)
            .current_dir(&f.root)
            .env("GREEG_STATS", "0");
        // SAFETY: setrlimit is async-signal-safe; nothing else runs before exec.
        unsafe {
            c.pre_exec(move || {
                let r = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let o = c.output().unwrap();
        if !o.status.success() {
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(err.contains("open files"), "limit {limit}: {err}");
            // before a query, which would queue a build of its own
            let status = f.out(&["index", "--status"]);
            assert!(status.starts_with("no index"), "limit {limit}: {status}");
            continue;
        }
        let index = f.out(&["--fresh", "none", "-l", "--sort", "path", "needle_omicron"]);
        assert_eq!(index, scanned, "limit {limit}: a subset was published");
    }
}

/// A background build that fails is recorded, and queries back off rather
/// than start it again each time; `doctor` shows the error, a search says so
/// once, and a build that succeeds clears the record.
#[test]
fn a_failed_background_build_is_recorded_and_not_respawned_per_query() {
    let f = fixture();
    let fail = [("GREEG_DEBUG_BUILD_FAIL", std::ffi::OsStr::new("1"))];
    let record = || -> Option<serde_json::Value> {
        let rd = fs::read_dir(&f.index).ok()?;
        rd.flatten()
            .map(|e| e.path().join("BUILD_FAILED"))
            .find_map(|p| fs::read(p).ok())
            .map(|b| serde_json::from_slice(&b).unwrap())
    };
    let first = f.run_env(&["handle_request"], &fail);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // a build writes the record as it starts, and its error when it fails,
    // then lets its marker go
    while !record().is_some_and(|r| r["error"] != "the build did not finish")
        || f.out(&["doctor"]).contains("build in progress")
    {
        assert!(std::time::Instant::now() < deadline, "no failure recorded");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let second = f.run_env(&["handle_request"], &fail);
    let note = String::from_utf8_lossy(&second.stderr);
    assert!(note.contains("background index build failed"), "{note}");
    let third = f.run_env(&["handle_request"], &fail);
    assert!(
        !String::from_utf8_lossy(&third.stderr).contains("build failed"),
        "said once"
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(record().unwrap()["attempts"], 1, "a build was respawned");
    let doctor = f.out(&["doctor"]);
    assert!(doctor.contains("GREEG_DEBUG_BUILD_FAIL"), "{doctor}");
    // map needs the index: it says why there is none, without waiting
    let map = f.run(&["--json", "map"]);
    assert_eq!(map.status.code(), Some(2));
    let map = String::from_utf8_lossy(&map.stdout);
    assert!(map.contains(r#""reason":"build-failed""#), "{map}");
    f.indexed();
    assert!(
        record().is_none(),
        "a build that succeeds clears the record"
    );
}

/// Sets a directory's mode, and puts back 0755 when dropped so the fixture
/// can be removed whatever the test did.
struct Mode(Vec<PathBuf>);

impl Mode {
    fn set(dirs: Vec<PathBuf>, mode: u32) -> Mode {
        use std::os::unix::fs::PermissionsExt;
        for d in &dirs {
            fs::set_permissions(d, fs::Permissions::from_mode(mode)).unwrap();
        }
        Mode(dirs)
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        for d in &self.0 {
            let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o755));
        }
    }
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// 200 files, an index of them with nothing deferred, then one more
/// definition (`ro_token`) the index lacks.
fn indexed_with_an_edit() -> (Fixture, PathBuf) {
    let f = fixture();
    for i in 0..200 {
        w(
            &f.root.join(format!("many/f{i}.rs")),
            &format!("pub fn many_{i}() -> u32 {{\n    {i}\n}}\n"),
        );
    }
    f.indexed();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !f.err(&["many_1", "--explain"]).contains("0 deferred") {
        assert!(std::time::Instant::now() < deadline, "never settled");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let edited = f.root.join("many/f1.rs");
    let mut body = fs::read_to_string(&edited).unwrap();
    body.push_str("pub fn ro_token() {}\n");
    fs::write(&edited, body).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    let layout = greeg_index::format_dir(&f.index);
    (f, layout)
}

/// With the index directory unwritable, a verb answers from a scan, once
/// said on stderr, and the graph verbs say why they cannot answer.
#[test]
fn an_unwritable_index_directory_answers_from_a_scan() {
    if is_root() {
        return;
    }
    let (f, layout) = indexed_with_an_edit();
    let _mode = Mode::set(vec![layout.clone()], 0o500);
    let def = f.run(&["def", "ro_token"]);
    assert_eq!(def.status.code(), Some(0), "{def:?}");
    let out = String::from_utf8_lossy(&def.stdout);
    assert!(out.contains("ro_token"), "{out}");
    let err = String::from_utf8_lossy(&def.stderr);
    assert_eq!(err.matches(layout.to_str().unwrap()).count(), 1, "{err}");
    assert!(!err.contains("apply delta"), "{err}");
    for args in [&["refs", "ro_token"][..], &["outline", "many/f1.rs"][..]] {
        let o = f.run(args);
        assert_eq!(o.status.code(), Some(0), "{args:?} {o:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!err.contains("apply delta"), "{args:?} {err}");
    }
    let map = f.run(&["map", ".", "--json"]);
    assert_eq!(map.status.code(), Some(2), "{map:?}");
    let last = String::from_utf8_lossy(&map.stdout)
        .lines()
        .last()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(
        v["data"]["outcome"]["rebuilding"]["reason"], "read-only",
        "{last}"
    );
}

/// With only the generation directory unwritable, the stderr note and
/// `doctor` name it, not the index directory that can be written.
#[test]
fn an_unwritable_generation_directory_is_the_one_reported() {
    if is_root() {
        return;
    }
    let (f, layout) = indexed_with_an_edit();
    let current = layout.join(greeg_index::snapshot::gen_dir(
        greeg_index::read_manifest(&layout).unwrap().epoch,
    ));
    let gens: Vec<PathBuf> = fs::read_dir(&layout)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().unwrap().to_string_lossy().starts_with("g-"))
        .collect();
    assert!(gens.contains(&current), "{gens:?}");
    let _mode = Mode::set(gens, 0o500);
    let def = f.run(&["def", "ro_token"]);
    assert_eq!(def.status.code(), Some(0), "{def:?}");
    let out = String::from_utf8_lossy(&def.stdout);
    assert!(out.contains("ro_token"), "{out}");
    let err = String::from_utf8_lossy(&def.stderr);
    assert_eq!(err.matches(current.to_str().unwrap()).count(), 1, "{err}");
    assert!(!err.contains(&format!("{} (", layout.display())), "{err}");
    let doctor = f.out(&["doctor"]);
    assert!(doctor.contains("cannot be written"), "{doctor}");
    assert!(doctor.contains(current.to_str().unwrap()), "{doctor}");
    assert!(
        !doctor.contains("the index directory can be written"),
        "{doctor}"
    );
}

/// The next delta's path holds a non-empty directory, so a refresh cannot
/// publish it while both directories stay writable.
fn block_the_next_delta(layout: &Path) {
    let m = greeg_index::read_manifest(layout).unwrap();
    let blocked = layout.join(m.delta(m.deltas + 1));
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("x"), "x").unwrap();
}

/// Run searches until the failed refresh is recorded; the record's JSON.
fn wait_for_refresh_record(layout: &Path) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Ok(b) = fs::read(layout.join("REFRESH_FAILED")) {
            return serde_json::from_slice(&b).unwrap();
        }
        assert!(std::time::Instant::now() < deadline, "no failure recorded");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A refresh that cannot publish its delta is recorded in `REFRESH_FAILED`,
/// told once on stderr, and the next search starts no other.
#[test]
fn a_failed_refresh_is_recorded_and_not_respawned_per_search() {
    let (f, layout) = indexed_with_an_edit();
    block_the_next_delta(&layout);
    let first = f.run(&["ro_token"]);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    wait_for_refresh_record(&layout);
    assert!(!layout.join("BUILD_FAILED").exists());
    let second = f.run(&["ro_token"]);
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    let err = String::from_utf8_lossy(&second.stderr);
    assert!(err.contains("background index refresh failed"), "{err}");
    let third = f.run(&["ro_token"]);
    let err = String::from_utf8_lossy(&third.stderr);
    assert!(!err.contains("background index refresh failed"), "{err}");
    std::thread::sleep(std::time::Duration::from_millis(500));
    let r = wait_for_refresh_record(&layout);
    assert_eq!(r["attempts"], 1, "{r}");
    assert_eq!(r["refresh"], true, "{r}");
}

/// `doctor` shows a failed refresh on its own `refresh` line.
#[test]
fn doctor_shows_a_failed_refresh() {
    let (f, layout) = indexed_with_an_edit();
    block_the_next_delta(&layout);
    let first = f.run(&["ro_token"]);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    wait_for_refresh_record(&layout);
    let out = f.out(&["doctor"]);
    assert!(out.contains("refresh   failed 1 time(s) in a row"), "{out}");
    assert!(!out.contains("build     failed"), "{out}");
    let root = fs::canonicalize(&f.root).unwrap();
    greeg_index::failure::begin(&layout, &root).unwrap();
    greeg_index::failure::fail(&layout, &root, "boom").unwrap();
    let both = f.out(&["doctor"]);
    assert!(both.contains("refresh   failed 1 time(s)"), "{both}");
    assert!(both.contains("build     failed 1 time(s)"), "{both}");
}

/// A generation directory that cannot be written starts no refresh: none
/// could publish, so none is spawned to fail and be recorded.
#[test]
fn an_unwritable_generation_directory_starts_no_refresh() {
    if is_root() {
        return;
    }
    let (f, layout) = indexed_with_an_edit();
    let gens: Vec<PathBuf> = fs::read_dir(&layout)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.file_name().unwrap().to_string_lossy().starts_with("g-"))
        .collect();
    assert!(!gens.is_empty());
    let _mode = Mode::set(gens, 0o500);
    let first = f.run(&["ro_token"]);
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!layout.join("REFRESH_FAILED").exists());
    assert!(!greeg_index::lock::marker_held(
        &layout,
        greeg_index::lock::Work::Refresh
    ));
}

/// `doctor` says whether the index directory can be written.
#[test]
fn doctor_says_when_the_index_directory_cannot_be_written() {
    if is_root() {
        return;
    }
    let f = fixture();
    f.indexed();
    let layout = greeg_index::format_dir(&f.index);
    assert!(!f.out(&["doctor"]).contains("cannot be written"));
    let _mode = Mode::set(vec![layout.clone()], 0o500);
    let out = f.out(&["doctor"]);
    assert!(out.contains("cannot be written"), "{out}");
    assert!(out.contains(layout.to_str().unwrap()), "{out}");
}

/// An index whose phase 2 never ran (its builder died between the two
/// publications) is finished by the next query, not left at phase 1; one
/// built with `--phase1` is left as asked.
#[test]
fn an_index_left_at_phase_1_is_finished_by_the_next_query() {
    let f = fixture();
    settle(&f.root);
    let o = f.run(&["index", "--phase1", "--quiet"]);
    assert!(o.status.success(), "{o:?}");
    let asked = f.run(&["map"]);
    assert_eq!(asked.status.code(), Some(2), "{asked:?}");
    assert!(String::from_utf8_lossy(&asked.stderr).contains("--phase1"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    let layout = greeg_index::format_dir(&f.index);
    assert!(
        !greeg_index::lock::marker_held(&layout, greeg_index::lock::Work::Build),
        "a build is running"
    );
    let mut m = greeg_index::read_manifest(&layout).unwrap();
    assert!(m.phase1_only && !m.phase2, "a build was started");
    m.phase1_only = false;
    greeg_index::write_manifest(&layout, &m).unwrap();
    let phase2 = || -> bool {
        let o = f.run(&["--json", "index", "--status"]);
        serde_json::Deserializer::from_slice(&o.stdout)
            .into_iter::<serde_json::Value>()
            .next()
            .unwrap()
            .unwrap()["phase2"]
            == true
    };
    assert!(!phase2());
    let first = f.run(&["map"]);
    assert_eq!(first.status.code(), Some(2), "{first:?}");
    let err = String::from_utf8_lossy(&first.stderr);
    assert!(err.contains("finishing"), "{err}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !phase2() {
        assert!(std::time::Instant::now() < deadline, "phase 2 never ran");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let map = f.run(&["map"]);
    assert_eq!(map.status.code(), Some(0), "{map:?}");
}

/// A file stamped a day ahead (`touch -t`, an unpacked archive) is not
/// re-extracted by every query: a check finds no change, ten queries leave
/// the index as built, and an edit to it is still found.
#[test]
fn a_file_stamped_in_the_future_is_not_reindexed_per_query() {
    let f = fixture();
    let p = f.root.join("src/ahead.rs");
    w(&p, "pub fn needle_ahead() {}\n");
    let ahead = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    fs::File::open(&p).unwrap().set_modified(ahead).unwrap();
    settle(&f.root);
    f.indexed();
    let layout = greeg_index::format_dir(&f.index);
    let built = || {
        let m = greeg_index::read_manifest(&layout).unwrap();
        (m.generation, m.deltas)
    };
    let before = built();
    let check = f.run(&["index", "--check", "--fresh", "stat"]);
    let said = String::from_utf8_lossy(&check.stdout) + String::from_utf8_lossy(&check.stderr);
    assert!(said.contains("modified 0"), "{said}");
    for _ in 0..10 {
        let found = pairs(&f.out(&["--fresh", "stat", "--budget", "0", "needle_ahead"]));
        assert_eq!(found.len(), 1, "{found:?}");
        // the detached delta of an answer-first query
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    for work in [
        greeg_index::lock::Work::Refresh,
        greeg_index::lock::Work::Build,
    ] {
        while greeg_index::lock::marker_held(&layout, work) {
            assert!(
                std::time::Instant::now() < deadline,
                "background work still held"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    assert_eq!(built(), before);
    w(&p, "pub fn needle_behind() {}\n");
    let found = pairs(&f.out(&["--fresh", "stat", "--budget", "0", "needle_behind"]));
    assert_eq!(found.len(), 1, "{found:?}");
}

/// A build that spills more segments than it may hold open merges them in
/// passes: under 64 descriptors and a 1 MiB budget it publishes the index a
/// scan agrees with, rather than failing with "Too many open files".
#[test]
fn a_build_with_more_segments_than_open_files_merges_in_passes() {
    use std::os::unix::process::CommandExt;
    let f = empty_fixture();
    let mut x: u64 = 7;
    let mut probes = Vec::new();
    for i in 0..200 {
        let mut body = String::with_capacity(10_000);
        for j in 0..1000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            let word: String = (0..8)
                .map(|k| (b'a' + ((x >> (8 + 5 * k)) % 26) as u8) as char)
                .collect();
            if j == 0 && i % 50 == 0 {
                probes.push(word.clone());
            }
            body.push_str(&word);
            body.push(' ');
        }
        w(&f.root.join(format!("d{:02}/f{i:03}.txt", i / 20)), &body);
    }
    settle(&f.root);
    let mut c = greeg();
    c.args(["index", "--quiet", "-j", "2", "--index-dir"])
        .arg(&f.index)
        .current_dir(&f.root)
        .env("GREEG_STATS", "0")
        .env("GREEG_BUILD_BUDGET_MB", "1");
    // SAFETY: setrlimit is async-signal-safe; nothing else runs before exec.
    unsafe {
        c.pre_exec(|| {
            let r = libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let layout = greeg_index::format_dir(&f.index);
    assert!(greeg_index::read_manifest(&layout).unwrap().spilled);
    for p in &probes {
        let args = ["-l", "--sort", "path", "-w", p.as_str()];
        let scanned = f.out(&[&["--no-index"][..], &args].concat());
        assert_eq!(scanned.lines().count(), 1, "{p}: {scanned}");
        assert_eq!(f.out(&[&["--fresh", "none"][..], &args].concat()), scanned);
    }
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

// ---------------------------------------------------------------------------
// files without a grammar
// ---------------------------------------------------------------------------

/// Go and Java files, which have no grammar, holding the names queried.
fn no_grammar_fixture() -> Fixture {
    let f = empty_fixture();
    w(
        &f.root.join("go/main.go"),
        "package main\n\ntype Circle struct { R float64 }\nfunc helper(x int) int { return x }\nfunc main() { helper(1) }\n",
    );
    w(&f.root.join("Widget.java"), "public class Widget {}\n");
    f
}

/// `args` run with the index and with `--no-index`: (stdout, exit code).
fn both_backends(f: &Fixture, args: &[&str]) -> Vec<(String, Option<i32>)> {
    f.indexed();
    [&[][..], &["--no-index"][..]]
        .iter()
        .map(|extra| {
            let o = f.run(&[args, extra].concat());
            (
                String::from_utf8_lossy(&o.stdout).into_owned(),
                o.status.code(),
            )
        })
        .collect()
}

fn footer_of(out: &str) -> serde_json::Value {
    json_lines(out).pop().expect("a footer")
}

#[test]
fn def_names_files_without_a_grammar_and_suggests_a_plain_search() {
    let f = no_grammar_fixture();
    for (name, ext) in [("Widget", "java"), ("helper", "go")] {
        for (out, code) in both_backends(&f, &["def", name]) {
            assert_eq!(code, Some(1), "{out}");
            assert!(
                out.contains(&format!("1 matching file has no grammar ({ext})")),
                "{out}"
            );
            let next = out.lines().find(|l| l.starts_with("next:")).expect(&out);
            assert!(next.contains(&format!("greeg {name}")), "{out}");
            assert!(!out.contains("--kind def"), "{out}");
        }
    }
}

#[test]
fn callers_names_files_without_a_grammar() {
    let f = no_grammar_fixture();
    for (out, code) in both_backends(&f, &["callers", "helper"]) {
        assert_eq!(code, Some(1), "{out}");
        assert!(out.contains("1 matching file has no grammar (go)"), "{out}");
        assert!(out.contains("next: greeg helper"), "{out}");
    }
}

#[test]
fn impls_and_refs_note_files_without_a_grammar() {
    let f = no_grammar_fixture();
    for (out, code) in both_backends(&f, &["impls", "Widget"]) {
        assert_eq!(code, Some(1), "{out}");
        assert!(out.contains("no grammar (java)"), "{out}");
    }
    for (out, code) in both_backends(&f, &["refs", "helper"]) {
        assert_eq!(code, Some(0), "{out}");
        assert!(out.contains("no grammar (go)"), "{out}");
    }
}

#[test]
fn refs_with_a_kind_notes_files_without_a_grammar_when_it_finds_nothing() {
    let f = no_grammar_fixture();
    for (out, _) in both_backends(&f, &["refs", "helper", "--kind", "call"]) {
        assert!(out.contains("1 matching file has no grammar (go)"), "{out}");
    }
}

#[test]
fn the_footer_counts_files_without_a_grammar() {
    let f = no_grammar_fixture();
    for verb in ["def", "callers", "impls", "refs"] {
        for (out, _) in both_backends(&f, &[verb, "helper", "--json=greeg"]) {
            let footer = footer_of(&out);
            assert_eq!(footer["data"]["no_grammar"]["files"], 1, "{verb}: {out}");
            assert_eq!(
                footer["data"]["no_grammar"]["languages"],
                serde_json::json!(["go"]),
                "{verb}: {out}"
            );
        }
    }
}

#[test]
fn text_files_and_files_with_a_grammar_add_no_note() {
    let f = fixture();
    for verb in ["def", "callers", "impls", "refs"] {
        for (out, _) in both_backends(&f, &[verb, "handle_request"]) {
            assert!(!out.contains("no grammar"), "{verb}: {out}");
        }
        for (out, _) in both_backends(&f, &[verb, "handle_request", "--json=greeg"]) {
            let footer = footer_of(&out);
            assert!(footer["data"].get("no_grammar").is_none(), "{verb}: {out}");
        }
    }
}

#[test]
fn text_files_without_an_extension_or_a_code_extension_add_no_note() {
    let f = empty_fixture();
    for file in [
        "Makefile",
        "CHANGELOG",
        "NOTES.MD",
        "build.log",
        "guide.adoc",
    ] {
        w(&f.root.join(file), "frobnicate runs here\n");
    }
    for (out, _) in both_backends(&f, &["def", "frobnicate"]) {
        assert!(!out.contains("no grammar"), "{out}");
        let next = out.lines().find(|l| l.starts_with("next:")).expect(&out);
        assert!(next.contains("--kind def"), "{out}");
    }
    for (out, _) in both_backends(&f, &["def", "frobnicate", "--json=greeg"]) {
        assert!(footer_of(&out)["data"].get("no_grammar").is_none(), "{out}");
    }
    for (out, _) in both_backends(&f, &["frobnicate"]) {
        assert!(out.contains("a dependency or generated code?"), "{out}");
    }
    w(&f.root.join("LICENSE"), "MIT\n");
    for file in ["NOTES.MD", "LICENSE"] {
        for (out, _) in both_backends(&f, &["outline", file]) {
            assert!(!out.contains("no grammar"), "{file}: {out}");
        }
    }
}

/// `helper` and `Shape` defined and used in Rust, and named again in Go.
fn mixed_tree_fixture() -> Fixture {
    let f = no_grammar_fixture();
    w(
        &f.root.join("src/lib.rs"),
        "pub fn helper(x: u32) -> u32 {\n    x\n}\n\npub fn run() -> u32 {\n    helper(1)\n}\n\npub trait Shape {}\npub struct Square;\nimpl Shape for Square {}\n",
    );
    w(
        &f.root.join("go/shape.go"),
        "package main\n\ntype Shape interface{}\n",
    );
    f
}

#[test]
fn mixed_tree_notes_files_without_a_grammar_only_when_the_answer_is_empty() {
    let f = mixed_tree_fixture();
    for args in [
        &["callers", "helper"][..],
        &["refs", "helper", "--kind", "call"],
    ] {
        for (out, code) in both_backends(&f, args) {
            assert_eq!(code, Some(0), "{args:?}: {out}");
            assert!(out.contains("src/lib.rs"), "{args:?}: {out}");
            assert!(!out.contains("no grammar"), "{args:?}: {out}");
        }
    }
    for (out, _) in both_backends(&f, &["refs", "helper"]) {
        assert!(out.contains("1 matching file has no grammar (go)"), "{out}");
    }
    for (out, _) in both_backends(&f, &["def", "helper", "--json=greeg"]) {
        assert!(footer_of(&out)["data"].get("no_grammar").is_none(), "{out}");
        assert!(out.contains("src/lib.rs"), "{out}");
    }
    for (out, code) in both_backends(&f, &["impls", "Shape"]) {
        assert_eq!(code, Some(0), "{out}");
        assert!(out.contains("Square"), "{out}");
        assert!(!out.contains("no grammar"), "{out}");
    }
}

#[test]
fn outline_of_a_file_without_a_grammar_is_the_same_from_both_backends() {
    let f = no_grammar_fixture();
    let text = both_backends(&f, &["outline", "go/main.go"]);
    for (out, code) in &text {
        assert_eq!(*code, Some(0), "{out}");
        assert!(out.contains("0 symbols"), "{out}");
        assert!(out.contains("no grammar (go)"), "{out}");
    }
    for (out, code) in both_backends(&f, &["outline", "go/main.go", "--json=greeg"]) {
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(
            footer_of(&out)["data"]["no_grammar"]["languages"],
            serde_json::json!(["go"]),
            "{out}"
        );
    }
}

#[test]
fn a_search_hint_names_files_without_a_grammar() {
    let f = no_grammar_fixture();
    for (out, _) in both_backends(&f, &["helper"]) {
        assert!(!out.contains("a dependency or generated code?"), "{out}");
        assert!(out.contains("no grammar (go)"), "{out}");
    }
}

#[test]
fn a_search_hint_keeps_the_dependency_note_when_every_file_has_a_grammar() {
    let f = fixture();
    for (out, _) in both_backends(&f, &["reads", "-g", "*.rs"]) {
        assert!(out.contains("a dependency or generated code?"), "{out}");
    }
}

/// 50 small files, indexed.
fn fifty_files() -> Fixture {
    let f = empty_fixture();
    for i in 0..50 {
        w(
            &f.root.join(format!("src/m{i:02}.rs")),
            &format!("pub fn base_{i}() -> u32 {{\n    {i}\n}}\n"),
        );
    }
    f.indexed();
    f
}

/// The `fresh` value of an answer's `--json=greeg` footer.
fn fresh_of(f: &Fixture, args: &[&str]) -> String {
    let mut a = args.to_vec();
    a.push("--json=greeg");
    let out = f.out(&a);
    let records = json_lines(&out);
    records.last().unwrap()["data"]["outcome"]["fresh"]
        .as_str()
        .unwrap()
        .to_string()
}

fn assert_checked(f: &Fixture, args: &[&str]) {
    let fresh = fresh_of(f, args);
    assert!(
        matches!(fresh.as_str(), "stat" | "fsevents"),
        "{args:?} fresh: {fresh}"
    );
}

/// A second query sees an edit made right after the first, with no wait.
#[test]
fn an_edit_between_two_searches_is_seen() {
    use std::io::Write;
    let f = fifty_files();
    let first = f.run(&["-l", "base_3"]);
    assert_eq!(first.status.code(), Some(0));

    fs::OpenOptions::new()
        .append(true)
        .open(f.root.join("src/m03.rs"))
        .unwrap()
        .write_all(b"pub fn new_fn() {}\n")
        .unwrap();
    let o = f.run(&["-l", "new_fn"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("src/m03.rs"));
    assert_checked(&f, &["new_fn"]);

    w(&f.root.join("src/created.rs"), "pub fn created_fn() {}\n");
    let o = f.run(&["-l", "created_fn"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("src/created.rs"));
    assert_checked(&f, &["created_fn"]);

    fs::OpenOptions::new()
        .append(true)
        .open(f.root.join("src/m07.rs"))
        .unwrap()
        .write_all(b"pub fn defined_fn() {}\n")
        .unwrap();
    let o = f.run(&["def", "defined_fn"]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("src/m07.rs"));
    // `def` reads the files itself while the delta of the earlier edits is
    // still being published, so its answer may be a scan with no check
    let fresh = fresh_of(&f, &["def", "defined_fn"]);
    assert!(
        matches!(fresh.as_str(), "" | "stat" | "fsevents"),
        "{fresh}"
    );
}

/// Kills and reaps the child it holds, also when a test panics.
struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Another process querying in a loop does not make a query stale.
#[test]
fn a_process_querying_in_a_loop_does_not_make_another_stale() {
    use std::io::Write;
    let f = fifty_files();
    let _looper = KillOnDrop(
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "while :; do {BIN} -l base_1 --no-session --index-dir '{}' >/dev/null 2>&1; done",
                f.index.display()
            ))
            .current_dir(&f.root)
            .env("GREEG_STATS", "0")
            .env("GREEG_CONFIG_DIR", "/dev/null/greeg-config")
            .spawn()
            .unwrap(),
    );
    for round in 0..20 {
        let token = format!("loop_token_{round}");
        fs::OpenOptions::new()
            .append(true)
            .open(f.root.join("src/m05.rs"))
            .unwrap()
            .write_all(format!("// {token}\n").as_bytes())
            .unwrap();
        let o = f.run(&["-l", &token]);
        assert_eq!(o.status.code(), Some(0), "round {round}: {o:?}");
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("src/m05.rs"),
            "round {round}"
        );
    }
    assert_checked(&f, &["loop_token_19"]);
}

/// `--fresh none` answers from the index unchecked, so its footer says the
/// answer is not complete; a scan reads the files and stays complete.
#[test]
fn an_unchecked_index_answer_is_not_complete() {
    let f = outcome_fixture();
    for args in [
        &["target", "--budget", "0"][..],
        &["def", "target", "--budget", "0"][..],
    ] {
        let footer_of = |extra: &[&str]| {
            let mut a = args.to_vec();
            a.extend_from_slice(extra);
            a.push("--json=greeg");
            json_lines(&f.out(&a)).last().unwrap()["data"]["outcome"].clone()
        };
        let oc = footer_of(&["--fresh", "none"]);
        assert_eq!(oc["complete"], false, "{args:?} {oc}");
        assert_eq!(oc["fresh"], "none", "{args:?}");
        assert!(oc["truncated_by"].is_null(), "{args:?} {oc}");
        let scan = footer_of(&["--no-index"]);
        assert_eq!(scan["complete"], true, "{args:?} {scan}");
    }
}

// ---------------------------------------------------------------------------
// paths that cannot be read
// ---------------------------------------------------------------------------

/// `ok/a.txt`, `noread.txt` and `locked/b.txt`, each holding `needle`, the
/// last two unreadable once the index is built. `None` as root, which reads
/// a mode-000 directory.
fn unreadable_fixture() -> Option<Fixture> {
    use std::os::unix::fs::PermissionsExt;
    let f = empty_fixture();
    w(&f.root.join("ok/a.txt"), "needle\n");
    w(&f.root.join("noread.txt"), "needle\n");
    w(&f.root.join("locked/b.txt"), "needle\n");
    settle(&f.root);
    f.indexed();
    let mode = |p: &str, m: u32| fs::set_permissions(f.root.join(p), fs::Permissions::from_mode(m));
    mode("noread.txt", 0o000).unwrap();
    mode("locked", 0o000).unwrap();
    if fs::read_dir(f.root.join("locked")).is_ok() {
        restore_readable(&f);
        eprintln!("skipped: this user reads a mode-000 directory (root)");
        return None;
    }
    Some(f)
}

fn restore_readable(f: &Fixture) {
    use std::os::unix::fs::PermissionsExt;
    for (p, m) in [("locked", 0o755), ("noread.txt", 0o644)] {
        let _ = fs::set_permissions(f.root.join(p), fs::Permissions::from_mode(m));
    }
}

/// What a run printed, with the permissions restored before any assertion.
struct Ran {
    out: String,
    err: String,
    code: Option<i32>,
}

fn run_unreadable(f: &Fixture, args: &[&str]) -> Ran {
    let o = f.run(args);
    Ran {
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
        code: o.status.code(),
    }
}

fn footer_line(out: &str) -> &str {
    out.lines()
        .find(|l| l.contains(" hits · ") || *l == "no hits")
        .expect("a footer line")
}

fn greeg_lines<'a>(err: &'a str, named: &str) -> Vec<&'a str> {
    err.lines()
        .filter(|l| l.starts_with("greeg: ") && l.contains(named))
        .collect()
}

#[test]
fn unreadable_paths_are_named_counted_and_exit_2() {
    let Some(f) = unreadable_fixture() else {
        return;
    };
    let mut ran = Vec::new();
    for backend in [&[][..], &["--no-index"][..]] {
        let with = |rest: &[&str]| -> Vec<String> {
            backend
                .iter()
                .chain(rest)
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
        };
        let go = |rest: &[&str]| {
            let args = with(rest);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run_unreadable(&f, &args)
        };
        ran.push((
            backend.to_vec(),
            go(&["-l", "needle"]),
            go(&["needle"]),
            go(&["--json=greeg", "needle"]),
            go(&["-l", "needle", "noread.txt"]),
            go(&["--no-messages", "-l", "needle"]),
        ));
    }
    restore_readable(&f);
    for (backend, list, text, json, named, quiet) in ran {
        let why = format!("{backend:?}");
        assert_eq!(list.out.lines().collect::<Vec<_>>(), ["ok/a.txt"], "{why}");
        assert_eq!(list.code, Some(2), "{why}");
        assert_eq!(greeg_lines(&list.err, "noread.txt").len(), 1, "{why}");
        assert_eq!(greeg_lines(&list.err, "locked").len(), 1, "{why}");
        let footer = footer_line(&text.out);
        assert!(footer.contains("skipped 2 unreadable"), "{why}: {footer}");
        assert_ne!(footer, "1 hits · 1 files", "{why}");
        let ft = footer_of(&json.out)["data"].clone();
        assert_eq!(ft["skipped_unreadable"], 2, "{why}: {ft}");
        assert_eq!(ft["outcome"]["complete"], false, "{why}: {ft}");
        assert_eq!(named.code, Some(2), "{why}");
        let line = greeg_lines(&named.err, "noread.txt");
        assert_eq!(line.len(), 1, "{why}: {}", named.err);
        assert!(line[0].contains("Permission denied"), "{why}: {line:?}");
        assert!(!named.out.contains("no hits"), "{why}");
        assert!(greeg_lines(&quiet.err, "noread.txt").is_empty(), "{why}");
        assert_eq!(quiet.code, Some(2), "{why}");
    }
}

#[test]
fn more_than_twenty_unreadable_files_are_listed_twenty_then_counted() {
    use std::os::unix::fs::PermissionsExt;
    let f = empty_fixture();
    w(&f.root.join("ok.txt"), "needle\n");
    for i in 0..25 {
        let p = f.root.join(format!("denied{i:02}.txt"));
        w(&p, "needle\n");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let readable = fs::read(f.root.join("denied00.txt")).is_ok();
    let ran = run_unreadable(&f, &["--no-index", "needle"]);
    for i in 0..25 {
        let p = f.root.join(format!("denied{i:02}.txt"));
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    }
    if readable {
        eprintln!("skipped: this user reads a mode-000 file (root)");
        return;
    }
    let listed: Vec<_> = ran
        .err
        .lines()
        .filter(|l| l.starts_with("greeg: denied") && l.contains("Permission denied"))
        .collect();
    assert_eq!(listed.len(), 20, "{}", ran.err);
    assert!(listed[0].starts_with("greeg: denied00.txt: "), "{listed:?}");
    assert!(
        listed[19].starts_with("greeg: denied19.txt: "),
        "{listed:?}"
    );
    let more: Vec<_> = ran.err.lines().filter(|l| l.contains("5 more")).collect();
    assert_eq!(more, ["greeg: 5 more paths could not be read"]);
    assert!(
        footer_line(&ran.out).contains("skipped 25 unreadable"),
        "{}",
        ran.out
    );
}

#[test]
fn a_verb_that_cannot_read_a_file_says_so_and_exits_2() {
    let Some(f) = unreadable_fixture() else {
        return;
    };
    let mut ran = Vec::new();
    for backend in [&[][..], &["--no-index"][..]] {
        let mut text = backend.to_vec();
        text.extend(["refs", "needle"]);
        let mut json = backend.to_vec();
        json.extend(["--json=greeg", "refs", "needle"]);
        ran.push((
            backend.to_vec(),
            run_unreadable(&f, &text),
            run_unreadable(&f, &json),
        ));
    }
    restore_readable(&f);
    for (backend, text, json) in ran {
        let why = format!("{backend:?}");
        assert_eq!(text.code, Some(2), "{why}: {}", text.err);
        assert!(text.out.contains("unreadable"), "{why}: {}", text.out);
        assert_eq!(json.code, Some(2), "{why}");
        let ft = footer_of(&json.out)["data"].clone();
        assert!(
            ft["skipped_unreadable"].as_u64().unwrap() > 0,
            "{why}: {ft}"
        );
    }
}

#[test]
fn impact_reports_unreadable_files_in_its_json_footer() {
    let Some(f) = unreadable_fixture() else {
        return;
    };
    let mut ran = Vec::new();
    for backend in [&[][..], &["--no-index"][..]] {
        let mut json = backend.to_vec();
        json.extend(["--json=greeg", "impact", "needle"]);
        ran.push((backend.to_vec(), run_unreadable(&f, &json)));
    }
    restore_readable(&f);
    for (backend, json) in ran {
        let why = format!("{backend:?}");
        assert_eq!(json.code, Some(2), "{why}: {}", json.err);
        let ft = footer_of(&json.out)["data"].clone();
        assert!(
            ft["skipped_unreadable"].as_u64().unwrap() > 0,
            "{why}: {ft}"
        );
        assert_eq!(ft["outcome"]["complete"], false, "{why}: {ft}");
    }
}

/// A scan that answers after the index declined reads again the paths the
/// index attempt could not, and counts each once.
#[test]
#[cfg(debug_assertions)]
fn a_scan_after_the_index_declined_counts_each_unreadable_path_once() {
    let Some(f) = unreadable_fixture() else {
        return;
    };
    // `--fresh none` reaches the index: the freshness check gives it up for
    // the mode-000 directory
    let o = f.run_env(
        &["--fresh", "none", "--json=greeg", "--budget", "0", "needle"],
        &[("GREEG_DEBUG_STREAM_CHECK", "first".as_ref())],
    );
    restore_readable(&f);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("answering from a scan and rebuilding the index"),
        "{err}"
    );
    let ft = footer_of(&String::from_utf8_lossy(&o.stdout))["data"].clone();
    assert_eq!(ft["skipped_unreadable"], 2, "{ft}");
    assert_eq!(o.status.code(), Some(2), "{err}");
}

/// `impact --diff` counts the distinct paths any of its searches could not
/// read, not the most any one search met.
#[test]
fn impact_diff_counts_the_unreadable_paths_of_all_its_searches() {
    use std::os::unix::fs::PermissionsExt;
    let f = diff_fixture();
    let extra = ["src/uses_scale.rs", "src/uses_tidy.rs"];
    w(
        &f.root.join(extra[0]),
        "pub fn a() -> u32 {\n    crate::util::scale(1)\n}\n",
    );
    w(
        &f.root.join(extra[1]),
        "pub fn b() -> u32 {\n    crate::util::tidy()\n}\n",
    );
    git(&f, &["add", "-A"]);
    git(&f, &["commit", "-q", "-m", "uses"]);
    f.indexed();
    w(
        &f.root.join("src/util.rs"),
        "pub fn load_config() -> u32 {\n    7\n}\n\npub fn scale(x: u32, y: u32) -> u32 {\n    x * y\n}\n\npub fn tidy(z: u8) -> u32 {\n    1\n}\n",
    );
    // `git diff` would otherwise fail to hash the mode-000 files
    git(&f, &["update-index", "--skip-worktree", extra[0], extra[1]]);
    let mode = |m: u32| {
        for p in extra {
            fs::set_permissions(f.root.join(p), fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o000);
    if fs::read(f.root.join(extra[0])).is_ok() {
        mode(0o644);
        eprintln!("skipped: this user reads a mode-000 file (root)");
        return;
    }
    let mut ran = Vec::new();
    // `--fresh none` keeps each indexed search to the files holding its own
    // name; the freshness check would take the chmod for an edit
    for backend in [&["--fresh", "none"][..], &["--no-index"][..]] {
        let mut text = backend.to_vec();
        text.extend(["impact", "--diff"]);
        let mut json = backend.to_vec();
        json.extend(["impact", "--diff", "--json=greeg", "--budget", "0"]);
        ran.push((
            backend.to_vec(),
            run_unreadable(&f, &text),
            run_unreadable(&f, &json),
        ));
    }
    mode(0o644);
    for (backend, text, json) in ran {
        let why = format!("{backend:?}");
        assert_eq!(text.code, Some(2), "{why}: {}", text.err);
        assert!(
            text.out.contains("skipped 2 unreadable"),
            "{why}: {}",
            text.out
        );
        assert_eq!(json.code, Some(2), "{why}: {}", json.err);
        let ft = footer_of(&json.out)["data"].clone();
        assert_eq!(ft["skipped_unreadable"], 2, "{why}: {ft}");
        assert_eq!(ft["outcome"]["complete"], false, "{why}: {ft}");
        let source = if backend[0] == "--no-index" {
            "scan"
        } else {
            "index"
        };
        assert_eq!(ft["outcome"]["source"], source, "{why}: {ft}");
        for ran in [&text, &json] {
            for p in extra {
                assert_eq!(greeg_lines(&ran.err, p).len(), 1, "{why}: {}", ran.err);
            }
        }
    }
}

/// A file of `n` one-character lines named `big.txt`.
fn big_file_fixture(n: usize) -> Fixture {
    let f = empty_fixture();
    w(&f.root.join("big.txt"), &"x\n".repeat(n));
    f.indexed();
    f
}

#[test]
fn an_unbudgeted_file_past_one_part_prints_every_line_once() {
    let f = big_file_fixture(200_000);
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut args = backend.clone();
        args.extend(["--budget", "0", "--no-ladder", "x"]);
        let o = f.run(&args);
        let out = String::from_utf8(o.stdout).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 200_000, "{args:?}");
        assert_eq!(lines[0], "big.txt:1:x", "{args:?}");
        assert_eq!(lines[199_999], "big.txt:200000:x", "{args:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("200,000 hits · 1 files"), "{args:?}: {err}");
    }
}

#[test]
fn json_rg_for_a_file_past_one_part_has_one_begin_and_one_end() {
    let f = big_file_fixture(200_000);
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut args = backend.clone();
        args.extend(["--json=rg", "x"]);
        let out = String::from_utf8(f.run(&args).stdout).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        let recs: Vec<serde_json::Value> = lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(recs.len(), 200_003, "{args:?}");
        assert_eq!(recs[0]["type"], "begin");
        assert_eq!(recs[200_001]["type"], "end");
        assert_eq!(recs[200_002]["type"], "summary");
        for (i, r) in recs[1..=200_000].iter().enumerate() {
            assert_eq!(r["type"], "match");
            assert_eq!(r["data"]["line_number"], i as u64 + 1, "{args:?}");
        }
        let printed: usize = lines[..=200_000].iter().map(|l| l.len() + 1).sum();
        let stats = &recs[200_001]["data"]["stats"];
        assert_eq!(stats["matched_lines"], 200_000);
        assert_eq!(stats["matches"], 200_000);
        assert_eq!(stats["bytes_printed"], printed);
    }
}

#[test]
fn native_json_for_a_file_past_one_part_counts_its_lines_in_begin() {
    let f = big_file_fixture(200_000);
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut args = backend.clone();
        args.extend(["--json", "--budget", "0", "--no-ladder", "x"]);
        let out = String::from_utf8(f.run(&args).stdout).unwrap();
        let recs: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let begins: Vec<_> = recs.iter().filter(|r| r["type"] == "begin").collect();
        assert_eq!(begins.len(), 1, "{args:?}");
        assert_eq!(begins[0]["data"]["matched_lines"], 200_000);
        let matches: Vec<_> = recs.iter().filter(|r| r["type"] == "match").collect();
        assert_eq!(matches.len(), 200_000, "{args:?}");
        for (i, m) in matches.iter().enumerate() {
            assert_eq!(m["data"]["line"], i as u64 + 1, "{args:?}");
        }
    }
}

#[test]
fn context_across_a_part_boundary_prints_each_line_once() {
    let f = empty_fixture();
    let text: String = (1..=5000)
        .map(|n| if n % 7 == 0 { "other\n" } else { "x\n" })
        .collect();
    w(&f.root.join("big.txt"), &text);
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut args = backend.clone();
        args.extend(["-C", "1", "--budget", "0", "--no-ladder", "x"]);
        let out = f.out(&args);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5000, "{args:?}");
        for (i, l) in lines.iter().enumerate() {
            let n = i + 1;
            let sep = if n % 7 == 0 { '-' } else { ':' };
            assert!(
                l.starts_with(&format!("big.txt{sep}{n}{sep}")),
                "{args:?}: line {n}: {l}"
            );
        }
    }
}

#[test]
fn json_context_across_a_part_boundary_writes_each_line_once() {
    let f = empty_fixture();
    let text: String = (1..=5000)
        .map(|n| if n % 7 == 0 { "other\n" } else { "x\n" })
        .collect();
    w(&f.root.join("big.txt"), &text);
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        for json in ["--json=rg", "--json"] {
            let mut args = backend.clone();
            args.extend([json, "-C", "1"]);
            if json == "--json" {
                args.extend(["--budget", "0"]);
            }
            args.extend(["--no-ladder", "x"]);
            let out = f.out(&args);
            let mut seen = Vec::new();
            for l in out.lines() {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                let kind = v["type"].as_str().unwrap();
                if kind != "match" && kind != "context" {
                    continue;
                }
                let d = if v["data"].is_object() {
                    &v["data"]
                } else {
                    &v
                };
                let n = d["line_number"]
                    .as_u64()
                    .or_else(|| d["line"].as_u64())
                    .unwrap();
                let want = if n % 7 == 0 { "context" } else { "match" };
                assert_eq!(kind, want, "{args:?}: line {n}");
                seen.push(n);
            }
            let all: Vec<u64> = (1..=5000).collect();
            assert_eq!(seen, all, "{args:?}");
        }
    }
}

#[test]
fn after_context_past_the_held_back_matches_prints_them_as_matches() {
    let f = big_file_fixture(3000);
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let mut args = backend.clone();
        args.extend(["-A", "600", "--budget", "0", "--no-ladder", "x"]);
        let out = f.out(&args);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3000, "{args:?}");
        for (i, l) in lines.iter().enumerate() {
            assert_eq!(*l, format!("big.txt:{}:x", i + 1), "{args:?}");
        }
    }
}

#[test]
fn a_split_file_charges_its_header_once_in_the_estimate() {
    let f = empty_fixture();
    w(&f.root.join("a.txt"), &"x\n".repeat(1000));
    w(&f.root.join("b.txt"), &"x\n".repeat(1001));
    w(&f.root.join("c.txt"), &"x\n".repeat(200_000));
    f.indexed();
    for backend in [vec!["--no-index"], vec!["--fresh", "stat"]] {
        let est = |file: &str| -> i64 {
            let mut args = backend.clone();
            args.extend(["--json", "--budget", "0", "--no-ladder", "x", file]);
            let footer = json_footer(&f.run(&args).stdout);
            footer["data"]["est_tokens"].as_i64().unwrap()
        };
        let (a, b, c) = (est("a.txt"), est("b.txt"), est("c.txt"));
        assert_eq!(c - a, 199_000 * (b - a), "{backend:?}: {a} {b} {c}");
    }
}

// ---------------------------------------------------------------------------
// empty or relative path variables never resolve against the searched tree
// ---------------------------------------------------------------------------

impl Fixture {
    /// greeg in the tree with no index, session or stats directory chosen and
    /// `HOME` set to `home`; only the variables a test sets stay in the environment.
    fn bare(&self, home: &str) -> Command {
        let mut c = greeg();
        c.current_dir(&self.root)
            .env("HOME", home)
            .env_remove("XDG_CACHE_HOME")
            .env_remove("GREEG_INDEX_DIR")
            .env_remove("GREEG_STATS_DIR")
            .env_remove("GREEG_LANG_DIR");
        c
    }
}

fn tree_listing(root: &Path) -> BTreeSet<PathBuf> {
    fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            out.insert(e.path());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), out);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, &mut out);
    out
}

fn lang_tree(f: &Fixture, rel: &str) {
    let dir = f.root.join(rel).join("zz");
    w(
        &dir.join("spec.toml"),
        "name = \"zz\"\nextensions = [\".zz\"]\n",
    );
    w(&dir.join("grammar.so"), "placeholder");
    w(&dir.join("grammar.dylib"), "placeholder");
    w(&dir.join("tags.scm"), "");
    w(&f.root.join("a.zz"), "needle\n");
}

#[test]
fn an_empty_home_registers_no_language_from_the_tree() {
    let f = empty_fixture();
    lang_tree(&f, ".config/greeg/lang");
    let o = f
        .bare("")
        .args(["outline", "a.zz", "--no-index", "--no-session"])
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("no grammar for this file type"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}

#[test]
fn an_empty_config_dir_reads_no_config_from_the_tree() {
    let f = empty_fixture();
    for i in 0..50 {
        w(&f.root.join(format!("f{i}.txt")), "needle needle\nneedle\n");
    }
    w(&f.root.join("config.toml"), "budget = 1\n");
    let home = f.base.join("home");
    fs::create_dir_all(&home).unwrap();
    let run = |config: &str| {
        let o = f
            .bare(home.to_str().unwrap())
            .env("GREEG_CONFIG_DIR", config)
            .args(["needle", "--no-index", "--no-session"])
            .env("GREEG_STATS", "0")
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    assert_eq!(run(""), run("/dev/null/greeg-config"));
}

#[test]
fn an_empty_home_writes_no_state_into_the_tree() {
    let f = empty_fixture();
    w(&f.root.join("a.txt"), "needle\n");
    let before = tree_listing(&f.root);
    let o = f
        .bare("")
        .args(["needle"])
        .env("GREEG_STATS", "1")
        .output()
        .unwrap();
    assert!(matches!(o.status.code(), Some(0) | Some(1)));
    assert!(String::from_utf8_lossy(&o.stdout).contains("a.txt"));
    assert_eq!(tree_listing(&f.root), before);
}

#[test]
fn an_empty_home_answers_def_from_a_scan_without_writing_into_the_tree() {
    let f = empty_fixture();
    w(&f.root.join("a.rs"), "pub fn hello() {}\n");
    let before = tree_listing(&f.root);
    let o = f
        .bare("")
        .args(["def", "hello", "--no-session"])
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("a.rs"), "{o:?}");
    assert_eq!(tree_listing(&f.root), before);
}

#[test]
fn an_empty_home_answers_outline_from_a_scan() {
    let f = empty_fixture();
    w(&f.root.join("a.rs"), "pub fn hello() {}\n");
    let o = f
        .bare("")
        .args(["outline", "a.rs", "--no-session"])
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("hello"),
        "{o:?}"
    );
}

#[test]
fn explain_names_the_missing_cache_directory() {
    let f = empty_fixture();
    w(&f.root.join("a.txt"), "needle\n");
    let o = f
        .bare("")
        .args(["needle", "--explain", "--no-session"])
        .env("GREEG_STATS", "0")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("no cache directory: HOME is unset or empty"),
        "{err}"
    );
}

#[test]
fn doctor_reports_a_missing_cache_directory() {
    let f = empty_fixture();
    lang_tree(&f, "unused");
    let o = f.bare("").arg("doctor").output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{:?}", o);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("no cache directory"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("extra")), "{out}");
}

#[test]
fn a_relative_language_dir_is_refused() {
    let f = empty_fixture();
    lang_tree(&f, "rel/dir");
    let run = |args: &[&str]| {
        f.bare(f.base.to_str().unwrap())
            .env("GREEG_LANG_DIR", "rel/dir")
            .args(args)
            .env("GREEG_STATS", "0")
            .output()
            .unwrap()
    };
    let o = run(&["outline", "a.zz", "--no-index", "--no-session"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no grammar for this file type"));
    let doctor = String::from_utf8_lossy(&run(&["doctor"]).stdout).into_owned();
    assert!(
        doctor.contains("extra     none (GREEG_LANG_DIR is not an absolute path: rel/dir)"),
        "{doctor}"
    );
    let check = String::from_utf8_lossy(&run(&["lang", "check", "."]).stdout).into_owned();
    assert!(check.contains("not an absolute path"), "{check}");
}
