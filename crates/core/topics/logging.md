---
id: logging
title: Log records and their threshold
---

Log records go to stderr. Without a switch the threshold is `WARNING`. `-v` logs at `DEBUG` and wins over the variable.
`WINTER_LOG_LEVEL` sets the threshold by name, in any letter case: `DEBUG`, `INFO`, `WARNING` or `WARN`, `ERROR`,
`CRITICAL` or `FATAL`, and `NOTSET`, which leaves the threshold at `WARNING`. Any other value is ignored silently.

A warning that is not a log record is written to stderr whatever the threshold, such as the notice of `repo list` when
the declared projects and the directories under `projects/` disagree.
