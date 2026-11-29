---
id: ws/pull
title: Pull matched worktrees and standalones
---

`winter-workspace ws pull [PATTERNS...]` fetches `origin` once for each project that has a matched worktree, as
`ws fetch` does, then integrates each matched worktree onto what it tracks. A worktree of a pinned project integrates
`origin/<main_branch>`. A worktree that tracks nothing, or an upstream that has not been fetched, is left alone as
`no_upstream`; that does not fail the run. It changes checkouts.

A project's refresh also fast-forwards its source checkout `projects/<name>` when that is on the main branch. A source
checkout on another branch is not moved and is reported as `source_checkout_warning`, which does not fail the run.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and no pattern means every worktree. Either
half may be a glob. A literal environment that does not exist is refused. Quote a glob so the shell does not expand it.
A matched worktree that is missing on disk, or is no git repository, is warned about and left out.

## Integration

Only a fast-forward is tried unless `--merge` or `--rebase` is given; `--ff-only` names the default, and at most one of
the three may be given. A merge or rebase that conflicts is aborted, so none is left in progress unless the abort itself
fails. A dirty checkout that would be overwritten is `dirty_blocked`; `--autostash` stashes its changes around the
integration and restores them. Where they cannot be restored they stay in the stash. A checkout with a merge, rebase,
cherry-pick, or revert in progress is `dirty_blocked` too: `--autostash` does not help there, so finish or abort the
operation with raw git.

## Standalones

`winter-workspace ws pull --standalone` pulls each standalone repository and takes no pattern;
`winter-workspace ws pull --all` does both. The two options cannot be given together. A standalone with no `ref` is
integrated onto what its branch tracks. A standalone pinned to a tag or a commit is held where it is. One pinned to a
branch is integrated onto `origin/<ref>`, and its lock record advances only when that was a fast-forward; with
uncommitted changes it needs `--autostash`. On a branch pin, stashed changes that cannot be restored after the
integration are only a warning: the result and the exit code stand, and the changes stay in the stash. Where the
integration of a branch pin ends in `error`, its stashed changes are not restored: the checkout looks clean, and
`git stash pop` in the standalone brings them back.

## Results

A refresh that fails is reported for its repository as `refresh_failed` and fails the run, and the checkouts are still
integrated on the refs already local. A fetch that fails is one, and so is a source checkout that is missing or is no
git repository, or whose main branch cannot be fast-forwarded. A failure of one checkout, a lock another process holds
among them, stops no other. The run exits 1 for a failed refresh, and for a checkout that is `diverged`, `missing_ref`,
`dirty_blocked`, `autostash_failed`, `abort_failed`, or `error`; for a standalone also for `no_upstream` and
`pin_error`. With nothing to pull the run says so and exits 0.

`--json` prints each event as one line of JSON: `target_missing`, `pull_started`, `refresh_failed`,
`source_checkout_warning`, one `repo_synced` per checkout with `scope`, `repo`, `result`, `commits`, `ahead`,
`behind`, and `pin_ref`, then `pull_completed` with `success`. With nothing to pull it prints no line, other than
`target_missing` for a target that is not there.
