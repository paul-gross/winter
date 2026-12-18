# Testing

The rules a test is held to: which tier it belongs to, which fixtures and clock it uses, and what it never does. What
the support package gives a test is in [test-support.md](../architecture/test-support.md); the command that runs each
tier is in [the verifiability matrix](../verification/matrix.md). Before planning a test's scaffolding, read
[structure.md](../architecture/structure.md) for the modules and ports it will be handed.

## Tiers

| Tier       | Lives in                         | Starts a process                      | Proves                                                                  |
| ---------- | -------------------------------- | ------------------------------------- | ----------------------------------------------------------------------- |
| Unit       | `#[cfg(test)]` beside the code   | No, except as below                   | A pure rule, or a bounded mechanical adapter check                      |
| Component  | `crates/core/tests/<subject>.rs` | Git, and the contained fixtures below | A behaviour of the library, program adapter, or OS host, run in process |
| Executable | `crates/cli/tests/<subject>.rs`  | The built binary                      | The process-level contract: streams, exit code, environment             |

Choose the lowest tier that can make the claim. Each test file is named for its subject and is its own test target, so
one file runs alone with `--test <subject>`. A test file for a command is named after its command path,
`<group>_<command>[_<aspect>].rs`, as `env_destroy_command.rs`, `repo_add.rs`, and `service_up.rs` are, which mirrors
the command-path naming of [scenarios.md](../verification/scenarios.md).

`crates/cli/tests/scenarios.rs` is the golden-scenario target, not a tier to add tests to; see
[scenarios.md](../verification/scenarios.md).

### Unit tests

A unit test takes no file, git, or process input and uses nothing from the support package, except:

- Tests of the file port and of the binary's descriptor preparation touch the file system only inside a `TempTree` of
  their own, and leave the test process's standard descriptors alone.
