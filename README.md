# winter-workspace

This repository is the Rust source of the `winter-workspace` binary. `winter-workspace --help` (or `-h`) groups the
root commands and lists `env`, `inspect`, `repo`, `service`, and `standalone`. Use `help GROUP`, `help GROUP COMMAND`,
or `GROUP COMMAND --help` to drill down. `provision` runs on its own and has a `clean` subcommand.
Run `winter-workspace context` for the [guidance hub](./crates/core/topics/root.md) or `winter-workspace context guide`
for the [setup walkthrough and related guides](./crates/core/topics/guide.md). The binary is distinct from the installed `winter`.

## Building

The repository is a Cargo workspace. With a Rust toolchain installed through `rustup`, build the binary from the
repository root:

```bash
cargo build
```

The binary is written to `target/debug/winter-workspace`.

## Usage

`env export SCOPE [--resolve]` prints POSIX-shell `export` lines for `workspace` or a registered feature environment.
Without `--resolve`, command values are masked and no lookup runs; with it, configured lookups run and real values,
including secrets, are printed. Read `winter-workspace context env/export` for shell evaluation, configuration layering, and
lookup timeout and terminal behavior.

`init` creates a workspace in the directory it is started in: `.winter/config.toml`, `AGENTS.md`, and `CLAUDE.md`. A
directory that already holds `.winter/config.toml` is refused. Like the other mutating commands, it must only be
exercised in the scratch locations permitted by [AGENTS.md](./AGENTS.md). Read `winter-workspace context init` for what
it does with agent files that are already there.

`repo add` and `repo remove` edit the workspace configuration it finds at or above the working directory, and
`standalone update` fetches, resets branches, may stash changes, and writes the workspace lock; `standalone freeze`
writes the lock and configuration.
`prune` removes directories, links, and files of the workspace it finds there and rewrites its exclude file.
`connect` and `disconnect` write the git configuration of the worktrees of that workspace.
`env destroy` removes worktrees, environment directories, exclude blocks, and index records of the workspace it finds
there, stops the services of the environments it destroys and removes their provider state, and uses the installed
`winter` for teardown in nested workspaces.
`reset` moves the branches, indexes, and tracked files of the worktrees of that workspace.
`env clean` removes the untracked files and directories of the worktrees of that workspace.
`restack` rewrites a chain of environment branches and can leave a worktree mid-rebase for manual recovery.
`provision` and `provision clean` run the shell commands the configuration of that workspace declares.
`fetch` fetches into the source checkouts and standalones of that workspace and fast-forwards source checkouts.
`pull` does that too, and moves the branches of its worktrees and standalones, may stash their changes, and writes
its lock.
`status --fetch` fetches into its source checkouts and fast-forwards them.
`push` pushes worktrees and standalones to their remotes and fast-forwards the local copies of the branches pushed,
in the source checkouts and in any clean worktree that has one checked out.
`merge` merges into the worktrees and standalones of that workspace.
`checkout` moves the environment branch and `HEAD` of the worktrees of one environment and writes their git
configuration; with `--force` it discards changes and overwrites untracked files there.
The terminal dashboard can change checkouts, run workspace setup, and change workloads through explicit shortcuts.
Use a scratch workspace when exercising them and read `winter-workspace context dashboard` for their scope and keys.
[AGENTS.md](./AGENTS.md) states where the binary may run. It is on no `PATH`: from a directory that rule permits, it is
started by its path, as in `<checkout>/target/debug/winter-workspace --help`, where `<checkout>` is the path of the
repository root.

`repo remove <type>/<name>` removes a `[[project_repository]]` or `[[standalone_repository]]` block from the shared
configuration (`--local` selects the local file). Inline arrays such as `project_repository = [{ ... }]` are refused:
the command fails without changing the file or printing a success result. Removal edits configuration only; existing
checkouts, linked worktrees, their contents, and git state are preserved.

