---
id: status
title: The git state of worktrees, source checkouts, and standalones
---

`winter-workspace status [PATTERNS...]` shows the git state of the workspace: each environment's worktrees, the
project source checkouts under `projects/`, the standalone repositories, and the drift and orphans of the workspace. It
writes to no repository and fetches nothing unless `--fetch` is given.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and no pattern means every worktree. Either
half may be a glob. Quote a glob so the shell does not expand it. Patterns narrow the worktrees shown, and an
environment left with none is left out; the source checkouts, standalones, drift, and orphans are always those of the
whole workspace. A matched worktree that is missing on disk, or is no git repository, is warned about and has no row.

## Nested workspaces

A worktree of a project declared `nested = true` holds a workspace of its own. For each such row, `winter-workspace
status --json` is run in the worktree, after the worktrees of every environment are probed and at most 8 at once, with
the `winter-workspace` found on `PATH`. A nested workspace that cannot be read is reported on its own row; the other rows and the
command go on.

In the text, each such row has a line under its environment's table, which counts the environments the nested workspace
holds and ends in `, dirty` and `, unpushed` where they hold, or says why it could not be read:

```text
<repo> (nested): 2 envs, dirty, unpushed
<repo> (nested): unreadable — <first line of the error>
```

## The text

Each environment has a table of its worktrees: the branch, the upstream it tracks, the commits `+` ahead of and `-`
behind the main branch of `origin`, and the changed files. A detached worktree reads `(detached)`, a branch with no
commit `(unborn)`, and an upstream whose tracking ref git does not have `(not fetched)`. `Projects:` lists the source
checkouts that hold work or have drifted, with local-only commits and stashes among their counts, and `Standalones:` the
standalones. Their `+` and `-` count commits against `origin/<main_branch>` for a source checkout, and against what its
branch tracks for a standalone. `Workspace:` appears only with drift or orphans; an orphan marked `!` would not be
removed by `prune`.

## JSON

`--json` prints one document on one line, with `schema_version` 1 and these members:

- `environments`: each with `name`, `index`, `port_base`, `feature_branch` (the branch of `origin` that its first
  unpinned worktree to follow one follows, or null), `extensions` (always empty), and `worktrees`.
- A worktree: `repo`, `branch` (null when detached), `upstream`, `main_branch`, and `pinned`. `ahead` and `behind` count
  commits against `origin/<main_branch>`; `tracking_ahead` and `tracking_behind` count them against `upstream`, and are
  0 when `tracking_ref_present` is false. `staged`, `unstaged`, and `untracked` count paths, and `dirty` counts each
  changed path once. `last_commit_subject` is null unless `ahead` is above 0.
- `nested`, only on the worktree of a project declared `nested = true`: `env_count` (the environments the nested
  workspace holds, null when it could not be read); `dirty` (an environment of it has a worktree with changes, or one
  holding a nested workspace that is dirty or unreadable); `unpushed` (it holds work that exists nowhere else: unpushed
  commits or branches in its environments, a worktree of one holding a nested workspace with `unpushed` work, local work
  in its source checkouts or standalones, or a standalone it does not report); and `error` (why it could not be read,
  else null). `dirty` and `unpushed` are false when `error` is set.
- `projects`: `repo`, `branch`, `ahead_origin` and `behind_origin` against `origin/<main_branch>`, `dirty`,
  `local_only_commits` (on a local branch and on no remote-tracking one), `stashes`, and `drift`.
- `standalones`: the same without `drift`, with `ahead_origin` and `behind_origin` against what the checked-out branch
  tracks.
- `workspace`: `root_path`, `extensions` (the standalones that act as extensions, from the configuration alone;
  a standalone that it or a project entry of the same name opts out with `extension = false` is left out), `orphans`
  (`kind`, `path`, `safe_to_remove`, `notes`), `drift_missing`, `drift_undeclared`, and `standalone_pins` (`name`,
  `ref`, `kind`, `locked_commit`, `head_commit`, `config_ref_drift`, `head_drift`).
- `dashboard`: `configured_layout` and `resolved_layout`.

## Fetching first

`--fetch` runs `winter-workspace fetch` for the projects of the matched worktrees before the snapshot, which also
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

A worktree whose nested workspace is dirty or unreadable counts as a dirty worktree. A worktree that is only ahead or
behind, and unpushed work in a nested workspace, do not change the exit code.
