---
id: standalone/freeze
title: Pin standalones to their current commits
---

`winter-workspace standalone freeze` fetches nothing and changes no checkout. It selects every standalone, writes the
current commit of each one that has no `ref` as its `ref` into the configuration file that declares it, searching
`.winter/config.toml` and then `.winter/config.local.toml`, and records it in the lock. Give repository names or globs
to limit the selection. A standalone that already declares a `ref` is left as it is. A missing checkout, one that is no
repository, and a standalone neither file declares as a block are refused. A dirty checkout is refused unless
`winter-workspace standalone freeze --force` is given; only its committed `HEAD` is recorded.

A refused standalone does not stop the next, and the run then exits 1. A lock or configuration file that
cannot be written, or Git that cannot be started, ends the whole run. Add `--json` to print one event per line.
`--force` belongs to freeze and `--autostash` to update; either given to the other command exits 2.
