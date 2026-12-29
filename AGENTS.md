# ci-setup

Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

## Map

- `src/plan.rs`: cache keys, versions and byte ranges. No I/O. The version and the toolchain's key are
  `actions/cache`'s and GitHub's: change one and every saved entry becomes a miss. The dependencies' key is our own:
  change what it covers and every entry is a `partial` once, as long as it starts the same.
- `src/place.rs`: where an archive may write. No I/O. Nothing outside the job's paths: this must not break.
- `src/download.rs`: one file as a stream, in parallel ranges, with retries.
- `src/unpack.rs`: tar.zst into a staging directory beside its place, then a rename. Nothing is visible under its
  real name before the last byte is checked.
- `src/save.rs`: `ci-setup save`: which runs save, what the setup step left in `RUNNER_TEMP`, and both parts side by
  side. Never for a stranger's code: what it saves runs in later jobs.
- `src/pack.rs`: a tar.zst as `actions/cache` writes it, and the refusal of what `src/unpack.rs` would refuse.
- `src/upload.rs`: one file to the cache's storage, in parallel blocks. Its URL is a credential too.
- `src/github.rs`: a file and the list of files at a commit, and a cache entry's signed URL. That URL is a credential:
  never print it.
- `src/code.rs`: git. The token is only in git's environment. It cleans a workspace that is used again before any cache is
  restored: later it would delete what they bring.
- `src/gitdir.rs`: where `.git` really is, through symlinks and for a worktree. No archive may write there.
- `src/prune.rs`: `ci-setup prune`: what cargo's JSON messages use, and the entries of a profile's `deps`, `build` and
  `.fingerprint` that it doesn't. Only a name of the shape `name-<16 hex>` (cargo up to 1.99), or a unit directory `build/<package>/<16 hex>` (1.100), is ever deleted: an unknown name is kept.
