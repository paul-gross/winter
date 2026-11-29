---
id: ws/clean
title: Remove untracked files from worktrees
---

`winter-workspace ws clean <PATTERNS>...` removes the untracked files and directories of each worktree the patterns
select, as `git clean -fd` does. It is destructive and cannot be undone: nothing it removes can be brought back, so run
it with `--dry-run` first.

Ignored files stay, and so does a repository nested inside a worktree. Changes to tracked files are not touched. It is
not the `clean` that tears down what a feature environment's resources provisioned.

## Selection

Each pattern is `<env>/<repo>`, either half a glob, and a bare `<env>` takes every worktree of the environment. A pinned
worktree is never cleaned, even when a pattern names it. A matched worktree that is not there is warned about and
skipped. An environment named literally that does not exist is refused with exit 1.

## Confirmation and options

Every worktree is listed before any is cleaned. When there is something to remove, the command prints every path of each
worktree, says that this cannot be undone, and asks `Continue?`, also for one worktree, reading the answer from stdin, a
pipe included. `n`, an empty line, or the end of input exits 1 with `aborted` and nothing removed.

What is removed is what is untracked at the removal, so a file created after the listing goes too. The report of the
run, not the listing, says what was removed.

- `--force` does not ask.
- `--dry-run` does not ask, lists what would be removed, and removes nothing.
- `--json` prints one event per line, as below. It cannot ask, so it needs `--force` or `--dry-run`.

## Results and recovery

Each path is written as git prints it: a directory ends with `/`, and a name that holds unusual characters is quoted.
Each worktree's paths are written as soon as it is cleaned. With no worktree left, the text says `No worktrees matched`;
with nothing untracked, `Nothing to clean`.

`--json` writes, in this order:

- `target_missing`, one per matched worktree that is not there, with `env`, `repo`, and `reason`.
- `clean_started` with `dry_run`.
- `repo_clean`, one per worktree reached, with `env`, `repo`, `count`, and `paths`, an empty one included.
- `clean_completed` with `success` and `total`, and, when the run stopped, `failure` with `env`, `repo`, `message`, and
  `unattempted`.

Every worktree is listed first. When git fails on one in that listing, the command ends with git's error alone, and
nothing is removed.

Worktrees are then cleaned one at a time. When git fails on one, the run stops there and reports it and the worktrees
not reached, which are not touched: the paths listed for it and for those before it are gone for good. Under
`--dry-run` a failure of the second listing stops the run the same way, and nothing is gone. Fix the cause, then run
again.

The exit code is 0 when every worktree was cleaned, or listed, and 1 on a failure or a declined question; unsupported
arguments exit 2.

Read `winter-workspace context safety` before you run a destructive command.
