---
id: push
title: Push matched worktrees and standalones
---

`winter-workspace push [PATTERNS...]` pushes each matched worktree that has commits to `origin`, one repository at a
time. A worktree that is not pinned goes to the branch its own configuration tracks on `origin`, with `git push -u origin
HEAD:refs/heads/<branch>`; a worktree that tracks nothing on `origin` must first be connected to its upstream
branch, as described in `winter-workspace context connect`. A pinned
worktree is pushed with `git push origin`, which lands where its configuration says.

A worktree has commits when it is ahead of the branch it tracks. One that is not pinned also has them when the branch it
tracks is not there yet and it is ahead of `origin/<main>`, so a first push creates the branch. A worktree with nothing
to push is reported up to date and runs no push.

## Patterns and pinned worktrees

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and no pattern means every worktree. Either
half may be a glob. Quote a glob so the shell does not expand it.

Pinned worktrees are left out by default: one with commits is reported as skipped. Where only pinned worktrees of an
environment are selected and one of them has commits, the environment is reported as skipped and the run exits 1; where
none of them has commits, the run says nothing of it. `winter-workspace push --include-pinned` pushes
them with the others, and `winter-workspace push --only-pinned` pushes them alone. The two cannot be given together.

## The local copy

After a push, the local branch of the same name in `projects/<repo>` is fast-forwarded when it was at the commit the
remote branch was at before the push. A clean worktree that has it checked out, of any environment, is merged
`--ff-only`; with none, the branch alone is moved. It is skipped when it was elsewhere, whether it has commits of its own
or is behind (`not in sync`), when the worktree that holds it has a changed tracked file (`dirty`), and, as `ff failed`
with a warning, when it is being rebased or bisected, the worktree that holds it is gone, or git fails. A skip does not
fail the run.

## Standalones

`winter-workspace push --standalone` pushes each standalone repository that is ahead of what it tracks, and takes no
pattern and no pinned option. `winter-workspace push --all` pushes the matched worktrees and the standalones. A
standalone whose declared `ref` is a tag or a commit is held and not pushed. One that tracks nothing fails.

## Results

The run exits 1 when a repository failed or has no upstream, or an environment was skipped, after the whole result is
written. A target that is missing on disk, or is no git repository, is warned about and left out. Each push is bounded by `WINTER_GIT_TIMEOUT_S`
and attempted again when its failure is transient.

`--json` prints one document with `envs`, `standalone`, `skipped`, and `missing`. Each repository has `repo_name`,
`pushed`, `commits`, `error`, `local_ff`, and `status`: `pushed`, `up_to_date`, `failed`, `no_upstream`,
`skipped_pinned`, or `held_pin`.
