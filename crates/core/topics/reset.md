---
id: reset
title: Move worktree branches to a ref
---

`winter-workspace reset <PATTERNS>... <REF>` runs `git reset` to `REF` in each worktree the patterns select. It is
destructive under `--hard`: read what it loses before you run it.

What a branch follows is kept, and a detached `HEAD` stays detached. Unlike `checkout`, it adopts no branch and
switches none.

## Selection

Each pattern is `<env>/<repo>`, either half a glob, and a bare `<env>` takes every worktree of the environment. The last
argument is `REF`, so at least one pattern comes before it. A pinned worktree is never moved, even when a pattern names
it. A matched worktree that is not there is warned about and skipped. Patterns that leave no worktree exit 0: the text
says `No worktrees matched`, and `--json` writes no `repo_reset`.

In `REF`, `{main}`, `{master}`, and `{default}` each stand for the main branch of that repository, as in
`origin/{main}`. Nothing is fetched: run `winter-workspace fetch` first to reset to a remote's latest.

## Modes

Give at most one:

- `--soft` moves the pointer and keeps the index and the files.
- `--mixed`, the default, also resets the index, and keeps the files.
- `--hard` also resets the index and every tracked file. Uncommitted changes to tracked files are lost. Anything
  untracked or ignored that stands where `REF` has a tracked file or directory is removed or overwritten: an untracked
  directory where `REF` has a file is deleted with every file in it. No check refuses this, and it cannot be undone.
  Untracked files that are not in the way stay.

## Checks before anything moves

Every worktree is checked first, and one refusal keeps all of them where they are:

- `refused-ambiguous-sha`: `REF` is 4 to 40 hexadecimal digits and there is more than one worktree. One commit id cannot
  be meant for several repositories. Target one worktree, or name a branch as `refs/heads/<name>`.
- `refused-missing-ref`: `REF` does not resolve in that worktree. A full 40-digit id the repository does not hold, and a
  name of a tree or a file, as `HEAD:README`, pass this check.
- `refused-dirty`, `--hard` only: tracked files have changes.
- `refused-abandonment`, `--hard` only: the current branch has commits its upstream lacks, or, with no upstream, that
  `origin/<main>` lacks. This refuses even when `REF` holds those commits.

## Confirmation and options

A `--hard` reset of more than one worktree prints `This will hard-reset <n> worktree(s): <env>/<repo>, ...` and asks
`Continue?` before any check, reading the answer from stdin, a pipe included. `n`, an empty line, or the end of input
exits 1 with `aborted` and nothing done.

- `--force` does not ask, and skips the dirty and abandonment checks. The other two refusals stand.
- `--dry-run` does not ask, runs every check, and moves nothing. It reports `reset` for a `REF` that passes the checks
  and names no commit, which the real run reports `failed`.
- `--json` prints one event per line, as below. It does not skip the question: when the command asks, the question is
  plain text ahead of the first event.

## Results and recovery

`--json` writes, in this order:

- `target_missing`, one per matched worktree that is not there, with `env`, `repo`, and `reason`.
- `reset_started` with `ref` as typed, `mode`, and `dry_run`.
- `repo_reset` with `env`, `repo`, `result`, `ref`, `previous`, and `error`. `result` is `reset`, `failed`,
  `unattempted`, or one of the refusals above. `ref` is the expanded ref, empty on a refusal. A refused run has one for
  each refused worktree only.
- `reset_completed` with `success`.

Worktrees are moved one at a time. Each moved one is reported with the commit `HEAD` named before, as `previous`: reset
to it, one worktree at a time, to undo. Uncommitted changes a `--hard` reset discarded cannot be brought back.

When git fails on a worktree, it is `failed`, those after it are `unattempted`, and those already moved stay moved.
Nothing is rolled back. Fix the cause, then run again naming only the `failed` and `unattempted` worktrees, each as
`<env>/<repo>`. Do not repeat the first patterns: a relative `REF`, such as `HEAD~1`, would move those already moved a
second time. After an interrupted run, check where each `HEAD` is before running again.

The exit code is 0 when every worktree was reset, or would be, and 1 on a refusal, a failure, or a declined question;
unsupported arguments exit 2.

Read `winter-workspace context safety` before you run a destructive command.
To reset a whole feature environment to its configured main baselines and disconnect it, see
`winter-workspace context env/reset`.
