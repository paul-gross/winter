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
standalones. Their `+` and `-` count commits against `origin/<main_branch>` for a source checkout, and against what its
branch tracks for a standalone. `Workspace:` appears only with drift or orphans; an orphan marked `!` would not be
removed by `ws prune`.

## JSON

`--json` prints one document on one line, with `schema_version` 1 and these members:

- `environments`: each with `name`, `index`, `port_base`, `feature_branch` (the branch of `origin` that its first
  unpinned worktree to follow one follows, or null), `extensions` (always empty), and `worktrees`.
- A worktree: `repo`, `branch` (null when detached), `upstream`, `main_branch`, and `pinned`. `ahead` and `behind` count
  commits against `origin/<main_branch>`; `tracking_ahead` and `tracking_behind` count them against `upstream`, and are
  0 when `tracking_ref_present` is false. `staged`, `unstaged`, and `untracked` count paths, and `dirty` counts each
  changed path once. `last_commit_subject` is null unless `ahead` is above 0.
- `projects`: `repo`, `branch`, `ahead_origin` and `behind_origin` against `origin/<main_branch>`, `dirty`,
  `local_only_commits` (on a local branch and on no remote-tracking one), `stashes`, and `drift`.
- `standalones`: the same without `drift`, with `ahead_origin` and `behind_origin` against what the checked-out branch
  tracks.
- `workspace`: `root_path`, `extensions`, `orphans` (`kind`, `path`, `safe_to_remove`, `notes`), `drift_missing`,
  `drift_undeclared`, and `standalone_pins` (`name`, `ref`, `kind`, `locked_commit`, `head_commit`, `config_ref_drift`,
  `head_drift`).
- `dashboard`: `configured_layout` and `resolved_layout`.

## Fetching first

`--fetch` runs `winter-workspace ws fetch` for the projects of the matched worktrees before the snapshot, which also
fast-forwards a source checkout that is on its main branch, and no standalone is fetched. Its rows come before the
tables; under `--json` its events are lines of their own before the document.

## Exit code

- 0: nothing to report.
- 1: a matched worktree is dirty or missing, or a fetch of `--fetch` failed. Without patterns, also: a source checkout
  is behind, ahead, dirty, or drifted; a standalone is behind, ahead, dirty, missing, or unreadable; or the workspace
  has drift or orphans. A pattern of the wrong shape, such as `a/b/c`, and a configuration that does not load also exit
  1, with nothing on stdout.
- 2: the state could not be gathered, an unknown literal environment or patterns that match no worktree among the
  causes. A `.winter/state.toml` that cannot be read is one of them, except under `--fetch`, where the fetch meets it
  first and it exits 1.

A worktree that is only ahead or behind does not change the exit code.
