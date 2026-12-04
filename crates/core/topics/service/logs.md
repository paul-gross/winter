---
id: service/logs
title: Print service logs
---

`winter-workspace service logs PATTERNS...` prints the log backlog of the services the patterns match, then exits.
With `-f` or `--follow` it prints their lines as they arrive instead. At least one pattern is required.

It computes no variables of a scope.

## Patterns

A pattern is `<scope>/<service>`; a scope is a feature environment or `workspace`. A bare `<scope>` means every service
of it. Either half may be a glob, but a glob never matches `workspace`: name it. Quote a glob so the shell does not
expand it.

With one active provider, it is asked for every pattern. With more than one, each is asked for the patterns that match
a service it declares, and the patterns that name no environment or match no declared service are named in one warning
while the others are still served. A record of a service no pattern matches is left out.

Each line reads `<env>/<service> | <message>`, and only the message when the patterns are exactly one literal
`<scope>/<service>`. For a backlog the providers are read one after another, and the lines are printed once the last
one returns.

## Bounds and tail

`-n N` or `--tail N` keeps the last `N` lines, `200` unless given, and `--tail all` keeps every line. A backlog takes the
tail over the combined lines of every provider, not per service or per provider. A follow hands it to each provider, as
[Follow](#follow) says.

`--since` and `--until` take a duration ago, `<N>` followed by `s`, `m`, `h`, or `d`, or an RFC 3339 timestamp; both
ends are included. They filter timestamped records alone: a record with no timestamp is kept, and one warning says the
bounds were partly applied.

`-t` or `--timestamps` opens each line with the record's time in UTC, as `2026-01-01T00:00:00Z`. A record with no
timestamp is printed without one, with one warning.

## Follow

`winter-workspace service logs alpha/api --follow` prints each line as it arrives and returns once every provider has
ended. The providers are followed at once, and their lines come out in the order they arrive. Each provider is handed
the tail and applies it itself; it is not applied again to the combined lines. The time bounds and `--timestamps` apply
to each record.

One provider's end, a failed one included, does not end the others: its failure is one line on stderr. An interrupt
stops every provider. A stdout that is closed or cannot be written stops each provider at its next record, so a quiet
one runs on until then or until an interrupt. Following ends only the processes it started; no service is touched.

## Exit code

It exits 0 when every call made succeeds and no interrupt arrives, even when there is nothing to print. A failed call is
one line on stderr, the other providers are still read, and the exit code is that of the first failure: the provider's
own code. In a follow the first failure is the first in the order the providers ended.

It exits 1 and reads no log, saying why on stderr, when no provider is active, naming the configuration files that would
activate one; when a provider's configuration is under its old directory name; when two providers declare one name;
when what the patterns are matched against cannot be read; and when a provider's declarations fail and no provider is
left to ask. It exits 1 when stdout is closed or cannot be written. A follow reaches that exit only once every provider
has ended: while a quiet one writes no further record it keeps running, and an interrupt then ends it with 130.

An invalid `--tail`, `--since`, or `--until` is a usage error, exit 2. An interrupt of a backlog lets the running call
return, calls no further provider, prints nothing more, and exits 130. An interrupt of a follow stops every provider,
prints no further record, and exits 130.

Docker, process-compose, and tmux are the providers built in: `.winter/config/service-docker/config.toml`,
`.winter/config/service-process-compose/config.toml`, or `.winter/config/service-tmux/config.toml` under the workspace
root activates one.