- `src/cap.rs`: `prune --cap`, `--stamp` and `--stale-triples`: keep a persistent `target` dir under a size cap, in stages
  (untouched `incremental/` dirs, all of `incremental/`, triples the job didn't build, then emptying), the port of rust-build's `target-cap.sh`.
- `src/caches.rs`: `prune --caches`: the Actions caches against a budget: each key grouped without its hashes (per ref),
  the superseded copies (the newest of a group stays) and the report. No I/O: `github.rs` lists and deletes the entries.
- `src/host.rs`: `ci-setup host`: the low-disk/low-memory mode, the port of rust-build's `low-disk.sh`: the mode and
  the build job cap from probed facts (`df`, `/proc/meminfo` or `sysctl`, cgroup limits, the CPU count), and `host prune`'s
  removal of every `incremental/` dir and each known triple's output but the host's, found with `rustc` run from `/`.
  `--prefix` renames every environment variable the mode reads and exports (`RB_` by default, another repository's own).
- `src/recover.rs`: `ci-setup recover`: the broken-cache table, the stderr matcher and the run, fix, retry loop, all
  pure; `Real` alone runs the step and removes paths, only inside the target dir and never through a symlink.
- `src/pin.rs`: `ci-setup pin`: the release run's pinning commit, made with the git data API, and the checks on a
  tag that exists already. The port of `scripts/pin-binary.sh` and `scripts/pin.js`.
- `src/tools.rs`: `--tool` (from `tools.json`) and `ci-setup tools` (from `ci/tools.txt` and `ci/tools.sha256`):
  version and installer arguments, the checked binary `path`, and `install` onto `$GITHUB_PATH`; actionlint is a
  pinned release of its own. A failed download is 5 there and a bad archive 11. A tool's failure is never only a warning.
- `src/apt.rs`: `ci-setup apt <package>...`: the fast apt install (no recommends/fsync/pty/prompts/needrestart/man-db
  rebuild) with the image-index retry, the port of rust-build's `apt-install.sh`.
- `src/services.rs`: `ci-setup services start|wait|tls`: Postgres majors and Valkey containers in the background, the
  health wait and the TLS reload, the port of `services.sh`.
- `src/runner.rs`: `ci-setup runner <id> <hosted>`: the self-hosted pool only for the home repository's own code,
  never for a fork's pull request, the port of `runner.sh`.
- `src/base.rs`: `ci-setup base [COMMIT]`: the commit a check compares with: `HEAD^1`, or `HEAD` on a first commit. A
  parent that a shallow clone didn't fetch is an error, never a first commit.
- `src/workspace.rs`: `ci-setup workspace-cache`: the workspace members' build artifacts packed per main commit
  (`pack`/`unpack` a directory holding `ws.tar` and the checkout's `files` list, `trim` before the dependencies
  are saved), in both cargo layouts (up to 1.99 `.fingerprint/`/`build/`/`deps/` entries and 1.100
  `build/<package>/<16 hex>/`), the port of the copies in rust-build, tot, erk and reseetz. Exits 0, 1 or 2 of its own.
- `src/failure.rs`: the exit codes.
- `src/say.rs`: all that is printed. It breaks the commands the runner would obey, so nothing prints past it.
- `src/main.rs`: options, the runner's environment, the parts side by side, rustup after a miss, outputs.
- `action.yml`, `save/`, `index.js`, `binary.json`, `tools.json`: the action, its sub-action, their launcher, the release it pins, and the
  sibling tools' versions and SHA-256s that this release names.
- `tests/cli.rs`, `tests/fake/`: the built binary, the action and `scripts/tool-pins.py` against a fake GitHub on this
  machine. Needs git, node and python3.
- `scripts/pinned-binary.sh`, `ci/tools.txt`, `ci/tools.sha256`: the released release-plan that the Release workflow
  and ci.yml's `scope` job run, and the released nagz that ci.yml's `policy` job runs on a pull request (advisory).
- `scripts/get-ci-setup.sh`: gets the pinned ci-setup where there is none, for other repositories to copy. Its exit codes
  are those of `ci-setup tools path`; it needs no other file of this repository.
- `scripts/tool-pins.py`, `.github/workflows/tool-pins.yml`: `check` fails when a pin in `tools.json` isn't the tool's
  latest release or its SHA-256 isn't the release's, daily and on a pull request that changes the pins. `update` moves
  the pins. `ci/tools.txt` is not its: the template's copy.
- `scripts/bench.py`: times it against the same work one after another, from a server on this machine.
- `.github/workflows/try.yml`: by hand, the same against GitHub's own cache service.
- `.github/workflows/green.yml`: moves the branch `green` to the newest `main` commit whose own CI run passed,
  fast-forward only. The template's copy (RELEASING.md): never edit it here.
- `.github/workflows/app-broker.yml`, `.github/workflows/ci-tick.yml`, `.github/workflows/travel-sweep.yml`,
  `.claude/briefs/`: for cloud sessions, generated by
  tinkworks/waaagh: the first acts as the App for them, the second labels a pull request when its CI ends,
  the third adds a label again that no session took, the briefs are their instructions. No workflow of these is a check to require.

The exit codes are the interface. A miss is an answer and 0; everything else that isn't done is an error with its
own code. Add a case to `tests/cli.rs` for each. The action passes `--cache-failure warn`: then a cache's failure is a
warning on the run's page and `failed` in the output, never silent. What is refused stays refused: no archive gets to
write more because a job would otherwise lose its cache.

## Rules

- Work on a branch and open a pull request. Never push to `main`.
- Never report success for work that didn't happen: no match, no input or an unreadable file is an
  error with its own exit code.
- A new dependency needs a reason: `default-features = false`, only the features used, one version
  of every crate (`deny.toml`). TLS stays on ring.
- No `unsafe`.
- Unit tests live in the module. `tests/cli.rs` runs the built binary. Tests write only under
  `CARGO_TARGET_TMPDIR`, and never use the network.
- `index.js` and `action.yml` on `main` run the last release's binary, and Dependabot moves some users to `main`: give
  it an option only if the version in `binary.json` knows it.
- A number in the README names the machine, the date and the command that reproduces it.

## Validate

```bash
cargo fmt --check && cargo lint && cargo t
```

CI also runs `cargo deny`, `cargo shear`, actionlint, zizmor, shellcheck and typos, and four of the sibling tools:
[repo-rules](https://github.com/tinkworks/repo-rules) on `repo-rules.toml`, on a pull request
[lock-rules](https://github.com/tinkworks/lock-rules), which shows what it does to `Cargo.lock`, and
[nagz](https://github.com/tinkworks/nagz) on what it adds (advisory: it never fails the job), and on the release's
bump pull request [release-plan](https://github.com/tinkworks/release-plan) `scope`, which skips the build when it only
moves versions. `ci` is the one check to require.

## Releasing

Dispatching the Release workflow publishes main's newest green commit, and its bump pull request moves main to the
next version. Do it without asking once the version is ready and has proven its value:
[RELEASING.md](RELEASING.md), which is the same in every tool, says what that takes. The workflow runs the released
release-plan that `ci/tools.txt` pins (`scripts/pinned-binary.sh`), never the one in the tree.

Before dispatching, run `scripts/tool-pins.py check`: the release ships the `tools.json` of the commit it tags. When a
pin is behind, first merge a pull request with what `scripts/tool-pins.py update` writes.

Here the release run makes the tag's commit: a child of the released commit C that changes only `binary.json` (the
version and the three SHA-256s), made with the git data API by `ci-setup pin`, and the `release` job tags
it `v<version>` (annotated `release: run <run id>`) right before `gh release create --verify-tag`, so no tag exists
without its files. Users pin the tag's commit, and Dependabot's update runs that release. Nothing is pushed to
`main`, no ruleset has a bypass, no tag ever moves. A rerun reuses an existing tag only if the commit it is on has the
tree of C with only `binary.json` replaced. `main`'s own `binary.json` stays on a released version: the bump pull
request copies the tag's. So `main`'s `Cargo.toml` carries the next version while `binary.json` and the README's pins
name a released one, and the action at `main` warns that it runs that released binary, not its own version.

## Main is red

The run summary lists the merges it covers. Find the one that broke the test with
[one-unit](https://github.com/tinkworks/one-unit), then fix forward. Name the test as nextest prints it:

```bash
one-unit test ci-setup::<target> <name> --range <last green sha>..<red sha>
```

If it passes here at every commit, such as a test that only fails on a runner, run it alone in CI, at a commit in that
range:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```

## Next

1. Number of connections and size of a part (`WORKERS`, `PART`), measured on a runner.
2. Jobs in containers: another home, another workspace, and git's `safe.directory`.