`repo add <URL>` appends a `[[project_repository]]` block to the shared configuration, or a `[[standalone_repository]]`
block with `--standalone`; `--local` writes the machine-local file, which is created when absent. Inline arrays such as
`project_repository = [{ ... }]` are refused without changing the file. A standalone whose location, with symbolic links
followed, is that of a declared standalone is refused, and the file is left unchanged. Adding edits configuration only:
nothing is cloned.

`setup` clones missing source checkouts and standalones, verifies existing ones, and updates managed workspace
content. It runs configured repository commands on every invocation, including repeats; those commands must be safe to
rerun. `setup --all` reconciles the workspace and then every environment that holds a worktree of the first project.
`env create NAME` creates or reconciles one feature environment: it records its port-offset index and adds one worktree
per project under `<env>/`. Read `winter-workspace context setup` and `winter-workspace context env/create` for ordering,
recovery, and scope.

`env list` lists feature environments, and `env index NAME` reports the recorded or suggested port-offset index
without allocating it.
`env show SCOPE [--json]` shows the path, port allocation, worktree tracking, and runtime information where available
for `workspace` or a registered feature environment. It is read-only and never resolves secret lookups.
It infers tmux state from panes and processes; Docker and process-compose report unavailable.
Read `winter-workspace context env/show` for the limits of runtime and port information.

`prune` removes material the workspace once managed and no configuration declares now: undeclared clones under
`projects/`; clones and agent copies that a leftover workspace exclude block names; and dangling links in
`.claude/skills`, `.claude/agents`, and `.codex/skills`. It retains a clone that could hold work, for example one with
uncommitted or untracked changes, with commits no remote-tracking branch holds, with stashes or linked worktrees, or
with no `.git`. This command never removes retained material: delete it by hand. It lists what it found and asks first:
`--dry-run` only lists, `--force` does not ask, and `--json` needs one of the two. Once the removals ran it exits 0,
even when one of them failed, so read its lines. Ignored files go with a removed clone. Read `winter-workspace context
prune`.

`connect PATTERNS... FEATURE_BRANCH` makes the branch each matched worktree has checked out follow that branch of
`origin`, so that a plain `git push` from it reaches the branch. A detached worktree gets the settings of the branch
named as its environment and a warning: it stays detached, and a plain `git push` fails there until that branch is
checked out. `connect` also sets `push.default=upstream` in the repository's shared configuration, which the source
checkout and the worktrees of every environment read. `disconnect PATTERNS...` removes the upstream of the branch
but leaves `push.default` as it is. A pattern is `<env>/<repo>`, and a bare `<env>` means all of its repositories. Both
commands write git configuration only: nothing is fetched, and the branch need not exist yet. Pinned worktrees are
skipped, and the first failure stops the run with exit code 1, keeping what was already written. Read
`winter-workspace context connect`.

`env destroy PATTERNS...` tears down the feature environments the patterns name or match, one at a time: it removes each
project's worktree, the environment directory when nothing else is in it, the environment's exclude block, and its
port-offset index. Before the worktrees go, it stops the environment's services in every active provider and removes the
state of each provider that stopped. Branches stay in the source checkouts, and whatever else the environment directory
holds stays. It refuses an environment whose worktrees hold uncommitted work, or whose nested workspaces hold
uncommitted or unpushed work, and with more than one pattern or any glob it asks first: `--force` does not ask and
removes that work, `--dry-run` only reports, naming also the nested environments that would be destroyed and the nested
workspaces whose services would be stopped, and `--json` prints one event per line. A nested workspace that cannot be
read keeps its environment, with `--force` too. Before anything is removed, each nested workspace's environments are
destroyed by the installed `winter ws destroy`, and then its workspace services are stopped by `winter service down workspace`
where it holds a service provider's
configuration file, `.winter/config/service-<backend>/config.toml` or its old `winter-service-<backend>/` counterpart; a
failure of either keeps the environment, with `--force` too. It exits 1 when any environment failed. Like the other
mutating commands, it must only be exercised in the scratch locations permitted by [AGENTS.md](./AGENTS.md). Read
`winter-workspace context env/destroy`.

