# Rust

The rules Rust is held to in the library, `crates/core/`, and the binary, `crates/cli/`. The architecture test and the
gates check some of them; the rest are checked in review.

## The library touches no process

The library returns values and the binary alone touches the process, as [structure.md](../architecture/structure.md)
describes. The architecture test scans every source under `crates/core/src/` as text, test modules and comments
included, and fails on any of these tokens, naming the file, the line, and the token:

| Area             | Forbidden tokens                                                             | Allowed only in                    |
| ---------------- | ---------------------------------------------------------------------------- | ---------------------------------- |
| Standard streams | `std::io::stdout`, `std::io::stderr`, `io::stdout(`, `io::stderr(`           |                                    |
| Printing         | `println!`, `eprintln!`, `print!`, `eprint!`, `dbg!`                         |                                    |
| Process exit     | `std::process::exit`, `process::exit(`                                       |                                    |
| Environment      | `std::env::var`, `std::env::vars`, `std::env::args`, `std::env::current_dir` |                                    |
| Foreground       | `tcsetpgrp`, `tcgetpgrp`                                                     |                                    |
| File system      | `std::fs`                                                                    | `files.rs`, the file port          |
| Process start    | `process::Command`                                                           | `programs.rs`, the program port    |
| Monotonic clock  | `Instant::now`                                                               | `programs.rs`                      |
| Sleep            | `thread::sleep`                                                              | `programs.rs`                      |
| Random draw      | `fastrand`                                                                   | `programs.rs`, `harness/skills.rs` |
| System calls     | `rustix`                                                                     | `programs.rs`, `files.rs`          |

What that means for a module:

- A command writes its result to the stdout handle of its `Context` through `crates/core/src/output.rs`, and reads the
  environment and the working directory from the `Context`.
- A domain module starts a program through the program port it is handed, `cx.programs`.
- Time comes from the program port. Service modules take their clock and sleep from the `ProviderHost` of
  `crates/core/src/services/host.rs`, and a provider takes them through `call.host`; provider and domain tests use
  scripted time. No other library code reads a clock or sleeps.
- Handing the terminal's foreground to a process group is the binary's alone: the library names neither call, the
  program port included. The port starts a terminal child and runs the claim the binary supplies; it never makes the
  claim itself.
- The library opens no socket and names or starts no async runtime. Which binary sources may,
  [binary.md](../architecture/binary.md) owns. This is checked in review.

## The binary starts no child

The program port starts, waits on, and signals every child, so the binary names none of those calls. The architecture
test scans every source under `crates/cli/src/` as text, test modules and comments included, and fails on `process::Command`,
`libc::fork`, `libc::posix_spawn`, `libc::waitpid`, `libc::waitid`, `libc::kill`, `libc::killpg`, and the `rustix`
process calls that fork, wait, or kill, naming the file, the line, and the token. A signal a process raises on itself is
no such call. A test of the binary starts its children through `invoke` of test-support.

## Diagnostics

A module reports a condition by handing a `Record` to `diagnostics::record` in `crates/core/src/diagnostics.rs`, with
the stderr handle and the `Log` of the invocation; that function alone decides whether and how the record is written. A
line that is not a log record, such as a drift warning, goes through `diagnostics::notice`, which writes it whatever the
threshold. No other module formats a log record or writes to the stderr handle. This is checked in review.

A domain entry that reports takes the `Diagnostics` its command file built from the `Context`. Work off the calling
thread builds its `Diagnostics` over a buffer or a line queue, with the invocation's `Log`, and the calling thread hands
what it wrote to `diagnostics::replay`; `services/observe.rs` and `services/logs.rs` do this. A task of
`crates/core/src/fan_out.rs` is handed `Log::DEFAULT`, so a task that writes a record builds its own `Diagnostics` with
the invocation's `Log`.

## Tracing

What the library knows of tracing is in `crates/core/src/trace.rs`: the settings, read from the environment snapshot,
the `CommandTracer` port, and the one rule that lays a trace context over a child's environment. Every child that
continues a trace (a nested CLI call, a provision handler, a hook, probe, or lint script) gets its context through that
rule. The binary implements the port; [binary.md](../architecture/binary.md) owns that adapter and how a failed tracer
ends nothing but tracing.

