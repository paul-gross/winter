# Test support

`winter-workspace-test-support` is the package every test of the library, the binary, and the support package itself
builds on. It gives a test an isolated tree, a pinned environment for every child, a bounded process runner, git
fixtures, and a loopback trace collector. What a test may and may not do with them is in
[testing.md](../standards/testing.md).

## The isolated tree

`TempTree::new()` creates a root directory with the layout a test's workspace, remotes, and home live in. Its path is
canonical and made only of `A-Z a-z 0-9 / . _ -`.

| Entry                    | Use                                                                 |
| ------------------------ | ------------------------------------------------------------------- |
| `workspace/`             | The workspace directory, and the working directory of an invocation |
| `remotes/`               | Bare repositories, one `<name>.git` each                            |
| `home/`, `home/.config/` | `HOME` and `XDG_CONFIG_HOME`                                        |
| `cache/`                 | `XDG_CACHE_HOME`                                                    |
| `tmp/`                   | `TMPDIR`                                                            |
| `bin/`                   | First on `PATH`, for stand-in programs                              |
| `calls/`                 | What stand-in programs record                                       |
| `git-template/`          | Empty; `GIT_TEMPLATE_DIR`                                           |
| `gitconfig`              | `GIT_CONFIG_GLOBAL`                                                 |

Write a program the test will start with `TempTree::executable`, never with a write and a mode change of your own: a
file the test process had open for writing can fail to start with `Text file busy` while other test threads start
children. The helper refuses a path that is not below an entry of the root.

The tree is created in the system temporary directory, or in the one `WINTER_TEST_TMPDIR` names. Creation fails,
creating nothing, when that directory or any above it holds `.winter/config.toml` or `.git`, or is a git directory, so
no upward walk from inside a tree reaches a real workspace or repository. On a host whose temporary directory lies
inside one, set `WINTER_TEST_TMPDIR` elsewhere.

The tree is removed on drop. With `WINTER_TEST_KEEP=1` it is kept and its path printed to stderr.

`snapshot` and `snapshot_outside_git` read every entry below a directory into a map of `Found` values, the second
skipping git's own directories.

## The pinned environment

Every child the harness starts, git and the binary alike, gets exactly its tree's `PinnedEnv`: the child's environment
is cleared first, so nothing of the developer's reaches it. `crates/test-support/src/env.rs` holds the table. In short:

- `PATH` is the tree's `bin/`, the directory of the host's git, `/usr/bin`, and `/bin`.
- Home, configuration, cache, and temporary directories are the tree's own.
- Git reads only the tree's `gitconfig`, never prompts, and stops searching for a repository at the tree.
- Authors, committers, and dates are fixed; the time zone is UTC and the locale `C.UTF-8`.
- Colour is off, the terminal is `dumb` at 80 by 24, and tracing is off.

A test adds a variable with `PinnedEnv::set` and unsets a pinned one with `PinnedEnv::remove`. `PinnedEnv::variables` is
the snapshot handed to the program port or to `InProcess::pinned`.

## The process runner

`invoke` runs one `Invocation` to its end or its deadline and returns an `Observation`: both streams and the exit. A
non-zero exit is an observation, not a failure; an invocation that yields no observation is an `InvocationFailure`
carrying its kind and the output so far.

- The executable and working directory are absolute. Nothing is looked up on `PATH`, and no shell is involved.
- The child leads its own process group. On the deadline, and on every way out of `invoke`, unwind included, the group
  is killed and the child reaped. `TempTree::invocation` sets a 30-second deadline.
- Each stream is captured up to 8 MiB; a child that writes more is killed and the invocation fails.
- `invoke_with_stdout` gives the child a `StdoutFault` stdout that cannot be written.

`invoke` returns only after the child has ended, so it never offers a live-child handle.

## Git fixtures and the workspace builder

`Git` runs the host's git inside one tree, under the pinned environment and a 30-second deadline. Its repositories have
the same object ids on every host: SHA-1 objects, refs stored as files, and commit dates derived from how many commits
the tree already holds. A clone's remote is `https://fixture.invalid/<name>.git`, which the tree's `gitconfig` maps to
`remotes/<name>.git`, so no name is resolved.