`fetch [PATTERNS]...` fetches `origin` once for each project that has a matched worktree, every worktree when no
pattern is given, through its source checkout `projects/<name>`, and fast-forwards that checkout when it is on the
project's main branch. Feature worktrees are not changed. A source checkout on another branch is fetched, warned about,
and not moved. `--standalone` fetches the standalones instead and moves none of them, and `--all` does both. A project
whose source checkout is missing or is no git repository fails; it is not skipped. Such a failure, and a fetch or
fast-forward that fails, does not stop the other repositories, and the command ends with exit code 1. `--json` prints one
event per line as it happens. Read `winter-workspace context fetch`.

`push [PATTERNS]...` pushes each matched worktree that has commits, every worktree when no pattern is given, one at a
time. A worktree that is not pinned goes to the branch it tracks on `origin`; a first push creates that branch, and a
worktree that tracks none fails. A pinned worktree is pushed with `git push origin`, which lands where git's
configuration says, and is left out unless `--include-pinned` or `--only-pinned` is given. The local branch of the name
pushed to is then fast-forwarded when it matched the remote before the push, together with the clean worktree, of any
environment, that has it checked out. `--standalone` pushes the standalones instead, holding one whose `ref` is a tag or
a commit, and `--all` does both. It exits 1, after writing its result, when a push failed, a repository had no upstream,
or an environment was skipped. `--json` prints one document. Read `winter-workspace context push`.

`pull [PATTERNS]...` refreshes each project as `fetch` does, then integrates each matched worktree onto the
upstream its own branch tracks, and a worktree of a pinned project onto `origin/<main_branch>`. Only a fast-forward is
tried unless `--merge` or `--rebase` is given, and `--autostash` carries uncommitted changes through. `--standalone` and
`--all` reach the standalones, whose pins hold or advance. A failed refresh, or a checkout whose integration fails or is
refused, ends the command with exit code 1 and stops no other checkout; a worktree that tracks nothing and a held pin do
not. Read `winter-workspace context pull`.

`merge TARGET... REF` merges one local ref into each matched worktree, fetching nothing; `{main}` in the ref
stands for the main branch of each repository. A worktree is only fast-forwarded unless `--merge` or `--no-ff` asks for a
merge commit, and a merge that conflicts is aborted. `merge --standalone REF` takes only the ref and merges into the standalones, holding those
pinned to a tag or commit, and `--all` does both. `--exclude-pinned` and `--only-pinned` choose among pinned worktrees,
`--autostash` carries local changes across, and a repository that fails does not stop the others: the command ends with
exit code 1. Read `winter-workspace context merge`.

`reset PATTERNS... REF` runs `git reset` to `REF` in each matched worktree, all-or-nothing: it checks every one
first, and one that cannot be reset keeps all of them where they are. The mode is `--mixed` unless `--soft` or `--hard`
is given. `--hard` discards uncommitted changes of tracked files, and removes or overwrites anything untracked or
ignored that stands where `REF` has a file or directory, an untracked directory with everything in it. It refuses a
worktree with changes to tracked files or with commits its upstream lacks, but nothing refuses the loss of what is
untracked. Over more than one worktree it asks first. `--force` does not ask and does not make those two checks, and
`--dry-run` only reports. `{main}` in `REF` stands for each repository's main branch. Tracking and a detached `HEAD` are
kept, pinned worktrees are never moved, and each moved worktree's previous commit is reported. When git fails on one,
the ones already moved stay moved and the rest are not attempted. It exits 1 on a refusal or a failure. Like the other
mutating commands, it must only be exercised in the scratch locations permitted by [AGENTS.md](./AGENTS.md). Read
`winter-workspace context reset`.

