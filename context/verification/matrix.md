# Verifiability matrix

The ways a change to this repository is shown correct. Its shape is owned by `canon:verifiability-matrix`; its scope is
`workspace`. Ids are stable: plans cite them.

## Commands

Run from the repository root, after the [bootstrap](../tooling/development.md).

| Method                        | Command                                          | Proves                                                                                                           |
| ----------------------------- | ------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------- |
| `workspace:unit-test`         | `cargo test -p winter-workspace-core --lib`      | The library's pure rules, and its narrow mechanical adapter checks.                                              |
| `workspace:unit-test-cli`     | `cargo test -p winter-workspace --bins`          | The same for the binary's own modules: interrupt, terminal, HTTP client, trace.                                  |
| `workspace:unit-test-support` | `cargo test -p winter-workspace-test-support`    | The support package: its unit tests in `src/` and its tests in `tests/`.                                         |
| `workspace:component-test`    | `cargo test -p winter-workspace-core --test '*'` | Library behaviour against fixture workspaces, git, and the adapters.                                             |
| `workspace:executable-test`   | `cargo test -p winter-workspace --tests`         | The process contract of the built binary: streams, exit code, environment. It also runs the binary's unit tests. |
| `workspace:architecture`      | `cargo test -p winter-workspace-dev`             | Package set, edges, private publication, inherited metadata, distribution eligibility and static component declaration; library rules, context tree, workflow, aliases, and the clean install probe; the notices and dist commands and the tool bootstrap against stand-in tools and local archives; change note validation and the release cut in scratch repositories; the release tag check and the two workflows that call it; the published release check; the release page edit, its workflow and the instructions it renders; the formula check and its workflow; the package smoke on fixture packages with stand-in tools and its workflow; the distribution configuration against the tool pin and the notices targets; the generated release workflow, its called workflows and the verification handoff; that the maintainer procedure `releasing.md` is reachable, its links resolve, and its commands are the documented ones, which exclude a tag push or any publishing command. |
| `workspace:notes`             | `cargo dev notes check`                          | Structure of the committed change notes and their released changelog sections.                                    |
| `workspace:dist-plan`         | `cargo dev dist check`                           | The generated release workflow matches its inputs; the pinned cargo-dist plans exactly the expected assets, with prereleases published, for the current version and a candidate and a stable version of it; a failed plan check stops its host step. |
| `workspace:dist-build`        | `cargo dev dist build`                           | The host's native archive holds exactly the expected files, and the global assets exist in `target/distrib/`.    |
| `workspace:dist-smoke`        | `cargo dev dist smoke`                           | The host's real package passes the installer's rules and runs natively, with the real tools and both pinned containers. |
| `workspace:slice-gate`        | `cargo dev gate slice`                           | Formatting, lints, and every test but the golden scenarios.                                                      |
| `workspace:full-gate`         | `cargo dev gate full`                            | The slice gate plus every golden scenario.                                                                       |
| `workspace:scenario`          | `cargo scenarios`                                | The binary still does what each recorded scenario pins.                                                          |

[testing.md](../standards/testing.md) says which tier a claim belongs to and how one test file runs alone.

`workspace:architecture` drives the dispatcher on scratch trees. Valid pending and released notes pass unchanged.
Duplicate ids, misplaced files, invalid fields, an empty description, missing or empty upgrade text and absent stable
sections each give the path and rule. The wording of a note is not judged: that is left to its reviewer.
It also drives `notes owed` on scratch git histories: a missing note names the offending commit, an ordinary
`Change-Note: none` exemption passes but cannot excuse a breaking change without a breaking note, and correcting a
released body passes while deleting, moving or reclassifying the note fails.
A cut in a scratch repository files the pending notes under the stable version and writes its changelog section, upgrade
steps first and breaking ones leading. A second cut adds new notes once and keeps the other releases; an empty one
records no user-visible change. The result passes the validator with no new commit or tag. Invalid notes, a prerelease
version and unreadable history are refused with the tree unchanged.
The workflow check requires both the full gate and note validation on pushes and pull requests
with read-only permissions and no publishing credentials, and that only the pull-request job supplies the range.

