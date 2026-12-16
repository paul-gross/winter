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
count. Fetch counts Fetched source and standalone results; Setup counts completed targets; Pull counts Synced checkout
results, so refresh-only exceptions do not increment it; Merge counts reported repository results. These counts include
unchanged, blocked, and failed results where reported, not just successes; absent matches are not included. Expected
blockers such as divergence and local changes are warnings, including local changes blocking a branch-pinned standalone
Pull; operation errors fail the run.
Diagnostics retains structured Pull error details. A short terminal can show fewer than ten exception rows; the footer
counts all hidden exceptions. Press `4` for Diagnostics to find warnings and failures hidden by the cap.

In older versions `M` opened Agent Matrix. Use `3` now; `M` can change repositories. Use `4` for Diagnostics.

See `winter-workspace context fetch`, `winter-workspace context setup`, `winter-workspace context pull`, and
`winter-workspace context merge` for the underlying commands.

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

Agent Matrix reads extension manifests and agent definitions and uses the same table format as `winter-workspace inspect agents`:
code defaults, global overrides, and
the effective agent matrix. It shows `[stale]` or `[missing]` beside affected copies, any overrides matching no
installed agent, and the legend. Opening the view and `r` reread the configuration and copies without writing them.
A load error appears in the view
and is kept in Diagnostics; a refresh keeps the viewport where possible.

