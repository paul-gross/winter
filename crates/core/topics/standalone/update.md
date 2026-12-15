---
id: standalone/update
title: Re-pin standalone repositories
---

`winter-workspace standalone update` takes each standalone repository that declares a `ref`, fetches it, resolves the `ref`
again, checks out the result, and records it in the lock. It changes checkouts. `winter-workspace standalone update <repo>`
limits the run to the standalones named, each a bare name or a glob.

A checkout with uncommitted changes, untracked files included, is reported as an error and left alone.
`winter-workspace standalone update --autostash` stashes the changes to tracked files and restores them after. Do
not use it on a checkout whose only changes are untracked files: nothing is stashed, yet the run still pops the newest
stash the checkout already holds. A standalone whose checkout is missing is skipped with a warning.

A pin error on one standalone does not stop the next, and the run then exits non-zero. A `HEAD` that cannot be read, a
lock that cannot be read or written, and a git that cannot be started end the whole run.

`winter-workspace standalone update --json` prints each event as one line of JSON.
To pin an unpinned repository where it already is, see `winter-workspace context standalone/freeze`.
