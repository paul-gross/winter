---
id: doctor
title: Check the workspace and report each result
---

`winter-workspace doctor` checks the workspace and reports one result for each thing it checked. It repairs nothing: a
check only reads, and a remediation is text that names the command to run, never something doctor runs.

Each result has a source, a name, a status, a message, and a remediation that may be absent. The status is `pass`,
`warn`, or `fail`. Only a `fail` makes the command exit 1; warnings alone exit 0.

## What it checks

The sources run in this order, and the results of one source stay together:

1. `core`: the `git` binary, `.winter/config.toml`, each project and standalone repository, each env's worktrees, the
   extension symlinks, and the `AGENTS.md` shim.
2. `port`: the port configuration invariant and the registry against the env directories.
3. `env-vars`: each `[env.<name>.vars]` band that names an env that does not exist.
4. `project`: the `doctor` probe of the workspace, when it declares one.
5. Each adopted extension, under its prefix or name: its `doctor` probe and its manifest.
6. `service-<backend>` or `services`: the checks of each service provider.
7. `provision`: the manifest of each `[provision]` handler.
8. `skills`: whether each harness discovers the workspace and extension skills.
9. `agents`: the agent copies, the uniqueness of agent names, and the targets of agent model overrides.

The core Git check covers general availability. A pass does not guarantee support for `env reset`, which needs
`--no-lazy-fetch` (Git 2.45 or newer).

Under `adopt_extensions = "none"` the extension probes and the agent rows are left out, and only the workspace skill rows
remain.

## Report

The human report groups the results by source, one line each: a glyph, the name, and the message. A failed result with a
remediation prints it on the next line after `→`. A footer closes the report: `✓ <total> pass` or
`! <warns> warn / <total> total` on stdout, and `✗ <fails> fail / <warns> warn / <total> total` on stderr.

## Options

- `--json` prints one event per line instead of the report: `started`, then one `probe_result` for each result with
  `source`, `name`, `status`, `message`, and `remediation` (`null` when absent), then `finished` with `total`, `fails`,
  and `warns`. No footer is printed.

A configuration that does not load, or a directory outside a workspace, prints its error on stderr and nothing on stdout.