`env reset ENV [--dry-run] [--json]` returns every non-pinned worktree of one environment to its locally known
`origin/<main>` and disconnects its upstream. This command requires Git 2.45+ for `--no-lazy-fetch`.
Before changing any worktree it checks them all for unpublished commits,
dirty tracked files, unsafe Git state, and untracked or ignored paths that would be overwritten. `--dry-run` previews
the result. It resets tracked files without fetching or cleaning. If Git fails while applying the plan, earlier
worktrees and the failing worktree may already have changed. Read `winter-workspace context env/reset` for recovery steps.

`env clean PATTERNS...` removes the untracked files and directories of each matched worktree, as `git clean -fd` does:
ignored files stay, pinned worktrees are never cleaned, and nothing removed can be brought back. It first lists every
path and asks, for one worktree too; `--force` does not ask, `--dry-run` only lists, and `--json` needs one of the two.
Worktrees are cleaned one at a time, each reported as it is done, and the report says what was removed, a file created
after the question included. When git fails during a removal, the run stops, names what is gone and which worktrees
were not reached, and exits 1; when it fails during the first listing, the command ends with git's error before anything
is removed. Like the other mutating commands, it must only be exercised in the scratch locations permitted by
[AGENTS.md](./AGENTS.md). Read `winter-workspace context env/clean`.

`restack ENV... BASE` replays dependent environment branches, top of stack first in the arguments and bottom first in
execution. This rewrites history and can stop mid-rebase. Read `winter-workspace context restack` for preview,
boundary selection, and recovery before running it.

`status [PATTERNS]...` shows the git state of every matched worktree, every worktree when no pattern is given, and
of the source checkouts, standalones, drift, and orphans of the whole workspace. It changes nothing and fetches nothing
unless `--fetch` is given, which runs the project fetch first. `status --json` prints one snapshot with
`schema_version` 1. Parse `status --fetch --json` as JSON Lines: fetch events come first, one per line, followed
by the snapshot. It exits 0 when there is nothing to report; 1 when there is, and when a pattern is of the wrong shape
or the configuration does not load; and 2 when the state cannot otherwise be gathered. Read
`winter-workspace context status`.

`checkout ENV FEATURE_BRANCH` puts every worktree of one environment that is not pinned on that branch of `origin`
and connects it, fetching nothing; a repository without the branch starts from its main branch. Every worktree is
checked first, and one refusal moves none: a branch no repository has, a repository with neither ref, changed tracked
files, unpushed commits, or untracked files in the way. `--new` starts a branch no repository has, and `--force`
bypasses the last three, discarding that work. Worktrees are moved one at a time, and the first failure stops the run,
keeping what already moved. It exits 1 when a worktree was refused, failed, or was not attempted. `--json` prints one
document. Like the other mutating commands, it must only be exercised in the scratch locations permitted by
[AGENTS.md](./AGENTS.md). Read `winter-workspace context checkout`.

`diff [PATTERNS]...` prints one unified diff across the matched worktrees, every one of them when no pattern is
given: the unstaged changes, the staged ones with `--staged`, or with `--branch` the commits since `HEAD` left
`origin/<main>`. With `--no-headers` the diffs of one environment apply with `git apply` from a copy of the environment
directory, unless they hold a binary file or an unresolved conflict. It only reads. Read
`winter-workspace context diff`.

`inspect dependencies` shows workspace dependencies, `inspect agents` shows agent model and effort settings, and
`inspect path KIND` reports the directory for an artifact kind.