`I` runs `winter-workspace setup` with no arguments against the configuration on disk. This can change the workspace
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
- `p`: open the plugin inventory, a scrollable list of every plugin declaration found at launch and why each is or is
  not enabled (see [Plugins](#plugins)). Esc or `q` returns to the failure list with its rows, cursor, and scroll
  unchanged. The inventory is not part of the failure history, and it never shows a plugin's command.
- Arrows, PageUp, PageDown, Home, End, Ctrl+Home, and Ctrl+End: move and scroll.

An active screen's new failure may also be shown for a few seconds at the bottom right. A matrix load failure discarded
after its screen closes or a newer request supersedes it is recorded in history without a notice.

### Winter

The Winter tab shows animated snow. `h` and `l` change its direction; `j` slows it down and `k` speeds it up.
`[tui.dashboard] winter_fps` sets the target frame rate at launch. It accepts integers from 1 through 120 and falls
back to 60 when absent or invalid.

## Plugins

A plugin is a directory with a `winter-plugin.toml` that declares actions. The dashboard finds every declaration once,
at launch, and lists them in the plugin inventory (`p` in Diagnostics). A key bound to a `background` action runs its
program; a key bound to a `terminal` action hands the terminal to its program. See
[Plugin action keys](#plugin-action-keys).

A personal plugin is active at the next launch in any workspace, with no edit to that workspace, unless another enabled
source claims its id, such as a granted workspace plugin: then both are disabled as `duplicate`. A workspace or
extension plugin is active only once it is granted and the dashboard is started again; see [Freshness](#freshness).

Sources, each a directory holding `winter-plugin.toml`:

| Source | Location | Enabled by |
| ------ | -------- | ---------- |
| Personal | `~/.config/winter/plugins/<id>/`, symlinks included | Being installed there |
| Workspace | `<workspace>/.winter/plugins/<id>/` | A grant |
| Extension | The extension's project or standalone checkout, never an environment worktree | A grant, and the extension must be adopted under `adopt_extensions` |

`~` is the home the dashboard was launched with; `XDG_CONFIG_HOME` is not consulted. For a personal or workspace
plugin, the `id` in the declaration must equal its directory's name.

A workspace or extension plugin runs code from a place the workspace controls, so it needs a grant in
`~/.config/winter/dashboard.toml`. The workspace configuration never grants anything.

```toml
[[enable]]
workspace = "/home/me/work/winter"
directory = "/home/me/work/winter/.winter/plugins/gitlab"
id = "gitlab"
```

- `workspace`, `directory`, and `id` are compared as written, with no `~`, variable, or link resolved. They must equal
  the canonical workspace root, the canonical plugin directory, and the plugin's `id`.
- A grant covers the code and the updates at that location. A directory that later leads somewhere else is not covered.
- A grant file that cannot be read, is not TOML, or holds a record with a missing, unknown, or wrong-typed key, a
  relative path, or an invalid id grants nothing. The inventory says so.
- With no home, there are no personal plugins and no grants.

Inventory labels:

- `enabled`: the source is trusted and its declaration is valid. Its actions are listed.
- `not granted`: a workspace or extension source with no matching grant.
- `invalid`: a trusted source whose declaration cannot be used, with the reason.
- `duplicate`: two or more trusted sources claim one id. Every claimant is disabled and each names the others' paths.
  An ungranted source never disables an enabled one.
- `not adopted`: an extension whose dashboard contribution adoption does not take.

### A personal plugin

This declaration in `~/.config/winter/plugins/nvim/winter-plugin.toml` adds two shortcuts. `nvim.py` stands for your
own program in the same directory.

```toml
version = 1
id = "nvim"

[[actions]]
id = "open"
title = "Open in Neovim"
key = "o"
scopes = ["worktree", "standalone"]
command = ["python3", "nvim.py", "open"]
mode = "background"

[[actions]]
id = "diff-env"
title = "Diff environment"
key = "D"
scopes = ["worktree"]
command = ["python3", "nvim.py", "diff-env"]
mode = "background"
```

`o` works on a worktree and on a standalone repository. `D` works on a worktree, and its program reads the paths of
that environment's worktrees from `selection.environment.worktrees`. Pressing `o` on the standalone repository `docs`
sends the program this [request](#the-request):

```json
{
  "version": 1,
  "kind": "action",
  "id": "open",
  "workspace": { "root": "/home/me/work/winter", "main_branch": "main" },
  "selection": {
    "scope": "standalone",
    "repository": { "name": "docs", "path": "/home/me/work/winter/docs", "main_branch": "main" }
  }
}
```

### Observations

An enabled plugin's observers run on the workspace overview: on each accepted refresh, and again when you return to it
from another screen. A return during a refresh waits for that refresh. While the overview is stale, after a failed
refresh, nothing is observed again until a refresh is accepted. Changing the layout or moving the cursor runs nothing.
What an observer says follows the native status of each worktree cell and environment header, in every layout, labelled
with the plugin's id. A long line is cut short at the column's width limit; the native status never is.

- `~`: the observer has not answered yet. Dimmed text is its previous answer, while a new one is awaited.
- `!`: the observer failed here, or what it would be asked about is too large to send.
- `?`: the observer was not asked, because what it would be asked about cannot be read.
- `…`: the line is clipped.

A failure changes only that plugin's marks. A run that fails as a whole is also recorded in Diagnostics.

Environment detail observes its own environment, apart from the overview: on each refresh it accepts, and again when you
return to it. Leaving or closing it cancels what it was asking. Its header carries the environment's marks, and a
Contributions column beside the native status carries each worktree's. Below, a Contributions section shows the selected
worktree's observations and then the environment's in full, wrapped, with the reason an observer gave for a failure.
Text that does not fit ends in `…`; on a terminal too short to leave Commit History its heading and a line, the section
is left out. Moving the cursor or changing pane runs nothing. Observers are not shown in repository detail.

To link an action to an observation, set `requires = "mr"` on the action, where `mr` is an observer in the same
plugin that covers every scope of the action. The observer may return a private `target` object alongside its spans.
The dashboard copies it into the action request as `target` only when the selected subject's current observation
has been shown in full. If the grid clips it, open environment detail to see the full text. A refresh, resize or
loss of visibility before dispatch cancels permission; wait for the full observation and press the key again.

### A GitLab-style observer and action

For example, a personal plugin at `~/.config/winter/plugins/gitlab/winter-plugin.toml` can pair a read-only
observer with an action. `gitlab.py` is your own program, run from the plugin directory:

```toml
version = 1
id = "gitlab"

[[observations]]
id = "mr"
scopes = ["environment", "worktree"]
command = ["python3", "gitlab.py", "observe"]

[[actions]]
id = "open-mr"
title = "Open MR"
key = "m"
scopes = ["worktree"]
requires = "mr"
command = ["python3", "gitlab.py", "open"]
mode = "background"
```

The observer reads one JSON object on stdin, with `version: 1`, `kind: "observe"`, its `id`, `workspace`,
and `items`. Each item has an opaque `ref` and a `selection`: an environment selection has `scope` and
`environment`; a worktree selection also has `repository`, but its environment has only `name` and `path`, not
the sibling worktree list. Return one result per requested ref on stdout, for example:

```json
{
  "items": [
    {"ref": "r0", "spans": [{"text": "2 merge requests", "tone": "normal"}]},
    {"ref": "r1", "spans": [{"text": "!482", "tone": "accent"}, {"text": " ✔", "tone": "success"}],
     "target": {"url": "https://gitlab.example/team/api/-/merge_requests/482"}},
    {"ref": "r2", "spans": [{"text": "!517", "tone": "accent"}, {"text": " ✗", "tone": "error"}],
     "target": {"url": "https://gitlab.example/team/web/-/merge_requests/517"}}
  ]
}
```

Refs are only valid in the request that supplied them; echo them rather than deriving identity from their spelling.
An item may instead contain `empty: true` or an `error` string. Missing or duplicate results fail that item;
unknown refs are discarded. Observers must only read the workspace and external systems: a grant permits execution,
but does not enforce read-only behavior.

When `m` is eligible on the first worktree, the action reads the normal action request with the additional top-level
`"target": {"url": "https://gitlab.example/team/api/-/merge_requests/482"}`. The URL is private: the dashboard
does not render or log it. The action may use it to open the MR; it must treat the request as data. If the observation
is clipped, stale, failed, or has no target, the action does not run.

### Older Python plugins

A `plugin.py` is never read, imported, or run. It is reported with its path in the inventory: in a personal or workspace
plugin directory, in a standalone repository, and in an adopted extension, whether or not a `winter-plugin.toml` sits
beside it. A `[keybindings.bindings]` id that starts with `plugin.` and names no enabled plugin's action is reported as
an unresolved binding, with its key; this includes the old two-part form. Neither kind of report enters the failure
history, and no other keybinding is affected.

Replace each older registration with a declaration:

| Older registration | Replacement |
| ------------------ | ----------- |
| Action callback | An `[[actions]]` entry whose command reads the selection. Use `mode = "terminal"` for a tool that needs the terminal. |
| Decorator | An observation that returns styled text and an optional private target. |
| Detail panel | A short observation, and an action that opens the detailed result. |
| Click command | A separate command-line program, optionally bound to an action. The dashboard does not import the command. |
| Textual screen | A separate terminal program started by a `mode = "terminal"` action. |

An action is a shortcut inside the dashboard; a Click command is a program you run yourself. Observations run on the
workspace overview and in environment detail; repository detail shows none yet.

## Keybindings

`[keybindings]` rebinds the actions below. The two `workspace.jump_*` bindings also apply in Environment detail.
The footer shows a label when the screen exposes that action as a native binding.

| Action | Screen | Default | Footer |
| ------ | ------ | ------- | ------ |
| `workspace.refresh` | Workspace | `r` | Refresh |
| `workspace.fetch_all` | Workspace | `F` | Fetch all |
| `workspace.setup_all` | Workspace | `I` | Setup all |
| `workspace.pull_all` | Workspace | `P` | Pull all |
| `workspace.merge_all` | Workspace | `M` | Merge {main} |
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
| `agent_matrix.setup` | Agent view | `I` | setup |

`agent_matrix.setup` runs `winter-workspace setup`, which can change the workspace.
Keybindings whose ids start with `plugin.` bind plugin actions; see [Plugin action keys](#plugin-action-keys).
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

## Plugin action keys

A plugin action's binding id is `plugin.<plugin id>.<action id>`. Its key is the declared `key`, unless
`[keybindings.bindings]` sets one under the full quoted id, such as `"plugin.nvim.open" = "<leader>o"`. Overrides use
the same leader, modifiers, sequences, and `timeoutlen` as native bindings. With `"plugin.nvim.open" = "yp"`, `open`
runs on `y`, then `p`.

A key works where the focus is: the action runs at the most specific of its declared scopes that the focus offers.

| Focus | Scopes, most specific first |
| ----- | --------------------------- |
| Worktree cell, or a row of Environment detail | worktree, environment, workspace |
| Environment label, or an absent worktree | environment, workspace |
| Standalone table row, or its detail | standalone, workspace |
| Root, product, harness, or repository-only label | workspace |
| Loading, or any other tab | none |

Native keys always win. A plugin key is refused when it holds Ctrl+C or Ctrl+Q, starts with a tab key (`1` to `5`),
Enter, Esc, Tab, an arrow, Page Up or Down, Home or End (or `h`, `j`, `k`, `l` on the overview), or equals, starts, or
extends a native binding of that screen. A refused or invalid override is reported and the declared key is tried; a
refused or invalid declared key leaves the action unbound there. When two plugin actions bind the same keys where both
apply, both ids are reported and neither works there; elsewhere each keeps its key. A `plugin.` id that names no
enabled action is reported and ignored.

While a plugin sequence is pending, the footer shows its continuations. A key that completes one binding and starts a
longer one waits `timeoutlen` before it runs. Moving the cursor, switching screens, or a refresh that changes what the
screen shows drops a pending sequence; it never runs against a new selection.

### The request

An action's program reads one JSON object. `version` is 1, `kind` is `"action"`, `id` is the action's id within its
plugin, `workspace` holds `root` and `main_branch`, and `selection` depends on the scope the action ran at:

| `selection.scope` | Other keys of `selection` |
| ----------------- | ------------------------- |
| `workspace` | none |
| `environment` | `environment` |
| `worktree` | `environment`, and `repository`: the selected worktree |
| `standalone` | `repository` |

- A repository has `name`, `path`, and `main_branch`: its entry's own, or the workspace's when the entry sets none.
- A worktree is a repository with `branch`, null when the head is detached; `upstream`, the remote-tracking branch's
  short name such as `origin/feature/x`, or null when none is set; and `head`, the full commit id, or null on a branch
  with no commit.
- An environment has `name`, `path`, and `worktrees`: every present worktree in configuration order, the selected one
  included. Absent worktrees are omitted. If one cannot be read, the action is refused.

Paths are absolute. For an action linked by `requires`, the request also includes a top-level `target` object
copied from the selected observation. Actions that omit `requires` receive no `target`.

### Running an action

A `background` action runs when its key completes. The dashboard captures the selection the screen showed, as a JSON
[request](#the-request). It checks that the plugin directory and the selected checkouts are still what they were, then
runs the declared `command` once, literally and without a shell, with the plugin directory as its working directory. The
request is its only input, on stdin, then end of input. The program runs in a session of its own with no controlling
terminal, with the dashboard's environment and, when tracing is on, the action's own `TRACEPARENT` (and `TRACESTATE`, or
none). Its output is never read into a notice, Diagnostics, or a trace. It has 10 seconds; quitting the dashboard stops
it.

Moving the cursor never retargets a captured request. Before dispatch, switching or closing screens, refreshing,
resizing, or losing sight of the full observation revokes a linked action. Once dispatched, the action receives the
captured request exactly once, even if the selection or observation changes.

One workspace operation, agent setup, service action, or plugin action runs at a time. A plugin key pressed meanwhile
posts a notice, `Wait for the current workspace operation to finish`, and starts nothing; it is not queued. The action
counts as running until the dashboard has finished with its program.

When it ends, a notice names the plugin and the action, whatever screen is open: `<title> succeeded` for exit status 0,
or an error saying why not: the plugin moved and the dashboard must be restarted, the selection changed since it was
captured, the program could not start, timed out, wrote too much, or exited nonzero. A failure is also recorded in
Diagnostics under `Plugin <id>: <title>`, without the command, request, paths, or output. The focus does not move.

A `terminal` action is admitted, checked and reported exactly as a `background` one, but its program is given the
terminal. The dashboard leaves its screen, and the program runs with the terminal as its stdin, stdout and stderr, the
request on descriptor 3 (read-only, from its start), the plugin directory as its working directory, and the same
environment and trace variables. It has no time limit. Ctrl+C reaches the program, not the dashboard. When the program
ends, the dashboard comes back at the same selection, with whatever was typed meanwhile dropped, and posts the same
notice as for a background action; a program that stops is ended and reported as failed. An interrupt sent to the
dashboard itself ends the program and then the session, with exit 130.

`requires` is optional. If declared, it must name an observer in the same plugin that covers every action scope;
otherwise the action remains unbound. Reports appear as notices when a screen opens, and the plugin inventory in
Diagnostics lists the effective keys by area and every key conflict.

## Layouts

`[tui.dashboard] layout` chooses the grid's first layout: `auto`, `repos-as-rows`, `repos-as-columns`, or `list`. `auto`
resolves to `repos-as-rows` with no environment; otherwise to `list` with one project, to `repos-as-rows` with more
projects than environments, and to `repos-as-columns` in every other case. `winter-workspace status --json` reports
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
- Plugin sources, grants, and enablement: plugins are registered at launch, and neither a refresh nor the overview's
  30-second reload rescans them. Restart the dashboard after adding, removing, or granting a plugin.
- The launch configuration used by environment and repository drilldowns. Their `r` reads Git again.
