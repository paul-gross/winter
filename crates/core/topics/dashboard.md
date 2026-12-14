---
id: dashboard
title: The terminal dashboard
---

`winter-workspace dashboard` shows the workspace on the terminal it is run from, and refreshes it until it is quit. It
takes no argument and no option. It needs a controlling terminal: with none it ends with `the dashboard needs a
terminal` and exit 1. Quit ends with exit 0, and an interrupt with exit 130.

## Screens and keys

Use `1` for Repositories, `2` for Services, `3` for Agent Matrix, `4` for Diagnostics, and `5` for Winter.
Ctrl+1 through Ctrl+5 also switch tabs on terminals that report those chords. The footer shows the current screen's
main keys. Ctrl+C and Ctrl+Q quit from every screen.
The action keys below are defaults; `[keybindings]` can change those actions. On each screen, a single-key action
binding is native only when its key occurs nowhere in that screen's resolved multi-key bindings. Screen navigation
takes precedence over a conflicting native binding when the screen uses that key. If the key occurs anywhere in a
multi-key binding, including a non-prefix position, the single-key action is instead dispatched before screen navigation.
Sequence prefixes are also matched before screen keys and can intercept a navigation key.
A numeric tab shortcut runs only if the current screen and keymap leave the key unhandled.

### Workspace

The screen the dashboard opens on: a table of the standalone repositories, a grid of the projects in each feature
environment, a legend, and the services of each environment.

- `r`: refresh now.
- `F`: fetch project source checkouts and declared standalone repositories. It can fast-forward source checkouts on
  their main branches without moving feature worktrees.
- `I`: initialize or reconcile the workspace and its feature environments, including configured setup.
- `P`: pull tracked upstreams. Pinned feature worktrees use `origin/<main_branch>`; branch-pinned standalones follow
  their pin, and tag- or commit-pinned standalones stay at the locked revision.
- `M`: immediately merge each repository's configured main branch into feature worktrees, including pinned worktrees,
  and standalone repositories, using local refs without fetching. Tag- or commit-pinned standalones stay at the locked
  revision. Pull and merge are fast-forward only and do not autostash. These operations run in the background.

The completion notice lists up to ten target exceptions, followed by the processed count and any remaining exception
count. Fetch counts Fetched source and standalone results; Init counts completed targets; Pull counts Synced checkout
results, so refresh-only exceptions do not increment it; Merge counts reported repository results. These counts include
unchanged, blocked, and failed results where reported, not just successes; absent matches are not included. Expected
blockers such as divergence and local changes are warnings, including local changes blocking a branch-pinned standalone
Pull; operation errors fail the run.
Diagnostics retains structured Pull error details. A short terminal can show fewer than ten exception rows; the footer
counts all hidden exceptions. Press `4` for Diagnostics to find warnings and failures hidden by the cap.

In older versions `M` opened Agent Matrix. Use `3` now; `M` can change repositories. Use `4` for Diagnostics.

See `winter-workspace context ws/fetch`, `winter-workspace context ws/init`, `winter-workspace context ws/pull`, and
`winter-workspace context ws/merge` for the underlying commands.

- `t`: change the grid layout, until the dashboard ends; the configuration is not written.
- `q`: quit.
- Enter: open the repository of the table's row, or the environment of the grid's cell.
- Tab, or Ctrl+K and Ctrl+J: move between the table and the grid.
- Arrows or `h`, `j`, `k`, `l`, PageUp, PageDown, Home, End, Ctrl+Home, and Ctrl+End: move in the focused table.

### Environment

The worktrees of one environment, and the detail of the repository under the cursor.

- `r`: refresh now. `q`: go back.
- `j` and `k`: move down and up the repositories. `h` and `l`: scroll the table left and right.
- Tab: move between the table and the commit graph; the arrows, PageUp, PageDown, Home, and End then move or scroll the
  one that has the focus.

### Repository

The detail of one standalone or source checkout.

- `r`: refresh now. `q`: go back.
- Up, Down, PageUp, PageDown, Home, and End: scroll.

### Services

The service inventory shows workspace and feature services. Tab changes section, the arrows select a service,
and Enter opens its details. `u` starts, `d` stops, and `R` restarts one selected service when the observed state
allows it. The service must be declared and unambiguous in its scope. The dashboard checks the selection again
before acting.
It refuses Docker lifecycle actions on scope-specific clients and existing containers, and refuses stop or restart on
running tmux workloads. Those name-based operations cannot guarantee they will reach the displayed instance. The
service commands remain available for explicit provider operations from the shell.

Only one repository operation, reconciliation, or service lifecycle action can run at a time. A second request is
refused. Switching tabs does not release the running operation.

