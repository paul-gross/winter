---
id: inspect/path
title: Artifact directories
---

`winter-workspace inspect path KIND` prints the directory for an artifact kind as one line. KIND starts with an ASCII
letter or digit and contains only ASCII letters, digits, `.`, `_`, and `-`; it is a single name, not a path.
Invalid kinds and configuration errors exit 1 with a diagnostic on stderr and no stdout.

The default is `.winter/KIND` under the workspace root. `[space]` may set `root`, and `[space.kinds]` may map
a kind to its own path. Relative paths are resolved under the root; absolute paths stand alone. A local `[space]`
replaces the shared table whole, not individual entries. A leading `~` or `~user` expands to the corresponding
home when known. The printed path is lexical: redundant separators and `.` disappear, but `..` is retained and
symbolic links are not resolved. The command creates no directory or file.
