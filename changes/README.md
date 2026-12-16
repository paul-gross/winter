# Workspace change notes

Commit a note with each user-visible change. Create `changes/unreleased/<id>.md` and run `cargo dev notes check`
from the repository root. It reads the tree without editing it and reports `notes: <path>: <rule>` for each failure.

Use at most 60 characters for the id, matching `^[a-z0-9]+(-[a-z0-9]+)*$`. Pick an id unique across pending and
released notes. Create `unreleased/` only when it holds notes.

```markdown
---
kind: changed
breaking: true
---

`winter --version` prints the full prerelease version, including its `-rc.N` suffix.

## Upgrade

Allow a prerelease suffix in scripts that compare the version with `X.Y.Z`.
```

Use one unquoted field per line. `kind` is required: `added`, `changed`, `deprecated`, `removed`, `fixed` or
`security`. The only other field is `breaking`, either `false` (the default) or `true` for a changed or removed
interface. Mark breaking changes explicitly.

Describe what users can now do in one to three sentences, naming the command, flag or file they know.
Use a full command such as `winter env`, a flag such as `--verbose`, or a filename such as `config.toml`
or `Makefile`. For the executable alone, use backticks around `winter` or call it the winter executable.
Give the full invocation for a subcommand, or identify it explicitly, as in “Run `status`”.
For an unusual extensionless filename, give its path, such as
`./tools/check`. Use a path also when a filename looks like a hostname, for example `./example.com`.
Examples in fenced blocks and text under `## Upgrade` do not count toward the description.

For any breaking change or removal, add `## Upgrade` and give a concrete action and its target, such as
“Switch to `--new`.” Images, placeholders and code examples alone do not supply instructions.
No other heading is allowed.

Released notes live in `changes/X.Y.Z/` with a matching `## X.Y.Z` section in the [changelog](../CHANGELOG.md).
Correct their prose when necessary, but keep their ids, directories and frontmatter and never delete them.
Only this README belongs outside the note directories.
