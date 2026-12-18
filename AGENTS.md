# winter-workspace

This repository is the Rust source of `winter-workspace`, the command-line tool that manages a Winter workspace.

## Standing rules

- Run `cargo dev gate slice` before handing a change over, and `cargo dev gate full` before a merge.
- The built binary, a distribution build included, never runs in this checkout or in a real workspace. `init` writes into its working directory, and
  every other command finds its workspace by walking up from there and may rewrite configuration, reset branches, or
  remove directories in what it finds. Outside the tests and gates, start it by its path, from a scratch workspace or a
  scratch copy of the checkout under a temporary directory, where nothing at or above the working directory holds a
  `.winter/config.toml` other than one made for the run. Never install it or put it on `PATH` as `winter`. Release tests install only into the isolated CI tap or temporary
  launcher homes.
- Tests run inside an isolated tree from `winter-workspace-test-support` and never reach a real workspace, a real
  repository, the network, or the developer's environment. [testing.md](./context/standards/testing.md) owns the rule
  and its exceptions.

## Where to read next

[context/index.md](./context/index.md) routes to everything else. Follow it before planning, building, reviewing, or
verifying a change; reading the source is not a substitute for it.