Details show the service's available CPU and memory history, provider information, and a bounded stream of logs
when the service can be followed. Logs require a verified, uniquely addressable service; multiple replicas and services
whose ownership cannot be verified cannot be followed. Vertical scrolling pauses the view; Left and Right pan sideways.
Press `f` to resume, or Esc or `q` to return to the inventory. `q` from the inventory quits; `r` refreshes status.
Switching tabs stops the live log follower and clears its viewport. CPU and memory sampling and service status
continue to refresh, so readings and chart points within the history window are available on return. Returning to an
open detail starts a new follower.

### Agent view

Agent Matrix reads extension manifests and agent definitions and uses the same table format as `winter-workspace agents`:
code defaults, global overrides, and
the effective agent matrix. It shows `[stale]` or `[missing]` beside affected copies, any overrides matching no
installed agent, and the legend. Opening the view and `r` reread the configuration and copies without writing them.
A load error appears in the view
and is kept in Diagnostics; a refresh keeps the viewport where possible.

`I` runs `winter-workspace ws init` with no arguments against the configuration on disk. This can change the workspace
and run setup commands. Only one run at a time is allowed per session. The run is non-interactive: the dashboard hides
its output and gives every child empty stdin and `GIT_TERMINAL_PROMPT=0`. This does not prevent a program such as
`ssh` from opening the terminal itself.

You can keep navigating. After 60 seconds the dashboard warns if the run is still going. It reports the outcome once,
keeps failures in Diagnostics, and reloads the agent view. Switching tabs leaves the run active. Quitting restores
the terminal immediately, then waits for the run to finish without printing its outcome. Ctrl+C during that wait
interrupts the run and exits with status 130.

These movement keys and `q` are fixed screen keys, subject to the sequence behavior above:

- Up/Down, `k`/`j`, PageUp/PageDown, and Home/End scroll the page vertically. `q` quits.
- When the tables are wider than the terminal, Left/Right or `h`/`l` pan them horizontally.
  Ctrl+PageUp/Ctrl+PageDown pan by a screen width.

### Diagnostics

Session failures appear newest first. Enter opens the selected failure; Esc or `q` closes its details.

- `q`: quit from the list. `c`: clear the history. `r`: reread it.
- Arrows, PageUp, PageDown, Home, End, Ctrl+Home, and Ctrl+End: move and scroll.

An active screen's new failure may also be shown for a few seconds at the bottom right. A matrix load failure discarded
after its screen closes or a newer request supersedes it is recorded in history without a notice.

### Winter

The Winter tab shows animated snow. `h` and `l` change its direction; `j` slows it down and `k` speeds it up.
`[tui.dashboard] winter_fps` sets the target frame rate at launch. It accepts integers from 1 through 120 and falls
back to 60 when absent or invalid.

## Keybindings

`[keybindings]` rebinds the actions below. The two `workspace.jump_*` bindings also apply in Environment detail.
The footer shows a label when the screen exposes that action as a native binding.

| Action | Screen | Default | Footer |
| ------ | ------ | ------- | ------ |
| `workspace.refresh` | Workspace | `r` | Refresh |
| `workspace.ws_fetch_all` | Workspace | `F` | Fetch all |
| `workspace.ws_init_all` | Workspace | `I` | Init all |
| `workspace.ws_pull_all` | Workspace | `P` | Pull all |
| `workspace.ws_merge_all` | Workspace | `M` | Merge {main} |
| `workspace.open_log` | Workspace | `` | none |
| `workspace.cycle_layout` | Workspace | `t` | Cycle layout |
| `workspace.open_agent_matrix` | Workspace | `` | none |
| `app.quit` | Workspace | `q` | Quit |
| `worktree.open_detail` | Workspace | `<enter>` | none |
| `workspace.jump_prev` | Workspace | `<C-k>` | none |
| `workspace.jump_next` | Workspace | `<C-j>` | none |
| `worktree.refresh` | Environment | `r` | Refresh |
| `worktree.open_log` | Environment | `` | none |
| `worktree.back` | Environment | `q` | Back |
| `worktree.cursor_left` | Environment | `h` | none |
| `worktree.cursor_down` | Environment | `j` | none |
| `worktree.cursor_up` | Environment | `k` | none |
| `worktree.cursor_right` | Environment | `l` | none |
| `standalone.refresh` | Repository | `r` | Refresh |
| `standalone.open_log` | Repository | `` | none |
| `standalone.back` | Repository | `q` | Back |
| `agent_matrix.refresh` | Agent view | `r` | Refresh |
| `agent_matrix.ws_init` | Agent view | `I` | ws init |

`agent_matrix.ws_init` runs `winter-workspace ws init`, which can change the workspace.
Keybindings whose ids start with `plugin.` are ignored without a report; extensions do not register dashboard actions.
An empty default means there is no binding until you configure one.

```toml
[keybindings]
leader = "\\"
timeoutlen = 1000

[keybindings.bindings]
"workspace.open_log" = "<leader>l"
```

