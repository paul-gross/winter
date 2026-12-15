---
id: provision/clean
title: Run the clean commands of feature envs
---

`winter-workspace provision clean <PATTERNS>... --confirm-clean` runs the `clean` command of each handler of the `[provision]` table, for the
feature envs the patterns select. It runs only declared `clean` commands: a handler without one is left out silently,
and is warned about only when `--name` selects it. See `winter-workspace context env/clean` for removing untracked
files from worktrees.

The stages run in the order `dependency`, `resource`, `data`, and the scopes and working directories are those of
`provision`. Every command is a fresh `sh -c` with the permissions of the caller; the directory is where it starts, not
a limit on what it can reach. A failed `clean` command does not hold back the later handlers.

A workspace-scope handler is shared by every feature env, so its `clean` runs only under `--name workspace.<name>`;
without it, a workspace-scope handler that declares `clean` is skipped with a warning. Applying cleanup requires
`--confirm-clean`; a dry run needs no confirmation. For example, preview cleanup with
`winter-workspace provision clean alpha --dry-run`, then add `--confirm-clean` in place of `--dry-run` to run it.

## Options

- `--stage <STAGE>` runs one stage.
- `--name <SCOPE.NAME>` runs one named handler; the scope is `workspace`, `feature`, or `worktree`.
- `--no-service-check` skips the check of the services a stage requires, which otherwise starts only the named
  services that are not running and leaves them running.
- `--dry-run` reports what would run, runs no command, and starts no service.
- `--json` prints one event per line.

Selection, the exit codes, and what Ctrl-C does are those of `provision`.

Read `winter-workspace context provision` for them, and `winter-workspace context safety` before you run a destructive
command.
