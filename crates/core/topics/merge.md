---
id: merge
title: Merge a ref into matched worktrees and standalones
---

`winter-workspace merge TARGET... REF` merges one ref into each matched worktree. The ref is the last positional
argument, for example `winter-workspace merge alpha 'origin/{main}'`. It uses local refs only. Fetch first to merge
what is on `origin` now; see `winter-workspace context fetch`.

## The ref

`{main}`, `{master}`, and `{default}` in `REF` each stand for the main branch of the repository being merged
into, so one command merges a different branch in each project. Quote the braces. Any other token in braces refuses the
run before anything is changed; git's own `@{...}` is left as typed. A repository where the ref names no commit is
skipped and fails.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it. Either half may be a glob. At least one is
required unless `--standalone` is given. A literal environment that does not exist is refused. A matched worktree, or a
standalone, that is missing on disk, or is no git repository, is warned about and left out.

## How a worktree is merged

By default a worktree is fast-forwarded and nothing else: one that has diverged from the ref is left where it is.
`--merge` creates a merge commit there, and `--no-ff` creates one even where a fast-forward would do. `--ff-only` names
the default. At most one of the three may be given. A merge that conflicts is aborted and reported as diverged.

Git refuses a merge that would lose local changes, and the worktree is reported as blocked; a worktree that already has
a merge, rebase, cherry-pick, or revert in progress is reported the same way. `--autostash` saves local changes before
the merge and puts them back after it; when they cannot be put back, they stay in the stash.

## Pinned worktrees and standalones

Pinned worktrees are merged like the others. `--exclude-pinned` leaves them out and reports each as skipped, and
`--only-pinned` merges into them alone. The two cannot be given together.

`winter-workspace merge --standalone REF` merges into the standalone repositories and takes just the ref and
neither pinned option. `winter-workspace merge --all TARGET... REF` does the matched worktrees and the
standalones. A standalone whose `ref` is a tag or a commit is held: nothing is merged into it. One whose `ref` is a
branch is merged like any other, and `.winter/config.lock` is not written. A standalone whose `ref` names nothing fails.

## Results

The worktrees of one project are merged one after another, and repositories run at once; each is reported as it
finishes. A repository that fails does not stop the others. The run exits 0 when every target was fast-forwarded,
merged, up to date, held, or skipped as pinned, and 1 otherwise. With nothing to merge it says so and exits 0.

`--json` prints each event as one line of JSON: `target_missing`, `merge_started` with the `source_ref` as typed, one
`repo_merged` per target with `scope`, `repo`, `result`, `ahead`, and `behind`, then `merge_completed` with `success`.
`result` is `fast_forwarded`, `up_to_date`, `merged`, `diverged`, `skipped-missing-ref`, `dirty_blocked`,
`autostash_failed`, `abort_failed`, `held_pin`, `skipped_pinned`, or `error`. `ahead` and `behind` count a diverged
worktree or standalone and are 0 otherwise. No event holds the cause git gave for `autostash_failed`, `abort_failed`, or
`error`: it is written to stderr, with `--json` as without it.
