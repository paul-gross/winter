---
id: env/show
title: Inspect one workspace or feature environment
---

Run `winter-workspace env show workspace` to inspect the workspace scope, or `winter-workspace env show alpha`
to inspect the feature environment `alpha`. The command reports the scope's path, recorded index and ports, Git
tracking, and service runtime information where available. A feature scope must already have a recorded index.
The result shows whether its directory is present, and can report individual worktrees or providers as unavailable.

Add `--json` for a single document with scope identity and paths, `index` and `index_fault`, port settings, service
prefix, `worktrees` (paths, pinned state, branch and upstream), and `runtime`.

`unavailable` means the command could not observe a provider, not that its services stopped. Docker and
process-compose always report unavailable here. With an existing Winter tmux socket, inspection uses owned
panes and their child processes to infer service state. If session identity or ownership changes while the
panes are read, tmux reports unavailable. Health is `unknown` because no health probes run.
Ports come from service declarations and the scope's port allocation; they do not confirm a listening process.

Inspection does not create a scope, allocate an index, resolve secret lookups, fetch from Git remotes, or start
services. To print variables
for use in a shell, see `winter-workspace context env/export`.
