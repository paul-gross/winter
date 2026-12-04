# winter-workspace

This repository is the Rust source of the `winter-workspace` binary, the command-line tool that manages a Winter
workspace.

Before reading other repository files, open and read this repository's `AGENTS.md` from disk, even when its text is
already supplied by the harness. This establishes the checkout's current safety rules before planning or running work.
Then follow [context/index.md](./context/index.md).

## Standing rules

- Run `cargo dev gate slice` before handing a change over; run `cargo dev gate full` before a merge.
- Before searching for how to verify behavior, follow `context/index.md` → `context/verification/index.md` → the
  matrix. Follow applicable manual exercises as well as automated tests, and report their fixture, safety, and evidence
  approach.
- A command is one file under `crates/core/src/commands/`; no registry is edited.
- The library returns values; only the binary package touches process streams, environment, sockets, and exit,
  apart from the test sockets permitted by [testing.md](./context/standards/testing.md#the-trace-collector).
- Tests of the library, the binary, and the support package run in an isolated tree from
  `winter-workspace-test-support`; such a test never touches a real workspace, a real repository, the network, or
  anything else outside its tree; the only host programs it runs are git and the base system utilities on the pinned
  `PATH`, and nothing of the developer's own environment reaches it. The exhaustive exceptions are owned by
  [testing.md](./context/standards/testing.md#what-a-test-never-does); follow its
  [tier rules](./context/standards/testing.md#tiers) for permitted host checks and time control. No test resolves a name.
  The driver's own tests in
  `crates/dev/` test the tooling: those of the gates and of the architecture rules read the checkout and start Cargo,
  and those of the record command run in an isolated tree that holds a stand-in checkout, and start git and a stand-in
  executable there.
- Nothing in the repository starts the reference tool; `cargo dev record` alone is handed its path.
- The built binary, however it is started outside the tests and the gates, `cargo run` included, runs only with its
  working directory inside an isolated tree, a scratch workspace under a temporary directory, or a scratch copy of the
  checkout under a temporary directory, and only where no directory at or above the working directory holds a
  `.winter/config.toml` other than one made for the run; never in the checkout and never in a real workspace, because `init` writes into that directory, and other commands
  resolve the workspace upward from it and may change what they find: rewrite its configuration, reset its branches, or
  remove its directories. It is never installed, and never put on `PATH` under the name of the installed `winter`. The isolated tree is the one
  [testing.md](./context/standards/testing.md#the-isolated-tree) describes; a scratch workspace is a directory made for
  the run that holds a `.winter/config.toml` of its own.

## Routing

[context/index.md](./context/index.md) is the root of the context tree. Before searching source or tests, including
when only planning a change, follow its matching rows to the area indexes and their owning documents. Test planning
needs both architecture and standards; source examples do not replace that discovery.

| Area index                                                       | Read when                                                                                                    |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| [context/architecture/index.md](./context/architecture/index.md) | You locate or plan code or test scaffolding, add a command, module, error kind, or dependency, or ask what may depend on what. |
| [context/standards/index.md](./context/standards/index.md)       | You write or review Rust, or plan or write a test. |
| [context/tooling/index.md](./context/tooling/index.md)           | You set up a checkout, run a gate, or read a gate failure.                                                   |
| [context/index.md](./context/index.md) | You verify a feature or recovery behavior, state how a change is verified, or work on a recorded scenario; follow its verification route. |
