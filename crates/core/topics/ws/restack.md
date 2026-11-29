---
id: ws/restack
title: Replay a stack of dependent environments
---

`winter-workspace ws restack <ENV>... <BASE>` replays a chain of environment branches. List environments top of stack
first and `BASE` last: each environment is replayed onto the one after it, and the last onto `BASE`. Execution starts at
the bottom, so an upper link uses its predecessor's newly rewritten tip.

For example, `winter-workspace ws restack feature foundation 'origin/{main}' --dry-run` plans `foundation` onto its
repository's main branch of `origin`, then `feature` onto `foundation`. Remove `--dry-run` to execute the plan.

This rewrites history. It fetches nothing, pushes nothing, and leaves upstream tracking unchanged. Publish rewritten
branches with git yourself. Read `winter-workspace context safety` before running a destructive command.

## Chain and boundaries

Environment names are literal: no globs and no `<env>/<repo>` scoping. Give at least one environment and a trailing
base, with no empty element or repeated environment or base. `BASE` is a ref, not an environment selector. In `BASE` and
`--cut`, `{main}`, `{master}`, and `{default}` stand for each repository's main branch.

Every non-pinned project is considered, in configuration order. A repository participates in a link only where both the
environment branch and its predecessor resolve from that environment's worktree. Other repositories are skipped; pinned
projects never participate. Environment branches are read as `refs/heads/<env>`: a tag cannot stand in.

Boundaries are frozen for the entire chain before anything moves. Normally a boundary is git's fork point against the
predecessor branch. There is no merge-base fallback: without a fork point the link is refused.

`--cut <REF>` supplies the bottom link's boundary only. Commits through that boundary are dropped from its replay;
commits after it are replayed onto `BASE`. Upper links still need their fork points. The cut must resolve and be an
ancestor of the bottom environment's tip, unless that environment already contains its predecessor's tip. A cut equal to
an environment name or `BASE` is refused.

`--dry-run` checks and displays each link, its repositories, boundary commit, and boundary source (`fork-point` or
`cut`), without writing anything. Review that plan before executing a rewrite.

## Refusals

Every link is checked before any repository is changed. Any refusal leaves all repositories untouched:

| Result                       | What to do                                                                                                                                                                             |
| ---------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `refused-missing-ref`        | Check the named environment, base, or cut ref. An environment absent from every repository is refused; an absent ref in just one repository can instead leave that repository skipped. |
| `refused-dirty`              | Commit or stash tracked changes in the named worktrees. Untracked files alone do not cause this refusal.                                                                               |
| `refused-rebase-in-progress` | Finish the rebase with `git rebase --continue`, or return that repository with `git rebase --abort`.                                                                                   |
| `refused-detached-head`      | Check out the branch named as the environment; a different checked-out branch is refused too.                                                                                          |
| `refused-unknown-boundary`   | Supply `--cut` for the bottom link, or rebase an upper link with git itself.                                                                                                           |
| `refused-cut-not-ancestor`   | Check the cut ref and the range you intend to drop.                                                                                                                                    |
| `refused-inverted-order`     | List the chain top first and base last, each once.                                                                                                                                     |

The order check detects repeats and some ancestor inversions, not every backwards chain. Inspect the dry-run boundaries
even when the checks pass.

## Execution and recovery

Links run bottom first, with participating repositories in configuration order. A repository that already contains its
new predecessor tip is `up-to-date`, except when the cut range still needs dropping. Otherwise it is rebased onto that
tip from its frozen boundary and reported `rebased`, including when the replay is empty.

The first conflict or failure stops execution. Earlier successful repositories stay changed; later repositories in that
link and every upper link are untouched. There is no rollback. A conflict report identifies the environment,
predecessor, repository, replayed commit, and conflicted paths. The repository stays mid-rebase.

Resolve the conflict in that worktree with git, then run `git rebase --continue`, or use `git rebase --abort` to return
that repository to where it stood. Run the same restack command again with the same chain, base, and cut. An unfinished
rebase is refused. There is no saved restack state: the next run plans from git and skips work already integrated.
Omitting `--cut` changes the next plan to fork-point boundaries.

If the cut is already contained in `BASE`, it remains an ancestor after replay: a repeat can rebase that repository
again without changing it and report `rebased` rather than `up-to-date`.

## Output and exit codes

Text shows each link and a table of its repositories, boundaries, sources, and, after execution, outcomes. `--json`
writes one document at the end, not an event stream:

- A refusal has `refusals`, each with `result`, `env`, `predecessor`, `repos`, and `element`.
- A dry run has `links`, each with `env`, `predecessor`, and `repos`. A repository has `repo_name`, `boundary`, and
  `source`; the last two are null for a skipped repository.
- Execution has `links`, `completed`, `conflict`, `failure`, and `remaining`. Each link repository also has `outcome`:
  `up-to-date`, `rebased`, `conflict`, or `skipped`; it is null for a failed or unreached participating repository.
  `completed` lists successful repositories with `env`, `repo_name`, and `result`. `conflict` and `failure` are null
  unless the run stopped that way. `remaining` holds plan-shaped `links` from the stopped link through the top, and an
  empty `refusals` array; when complete its links are empty.

Exit 0 means a successful plan or a complete execution. A refusal, conflict, failure, or invalid chain exits 1;
unsupported arguments exit 2.
