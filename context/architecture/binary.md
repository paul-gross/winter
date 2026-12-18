# The binary

The binary, `crates/cli/`, is the process boundary: five files that bind the library to a real process and own every
thread, signal, socket, and terminal the library is not allowed to touch. The library side of the boundary is in
[structure.md](./structure.md).

## What belongs where

`crates/cli/build.rs` does one thing: it passes the ad-hoc signing link argument for `x86_64-apple-darwin`. It sits in the
build script, not in config `rustflags`, because the release tool sets `RUSTFLAGS`, which replaces them. It names no
stream, reads no file besides Cargo's own variables, and sets no other output.

Outside their test modules:

- `main.rs` alone names the process streams, reads the process environment, reads the password database (for a named
  user's home), and turns an ending into an exit code.
- `interrupt.rs` alone reads or changes a signal disposition, writes to a file descriptor by number, and ends the
  process without returning.
- `terminal.rs` alone transfers the foreground process group of the terminal and changes a signal mask, for the
  calling thread and around that transfer only. It starts, waits on, and signals no child.
- `trace.rs` alone removes a variable from the process environment, and starts the `trace-export` and `trace-flush`
  threads.
- `http.rs` starts the `http-client-init` thread.
- Sockets belong only to `trace.rs`, through its exporter, and `http.rs`, through its client.
- The clock is read by `main.rs` (when trace settings are read), `trace.rs` (span ends), `http.rs` (the request budget),
  and `terminal.rs` (event-wait deadlines).

The test modules of `interrupt.rs` and `trace.rs` start their own test executable as a fixture, which reads its
environment and writes to the process stdout. The test module of `http.rs` follows the HTTP adapter exception in
[testing.md](../standards/testing.md), which grants nothing to provider tests.

## Startup and conclusion

`main` installs the interrupt handler first, then the panic hook, then snapshots the arguments, working directory, and
environment. It reads the local UTC offset while the process still has one thread. It builds `Homes`, detects a
controlling terminal by whether `/dev/tty` opens, builds the tracer from the snapshot, and supplies the HTTP, terminal,
and panic-hold adapters through the `Invocation`.

`conclude` calls `run` inside an unwind catch, flushes stdout, writes the ending's diagnostic to stderr (with the
backtrace of an internal failure), has the tracer end its span, and answers the exit code. A panic on `conclude`'s
thread is not printed by the hook: it is stored and the invocation ends as an internal failure,
`Termination::Internal(InternalError::Panic { .. })`, with an error line on stderr and exit code 1. Its unit tests check
this. Panics of the trace threads are stored the same way. A panic on any other thread goes to the previous hook, except
while the library holds panics, when the hook keeps the report and `main` writes it on release.

## Interrupts

A process started with SIGINT ignored keeps it ignored for the whole run. Otherwise the handler notes every interrupt in
the one `Interrupts` value first. While a command defers interrupts, it then returns; otherwise it writes the aborted
notice to file descriptor 2 and exits with code 1, flushing nothing and exporting no trace. No other signal gets a
handler.

## Terminal

`TtyTerminal` opens `/dev/tty` and enters raw mode, the alternate screen, the hidden cursor, bracketed paste, and the
keyboard enhancement flag where supported. Each step is undone on drop and when a later step of `open` fails. Mouse
reporting is never enabled. crossterm writes its keyboard-enhancement query to file descriptor 1, so `terminal.rs`
points that descriptor at `/dev/tty` for the length of the query; nothing reaches whatever stdout was opened on. A
paste, a mouse event, a key release, and a key held with Super, Hyper, or Meta produce nothing, and the wait continues
for the rest of its timeout. No test opens `/dev/tty`.

The terminal is lent to a program the dashboard starts. Lend undoes the entered modes and saves the cooked settings and
the foreground group of the terminal, which is the dashboard's. It answers the descriptors the program gets: the
terminal as 0, 1, and 2, and 3, an unlinked private file in the temporary directory that holds the request, read-only
and rewound. `main.rs` resolves that directory from the environment snapshot (`TMPDIR`, else `/tmp`) and hands it to
`TtyTerminal`; `terminal.rs` reads no environment. The lend also answers the claim the program port runs in the
program's new group before it executes, which makes that group the foreground. Reclaim puts the dashboard's group back
in the foreground before it restores the saved settings or writes anything to the terminal, since a background process
that does either is stopped by SIGTTOU; SIGTTOU is blocked in the calling thread for the group transfer alone, in the
child as in the dashboard. It then drops what was typed during the loan, enters the modes again, and undoes the ones
entered if a later one fails. Dropping a terminal that is still lent restores the foreground first, then the settings.

## Tracing

`trace.rs` is the one source that names a tracing crate. With tracing off it builds nothing; with it on, it builds the
exporter and provider only when `run` announces a command.

The binary must never wait on export beyond a cap. When `conclude` ends the span, the `trace-export` thread takes the
span and provider, sends the one export request without retry, shuts down, and answers. The calling thread waits at most
100 ms; if the cap expires it abandons the thread, which ends with the process. Nothing may be added that waits for that
thread after the cap — no join, and no handle to the provider, exporter, or HTTP client whose drop runs on the calling
thread or in `main`. The exporter's own 100 ms timeout is no bound on the export.

A failed, unfinished, or panicked export, or an export thread that could not start, is reported as a failed export
through the invocation's log, preceded by the names of any configured headers that were not sent. An exporter that
cannot be built, including from an empty trust store, or that panics while building, leaves tracing unavailable and the
invocation otherwise unchanged.

When tracing is on, `main` removes the `OTEL_EXPORTER_OTLP_` variables from the process environment before the tracer
exists, because the exporter crate would read them; the snapshot keeps them. This is why every child process's
environment is built from the snapshot.

A session, started by the library with `session_started`, changes delivery: `trace-flush` takes the exporter, ended
spans are queued, and the queue is sent as one request every 5 s when non-empty. A failed flush drops its batch
silently. At conclusion `trace-flush` hands the exporter back and the command span is exported with what remains, under
the same 100 ms cap measured from the signal; on expiry, unsent batches are lost and one debug record says so. A
panicked flush ends `trace-flush` and the last batch goes out on `trace-export` under its own cap. If `trace-flush`
cannot start, the invocation has no session. The exporter and its client always drop on a trace thread.

## HTTP

The library's provider host delegates every HTTP request — URL, timeout, and explicit `Proxies` — unchanged to the
binary's `HttpGet`, opening no socket of its own. In-memory invocations get a refusing port, and `MemoryHost` scripts
replies. A test plan for an HTTP seam must prove delegation through the invocation-wide shared host, not just the host's
forwarding in isolation.

`http.rs` owns every transport detail: redirect policy, explicit proxies, raw redirect authorities (explicit default
ports included), a monotonic whole-request budget, Referer sanitization (suppressed on HTTPS-to-HTTP redirects), and
typed classification of client and TLS failures into `HttpError` without matching error text. Providers and the host own
none of it.

Each request builds its own client, and clients and proxy snapshots are never shared. The redirect loop publishes the
validated proxy for each hop to the client's matcher and disables idle connection reuse so that normalized-equal URLs
can change route. Client initialization runs on an `http-client-init` worker that never sends requests, serialized
process-wide, with the caller waiting only its remaining budget. On timeout the result channel disconnects and a late
client drops on the worker, which is never joined. A platform initializer that stalls forever keeps the one slot until
exit, so later requests time out instead of piling up workers.