`workspace:architecture` runs the release tag check, as each of the two release check workflows calls it, on scratch
checkouts with fixture push events and a stand-in `gh` that records its calls. Candidates of the official non-fork and
of a public fork pass, and only that repository's releases are read. The pre-transfer upstream, a private fork, a stable
tag on a fork, a mismatched package URL and a missing or non-boolean repository flag each fail, and no rejected
repository is asked for its releases. A malformed tag, mismatched version, pending or missing notes, existing release,
failed lookup, missing job and live tap job each fail under their own name. No test reaches GitHub or runs the workflows
there.

Stable tags run on tagged scratch git histories with fake release and run records. A version-only promotion of the
highest verified candidate passes, with rc.10 above rc.9. An older candidate's success, or another run's, does not cover
a failure of the latest. Missing, unfinished, failed or mismatched evidence fails, including a fork's success for the
same tag and commit, and so does a failed run lookup. A changed dependency, note, file mode, manifest comment or source
file, and a stale lockfile, each fail.

`workspace:architecture` runs the published release check on scratch checkouts with a stand-in `curl` serving local files
and a stand-in `gh` answering the asset list and the attestations. Complete official and fork releases yield the digest
of each target's archive. A missing, extra or unfinished upload, an incomplete or failed asset lookup, a manifest that
omits an upload, a failed download, a digest that differs in either checksum source or the formula and a formula URL
outside the release each fail under their own name. So does an asset with no attestation, or with one for another
repository, commit, tag, workflow or run on the same bytes. Every failure leaves stdout empty, and every case asserts
that the stand-ins got only reads of the event repository.

`workspace:architecture` runs `scripts/release-install.sh`, the clean install probe, against stand-ins only: a recording
`winter` launcher of each generation (one taking `--offline`, one dispatching `winter workspace`) and a local archive
holding a stand-in `winter-workspace`. Both official installs and fork rehearsals pass; a failed, cached or misreported
install, a wrong home, a write to the ordinary cache, an invalid manifest or a different build with the same version
stops before any launch; a cache miss, wrong help or version, missing context or provider, changed selection, new user
default or warning fails. Every case asserts the launcher saw only the probe's homes, `PATH` and locale, and that the
scratch tree is gone. No test installs a real binary; only the release workflow runs the probe on published packages.

`workspace:architecture` runs the release page edit, as its workflow calls it, against a stand-in `gh` that serves
one release and records every call. The whole edited page is compared for an official candidate, an official stable
release and a fork candidate, so the notes, downloads and attestations are shown unchanged; a second run reads and does
not write. A failed read or write, an unusable answer, a page with neither the hint nor the instructions, and a
repository that may not publish each fail. The rendered shell blocks are then run, as written, with a recording stand-in
`winter` of each generation, whose upstream also has the candidate. A failed install or one that reports another
repository never launches, and a missing rehearsal entry fails with no fetch. No test edits a real release.

`workspace:architecture` runs `scripts/release-formula.sh`, the formula check, against staged archives of the test's own
and a recording stand-in `brew` that, like the real one, checks an archive's digest before unpacking it. A run outside
GitHub Actions, a package already installed, a malformed tag, a formula of another tag, an upstream URL on a fork, a
digest other than any target's staged file, and a missing, repeated or extra download are each refused before Homebrew is
changed. An official and a fork candidate pass through install of the committed fixture, upgrade, help, version,
uninstall and untap in that order, with only the formula's URLs rewritten and Homebrew's caches in the check's own homes.
A failure of any step, a wrong version, and a version cache marker that is removed or joined by another file each fail
under the step's name. The workflow reads the repository only, holds no credentials and runs each target on its native
runner. No test runs Homebrew; only the release workflow does.

`workspace:architecture` reads the generated `release.yml` and the six workflows it calls as YAML: the trigger is a tag
alone, every called job gets exactly its inputs and permissions, every asset is attested before the one command that
creates the release, and the prerelease flag follows the tag. It then evaluates the generated job conditions under a
model of GitHub's skip rules, for a candidate and a stable tag. With no failure every job runs; a failure of any job
before `announce`, the plan check that skips the builds included, leaves `announce` and both later jobs skipped; a
failure of either later job leaves the release and fails the run. The model is this repository's reading of GitHub's
rules: no test runs a workflow, which only a maintainer's tag does.

