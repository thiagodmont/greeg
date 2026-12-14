# Development

```bash
cargo build --release
cargo test --workspace --locked                          # unit + CLI contract tests, no network
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings

python3 bench/bench.py fetch tokio ktor django           # pinned corpora
python3 bench/parity.py "${GREEG_BENCH_CACHE:-$HOME/.cache/greeg-bench/corpora}" target/release/greeg   # rg parity
python3 bench/bench.py speed --corpora tokio,ktor,django # hyperfine protocol
python3 bench/bench.py oracle tokio django TypeScript-5.9 # SCIP accuracy oracle
```

On a machine shared with other projects,
[Towerline](https://github.com/thiagodmont/towerline) gives their heavy runs one
queue: `towerline run --project greeg -- cargo test --workspace --locked` waits
for a free slot, runs the command here and exits with its code. When it is
installed, run builds, tests, clippy, benchmarks, parity runs, soaks and fuzzing
that way. Benchmarks need it most: one taken while another project's suite runs
measures that suite too. `towerline ls` shows what runs and waits.

CI runs build, tests, clippy, a binary-size gate, the rg parity suite and the
small-corpus speed protocol, on Linux. macOS minutes cost 10x Linux ones, so
the test suite runs on macOS in the macos workflow, for pull requests and
`main` pushes that change a source file with macOS-only code, a
`Cargo.toml` or `Cargo.lock` (its `paths:` list; a file that gains macOS-only
code joins it), and in the release workflow, before it packages the two macOS
binaries. A manual run of the ci workflow with the
`macos` input runs it on demand. The nightly workflow adds the large-corpus
benchmarks, the accuracy oracle and a randomized soak
(`bench/soak.py MINUTES GREEG CORPUS… --seed SEED`); its schedule is off, so
it runs only when dispatched by hand.

The dependencies workflow (pull requests, `main`, weekly) runs
`cargo deny --locked check advisories licenses sources` against `deny.toml`, in
the root and `fuzz/` workspaces, and
fails when `Cargo.lock` or `fuzz/Cargo.lock` no longer matches its manifests.
A version bump changes both: run `cargo metadata --format-version 1
--manifest-path fuzz/Cargo.toml > /dev/null` to update the fuzz lock.

`bench/index_costs.py BASELINE CANDIDATE --corpora tokio,django --output costs.json`
compares two binaries' index build time, disk size, peak memory, open,
freshness and post-edit refresh costs, in paired randomized runs.

`bench/edits.py CORPUS GREEG`, the index-cost harness and the soak harness copy
each source into a private temporary snapshot and working directory. Dirty, untracked and ignored
files are included; edits and restores affect only the copy. Each corpus gets
its own index and isolated home/config/cache, with sessions and statistics
disabled. Relative executable paths are resolved before changing directories.
Symlinks are copied without following them and cannot be mutation targets.

Allow space for two copies of each corpus plus its index. Copying and initial
setup happen outside the soak duration; restores count toward it. Copies keep
in-tree ignore files but omit Git metadata, parent/global ignore rules and user
configuration, so these runs are not directly comparable with older in-place
runs. A Git source gets an empty repository marker for in-tree ignore handling.
Snapshots are not atomic against concurrent source edits; use a fixed source
revision for reproducible measurements. Exceptions, Ctrl-C and SIGTERM clean up
owned directories; an uncatchable kill or detached index writer can leave
private temporary files, but source corpora remain untouched.

Issues and pull requests are welcome. If you're reporting a wrong or missing
result, `greeg <query> --stats` and `greeg doctor` output are the two most
useful things to include.
