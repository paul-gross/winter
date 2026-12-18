# Structure

The repository is one Cargo workspace of four packages: a library that does all the work, a thin binary that binds it to
a process, a test-support package, and a development driver. This document says where code belongs and which lines it
must not cross. The binary's own internals are in [binary.md](./binary.md); how a step reads the workspace's extensions
is in [extensions.md](./extensions.md).

## Packages and edges

| Package                         | Directory              | Role                                                                              |
| ------------------------------- | ---------------------- | --------------------------------------------------------------------------------- |
| `winter-workspace`              | `crates/cli/`          | The binary and composition root: binds streams, environment, and exit.            |
| `winter-workspace-core`         | `crates/core/`         | The library: parsing, commands, domain, adapters. Returns values.                 |
| `winter-workspace-test-support` | `crates/test-support/` | Isolated trees, fixtures, the process runner, the trace collector, scenarios.     |
| `winter-workspace-dev`          | `crates/dev/`          | The development driver: gates, formatting, architecture rules, change notes, notices, release asset plan and build checks, package smoke, scenario recorder. |

The allowed edges between them:

- the binary depends on the library;
- the binary and the library dev-depend on test-support;
- the driver depends on test-support.

Nothing else. No package is published to a registry; only the CLI is distributable. No workspace package build-depends on another, and the
workspace has exactly these four members. The rules live in `crates/dev/src/architecture.rs` and
`crates/dev/tests/architecture.rs` applies them to the checkout; [the verifiability matrix](../verification/matrix.md)
names the command that runs them.

Every command and every domain module lives in the one library. A new domain is a module, not a package: module
boundaries inside the library are the unit of structure.

## Dependencies

A dependency is declared in the manifest of the package whose source uses it, and only while a source uses it. Versions
resolve through the committed `Cargo.lock`; the toolchain is pinned in `rust-toolchain.toml`. The manifests are the
inventory of what is used.

A crate that reaches the operating system is named only in the module that adapts it. In the library that is the file
and program ports; [rust.md](../standards/rust.md) owns the exact allow-list. In the binary, [binary.md](./binary.md)
owns which source adapts what. The library draws through ratatui's types over its own `Terminal` port and never opens a
terminal.

`default-members` is the binary and the library, so a bare `cargo build` builds the product alone. No check relies on
that default; every check names the workspace or a package. Where a built binary may run is the standing rule of
[AGENTS.md](../../AGENTS.md).

## The library and the binary

The library returns values. Its one entry is `run`, which takes an `Invocation` and returns a `Termination`.

- The `Invocation` carries everything the process would otherwise supply: arguments, working directory, an environment
  snapshot, the stream handles and whether each is a terminal, whether a controlling terminal exists, the shared
  `Interrupts`, the tracer, the binary-owned HTTP and terminal ports, the local UTC offset, and `Homes` for `~`
  expansion. The library reads no environment variable and no password database of its own.
- `run` parses, dispatches, and writes results to stdout and log records to stderr. It never writes the final diagnostic
  and never exits.
- The `Termination` answers the exit code and the diagnostic the binary writes for it.

That is what lets a test call `run` with in-memory handles and injected ports and observe everything a command does.
[rust.md](../standards/rust.md) lists what a library source may not name.

`crates/core/src/lib.rs` is a facade: modules are private and the public surface is the named re-exports it lists. A
private module whose entries component tests call directly (`hooks`, `checks`, `graph`, the service interface) is
re-exported by name, sometimes under a qualified name such as `HookPhase` or `DeclaredService`; the module itself stays
private. The other two libraries have the same shape: `crates/test-support/src/lib.rs` re-exports what tests use, and
`crates/dev/src/main.rs` only calls `main_with` with the process arguments, environment lookup, and repository root, so
the driver is tested through its library. Its `step.rs` alone runs processes, with their deadline and interrupts;
`dist.rs` and `notices.rs` build their release-tool steps on it, and share the rule that tells the pinned installed tool
from a stale one. `smoke.rs` beside them judges a staged package by the installer's rules and runs it through the same
runner with its output captured; it reads the archive with the installer's own reader crates, and takes the target, archive
name, member and checksum rules from `dist.rs` and the declaration rule from the architecture module.

A module declared ahead of the change that fills it is an empty file; [rust.md](../standards/rust.md) owns how module
files are spelled.

## Ports

A command receives a `Context`, built by `run` from the invocation, and reaches the outside only through it. A domain
module takes the port it needs and never names the system behind it.