- `leader`: the keys `<leader>` stands for. The default is a backslash.
- `timeoutlen`: the milliseconds to wait for the next key of a sequence. The default is 1000.
- `[keybindings.bindings]`: quoted action ids, each with a key spec. A bindings table in `.winter/config.local.toml`
  replaces the shared one whole.

The keymap is loaded once, at launch: a change to `[keybindings]` takes effect when the dashboard is started again.

### Key specs

A key spec is one key, or a sequence of keys written one after another, such as `gg`.

- A character is that key; an uppercase letter is the shifted one. `<` and `>` enclose names: the `<` key is written
  `<<>`, and `>` cannot be bound.
- A name in angle brackets is a named key: `<enter>`, `<cr>`, or `<return>`; `<tab>`; `<space>`; `<bs>` or
  `<backspace>`; `<esc>` or `<escape>`; `<del>` or `<delete>`; `<insert>`; `<up>`, `<down>`, `<left>`, `<right>`;
  `<home>`, `<end>`, `<pageup>`, `<pagedown>`; `<f1>` to `<f12>`.
- `<C-x>` is Ctrl, `<A-x>` or `<M-x>` is Alt, and `<S-x>` is Shift. They combine, as in `<C-A-x>`. `<S-x>` on a letter
  is the uppercase letter.
- `<leader>` is the leader's keys.

A complete binding that also starts a longer sequence runs when `timeoutlen` passes without another key. A terminal
that does not report keys the kitty way sends Ctrl+I as Tab, Ctrl+M as Enter, and Ctrl+[ as Esc, so `<C-i>`, `<C-m>`,
and `<C-[>` never fire there.

### Fixed keys

Only the actions listed above can be rebound. Ctrl+C and Ctrl+Q, the movement keys a screen takes itself, such as the
arrows and Tab, the Diagnostics list's `q`, `c`, and `r`, and the agent view's `q` are not actions. The paragraph that
opens Screens and keys says when a binding or a screen's own key wins elsewhere.

### Reports

Three problems are reported, each in a notice titled `keybindings` when the screen that holds the action opens. Nothing
else is: a key the terminal never sends, or one the screen takes first, has no report. No report discards another
binding.

- An invalid key spec for an action with a default reports
  `keybindings: action '<id>': invalid key spec '<spec>' (<reason>); using default '<default>'`.
- An invalid key spec for an action without a default reports
  `keybindings: action '<id>': invalid key spec '<spec>' (<reason>); left unbound`.
- An unknown action id, reported on the workspace screen: `keybindings: unknown action id '<id>' in config; ignored`.
- Actions of one screen on the same key: `keybindings: <id>, <id> all bind '<key>'; only <id> takes effect`.

A `leader` that does not parse ends the command before the dashboard opens, with
`keybindings.leader '<leader>' is not a key spec: <reason>` and exit 1.

## Layouts

`[tui.dashboard] layout` chooses the grid's first layout: `auto`, `repos-as-rows`, `repos-as-columns`, or `list`. `auto`
resolves to `repos-as-rows` with no environment; otherwise to `list` with one project, to `repos-as-rows` with more
projects than environments, and to `repos-as-columns` in every other case. `winter-workspace ws status --json` reports
the configured and the resolved layout in its `dashboard` block, without the dashboard.

`[tui.dashboard] standalone_max_rows` caps the visible data rows of the standalone repository table. It defaults
to 11, accepts integers from 1 through 65,534, and rejects invalid values when loading configuration. Restart
the dashboard to use a different cap.

## Legend

- `+N`: ahead of the main branch. `-N`: behind it.
- `N files`: uncommitted paths.
- `[+N, -N]`: ahead of and behind the tracked branch, where that is not the main branch.
- `[+]`: the tracked branch is not pushed yet.
- `·`: clean. `-`: the environment does not hold the repository. `?`: it cannot be read.
- The badge beside an environment summarizes its observed workloads: `●` all running, `○` all stopped, `◐` a mix,
  or `—` unknown or no workloads observed. Workspace services and interactive utility panes do not count.

## Freshness

The workspace screen refreshes every 30 seconds, and at once on `r`. These take effect at the next refresh:

- The `[[project_repository]]` and `[[standalone_repository]]` entries, with their `main_branch` and `pinned`.
- Environments created or destroyed.

Service status and repository badges refresh independently, about every five seconds. Observation does not run shell
health checks; unobserved health is shown as unknown.

A configuration file that a refresh cannot load leaves the last good configuration in use, and the failure is recorded in
the failure history. One that cannot be loaded at launch ends the command with its error.

These take effect only when the dashboard is started again:

- `[tui.dashboard] layout`.
- `[keybindings]`: the keymap is loaded at launch, not rebuilt by a refresh.
- The launch configuration used by environment and repository drilldowns. Their `r` reads Git again.
