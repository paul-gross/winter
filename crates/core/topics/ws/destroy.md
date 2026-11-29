---
id: ws/destroy
title: Tear down feature environments
---

`winter-workspace ws destroy <PATTERNS>...` removes the worktrees of each feature environment the patterns select,
its directory when nothing else is in it, its block in the workspace exclude file, and its port-offset index. It is
destructive: read what it keeps before you run it.

## Selection

Each pattern is an environment name or a glob (`*`, `?`, `[`), never `<env>/<repo>`. A literal name selects the
environment that has a directory or a recorded index, and names it even when the directory is gone. A glob matches the
environments present, those whose directory holds a project's worktree. Literal names are torn down first, then the
other glob matches, each group sorted by name.

A pattern that holds a `/`, a name that cannot be an environment (as `.`, `..`, or `projects`), and a literal that
names no environment each exit 1 before anything is done. Globs that select nothing print
`No environments matched: <patterns>`, under `--json` too, and exit 0.

## Confirmation

With more than one pattern, or any glob, the command prints `This will destroy <n> environment(s): <names>` and asks
`Continue?`, reading the answer from stdin, a pipe included. `y` or `yes` continues; `n`, an empty line, or the end of
input exits 1 with `aborted` and nothing done. One literal name never asks.

## Options

- `--force` does not ask, tears down a worktree that has uncommitted work, and gives git its own `--force`. That work
  is lost.
- `--dry-run` does not ask, and reports what would be removed and kept. It writes nothing. Without `--force` it
  refuses a dirty environment as the real run would.
- `--json` prints one event per line as it happens. It does not skip the question: when the command asks, the question
  is plain text ahead of the first event, so pair it with `--force` or `--dry-run`, or name one environment, to read
  events alone.

## What is removed and what stays

A worktree is removed only through `git worktree remove`, and only when it is a worktree of its source checkout under
`projects/`. Ignored files in a removed worktree go with it. Without `--force`, one worktree with uncommitted work
keeps the whole environment.

Everything else in the environment directory stays, and the directory with it: other files, clones, and worktrees of
anything else. The branch `<env>` of each source checkout stays, as do its stashes. Sibling environments, `projects/`,
and standalones are not changed. When a worktree cannot be removed, the directory, the exclude block, and the index stay.

## Exit codes and recovery

Environments are torn down one at a time, and each is attempted whatever an earlier one reported. The exit code is 0
when all succeeded and 1 when any failed; unsupported arguments exit 2. Human failures go to stderr.

After a failure, fix its cause and run the command again. After Ctrl-C, which exits 1 with `aborted`, run it again:
removed worktrees are not looked for, and an environment whose directory is already gone has its index released.

Read `winter-workspace context ws/init` to create an environment, and `winter-workspace context safety` before you run
a destructive command.