`workspace:architecture` runs `scripts/release-verify-install.sh`, the install side of `release-verify.yml`, with a
stand-in `curl`, launcher and probe. A launcher that differs from its pin, an archive that differs from the verified
digest, a missing digest and a failed download each stop the target before the launcher or the probe runs. Official and
fork releases reach the probe with the right arguments, and success and failure are both in the run summary. The
workflow test shows that the installs need the digests of the published release check, so its failure skips them.

`workspace:architecture` also runs `scripts/bootstrap-tools.sh` against local archives for both tools: for each, a wrong
digest is rejected before unpacking or running, a pinned digest installs, and a rerun reuses it. The dist commands run
against a stand-in `dist` in a scratch checkout: a drifted release workflow, a host step that accepts a failed plan
check, each plan rule (missing, extra or source asset, auxiliary package, wrong prerelease flag, prereleases not
published) and each archive rule (missing, extra or altered file, symlink, non-executable binary, missing
tool or compiler) rejects its fault, and the checkout is left unchanged. The configuration test pins the cargo-dist
version to the pin, the targets to `about.toml`, the forced `15.0` deployment target, and the signing argument to
x86_64 macOS alone.

`workspace:dist-smoke` runs the package `dist-build` left in `target/distrib/` through the same rules as the release's smoke job: the installer's
limits and entry rules, the checksums, `--help` and `--version` in a cleared environment, and on Linux `readelf` and both pinned
container images. It needs a finished `dist-build`, and on Linux `readelf` and Docker, whose first run pulls the images. The ARM64 Linux and both macOS jobs of
`release-smoke.yml` run on their own runners; here their rules are shown by stand-ins only, as is the driver building on macOS.

`workspace:dist-plan` and `workspace:dist-build` need the bootstrapped tools and are not gate steps. `dist-build` also
needs `musl-gcc` on Linux; where it is absent, run the command in an `ubuntu:24.04` container with `gcc`, `libc6-dev`, `musl-tools`,
`ca-certificates` and `xz-utils` installed, the checkout mounted writable, and the host's Rust toolchain and Cargo home
mounted read-only. The ARM64 Linux and both macOS builds run only on their own hosts; the plan and configuration checks
cover them until `release-smoke.yml`, which the release workflow calls, runs each archive on its own runner.

A check that passes or fails belongs here, as a test or a gate step, so CI runs it. The manual methods below are for
what no test can reach: watching the binary run against real programs and a real terminal.

## Manual testing

`workspace:manual-gates` and `workspace:manual-release-preparation` run in a scratch copy of the checkout, and
`workspace:manual-release-rehearsal` on a public fork. Every other manual method drives the built or packaged binary by
hand in a scratch workspace. The built-binary rule of [AGENTS.md](../../AGENTS.md) decides where it may
run; the setup of `workspace:manual` is the baseline the others build on.

### `workspace:manual`

Run any command of the built binary and look at what it does. Use it to see a change work end to end: the output a
person reads, the files and git state it leaves, how it reads on a real terminal, how it fits with the commands around
it.

**Setup.** In a provisioned feature environment, run `cargo build --workspace --locked` and take the absolute path of
`target/debug/winter-workspace`. Make a fresh directory under the system temporary directory (or the one the session is
given) and check that no directory from it up to `/` holds `.git` or `.winter/config.toml`. Inside it make `workspace/`
and run `<binary> init` there, or write the `.winter/config.toml` the case needs. Remotes are bare repositories made in
the same scratch directory; a URL under `https://fixture.invalid/` is enough where nothing is fetched. Set
`OTEL_SDK_DISABLED=true`.

**Success.** The streams, exit code, and files are what the command's topic (`<binary> context <topic>`) and the change
say they should be. Remove the scratch directory when done.

### `workspace:manual-interrupt`

Interrupt a live run and watch it stop. Use it when changing the SIGINT handler (`crates/cli/src/interrupt.rs`), where a
command defers the interrupt, or how hooks, provision handlers, and provider calls are started. No test sends SIGINT to
the binary.

