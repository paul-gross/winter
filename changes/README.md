# Workspace change notes

Commit a note with each user-visible change. Create `changes/unreleased/<id>.md` and run `cargo dev notes check` from
the repository root. It reads the tree without editing it and reports `notes: <path>: <rule>` for each failure.

Use at most 60 characters for the id, matching `^[a-z0-9]+(-[a-z0-9]+)*$`. Pick an id unique across pending and released
notes. Create `unreleased/` only when it holds notes.

```markdown
---
kind: changed
breaking: true
---

`winter --version` prints the full prerelease version, including its `-rc.N` suffix.

## Upgrade

Allow a prerelease suffix in scripts that compare the version with `X.Y.Z`.
```

Use one unquoted field per line. `kind` is required: `added`, `changed`, `deprecated`, `removed`, `fixed` or `security`.
The only other field is `breaking`, either `false` (the default) or `true` for a changed or removed interface. Mark
breaking changes explicitly.

Describe what users can now do in one to three sentences, naming the command, flag or file they know. For any breaking
change or removal, add `## Upgrade` and say what the user must do. No other heading is allowed.

The check covers the location, id, fields and headings, and that the description and any `## Upgrade` section are not
empty and leave no code fence or HTML comment open. It does not judge the wording. Whoever reviews the change does that.

A pull request also owes notes for its commits. `cargo dev notes owed <base> <head>` compares the notes at the merge
base of the two revisions with those at `head`, so only notes the range adds count. A `feat`, `fix` or `perf` commit
owes a note unless it carries the trailer `Change-Note: none` in a last paragraph of only `Key: value` lines. A breaking
commit, marked by `!` in its subject or a `BREAKING CHANGE:` footer, owes a note with `breaking: true`, which the
trailer cannot waive. Each failure names the offending commit as `notes-owed: <sha> <subject>: <rule>`; the command
exits 1 on any failure. Only the pull-request job of CI supplies the range.

`cargo dev notes cut X.Y.Z` moves the pending notes into `changes/X.Y.Z/` and writes that release's section of the
[changelog](../CHANGELOG.md): upgrade steps first, breaking ones leading, then the changes by kind, the installation
link, and the commits since the previous stable tag, which it reads from the local tags. Give it the stable version for
a candidate too. For a later candidate, run it again: it adds the notes landed since and rewrites the whole section, so
correct a note, not the section. It refuses any other form of version and invalid notes before it moves anything, and
never commits or tags. Promoting a candidate reuses its notes without another cut.

Released notes live in `changes/X.Y.Z/` with a matching `## X.Y.Z` section in the changelog. Correct their prose when
necessary, but keep their ids, directories and frontmatter and never delete them. `notes owed` fails a range that
deletes, moves or renames a released note or changes its frontmatter. Only this README belongs outside the note
directories.