`WorkspaceBuilder` builds a fixture workspace under `workspace/` from literal inputs: configuration files, remotes,
project clones, environment worktrees, and optionally a root repository. `rooted_workspace` builds the common case in a
tree of its own: a root repository, a configuration, and a seeded project per name. `workspace_path`,
`read_workspace_file`, and `workspace_git` take paths relative to the workspace, and `stand_in_git` writes a git that
comes before the host's on the pinned `PATH`. `StackedEnvs` holds a workspace with environments `lower` and `upper`
whose commits stack one on the other, for tests of moving one environment onto another.

### What the helpers guarantee

Every path a helper takes is checked, with symbolic links resolved, before the helper has any effect: until every path
of a call passes, nothing is written, removed, or made, and git is not started. A failing path is `GitError::Unconfined`
naming it, or an I/O error from `TempTree::executable`. The workspace builder's writes are held to the same check.

A fixture built from honest inputs has no effect outside its tree, on the tree's top-level entries, or on the network,
and the helpers refuse the escapes the documentation of `Git` lists. The check itself is in
`crates/test-support/src/tree.rs`.

They are not a sandbox. A test that deliberately builds a way out the list does not name is outside the guarantee; the
rule that a test touches nothing outside its tree binds its author. A defect of the helpers is an honest input that
escapes, or a listed escape that is not refused.

## The trace collector

`Collector` stands in for a trace collector: a listener on 127.0.0.1, on a system-chosen port, served by one thread in
the test process. It binds only loopback, resolves no name, and holds no file.

- `Collector::start` takes the `Answer` every request gets: a success, a given status, or one of the stalls that hold
  the connection open until the collector stops.
- `endpoint` is `http://127.0.0.1:<port>`, the address a client is given.
- The thread reads one HTTP/1.1 request per connection — request line, headers, and a `Content-Length` body — within
  five seconds. Anything else, such as a TLS handshake or a chunked body, counts in `connections` and adds no request.
- `requests` stops the collector and returns what it read, header names lower-cased. A connection made before the stop
  is still served for at most five seconds, so a client that keeps connecting cannot keep it alive. Dropping it stops it
  the same way; either joins the thread and frees the port.
- `RefusedEndpoint::hold` owns a loopback socket that is bound but never listens. A connection to its `endpoint` is
  refused, and the port is given to no other system-chosen bind, a `Collector` included, for as long as the value lives.
  Hold it until every child given the endpoint has ended.

A test of a time bound holds its peer until the subject has ended and never waits out a stall of fixed length: it stops
the collector only after the child ends, so a subject that waits on its peer fails at `invoke`'s deadline rather than
ending by itself.

`decode_export` reads a protobuf trace export body into a `ReceivedExport` — string resource attributes, the scope name,
and each `ReceivedSpan`. It is written by hand from the format's field numbers, so the package depends on no tracing
crate and a test compares an exporter's output against an independent reading. It skips fields it does not read and
errors on a message it cannot read through.

## A test that wants a span

The pinned environment turns tracing off with `OTEL_SDK_DISABLED=true`. A test that wants the binary to trace sets,
through `PinnedEnv::set`:

- `OTEL_SDK_DISABLED` to `false`;
- `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` to the endpoint of a `Collector` it started or a `RefusedEndpoint` it holds;
- `SSL_CERT_FILE` to a certificate file it wrote under its tree's `tmp/`.

The exporter reads its trust store when built, for `http` endpoints too, and with `SSL_CERT_FILE` set reads that file
instead of the host's. The file holds `crates/cli/tests/data/trust-root.pem`, compiled into the test: a self-signed
certificate whose private key was discarded. No test reads the committed file at run time or completes a TLS handshake,
so the certificate judges nothing. A test of a machine without certificates names an empty file instead, and tracing is
then unavailable. No test sets the certificate-directory variable.

The real exporter is built only in a child started through `invoke` under the pinned environment, never in a test
process, where it would read the developer's proxy, tracing, and certificate variables. Prefer the built binary as that
child, as `crates/cli/tests/trace.rs` does. Tracer tests in the test process go through `Tracer::with_exporter` with a
recording exporter that opens no socket.

## Recorded scenarios

The package's `scenario` module reads, builds, runs, and records the golden scenarios; it is owned by
[scenarios.md](../verification/scenarios.md).
