---
id: service/logs
title: Print service logs
---

`winter-workspace service logs PATTERNS...` prints the log backlog of the services the patterns match, then exits. At
least one pattern is required. It does not follow a live stream.

It computes no variables of a scope.

## Patterns

A pattern is `<scope>/<service>`; a scope is a feature environment or `workspace`. A bare `<scope>` means every service
of it. Either half may be a glob, but a glob never matches `workspace`: name it. Quote a glob so the shell does not
expand it.

With one active provider, it is asked for every pattern. With more than one, each is asked for the patterns that match
a service it declares, and the patterns that name no environment or match no declared service are named in one warning
while the others are still served. A record of a service no pattern matches is left out.

Each line reads `<env>/<service> | <message>`, and only the message when the patterns are exactly one literal
`<scope>/<service>`. The providers are read one after another, and the lines are printed once the last one returns.

## Bounds and tail

`-n N` or `--tail N` keeps the last `N` lines, `200` unless given, and `--tail all` keeps every line. The tail is taken
over the combined lines of every provider, not per service or per provider.

`--since` and `--until` take a duration ago, `<N>` followed by `s`, `m`, `h`, or `d`, or an RFC 3339 timestamp; both
ends are included. They filter timestamped records alone: a record with no timestamp is kept, and one warning says the
bounds were partly applied.

`-t` or `--timestamps` opens each line with the record's time in UTC, as `2026-01-01T00:00:00Z`. A record with no
timestamp is printed without one, with one warning.

## Exit code

It exits 0 when every call made succeeds and no interrupt arrives, even when there is nothing to print. A failed call is
one line on stderr, the other providers are still read, and the exit code is that of the first failure: the provider's
own code.

It exits 1 and reads no log, saying why on stderr, when no provider is active, naming the configuration files that would
activate one; when a provider's configuration is under its old directory name; when two providers declare one name;
when what the patterns are matched against cannot be read; and when a provider's declarations fail and no provider is
left to ask. It exits 1 when stdout is closed or cannot be written.

An invalid `--tail`, `--since`, or `--until` is a usage error, exit 2. An interrupt lets the running call return, calls
no further provider, prints nothing more, and exits 130. This version has no provider built in, so in a workspace that
loads it always exits 1.
