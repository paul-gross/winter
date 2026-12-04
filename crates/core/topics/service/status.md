---
id: service/status
title: Report the state of services
---

`winter-workspace service status [PATTERNS...]` reports the state of services. Each environment is printed with its
session and port base, and a table of its services. Nothing is changed.

`winter-workspace service status --json` prints one document instead.

## Patterns

A pattern is `<scope>/<service>`; a scope is a feature environment or `workspace`. A bare `<scope>` means every service
of it, and no pattern means every service of every scope. Either half may be a glob, but a glob never matches
`workspace`: name it. Quote a glob so the shell does not expand it.

## Exit code

It exits non-zero when a provider fails, or when the variables of a scope cannot be computed, with one line on stderr
for each failure; the document printed then is incomplete. The exit code is that of the first failure: the provider's
own code, or 1 for a scope's variables.

An interrupt while the status calls run ends it with exit 130 and prints no result; one at any other time ends it at
once with exit 1. With no active provider it exits 1 and names the configuration files that would activate one. A
configuration under the old `winter-service-<backend>/` directory alone also exits 1, naming where to move it.

Docker, process-compose, and tmux are the providers built in: `.winter/config/service-docker/config.toml`,
`.winter/config/service-process-compose/config.toml`, or `.winter/config/service-tmux/config.toml` under the workspace
root activates one.
