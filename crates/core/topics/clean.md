---
id: clean
title: Run the clean commands of feature envs
---

`winter-workspace clean <PATTERNS>...` runs the `clean` command of each handler of the `[provision]` table, for the
feature envs the patterns select. It runs only declared `clean` commands: a handler without one is warned about and
skipped. It is not `ws clean`, which removes the untracked files of worktrees.

The stages run in the order `dependency`, `resource`, `data`, and the scopes and working directories are those of
`provision`. Every command is a fresh `sh -c` with the permissions of the caller; the directory is where it starts, not
a limit on what it can reach. A failed `clean` command does not hold back the later handlers.

A workspace-scope handler is shared by every feature env, so its `clean` runs only under `--name workspace.<name>`;
otherwise it is skipped with a warning. Nothing asks for confirmation.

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