`inspect worktrees --status` adds the git counts of each location: the commits ahead of and behind the main branch of
`origin` and the number of dirty files for a worktree, the same against the upstream of its branch for the workspace
root, and none for a standalone. It runs the `git` found on `PATH`, searching `/bin` and then `/usr/bin` when `PATH` is
unset. Git gets the environment the binary was given, less `WINTER_LAUNCH_TIME`, with `GIT_SSH_COMMAND` set to `ssh -o
ConnectTimeout=10 -o ServerAliveInterval=30 -o ServerAliveCountMax=3` unless the environment already sets it, an empty
value included, and with `LANGUAGE` and `LC_ALL` set to `C`. A git call that fails for a worktree ends the command with
exit code 1: nothing is written to stdout, and the failure is written once to stderr, and once more as a log record
under `-v`.

`inspect fingerprint` prints a 64-character hexadecimal digest of the workspace definition: the tracked content of the
workspace repository, and the name and tracked content of each standalone. `--json` prints the digest with the commit,
tree, and dirty flag of each repository. Untracked files, `projects/`, feature environments, and history are outside it,
so two checkouts of one definition have one digest. It reads no network and never writes the index of a repository: its
only writes to a repository are unreferenced objects, and it makes a scratch index under `TMPDIR`, or `/tmp` when that
is unset or empty, which it removes. A missing checkout or a failed git call ends the command with exit code 1.

`standalone freeze [REPOS]...` pins each selected unpinned standalone to its current commit: it writes
`ref = "<commit>"` into the configuration file that declares it, `.winter/config.toml` first and then
`.winter/config.local.toml`, and records a `commit` entry in `.winter/config.lock`. It uses no network and checks
nothing out. A standalone that already declares a `ref` is reported as already pinned. A checkout that is missing, that
is no repository, or that has uncommitted changes is refused and the command ends with exit code 1, and `--force` pins
a dirty checkout. A standalone that neither file declares as a block is refused. `--force` belongs to `standalone freeze`,
and `--autostash` to `standalone update`; using either on the other command exits 2.

`standalone update [REPOS]...` re-pins the standalone repositories that declare a `ref`: it fetches `origin`, resolves the ref
again as a remote branch, then a tag, then a commit, checks the result out, and records it in `.winter/config.lock`. A
branch is reset to `origin/<ref>`, so commits only the local branch held are left to the reflog. A standalone already on
the recorded commit is reported up to date and the lock is not rewritten. Each REPO is a name or a glob over the names;
a name that is no pinned standalone ends the command with exit code 1 before anything is changed, and a glob that
matches nothing is no error. A checkout with uncommitted changes is not re-pinned and the command ends with exit code 1,
unless `--autostash` is given. That option stashes only tracked changes and tries to restore them afterwards.
**Avoid `--autostash` when only untracked files have changed:** Git creates no stash, so the restore can pop a
pre-existing stash. A restore conflict leaves the stash in place and prints a warning. Read
`winter-workspace context standalone/update` for details. One standalone that fails does not stop the next.
`--json` prints one event per line as it happens.

`provision PATTERNS...` installs the dependencies, creates the resources, and loads the data of each matched feature
environment, running the `[provision]` handlers of the configuration stage by stage: `dependency`, `resource`, `data`.
`--stage` runs one stage, `--destroy` and `--reset`, each with `--stage` or `--name`, run the other commands, `--seed`
runs resource and then data, `--name SCOPE.NAME` runs one handler, `--dry-run` runs nothing, and `--json` prints one
event per line. Nothing asks for confirmation: a destructive command of a workspace-scope handler runs only under
`--name workspace.<name>`. Each command is a fresh `sh -c` with the caller's permissions. A stage whose handlers require
services checks them first and starts only the ones not running, through the active providers; with none active, such a
stage fails unless `--no-service-check` is given. `provision clean PATTERNS...` runs only the declared `clean` commands.
It requires `--confirm-clean` for execution or `--dry-run` for preview, and takes `--stage`, `--name`,
`--no-service-check`, and `--json`. Use `provision -- clean` to provision an environment literally named `clean`.
Both provisioning forms exit 0 when everything
succeeded or only globs matched nothing, 1 on a failure, a refusal, or an interrupt, and 2 on a usage error. Read
`winter-workspace context provision` and `winter-workspace context provision/clean`.

