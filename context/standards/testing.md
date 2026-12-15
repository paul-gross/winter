# Testing

Which tier a behaviour is tested at, what `winter-workspace-test-support` gives a test, and what a test never does. The
command that runs each tier is in [the verifiability matrix](../verification/matrix.md).

Before you plan the scaffolding of a test, read the [architecture index](../architecture/index.md): it routes to the
modules the code is divided into, the ports they are handed, and what may depend on what.

## Tiers

| Tier       | Lives in                         | Starts a process             | Proves                                                             |
| ---------- | -------------------------------- | ---------------------------- | ------------------------------------------------------------------ |
| Unit       | `#[cfg(test)]` beside the code   | No, except below             | A pure rule, or a bounded mechanical adapter check below. |
| Component  | `crates/core/tests/<subject>.rs` | Git or the isolated fixtures permitted below | A behaviour of the library, program adapter, or OS host, run in process. |
| Executable | `crates/cli/tests/<subject>.rs`  | The built binary             | The process-level contract: streams, exit code, environment.       |

### Choosing provider and host fixtures

Choose the fixture by the claim, not by the provider that happens to call it:

| Claim | Fixture and clock |
| --- | --- |
| Provider or domain decisions, including retries and readiness | Inject a scripted host and advance its scripted time; real sleeps and clocks must not decide domain outcomes. |
| Mechanical OS-host clock or sleep behavior | Use the narrow `programs.rs` unit-check exception below; other provider and domain unit tests do not read real time. |
| A completed child's output or exit, or a contained ignored fixture | Use bounded `invoke`, which returns its observation only after the child ends. |
| OS-host observation or signalling of a live child | Keep a local owned-child handle: `invoke` returns only after completion and cannot supply one. Follow the [OS-host/program-port exception](#os-hostprogram-port-exception) for confinement, readiness, ownership, and cleanup. |

Real deadlines may bound fixture readiness and cleanup; they do not become the clock of provider or domain behavior
under test. The owned-child tests in `crates/core/tests/provider_host.rs` illustrate this distinction.

A host-test plan must state both boundaries explicitly so its fixture choice and clock claims are reviewable:

- A live-child handle needs the local owned-child fixture: `invoke` returns only after completion.
- Provider and domain tests use scripted time; real-clock unit checks are limited to the mechanical OS host.

Choose the lowest tier that can make the claim:

- A direct component test of extension lifecycle-hook dispatch calls `dispatch_hooks` through the facade, without
  wiring a command to it, and a direct component test of the doctor probe runners calls `run_workspace_probe` and
  `run_extension_probes` directly, and `crates/core/tests/skill_drift.rs` calls `skill_drift` directly to assert on the
  typed `SkillDrift` and `DriftError` values, which doctor's rows only render. It may run real scripts written with
  `TempTree::executable` inside its own `TempTree`,
  through `OsPrograms` with a snapshot of `PinnedEnv::variables` and test stdin closed (`OsPrograms::new` with
  `false`). Scripts, working directories, and all files they reach stay inside that tree; scripts may use only
  `/bin/sh` and base utilities on the pinned `PATH`.
  To contain a real-script case, the test may read its own test executable's path and start an ignored child fixture
  through bounded `invoke`, guarded by `WINTER_TEST_FIXTURE` as in [Tests that must fail](#tests-that-must-fail). The
  scaffold `crates/core/tests/support/contained.rs` owns that child and its `case!` macro; a test file declares it by
  `#[path]` and holds no copy of either. The child uses the tree's pinned snapshot; the runner kills its owned process
  group and reaps its child on failure as on success. Keep script descendants in that owned group.
  This grants no general host inspection, domain clock access, or signal privileges. The bound belongs to the test
  harness, not hook dispatch, the probe runners, or the lint runners: product hooks, probes, and lint scripts have no
  deadline.
  A component test of a command that dispatches hooks, such as `env destroy <env>`, may write hook scripts the same way,
  inside its own tree, and run them through that command; a script that ends on its own needs no contained fixture.
  A component test of `lint::run`, or of the `lint` command, may write lint scripts the same way, with the same
  condition.
- A direct component test of the lint runners calls `run_workspace_lint` and `run_extension_lint` through the facade,
  without wiring a command to them, under the real-script rules of hook dispatch above, contained fixture included. A
  fake `RunPrograms` whose `run` fails stands in for a script that cannot be started.
- A unit test takes no file, git, or process input and uses nothing from the support package, except as follows.
  The unit tests of the file port, `crates/core/src/files.rs`, touch the file system, and only inside a `TempTree` of
  their own. So do the unit tests of the descriptor swap in `crates/cli/src/terminal.rs`, which write through
  descriptors of files they open there and leave the standard descriptors of the test process alone. In the binary package, a unit test whose subject ends its own process or changes its own environment starts
  a child test of its own test binary through `invoke`, as [Tests that must fail](#tests-that-must-fail) describes.
  There are three such subjects: the SIGINT handler of `crates/cli/src/interrupt.rs`; the removal of the generic
  exporter variables in `crates/cli/src/trace.rs`; and the tracer of that file under the handler, whose test holds the
  `Collector` its child exports to and writes the certificate file the child reads. A child that takes an interrupt
  raises the signal on itself, and the test sends none.
- Unit tests of `crates/cli/src/http.rs` follow the [HTTP adapter exception](#http-adapter-exception).
- Mechanical OS-host unit checks in `programs.rs` may read its clocks, check that two monotonic reads do not decrease,
  check that `sleep(10 ms)` advances monotonic time by at least 10 ms, and compare `os` with `std::env::consts::OS`.
  These real-clock checks are limited to mechanical host unit tests; provider and domain tests script time through the
  in-memory host.
- Direct OS-host component tests call the adapter re-exported by `lib.rs`, with files and locks inside a `TempTree`.
  A test observing a live child needs a local owned-child fixture: `invoke` returns only after completion. Plan its
  process observations and cleanup under the [OS-host/program-port exception](#os-hostprogram-port-exception), not
  arbitrary host inspection.
- A component test also calls an entry re-exported from `lib.rs`, against the git fixtures, for an entry that no command
  of the library reaches yet or that another epic's command calls. Four component tests call an entry a command does
  reach: the follow cleanup test of the [OS-host/program-port exception](#os-hostprogram-port-exception),
  `crates/core/tests/provision_leg.rs`, which calls `run_leg` because its span assertions need a recording tracer that
  `InProcess` takes no part of, `crates/core/tests/doctor_probes.rs`, which calls `run_workspace_probe` and
  `run_extension_probes`, reached through `run`, to run real scripts under the bounded fixture this section grants
  them, and `crates/core/tests/agent_drift.rs`, which calls `agent_drift` and asserts on the typed `AgentDrift` values
  that doctor's rows only render. The component test files of `lint-scopes`, `extractability`, `file-size`,
  `required-services`, `ignore-rules`, `ignore-staleness`, and `lint-run` also call entries that `winter lint` now
  reaches: each asserts on typed values (`Resolution`, `LintFinding`, `IgnoreOutcome`, `LintEvent`) or on fixtures, such
  as unreadable files and a fake program port, that the command cannot set up through its arguments.
- A component test runs the library in process and asserts on the returned `Termination` and on what was written. The
  run is built through the scaffold `crates/core/tests/support/in_process.rs`, a module the test file declares by
  `#[path]`. `InProcess` takes the arguments, the working directory, the environment, and stdin, calls the library's
  `run` over in-memory handles, and returns an `Ended` with the `Termination` and both streams as text. `Ended` carries
  seven assertions on an ending, each taking a subject that names the case in the message of a failure:
  `Ended::assert_success` asserts a success with an empty stderr, `Ended::document` asserts the same and answers stdout
  parsed as JSON, `Ended::events` asserts an exit code, an empty stderr, and whole lines on stdout, and answers each
  line parsed as JSON, and `Ended::wrote_nothing` asserts an empty stdout, an empty stderr, and an exit code, and
  answers the `Termination`. `Ended::assert_succeeded` asserts a success and `Ended::assert_reported` a run whose result
  carries a failure, each whatever was written, and `Ended::assert_refused` a run refused with an empty stdout and one
  `error:` line on stderr. The scaffold's `parsed` answers each line of a stdout as JSON, for a run
  whose ending is asserted on its own. A test file never builds an `Invocation` itself. A test that needs a
  stdout of its own, such as one that fails, keeps that writer in its file and hands it to `run_with_stdout`. When the
  behaviour reads or writes files or git state, the test builds a fixture workspace with `TempTree`, `Git`, and
  `WorkspaceBuilder`; the library's manifest declares the support package as a dev-dependency once a component test uses
  it. A helper that more than one component test file needs has one owner: the support package for one that reads or
  builds a tree, as `snapshot` reads every entry below a directory into a map of `Found` values and
  `snapshot_outside_git` the same without git's own directories, and `Ended` for an assertion on what `run` answered. No
  component test file holds a copy of `snapshot`, of `Found`, or of such an assertion as a helper. A component test of a
  behaviour that starts git lets the library start it through its own program port, and hands `InProcess` the whole
  pinned environment of its tree with `InProcess::pinned`, which takes `PinnedEnv::variables`. An invocation left with
  the empty environment would have that port search the directories of the host that stand in for a missing `PATH`, and
  let git read the configuration of the host. The git it starts is the host's, on the pinned `PATH`, or a stand-in the
  test wrote to `bin/` of its tree, which comes first there and records its calls under `calls/`.
- A direct component test of the program adapter calls `OsPrograms` with a snapshot built from its tree's
  `PinnedEnv::variables`. It may run `/bin/sh` with a script the test supplies, and base utilities on the pinned `PATH`,
  solely to exercise the adapter. Its working directory, files, and children remain in its isolated tree. A test of
  `Program::Winter`, which is looked up in the `PATH` the child receives, may give a call an overlay `PATH` that holds
  only directories of its own tree. A test of `Program::Argv` may run stand-ins it wrote in its own tree, found on such
  a `PATH` or by a path relative to the call's `cwd`. A test of a process group may run `setsid` from the pinned `PATH`;
  process observations follow the [OS-host/program-port exception](#os-hostprogram-port-exception).
  A test of authorized stdin inheritance runs the adapter
  inside a child test fixture started through `invoke`, under the pinned environment, with stdin bytes the parent
  supplies. The fixture is ignored and guarded by `WINTER_TEST_FIXTURE`, as in
  [Tests that must fail](#tests-that-must-fail). Only that fixture may authorize inheritance; the test process never passes the
  developer's stdin to a child. This exception permits no arbitrary process spawning and changes none of the signal
  restrictions below. A streaming-timeout test may likewise run in a guarded, ignored child fixture through `invoke`, so
  the runner's process-group cleanup contains survivors if the adapter fails to terminate a descendant. An isolated-tree
  FIFO witnesses the direct child's lifetime: readiness precedes judging EOF, and EOF must arrive within a bounded
  deadline after streaming expires. The child waits for adapter termination, not a fixed sleep; the test reads no
  process table, probes no PID, and sends no cleanup signal.
- A component test of `run_lookup` runs its command entries through `OsPrograms` with a snapshot built from its tree's
  `PinnedEnv::variables`: base utilities on the pinned `PATH`, `/bin/sh`, and stand-ins of its tree's `bin/`. It notes
  an interrupt in an `Interrupts` of its own.
- A component test of `run_leg` runs its handler commands through `OsPrograms` with a snapshot built from its tree's
  `PinnedEnv::variables`: `/bin/sh` and base utilities on the pinned `PATH`, working directories inside its tree, and
  stdin not inherited, as `OsPrograms::new` with `false` gives.
- A component test of `provision` or `clean`, in `crates/core/tests/provision.rs` and `clean.rs`, runs its handler
  commands through the program port of the library, under `InProcess::pinned`: the same commands, directories, and
  closed stdin. A handler writes what it did to a file of its tree. The command also runs the command entries of its
  scopes, as a component test of `run_lookup` does.
- A component test of the built-in docker provider, in `crates/core/tests/service_docker.rs`, runs the `service`
  commands under `InProcess::pinned`, and the library starts `docker` through its program port. That `docker` is a
  `/bin/sh` stand-in the file's one fixture constructor writes to `bin/` of the tree before any run, so no call reaches
  a docker of the host. The stand-in runs base utilities on the pinned `PATH` and nothing else, records each call under
  `calls/`, and answers what the test wrote for it in its tree.
- A component test of the process-compose supervisor, in `crates/core/tests/process_compose_supervisor.rs`, calls the
  re-exported `pc_presence`, `pc_inspect`, and `pc_launch` with `OsPrograms` and `OsProviderHost` over a snapshot built
  from its tree's `PinnedEnv::variables`, with `PATH` set to the tree's `bin/` alone, so no `process-compose` of the
  host is found. The `process-compose` it starts is a `/bin/sh` stand-in the file's fixture writes to `bin/` of the
  tree. The stand-in uses shell builtins only and records each call under `calls/`.
- A component test of the built-in process-compose provider, in `crates/core/tests/service_process_compose.rs`, runs
  the `service` commands under `InProcess::pinned`, with `PATH` set to the tree's `bin/` alone and `XDG_RUNTIME_DIR` to
  a directory of the tree, and the library starts `process-compose` through its program port. That `process-compose` is
  a `/bin/sh` stand-in of shell builtins the file's one fixture constructor writes to `bin/` of the tree before any run.
  It records each call under `calls/` and answers `process list` from a file the test writes in its tree. The library's
  scan for the daemon's session after a launch reads `/proc` under the
  [OS-host/program-port exception](#os-hostprogram-port-exception).
- An executable test starts the binary Cargo built, at `env!("CARGO_BIN_EXE_winter-workspace")`, through `invoke`. It is
  for a claim about the process and not about the library. `invoke_with_stdout` starts it with a stdout that cannot be
  written, one of the three faults of `StdoutFault`: `ClosedPipe`, a pipe whose reader is gone; `Full`, a device with no
  room; `Closed`, no stdout at all. No other tier gives the binary such a stdout: how it ends under each is held in
  `crates/cli/tests/closed_stdout.rs`.

Each test file is named for its subject and is its own test target, so one file runs alone.

`crates/cli/tests/scenarios.rs` is not a tier to add tests to. It is the target the full gate's last step runs, and
[development.md](../tooling/development.md#the-gates) describes it.

## HTTP adapter exception

Real-client tests belong beside `crates/cli/src/http.rs`, under this unit-tier exception to the socket and
process-environment prohibitions. A test plan names this exception and its fixtures explicitly; an unspecified local
HTTP server is not sufficient confinement. Provider and domain tests remain socket-free and script their host.
An HTTP test plan must state that any new socket or process-environment exception is documented here before adding
tests that use it, even when the cases in the plan fit the existing exception.

- Use `TempTree` for files, `Collector` for HTTP replies, and a held `RefusedEndpoint` for refused connections.
  [The trace collector](#the-trace-collector) owns the permitted sockets and endpoint lifetimes, including the narrow
  redirect-listener exception; it grants no general-purpose listener.
- Build and call the real client only in an ignored, guarded child test of the test's own executable, started through
  `invoke` under the tree's pinned environment, following [Tests that must fail](#tests-that-must-fail).
  The parent may read its own test executable's path. The child may read its pinned process environment; the parent
  never mutates its own environment. No test resolves a name.
- The parent writes the compiled-in certificate from `crates/cli/tests/data/trust-root.pem` into its `TempTree` and sets
  the child's `SSL_CERT_FILE` to it, with no `SSL_CERT_DIR`. A proxy-isolation fixture explicitly receives `HTTP_PROXY`
  naming a held `RefusedEndpoint`, while the call receives its explicit `Proxies`.
- Initializer deadline tests may read the monotonic clock and wait on bounded channels. Hold initialization until the
  call has timed out, rather than releasing it after a fixed sleep; the guarded child and `invoke`'s outer deadline
  contain a regression that waits forever. Repeated probes while held must not start further initializers.
  Release the initializer before checking recovery with a fresh proxy snapshot, and assert no late request at the
  owned endpoints. A socket-free initializer value with a drop notification may test eventual cleanup in that child;
  release its hold on failure as well, and bound the wait for that notification. Provider/domain time remains scripted.

## The isolated tree

`TempTree::new()` creates a directory of its own, the root, with the layout a test's workspace, remotes, and home live
in. Its path is canonical and made only of the characters `A-Z a-z 0-9 / . _ -`.

| Entry                    | Use                                                                 |
| ------------------------ | ------------------------------------------------------------------- |
| `ws/`                    | The workspace directory, and the working directory of an invocation |
| `remotes/`               | Bare repositories, one `<name>.git` each                            |
| `home/`, `home/.config/` | `HOME` and `XDG_CONFIG_HOME`                                        |
| `cache/`                 | `XDG_CACHE_HOME`                                                    |
| `tmp/`                   | `TMPDIR`                                                            |
| `bin/`                   | First on `PATH`, for stub programs                                  |
| `calls/`                 | What stub programs record                                           |
| `git-template/`          | Empty; `GIT_TEMPLATE_DIR`                                           |
| `gitconfig`              | `GIT_CONFIG_GLOBAL`                                                 |

A test writes a program it will start, a stand-in, with `TempTree::executable`, never with a write and a change of mode
of its own: a file the test process had open for writing can fail to start with `Text file busy` while other test
threads start children. The helper refuses, as an I/O error, a path that is not below an entry of the root.

The tree is created in the system temporary directory, or in the directory `WINTER_TEST_TMPDIR` names. Creation fails,
creating nothing, when that directory or one above it holds `.winter/config.toml`, holds `.git`, or is a git directory;
the error names the entry found. So no walk upward from inside a tree reaches a real workspace or a real repository. On
a host whose temporary directory lies inside either, set `WINTER_TEST_TMPDIR` to a directory that does not.

The tree is removed when the value is dropped. With `WINTER_TEST_KEEP=1` it is kept and its path is printed to stderr.

## The pinned environment

Every child the harness starts, git and the binary alike, gets exactly the tree's pinned environment and inherits
nothing. `crates/test-support/src/env.rs` holds the whole table. What it pins:

- `PATH` is the tree's `bin/`, the directory of the host's git, `/usr/bin`, and `/bin`.
- Home, configuration, cache, and temporary directories are the tree's own.
- Git reads the tree's `gitconfig` and no system configuration, never prompts, and stops its search for a repository at
  the tree.
- Author, committer, and their dates are fixed, the time zone is UTC, and the locale is `C.UTF-8`.
- Colour is off and the terminal is `dumb`, 80 columns by 24 lines.

A test that needs another variable adds it with `PinnedEnv::set`; one that needs a pinned variable unset removes it
with `PinnedEnv::remove`. Nothing else of the developer's environment reaches a child, because the child's environment
is cleared first.

## The process runner

`invoke` runs one `Invocation` to its end or to its deadline and returns an `Observation`: both streams and the exit. A
non-zero exit is an observation, not a failure. For a live-child handle, see the
[OS-host/program-port exception](#os-hostprogram-port-exception).

- The executable and the working directory are absolute paths. Nothing is looked up on `PATH`, and no shell is involved.
- The child leads its own process group. On the deadline, and on any way out of `invoke`, the group is killed and the
  child reaped. `TempTree::invocation` sets a deadline of 30 seconds.
- Each stream is captured up to 8 MiB; a child that writes more is killed and the invocation fails.
- An invocation that gives no observation is an `InvocationFailure`, which carries its kind and what the child had
  written until then.

## Git fixtures and the workspace builder

`Git` runs the host's git inside one tree, under the pinned environment and a 30-second deadline, and builds
repositories whose object ids are the same on every host: each repository is created with SHA-1 objects and refs stored
as files, and each commit carries a date that follows from how many commits the tree already holds. A clone's remote is
`https://fixture.invalid/<name>.git`, which the tree's `gitconfig` maps to `remotes/<name>.git`, so no host name is
resolved.

`WorkspaceBuilder` builds a fixture workspace under `ws/` from literal inputs: configuration files, remotes, project
clones, environment worktrees, and optionally a root repository.

`rooted_workspace` builds the common case of it in a tree of its own: a root repository, a configuration, and a seeded
project for each name given. `workspace_path`, `read_workspace_file`, and `workspace_git` take a path relative to the
workspace directory, and `stand_in_git` writes a script that comes before the host's git on the pinned `PATH`.

`StackedEnvs`, in `crates/test-support/src/stacked.rs`, is a tree that holds a workspace with the environments `lower`
and `upper` of each project, and the commits that stack one on the other, for the tests of what moves one environment
onto another.

### What the helpers guarantee

Every path a helper takes is checked before the helper has any effect, with symbolic links resolved. Until every path of
a call has passed, no file is written or removed, no directory is made, and git is not started. A path that fails is
`GitError::Unconfined`, naming it, or from `TempTree::executable` an I/O error. The workspace builder's writes are held
to the same check.

The helpers guarantee that a fixture built from honest inputs has no effect outside its tree, on the top-level entries
of its tree, or on the network, and they refuse the escapes their documentation lists: the type `Git` in
`crates/test-support/src/git.rs` lists them, and the check itself is in `crates/test-support/src/tree.rs`.

They are not a sandbox. A test that deliberately builds a way out by means that list does not name is outside the
guarantee: the helpers owe no refusal for it, and the rule that a test never touches anything outside its tree binds the
test's author. A defect of the helpers is an honest input that has such an effect, or a listed escape that is not
refused.

## The trace collector

`Collector`, in `crates/test-support/src/otlp.rs`, is a stand-in for a trace collector: a listener on 127.0.0.1, on a
port the system chooses, served by one thread in the test process. It binds the loopback address and nothing else,
resolves no name, lives outside the isolated tree, and holds no file.

The sockets a test opens or causes are these, each on 127.0.0.1, and no other:

- a `Collector` the test started, and the bound socket of a `RefusedEndpoint`, which never listens;
- the client side of a connection to a `Collector`, from the test itself or from a child the test starts and hands the
  endpoint to;
- a connection attempt to the address of a `RefusedEndpoint` that is still held, from the test or from such a child,
  which reaches no listener and is refused;
- only in the HTTP adapter tests of `crates/cli/src/http.rs`, an owned redirecting listener on a system-chosen
  loopback port, with its accepted connections and the client connections to it. Its redirects name only endpoints
  the test owns, and the test retains those endpoints until its child ends and stops and joins its listener on every
  way out;
- in the support package's own tests of the collector, and nowhere else, a listener of the test's own: the listener a
  collector serves, bound without a collector, with the client side of the connections the test makes to it while it is
  bound; the port of a collector that was dropped, bound again to show it free; the listener whose bind to the port of a
  held `RefusedEndpoint` fails; and the port of a dropped `RefusedEndpoint`, bound to show it free.

What the collector gives a test:

- `Collector::start` takes the `Answer` every request gets: `Ok`, a success status; `Status`, the status it names;
  `Hang`, no answer; `Stall`, the head of a success status that announces a body of 1048576 bytes, and none of that
  body; or `Drip`, the same head and then one byte of the body every 20 ms. The connection of each of the last three is
  held open until the collector stops, and no longer.
- A test of a bound in time holds its peer until the subject has ended, and waits out no stall of a fixed length: it
  stops the collector only after the child has ended, so a subject that waits for its peer does not end by itself and
  fails at the deadline of `invoke`.
- `endpoint` is the address a client is given, `http://127.0.0.1:<port>`.
- The thread reads one HTTP/1.1 request from each connection: the request line, the headers, and a body of
  `Content-Length` bytes, within five seconds. Anything else, a TLS handshake or a chunked body for one, counts in
  `connections` and adds no request.
- `requests` stops the collector and returns what it read: method, target, headers with their names in lower case, and
  body. A connection made before the stop is still served, for five seconds at most once the thread has seen the stop,
  so a client that goes on connecting does not keep a stopped collector alive. Dropping the collector stops it the same
  way; either joins the thread and frees the port.
- `RefusedEndpoint::hold` gives a value that owns a socket bound to a loopback port the system chose, which never
  listens; its `endpoint` is an address of the same form. A connection to it is refused for as long as the value lives,
  and no TCP socket that is bound on 127.0.0.1 and asks the system for a port is given that one, the listener of a
  `Collector` among them. A test keeps the value until every child it handed the endpoint to has ended: once the value
  is dropped, the port may be given to anyone.

`decode_export` reads the protobuf body of a trace export request into a `ReceivedExport`: the string-valued resource
attributes, the scope's name, and each span as a `ReceivedSpan`. It is written by hand from the field numbers of the
format, which its documentation lists, and the support package depends on no tracing crate, so a test compares what an
exporter wrote with what it should have written. It skips every field it does not read, and a message it cannot read
through is an error.

## A test that wants a span

The pinned environment turns tracing off: it sets the kill switch, `OTEL_SDK_DISABLED`, to `true`. A test that wants the
binary to trace does three things through `PinnedEnv::set`:

- it sets `OTEL_SDK_DISABLED` to `false`, which clears the kill switch;
- it sets `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` to the endpoint of a `Collector` it started or of a `RefusedEndpoint` it
  holds;
- it sets `SSL_CERT_FILE` to a certificate file it wrote under `tmp/` of its tree.

The exporter reads its trust store when it is built, for an `http` endpoint as for an `https` one, and with
`SSL_CERT_FILE` set it reads that file and not the store of the host. The file holds the text of
`crates/cli/tests/data/trust-root.pem`, which the test compiles in: one self-signed certificate made for the tests,
whose private key was discarded. No test reads the committed file when it runs, and no test completes a TLS handshake,
so the certificate judges nothing. A test of a machine without certificates names an empty file of its tree instead, and
tracing is then unavailable. No test sets the variable that names a directory of certificates.

The real exporter is built only in a child a test starts through `invoke` under the pinned environment, and never in a
test process, where it would read the proxy, tracing, and certificate variables of the developer. That child is the
built binary, in `crates/cli/tests/trace.rs`, by preference. The one other is the child test of
`crates/cli/src/trace.rs` whose subject ends its own process. Every other test of the tracer in that file goes through
`Tracer::with_exporter` with an exporter of its own that records what it is handed and opens no socket.

## What a test never does

The standing rule in [AGENTS.md](../../AGENTS.md) holds for every test of the library, the binary, and the support
package. In practice:

- It creates files only under its own tree, and reaches no workspace or repository that is not a fixture in that tree.
  It may read, never write, the repository's committed `scenarios/`, copying what it needs into its tree.
  The only additional filesystem observations outside the tree are the `/proc` reads in the named exception below.
- It starts a child only through `invoke`, `invoke_with_stdout`, or `Git`, by an absolute path and under the pinned
  environment, except for library calls through the program port and the direct adapter tests described in
  [Tiers](#tiers), whose program lookup uses the pinned `PATH`, or, for `Program::Winter` and `Program::Argv`, an
  overlay `PATH` of directories of its own tree or a path of its own tree. No shell stands between a harness call and
  its child. A test of the support package that needs a child with a behaviour of its own runs `/bin/sh` as that child,
  with a script the test spells out. The named exception below also permits a local owned-child fixture.
- It resolves no host name. Fixture remotes are the tree's own bare repositories.
- It opens no socket but those [The trace collector](#the-trace-collector) lists.
- It sends no signal to another process except as follows. The runner sends SIGKILL to the process group of the child it
  started, before it reaps that child, on every way out of the call, an unwind included. One test of the support
  package, in `crates/test-support/tests/process.rs`, starts a process that leaves that group, where the runner's kill
  does not reach it, and ends it with SIGKILL by the id the process reported. The program port, `OsPrograms`, sends
  SIGKILL to a program and its children, to its process group, or to the program alone, as the group of the call says,
  when its deadline passes, an interrupt the call watches is pending, or the `stop` of a `stream_until` call answers
  true, and component tests exercise each against stubs in their own tree. The named exception below permits owned-child
  host signals and probes, not signalling arbitrary reported PIDs or inspecting descendants. An interrupt test notes the
  interrupt in an `Interrupts` of its own and raises no signal. No test sends SIGINT to another process. Outside the
  named exception, a test needing a signalled child has the child signal itself. The driver is outside this rule: its
  step runner, in `crates/dev/src/step.rs`, kills the process group of a step it ends.
- It lets nothing of the developer's environment or home directory reach a child or decide a result. The test process
  reads its own environment only for `WINTER_TEST_` variables and for the directory of the host's git on `PATH`. The
  fixtures of `crates/cli/src/trace.rs`, the HTTP adapter fixtures of `crates/cli/src/http.rs`, and the program-adapter
  stdin fixture are the exceptions: each is a child that
  reads the environment it was started with, which is the pinned one of its parent's tree. The stdin fixture reads only
  the stdin bytes its parent supplied through `invoke`.

The driver's own tests, in `crates/dev/`, test the tooling and not the product. Those of the gates and of the
architecture rules do not use the isolated tree: they start Cargo and `/bin/sh` directly, read the checkout, and write
only under a scratch directory of their own in the system temporary directory.

Those of `cargo dev record` do use it. Each makes a stand-in checkout, a stand-in executable, and a scenarios root
inside a tree of its own. Most run the command over them in the test process, with the stand-in and a `PATH` value as
arguments. Those that assert which trees a run made or left run it in a child test process instead, started through
`invoke` with `WINTER_TEST_TMPDIR` naming a directory of the tree, and hand it the stand-in through a variable: the one
of a run naming no reference, those of a scenario that is not confined, the one that asserts `--keep` leaves both trees,
the one whose tree for the version call cannot be made, and the two whose record step panics over a tree it cannot
remove, which the test then reaches in that directory. Two call `record::refusals` directly and never run the command.
The command starts git from that `PATH` value under a cleared environment of its own, and the stand-in through `invoke`.
Beside its trees it makes one directory in the system temporary directory, the `HOME` of its git calls, and removes it.

### OS-host/program-port exception

Select the fixture and clock using [Choosing provider and host fixtures](#choosing-provider-and-host-fixtures).

An OS-host or program-port component test may list `/proc` read-only, read `/proc/<pid>/cmdline` only for itself or
a child it started inside its isolated tree, and read `/proc/<pid>/stat` only for that owned child. It reads nothing
else under `/proc` and writes nothing there. Listing numeric PIDs does not authorize inspecting those processes.

Such a test may signal only its owned child, including the host's `Term` and `Probe` operations. It keeps ownership
through cleanup, kills and reaps the child on every way out, including unwind, and does not signal a reused PID.
Because `invoke` returns only after completion and exposes no live-child handle, this test may keep a local
owned-child fixture: an absolute executable path, a working directory inside its tree, and a cleared environment
populated only from its pinned environment. It may run `/bin/sh`, base utilities on the pinned `PATH`, or stand-ins
written inside the tree. This permits no arbitrary host program or inherited stdin.

To test the host's post-reap existence probe without risking a reused host PID, a Linux component test may retain the
child's process group through a second owned child. It starts the leader in a new group and the sibling in that group
while the leader is alive, and confirms both children have stopped themselves and belong to the expected group. It kills
and reaps the leader, then directly probes the leader's positive PID while the stopped sibling remains owned and
unreaped. Linux retains a numeric PID while it is still used as a process-group ID: the probe finds no process, but no
new process can acquire that PID. The sibling is a direct child with no competing waiter, and is never waited on before
the probe: even if it exits, its unreaped group membership still reserves the ID. Both children have unwind-safe
kill-and-reap guards; the sibling is released only after the probe, and the leader's PID is never used afterwards.
This needs no user or PID namespace. All other process tests keep the owned-child rule.

Descendants are witnessed through a FIFO in the isolated tree, held open for reading by the test: after readiness, EOF
establishes that every writer is gone, within a bounded deadline. Tests do not inspect descendant `/proc` files or probe
or signal descendant PIDs. The stop kill of `stream_until` is witnessed the same way, and a test may show its direct
child reaped by a non-blocking `waitpid` of that child's PID, which then finds no child. A guarded child fixture through
`invoke` can contain descendants in the runner's owned process group so its existing cleanup still applies on failure.
Provider and domain tests use the scripted host, not this exception.

One component test of a domain entry also uses the FIFO witness: the follow cleanup test of
`crates/core/tests/service_logs.rs`. It calls the re-exported `service_logs`, which a command reaches too, with a
stand-in provider of its own and a scripted host of its own. The test makes its FIFO with `mkfifo` in `/bin/sh` through
`OsPrograms::run`, and the provider runs `/bin/sh` and `sleep` through `OsPrograms::stream_until`, both in the test's
tree. The interrupt is noted in an `Interrupts` of the test's own.

One component test of a command uses it as well: the follow test of `crates/core/tests/service_docker.rs`, which runs
`service logs --follow` through `InProcess::pinned` with a stdout of its own that closes. The test makes its FIFO in its
tree itself, and each `docker` stand-in the library follows holds it open for writing, so end of file after the command
returns witnesses the stop kill of each.

The process-compose daemon-session scan is an exception to the owned-child limit on `/proc` reads above and to the rule
that tests do not inspect descendant `/proc` files. It holds for the component tests of
`crates/core/tests/service_process_compose.rs` alone, which drive `service up` over the OS host. After the stand-in
daemon is launched, the library's scan lists `/proc` and reads `/proc/<pid>/cmdline` and `/proc/<pid>/stat` of any
process, the stand-in included, read-only. Nothing else is read, and nothing is written there. The tests send no
signal and probe no process: each asserts after a launch that no `state.json` names a session, and the one they write
themselves names none. No assertion depends on what the scan finds; the identity record is unit-tested over the
in-memory host.

## Tests that must fail

A test of the support package that must fail, or that leaves a tree its own drop cannot remove, is a fixture: a test
marked `#[ignore]` that runs only as a child test process of the test that asserts on it. The parent starts it through
`invoke` under its own tree's pinned environment, with `WINTER_TEST_TMPDIR` naming a directory inside that tree and
`WINTER_TEST_FIXTURE` set to the fixture's name. A fixture that does not find its own name in that variable returns at
once, having created nothing.

The unit tests of the SIGINT handler, in `crates/cli/src/interrupt.rs`, use the same pattern for a subject that ends its
own process. Each starts its fixture as a child test of its own test binary, at `std::env::current_exe()` and by the
exact name of the fixture. The fixture sets the disposition of SIGINT it is to start with, default or ignore, calls the
installer, writes a line to stdout, and raises SIGINT on itself, and the test reads the exit and both streams of the
child once it has ended. The parent sends its child no signal but the runner's SIGKILL of its group, as
[What a test never does](#what-a-test-never-does) has it.

The unit tests of `crates/cli/src/trace.rs` have two fixtures of the same pattern. One calls the removal of the generic
exporter variables on a snapshot of its own environment, which its parent gave two such variables, and asserts that the
process holds neither afterwards and the snapshot both. The other installs the handler, has the library announce a
command to a tracer built from its environment, which names the parent's `Collector`, writes a line to stdout, and
raises SIGINT on itself; its parent asserts the exit code 1 and that the collector read no request.
