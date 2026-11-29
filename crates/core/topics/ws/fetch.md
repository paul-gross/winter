---
id: ws/fetch
title: Fetch for matched worktrees and standalones
---

`winter-workspace ws fetch [PATTERNS...]` fetches `origin` once for each project that has a matched worktree, through
the project's source checkout, `projects/<repo>`, which every worktree of the project shares. A source checkout that is
on the project's main branch is then fast-forwarded to `origin`. No feature worktree is changed.

## Patterns

A pattern is `<env>/<repo>`; a bare `<env>` means every repository of it, and no pattern means every worktree. Either
half may be a glob. A literal environment that does not exist is refused. Quote a glob so the shell does not expand it.
A matched worktree that is missing on disk, or is no git repository, is warned about and left out.

## Standalones

`winter-workspace ws fetch --standalone` fetches each standalone repository and fast-forwards nothing; it takes no
pattern. `winter-workspace ws fetch --all` does both. The two options cannot be given together. A standalone that is
missing or is plainly no repository is warned about and left out; one that has a repository's files and that git still
does not accept, such as one with a damaged `HEAD`, fails.

## Results

A source checkout that is on another branch, or detached, is fetched and warned about, and not fast-forwarded. A source
checkout `projects/<repo>` that is missing or is no git repository, unlike such a worktree, is not left out: it fails its
project. That failure, a fetch that fails, and a main branch that cannot be fast-forwarded each fail that repository
alone: the others go on, and the run exits 1. With nothing to fetch the run says so and exits 0. Each fetch is bounded by `WINTER_GIT_TIMEOUT_S` and
attempted again when its failure is transient. Repositories are reported in the order they finish.

`--json` prints each event as one line of JSON: `target_missing`, `fetch_started`, one `repo_fetched` per repository
with `scope`, `repo`, `success`, `commits`, `error`, and `warning`, then `fetch_completed` with `success`. With nothing
to fetch it prints no line, other than `target_missing` for a target that is not there.
