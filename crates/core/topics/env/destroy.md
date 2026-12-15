---
id: env/destroy
title: Tear down feature environments
---

`winter-workspace env destroy <PATTERNS>...` runs the `destroy` of the data handlers and then of the resource handlers
that the workspace declares under `[provision]` for each feature environment the patterns select, stops its services,
runs eligible adopted extensions' `on_env_destroy` hooks, then removes its worktrees, its directory when nothing else is in
it, its block in the workspace exclude file, and its port-offset index. It is destructive: read what it keeps before
you run it.

## Selection

Each pattern is an environment name or a glob (`*`, `?`, `[`), never `<env>/<repo>`. A literal name selects the
environment that has a directory or a recorded index, and names it even when the directory is gone. A glob matches only
the configured environment aliases and the names with a recorded index, and of those the ones whose directory holds a
directory named as a declared project, whether or not it is a worktree. Literal names are torn down first, then the
other glob matches, each group sorted by name.

A pattern that holds a `/`, a name that cannot be an environment (as `.`, `..`, or `projects`), and a literal that
names no environment each exit 1 before anything is done. Globs that select nothing print
`No environments matched: <patterns>`, under `--json` too, and exit 0.

## Confirmation

With more than one pattern, or any glob, the command prints `This will destroy <n> environment(s): <names>` and asks
`Continue?`, reading the answer from stdin, a pipe included. `y` or `yes` continues; `n`, an empty line, or the end of
input exits 1 with `aborted` and nothing done. One literal name never asks.

## Options

- `--force` does not ask, tears down a worktree that has uncommitted work, or whose nested workspace holds uncommitted
  or unpushed work, gives git its own `--force`, and passes `--force` to the destroy of each nested environment. That
  work is lost.
- `--no-provision-teardown` skips the `destroy` of the provision handlers. The services are still stopped.
- `--strict` keeps the environment when a provision teardown fails: the failure is reported, the run of that
  environment stops before its services are stopped, and its worktrees, exclude block, and index stay. Without it, the
  failure is reported, the environment's exit is 1, and the teardown goes on. A failing environment hook also stops
  that environment with its worktrees, directory, exclude block, and index kept. Earlier teardown effects remain.
