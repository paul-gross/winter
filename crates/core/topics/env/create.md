---
id: env/create
title: Create or reconcile one feature environment
---

Run `winter-workspace env create alpha` to create or reconcile the feature environment `alpha`. The name identifies
the environment, its directory `<root>/<env>`, and its branch. It is one path component that does not start with `.`
and is a valid Git branch name, other than `workspace`, `projects`, and the first directory of a declared standalone.
The command loads configuration, checks the name, and reads `.winter/state.toml` before any Git call or write.
`--json` prints one event per line as it happens.

## Order and effects

1. Record the environment's port-offset index in `.winter/state.toml`. A recorded index is kept; an alias recorded off
   its position moves back, reported before the file changes. When no index can be allocated, nothing is created.
2. Create `<root>/<env>` and its `winter-dir/<env>` block in the workspace exclude file.
3. Check each declared project's source checkout under `projects/`. A missing one fails that project; run
   `winter-workspace setup` first.
4. Infer an upstream from the existing unpinned worktrees, if they agree on exactly one. New worktrees do not count.
5. For each project, at most four at once: add its worktree on branch `<env>` (reuse an existing local branch or
   start a new one at the main branch), or verify the existing location is a worktree of the source checkout. Apply
   the Git identity and excludes, set what the branch tracks, and run each configured `cmd` in the worktree.
6. For a project that declares `nested`, once its `cmd` succeeds, [delegate to the nested workspace](#a-nested-project).
7. Run each eligible adopted extension's `on_env_init`, one at a time in extension order, in `<root>/<env>` with
   `WINTER_ENV`, `WINTER_ENV_INDEX`, and `WINTER_PORT_BASE` set. Hooks run even if steps 3 to 6 failed, but only if
   steps 1 and 2 succeeded. A hook that fails to start or exits non-zero fails the environment without stopping other
   hooks. Each repeat runs the hooks again and reports successful hooks as `hook_ran`.

A pinned project's worktree tracks `origin/<main branch>`. Any other gets the inferred upstream when its branch is
new or tracks nothing. A detached worktree or one on another branch is reported and never switched. One project's
failure does not stop another, and no step is rolled back. A repeat runs configured commands and hooks again; make
them safe to repeat.

After creation, run `winter-workspace provision alpha`, then `winter-workspace service up alpha` if you need the
services. Creation alone does not provision the environment. For workspace reconciliation or reconciliation of all
existing environments, read `winter-workspace context setup`.

## A nested project

The worktree of a project that declares `nested` is a workspace of its own. A nested workspace is driven by the
`winter-workspace` found on `PATH`, through its `status --json`, `setup`, and `env destroy`:

1. Verify it: `winter-workspace status --json`, run there, must report that directory as its workspace root.
2. Write its `.winter/config.local.toml` in one locked update:
   - `base_port`: split the environment's port band into equal slices, one for the parent and one for each nested
     project in configuration order. Use the start of the project's own slice.
   - `service_prefix`: `<service_prefix>-<env>-<project>`.
   - With `envs` set on the entry, `env_aliases = []` and `envs_per_workspace` of one more than `envs`.
   - Each key that `inherit_local` names (`git` when unset) of the parent's `.winter/config.local.toml`. A delegated
     key of the same name wins.

   Every other key and comment is kept, and a key no longer delegated or inherited stays. A changed `base_port` is
   reported before the file is written.
3. Run `winter-workspace setup` there, without a target, streaming its output. It creates no nested feature environment.

The child configuration is not written and the delegated setup does not run when verification fails, configuration
is not TOML, the nested workspace needs more ports than its slice holds (`(envs_per_workspace + 1) x ports_per_env`),
or a value is outside the range of an integer. The project fails and the others go on.
