---
id: dashboard
title: The terminal dashboard
---

`winter-workspace dashboard` shows the workspace on the terminal it is run from, and refreshes it until it is quit. It
takes no argument and no option. It needs a controlling terminal: with none it ends with `the dashboard needs a
terminal` and exit 1. Quit ends with exit 0, and an interrupt with exit 130.

## Screens and keys

The footer of each screen shows its main keys. Ctrl+C and Ctrl+Q quit from every screen.
The action keys below are defaults; `[keybindings]` can change those actions. On each screen, a single-key action
binding is native only when its key occurs nowhere in that screen's resolved multi-key bindings. Screen navigation
takes precedence over a conflicting native binding when the screen uses that key. If the key occurs anywhere in a
multi-key binding, including a non-prefix position, the single-key action is instead dispatched before screen navigation.
Sequence prefixes are also matched before screen keys and can intercept a navigation key.

### Workspace

The screen the dashboard opens on: a table of the standalone repositories, a grid of the projects in each feature
environment, a legend, and the services of each environment.

- `r`: refresh now.
- `L`: open the failure history.
- `t`: change the grid layout, until the dashboard ends; the configuration is not written.
- `M`: open the agent matrix.
- `q`: quit.
- Enter: open the repository of the table's row, or the environment of the grid's cell.
- Tab, or Ctrl+K and Ctrl+J: move between the table and the grid.
- Arrows or `h`, `j`, `k`, `l`, PageUp, PageDown, Home, End, Ctrl+Home, and Ctrl+End: move in the focused table.

### Environment

The worktrees of one environment, and the detail of the repository under the cursor.

- `r`: refresh now. `L`: open the failure history. `q`: go back.
- `j` and `k`: move down and up the repositories. `h` and `l`: scroll the table left and right.
- Tab: move between the table and the commit graph; the arrows, PageUp, PageDown, Home, and End then move or scroll the
  one that has the focus.

### Repository

The detail of one standalone or source checkout.

- `r`: refresh now. `L`: open the failure history. `q`: go back.
- Up, Down, PageUp, PageDown, Home, and End: scroll.

### Agent view

`M` on the workspace opens the same three tables as `winter-workspace agents`: code defaults, global overrides, and
the effective agent matrix. It shows `[stale]` or `[missing]` beside affected copies, any overrides matching no
installed agent, and the legend. Opening the view and `r` reread the configuration and copies without writing them.
A load error appears in the view
and is kept in failure history; a refresh keeps the focused table and row where possible.

`i` runs `winter-workspace ws init` with no arguments against the configuration on disk. This can change the workspace
and run setup commands. Only one run at a time is allowed per session. The run is non-interactive: the dashboard hides
its output and gives every child empty stdin and `GIT_TERMINAL_PROMPT=0`. This does not prevent a program such as
`ssh` from opening the terminal itself.

You can keep navigating. After 60 seconds the dashboard warns if the run is still going. It reports the outcome once,
keeps failures in the history, and reloads the open agent view. Going back leaves the run active. Quitting restores
the terminal immediately, then waits for the run to finish without printing its outcome. Ctrl+C during that wait
interrupts the run and exits with status 130.

These movement keys and `q` are fixed screen keys, subject to the sequence behavior above:

- Tab and Shift+Tab cycle focus between the body and the three tables; `q` goes back.
- In a table, Up/Down or `k`/`j` move between rows and cross to the preceding or next nonempty table at an edge.
  PageUp/PageDown and Ctrl+Home/Ctrl+End move within the table.
- In a table wider than the terminal, Left/Right or `h`/`l` scroll horizontally; Home/End jump to either edge and
  Ctrl+PageUp/Ctrl+PageDown move a screen width.
- On the body, Up/Down, PageUp/PageDown, and Home/End scroll vertically when its contents do not fit.

### Failure history

Every failure of the session, newest first, with the detail of the selected one.

- `q`: go back. `c`: clear the history. `r`: read it again.
- Arrows, PageUp, PageDown, Home, End, Ctrl+Home, and Ctrl+End: move and scroll.

An active screen's new failure may also be shown for a few seconds at the bottom right. A matrix load failure discarded
after its screen closes or a newer request supersedes it is recorded in history without a notice.

## Layouts

`[tui.dashboard] layout` chooses the grid's first layout: `auto`, `repos-as-rows`, `repos-as-columns`, or `list`. `auto`
resolves to `repos-as-rows` with no environment; otherwise to `list` with one project, to `repos-as-rows` with more
projects than environments, and to `repos-as-columns` in every other case. `winter-workspace ws status --json` reports
the configured and the resolved layout in its `dashboard` block, without the dashboard.

## Legend

- `+N`: ahead of the main branch. `-N`: behind it.
- `N files`: uncommitted paths.
- `[+N, -N]`: ahead of and behind the tracked branch, where that is not the main branch.
- `[+]`: the tracked branch is not pushed yet.
- `·`: clean. `-`: the environment does not hold the repository. `?`: it cannot be read.
- `●`, `○`, and `?` beside an environment: its tmux session is running, stopped, or unknown.

## Freshness

The workspace screen refreshes every 30 seconds, and at once on `r`. These take effect at the next refresh:

- The `[[project_repository]]` and `[[standalone_repository]]` entries, with their `main_branch` and `pinned`.
- Environments created or destroyed.
- `service_prefix`, and the configuration and declarations of the tmux provider.

A configuration file that a refresh cannot load leaves the last good configuration in use, and the failure is recorded in
the failure history. One that cannot be loaded at launch ends the command with its error.

These take effect only when the dashboard is started again:

- `[tui.dashboard] layout`.
- `[keybindings]`: the keymap is loaded at launch, not rebuilt by a refresh.
- The configuration and tmux declarations that the environment and repository screens read. Their `r` reads git again,
  and an environment screen's the state of its tmux session, but neither reads these again.