- `--dry-run` does not ask, and reports what would be removed and kept. It writes nothing, runs and lists no
  `on_env_destroy` hook, and it lists each provision handler that would run as `would_provision_teardown`. It refuses
  as the real run would: a nested workspace that cannot be read, with `--force` too, and without it a dirty environment
  or nested work. Ahead of the worktrees, it names each nested environment that would be destroyed and each nested
  workspace whose services would be stopped, those that bind a service provider (see
  [Nested workspaces](#nested-workspaces)). It runs nothing in a nested workspace beyond the status read.
- `--json` prints one event per line as it happens. It does not skip the question: when the command asks, the question
  is plain text ahead of the first event, so pair it with `--force` or `--dry-run`, or name one environment, to read
  events alone.

## Nested workspaces

Before anything is removed, the status of every nested workspace in the environment (a worktree of a project declared
`nested = true`) is read with `winter-workspace status --json` in it, using the `winter-workspace` found on `PATH`. Without `--force`, work that the removal would delete
keeps the environment. A child environment with uncommitted work is listed among the dirty worktrees as
`<repo> (nested: <envs>)`. A second refusal, `<repo> (nested: <where>)`, names the unpushed work of the child's
environments, and what the child's source checkouts and standalones hold: uncommitted changes, which are not in the
dirty list, commits ahead of `origin` or local only, stashes, and any of these whose state the child does not report.
To keep such work, commit and push it, or move it out of the worktree.

A nested workspace that cannot be read keeps the environment, with `--force` too. Its error says why; the others are
still read.

After the refusals, and before anything is removed, each nested workspace is retired, one command at a time. Each of its
environments is destroyed by its own `winter-workspace env destroy <env>`, which is given `--force`, `--strict`, and
`--no-provision-teardown` when the parent's destroy was, and every one is attempted. When all of them succeed, `winter-workspace service down workspace` runs in each nested workspace that binds a service
provider: one that holds `.winter/config/service-<backend>/config.toml`, or its old
`.winter/config/winter-service-<backend>/config.toml`, for `docker`, `process-compose`, or `tmux`. When none of these is
found and one cannot be looked at, as under a directory that cannot be searched, the stop counts as failed, and so does
the preview of `--dry-run`.
A failure of either keeps the environment, its exclude block, and its index, with `--force` too. What a nested workspace
has already destroyed or stopped stays so.

## Provision teardown

Before the services are stopped, the `destroy` of each data handler runs, and then that of each resource handler, that
`[provision]` declares for the scope of the feature environment. Handlers of the workspace scope never run: each is
warned of. An unreadable `[provision]` table fails the environment's provision teardown, once for each of data and
resource. Run it with `--no-provision-teardown` to skip all of it.

## Services

Before any worktree is removed, the environment's services are stopped in every active service provider. Services of the
workspace scope keep running. A stop that fails, or a provider configuration that is refused, is a warning on stderr
that starts `stopping services —`; the environment is still destroyed. An environment with no recorded index is warned
of too, and its providers are called without an index or a port base. An interrupt noted during the stop ends the run
with `aborted`, before any provider state or worktree of that environment is removed.

An environment whose directory is already gone has no service stopped, and its index is released all the same. Run
`winter-workspace service down <env>` before this command to stop what it still runs.

The state a provider holds for the environment is removed when every stop of that provider succeeded, and then
`<env>/.winter` when nothing is left in it. A provider that failed keeps its state, so that its logs remain. State that
cannot be removed fails that environment, and the teardown goes on. So does state that is outside the environment
directory, or that a symbolic link below it leads to, as when `<env>/.winter` is one: it is kept.

`--dry-run` stops no service and does not list the stop; it may list `.winter` as keeping the directory.

## Environment hooks

After the services are stopped and before any worktree is removed, each eligible adopted extension's `on_env_destroy` hook runs,
one at a time in extension order, in `<root>/<env>` while its worktrees still exist. It gets `WINTER_ENV`,
`WINTER_ENV_INDEX`, and `WINTER_PORT_BASE`. The index is the one the registry records for the environment, or else the
one `winter-workspace env index <env>` suggests. A hook that fails to start or exits non-zero fails that environment,
whose exit is then 1, and stops no other hook. Without `--strict`, the teardown continues, and the worktrees, the
directory, the exclude block, and the index go as they would have. With `--strict`, they stay.

An extension is ineligible for every lifecycle hook when its manifest has a top-level `orchestrate_services` key,
regardless of value, or a `service` entry within the `[provides]` or `[implements]` table. This legacy registration
suppresses hooks because built-in services own their lifecycle. Other entries in those tables alone do not suppress
hooks, and other valid contributions of a registered extension remain readable.

No hook runs for an environment that a refusal, a nested workspace, or a `--strict` provision teardown failure keeps, or
whose directory is already gone.

## What is removed and what stays

A worktree is removed only through `git worktree remove`, and only when it is a worktree of its source checkout under
`projects/`. Ignored files in a removed worktree go with it. Without `--force`, one worktree with uncommitted work
keeps the whole environment.

Apart from provider state, everything else in the environment directory stays, and the directory with it: other files,
clones, and worktrees of anything else. The branch `<env>` of each source checkout stays, as do its stashes. Sibling
environments, `projects/`, and standalones are not changed. When a worktree cannot be removed, the directory, the
exclude block, and the index stay.

## Exit codes and recovery

Environments are torn down one at a time, and each is attempted whatever an earlier one reported. The exit code is 0
when all succeeded and 1 when any failed; unsupported arguments exit 2. Human failures go to stderr.

After a failure or Ctrl-C, which exits 1 with `aborted`, fix the cause and run the command again with the environment's
literal name. A glob may no longer match it, once its project directories are gone, and then reports no match and exits
0. The new run warns of each project whose worktree is `missing on disk`, and releases the index of an environment whose
directory is already gone.

The index is released also when the exclude block could not be stripped. If the directory is gone too, the name is then
unknown: remove its `winter-dir/<env>` block from the workspace exclude file by hand.

A directory removed by anything but git leaves its worktree registered, and this command does not drop that record, so
a later `winter-workspace env create <env>` fails with `missing but already registered worktree`. Run `git worktree prune`
in each source checkout under `projects/` first.

Read `winter-workspace context env/create` to create an environment, and `winter-workspace context safety` before you run
a destructive command.