**Setup.** The scratch workspace of `workspace:manual`, with something that waits: a hook script that traps `INT` and
sleeps, a provision handler that sleeps, or `service logs --follow`. Start the binary so it can take SIGINT (job control
on in a script, or a terminal you press Ctrl-C in), wait until the slow child is running, and send `kill -INT` to the
binary's process alone.

**Success.** The binary ends promptly with exit 1 and `aborted` on stderr, the child saw the signal, and nothing of the
run's process group survives. Started with SIGINT ignored, the binary does not react to it.

### `workspace:manual-dashboard`

Use `dashboard` on a real terminal. Use it when changing the dashboard's session loop, screens, keys, footer, keymap,
plugin sources, grants, the plugin inventory or plugin keys, plugin observers, the terminal handoff of a `terminal`
plugin action (`crates/core/src/dashboard/action.rs`, the program adapter's terminal launch),
`crates/cli/src/terminal.rs`, or the dashboard topic. Its unit tests drive the loop over a scripted terminal; only a
real one shows rendering, raw mode, the foreground group, and the terminal being restored.

**Setup.** The scratch workspace of `workspace:manual`, with two environments and a tmux service so the screens have
something to show. Run the dashboard in a pane of a private tmux server: set `TMUX_TMPDIR` inside the scratch directory,
unset `TMUX`, and start the server with `-L <name> -f /dev/null`. Drive it with `send-keys`, `resize-window`, and
`paste-buffer -p`; observe it with `capture-pane -p`, `#{alternate_on}`, `#{mouse_any_flag}`, and `stty -g` in the pane
before and after. A person can `attach` to that server to click and look. Set `HOME` inside the scratch directory, so
personal plugins and grants come from it. To check a background child, install a personal plugin under that `HOME` whose
`/bin/sh` stand-in appends its session id (`ps -o sid=` of its own pid) and whether `/dev/tty` opens to an evidence file
in the scratch directory, and record the dashboard's own session id (pane pid → `ps -o sid=`) first.

To check a terminal action, give that plugin `terminal` actions whose `/bin/sh` stand-in takes a variant as its argument
and an evidence directory from the environment the pane's shell started with. The stand-in writes to the evidence
directory, in this order: `ps -o pid=,pgid=,sid=,tpgid= -p $$`, `ls -l /proc/$$/fd`, `stty -g`, and fd 3 (`cat <&3`);
then a readiness line to a file; then it reads one line from the terminal and writes it to the evidence directory. The
variants then exit 0, exit 3, stop itself (`kill -STOP $$`), or name a command that does not exist. Give each action a
workspace-scope key no native binding or plugin shares, since a conflict leaves it unbound. Record the pane shell's
`stty -g`, `#{alternate_on}` and `#{cursor_x},#{cursor_y}`, then start the dashboard with stdout redirected to a file,
and record its own pid, pgid, sid and tpgid by `ps`. Fire an action, wait for its readiness line, then `send-keys` a
line and Enter. For the interrupt checks, `send-keys C-c` while the program waits, and, in a separate run, `kill -INT`
the dashboard's pid alone.

**Success.** Each screen and key does what the footer and `context dashboard` say, quitting or Ctrl-C leaves the pane's
terminal modes as they were, and no process of the run remains once the servers are killed. A background child's
evidence shows a session id different from the dashboard's and a failed `/dev/tty` open.

A terminal action's evidence shows, while the program waits:

- its pgid equals its tpgid and differs from the dashboard's pgid, and its sid equals the dashboard's;
- fd 0, 1 and 2 are the terminal, fd 3 holds exactly the request from its first byte, and no other descriptor is open
  but the interpreter's own script descriptor, which links to the script;
- its `stty -g` is the cooked setting the pane shell had before the dashboard started, and the typed line reached it.

When it returns, the dashboard shows the same selection with a full frame at the pane's current size (a `resize-window`
made while the program ran included), keys work, `#{alternate_on}` is 1, `#{mouse_any_flag}` is 0, the redirected stdout
file holds no frame, and a notice names the plugin and action as succeeded. The exit-3, stopped, and missing-command
variants each post a failure notice and a Diagnostics entry and leave the dashboard usable, and the stopped program is
no longer in `ps`. Ctrl+C while the program waits reaches only it: the dashboard stays up and its keys work. `kill -INT`
of the dashboard alone leaves no program, ends the dashboard with exit 130, and leaves the pane's `stty -g`,
`#{alternate_on}`, and cursor as they were before it started.