- A test whose subject ends its own process or changes its own environment, such as the SIGINT handler, runs it in a
  child fixture as in [Tests that must fail](#tests-that-must-fail).
- Mechanical OS-host checks in `programs.rs` may read real clocks: that monotonic time does not decrease, that `sleep(10
  ms)` advances it at least 10 ms, and that `os` matches `std::env::consts::OS`. No other unit test reads real time.
- Real-client tests of `crates/cli/src/http.rs` follow the [HTTP adapter exception](#http-adapter-exception).

### Component tests

A component test of a command runs the library in process through the `InProcess` scaffold,
`crates/core/tests/support/in_process.rs`, and asserts on the returned `Termination` and what was written, using the
assertions on `Ended`. A test file never builds an `Invocation` itself; one that needs its own stdout, such as one that
fails, hands it to `run_with_stdout`. Behaviour over files or git gets a fixture workspace from `TempTree`, `Git`, and
`WorkspaceBuilder`.

When the library starts git or any other program, it does so through its own program port, and the test hands
`InProcess` the tree's whole pinned environment with `InProcess::pinned`. Left with an empty environment, the port would
search the host's fallback directories and git would read the host's configuration. The program found is the host's on
the pinned `PATH`, or a stand-in the test wrote to the tree's `bin/` that records its calls under `calls/`. A test of an
external tool such as `docker` or `process-compose` writes a `/bin/sh` stand-in for it before any run, and may set
`PATH` to the tree's `bin/` alone so the host's copy is never found; `crates/core/tests/service_docker.rs` is the
exemplar.

A test may instead call an entry re-exported from `lib.rs` directly, when no command reaches it yet, or when the claim
needs what a command cannot give: typed values a command only renders, a recording tracer, or a fixture its arguments
cannot set up, such as an unreadable file or a failing fake `RunPrograms`.

A helper more than one component test file needs has one owner: the support package for one that reads or builds a tree,
and a scaffold under `crates/core/tests/support/`, declared by `#[path]`, for anything else. No test file holds a copy.

### Real scripts

A component test of something that runs scripts — hooks, probes, lint scripts, provision handlers, lookup commands — may
write real scripts with `TempTree::executable` and run them through `OsPrograms`, given a snapshot of
`PinnedEnv::variables` and closed stdin (`OsPrograms::new` with `false`), or through a command under
`InProcess::pinned`.

- Scripts, their working directories, and every file they reach stay inside the tree. They use only `/bin/sh` and base
  utilities on the pinned `PATH`.
- A script that might not end runs in a contained case: the test starts an ignored twin of itself through bounded
  `invoke`, as in [Tests that must fail](#tests-that-must-fail). The scaffold `crates/core/tests/support/contained.rs`
  owns that child and its `case!` macro. Script descendants stay in the runner's owned process group, which is killed
  and reaped on failure as on success.
- The bound belongs to the test harness. Product hooks, probes, and lint scripts have no deadline.
- An interrupt is noted in an `Interrupts` of the test's own; no signal is raised.

This grants no general host inspection, domain clock access, or signal privilege.

### Program-adapter and OS-host tests

A direct test of the program adapter calls `OsPrograms` with its tree's pinned snapshot and may run `/bin/sh` with a
script it supplies and base utilities on the pinned `PATH`, solely to exercise the adapter. Its working directory,
files, and children stay in its tree.

- A test of `Program::Workspace` or `Program::Argv` may give a call an overlay `PATH` of directories in its own tree, or
  reach a stand-in by a path relative to the call's `cwd`.
- A process-group test may run `setsid` from the pinned `PATH`.
- Stdin inheritance is tested only in a guarded child fixture started through `invoke`, with stdin bytes the parent
  supplies. The test process never passes the developer's stdin to a child.
- A streaming-timeout test runs in a guarded child fixture so the runner's group cleanup contains a descendant the
  adapter fails to kill, and witnesses its child's lifetime with a FIFO: readiness first, then EOF within a bounded
  deadline after streaming expires. The child waits for termination, not a fixed sleep.

A direct test of the OS host calls the adapter re-exported by `lib.rs`, with files and locks in its tree. Live-child
observation and signalling follow the [OS-host/program-port exception](#os-hostprogram-port-exception).

### Executable tests

An executable test starts the binary Cargo built, `env!("CARGO_BIN_EXE_winter-workspace")`, through `invoke`. It is for
a claim about the process, not the library. Only this tier gives the binary a stdout that cannot be written, through
`invoke_with_stdout`; `crates/cli/tests/closed_stdout.rs` is the exemplar.

## Fixtures and clocks

Choose the fixture by the claim, not by the provider that happens to call it.

| Claim                                                         | Fixture and clock                                                                                      |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Provider or domain decisions, including retries and readiness | A scripted host, advanced through its scripted time                                                    |
| Mechanical OS-host clock or sleep behaviour                   | The `programs.rs` unit-check exception                                                                 |
| A completed child's output or exit, or a contained fixture    | Bounded `invoke`                                                                                       |
| OS-host observation or signalling of a live child             | A local owned-child fixture under the [OS-host/program-port exception](#os-hostprogram-port-exception) |

A test of a time bound holds its peer until the subject has ended and never waits out a stall of fixed length: it stops
its `Collector` only after the child ends, so a subject that waits on its peer fails at `invoke`'s deadline rather than
ending by itself.

Real sleeps and clocks never decide provider or domain outcomes. Real deadlines may bound fixture readiness and cleanup,
but they are not the clock of the behaviour under test; the owned-child tests in `crates/core/tests/provider_host.rs`
show the distinction. A host-test plan states both boundaries — which fixture gives it a live child, and which clock
each claim uses — so they can be reviewed.

## HTTP adapter exception

Real-client tests sit beside `crates/cli/src/http.rs`, a unit-tier exception to the socket and process-environment
prohibitions. Provider and domain tests stay socket-free and script their host. A test plan names this exception and its
fixtures; an unspecified local HTTP server is not confinement. Any new socket or environment exception is documented
here before a test uses it.

- Files live in a `TempTree`, HTTP replies come from a `Collector`, and refused connections from a held
  `RefusedEndpoint`. The only other socket is the redirecting listener in
  [What a test never does](#what-a-test-never-does).
- The real client is built and called only in an ignored, guarded child of the test's own executable, started through
  `invoke` under the tree's pinned environment. The parent may read its own executable's path and never mutates its own
  environment; the child may read its pinned environment.
- The parent writes the compiled-in `crates/cli/tests/data/trust-root.pem` into its tree and sets the child's
  `SSL_CERT_FILE` to it, with no `SSL_CERT_DIR`. A proxy-isolation fixture gets `HTTP_PROXY` naming a held
  `RefusedEndpoint`, while the call gets its explicit `Proxies`.
- Initializer deadline tests may read the monotonic clock and wait on bounded channels. Hold initialization until the
  call has timed out rather than releasing it after a fixed sleep; repeated probes while held must not start more
  initializers. Release it before checking recovery with a fresh proxy snapshot, and assert no late request reached the
  owned endpoints. A socket-free initializer with a drop notification may test eventual cleanup; release its hold on
  failure too, and bound the wait.

## Tests that trace

A test that wants the binary to trace switches tracing on as
[test-support.md](../architecture/test-support.md#tracing-in-a-tree) lists.

- The certificate file it names is the compiled-in `crates/cli/tests/data/trust-root.pem`, a self-signed certificate
  whose private key was discarded, written under its tree's `tmp/`. No test reads the committed file at run time,
  completes a TLS handshake, or sets the certificate-directory variable. A test of a machine without certificates names
  an empty file instead, and tracing is then unavailable.
- The real exporter is built only in a child started through `invoke` under the pinned environment, never in a test
  process, where it would read the developer's proxy, tracing, and certificate variables. Prefer the built binary as
  that child, as `crates/cli/tests/trace.rs` does. Tracer tests in the test process go through `Tracer::with_exporter`
  with a recording exporter that opens no socket.

## OS-host/program-port exception

An OS-host or program-port component test may list `/proc` read-only, read `/proc/<pid>/cmdline` only for itself or a
child it started in its tree, and `/proc/<pid>/stat` only for that owned child. Nothing else under `/proc` is read, and
nothing is written. Listing PIDs does not authorize inspecting them.

It may signal only its owned child, including the host's `Term` and `Probe`. It keeps ownership through cleanup, kills
and reaps the child on every way out including unwind, and never signals a reused PID. Since `invoke` exposes no live
child, the test keeps a local owned-child fixture: an absolute executable path, a working directory in its tree, and a
cleared environment filled only from its pinned one. It may run `/bin/sh`, base utilities on the pinned `PATH`, or
stand-ins in the tree; no other host program, and no inherited stdin.

To test the host's post-reap existence probe without racing PID reuse, a Linux test may hold the child's process group
with a second owned child. It starts the leader in a new group and the sibling in that group while the leader lives, and
confirms both have stopped themselves in that group. It kills and reaps the leader, then probes the leader's PID while
the sibling stays owned, stopped, and unreaped: Linux does not reuse a PID still serving as a process-group ID, so the
probe finds no process and no new one can take it. The sibling has no competing waiter and is not waited on before the
probe. Both children have unwind-safe kill-and-reap guards, the sibling is released only after the probe, and the
leader's PID is never used again.

Descendants are witnessed through a FIFO in the tree, held open for reading by the test: after readiness, EOF within a
bounded deadline shows every writer is gone. Tests never read descendants' `/proc` files or probe or signal their PIDs.
The stop kill of `stream_until` is witnessed the same way, and a test may show its direct child reaped by a non-blocking
`waitpid` that finds no child. A component test of a domain entry or command may use the FIFO witness too, with its
stand-ins holding the FIFO open for writing.

The process-compose daemon-session scan widens the `/proc` limits for `crates/core/tests/service_process_compose.rs`
alone. After its stand-in daemon launches, the library's scan lists `/proc` and reads `cmdline` and `stat` of any
process, read-only. The tests send no signal, probe no process, and no assertion depends on what the scan finds; the
identity record is unit-tested over the in-memory host.

## What a test never does

Every test of the library, the binary, and the support package runs inside its isolated tree and reaches nothing outside
it. A test:

- Creates files only under its own tree and reaches no workspace or repository that is not a fixture there. It may read,
  never write, the committed `scenarios/`, copying what it needs into its tree. The only other filesystem reads outside
  the tree are the `/proc` reads of the [OS-host/program-port exception](#os-hostprogram-port-exception).
- Writes a program it will start only with `TempTree::executable`, never with a write and a mode change of its own.
- Starts a child only through `invoke`, `invoke_with_stdout`, or `Git`, by absolute path under the pinned environment.
  The exceptions are library calls through the program port and the direct adapter tests above, which look programs up
  on the pinned `PATH` or an overlay of its own tree, and the owned-child fixture of the OS-host exception. No shell
  stands between a harness call and its child; a support-package test needing a child with behaviour of its own runs
  `/bin/sh` with a script it spells out.
- Resolves no host name. Fixture remotes are the tree's own bare repositories.
- Opens no socket other than these, each on 127.0.0.1:
  - a `Collector` it started, and the bound, never-listening socket of a `RefusedEndpoint`;
  - client connections to such a `Collector`, from the test or a child it handed the endpoint to;
  - connection attempts to a `RefusedEndpoint` that is still held, which are refused;
  - in the HTTP adapter tests only, an owned redirecting listener on a system-chosen port and its connections. Its
    redirects name only endpoints the test owns, which it retains until its child ends, and it stops and joins the
    listener on every way out;
  - in the support package's own collector tests only, listeners the test binds itself to show a port bound, freed, or
    held by a `RefusedEndpoint`.
- Sends no signal to another process, except:
  - the runner's SIGKILL of its child's process group before reaping, on every way out;
  - `OsPrograms` killing a program, its group, or its children when a deadline passes, a watched interrupt is pending,
    or a `stream_until` stop answers true, exercised against stand-ins in the tree;
  - one support-package process test that ends, by its reported id, a process that left the runner's group;
  - the owned-child signals of the OS-host exception.

  No test sends SIGINT to another process; a test needing a signalled child has the child signal itself.
- Lets nothing of the developer's environment or home reach a child or decide a result. The test process reads its own
  environment only for `WINTER_TEST_` variables and the directory of the host's git on `PATH`. The guarded child
  fixtures — of the tracer, of the HTTP adapter, and of stdin inheritance — read only the pinned environment they were
  started with, and the stdin fixture only the bytes its parent supplied.

## Tests that must fail

A test that must fail, ends its own process, or leaves a tree its drop cannot remove is a fixture: a test marked
`#[ignore]` that runs only as a child of the test that asserts on it. The parent starts it through `invoke` at
`std::env::current_exe()` by its exact name, under its tree's pinned environment, with `WINTER_TEST_TMPDIR` naming a
directory inside that tree and `WINTER_TEST_FIXTURE` set to the fixture's name. A fixture that does not find its own
name there returns at once, having created nothing. The parent reads the child's exit and both streams once it has
ended; a fixture that takes an interrupt raises it on itself.

## The driver's own tests

The tests in `crates/dev/` test the tooling, not the product. Those of the gates and architecture rules start Cargo and
`/bin/sh` directly, read the checkout, and write only under a scratch directory of their own in the system temporary
directory. Those of `cargo dev bless` run in an isolated tree holding a stand-in executable and a scenarios root; a test
that asserts which trees a run made or left runs the command in a child through `invoke`, with `WINTER_TEST_TMPDIR` in
its tree. Those of `cargo dev release check`, `cargo dev release verify` and `cargo dev release body` run the driver
through `invoke` in an isolated tree, with a stand-in `gh` and the toolchain's own Cargo. The first adds the host's git
on a scratch history, the second a stand-in `curl`, and the third runs the shell blocks it renders through `invoke` with
`/bin/sh` and a stand-in `winter`. Those of the release scripts run the script through `invoke` with `/bin/sh` on
stand-ins in an isolated tree. Those of the release workflow read the workflow files and evaluate their job conditions;
they run no workflow. The driver's step runner may kill the process group of a step it ends. Those of `cargo dev release
smoke` build their archives with the installer's reader crates in a scratch directory, with stand-ins for the packaged
executable (which records its runs, environment and working directory), `readelf`, `docker`, `codesign` and `otool`, and
a host target given as a parameter so the macOS rules run on Linux; a rejected package is shown by the executable never
having run and the scratch parent staying empty.