- **Files.** `ReadFiles` for reads and listings; `WriteFiles` for every mutation; `ScratchFiles` for a private copy or
  free path under a temporary directory, gone with its handle; `LogFiles` for the capture writer alone.
- **Programs.** `RunPrograms` starts every child process.
- **Provider host.** `ProviderHost` gives providers runtime files, process observations, signals, clocks, and HTTP.
- **Tracer.** `CommandTracer` opens operation spans under the command span the binary holds.
- **Terminal and panics.** `OpenTerminal` and `HoldPanics` are implemented by the binary.

`ReadFiles`, `WriteFiles`, `RunPrograms`, `CommandTracer`, `ProviderHost`, `ServiceProvider`, and `LogSink` are `Sync`
so scoped workers may share them. That grants no permission to start a thread; see [Concurrency](#concurrency).

### The file port

A write that read-modify-writes one file does so under a lock and replaces the file through a temporary file beside it.
Entry removal follows ancestor directories but removes a symbolic link itself, dangling or not, and never follows links
inside the removed tree; a missing entry succeeds. Removal grants neither confinement nor rollback, so a caller that
must stay inside a tree checks the candidate itself before removing it. Symbolic-link creation never replaces, and a
rename can be asked to land only on a free name or to exchange two entries atomically.

### The program port

The port runs git, `/bin/sh -c`, the `winter-workspace` CLI of a nested workspace (looked up in the child's `PATH`), or
an argument vector. A call chooses its child's process group, a timeout, environment removals then overlays (for that
call alone), and stdin. `run` and `stream_until` may carry `interrupts`, deferring the interrupt for their duration;
`stream` takes neither.

Every child's environment is built from the invocation's snapshot, never inherited from the process: the binary removes
tracing variables from the process environment, and an inherited one would differ in every traced run. The snapshot is
passed without `WINTER_LAUNCH_TIME` and with the default SSH command when none is set. Git alone gets the C locale.

Inheriting process stdin is a separate permission: the call must ask for it and the process boundary must have granted
it. Only `main.rs` grants it; an in-memory invocation never does, and a denied request gets null input. A domain module
never reaches process stdin itself. `run_input` supplies caller-owned bytes through a pipe instead, optionally holding
the final input until the child acknowledges the first part — the reset adapter uses this to check locked refs between
`git update-ref --stdin` preparing a transaction and committing it.

`exchange` hands one request to a literal argument vector, in a declared working directory with the invocation's
environment, and answers a typed outcome: success, refusal, launch error, deadline, cancellation, excess stdout,
incomplete input, or a nonzero exit. The child leads a new session with no controlling terminal; a failed `setsid`
fails the spawn. Stdin is the request pipe, closed once written; both outputs drain while it is written, stdout kept
up to a cap and stderr only counted. Once the child ends or is stopped, its group gets SIGTERM, SIGKILL after the
grace, and the leader is reaped; pipes held outside the group are not waited for. The dashboard's ordinary calls stay
behind `NonInteractive`, which passes an exchange through unchanged.

`terminal` runs a literal argument vector on the controlling terminal, for a dashboard action that needs the user. The
binary prepares and lends the descriptors (the terminal as stdio and the request as a read-only descriptor 3) and a
claim that makes the child's group the terminal's foreground; the port maps them to descriptors 0 through 3, and
nothing else of the dashboard's reaches the child. The child leads a new group in the dashboard's session, and the claim
runs in it after it leads that group and before it executes, so the plugin never runs outside the foreground; a failed
claim fails the spawn and answers a launch error. There is no deadline. The wait sees exit, signal and stop, and polls
the session's `Interrupts` at least every 50 ms: an interrupt pending before the start starts nothing, and one noted
during the wait, like a stop, sends the group SIGTERM, then SIGKILL after the grace, and the leader is reaped. An
interrupt answers cancelled and a stop a signal exit, both through the exchange's typed outcome. This is the one
dashboard call that is not behind `NonInteractive`'s null stdin, and `NonInteractive` passes it through unchanged.
Taking the foreground and restoring the terminal are the binary's; [rust.md](../standards/rust.md) holds the rule that
the binary starts no child and the library never transfers the foreground.

Streaming uses one shared pipe for stdout and stderr, preserving write order, and enforces the deadline without a reader
thread; EOF alone is not child exit.

### Git calls on one repository

Removals that a repository answer permits — prune's scan and removal, every git call of environment destroy, git's clean
— run through `git::OwnRepository`, which drops inherited variables that locate a repository, so the answer and the
removal both come from the repository at the path asked about.

### The provider host

`run_with` builds one OS host per invocation, given the working directory and executable, and every provider call shares
it. Its file half belongs in `files.rs` and its system half (`access(2)`, uid, `kill(2)`, clocks, sleep) in
`programs.rs`; both are mechanical adapters with no provider policy. Adding a host method updates every implementation,
`MemoryHost` included. HTTP is delegated unchanged to the binary's adapter; see [binary.md](./binary.md).

## Concurrency

Only these may start threads, and only scoped ones joined before the starting call returns, on failure as on success:

- `fan_out.rs`, the bounded per-repository task runner;
- `bootstrap.rs`, for reconciliation;
- the dashboard, whose workers are all joined before `dashboard::run` returns;
- `services/`, for status cells, log following, and a provider's own follow readers.

No library worker outlives its caller. Only the binary's `trace-export`, `trace-flush`, and `http-client-init` threads
may, under the rules in [binary.md](./binary.md).

Reconciliation runs at most four repositories at once. Workers send events over a bounded channel; the calling thread
alone delivers them to the sink, in arrival order, so each repository's events stay ordered. A sink error stops
admission and output and disconnects the receiver before joining, releasing blocked senders; active workers finish and
the original ending is returned. An environment's worktrees run on the same scheduler, lent by `bootstrap` to
`env_create`. Reconciliation does not defer SIGINT.

The dashboard's one-shot children, which are plugin actions and observer read chunks, run at most four at once: three
read slots shared by every read series, and one slot held for a deliberate action, so saturated reads never keep an
action from starting. A read series has at most one chunk in flight and the rest wait first come, first served; a newer
series replaces only its own key's pending and in-flight chunks, while a continuation appends behind its series without
superseding it. A series can also be revoked with no replacement, as when a refresh starts or its screen is hidden or
closed. A slot is held until its worker is reaped, not until its child exits. Quit cancels every one-shot group and the
dashboard joins every worker before `dashboard::run` returns; a chunk still waiting never starts. The admission policy
is pure data in `dashboard/work/oneshot.rs`; `Work` owns the threads.

A terminal action's worker holds the action slot but never lends the terminal: it validates under the action's root,
hands the ready launch to the event loop, and waits for the loop's report. The loop alone lends the terminal, runs the
child through the program port with the session's interrupts, on the loop's own thread, so the loop is suspended
for the child's life while the worker holds the action slot; it takes the terminal back, clears the
held keys and the drawn frame, and replies. The worker's wait ends on that reply, on the loop dropping the launch, or
on the dashboard's stop, so it never blocks the join; the loop launches nothing once it is quitting. A terminal that
cannot be taken back ends the session with the terminal's error.

Service status runs at most eight cells at once; log following has one worker per routed provider. A worker never shares
a diagnostics handle: each off-thread provider call gets buffered `Diagnostics`, which status replays whole in cell
order and log following sends line by line through its bounded queue for the calling thread to write. How a worker
writes diagnostics is in [rust.md](../standards/rust.md).

## Module map

The library's modules group into these areas. A change belongs in the area that owns its concept; the module's own doc
comment says what it holds.

- **Invocation and output** — `process`, `context`, `termination`, `trace` (settings), `logging`, `diagnostics`,
  `output`, `confirm`, `log_writer`.
- **Command tree** — `registry`, `groups`, `parse`, `arguments`, `commands/`, the build script (`crates/core/build.rs`,
  `build/`), and the compiled `topics`.
- **Ports** — `files`, `programs`, `ports`, `services/host`.
- **Configuration and state** — `workspace_root`, `workspace_files`, `config_*`, `repository_catalog`, `state_registry`,
  `env_index`, `index_lookup`, `drift`.
- **Git and repositories** — `git`, `targets`, `pattern_match`, `ref_tokens`, `load_select`, `fan_out`, `integration`,
  `refresh`, `merge`, `push`, `tracking`, `diff`, `status`, `history/`, `restack/`, `locations`, `fingerprint`, `pins/`.
- **Environments** — `env_name`, `environments`, `env_selection`, `env_create/`, `env_destroy`, `env_list`,
  `env_reset/`, `env_show`, `scope_env/`, `nested/`.
- **Reconciliation and projection** — `bootstrap/`, `init_events`, `extensions/`, `harness/`, `agent_models/`,
  `agent_cells`, `agents_md`, `workspace_exclude`, `managed_block`, `prune`, `hooks`, `scripts`.
- **Services and provisioning** — `services/` (the interface, dispatch, and the docker, process-compose, and tmux
  providers) and `provision/`.
- **Checks** — `checks/`, `doctor/`, `lint/`, `graph`.
- **Dashboard** — `dashboard/`.

A few modules are the single owner of a concern, and a change must route through them rather than add a second:

- `extensions::adopts` — whether a step takes a contribution from an extension ([extensions.md](./extensions.md)).
- `confirm` — every question the user answers on stdin.
- `dashboard/text.rs`'s `safe` — the sanitizer for repository, child-process, and failure text placed in a cell.
- `managed_block` — the text of a managed block, as pure functions.
- `init_events` — the event vocabulary of reconciliation and projection, pure data.

Pure modules stay pure: `env_index`, `ref_tokens`, `managed_block`, `init_events`, `nested/state` read and start
nothing. `topics.rs` and the `context` command read no file and no environment, which the architecture test enforces.

A command file holds its arguments, one call into a domain entry, and the mapping of its outcome; the architecture test
refuses the names of ports and lower modules in it.

## Services

The service interface stays inside `services/`; command files call domain entries, never a provider or the host. A
provider lives in its own module and is named nowhere outside it except by its crate-root re-export. It reads
configuration through `ReadFiles`, starts backend programs through `RunPrograms`, and takes everything else — runtime
files, process observations, signals, clocks, HTTP — through `ProviderHost`.

Each provider owns how it observes state read-only, without loading a workload or writing provider state; `env show`
collects those observations through `services::runtime`, and an unavailable observation is distinct from a stopped
service.

Caller tests inject `RecordingProvider` from `services/testing.rs`. Backend tests inject `MemoryHost` and a scripted
`RunPrograms` and drive the backend through `ServiceProvider`, with files, processes, signals, HTTP replies, and time
all scripted. Real-clock checks are limited to the OS host itself. Which fixture and clock a test plan picks, and the
OS-host exception for live children, are owned by [testing.md](../standards/testing.md).

Lifecycle hooks are dispatched from the private `hooks` module, which takes injected ports and constructs nothing. Each
lifecycle step calls it: reconciliation for the workspace hook, `env_create` for `on_env_init` after an environment's
worktrees, and `env_destroy` for `on_env_destroy` after services stop and before worktrees are removed.

## Reconciliation

`bootstrap::reconcile` owns configuration loading, target eligibility, scheduling, and persistence coordination; the
command adapter owns none of it. It uses `bootstrap::checkout` for repository steps, `workspace_exclude` for managed
blocks and finalization, `hooks` for each adopted extension's `on_workspace_reconcile`, and `agents_md::refresh` for the
safety block after the hooks. Ordinary failures accumulate without suppressing later work, and finalization runs even
when the standalone target is skipped. `RunEnd` distinguishes completion from a run the sink stopped.

Skill projection spans three modules: `bootstrap` coordinates, `harness::skills` installs through injected file ports,
and `init_events` holds the events both use. The dependency runs bootstrap → harness, never the reverse, and harness
imports `init_events` directly rather than through bootstrap.

Workspace skills are projected after the project fan-out, even after a project failure, and before the workspace-skills
exclude step. Bootstrap owns that exclude block, target completion, and `WorkspaceSkillsInstalled`, published after a
successful (including unchanged) exclude step; harness owns the OpenCode source count and suppresses installer `Skill*`
events. A projection failure fails the projects target and skips writing the block, without removing an existing block
or stopping later targets. Workspace-name preflight precedes every projection effect. Pruning a copy renames it to a
private staging name before removing it, so a competing publisher cannot move a half-removed tree into a live
destination, and a staged copy whose skill file vanished fails rather than publishing an incomplete tree.

`prune::survey` only reads; `prune::prune` owns removals, their order, and refreshing the exclude blocks after them,
sharing with reconciliation the decision of which extensions get a block and how the refresh is reported. Because
`WriteFiles::remove` grants no confinement, `prune::remove` rechecks each candidate's place and retention first.

Component tests and the `setup` and `env-create` golden scenarios cover reconciliation; to watch a run end to end,
including an interrupted one, use `workspace:manual` and `workspace:manual-interrupt` in
[the verifiability matrix](../verification/matrix.md).

## Environment reset

`env_reset` resets an environment's worktrees to local remote-tracking main refs, separately from the root `reset` in
`history/reset.rs`. It keeps publication evidence in the per-worktree plan and verifies target blobs locally before the
first mutation. Checkout goes through a private `HEAD` from `ScratchFiles` with the real worktree and index, so the
worktree keeps ownership of its branch; the Git adapter checks ownership, expected tips, and the publication ref in the
transaction that moves the branch. A failed ref update can leave the index and files ahead of the branch, so it reports
the stage that failed.
