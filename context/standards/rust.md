# Rust

The rules for Rust in the library, `crates/core/`, and the binary, `crates/cli/`. Some are checked by the architecture
test or by the gates, and the rest are checked in review; each section says which.

## Output and environment access

The library returns values and the binary alone touches the process, as
[structure.md](../architecture/structure.md#the-library-and-the-binary) describes. No source under `crates/core/src/`
may contain any of these tokens:

| Area             | Forbidden tokens                                                                                        |
| ---------------- | ------------------------------------------------------------------------------------------------------- |
| Standard streams | `std::io::stdout`, `std::io::stderr`, `io::stdout(`, `io::stderr(`                                      |
| Printing         | `println!`, `eprintln!`, `print!`, `eprint!`, `dbg!`                                                    |
| Process exit     | `std::process::exit`, `process::exit(`                                                                  |
| Environment      | `std::env::var`, `std::env::vars`, `std::env::args`, `std::env::current_dir`                            |
| File system      | `std::fs`, in every source except `crates/core/src/files.rs`, the place of the file port                |
| Process start    | `process::Command`, in every source except `crates/core/src/programs.rs`, the place of the program port |
| Monotonic clock  | `Instant::now`, in every source except `crates/core/src/programs.rs`                                    |
| Sleep            | `thread::sleep`, in every source except `crates/core/src/programs.rs`                                   |
| Random draw      | `fastrand`, in every source except `crates/core/src/programs.rs` and `crates/core/src/harness/skills.rs` |
| System calls     | `rustix`, in every source except `crates/core/src/programs.rs` and `crates/core/src/files.rs`           |

A command writes its result to the stdout handle of its `Context` through `crates/core/src/output.rs`, as
[changes.md](../architecture/changes.md#writing-the-result) describes with the writes to that handle that lie outside
the module, and reads the environment and the working directory from the `Context`. A domain module starts a program
through the program port it is handed, `cx.programs`, as [structure.md](../architecture/structure.md#modules) describes.

`programs.rs` is the one library source that reads the monotonic clock and sleeps, for the deadline and the pacing of a
remote call. It and `harness/skills.rs` are the two sources that draw a random number: `programs.rs` for the jitter of
that pacing, `harness/skills.rs` for the suffix of a staging name. `programs.rs` also reads the wall clock and supplies
monotonic time and sleep for the `ProviderHost` of `crates/core/src/services/host.rs`. Service modules take their clock
and sleep from that host; a provider takes these through `call.host` and never reads a clock or sleeps itself. Provider
and domain tests use scripted time. Other pacing consumers take the parameters the program port supplies. The library
otherwise reads no clock.

The architecture test checks the token table by scanning each source as text. Nothing is exempt: a test module inside
the library is checked like the rest, and so is a comment. A failure names the file, the line, and the token.

A module reports a condition by handing a `Record` to `diagnostics::record` in `crates/core/src/diagnostics.rs`, with
the stderr handle and the `Log` of the invocation. That function alone decides whether the record is written and in
which format. A line that is no log record, such as the warning that the declared projects and the directories under
`projects/` have drifted, goes through `diagnostics::notice` in the same file, which writes it whatever the threshold
and the format. No other module formats a log record or writes to the stderr handle itself. A domain entry that reports
takes both the handle and the `Log` as the `Diagnostics` its command file built from its `Context`. A task of
`crates/core/src/fan_out.rs` is the exception to the last: `fan_out` takes no log, so the `Diagnostics` it hands a task
carries `Log::DEFAULT`, and a task that writes a record builds its own over the same handle with the `Log` of the
invocation. A provider call that `crates/core/src/services/observe.rs` makes off the calling thread is another: its
`Diagnostics` is built over a buffer, with the `Log` of the invocation, and the calling thread hands the buffer to
`diagnostics::replay`. So is a provider thread of a follow in `crates/core/src/services/logs.rs`: its `Diagnostics` is
built over a writer that queues each complete line, with the `Log` of the invocation, and the calling thread hands each
line to `diagnostics::replay`. This rule is checked in review: the scan for tokens does not see it.

The library opens no socket, and names no tracing crate. What it knows of tracing is in `crates/core/src/trace.rs`: the
settings, read from the environment snapshot at an instant the binary gives it, and the port `CommandTracer`, which
`run` announces the command to, which can set a string attribute on the open command span, and which opens an operation
span, a child of the command span, for a command that wraps the calls of one operation, and which answers the trace
context a child process continues; an open operation span answers the context a child of that operation continues.
`trace.rs` holds the one rule by which such a context is laid, under the variable names it holds, over the environment
of a child: `crates/core/src/nested.rs` lays that of the command span over a nested CLI call, and
`crates/core/src/provision/execute.rs` that of an operation span over handler commands, and
`crates/core/src/scripts.rs` that of the command span over a hook, probe, or lint script. The binary implements that port
in `crates/cli/src/trace.rs`, the one source file that names a tracing crate. No source of the library or of the binary
names an asynchronous runtime or starts one: the HTTP client of the exporter runs its own. This is checked in review.

## Module files

A module `x` is `x.rs`, with its children in `x/`. The architecture test fails on any `mod.rs` under `crates/core/src/`.

## Errors

- An error type is a `thiserror` enum or struct that carries the values its message names.
- `InternalError` alone implements `Display` and `Error` by hand. Its variants hold a backtrace, and for a field of that
  type the derive generates a method over a standard-library API this repository does not assume to be stable.
- No `String` error crosses a module boundary.
- `Termination` stays narrow whatever its error types grow to. A variant that carries an error type holds it in a `Box`,
  and the fields a variant holds inline are scalars or one `String`. The site that builds such an ending boxes the error
  there, and the error types themselves hold no box for this purpose. A fallible function of the library returns
  `Result<_, Termination>` by value. No lint attribute and no lint setting is the answer to an error that is too large.
  A unit test in `crates/core/src/termination.rs` checks that `Termination` is at most four words wide.
- A broken invariant of the parser is an internal failure, built through the constructor `InternalError::unexpected`,
  and never a usage error: a registry the command tree cannot be built with, a parsed value the node's own parser should
  have supplied, a command selected under an empty command path, root options the parser accepted that do not read on
  their own.
- No `unwrap`, `expect`, or `panic!` is applied to a value that comes from the user, a file, or a child process.
- A panic ends the invocation as the internal failure: the hook and `conclude` in `crates/cli/src/main.rs` turn it into
  `Termination::Internal(InternalError::Panic { .. })`, with its error line on stderr and exit code 1. Four panics of
  the binary's tracer are the exception, because tracing never changes how an invocation ends: one raised while
  `crates/cli/src/trace.rs` builds the exporter and opens the span is caught there and leaves tracing unavailable; one
  raised on the export thread, which ends and exports the span, is caught on that thread and is a failed export, as is one
  raised while `trace-flush` sends a session's last batch; one raised in an earlier flush of a session is caught on
  `trace-flush`, writes nothing, and ends that thread, as does one raised while it drops what an abandoned session left;
  and one raised on the thread that calls the tracer to end the span is caught by `conclude` and dropped. No library
  code outside a test module catches an unwind. A test module may catch one to turn a panic of the code under test into
  a failure it reports itself, as the registry consistency check of `crates/core/src/parse.rs` does around the parser's
  debug assertions. The hook also implements the `HoldPanics` port of `crates/core/src/process.rs`, for a command that
  draws full screen: while the hold is on, the report of a panic on a thread the hook does not store for is kept, and is
  written to stderr, in the order raised, when the hold is released.
- A panic of a worker of `crates/core/src/fan_out.rs` is not one the hook stores. The hook installed before it writes
  its report of the panic to stderr as it happens, or, while the panic hold is on, keeps it and writes it at release.
  `fan_out` joins the worker and, once every other worker has finished, answers `InternalError::Panic` with the
  payload's text and no backtrace, so the error line names no location.
- A panic of a worker of `crates/core/src/dashboard/work.rs` is not one the hook stores either. It is reported as a
  `fan_out` worker's is, under the panic hold the dashboard takes. The loop joins the worker, which ends the session,
  and `dashboard::run` answers `InternalError::Panic` with the payload's text and no backtrace.

The width of `Termination` is checked by its unit test, and the ending of a panic that reaches `conclude` by the unit
tests of `crates/cli/src/main.rs`. The rest is checked in review, the absence of an unwind catch in library code outside
a test module included.

## Unsafe

In the library and the binary, `unsafe` appears in `crates/cli/src/interrupt.rs`, `crates/cli/src/trace.rs`,
`crates/cli/src/main.rs`, `crates/cli/src/terminal.rs`, and `crates/core/src/files.rs` alone. In `interrupt.rs` it is where the disposition of SIGINT is read and the handler is
installed, where the handler reads its state, writes its notice, and ends the process, and where its tests set the
disposition and raise the signal. In `trace.rs` it is the one block that removes the generic exporter variables from the
process environment, which is sound because `main` calls it while the process has one thread, and in its test module the
fixture that sets the disposition of SIGINT and raises the signal on itself. In `main.rs` it is the `getpwnam_r` call
that looks up a named user's home and the read of the record it fills, which is sound because the buffer is owned and
sized for the call, the result pointer is checked before the record is read, and `ERANGE` grows the buffer and retries;
it is also the call that asks the operating system for the number of the calling thread, for a held panic report. In
`terminal.rs` it is the `dup2` that points file descriptor 1 at the terminal for one query and gives it back. In
`files.rs` it is the `renamex_np` call of macOS. Each block carries a comment that states why it is sound. This is checked in review.

## Lint attributes

rustfmt and Clippy run with their defaults: the repository holds no configuration file for either, and no workspace lint
table. Warnings are denied by the gate's `clippy` step, which covers compiler and Clippy warnings of every package,
target, and feature; [development.md](../tooling/development.md#the-gates) has the step.

Seven items of the library carry `#[allow(dead_code, reason = "…")]` permanently: `Context`, `Invoked`, `RootOptions`,
`Registration`, `Entry`, `Topic`, and `TopicId`. The first five are contracts that command files fill, and command files
are discovered at build time, so a tree with no command or no alias reads only part of them and must still pass a gate
that denies warnings. `Topic` and `TopicId` hold fields that only the lookup of the `context` command reads, and
`eager_text` reads none of them.
`#[expect(dead_code)]` is never used on them, because the first command would turn the expectation into a failure.

One field carries the same attribute, for the same reason: `log` of `Diagnostics`, the borrow a command file hands a
domain entry that reports. An entry that writes only a notice reads the stderr handle alone, and the borrow keeps the
log for the entry that writes a record.

The `scripts` and `checks` modules carry no dead-code allowance: hook dispatch and the probe and lint runners use
every seam of `scripts` and both parsers of `checks`. The `hooks`
module is exercised through named facade re-exports and carries no module-wide dead-code allowance.

Items of the `dashboard` module and of `trace.rs` that a later epic is the first to use carry the same attribute, each
item its own, with a `reason` that names the epic that uses or removes it:

| Item                                            | Ended by                                                                   |
| ----------------------------------------------- | -------------------------------------------------------------------------- |
| `WorkKind::Matrix` and `WorkKind::Init`         | `epic:workspace-dashboard/agent-view`                                      |
| The roots `LOAD_AGENT_MATRIX` and `WS_INIT`     | `epic:workspace-dashboard/agent-view`                                      |
| `history::record`                               | `epic:workspace-dashboard/agent-view`                                      |
| `Severity::Information` and `Severity::Warning` | `epic:workspace-dashboard/agent-view` or `epic:workspace-dashboard/keymap` |
| `Fed::Action`                                   | `epic:workspace-dashboard/keymap`                                          |

One module carries the attribute for the whole of itself, on its `mod` line in `dashboard.rs`: `dashboard::keymap`,
until `session-keymap` of `epic:workspace-dashboard/keymap` builds the keymap into the session and removes it.

Beyond the items above, no other item of the library carries a lint attribute for code that nothing uses. Such code is
not written until something uses it, apart from shared seams landing before parallel changes.
