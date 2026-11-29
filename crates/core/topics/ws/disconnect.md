---
id: ws/disconnect
title: Remove the upstream of worktrees
---

`winter-workspace ws disconnect PATTERNS...` removes the upstream of the branch each matched worktree has checked out.
It changes git configuration only: no branch, commit, or file is touched, nothing is fetched, and `push.default` stays.

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and either half may be a glob. A literal
environment that does not exist is refused before anything is changed. For a detached worktree the branch named as its
environment is the one disconnected.

A branch with no remote configured is left as it is and still listed as disconnected. A branch with a remote and no
merge ref, as a connect that failed halfway can leave, is refused by git, which stops the run: connect that worktree
again, then disconnect it. A pinned worktree is never disconnected; it is listed as skipped. A matched worktree that is
missing on disk, or is no git repository, is warned about and left out.

The first failure stops the run with exit code 1. What was already removed stays removed: the result names the failed
worktree and those not attempted. In text those two rows are on stderr. A run that matches nothing exits 0. No pattern
at all is a usage error, exit code 2.

`--json` prints one document with `patterns`, `disconnected`, `count`, `failed` (null when nothing failed),
`unattempted`, `skipped_pinned`, and `missing`.

Read `winter-workspace context ws/connect` to connect worktrees to a feature branch.
