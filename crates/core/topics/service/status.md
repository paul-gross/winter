---
id: service/status
title: Report the state of services
---

`winter-workspace service status` reports every service of every scope, and with `<scope>/<service>` patterns the ones
they match; a scope is a feature environment or `workspace`. Each environment is printed with its session and port base,
and a table of its services. Nothing is changed.

`winter-workspace service status --json` prints one document instead.

It exits non-zero when a provider fails, with the first failing provider's exit code, and one line on stderr for each
failure; the document printed then is incomplete. An interrupt ends it with exit 130 and prints no result. With no
active provider it exits 1 and names the configuration files that would activate one. This version has no provider built
in.
