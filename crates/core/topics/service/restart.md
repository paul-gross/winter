---
id: service/restart
title: Restart services
---

`winter-workspace service restart PATTERNS...` restarts the services the patterns match, and no others. At least one
pattern is required.

It computes no variables of a scope, so no runtime value is loaded again unless the service provider runs
`winter env SCOPE --resolve` itself. It does not check that a restarted service is ready.

## Patterns

A pattern is `<scope>/<service>`; a scope is a feature environment or `workspace`. A bare `<scope>` means every service
of it. Either half may be a glob, but a glob never matches `workspace`: name it. Quote a glob so the shell does not
expand it.

Every pattern is checked before anything is restarted. A pattern is refused when its scope is neither `workspace` nor
`*` and names no environment, and so, with more than one active provider, is a `<scope>/<service>` that matches no
declared service. A bare pattern that matches no declared service restarts nothing.

Each provider is called at most once, with its patterns as given. One that fails does not keep the others from being
called.

## Exit code

It exits 0 when no pattern is refused, every call made succeeds, and no interrupt arrives, even when the patterns leave
nothing to call. A failed call is one line on stderr, and the exit code is that of the first failure: the provider's own
code.

It exits 1 and restarts nothing, saying why on stderr, when a pattern is refused, naming each such one; when no provider
is active, naming the configuration files that would activate one; when a provider's configuration is under its old
directory name; when two providers declare one name; and when what the patterns are matched against cannot be read.

An interrupt while a call runs lets that call return, calls no further provider, and exits 1 with `aborted`.

Docker, process-compose, and tmux are the providers built in: `.winter/config/service-docker/config.toml`,
`.winter/config/service-process-compose/config.toml`, or `.winter/config/service-tmux/config.toml` under the workspace
root activates one.
