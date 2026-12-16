//! Hook protocol and shell argument tests on disposable local fixtures.
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_greeg");
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn allocate_root(parent: &Path, mut id: usize) -> PathBuf {
        loop {
            let root = parent.join(format!("greeg-hooks-{}-{id}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => return root,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => id += 1,
                Err(e) => panic!("create fixture: {e}"),
            }
        }
    }

    fn new() -> Self {
        let root = Self::allocate_root(&std::env::temp_dir(), NEXT.fetch_add(1, Ordering::Relaxed));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("tree/.git")).unwrap();
        fs::write(root.join("tree/file.rs"), "pub fn needle() {}\n").unwrap();
        Self(root)
    }

    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("GREEG_CONFIG_DIR", "/dev/null/greeg-config")
            .env_remove("GREEG_BUDGET");
        c.current_dir(self.0.join("tree"))
            .env("HOME", self.0.join("home"))
            .env("CODEX_HOME", self.0.join("home/.codex"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("GREEG_INDEX_DIR", self.0.join("index"))
            .env("GREEG_STATS_DIR", self.0.join("stats"))
            .env("GREEG_STATS", "0")
            .env_remove("GREEG_SESSION")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CONFIG_DIR")
            .env_remove("PI_PROFILE")
            .env_remove("OMP_PROFILE")
            .env_remove("RIPGREP_CONFIG_PATH");
        c
    }

    fn hook(&self, agent: &str, command: &str, config: bool) -> Output {
        let mut c = self.command(BIN);
        c.args(["hook", "run", "--agent", agent])
            .env("GREEG_STATS", "1");
        if config {
            c.env("RIPGREP_CONFIG_PATH", self.0.join("unread-config"));
        }
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": self.0.join("tree")});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn rewrite(&self, agent: &str, command: &str) -> String {
        let out = self.hook(agent, command, false);
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty());
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        let specific = &reply["hookSpecificOutput"];
        assert_eq!(specific["hookEventName"], "PreToolUse");
        if agent == "codex" {
            assert_eq!(specific["permissionDecision"], "allow");
        } else {
            assert!(specific.get("permissionDecision").is_none());
        }
        specific["updatedInput"]["command"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn search(&self, rewritten: &str, indexed: bool) -> Output {
        let body = rewritten.strip_prefix("greeg ").unwrap();
        let mode = if indexed {
            "--fresh stat"
        } else {
            "--no-index"
        };
        self.command("/bin/sh")
            .args([
                "-c",
                &format!("exec \"$1\" --no-session {mode} {body}"),
                "hook-test",
                BIN,
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fixture_allocation_preserves_existing_directories() {
    let parent = Fixture::new();
    let stale = Fixture::allocate_root(&parent.0, 0);
    fs::write(stale.join("sentinel"), b"keep").unwrap();
    let fresh = Fixture::allocate_root(&parent.0, 0);
    assert_ne!(stale, fresh);
    assert_eq!(fs::read(stale.join("sentinel")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(fresh).unwrap().count(), 0);
}

#[test]
fn declined_commands_emit_no_reply_or_stats() {
    let f = Fixture::new();
    for agent in ["claude", "codex", "omp"] {
        for command in [
            "grep -rlv needle .",
            "grep needle file.rs",
            "rg --json needle",
            "./rg needle",
            "rg needle # comment",
            "rg needle\\\n file.rs",
            "rg -g*.rs needle",
            "rg needle | sort",
            "rg needle & touch sentinel",
            "rg needle; echo $(touch sentinel)",
            "(cd . && rg needle)",
            "rg --pre cat needle",
            "rg --ignore-case=false needle",
        ] {
            let out = f.hook(agent, command, false);
            assert!(
                out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
                "{command}: {out:?}"
            );
        }
        let out = f.hook(agent, "rg needle", true);
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    }
    assert!(!f.0.join("stats").exists());
    assert!(!f.0.join("tree/sentinel").exists());
}

/// Exit 2 from a hook blocks the agent's command: every failure exits 0, and
/// the command runs as it was.
#[test]
fn hook_failures_never_block_the_command() {
    let f = Fixture::new();
    let run = |agent: &str, payload: &[u8], read_reply: bool| {
        let mut child = f
            .command(BIN)
            .args(["hook", "run", "--agent", agent])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let reply = child.stdout.take().filter(|_| read_reply);
        child.stdin.take().unwrap().write_all(payload).unwrap();
        let mut stdout = Vec::new();
        if let Some(mut r) = reply {
            r.read_to_end(&mut stdout).unwrap();
        }
        (child.wait().unwrap(), stdout)
    };
    let tree = f.0.join("tree");
    for agent in ["claude", "codex", "omp"] {
        let mut invalid = br#"{"tool_name":"Bash","tool_input":{"command":"rg "#.to_vec();
        invalid.extend(b"\xff\"}}");
        let (status, stdout) = run(agent, &invalid, true);
        assert_eq!(status.code(), Some(0), "{agent}: invalid UTF-8");
        assert!(stdout.is_empty(), "{agent}: {stdout:?}");
        // the reader of the reply is gone before it is written
        let payload =
            json!({"tool_name": "Bash", "tool_input": {"command": "rg needle"}, "cwd": tree});
        let (status, _) = run(agent, payload.to_string().as_bytes(), false);
        assert_eq!(status.code(), Some(0), "{agent}: stdout closed: {status:?}");
    }
}

#[test]
fn explain_reports_the_rewrite_or_the_decline_reason() {
    let f = Fixture::new();
    let explain = |command: &str, config: bool| {
        let mut c = f.command(BIN);
        c.args(["hook", "explain", command]).env("GREEG_STATS", "1");
        if config {
            c.env("RIPGREP_CONFIG_PATH", f.0.join("unread-config"));
        }
        let out = c.output().unwrap();
        assert!(out.stderr.is_empty(), "{command}: {out:?}");
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    };
    let (code, out) = explain("rg -l needle .", false);
    assert_eq!(code, Some(0));
    assert!(
        out.starts_with("greeg --matching exact ") && out.ends_with("-l -- needle .\n"),
        "{out}"
    );
    assert_eq!(
        explain("rg needle | sort", false),
        (
            Some(1),
            "declined: pipeline: only grep -r's lines go to another reader\n".into()
        )
    );
    let (code, out) = explain("rg needle", true);
    assert_eq!(code, Some(1));
    assert!(out.starts_with("declined: RIPGREP_CONFIG_PATH"), "{out}");
    for command in ["grep -rnE '(?:foo|bar)baz' d", "grep -rnE '(?i)foo' d"] {
        let (code, out) = explain(command, false);
        assert_eq!(code, Some(1), "{command}: {out}");
        assert!(
            out.starts_with("declined: ") && out.contains("`(?` group"),
            "{command}: {out}"
        );
    }
    assert!(!f.0.join("stats").exists());
}

#[test]
fn a_pipeline_into_a_writer_is_declined() {
    let f = Fixture::new();
    let app = f.0.join("tree/app");
    fs::create_dir_all(app.join("gen")).unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join(".gitignore"), "gen/\nsecret.env\n").unwrap();
    let files = [
        app.join("gen/out.txt"),
        app.join("secret.env"),
        app.join("src/a.txt"),
    ];
    for file in &files {
        fs::write(file, "needle\n").unwrap();
    }
    let out = f.hook("claude", "grep -rl needle app | xargs rm", false);
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    for command in [
        "grep -rl needle app | xargs sed -i '' s/needle/EDITED/",
        "grep -rl needle app | xargs rm",
        "grep -rl needle app | while read f; do rm \"$f\"; done",
        "grep -rl needle app | tee out.txt",
    ] {
        let out = f
            .command(BIN)
            .args(["hook", "explain", command])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{command}: {out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "declined: pipeline: the next command may act on the files listed\n",
            "{command}"
        );
    }
}

#[test]
fn rewritten_queries_keep_exact_hits_and_misses_on_both_backends() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("tree/src")).unwrap();
    fs::create_dir_all(f.0.join("tree/docs")).unwrap();
    fs::write(f.0.join("tree/src/a.rs"), "needle here\n").unwrap();
    fs::write(f.0.join("tree/src/b.py"), "needle there\n").unwrap();
    fs::write(f.0.join("tree/docs/n.txt"), "needle docs\n").unwrap();
    let build = f.command(BIN).args(["index", "--quiet"]).output().unwrap();
    assert!(build.status.success(), "{build:?}");
    for agent in ["claude", "codex"] {
        for indexed in [false, true] {
            for (command, expected, status) in [
                (
                    "rg -l needle",
                    "docs/n.txt\nfile.rs\nsrc/a.rs\nsrc/b.py\n",
                    0,
                ),
                (
                    "rg -c needle",
                    "docs/n.txt:1\nfile.rs:1\nsrc/a.rs:1\nsrc/b.py:1\n",
                    0,
                ),
                ("rg -l NEEDLE", "", 1),
                ("rg -w -c needl", "", 1),
                (
                    "rg -i -l NEEDLE",
                    "docs/n.txt\nfile.rs\nsrc/a.rs\nsrc/b.py\n",
                    0,
                ),
                ("rg -l -F 'needle()'", "file.rs\n", 0),
                ("rg -l -g='*.rs' needle", "file.rs\nsrc/a.rs\n", 0),
                (
                    "rg -l -e=needle",
                    "docs/n.txt\nfile.rs\nsrc/a.rs\nsrc/b.py\n",
                    0,
                ),
                ("rg -l -t rust needle src/b.py", "src/b.py\n", 0),
                ("rg -l -g '!src/' needle src", "src/a.rs\nsrc/b.py\n", 0),
                ("rg -c -g '*.md' needle src/a.rs docs", "src/a.rs:1\n", 0),
            ] {
                let rewritten = f.rewrite(agent, command);
                let out = f.search(&rewritten, indexed);
                assert_eq!(out.status.code(), Some(status), "{command}: {out:?}");
                assert_eq!(out.stdout, expected.as_bytes(), "{command}");
                assert!(!String::from_utf8_lossy(&out.stderr).contains("matched "));
            }
            let rewritten = f.rewrite(agent, "rg NEEDLE");
            let out = f.search(&rewritten, indexed);
            assert_eq!(out.status.code(), Some(1));
            assert!(!String::from_utf8_lossy(&out.stdout).contains("file.rs"));
        }
    }
    let events = fs::read_to_string(f.0.join("stats/events.jsonl")).unwrap();
    assert_eq!(events.lines().count(), 48);
    for event in events.lines() {
        let v: Value = serde_json::from_str(event).unwrap();
        assert_eq!(v["original"][0], "rg");
        assert_eq!(v["rewritten"][1], "--matching");
        assert_eq!(v["rewritten"][2], "exact");
    }
}

/// A path named like a subcommand is searched, not run: `rg foo budget none`
/// used to write `budget = 0` to the config.
#[test]
fn rewritten_paths_named_like_subcommands_are_searched() {
    let f = Fixture::new();
    for dir in ["index", "stats", "budget"] {
        fs::create_dir_all(f.0.join("tree").join(dir)).unwrap();
        fs::write(f.0.join("tree").join(dir).join("a.txt"), "foo here\n").unwrap();
    }
    // greeg refuses a missing path, so the second operands exist too
    for dir in ["enable", "clear", "none"] {
        fs::create_dir_all(f.0.join("tree").join(dir)).unwrap();
    }
    let config = f.0.join("config-dir");
    fs::create_dir_all(&config).unwrap();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("greeg")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for agent in ["claude", "codex"] {
        for (command, hit) in [
            ("rg foo index", "index/a.txt"),
            ("rg -l foo index", "index/a.txt"),
            ("rg foo stats enable", "stats/a.txt"),
            ("rg foo stats clear", "stats/a.txt"),
            ("rg foo budget none", "budget/a.txt"),
            ("grep -rn foo index", "index/a.txt"),
        ] {
            let rewritten = f.rewrite(agent, command);
            let out = f
                .command("/bin/sh")
                .args(["-c", &rewritten])
                .env("PATH", &path)
                .env("GREEG_CONFIG_DIR", &config)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains(hit),
                "{command} → {rewritten}: {out:?}"
            );
            for other in ["index/a.txt", "stats/a.txt", "budget/a.txt"] {
                assert!(
                    other == hit || !stdout.contains(other),
                    "{command}: {stdout}"
                );
            }
            assert_eq!(
                fs::read_dir(&config).unwrap().count(),
                0,
                "{command} → {rewritten}"
            );
        }
    }
}

#[test]
fn rewritten_lists_keep_their_control_flow() {
    let f = Fixture::new();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("greeg")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for (command, expected) in [
        (
            "rg -l needle && echo found || echo none",
            "file.rs\nfound\n",
        ),
        ("rg -l missing && echo found || echo none", "none\n"),
        ("rg -c needle; rg -c missing; echo $?", "file.rs:1\n1\n"),
        ("cd .. && cd tree && rg -l needle", "file.rs\n"),
    ] {
        let rewritten = f.rewrite("claude", command);
        assert!(!rewritten.contains("rg -"), "{command}: {rewritten}");
        let out = f
            .command("/bin/sh")
            .args(["-c", &rewritten])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{command}: {out:?}"
        );
    }
}

#[test]
fn head_shows_the_first_lines_of_a_rewritten_search_and_nothing_else() {
    let f = Fixture::new();
    let lines: String = (0..200)
        .map(|i| format!("let needle_{i} = {i};\n"))
        .collect();
    fs::write(f.0.join("tree/many.rs"), lines).unwrap();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("greeg")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for agent in ["claude", "codex"] {
        for (command, lines) in [
            ("rg -n needle | head -3", 3),
            ("rg -n needle | head -n 1", 1),
            ("grep -rn needle . | head -5", 5),
            ("rg -l needle | head -n1", 1),
        ] {
            let rewritten = f.rewrite(agent, command);
            assert!(rewritten.starts_with("greeg "), "{command}: {rewritten}");
            let out = f
                .command("/bin/sh")
                .args(["-c", &rewritten])
                .env("PATH", &path)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(stdout.lines().count(), lines, "{command}: {out:?}");
            assert!(out.status.success(), "{command}: {out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("Broken pipe"), "{command}: {stderr}");
        }
    }
    // the record would replay rg's whole output, not what head printed
    assert!(!f.0.join("stats/events.jsonl").exists());
}

#[test]
fn kept_redirections_reach_the_rewritten_search() {
    let f = Fixture::new();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("greeg")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let run = |command: &str| {
        let rewritten = f.rewrite("claude", command);
        assert!(rewritten.starts_with("greeg "), "{command}: {rewritten}");
        let out = f
            .command("/bin/sh")
            .args(["-c", &rewritten])
            .env("PATH", &path)
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    // the note grep's rewrite prints on stderr comes first on stdout
    let (code, stdout, stderr) = run("grep -rl needle . 2>&1 | head -5");
    assert_eq!(code, Some(0));
    assert!(stderr.is_empty(), "{stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(
        lines[0].starts_with("greeg: grep -r ran as greeg"),
        "{stdout}"
    );
    assert!(
        lines.contains(&"./file.rs") || lines.contains(&"file.rs"),
        "{stdout}"
    );
    // greeg's -l footer goes to stderr, which the agent asked to drop
    let (code, stdout, stderr) = run("rg -l needle 2>/dev/null </dev/null");
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (Some(0), "file.rs\n", "")
    );
    let (code, stdout, _) = run("rg -l missing 2>/dev/null || echo none");
    assert_eq!((code, stdout.as_str()), (Some(0), "none\n"));
}

/// On a tree with no ignored files, a rewritten `grep -r` finds the
/// lines grep finds.
#[test]
fn rewritten_greps_find_the_lines_grep_finds() {
    let f = Fixture::new();
    let tree = f.0.join("tree");
    fs::write(
        tree.join("a.rs"),
        "fn main() {}\nstruct Foo;\nlet x = a+b;\nfoofoo bar\n  indented(1)\nend$\n^caret\nTAB\there\n",
    )
    .unwrap();
    fs::create_dir_all(tree.join("py")).unwrap();
    fs::write(
        tree.join("py/b.py"),
        "def foo():\n    return 42\nclass Bar:\n",
    )
    .unwrap();
    // hidden files, which grep searches
    fs::write(tree.join(".env"), "foo=1\n").unwrap();
    fs::create_dir_all(tree.join(".github/workflows")).unwrap();
    fs::write(tree.join(".github/workflows/ci.yml"), "run: foo bar\n").unwrap();
    // every `path:line:text` record, duplicates kept; greeg ranks, grep walks
    let lines = |out: &[u8]| -> Vec<String> {
        let mut v: Vec<String> = String::from_utf8_lossy(out)
            .lines()
            .map(|l| l.strip_prefix("./").unwrap_or(l).to_string())
            .collect();
        v.sort();
        v
    };
    for command in [
        "grep -rn 'fn \\|struct ' .",
        "grep -rn 'a+b' .",
        "grep -rn '\\<foo\\>' .",
        "grep -rn 'fo\\{2\\}' .",
        "grep -rn '^  ' .",
        "grep -rn 'end\\$' .",
        "grep -rn '\\^caret' .",
        "grep -rn '[[:upper:]]\\{3\\}' .",
        "grep -rn '(1)' .",
        "grep -rni 'FOO' .",
        "grep -rnw foo .",
        "grep -rnE 'fo+' .",
        "grep -rnE '(foo){2}' .",
        "grep -rnE 'a|class' .",
        "grep -rnE 'return [0-9]+' .",
        "grep -rnF 'a+b' .",
        "grep -rn --include=*.py foo .",
        "grep -rn --exclude-dir=py foo .",
        "grep -rn --exclude=*.py foo .",
        "grep -rn foo py",
        "grep -rn foo",
    ] {
        let grep = f
            .command("/bin/sh")
            .args(["-c", command])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let rewritten = f.rewrite("claude", command);
        let args = rewritten.strip_prefix("greeg ").unwrap();
        let greeg = f
            .command("/bin/sh")
            .args(["-c", &format!("'{BIN}' --no-session --budget 0 {args}")])
            .output()
            .unwrap();
        assert_eq!(
            greeg.status.code(),
            grep.status.code(),
            "{command}: {greeg:?}"
        );
        assert_eq!(
            lines(&greeg.stdout),
            lines(&grep.stdout),
            "{command} → {rewritten}"
        );
    }
    // `--exclude` skips files, never the directories named alike, on both backends
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/main.rs"), "fn needle() {}\n").unwrap();
    fs::create_dir_all(tree.join("tests")).unwrap();
    fs::write(tree.join("tests/helper.rs"), "needle();\n").unwrap();
    let build = f.command(BIN).args(["index", "--quiet"]).output().unwrap();
    assert!(build.status.success(), "{build:?}");
    for command in [
        "grep -rl --exclude='test*' needle .",
        "grep -rl --exclude=tests needle .",
        "grep -rn --exclude=*.py foo .",
    ] {
        let grep = f
            .command("/bin/sh")
            .args(["-c", command])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let rewritten = f
            .rewrite("claude", command)
            .replacen("greeg ", "greeg --budget 0 ", 1);
        for indexed in [false, true] {
            let out = f.search(&rewritten, indexed);
            assert_eq!(
                out.status.code(),
                grep.status.code(),
                "{command} indexed={indexed}: {out:?}"
            );
            assert_eq!(
                lines(&out.stdout),
                lines(&grep.stdout),
                "{command} → {rewritten} indexed={indexed}"
            );
        }
    }
    // grep applies its globs to a named file or directory, on both backends
    let build = f.command(BIN).args(["index", "--quiet"]).output().unwrap();
    assert!(build.status.success(), "{build:?}");
    for command in [
        "grep -rl --include='*.rs' foo py/b.py",
        "grep -rl --exclude='*.py' foo py/b.py",
        "grep -rl --exclude-dir=py foo py",
    ] {
        let rewritten = f.rewrite("claude", command);
        for indexed in [false, true] {
            let out = f.search(&rewritten, indexed);
            assert_eq!(out.status.code(), Some(1), "{command}: {out:?}");
            assert_eq!(out.stdout, b"", "{command}");
        }
    }
}

/// On a tree with no ignored, hidden or binary files, a rewritten `grep -r`
/// gives another reader the lines grep gives it.
#[test]
fn readers_of_a_rewritten_grep_get_grep_s_lines() {
    let f = Fixture::new();
    let tree = f.0.join("tree");
    fs::create_dir_all(tree.join("src/deep")).unwrap();
    fs::create_dir_all(tree.join("lib")).unwrap();
    let lines: String = (0..40)
        .map(|i| format!("let needle_{i} = {i};\nother\n"))
        .collect();
    fs::write(tree.join("src/a.rs"), &lines).unwrap();
    fs::write(tree.join("src/deep/b.rs"), "needle\nx\nneedle again\n").unwrap();
    fs::write(tree.join("lib/c.py"), "NEEDLE = 1\n").unwrap();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("greeg")).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let run = |command: &str| {
        f.command("/bin/sh")
            .args(["-c", command])
            .env("PATH", &path)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    for command in [
        "grep -rn needle src | sort",
        "grep -rni needle src lib | sort",
        "grep -rln needle src lib | sort",
        "grep -rn needle src | grep -v again | sort",
        "grep -rn -A1 'needle_1\\>' src | sort",
        "grep -rn needle src | wc -l",
        "grep -rn needle src | cut -d: -f1 | sort | uniq -c",
        "cd src && grep -rn needle deep | sort",
        "grep -rn missing src | sort",
    ] {
        let rewritten = f.rewrite("claude", command);
        assert!(
            rewritten.contains("greeg --matching exact --budget 0 "),
            "{command}: {rewritten}"
        );
        let (grep, greeg) = (run(command), run(&rewritten));
        assert_eq!(
            (greeg.status.code(), String::from_utf8_lossy(&greeg.stdout)),
            (grep.status.code(), String::from_utf8_lossy(&grep.stdout)),
            "{command} → {rewritten}"
        );
    }
    // a NUL past the first read buffer stops the file after a match: the
    // warning rg prints there goes to stderr, out of the reader's lines
    let mut tail = b"needle first\n".to_vec();
    tail.extend(b"x\n".repeat(200_000));
    tail.extend(b"\0needle after\n");
    fs::write(tree.join("src/deep/tail.txt"), tail).unwrap();
    let out = run(&f.rewrite("claude", "grep -rn needle src/deep | cat"));
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        stdout.contains("src/deep/tail.txt:1:needle first"),
        "{stdout}"
    );
    assert!(
        stdout.lines().all(|l| l.starts_with("src/deep/")),
        "{stdout}"
    );
    assert!(
        stderr.contains("src/deep/tail.txt: stopped searching binary file"),
        "{stderr}"
    );
}

/// A rewritten `grep -r` searches hidden files, as grep does, but not VCS
/// data; it skips ignored and binary files, as rg does, and says so. A glob
/// that names files brings back the ignored ones it names, not those under
/// ignored directories.
#[test]
fn rewritten_greps_skip_what_rg_skips_and_say_so() {
    let f = Fixture::new();
    let tree = f.0.join("tree");
    fs::write(tree.join(".gitignore"), "gen.rs\ntarget/\n").unwrap();
    for name in ["gen.rs", ".h.rs", "target/t.rs", ".hid/d.rs"] {
        fs::create_dir_all(tree.join(name).parent().unwrap()).unwrap();
        fs::write(tree.join(name), "needle\n").unwrap();
    }
    fs::write(tree.join("bin.rs"), b"needle\0rest\n").unwrap();
    fs::write(tree.join(".git/needle.rs"), "needle\n").unwrap();
    let run = |command: &str| {
        let rewritten = f.rewrite("claude", command);
        let args = rewritten.strip_prefix("greeg ").unwrap();
        let out = f
            .command("/bin/sh")
            .args(["-c", &format!("'{BIN}' --no-session --budget 0 {args}")])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}: {out:?}");
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.strip_prefix("./").unwrap_or(l).to_string())
            .collect();
        files.sort();
        (files, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (files, stderr) = run("grep -rl needle .");
    assert_eq!(files, [".h.rs", ".hid/d.rs", "file.rs"], "{stderr}");
    assert!(
        stderr.starts_with("greeg: grep -r ran as greeg: ignored files, binary files and VCS data such as .git/ are skipped"),
        "{stderr}"
    );
    let (files, stderr) = run("grep -rl --include='*.rs' needle .");
    assert_eq!(
        files,
        [".h.rs", ".hid/d.rs", "file.rs", "gen.rs"],
        "{stderr}"
    );
    assert!(
        stderr.starts_with(
            "greeg: grep -r ran as greeg: ignored directories, binary files and VCS data such as .git/ are skipped"
        ),
        "{stderr}"
    );
    // a path inside VCS data is left to grep
    let out = f.hook("claude", "grep -rn needle .git", false);
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
}

#[test]
fn rewritten_searches_preserve_file_size_selection() {
    let f = Fixture::new();
    let mut body = vec![b'x'; (4 << 20) + 1];
    body.extend_from_slice(b"\nlarge_needle\n");
    fs::write(f.0.join("tree/large.txt"), body).unwrap();
    let build = f.command(BIN).args(["index", "--quiet"]).output().unwrap();
    assert!(build.status.success(), "{build:?}");
    for agent in ["claude", "codex"] {
        for indexed in [false, true] {
            for (command, expected, code) in [
                ("rg -l large_needle", "large.txt\n", 0),
                ("rg -l --max-filesize 4194304 large_needle", "", 1),
                (
                    "rg -l --max-filesize=5242880 large_needle",
                    "large.txt\n",
                    0,
                ),
                ("rg -l --max-filesize 0 needle", "", 1),
            ] {
                let out = f.search(&f.rewrite(agent, command), indexed);
                assert_eq!(out.status.code(), Some(code), "{command}: {out:?}");
                assert_eq!(out.stdout, expected.as_bytes(), "{command}");
            }
        }
    }
}

#[test]
fn shell_receives_literal_arguments_without_side_effects() {
    let f = Fixture::new();
    for (command, pattern) in [
        ("rg '$(touch sentinel)' 'a b'", "$(touch sentinel)"),
        ("rg '; touch sentinel' 'a b'", "; touch sentinel"),
        ("rg '\"quoted\"' 'a b'", "\"quoted\""),
        ("rg 'a'\\''b' 'a b'", "a'b"),
        ("rg '' 'a b'", ""),
        ("rg \\# 'a b'", "#"),
        // zsh expands an unquoted word starting with `=` to a command's path
        ("rg '==' 'a b'", "=="),
        ("rg '=ls' 'a b'", "=ls"),
    ] {
        let rewritten = f.rewrite("codex", command);
        let args = rewritten.strip_prefix("greeg ").unwrap();
        let script = format!("set -- {args}; printf '%s\\000' \"$@\"");
        // zsh is the agent's shell on macOS; -f skips the user's startup files
        let shells: &[&[&str]] = if Path::new("/bin/zsh").exists() {
            &[&["/bin/sh", "-c"], &["/bin/zsh", "-f", "-c"]]
        } else {
            &[&["/bin/sh", "-c"]]
        };
        for shell in shells {
            let out = f
                .command(shell[0])
                .args(&shell[1..])
                .arg(&script)
                .output()
                .unwrap();
            assert!(out.status.success(), "{shell:?} {command}: {out:?}");
            assert_eq!(
                out.stdout,
                format!(
                    "--matching\0exact\0--max-filesize\018446744073709551615\0--\0{pattern}\0a b\0"
                )
                .as_bytes(),
                "{shell:?} {command}"
            );
        }
    }
    assert!(!f.0.join("tree/sentinel").exists());
}

#[test]
fn uninstall_preserves_shared_json_handlers() {
    let f = Fixture::new();
    let path = f.0.join("home/.claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let other = json!({"type": "command", "command": "audit", "timeout": 7});
    let prefix = json!({"type": "command", "command": "greeg hook-helper"});
    let input = json!({"permissions": {"allow": ["Bash(audit)"]}, "hooks": {"PreToolUse": [
        {"matcher": "Bash", "label": "shared", "hooks": [
            {"type": "command", "command": "greeg hook run"}, other.clone(), prefix.clone()
        ]}
    ]}});
    fs::write(&path, input.to_string()).unwrap();
    let out = f
        .command(BIN)
        .args(["hook", "claude", "--uninstall"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let actual: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        actual["hooks"]["PreToolUse"][0]["hooks"],
        json!([other, prefix])
    );
    assert_eq!(actual["hooks"]["PreToolUse"][0]["label"], "shared");
    assert_eq!(actual["permissions"], input["permissions"]);
}

#[test]
fn uninstall_preserves_shared_toml_handlers() {
    let f = Fixture::new();
    let path = f.0.join("home/.codex/config.toml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let input = r#"# user configuration
[[hooks.PreToolUse]]
matcher = "Bash"
label = "shared"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "greeg hook run --agent codex"
[[hooks.PreToolUse.hooks]]
# keep this handler
command = "audit"
type = "command"
timeout = 7
[[hooks.PreToolUse.hooks]]
type = "command"
command = "greeg hook-helper"
[hooks.state."config.toml:pre_tool_use:0:1"]
trusted_hash = "sha256:keep"
enabled = true
"#;
    fs::write(&path, input).unwrap();
    let out = f
        .command(BIN)
        .args(["hook", "codex", "--uninstall"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let actual = fs::read_to_string(&path).unwrap();
    let doc: toml_edit::DocumentMut = actual.parse().unwrap();
    let entry = doc["hooks"]["PreToolUse"]
        .as_array_of_tables()
        .unwrap()
        .get(0)
        .unwrap();
    let handlers = entry["hooks"].as_array_of_tables().unwrap();
    assert_eq!(entry["matcher"].as_str(), Some("Bash"));
    assert_eq!(entry["label"].as_str(), Some("shared"));
    assert_eq!(handlers.len(), 2);
    assert_eq!(handlers.get(0).unwrap()["command"].as_str(), Some("audit"));
    assert_eq!(
        handlers.get(1).unwrap()["command"].as_str(),
        Some("greeg hook-helper")
    );
    assert!(actual.contains("# keep this handler"));
    assert!(actual.contains("trusted_hash = \"sha256:keep\""));
}

#[test]
fn invalid_utf8_settings_are_not_replaced() {
    let f = Fixture::new();
    let path = f.0.join("home/.claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = b"{\xff}";
    fs::write(&path, original).unwrap();
    let out = f.command(BIN).args(["hook", "claude"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert_eq!(fs::read(&path).unwrap(), original);
    assert!(!f.0.join("home/.claude/skills").exists());
}

#[test]
fn config_install_does_not_modify_the_original_inode() {
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let path =
            f.0.join("home")
                .join(format!(".{agent}"))
                .join(if agent == "claude" {
                    "settings.json"
                } else {
                    "config.toml"
                });
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = if agent == "claude" {
            "{}\n"
        } else {
            "# original\n"
        };
        fs::write(&path, original).unwrap();
        let mut opened = fs::File::open(&path).unwrap();
        let out = f.command(BIN).args(["hook", agent]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut retained = String::new();
        opened.read_to_string(&mut retained).unwrap();
        assert_eq!(retained, original);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("greeg hook run")
        );
    }
}

#[test]
fn config_permissions_survive_restrictive_umasks() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    for agent in ["claude", "codex"] {
        for mask in [0, 0o777] {
            let f = Fixture::new();
            let parent = f.0.join("home").join(format!(".{agent}"));
            let name = if agent == "claude" {
                "settings.json"
            } else {
                "config.toml"
            };
            let path = parent.join(name);
            let lock = parent.join(format!(".greeg-{name}.lock"));
            let skill = parent.join("skills/greeg/SKILL.md");
            fs::create_dir_all(skill.parent().unwrap()).unwrap();
            let parent_mode = fs::metadata(&parent).unwrap().mode();
            for uninstall in [false, true] {
                let mut command = f.command(BIN);
                command.args(["hook", agent]);
                if uninstall {
                    command.arg("--uninstall");
                }
                // SAFETY: umask runs only in the forked child, before exec.
                unsafe {
                    command.pre_exec(move || {
                        libc::umask(mask);
                        Ok(())
                    });
                }
                let out = command.output().unwrap();
                let action = if uninstall { "uninstall" } else { "install" };
                assert!(
                    out.status.success(),
                    "{agent}, mask {mask:o}, {action}: {out:?}"
                );
                let expected = if uninstall { 0o640 } else { 0o600 };
                assert_eq!(
                    fs::metadata(&path).unwrap().mode() & 0o777,
                    expected,
                    "{agent}, mask {mask:o}, {action}: config mode"
                );
                assert_eq!(
                    fs::metadata(&lock).unwrap().mode() & 0o777,
                    expected,
                    "{agent}, mask {mask:o}, {action}: lock mode"
                );
                assert_eq!(
                    fs::metadata(&parent).unwrap().mode(),
                    parent_mode,
                    "{agent}, mask {mask:o}, {action}: parent mode"
                );
                assert!(
                    fs::read_to_string(&path).is_ok(),
                    "{agent}, mask {mask:o}, {action}: config readable"
                );
                if uninstall {
                    assert!(!skill.exists());
                } else {
                    assert_eq!(fs::metadata(&skill).unwrap().mode() & 0o777, 0o600);
                    assert!(fs::read_to_string(&skill).is_ok());
                }
                fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
                fs::set_permissions(&lock, fs::Permissions::from_mode(0o640)).unwrap();
            }
        }
    }
}

#[test]
fn failed_config_write_preserves_config_and_skill() {
    use std::os::unix::process::CommandExt;
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let parent = f.0.join("home").join(format!(".{agent}"));
        let path = parent.join(if agent == "claude" {
            "settings.json"
        } else {
            "config.toml"
        });
        let skill = parent.join("skills/greeg/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        let original = if agent == "claude" {
            "{\"user_setting\": true}\n"
        } else {
            "# retain original configuration\n"
        };
        fs::write(&path, original).unwrap();
        fs::write(&skill, "user skill").unwrap();
        let mut command = f.command(BIN);
        command.args(["hook", agent]);
        // SAFETY: only async-signal-safe system calls run in the forked child.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let limit = libc::rlimit {
                    rlim_cur: 8,
                    rlim_max: 8,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_to_string(&skill).unwrap(), "user skill");
    }
}

#[test]
fn config_dry_runs_and_missing_uninstalls_do_not_write() {
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let (relative, contents) = if agent == "claude" {
            (
                ".claude/settings.json",
                "{\"hooks\": {\"PreToolUse\": [{\"matcher\":\"Bash\",\"hooks\":[{\"type\":\"command\",\"command\":\"greeg hook run\"},{\"type\":\"command\",\"command\":\"audit\"}]}]}}",
            )
        } else {
            (
                ".codex/config.toml",
                "[hooks]\nPreToolUse=[{matcher='Bash',hooks=[{type='command',command='greeg hook run --agent codex'},{type='command',command='audit'}]}]\n",
            )
        };
        let path = f.0.join("home").join(relative);
        let out = f
            .command(BIN)
            .args(["hook", agent, "--uninstall"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!path.parent().unwrap().exists());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        for args in [
            vec!["hook", agent, "--dry-run"],
            vec!["hook", agent, "--uninstall", "--dry-run"],
        ] {
            let out = f.command(BIN).args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
            assert!(!path.parent().unwrap().join("skills").exists());
        }
    }
}

#[test]
fn malformed_settings_do_not_change_configs_or_skills() {
    for agent in ["claude", "codex"] {
        for contents in [
            b"\xff".as_slice(),
            b"invalid",
            if agent == "claude" {
                br#"{"hooks":3}"#
            } else {
                b"hooks=3"
            },
        ] {
            for uninstall in [false, true] {
                let f = Fixture::new();
                let parent = f.0.join("home").join(format!(".{agent}"));
                let path = parent.join(if agent == "claude" {
                    "settings.json"
                } else {
                    "config.toml"
                });
                let skill = parent.join("skills/greeg/SKILL.md");
                fs::create_dir_all(skill.parent().unwrap()).unwrap();
                fs::write(&path, contents).unwrap();
                fs::write(&skill, "user skill").unwrap();
                let mut c = f.command(BIN);
                c.args(["hook", agent]);
                if uninstall {
                    c.arg("--uninstall");
                }
                let out = c.output().unwrap();
                assert_eq!(out.status.code(), Some(2), "{agent}: {out:?}");
                assert_eq!(fs::read(&path).unwrap(), contents);
                assert_eq!(fs::read_to_string(&skill).unwrap(), "user skill");
            }
        }
    }
}

#[test]
fn custom_skills_survive_install_and_uninstall() {
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let skill = f.0.join(format!("home/.{agent}/skills/greeg/SKILL.md"));
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        let original = b"---\nname: greeg\n---\nMy search instructions.\n";
        fs::write(&skill, original).unwrap();
        for uninstall in [false, true] {
            let mut command = f.command(BIN);
            command.args(["hook", agent]);
            if uninstall {
                command.arg("--uninstall");
            }
            let out = command.output().unwrap();
            assert!(out.status.success(), "{agent}: {out:?}");
            assert_eq!(
                fs::read(&skill).unwrap(),
                original,
                "{agent}, uninstall={uninstall}"
            );
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("skill preserved"),
                "{out:?}"
            );
        }
    }
}

#[test]
fn a_skill_written_before_the_ownership_marker_is_upgraded_and_removed() {
    for (agent, released) in [
        ("claude", include_str!("fixtures/skills/claude-0.2.0.md")),
        ("claude", include_str!("fixtures/skills/claude-0.4.0.md")),
        ("codex", include_str!("fixtures/skills/codex-0.5.0.md")),
    ] {
        let f = Fixture::new();
        let skill = f.0.join(format!("home/.{agent}/skills/greeg/SKILL.md"));
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        let hook = |uninstall: bool| {
            let mut command = f.command(BIN);
            command.args(["hook", agent]);
            if uninstall {
                command.arg("--uninstall");
            }
            let out = command.output().unwrap();
            assert!(out.status.success(), "{agent}: {out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        fs::write(&skill, released).unwrap();
        let out = hook(false);
        assert!(out.contains("managed skill written"), "{agent}: {out}");
        let current = fs::read_to_string(&skill).unwrap();
        assert!(
            current.contains("\n<!-- greeg-managed-skill:v1 "),
            "{agent}"
        );
        assert!(current.contains("greeg impact --diff"), "{agent}");

        let edited = format!("{released}My own note.\n");
        fs::write(&skill, &edited).unwrap();
        for uninstall in [false, true] {
            let out = hook(uninstall);
            assert!(out.contains("skill preserved"), "{agent}: {out}");
            assert_eq!(fs::read_to_string(&skill).unwrap(), edited, "{agent}");
        }

        fs::write(&skill, released).unwrap();
        let out = hook(true);
        assert!(out.contains("unmodified skill removed"), "{agent}: {out}");
        assert!(!skill.exists(), "{agent}");
    }
}

#[test]
fn doctor_reports_each_installed_skill_against_this_build() {
    let f = Fixture::new();
    let doctor = || {
        let out = f.command(BIN).arg("doctor").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(!doctor().contains("\nskill "), "no skill is installed");

    for agent in ["claude", "codex"] {
        let out = f.command(BIN).args(["hook", agent]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let report = doctor();
    assert!(
        report.contains("\nskill     claude current · codex current\n"),
        "{report}"
    );
    assert!(!report.contains("greeg hook"), "{report}");

    fs::write(
        f.0.join("home/.claude/skills/greeg/SKILL.md"),
        include_str!("fixtures/skills/claude-0.2.0.md"),
    )
    .unwrap();
    fs::write(f.0.join("home/.codex/skills/greeg/SKILL.md"), "my skill\n").unwrap();
    let report = doctor();
    assert!(
        report.contains("\nskill     claude outdated · codex edited (left as it is)\n"),
        "{report}"
    );
    assert!(
        report.contains("run `greeg hook claude` to update it"),
        "{report}"
    );
    assert!(!report.contains("greeg hook codex"), "{report}");

    let codex = f.0.join("home/.codex/skills/greeg/SKILL.md");
    fs::remove_file(&codex).unwrap();
    std::os::unix::fs::symlink(f.0.join("home/.claude/skills/greeg/SKILL.md"), &codex).unwrap();
    let report = doctor();
    assert!(
        report.contains("· codex unreadable (a regular UTF-8 file is required)\n"),
        "{report}"
    );
}

#[test]
fn skill_symlinks_are_refused_before_configuration_changes() {
    use std::os::unix::fs::symlink;
    for agent in ["claude", "codex"] {
        for args in [vec![], vec!["--uninstall"], vec!["--dry-run"]] {
            let f = Fixture::new();
            let parent = f.0.join(format!("home/.{agent}"));
            let skill = parent.join("skills/greeg/SKILL.md");
            fs::create_dir_all(skill.parent().unwrap()).unwrap();
            let target = f.0.join("user-notes");
            fs::write(&target, "keep").unwrap();
            symlink(&target, &skill).unwrap();
            let out = f
                .command(BIN)
                .args(["hook", agent])
                .args(args)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{agent}: {out:?}");
            assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
            assert!(
                fs::symlink_metadata(&skill)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            let config = parent.join(if agent == "claude" {
                "settings.json"
            } else {
                "config.toml"
            });
            assert!(!config.exists());
        }
    }
}

#[test]
fn managed_skill_lifecycle_is_atomic_and_preserves_user_edits() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let parent = f.0.join(format!("home/.{agent}"));
        let skill = parent.join("skills/greeg/SKILL.md");
        let install = || {
            let out = f.command(BIN).args(["hook", agent]).output().unwrap();
            assert!(out.status.success(), "{agent}: {out:?}");
            out
        };
        install();
        let generated = fs::read_to_string(&skill).unwrap();
        let (legacy, _) = generated
            .rsplit_once("\n<!-- greeg-managed-skill:v1 ")
            .unwrap();
        let metadata = fs::metadata(&skill).unwrap();
        let out = install();
        assert!(String::from_utf8_lossy(&out.stdout).contains("skill already current"));
        assert_eq!(fs::metadata(&skill).unwrap().ino(), metadata.ino());
        assert_eq!(
            fs::metadata(&skill).unwrap().modified().unwrap(),
            metadata.modified().unwrap()
        );
        assert_eq!(fs::read_to_string(&skill).unwrap(), generated);

        for (body, expected_message) in [
            (
                generated.as_str(),
                "would remove the unmodified greeg skill",
            ),
            ("custom skill", "skill preserved"),
        ] {
            fs::write(&skill, body).unwrap();
            let out = f
                .command(BIN)
                .args(["hook", agent, "--uninstall", "--dry-run"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains(expected_message));
            assert_eq!(fs::read_to_string(&skill).unwrap(), body);
        }

        fs::write(&skill, legacy).unwrap();
        fs::set_permissions(&skill, fs::Permissions::from_mode(0o640)).unwrap();
        let mut original = fs::File::open(&skill).unwrap();
        install();
        assert_eq!(fs::read_to_string(&skill).unwrap(), generated);
        assert_eq!(fs::metadata(&skill).unwrap().mode() & 0o777, 0o640);
        let mut old_body = String::new();
        original.read_to_string(&mut old_body).unwrap();
        assert_eq!(
            old_body, legacy,
            "legacy adoption must replace, not truncate"
        );

        let previous = "previous generated instructions\n";
        let old_managed = format!(
            "{previous}\n<!-- greeg-managed-skill:v1 agent={agent} blake3={} -->\n",
            blake3::hash(previous.as_bytes()).to_hex()
        );
        fs::write(&skill, old_managed).unwrap();
        install();
        assert_eq!(fs::read_to_string(&skill).unwrap(), generated);

        let edited = generated.replace("# greeg", "# My greeg");
        fs::write(&skill, &edited).unwrap();
        install();
        assert_eq!(fs::read_to_string(&skill).unwrap(), edited);
        let out = f
            .command(BIN)
            .args(["hook", agent, "--uninstall"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(&skill).unwrap(), edited);
        assert!(String::from_utf8_lossy(&out.stdout).contains("skill preserved"));
        for body in [generated.as_str(), legacy] {
            fs::write(&skill, body).unwrap();
            fs::set_permissions(&skill, fs::Permissions::from_mode(0o444)).unwrap();
            let out = f
                .command(BIN)
                .args(["hook", agent, "--uninstall"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(!skill.exists());
        }
    }
}

#[test]
fn invalid_skill_files_stop_before_configuration_changes() {
    for agent in ["claude", "codex"] {
        for directory in [false, true] {
            let f = Fixture::new();
            let parent = f.0.join(format!("home/.{agent}"));
            let skill = parent.join("skills/greeg/SKILL.md");
            fs::create_dir_all(skill.parent().unwrap()).unwrap();
            if directory {
                fs::create_dir(&skill).unwrap();
            } else {
                fs::write(&skill, b"\xffuser data").unwrap();
            }
            for uninstall in [false, true] {
                let mut command = f.command(BIN);
                command.args(["hook", agent]);
                if uninstall {
                    command.arg("--uninstall");
                }
                let out = command.output().unwrap();
                assert_eq!(out.status.code(), Some(2), "{out:?}");
                let config = parent.join(if agent == "claude" {
                    "settings.json"
                } else {
                    "config.toml"
                });
                assert!(!config.exists());
                if directory {
                    assert!(skill.is_dir());
                } else {
                    assert_eq!(fs::read(&skill).unwrap(), b"\xffuser data");
                }
            }
        }
    }
}

#[test]
fn failed_skill_publication_reports_applied_configuration() {
    use std::os::unix::process::CommandExt;
    for agent in ["claude", "codex"] {
        let f = Fixture::new();
        let mut command = f.command(BIN);
        command.args(["hook", agent]);
        // SAFETY: only async-signal-safe calls run in the forked child.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let limit = libc::rlimit {
                    rlim_cur: 512,
                    rlim_max: 512,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("hook configuration was applied"));
        let parent = f.0.join(format!("home/.{agent}"));
        let config = parent.join(if agent == "claude" {
            "settings.json"
        } else {
            "config.toml"
        });
        assert!(
            fs::read_to_string(config)
                .unwrap()
                .contains("greeg hook run")
        );
        let skill = parent.join("skills/greeg/SKILL.md");
        assert!(!skill.exists());
        assert!(
            !fs::read_dir(skill.parent().unwrap())
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "tmp"))
        );
    }
}

/// Each host's documented PreToolUse payload (`fixtures/hooks`) gets a reply
/// that host accepts: Claude Code's rewrite keeps every other `tool_input`
/// field and leaves the permission decision to the user's rules; Codex's
/// pairs `updatedInput` with `permissionDecision: allow`, as it requires. A
/// declined command or another tool gets no reply.
#[test]
fn host_payloads_get_replies_their_host_accepts() {
    let f = Fixture::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hooks");
    let cwd = f.0.join("tree");
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let agent = if name.starts_with("codex") {
            "codex"
        } else if name.starts_with("omp") {
            "omp"
        } else {
            "claude"
        };
        let template: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(template["cwd"], "@CWD@", "{name}");
        assert_eq!(template["tool_input"]["command"], "@COMMAND@", "{name}");
        // set as JSON values, so any directory name stays valid JSON
        let payload = |command: &str, tool: &str| -> Value {
            let mut v = template.clone();
            v["cwd"] = json!(cwd);
            v["tool_input"]["command"] = json!(command);
            v["tool_name"] = json!(tool);
            v
        };
        let reply = |v: &Value| -> Output {
            let mut child = f
                .command(BIN)
                .args(["hook", "run", "--agent", agent])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(v.to_string().as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let input = payload("rg -n needle", "Bash");
        let out = reply(&input);
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{name}: {out:?}"
        );
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "{name}: one JSON object");
        let r: Value = serde_json::from_str(&text).unwrap();
        let top: Vec<&String> = r.as_object().unwrap().keys().collect();
        assert_eq!(top, ["hookSpecificOutput"], "{name}");
        let s = &r["hookSpecificOutput"];
        assert_eq!(s["hookEventName"], "PreToolUse", "{name}");
        let updated = s["updatedInput"].as_object().unwrap();
        assert!(
            updated["command"].as_str().unwrap().starts_with("greeg "),
            "{name}"
        );
        // every other field of the call is kept, whether the host merges or replaces
        for (k, v) in input["tool_input"].as_object().unwrap() {
            if k != "command" {
                assert_eq!(updated.get(k), Some(v), "{name}: {k}");
            }
        }
        assert!(
            updated.keys().all(|k| input["tool_input"].get(k).is_some()),
            "{name}"
        );
        if agent == "codex" {
            assert_eq!(s["permissionDecision"], "allow", "{name}");
        } else {
            assert!(
                s.get("permissionDecision").is_none(),
                "{name}: no auto-allow"
            );
        }
        // Codex would run it without asking: a list with another command stays as it is
        if agent == "codex" {
            let out = reply(&payload("rg -n needle; touch sentinel", "Bash"));
            assert!(
                out.status.success() && out.stdout.is_empty(),
                "{name}: {out:?}"
            );
        }
        // a payload without the event name is still answered
        let mut no_event = payload("rg -n needle", "Bash");
        no_event.as_object_mut().unwrap().remove("hook_event_name");
        let out = reply(&no_event);
        assert!(
            out.status.success() && out.stdout.starts_with(b"{\"hookSpecificOutput\""),
            "{name}: {out:?}"
        );
        let mut other_event = payload("rg -n needle", "Bash");
        other_event["hook_event_name"] = json!("PostToolUse");
        let mut no_command = payload("rg -n needle", "Bash");
        no_command["tool_input"]
            .as_object_mut()
            .unwrap()
            .remove("command");
        for silent in [
            payload("rg needle | sort", "Bash"),
            payload("rg -n needle", "Read"),
            other_event,
            no_command,
            json!("rg -n needle"),
        ] {
            let out = reply(&silent);
            assert!(
                out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
                "{name}"
            );
        }
    }
}

/// A rewritten search exits as the tool it replaces does when a file or a
/// directory cannot be read: 2, with the readable matches listed.
#[test]
fn rewritten_lists_exit_2_as_rg_and_grep_do_when_paths_are_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let rg = Command::new("rg")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let f = Fixture::new();
    let tree = f.0.join("tree");
    fs::create_dir_all(tree.join("ok")).unwrap();
    fs::create_dir_all(tree.join("locked")).unwrap();
    for p in ["ok/a.txt", "noread.txt", "locked/b.txt"] {
        fs::write(tree.join(p), "needle\n").unwrap();
    }
    let set = |p: &str, m: u32| fs::set_permissions(tree.join(p), fs::Permissions::from_mode(m));
    set("noread.txt", 0o000).unwrap();
    set("locked", 0o000).unwrap();
    let restore = || {
        let _ = set("locked", 0o755);
        let _ = set("noread.txt", 0o644);
    };
    if fs::read_dir(tree.join("locked")).is_ok() {
        restore();
        eprintln!("skipped: this user reads a mode-000 directory (root)");
        return;
    }
    let lines = |out: &[u8]| -> Vec<String> {
        let mut v: Vec<String> = String::from_utf8_lossy(out)
            .lines()
            .map(|l| l.strip_prefix("./").unwrap_or(l).to_string())
            .collect();
        v.sort();
        v
    };
    let mut ran = Vec::new();
    for (tool, command) in [("rg", "rg -l needle ."), ("grep", "grep -rl needle .")] {
        if tool == "rg" && !rg {
            eprintln!("skipped rg: not on PATH");
            continue;
        }
        let real = f.command("/bin/sh").args(["-c", command]).output().unwrap();
        let rewritten = f.rewrite("claude", command);
        let found = [true, false].map(|indexed| f.search(&rewritten, indexed));
        ran.push((command, real, found));
    }
    restore();
    for (command, real, found) in ran {
        for (i, greeg) in found.iter().enumerate() {
            assert_eq!(greeg.status.code(), Some(2), "{command} {i}: {greeg:?}");
            assert_eq!(
                greeg.status.code(),
                real.status.code(),
                "{command} {i}: {greeg:?} against {real:?}"
            );
            assert_eq!(lines(&greeg.stdout), lines(&real.stdout), "{command} {i}");
        }
    }
}

// ---- omp ----

fn omp_home(f: &Fixture) -> PathBuf {
    f.0.join("home/.omp/agent")
}

fn omp_install(f: &Fixture, args: &[&str]) -> Output {
    f.command(BIN)
        .args(["hook", "omp"])
        .args(args)
        .output()
        .unwrap()
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// omp approves a rewrite itself, as Claude Code does: the same reply shape,
/// a list rewritten even when it holds another command, and no reply when
/// greeg declines.
#[test]
fn omp_hook_answers_as_claude_code_does() {
    let f = Fixture::new();
    let rewritten = f.rewrite("omp", "rg -n needle");
    assert!(rewritten.starts_with("greeg "), "{rewritten}");
    let list = f.rewrite("omp", "rg -n needle; echo done");
    assert!(
        list.starts_with("greeg ") && list.ends_with("; echo done"),
        "{list}"
    );
    for command in [
        "rg needle | sort",
        "rg needle | xargs rm",
        "rg --json needle",
        "grep needle file.rs",
    ] {
        let out = f.hook("omp", command, false);
        assert!(
            out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
            "{command}: {out:?}"
        );
    }
    let out = f.hook("omp", "rg needle", true);
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    assert!(!f.0.join("tree/sentinel").exists());
}

#[test]
fn omp_install_writes_the_extension_and_the_skill() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let home = omp_home(&f);
    let (ep, kp) = (
        home.join("extensions/greeg.ts"),
        home.join("skills/greeg/SKILL.md"),
    );
    let out = omp_install(&f, &[]);
    assert!(out.status.success(), "{out:?}");
    let extension = fs::read_to_string(&ep).unwrap();
    assert!(
        extension.starts_with("// Rewrites plain `rg` and `grep -r` shell calls to `greeg`"),
        "{extension}"
    );
    assert!(extension.contains(r#"run("greeg", ["hook", "run", "--agent", "omp"]"#));
    assert!(extension.contains(r#"pi.on("tool_call""#));
    assert!(extension.contains("name: \"grep\""));
    assert!(extension.contains("ctx.invokeTool("));
    assert!(extension.contains("\n// greeg-managed-extension:v1 agent=omp blake3="));
    let skill = fs::read_to_string(&kp).unwrap();
    assert!(skill.starts_with("---\nname: greeg\n"), "{skill}");
    assert!(skill.contains("greeg hook run --agent omp"));
    assert!(skill.contains("\n<!-- greeg-managed-skill:v1 agent=omp blake3="));
    for path in [&ep, &kp] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let report = said(&out);
    assert!(report.contains("managed extension written"), "{out:?}");
    assert!(report.contains("managed skill written"), "{out:?}");
    assert!(report.contains("start a new omp session"), "{out:?}");
    assert!(report.contains(&home.display().to_string()), "{out:?}");
}

/// `--no-grep-tool` leaves omp's own `grep` tool in charge; each variant is
/// current to a reinstall and to `greeg doctor`, and a reinstall switches
/// between them.
#[test]
fn omp_no_grep_tool_leaves_the_grep_tool_alone() {
    let f = Fixture::new();
    let ep = omp_home(&f).join("extensions/greeg.ts");
    let doctor = || {
        let out = f.command(BIN).arg("doctor").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        said(&out)
    };
    for (args, registers) in [(&["--no-grep-tool"][..], false), (&[][..], true)] {
        let out = omp_install(&f, args);
        assert!(out.status.success(), "{out:?}");
        assert!(said(&out).contains("managed extension written"), "{out:?}");
        let text = fs::read_to_string(&ep).unwrap();
        assert_eq!(text.contains("pi.registerTool("), registers, "{text}");
        assert!(text.contains(r#"pi.on("tool_call""#));
        assert!(doctor().contains("\nextension omp current\n"));
        let out = omp_install(&f, args);
        assert!(said(&out).contains("extension already current"), "{out:?}");
    }
}

#[test]
fn omp_install_honours_the_agent_directory_variable() {
    let f = Fixture::new();
    let agent_dir = f.0.join("elsewhere/agent");
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_CODING_AGENT_DIR", &agent_dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(agent_dir.join("extensions/greeg.ts").is_file());
    assert!(agent_dir.join("skills/greeg/SKILL.md").is_file());
    assert!(!omp_home(&f).exists());
    // empty means unset
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_CODING_AGENT_DIR", "")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(omp_home(&f).join("extensions/greeg.ts").is_file());
}

/// omp keeps its agent directory under `$HOME/$PI_CONFIG_DIR`, `.omp` by
/// default, and a profile wins over `PI_CODING_AGENT_DIR`; the install resolves
/// it the same way, or omp would never load the file.
#[test]
fn omp_install_resolves_the_agent_directory_as_omp_does() {
    let f = Fixture::new();
    let home = f.0.join("home");
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_CONFIG_DIR", ".elsewhere")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(home.join(".elsewhere/agent/extensions/greeg.ts").is_file());
    assert!(
        home.join(".elsewhere/agent/skills/greeg/SKILL.md")
            .is_file()
    );
    assert!(!omp_home(&f).exists());

    let agent_dir = f.0.join("elsewhere/agent");
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_PROFILE", "work")
        .env("PI_CODING_AGENT_DIR", &agent_dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        home.join(".omp/profiles/work/agent/extensions/greeg.ts")
            .is_file()
    );
    assert!(!agent_dir.exists());

    // `default` is no profile, and an empty variable is unset
    for profile in ["default", " "] {
        let out = f
            .command(BIN)
            .args(["hook", "omp"])
            .env("PI_PROFILE", profile)
            .env("PI_CONFIG_DIR", "")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    assert!(omp_home(&f).join("extensions/greeg.ts").is_file());

    // omp reads OMP_PROFILE first, even when it is empty
    let out = f
        .command(BIN)
        .args(["hook", "omp", "--dry-run"])
        .env("OMP_PROFILE", "home")
        .env("PI_PROFILE", "work")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("profiles/home/agent/extensions/greeg.ts"),
        "{said}"
    );
    assert!(!said.contains("profiles/work"), "{said}");
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("OMP_PROFILE", "")
        .env("PI_PROFILE", "night")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(omp_home(&f).join("extensions/greeg.ts").is_file());
    assert!(!home.join(".omp/profiles/night").exists(), "{out:?}");

    // an absolute PI_CONFIG_DIR lands under $HOME, as omp joins it
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_CONFIG_DIR", "/elsewhere/omp")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        home.join("elsewhere/omp/agent/extensions/greeg.ts")
            .is_file(),
        "{out:?}"
    );

    // `..` is dropped lexically, as omp's path.join does, even behind a file
    fs::write(home.join("blocked"), "not a directory").unwrap();
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("PI_CONFIG_DIR", "blocked/../.omp")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(omp_home(&f).join("extensions/greeg.ts").is_file());

    // an explicit agent directory needs no HOME
    let agent_dir = f.0.join("no-home/agent");
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env_remove("HOME")
        .env("PI_CODING_AGENT_DIR", &agent_dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(agent_dir.join("extensions/greeg.ts").is_file());

    // a profile is a name, not a path
    let out = f
        .command(BIN)
        .args(["hook", "omp"])
        .env("OMP_PROFILE", "../elsewhere")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid omp profile"), "{stderr}");
}

#[test]
fn omp_reinstall_dry_run_and_uninstall() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new();
    let home = omp_home(&f);
    let (ep, kp) = (
        home.join("extensions/greeg.ts"),
        home.join("skills/greeg/SKILL.md"),
    );
    // a dry run on a bare home writes nothing
    let out = omp_install(&f, &["--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        said(&out).contains("would write the managed greeg extension"),
        "{out:?}"
    );
    assert!(
        said(&out).contains("would write the managed greeg skill"),
        "{out:?}"
    );
    assert!(!home.exists());

    omp_install(&f, &[]);
    let installed = (
        fs::read_to_string(&ep).unwrap(),
        fs::read_to_string(&kp).unwrap(),
    );
    let inodes = (
        fs::metadata(&ep).unwrap().ino(),
        fs::metadata(&kp).unwrap().ino(),
    );
    let out = omp_install(&f, &[]);
    assert!(said(&out).contains("extension already current"), "{out:?}");
    assert!(said(&out).contains("skill already current"), "{out:?}");
    assert_eq!(
        (
            fs::metadata(&ep).unwrap().ino(),
            fs::metadata(&kp).unwrap().ino()
        ),
        inodes
    );

    // an install dry run on a current install has nothing to do and says so
    let out = omp_install(&f, &["--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    assert!(said(&out).contains("extension already current"), "{out:?}");
    assert!(said(&out).contains("skill already current"), "{out:?}");

    let out = omp_install(&f, &["--uninstall", "--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        said(&out).contains("would remove the unmodified greeg extension"),
        "{out:?}"
    );
    assert!(
        said(&out).contains("would remove the unmodified greeg skill"),
        "{out:?}"
    );
    assert_eq!(
        (
            fs::read_to_string(&ep).unwrap(),
            fs::read_to_string(&kp).unwrap()
        ),
        installed
    );

    // a neighbour that is not greeg's stays
    let other = ep.parent().unwrap().join("other.ts");
    fs::write(&other, "export default () => {};\n").unwrap();
    let out = omp_install(&f, &["--uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        said(&out).contains("unmodified extension removed"),
        "{out:?}"
    );
    assert!(said(&out).contains("unmodified skill removed"), "{out:?}");
    assert!(!ep.exists() && !kp.exists());
    assert_eq!(
        fs::read_to_string(&other).unwrap(),
        "export default () => {};\n"
    );

    let out = omp_install(&f, &["--uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(said(&out).contains("no greeg extension present"), "{out:?}");
    assert!(said(&out).contains("no greeg skill present"), "{out:?}");
}

#[test]
fn omp_install_never_replaces_a_foreign_extension() {
    let f = Fixture::new();
    let (ep, kp) = (
        omp_home(&f).join("extensions/greeg.ts"),
        omp_home(&f).join("skills/greeg/SKILL.md"),
    );
    fs::create_dir_all(ep.parent().unwrap()).unwrap();
    let foreign = "export default function (pi) {\n  pi.on(\"tool_call\", async () => {});\n}\n";
    fs::write(&ep, foreign).unwrap();
    for args in [&[][..], &["--dry-run"][..]] {
        let out = omp_install(&f, args);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("was not written by greeg"),
            "{out:?}"
        );
    }
    assert_eq!(fs::read_to_string(&ep).unwrap(), foreign);
    assert!(!kp.parent().unwrap().exists());
    // uninstall leaves it alone and says so
    let out = omp_install(&f, &["--uninstall"]);
    assert!(out.status.success(), "{out:?}");
    assert!(said(&out).contains("extension preserved"), "{out:?}");
    assert_eq!(fs::read_to_string(&ep).unwrap(), foreign);
}

#[test]
fn omp_preserves_an_edited_extension_and_skill() {
    let f = Fixture::new();
    let (ep, kp) = (
        omp_home(&f).join("extensions/greeg.ts"),
        omp_home(&f).join("skills/greeg/SKILL.md"),
    );
    omp_install(&f, &[]);
    let edited = (
        format!("// mine now\n{}", fs::read_to_string(&ep).unwrap()),
        format!("{}\nMy own note.\n", fs::read_to_string(&kp).unwrap()),
    );
    fs::write(&ep, &edited.0).unwrap();
    fs::write(&kp, &edited.1).unwrap();
    for args in [&[][..], &["--uninstall"][..]] {
        let out = omp_install(&f, args);
        assert!(out.status.success(), "{out:?}");
        assert!(said(&out).contains("extension preserved"), "{out:?}");
        assert!(said(&out).contains("skill preserved"), "{out:?}");
    }
    assert_eq!(
        (
            fs::read_to_string(&ep).unwrap(),
            fs::read_to_string(&kp).unwrap()
        ),
        edited
    );
}

#[test]
fn omp_reinstall_updates_an_older_managed_extension() {
    let f = Fixture::new();
    let ep = omp_home(&f).join("extensions/greeg.ts");
    omp_install(&f, &[]);
    let current = fs::read_to_string(&ep).unwrap();
    // what another greeg version wrote, marker and all
    let older = format!(
        "// an older release\n\n// greeg-managed-extension:v1 agent=omp blake3={}\n",
        blake3::hash(b"// an older release\n").to_hex()
    );
    fs::write(&ep, &older).unwrap();
    let out = omp_install(&f, &[]);
    assert!(said(&out).contains("managed extension written"), "{out:?}");
    assert_eq!(fs::read_to_string(&ep).unwrap(), current);
    fs::write(&ep, &older).unwrap();
    let out = omp_install(&f, &["--uninstall"]);
    assert!(
        said(&out).contains("unmodified extension removed"),
        "{out:?}"
    );
    assert!(!ep.exists());
}

#[test]
fn omp_files_are_private_whatever_the_umask() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    for mask in [0, 0o777] {
        let f = Fixture::new();
        let home = omp_home(&f);
        let (ep, kp) = (
            home.join("extensions/greeg.ts"),
            home.join("skills/greeg/SKILL.md"),
        );
        let mut command = f.command(BIN);
        command.args(["hook", "omp"]);
        // SAFETY: umask runs only in the forked child, before exec.
        unsafe {
            command.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            });
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "mask {mask:o}: {out:?}");
        for path in [
            &ep,
            &kp,
            &ep.parent().unwrap().join(".greeg-greeg.ts.lock"),
            &kp.parent().unwrap().join(".greeg-SKILL.md.lock"),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().mode() & 0o777,
                0o600,
                "mask {mask:o}: {}",
                path.display()
            );
        }
    }
}

#[test]
fn omp_symlinked_files_are_refused_before_anything_changes() {
    let f = Fixture::new();
    let home = omp_home(&f);
    let (ep, kp) = (
        home.join("extensions/greeg.ts"),
        home.join("skills/greeg/SKILL.md"),
    );
    fs::create_dir_all(ep.parent().unwrap()).unwrap();
    fs::create_dir_all(kp.parent().unwrap()).unwrap();
    let target = f.0.join("user-notes");
    fs::write(&target, "keep").unwrap();
    for link in [&ep, &kp] {
        std::os::unix::fs::symlink(&target, link).unwrap();
        for args in [&[][..], &["--uninstall"][..], &["--dry-run"][..]] {
            let out = omp_install(&f, args);
            assert_eq!(
                out.status.code(),
                Some(2),
                "{} {args:?}: {out:?}",
                link.display()
            );
        }
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        fs::remove_file(link).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }
    assert!(!ep.exists() && !kp.exists());
}

#[test]
fn omp_failed_skill_write_reports_the_applied_extension() {
    // A skills/greeg that is a dangling symlink reads as "no skill" but cannot
    // be written into, whoever runs the test (root included).
    let f = Fixture::new();
    let home = omp_home(&f);
    fs::create_dir_all(home.join("skills")).unwrap();
    let gone = f.0.join("gone");
    std::os::unix::fs::symlink(&gone, home.join("skills/greeg")).unwrap();

    let out = omp_install(&f, &[]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("hook configuration was applied"),
        "{out:?}"
    );
    assert!(home.join("extensions/greeg.ts").is_file());
    let skills = home.join("skills/greeg");
    assert!(
        fs::symlink_metadata(&skills)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&skills).unwrap(), gone);
    assert!(!gone.exists());
}

#[test]
fn doctor_reports_the_omp_extension_and_skill() {
    let f = Fixture::new();
    let doctor = || {
        let out = f.command(BIN).arg("doctor").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        said(&out)
    };
    let report = doctor();
    assert!(!report.contains("\nskill     omp"), "{report}");
    assert!(!report.contains("\nextension "), "{report}");

    omp_install(&f, &[]);
    let report = doctor();
    assert!(report.contains("\nskill     omp current\n"), "{report}");
    assert!(report.contains("\nextension omp current\n"), "{report}");
    assert!(!report.contains("greeg hook omp"), "{report}");

    let ep = omp_home(&f).join("extensions/greeg.ts");
    fs::write(
        &ep,
        format!(
            "// an older release\n\n// greeg-managed-extension:v1 agent=omp blake3={}\n",
            blake3::hash(b"// an older release\n").to_hex()
        ),
    )
    .unwrap();
    let report = doctor();
    assert!(report.contains("\nextension omp outdated\n"), "{report}");
    assert!(
        report.contains("run `greeg hook omp` to update it"),
        "{report}"
    );

    // a file greeg did not write and one that cannot be read are told apart
    fs::write(&ep, "// someone else's extension\n").unwrap();
    let report = doctor();
    assert!(
        report.contains("\nextension omp foreign (left as it is)\n"),
        "{report}"
    );
    assert!(report.contains("was not written by greeg"), "{report}");

    fs::write(&ep, [0xff, 0xfe, b'\n']).unwrap();
    let report = doctor();
    assert!(report.contains("\nextension omp unreadable ("), "{report}");
    assert!(!report.contains("extension omp foreign"), "{report}");
}
