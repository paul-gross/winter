https://github.com/user-attachments/assets/88cf844d-08ad-4394-a991-2cbac96f0163

# Reviewing a feature that spans three repositories

`winter workspace dashboard` shows the git state of every worktree in the workspace. Repositories are rows and feature
environments are columns. A cell reading `+4 [+1]` is four commits ahead of main, with one still to push.

This workspace has 11 repositories and six environments, which makes 66 worktrees. The feature in `alpha` touches three
of them. We open the web app to read its history, then run `winter workspace diff alpha --branch` to get the changes
from all three repositories as one diff. The output is ordinary diff text, so it pipes into `delta` or whichever viewer
you already use.

The last step goes to Claude, with the prompt "Use winter-workspace to push alpha's changes." It reads the help for
`push`, runs it with `--json`, and checks the result with `status --json`. It doesn't have to visit 11 directories and
work out which ones need pushing, because one command covers the environment and reports on each repository. Its summary
says which three it pushed and how many commits went to each.

The dashboard is most useful after several agents have been working for a while and you need to find the uncommitted
files before you merge or reset anything. The screen refreshes itself, and fetch, pull, and merge have key bindings.
Other tabs show services, agents, and diagnostics.

> [!NOTE]
> The video shows the dashboard without any plugins. A personal plugin can bind a key to a program of yours, for example
> to open the selected worktree's diff in your own difftool or its pull request in the browser. It can also add text
> next to the git status in each cell, such as whether that pull request is approved or failing CI. You write a short
> TOML file and a script, and it works in every workspace you open. See
> [Plugins](../../crates/core/topics/dashboard.md#plugins) for the format and a worked example.
