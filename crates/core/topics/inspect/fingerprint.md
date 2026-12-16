---
id: inspect/fingerprint
title: Print the content digest of the workspace definition
---

`winter-workspace inspect fingerprint` prints one 64-character hexadecimal digest of the tracked content of the
workspace repository and of each standalone repository, with the standalones' names. Uncommitted changes to tracked
files count; untracked files, history, and where a repository was cloned from do not, nor do `projects/` and the
feature environments. Two checkouts of one definition have one digest.

A standalone that is not checked out, and a git call that fails, end the command with exit code 1. It reads no network,
and no checkout or index is changed: its only writes to a repository are unreferenced objects. Its scratch index is
made under `TMPDIR`, or `/tmp` when that is unset or empty, and removed afterwards.

`winter-workspace inspect fingerprint --json` prints one document with the `digest` and, for the workspace and for each
standalone, its `name`, `commit`, `tree`, and `dirty`.
