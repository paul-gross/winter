---
id: ws/status
title: The git state of worktrees, source checkouts, and standalones
---

`winter-workspace ws status [PATTERNS...]` shows the git state of the workspace: each environment's worktrees, the
project source checkouts under `projects/`, the standalone repositories, and the drift and orphans of the workspace. It
writes to no repository and fetches nothing unless `--fetch` is given.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and no pattern means every worktree. Either
half may be a glob. Quote a glob so the shell does not expand it. Patterns narrow the worktrees shown, and an
environment left with none is left out; the source checkouts, standalones, drift, and orphans are always those of the
whole workspace. A matched worktree that is missing on disk, or is no git repository, is warned about and has no row.

## The text

Each environment has a table of its worktrees: the branch, the upstream it tracks, the commits `+` ahead of and `-`
behind the main branch of `origin`, and the changed files. A detached worktree reads `(detached)`, a branch with no
commit `(unborn)`, and an upstream whose tracking ref git does not have `(not fetched)`. `Projects:` lists the source
checkouts that hold work or have drifted, with local-only commits and stashes among their counts, and `Standalones:` the
standalones. `Workspace:` appears only with drift or orphans; an orphan marked `!` would not be removed by `ws prune`.

## JSON

`--json` prints one document with `schema_version` 1 on one line: `environments`, each with its `index`, `port_base`,
`feature_branch`, and `worktrees`; `projects`; `standalones`; `workspace`; and `dashboard`.

## Fetching first

`--fetch` runs `winter-workspace ws fetch` for the projects of the matched worktrees before the snapshot, which also
fast-forwards a source checkout that is on its main branch, and no standalone is fetched. Its rows come before the
tables; under `--json` its events are lines of their own before the document.

## Exit code

- 0: nothing to report.
- 1: a matched worktree is dirty or missing, or a fetch of `--fetch` failed. Without patterns, also: a source checkout
  is behind, ahead, dirty, or drifted; a standalone is behind, ahead, dirty, missing, or unreadable; or the workspace
  has drift or orphans. A configuration that does not load also exits 1, with nothing on stdout.
- 2: the state could not be gathered, an unknown literal environment or patterns that match no worktree among the
  causes.

A worktree that is only ahead or behind does not change the exit code.