## Module files

A module `x` is `x.rs`, with its children in `x/`. The architecture test fails on any `mod.rs` under `crates/core/src/`.

## Errors

- An error type is a `thiserror` enum or struct that carries the values its message names. `InternalError` alone
  implements `Display` and `Error` by hand, because its variants hold a backtrace and the derive would use an unstable
  standard-library API for it.
- No `String` error crosses a module boundary.
- A fallible library function returns `Result<_, Termination>` by value, and `Termination` stays at most four words
  wide, as a unit test in `crates/core/src/termination.rs` checks. A variant holds an error type in a `Box`, boxed at
  the site that builds the ending, and otherwise holds scalars or one `String`. An error that is too large is never
  answered with a lint attribute or setting.
- A broken invariant of the parser is an internal failure built with `InternalError::unexpected`, never a usage error.
- No `unwrap`, `expect`, or `panic!` is applied to a value that comes from the user, a file, or a child process.

## Panics

- How a panic ends the invocation, and what a tracer's panic affects, is owned by
  [binary.md](../architecture/binary.md#startup-and-conclusion).
- No library code outside a test module catches an unwind. A test module may, to report a panic of the code under test
  as its own failure, as the registry check of `crates/core/src/parse.rs` does.
- A panic of a worker of `fan_out.rs` or of `dashboard/work.rs` is reported by the hook as it happens, and the joined
  worker is answered as `InternalError::Panic` with the payload's text and no backtrace.
- A command that draws full screen holds panic reports through the `HoldPanics` port of `crates/core/src/process.rs`;
  they are written to stderr, in the order raised, when the hold is released.

## Unsafe

`unsafe` appears only in these files, and each block carries a comment that states why it is sound:

- `crates/cli/src/interrupt.rs` — the SIGINT disposition, the handler, and its tests.
- `crates/cli/src/main.rs` — the `getpwnam_r` home lookup and the calling thread's id for a held panic report.
- `crates/cli/src/terminal.rs` — the `dup2` that points descriptor 1 at the terminal for one query, and the
  foreground, termios, and signal-mask calls that lend the terminal to a program and take it back.
- `crates/cli/src/trace.rs` — removing the generic exporter variables while the process has one thread, and a SIGINT
  test fixture.
- `crates/core/src/files.rs` — the macOS `renamex_np` call.
- `crates/core/src/programs.rs` — the `pre_exec` hooks of the two children it starts for a caller that supplies the
  descriptors: the one that makes an exchange's child the leader of a new session, and the terminal launch's, which
  maps the request descriptor to 3, marks every descriptor above it close-on-exec with `close_range(2)` or a bounded
  `fcntl(2)` loop, and calls the binary's foreground claim.

A new location is a design decision for review, not a local fix.

## Lint attributes

rustfmt and Clippy run with their defaults: the repository holds no configuration for either and no workspace lint
table. The gate's `clippy` step denies every compiler and Clippy warning; [development.md](../tooling/development.md)
has the step.

Code is not written until something uses it, so nothing carries a dead-code allowance except the command contracts:
`Context`, `Invoked`, and `RootOptions` in `context.rs`, `Registration` and `Entry` in `registry.rs`, and the `log`
field of `Diagnostics`; and the `plugin_manifest` readiness items that observer requirements have yet to read; and, until overview observers
call them, the one-shot scheduler's read-series paths in `dashboard/work.rs` (`replace_series`, `continue_series`,
`WorkKind::Read`) and the policy entries they use in `dashboard/work/oneshot.rs`, and the
`dashboard/observation.rs` module whose batches they send. Command files are discovered at build time, so a tree with
few commands reads only part of these contracts and must still pass a gate that denies warnings. They carry
`#[allow(dead_code, reason = "…")]`, never `#[expect(dead_code)]`, which the first command to read the field would turn
into a failure.