`service status [PATTERNS]...` reports the state of the matched services, every one when no pattern is given, as the
service providers answer it, and changes nothing; `--json` prints one document. Each failure is one line on stderr, the
document printed then is incomplete, and the exit code is that of the first: a failing provider's own, or 1 when the
variables of a scope cannot be computed. A provider configuration under the old `winter-service-<backend>/` directory
alone is refused, naming where to move it. The docker, process-compose, and tmux providers are built in: a
`.winter/config/service-<backend>/config.toml` under the workspace root activates that backend's provider. With no
active provider it reports that none is active, naming the configuration files that would activate one, and exits 1.
Read `winter-workspace context service/status`.

`service down PATTERNS...`, also `service stop`, stops the matched services. Every call is made whatever the earlier ones
returned, each failure is one line on stderr, and the exit code is that of the first, as for `service status`. A glob
never matches `workspace`, so the shared services stop only when it is named. A configuration under the old directory
name is refused as for `service status`. With no active provider, which is every workspace without a provider
configuration, it reports that none is active and exits 1. Read `winter-workspace context service/down`.

`service restart PATTERNS...` restarts the matched services and no others. Every pattern is checked before anything is
restarted, and a refused one is named in one line on stderr and ends the command with exit code 1. Each provider is
called at most once; a failed call is one line on stderr, the other providers are still called, and the exit code is
that of the first failing provider. No runtime values are loaded again unless the provider runs the installed
`winter env SCOPE --resolve`, and no readiness is checked. With no active provider, which is every workspace without a
provider configuration, it exits 1. Read `winter-workspace context service/restart`.

`service up PATTERNS... [--wait] [--timeout SECONDS]`, also `service start`, starts the matched services, the
workspace's first when no pattern names `workspace`. A failing call ends the start it belongs to: it is one line on
stderr, one more names the calls not attempted, when there are any and no interrupt ended the start, and what had
started stays started. When no pattern names `workspace` and none of several providers declares a workspace service, the
command exits 1 naming `'workspace'` though the patterns are started. `--wait` then polls until every selected service
is observed and none is unhealthy; it does not say the workload is prepared. `--timeout`, `120.0` by default, is the
time of each start call and of the wait; what a start call does with that time is the provider's own, which
`winter-workspace context guide/service-orchestration` gives for each provider. The exit code is that of the first
failure, as for `service status`, and 1 for a wait that times out. A configuration under the old directory name is
refused as for `service status`. With no active provider, which is every workspace without a provider configuration, it
reports that none is active and exits 1. Read `winter-workspace context service/up`.

`service logs PATTERNS...` prints the log backlog of the matched services, the last 200 lines unless `--tail N` or
`--tail all` says otherwise, taken over every provider of a backlog together. `--since` and `--until` bound the timestamped records,
and `--timestamps` opens each line with its time. With more than one active provider, a pattern that matches nothing is
warned about and the others are still served. A failed provider is one line on stderr, the others are still read, and
the exit code is that of the first failing provider. `-f` or `--follow` follows every provider at once and prints the
lines in the order they arrive; each provider applies the tail itself, and it is not applied again to the combined
lines. One provider's end does not end the others, and the first failure is the first in the order they ended. With no
active provider, which is every workspace without a provider configuration, it exits 1. Read
`winter-workspace context service/logs`.

## Migrating commands

These spellings apply to `winter-workspace`. Calls delegated to the installed `winter` use that executable's interface.