**Shortcut and migration exercise.** Run it for a change to plugin sources, grants, the inventory, plugin keys or the
topic's plugin text. The stand-ins above gain these, all `/bin/sh`. Each records the request it was sent (on stdin, or
fd 3 for a `terminal` action) and its `TRACEPARENT` to the evidence directory, prints a sentinel string of its own to
stdout and another to stderr, takes a third as an argument, and exits 0 unless said otherwise. It does nothing else. The
run's `PATH` reaches no real editor, terminal emulator, browser or clipboard program.

- Personal plugins under the scratch `HOME`: `o` (worktree and standalone) and `D` (worktree) as `background` actions,
  `T` (worktree) as a `terminal` one, and two `background` copy actions (worktree) declared as `yy` and `yb`, the first
  rebound to `yp` in `[keybindings.bindings]`. One more `background` action exits nonzero.
- One environment with a project's worktree removed (`git worktree remove`), so it is absent there.
- Disabled sources: an ungranted workspace plugin, and a personal and a granted workspace plugin with the same id, each
  with a key of its own.
- Older plugins: a plugin directory holding both `winter-plugin.toml` and a `plugin.py` that would write a marker file
  if imported, a `plugin.py` in a standalone repository, and a `plugin.` binding that names no action.
- A granted workspace plugin in the first workspace, and a second scratch workspace under the same `HOME`.
- Tracing on: unset `OTEL_SDK_DISABLED` and set `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` to a loopback listener that saves
  every request body in the scratch directory.

It succeeds when:

- `o` on a worktree and on a standalone row, `D` on a worktree and `T` on a worktree each record the focused worktree's
  or repository's path, `D` with every present worktree of the environment. `o` on an absent worktree starts nothing.
- `y` shows its continuations in the footer, and `yp` records the focused worktree's path. The notice names the action
  as succeeded without the path, and the focus does not move.
- The inventory lists each disabled source with its path and reason, and its key starts nothing. It lists each older
  `plugin.py` and the unresolved binding with `winter-workspace context dashboard` as the guide. The marker file never
  appears, and the mixed directory's declared actions still run.
- The saved bodies hold `dashboard plugin action` spans and, as raw bytes, the trace id of a stand-in's recorded
  `TRACEPARENT`. None holds a sentinel.
- The failing stand-in posts a failure notice and a Diagnostics entry with no sentinel, path or command in either, and
  the dashboard stays usable.
- The workspace plugin's key runs in the first workspace. In the second, the personal `o` works unchanged and the first
  workspace's plugins are absent.
- `q` ends the dashboard with exit 0, the pane's modes are as before, and no process of the run remains.

**Linked observation exercise.** Run this for changes to observers, linked actions, or their topic. In the scratch
workspace create one environment with two present project worktrees. Install a personal `gitlab` plugin as in the
dashboard topic, with both environment and worktree observer scopes and a worktree `m` action requiring `mr`. Its local
observer reads the request and returns one result for each ref: a header span, and styled `!482` and `!517` worktree
spans with distinct synthetic identifier targets. Give one span a long suffix for clipping. A second personal plugin
observer exits nonzero. Neither stand-in contacts a network; the action appends only the target identifier to an evidence
file, never opens a URL. Keep the evidence file outside the worktrees, in the scratch directory.

Capture the overview header and both styled cells, including the failing peer's mark, then open environment detail and
capture its header, Contributions column and full selected text. Capture a narrow frame showing the ellipsis. Press `m`
on a fully visible observation and check that the matching identifier alone is appended; on a clipped observation it
must not append until its full text is visible in detail. Return to the overview, select an unclipped worktree cell,
and press `m` to confirm its identifier is appended. Temporarily make the scratch `.winter/state.toml` invalid, press
`r` on the overview, and wait for its failed-refresh notice or stale indication. Press `m` and check the old target
is not appended. Restore the state, press `r`, wait for the fresh observation to appear in full, and check `m` appends
its identifier again. Navigate while observers run, quit, and compare terminal modes and
alternate-screen state with the pre-launch values. Capture styled frames with `capture-pane -e` as well as plain text.

