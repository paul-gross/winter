---
id: ws/diff
title: Diff the worktrees
---

`winter-workspace ws diff [PATTERNS]...` prints one unified diff across the matched worktrees. It only reads: nothing is
fetched, and no file of a repository is written, its index included.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it. Either half may be a glob, and no pattern
means `*/*`. A literal environment that does not exist is refused. Quote a glob so the shell does not expand it. A
matched worktree that is missing on disk, or is no git repository, is warned about and left out.

## Modes

| Option     | `mode` in `--json` | The diff holds                                                                                |
| ---------- | ------------------ | --------------------------------------------------------------------------------------------- |
| none       | `uncommitted`      | The changes that are not staged.                                                              |
| `--staged` | `staged`           | The staged changes.                                                                           |
| `--branch` | `branch`           | The commits since `HEAD` left `origin/<main>`, the repository's main branch, as last fetched. |

Giving both options exits 1. An untracked file is in no mode.

## Results

Paths are written as `a/<repo>/...` and `b/<repo>/...`. Each diff is under a `=== <repo> ===` line, which under
`--branch` also counts the commits ahead; when more than one environment has a diff, each is named above its
repositories. A repository with an empty diff is left out, and under `--branch` so is a pinned one with no commit ahead.
When nothing is left, nothing is printed.

`--no-headers` prints the diffs alone. The output of one environment applies with `git apply` from a copy of the
environment directory. To keep it so, a rename or a copy is written as whole files deleted and added, and your git
settings for colour, external diff programs, text conversion, submodule format, and context lines are not used. Two
things do not apply: a binary file, which is only noted as differing, and a file with an unresolved merge conflict,
which is shown in the form git gives it.

`--json` prints one document with `patterns`, `mode`, `results`, and `missing`. Each result has `env` and `repos`, and
each repository `name`, `files_changed`, `insertions`, and `deletions`. A binary file counts no insertion or deletion,
and a renamed file counts once where git detects the rename.

The first git failure exits 1 and nothing is printed on stdout, so `--branch` fails in a repository that has no
`origin/<main>`.