| Previous spelling | Current spelling |
| --- | --- |
| `ws init [--all]` | `setup [--all]` |
| `ws init NAME` | `env create NAME` |
| `ws list`, `ws destroy`, `ws clean`, `ws index` | `env list`, `env destroy`, `env clean`, `env index` |
| `env SCOPE [--resolve]` | `env export SCOPE [--resolve]` |
| `clean PATTERNS...` | `provision clean PATTERNS... --confirm-clean` (or `--dry-run`) |
| `provision clean` to provision an environment named `clean` | `provision -- clean` |
| `ws status`, `ws diff`, `ws fetch`, `ws pull`, `ws push`, `ws checkout`, `ws connect`, `ws disconnect`, `ws reset`, `ws restack`, `ws prune` | Drop `ws`; the command now runs at the root |
| `ws merge REF TARGET...` | `merge TARGET... REF`; for standalones only, `merge --standalone REF` |
| `ws update`, `ws update --freeze` | `standalone update`, `standalone freeze` |
| `ws worktrees`, `ws fingerprint` | `inspect worktrees`, `inspect fingerprint` |
| `graph`, `agents`, `space` | `inspect dependencies`, `inspect agents`, `inspect path` |
| `context setup` and `context setup/...` for onboarding | `context guide` and `context guide/...` |

Command topics follow their new paths, such as `context env/create` and `context status`. Use `context setup`
for reconciliation. Other commands keep their spellings, including the `service start` and `service stop` aliases.

## Tracing, exit codes, and logging

### Tracing

A command can send one trace span to a trace collector over the network. It does so only when tracing is switched on,
and it is off unless the environment switches it on.

- **The switch.** Tracing is on when `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` is set and not blank. The installed `winter`
  reads the same variable, so a shell set up for that tool switches tracing on for this binary as well.
- **The kill switch.** `OTEL_SDK_DISABLED=true` turns tracing off, whatever the endpoint variable holds.
- **Ignored.** The generic `OTEL_EXPORTER_OTLP_*` variables neither switch tracing on nor change the request.
- **Where it goes.** The span is sent in one `POST` request (`dashboard` sends several, as below) to the value of the
  endpoint variable followed by `/v1/traces`, at the end of each invocation that names a command or a group, its `--help` and its usage errors
  included. `--version`, the root help, and a command line that names neither a command nor a group send nothing.
  Nothing is sent either when `TRACEPARENT` says its caller did not sample the trace, or when the exporter cannot be set
  up, as on a machine whose certificate store holds no certificate.
- **What is sent.**
  - The name of the span, which is `winter` followed by the command path, as in `winter env index`, and the same text as
    the attribute `winter.workspace.command`.
  - The attribute `error.type` when the exit code is not 0: one name from a fixed list that says how the invocation
    ended, such as `Usage`.
  - For `env export`, the attribute `winter.workspace.env`: the part of SCOPE before the first `/`, unless it is empty or `workspace`.
    This can include an unregistered name, even when the command fails.
  - The instants the span started and ended, and its ids. The start is the time `WINTER_LAUNCH_TIME` gives when that
    variable holds a valid one. When `TRACEPARENT` names a sampled trace, the trace id and the parent span id are the
    ones it gives.
  - The service name, which is `OTEL_SERVICE_NAME`, else the `service.name` entry of `OTEL_RESOURCE_ATTRIBUTES`, else
    `winter-workspace`, and every other entry of `OTEL_RESOURCE_ATTRIBUTES`.
  - The headers listed in `WINTER_OTEL_EXPORTER_OTLP_HEADERS`, which may hold credentials, with two exceptions. A
    `content-type` is not sent: the export always carries the protobuf one. A header whose value is not legal in an HTTP
    header is not sent, and a log record under a logging switch names it, without its value.
  - What the tracing library and the HTTP client add of their own, such as the name of the instrumentation scope and a
    `User-Agent` header.
- **What is never sent.** Apart from the scope prefix disclosed as `winter.workspace.env`, no argument or option value is sent.
  No path, message, command output, lookup command line, or resolved scope value is sent, and no value of the
  environment other than those named in this section.
- **Redirects.** A redirect the collector answers is followed, so the request and the configured headers can go to an
  address the collector names.
