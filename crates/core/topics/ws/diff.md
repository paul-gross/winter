---
id: ws/diff
title: Diff the worktrees
---

`winter-workspace ws diff [PATTERNS]...` prints one unified diff across the matched worktrees. It only reads: nothing is
fetched or written.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it. Either half may be a glob, and no pattern
means `*/*`. A literal environment that does not exist is refused. Quote a glob so the shell does not expand it. A
matched worktree that is missing on disk, or is no git repository, is warned about and left out.

## Modes

With no option the diff holds the changes that are not staged. `--staged` holds the staged changes. `--branch` holds the
commits since `HEAD` left `origin/<main>`, the main branch of the repository, as last fetched. Giving both options exits
1. An untracked file is in no mode.

## Results

Paths are written as `a/<repo>/...` and `b/<repo>/...`. Each diff is under a `=== <repo> ===` line, which under
`--branch` also counts the commits ahead; when more than one environment has a diff, each is named above its
repositories. A repository with an empty diff is left out, and under `--branch` so is a pinned one with no commit ahead.
When nothing is left, nothing is printed. A byte that is not UTF-8 is replaced, so such a diff does not apply.

`--no-headers` prints the diffs alone. The output of one environment applies with `git apply` from a copy of the
environment directory. A binary file is only noted as differing, so a diff that holds one does not apply.

`--json` prints one document with `patterns`, `mode`, `results`, and `missing`. Each result has `env` and `repos`, and
each repository `name`, `files_changed`, `insertions`, and `deletions`. A binary file counts no insertion or deletion.

The first git failure exits 1 and nothing is printed on stdout, so `--branch` fails in a repository that has no
`origin/<main>`.
