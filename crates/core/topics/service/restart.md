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

Every pattern is checked before anything is restarted. A pattern whose scope names no environment is refused, and so,
with more than one active provider, is a `<scope>/<service>` that matches no declared service. A bare pattern that
matches no declared service restarts nothing.

Each provider is called at most once, with its patterns as given. One that fails does not keep the others from being
called.

## Exit code

It exits 0 when no call fails. A failed call is one line on stderr, and the exit code is that of the first failure: the
provider's own code. A refused pattern exits 1 with one line naming each, and nothing is restarted.

An interrupt while a call runs lets that call return, calls no further provider, and exits 1 with `aborted`. With no
active provider it exits 1 and names the configuration files that would activate one. This version has no provider
built in, so it always does that in a workspace that loads.
