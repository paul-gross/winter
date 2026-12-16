---
id: provision
title: Provision feature envs
---

`winter-workspace provision <PATTERNS>...` installs the dependencies, creates the resources, and loads the data of
each feature env the patterns select, with the commands the `[provision]` table of the workspace configuration
declares. A pattern is a feature env name or a glob, and holds no `/`. Provision a feature env before you run it.

## Stages and scopes

The stages run in this order: `dependency`, `resource`, `data`. Each handler has one scope, which fixes where its
commands start:

- `workspace`: the workspace root.
- `feature-environment`: the feature env, or its `project` directory when the handler names one.
- `feature-worktree`: the directory of every declared project repository in the feature env.

Workspace-scope handlers run once, before any feature env. Each feature env then runs its own handlers. Every command
is a fresh `sh -c` with the permissions of the caller; the directory is where it starts, not a limit on what it can
reach.

## Selection

The names given literally run first, sorted and once each, then the feature envs present that a glob matches. Globs that
match nothing print `No environments matched: <patterns>` and exit 0. When every selected feature env is missing, the
command exits 1 and runs nothing; otherwise the others run and each missing one is reported after them.

## Options

- `--stage <STAGE>` runs one stage in place of the three.
- `--destroy` runs each handler's `destroy`. `--reset` runs `reset`, else `destroy` then `apply`, else `apply`. Either
  needs `--stage` or `--name`.
- `--seed`, with `--stage resource`, applies the resource stage and then the data stage.
- `--name <SCOPE.NAME>` runs one named handler; the scope is `workspace`, `feature`, or `worktree`.
- `--dry-run` reports what would run, runs no command, and starts no service.
- `--json` prints one event per line.

A destructive action on a workspace-scope handler runs only under `--name workspace.<name>`, since every feature env
shares what it changes. Otherwise the handler is skipped with a warning. Nothing asks for confirmation.

## Required services

A stage whose handlers declare `required_services` checks them first: it starts only the named services that are not
running, waits for them, and leaves them running. The check goes through the active service providers, so in a
workspace with no provider configuration such a stage fails. `--no-service-check` skips the check, and
the result says so.

## Results and interrupts

The exit code is 0 when every stage succeeded and no selected feature env is missing, 1 on a failure or a refusal, and 2
on a usage error. A failed command ends the run of its feature env, and the others still run. A failed workspace-scope
handler leaves every feature env unattempted. A missing `project` directory, or scope variables that cannot be computed,
also stops what comes after. Nothing a handler did is undone. Ctrl-C waits for the running command, starts nothing more,
reports what was not attempted, and ends with the notice `aborted`, exit code 1. Under `--dry-run` it ends the command
at once.

To provision a feature environment named `clean`, use `winter-workspace provision -- clean`. The `--` passes `clean`
as an environment name rather than selecting the cleanup subcommand.

Read `winter-workspace context provision/clean` for running handlers' declared clean commands, and
`winter-workspace context safety` before you use `--destroy` or `--reset`.
