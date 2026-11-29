---
id: ws/checkout
title: Adopt a feature branch into an environment
---

`winter-workspace ws checkout ENV FEATURE_BRANCH` puts every worktree of the feature environment `ENV` on
`FEATURE_BRANCH` of `origin` and connects it, in one step. `ENV` is one environment by name, never a glob. A pinned
worktree is not a target: it is neither moved nor connected.

## What a worktree is moved to

A repository that has `origin/FEATURE_BRANCH` gets it: the result `reset-feature`. One that lacks it starts from its own
`origin/<main>`: the result `reset-main`. In both, the branch named `ENV` is created or moved there with
`git checkout -B`, the worktree is attached to it, `branch.<ENV>.remote=origin` and
`branch.<ENV>.merge=refs/heads/FEATURE_BRANCH` are written, and `push.default=upstream` is set in the repository.
`{main}` in `FEATURE_BRANCH` names the main branch of each repository.

Only refs the repository already holds are read. Nothing is fetched and nothing is pushed: run
`winter-workspace ws fetch` first to see a branch that is new on the remote.

## What is refused

Every worktree is checked before any is moved, and one refusal leaves them all as they were, with exit code 1:

- `refused-unknown-branch`, for every worktree, when no repository has `origin/FEATURE_BRANCH`.
  `winter-workspace ws checkout ENV FEATURE_BRANCH --new` starts the branch from each repository's main branch instead.
- `refused-missing-ref`: the repository has neither the branch nor its `origin/<main>`. Fetch first.
- `refused-dirty`: a tracked file has a change.
- `refused-abandonment`: `HEAD`, or the branch `ENV` when `HEAD` is elsewhere, holds commits that its upstream lacks,
  or that `origin/<main>` lacks when it has no upstream.
- `refused-untracked`: an untracked file is at, above, or below a path the target would write. An ignored file never
  refuses.

`winter-workspace ws checkout ENV FEATURE_BRANCH --force` bypasses the last three: changes are discarded, the commits
stay only in the reflog, and the files in the way are overwritten. It bypasses neither of the first two.

Ignored content is not protected, with or without `--force`: an ignored file or directory that stands where the target
has a tracked file or directory is overwritten or deleted, with everything in it. No check refuses this, and it cannot
be undone.

A `FEATURE_BRANCH` that is no branch name, such as `feat/x~1` or an empty one, is refused before any git call.

## A run that stops

Worktrees are moved one at a time. The first failure stops the run with exit code 1: the failed worktree is `failed`,
those after it are `unattempted` and untouched, and nothing is rolled back. The result tells what the failed worktree
kept, and the commit every moved worktree was on before, so that each can be put back by hand.

Fix the cause first, a failing `post-checkout` hook included: git runs it after it has moved the worktree. Then look at
the failed worktree with `git status`.

- It has no `previous`: its `HEAD`, branch, and tracking are as they were. git may still have updated its files; changes
  you did not make are those of the target, and `git reset --hard` there discards them. Then run the command again.
- It has `previous`: a pointer moved. If it is not on the branch `ENV`, or shows changes you did not make, put it there
  with `git checkout --force ENV`, which discards them. It may still track what it tracked before, and running the
  command again can then answer `refused-abandonment` for it. Connect it first with
  `winter-workspace ws connect ENV/REPO FEATURE_BRANCH`, naming the branch itself where you typed `{main}`, and then
  run the command again.

Do not use `--force` of `ws checkout` to get past a refusal of a stopped run: it drops the checks of every worktree.

## Results

The text is a table of `REPO` and `RESULT`, then the previous commits of the moved worktrees, then one closing line. A
worktree that is missing on disk, or is no git repository, is warned about and left out.

`--json` prints one document with `env`, `feature_branch`, `aborted`, `repos`, and `missing`. `aborted` is true when a
worktree was refused, and `repos` then holds the refused ones alone. Each repository has `repo_name`, `result`,
`previous` (`head` and `branch`, once its pointer moved, else null), `error` (on `failed`, else null), and `blocking`
(the paths in the way on `refused-untracked`, else null).

A missing argument is a usage error, exit code 2. This command never moves a single worktree to an arbitrary ref.
