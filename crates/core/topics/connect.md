---
id: connect
title: Connect worktrees to a feature branch
---

`winter-workspace connect PATTERNS... FEATURE_BRANCH` makes each matched worktree follow `FEATURE_BRANCH` of
`origin`. The last argument is the branch; every one before it is a pattern. It writes git configuration only: nothing
is fetched, checked out, or pushed, and the branch need not exist anywhere.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it. Either half may be a glob. A literal
environment that does not exist is refused before anything is written. Quote a glob so the shell does not expand it.

## What is written

For the branch each worktree has checked out: `branch.<name>.remote=origin` and
`branch.<name>.merge=refs/heads/FEATURE_BRANCH`, then `push.default=upstream` in the repository, so that a plain `git
push` reaches the branch. That setting goes to the repository's shared configuration, which the source checkout and the
worktrees of every environment read. A detached worktree gets the settings of the branch named as its environment, stays
detached, and is warned about; a plain `git push` from it fails until that branch is checked out.

A pinned worktree is never connected; it is listed as skipped. A matched worktree that is missing on disk, or is no git
repository, is warned about and left out.

## Results

The first failure, of a read or a write, stops the run with exit code 1. What was already written stays: the result
names the failed worktree and those not attempted. In text those two rows are on stderr. Run the command again after
fixing the cause. A run that matches nothing exits 0.

`--json` prints one document with `patterns`, `feature_branch`, `connected`, `count`, `failed` (null when nothing
failed), `unattempted`, `skipped_pinned`, and `missing`.

A single argument, or an empty branch, exits 1 before anything is read; no argument at all is a usage error, exit
code 2.

Read `winter-workspace context disconnect` to remove an upstream.
