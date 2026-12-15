---
id: env/reset
title: Reset one feature environment to its main baselines
---

Run `winter-workspace env reset alpha --dry-run` to preflight and preview resetting the non-pinned worktrees of one
existing feature environment. Each worktree's target is its repository's local `origin/{main}` ref, where `{main}`
is the configured main branch. Both preview and application require Git with `--no-lazy-fetch` (Git 2.45 or
newer). The command never fetches. If a partial clone lacks a target file's contents, preflight refuses the
entire reset. Make the missing objects available locally before retrying.

Preflight checks all non-pinned worktrees before changing any. It refuses missing or unsafe checkouts, branches other
than the environment's own branch, Git operations or locks, tracked changes, unpublished commits, and untracked or
ignored paths that would be overwritten. A commit is considered published if reachable from a locally recorded
branch on `origin`, even if that branch is different from the configured main branch. Only direct remote-tracking
refs count. The branch update verifies the previous tip, the target, and the ref used to establish publication
together. If a fetch moves that ref before the update, inspect the report before retrying. Preflight also
refuses a reset that would change a submodule. If current or target attributes select a configured Git filter
for a tracked path, the command refuses rather than running the filter. A filter installed for unrelated paths
does not by itself prevent a reset.

Run `winter-workspace env reset alpha` to apply the reset and remove upstream tracking. It resets the environment
branches, indexes, and tracked files to their respective baselines, leaving pinned worktrees and noncolliding untracked
files alone. Each environment branch stays checked out throughout the update. The command runs no Git clean,
provision handlers, or service controls. If application fails, earlier resets
remain in place and the failing worktree may also have changed. Later worktrees are not attempted.

Add `--json` for one document with the environment, dry-run flag, overall success, whether preflight aborted the run,
and per-repository status, target ref, commits, and errors where available.

Before retrying, check the failing repository's `status` and `detail`:

- `tree-update-failed`: inspect the index and tracked files for partial changes.
- `ref-update-failed`: the index and tracked files reached the target, but the branch may still point to
  `previous`. Compare `git rev-parse HEAD` with `previous` and `target_commit`, and inspect `git diff --cached`
  before deciding which changes to keep.
- `disconnect-failed`: the reset completed. Check the branch's remote and merge settings for remaining tracking.

Read `winter-workspace context safety` before applying the reset. To reset selected worktrees to an explicit ref
instead, see `winter-workspace context reset`.
