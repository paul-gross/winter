---
id: ws
title: Feature environment and workspace commands
---

The `ws` commands act on feature environments and on the workspace that holds them.

- Read `winter-workspace context ws/init` to reconcile source checkouts and standalones, to create a feature
  environment, or with `--all` to reconcile the workspace and every environment.
- Read `winter-workspace context ws/destroy` to tear down feature environments.
- Read `winter-workspace context ws/prune` to remove checkouts, links, and agent copies that no configuration declares.
- Read `winter-workspace context ws/list` to list the feature environments present and the branch each follows.
- Read `winter-workspace context ws/status` to show the git state of every worktree, source checkout, and standalone.
- Read `winter-workspace context ws/index` to look up the port-offset index of a feature environment name.
- Read `winter-workspace context ws/worktrees` to list the checkouts that exist and their git counts.
- Read `winter-workspace context ws/connect` to make worktrees follow a feature branch of `origin`.
- Read `winter-workspace context ws/disconnect` to remove the upstream of worktrees.
- Read `winter-workspace context ws/checkout` to adopt a feature branch into every worktree of one feature environment.
- Read `winter-workspace context ws/fetch` to fetch for worktrees through their source checkouts, and standalones.
- Read `winter-workspace context ws/pull` to bring worktrees and standalones up to what they track.
- Read `winter-workspace context ws/merge` to merge one local ref into worktrees and standalones.
- Read `winter-workspace context ws/diff` to print the changes of worktrees as one diff.
- Read `winter-workspace context ws/push` to push worktrees to the branch each tracks on `origin`, and standalones.
- Read `winter-workspace context ws/reset` to move the branch of each worktree to a ref.
- Read `winter-workspace context ws/clean` to remove the untracked files of worktrees.
- Read `winter-workspace context ws/restack` to replay a stack of dependent environment branches.
- Read `winter-workspace context ws/update` to re-pin standalone repositories, or to freeze them where they are.
- Read `winter-workspace context ws/fingerprint` to print the content digest of the workspace definition.