### `workspace:manual-tmux`

Run services under a real tmux server. Use it when changing the tmux provider, the capture writer (`log_writer.rs`), or
the service-orchestration topic. No test starts a real tmux.

**Setup.** The scratch workspace of `workspace:manual`, configured with the tmux provider and a couple of services whose
commands print a line a second. Keep the run's tmux server private: `TMUX_TMPDIR` inside the scratch directory and
`TMUX` unset in every shell. A service launch line calls the installed `winter env <scope> --resolve`; put a stand-in
`winter` that prints a fixed `export` first on the run's `PATH` so neither the installed tool nor a real workspace is
reached. A `~/.tmux.conf` that sets `base-index` changes the pane targets.

**Success.** `service up`, `status`, `logs` (with and without `--follow`), `restart`, and `down` behave as `context
guide/service-orchestration` describes: the session and its panes exist, logs are captured and rotate on restart, and
the run leaves no tmux server or process behind.

### `workspace:manual-process-compose`

Run services under a real process-compose daemon. Use it when changing the process-compose provider or its part of the
service-orchestration topic. No test starts a real process-compose.

**Setup.** The scratch workspace of `workspace:manual`, configured for process-compose, with services that depend on one
another. Give the run a `PATH` of a scratch `bin/` (a link to the host's `process-compose`, and the stand-in `winter` of
`workspace:manual-tmux`) plus the base system, and point `TMPDIR` and `XDG_RUNTIME_DIR` inside the scratch directory.
Keep the scratch path short: the daemon's socket path must fit in 107 bytes.

**Success.** Services start in dependency order, a second `up` updates the running daemon, `restart` and `logs --follow`
behave as the topic says, a killed daemon is recovered on the next command, and no daemon or service process remains
after `down`.

### `workspace:manual-dist`

Use the packaged executable by hand. Use it when changing what the release archive holds or how `cargo dev dist build`
checks it. `workspace:dist-smoke` runs the packaged binary under its own checks; this method is the by-hand look.

**Setup.** Run `cargo dev dist build`, then extract the archive from `target/distrib/` into the scratch workspace of `workspace:manual`.
Run the extracted binary by its path from there, never installed and never on `PATH`.

**Success.** `winter-workspace --version` prints the package version, `--help` lists `context`, and `context --json`
returns the root topic; the extracted tree holds no provider or context files. Remove the scratch directory when done.
On the host, `cargo dev dist smoke` passes.

In a scratch copy of the built `target/distrib`, run `cargo dev release smoke <copy> <target> <tag>` for one fault at a
time, restoring between cases: tag `v9.9.9` fails `run`; an altered sidecar digest fails `checksum`; `sha256.sum`
without the host's line, then no `sha256.sum`, fail before any run; the archive repacked with the dynamically linked
`target/debug/winter-workspace` and both checksums recomputed fails `linux` under the real `readelf`; another release
target fails `input`. Afterwards no temporary directory or container of the run remains.

### `workspace:manual-gates`

Inject failures into a checkout that has no release tools and watch the gates report them. Use it when changing the
gates, the driver, the workflow, or the tool bootstrap, to show the ordinary gates still stand on the pinned toolchain
alone.

**Setup.** A scratch copy of the checkout in a fresh directory under the system temporary directory, made with `git
worktree add --detach` or a copy without `target/` and `.tools/`, so no `cargo-about` is present. Inject one failure per
step the gate runs: a misformatted line, a Clippy warning, and a failing `#[test]` in any package.

**Success.** `cargo dev gate slice` in the copy runs every step, prints `gate slice: failed: fmt, clippy, test` last on
stderr and exits 1, and no output names `cargo-about` or `.tools`. With the injected failures removed it prints `gate
slice: ok`.

In the same copy, `cargo dev dist check` fails and points to `./scripts/bootstrap-tools.sh`; after the bootstrap it
passes; with one pinned digest altered the bootstrap refuses and installs nothing for that tool. Git status shows only
the injected edits.

