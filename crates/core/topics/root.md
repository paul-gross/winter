---
id: root
title: Workspace guidance
---

Use `winter-workspace -h` for command syntax, or `winter-workspace help env reset` for a specific command. Help
accepts a group name alone too, as in `winter-workspace help env`. Read `winter-workspace context topics` for all
guidance or `winter-workspace context context` for how to read and cite topics.

## Set up and run a workspace

- Start with `winter-workspace context guide` for onboarding and project documentation.
- Read `winter-workspace context init` to create a workspace in the current directory.
- Read `winter-workspace context repo` to manage the repository declarations.
- Read `winter-workspace context setup` to reconcile checkouts and apply workspace configuration.
- Read `winter-workspace context env` to create, inspect, reset, clean, or destroy feature environments.
- Read `winter-workspace context provision` to provision them or run configured cleanup.
- Read `winter-workspace context service` to manage and observe services.

## Work with Git across repositories

- Read `winter-workspace context status` and `winter-workspace context diff` to check worktree state and changes.
- Read `winter-workspace context fetch`, `winter-workspace context pull`, and `winter-workspace context push` for remotes.
- Read `winter-workspace context connect` and `winter-workspace context disconnect` to change upstream tracking.
- Read `winter-workspace context checkout` to adopt a branch in an environment.
- Read `winter-workspace context merge` to integrate a local ref. Put the ref last, after the targets.
- Read `winter-workspace context reset` to reset selected worktrees to a ref, or `winter-workspace context restack`
  to replay a stack of environment branches.
- Read `winter-workspace context standalone` to update and freeze standalone repository pins.
- Read `winter-workspace context prune` to remove artifacts that configuration no longer declares.

## Inspect and check

- Read `winter-workspace context inspect` to find checkouts, dependencies, agent configuration, and artifact paths.
- Read `winter-workspace context doctor` to check the workspace and report each result.
- Read `winter-workspace context dashboard` for the terminal overview and its shortcuts.
- Read `winter-workspace context lint` to run checks over projects, environments, or changed files.
- Read `winter-workspace context exit-codes` for what each exit code and an interrupt mean.
- Read `winter-workspace context logging` for log records and the `-v` and `WINTER_LOG_LEVEL` switches.
- Read `winter-workspace context tracing` for what a command sends when tracing is on.
