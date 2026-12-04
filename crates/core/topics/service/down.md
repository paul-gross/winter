---
id: service/down
title: Stop services
---

`winter-workspace service down PATTERNS...` stops the services the patterns select. `service stop` is the same command.

## Patterns

A pattern is `<scope>/<service>`; a scope is a feature environment or `workspace`. A bare `<scope>` means every service
of it. At least one pattern is required. Either half may be a glob, but a glob never matches `workspace`, so the shared
services stop only when `workspace` is named. Quote a glob so the shell does not expand it.

## Exit code

Every call is made, whatever the earlier ones returned. It exits non-zero when a provider fails, or when the variables
of a scope cannot be computed, with one line on stderr for each failure. The exit code is that of the first failure: the
provider's own code, or 1 for a scope's variables. Patterns that select nothing exit 1 and stop nothing.

An environment with no recorded index is still stopped, after one warning.

An interrupt while the stop calls run lets the running call return, makes no later one, and exits 1; one at any other
time also exits 1, at once. With no active provider it exits 1 and names the configuration files that would activate
one. A configuration under the old `winter-service-<backend>/` directory alone also exits 1, naming where to move it.

Docker, process-compose, and tmux are the providers built in: `.winter/config/service-docker/config.toml`,
`.winter/config/service-process-compose/config.toml`, or `.winter/config/service-tmux/config.toml` under the workspace
root activates one.