- **Proxies.** The HTTP client reads the proxy variables `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY`, in
  capitals or in lower case. When one names a proxy for the endpoint, the export goes through that proxy, and a user
  name and a password in the address of the proxy are sent to the proxy.
- **The dashboard.** `dashboard` also sends spans while it runs, not only when it ends.
  - Each refresh or load is a trace of its own, linked to the command span, with `winter.workspace.command` `winter dashboard`.
  - The spans that have ended are sent about every 5 s, in one request for each such flush and none when nothing ended.
  - A failed export during the session is never reported.
  - When it quits, the last request holds the command span and whatever was not yet sent, and the bound below is still
    100 ms. A last request that is not sent in that time is named only by a log record under a logging switch.
- **The bound.** The end of a command waits for the export for 100 ms at most.
- **A failed export.** It changes neither stdout nor the exit code. It is reported only as a log record on stderr, and
  only under a logging switch: `-v`, or a valid `WINTER_LOG_LEVEL` at `ERROR` or below.

### Exit codes

| Code    | Meaning              | When                                                                                                                                                     |
| ------- | -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0`     | Success              | A command completed; `help`, `-h`, `--help`, or `--version`.                                                                                               |
| `1`     | Failure              | A command failed; a configuration error; a failed git call; a stdout that cannot be written; an internal failure; a declined confirmation; an interrupt. |
| `2`     | Usage error          | An unknown command or option, a missing or unexpected argument, or no command: the bare root or a bare group.                                            |
| `130`   | Interrupted          | An interrupt while the calls of `service status` or `service logs` run, or during the wait of `service up --wait`.                                       |
| `1–255` | Provider passthrough | `service status`, `down`, `restart`, `up`, or `logs` with a failing provider: that provider's exit code, the first of several.                           |

An interrupt, Ctrl-C, ends the invocation at once with the notice `aborted` on stderr and exit code 1, not 130. While
the phases of `provision` or `provision clean` run, it instead waits for the running command, starts nothing more, writes what was
not attempted, and ends with `aborted` and exit code 1; under `--dry-run` it ends at once. While the status calls of
`service status` run, it instead waits for them, prints no result, and exits 130. While the stop calls of `service down`
or the start calls of `service up` run, it waits for the running one, makes no later one, and exits 1. While a call of
`service restart` runs, it waits for that call, calls no further provider, and ends with `aborted` and exit code 1.
While a call of a `service logs` backlog runs, it waits for that call, calls no further provider, prints nothing more,
and exits 130. While `service logs --follow` runs, it stops every provider, prints no further record, and exits 130.
During the wait of `service up --wait` it exits 130, after what the command had already written. These calls run only
in a workspace with an active provider, docker, process-compose, or tmux, and in any other no interrupt gives 130. A
process that was started with the interrupt signal ignored leaves it ignored, and an interrupt does nothing to it.

### Logging

Log records go to stderr. Without a switch the threshold is `WARNING`. `-v` logs at `DEBUG` and wins over the variable.
`WINTER_LOG_LEVEL` sets the threshold by name, in any letter case: `DEBUG`, `INFO`, `WARNING` or `WARN`, `ERROR`,
`CRITICAL` or `FATAL`, and `NOTSET`, which leaves the threshold at `WARNING`. Any other value is ignored silently.

A warning that is no log record is written to stderr whatever the threshold. `repo list` writes one when the projects
the configuration declares and the directories under `projects/` disagree: one line that names the declared projects
with no directory and the directories no project declares.

## Contributing

[AGENTS.md](./AGENTS.md) is the entry point for contributors and their agents. [PRINCIPLES.md](./PRINCIPLES.md) states
the tenets behind Winter and why it exists.

## License

Source-available under the Functional Source License 1.1 (FSL-1.1-ALv2). Each release converts to Apache License 2.0 two
years after it ships. See [LICENSE](./LICENSE).
