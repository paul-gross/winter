---
id: repo/remove
title: Remove a repository from the configuration
---

`winter-workspace repo remove <target>` removes one repository block from the shared configuration file. The target is
`project/<name>` or `standalone/<name>`. It edits that file only: no checkout or worktree is deleted.

Only the one file is searched, so use `winter-workspace repo remove <target> --local` for a repository declared in the
machine-local file. A target the file does not declare is an error. So is a file that writes the repositories as an
inline array, such as `project_repository = [{ ... }]`: the command fails without changing it or printing a result.

`winter-workspace repo remove <target> --json` prints the result as one document.
