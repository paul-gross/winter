---
id: prune
title: Remove material no configuration declares
---

`winter-workspace prune` finds material the workspace once managed and no configuration declares now, lists it,
asks, and removes what cannot hold work. Lock and state records are not changed.

## What it finds

- **`project_clone`:** a directory under `projects/` that no declared project names.
- **`standalone_clone`:** a path named by a workspace exclude block whose extension is no longer declared.
- **`broken_symlink`:** a link in `.claude/skills`, `.claude/agents`, or `.codex/skills` whose target does not exist.
- **`orphan_agent_copy`:** an agent file in `.claude/agents`, `.codex/agents`, or `.opencode/agent` that such a block
  names by its prefix.

The checkout of a declared repository, and a directory that holds one, is never a candidate, whatever a block names. Nor
is a link or an agent copy of a vendor directory that itself links outside the workspace. A block with no end marker, or
with two begin markers, names no candidate. While the file holds one, a removal does not refresh the file, so that no
line of yours is rewritten; a warning names the block.

Each line of the preview names the kind, the path, and the evidence that the workspace managed it: `projects/`, the
exclude block, or a dangling link.

## What stays

A clone is retained, marked `!` with the reason under it, when the first of these holds:

1. it resolves outside the workspace;
2. it is not a git clone: it holds no `.git`, or one that git does not take as the repository of that directory;
3. it is a linked worktree: its `.git` is a file;
4. it has linked worktrees;
5. it has uncommitted or untracked changes, in it or in a submodule at any depth, or its status cannot be read;
6. it has commits no remote-tracking branch holds, or its history cannot be read;
7. it has stashes, or its stash list cannot be read;
8. it holds another candidate that is retained, which its removal would take.

Git is asked about the clone's own repository: an inherited `GIT_DIR`, or another variable that points git at a
repository, is not passed on. Links and agent copies are never retained. Ignored files do not count as changes and go
with a removed clone. Every candidate is checked again just before its removal, and one that changed since the scan is
skipped. Retained material is never removed by this command, under any option: delete it by hand once you are sure
nothing in it is wanted.

## Options

- `winter-workspace prune --dry-run` prints the preview and changes nothing.
- `winter-workspace prune --force` removes without asking. It does not remove what is retained.
- `winter-workspace prune --json --dry-run` and `winter-workspace prune --json --force` print one JSON document
  with each orphan's `kind`, `path`, `safe_to_remove`, `notes`, and `action`. `--json` needs one of the two: alone it
  is refused with exit code 1 before anything is scanned, because JSON output never prompts. With `--force`, event lines
  of the exclude refresh may come before the document, which then carries `excludes_updated`.

Without `--force` the command asks `Remove <n> orphan(s)?` and reads the answer from stdin, a pipe included: `y` or
`yes` removes; `n`, an empty line, or the end of input exits 1 with `aborted` and removes nothing. When every orphan
is retained it removes nothing, does not ask, and exits 0.

After a removal the exclude blocks of extensions are refreshed; the block of anything retained is kept as it is. A
refreshed block keeps the skill and agent globs and the declared `[excludes]` lines that `setup` writes for it. A
manifest failure is reported before the refresh's own line; when a declaration fails, as a malformed `[excludes]` does,
`excludes_updated` is false. The exit code is 0 once the removals ran, whatever each reported: read the `remove`,
`skip`, and `error` lines.

Read `winter-workspace context setup` to restore a source checkout that is missing, or
`winter-workspace context env/create` for an environment worktree.