Also exercise each fault separately in the scratch copy. Restore the source between cases. A mis-indented line,
an unused binding, `let _x = 1u8.clone();` and a unit test with `assert_eq!(std::process::id(), 0);` each yield
exit 1 from `cargo dev gate slice`, naming only `fmt`, `clippy`, `clippy` and `test` respectively. An empty
`scenarios/x-y/z/` makes `cargo scenarios` exit 1 naming the directory and `cargo dev gate full` exit 1 naming
`scenarios`; the slice gate still passes. Later steps run after failures. Git status shows only the injected edit
(nothing for the empty directory). Remove the copy when done.

### `workspace:manual-release-preparation`

Follow [releasing.md](../tooling/releasing.md) by hand and watch each stop case end before a tag. Use it when changing the
release procedure, the release checks it names, or the version and note rules it relies on.

**Setup.** A scratch copy of the checkout in a fresh directory under the system temporary directory, cloned from the
committed revision, with no git remote so nothing can be pushed, and the release tools bootstrapped. `gh` is logged in,
for reading only.

**Success.**

1. After a committed pending breaking note, the procedure reaches a candidate: `cargo dev notes check`, the cut,
   `cargo dev gate full` and `cargo dev dist check` pass.
2. The new changelog section opens with the upgrade steps and links to the Installation section of the README.
3. Each stop case ends before a tag. With prerelease publishing disabled, the workflow regenerated and the gate passing,
   `cargo dev dist check` fails and names `publish_prereleases`. For the unpushed scratch commit the lookup finds no run.
   Neither the successful run of its parent nor the same SHA asked of another repository is accepted. A saved answer with
   `dist` changed to `skipped`, then to `failure`, is not accepted either.
4. From `releasing.md` alone, the reader names the recovery for a failure before `announce` and for one after it, for a
   candidate and for a stable release.
5. The copy still has no tag and no remote. Remove it.

Disabling prerelease publishing takes two edits in the copy: the setting, and the expected value in the driver's own
test, which pins `publish-prereleases = true`. Keep the pinned assertion in the repository.

### `workspace:manual-release-rehearsal`

Publish a real candidate on a fork and install it as a user would. Use it before the first official release, and when
changing the release workflow or what it calls in a way its stand-in tests cannot show.

**Setup.** A public fork with Actions enabled, under an owner that is not to receive the official repository: GitHub
refuses a transfer to an account that holds a fork of it. Prepare the candidate in a scratch clone whose only remote is
that fork, following [releasing.md](../tooling/releasing.md#prepare-a-fork). The maintainer pushes the tag. Nothing made
for the fork, its tag included, reaches the official repository. For the install, make a disposable project with its own
`HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` in a fresh directory under the system temporary directory, and use the
launcher that `dev-tools.env` pins.

**Success.**

1. Before the tag, the `dist` job of every `check.yml` push run in the fork succeeded at the commit the tag peels to.
2. The fork alone has the release, as a prerelease. In its run, every native smoke job and every Homebrew job, which
   installs, upgrades, runs and uninstalls, passed before `announce`. `release-verify` then passed, so the downloads,
   formula links and attestations belong to that fork, tag and run.
3. The release page names the fork and the exact version. The run summary has one record per target with the verified
   archive digest, the launcher, and matching direct and routed results, context and provider checks included.
4. The page's instructions, followed as written in the disposable project, install from the fork and run the candidate.
   The ordinary cache and the selections there are unchanged.
5. With the fork's cache entry removed from the disposable homes, the documented run fails and fetches nothing.
6. The release URL and the results are kept in the summary of the tagged run.

## Tools

| Tool             | Use                                                                                                             |
| ---------------- | --------------------------------------------------------------------------------------------------------------- |
| `tool:format`    | `cargo dev fmt`; [development.md](../tooling/development.md#formatting) owns it.                                |
| `tool:keep-tree` | `WINTER_TEST_KEEP=1` on any test command — keeps the isolated tree and prints its path.                         |
| `tool:bless`     | `cargo dev bless` — records a scenario from the built binary; [scenarios.md](./scenarios.md) says when and how. |
