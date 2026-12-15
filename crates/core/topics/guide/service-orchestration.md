---
id: guide/service-orchestration
title: Choose and activate a service provider
---

A service provider starts, stops, and reports the services of a workspace. There are three backends: `docker`,
`process-compose`, and `tmux`. Ask the user which of them runs each part of the application, going by how it already
runs: containers under `docker`, host processes under `process-compose` or `tmux`. A workspace can use more than one.

## Activation

Creating `.winter/config/service-<backend>/config.toml` under the workspace root activates that backend's provider, when
this version holds the backend. Nothing else activates one: no key of `.winter/config.toml`, no option, and no variable.
A `config.local.toml` beside that file activates nothing on its own.

Several providers can be active at once. Their calls are ordered `docker`, `process-compose`, `tmux`; a status report
makes its calls concurrently and merges the answers in that order.

A `config.toml` under the old `.winter/config/winter-service-<backend>/` directory, with none under
`.winter/config/service-<backend>/`, makes every `service` command refuse, whichever backend it is, until the directory
is moved to the new name. Show the user both paths and move it.

## Backends

- `docker`: this build holds this backend; see Docker, below.
- `process-compose`: this build holds this backend; see process-compose, below.
- `tmux`: this build holds this backend; `.winter/config/service-tmux/config.toml` activates it; see tmux, below.

## Docker

`.winter/config/service-docker/config.toml` activates the docker provider. A `config.local.toml` beside it is not read.

### Configuration

The keys of `config.toml`, all optional:

- `project_prefix`: the prefix of the compose project names, in place of the workspace's service prefix.
- `environment_compose_file`: the compose file of every feature environment.
- `workspace_compose_file`: the compose file of the `workspace` scope.
- `[[service]]`: one table per declared service, with a `name` that is unique across both scopes and a `scope` of
  `project` (the default, a feature environment) or `workspace`.

A relative compose path is joined to the configuration directory. There is one compose file per scope: a top-level
`compose_file` key is refused, and so is one file named for both scopes. Any other key is ignored, with one warning on
stderr naming the key and the file.

### Projects and ownership

A scope runs as the compose project `<prefix>-<scope>`, such as `myapp-alpha` or `myapp-workspace`. A container is the
workspace's only when its compose-file label holds the scope's compose file. An absolute path to the same file counts,
even when it uses a different spelling such as a symbolic link. A container of the project with another
label is foreign, and every action that meets one exits 1 and changes nothing. When the containers are the workspace's
after all, such as those created before a compose file moved, remove them by hand with `docker compose -p <project>
down` or `docker rm -f <id>`; Winter runs neither.

### Ports

The provider gives the compose file `WSD_PORT_<NAME>` for each feature service: the feature's port base plus the
service's position in declaration order, `<NAME>` being the service name in uppercase. Reordering the services moves
their ports. A feature service whose uppercase name is not letters, digits, and underscores, two whose uppercase names
are equal, and one positioned beyond the ports of the feature band are each refused when the configuration loads.
Workspace services get no `WSD_PORT_*`; their compose file names `WINTER_WORKSPACE_PORT_BASE` itself.

### What is declared

Only declared services are selected, routed, and covered by the startup gate.

- A service in the compose file and not declared is started by a whole-scope `service up` and removed by a whole-scope
  `service down`, and is reported by `service status` after the declared ones, with a warning.
- A declared service missing from the compose file is reported `stopped`, and a partial `service up` naming it fails.
- A service with several replicas is one declared service, and every replica is started, removed, and reported.
- A scope with no declared service and no compose file is empty, and every action on it succeeds and does nothing.

### Lifecycle

`service down` keeps every volume: no call passes `-v` or `--volumes`. A partial `service down` stops and removes only
the named services. Every successful `service up` then waits for the declared services it started to be ready, for up to
`--timeout` seconds, polling every `WSD_UP_POLL_INTERVAL` seconds (2 unless set); this gate runs with or without
`--wait`. `service restart` restarts the containers in place and reloads no value: a changed value takes `service up`.

### Prerequisites

The doctor checks of the docker provider test that a Docker daemon is reachable (`docker info`) and that the Compose v2
plugin is installed (`docker compose version`). No container is started.

### Platforms

| Dimension       | Varies by                                                                   | What the provider assumes                                                                                 |
| --------------- | --------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| Daemon access   | socket permissions and group, rootless mode, Docker Desktop's context       | the `docker` CLI's own context selection; no `DOCKER_HOST` is set and no socket is read                   |
| Port publishing | Linux bridge publishing, Docker Desktop's forwarder, IPv4 and IPv6 bindings | `PublishedPort` as docker reports it, once per port number, without the host address                      |
| Compose         | the plugin's version                                                        | `ps --format json` as one JSON array or one object per line; `up -d`, `down`, `stop`, `rm -f`, `ps --all` |

## process-compose

`.winter/config/service-process-compose/config.toml` activates the process-compose provider. It runs the services of
each scope as the processes of one process-compose daemon of that scope. A `config.local.toml` beside the file is not
read, and nothing warns that it is not.

### Configuration

Only `[[service]]` tables are read: one per service, with a `name` and a `cmd`. A service has these keys: `cmd`, the
command, run by a shell; `command`, the deprecated name of `cmd`, which warns; `scope`, `project` (the default, a
feature environment) or `workspace`; `cwd`, relative to the scope root; `[service.env]`, a table of strings that may
reference `$NAME`; `port`, a number in `1..=65535`, or `WINTER_PORT_BASE + <offset>`, which the `workspace` scope reads
from `WINTER_WORKSPACE_PORT_BASE`; `[service.health]`, with a `type` of `url` or `cmd`, a `target`, and an optional
`timeout` in seconds; `depends_on`, a list of the bare names of services of the same scope; `[service.startup]`, with
`retries` (0) and `retry_delay` (2 seconds); and `[service.restart]`, with a `policy` of `no`, `on_failure`, or
`always`, and the optional `backoff_seconds` and `max_restarts`.

A fault refuses the whole file when it loads, and no service of either scope starts. These are the faults: a value of
the wrong type, which the message names by its key; a blank or absent `name` or `cmd`; a `log` or `uptime` probe, or any other
`type` but `url` and `cmd`; a `scope` or restart `policy` not named above; a name declared twice, across both scopes; a
`cwd` outside the scope root; a `port` of neither form; a `timeout` that is not above 0; a negative `retries`,
`retry_delay`, `backoff_seconds`, or `max_restarts`; a `[service.env]` key that is not a shell variable name; and a
`depends_on` item that names another scope, an undeclared service, or the service itself, or that closes a cycle.
`target`, `log`, any other key of a `[[service]]` table, and every top-level key but `[[service]]` are ignored, with no
warning, unlike Docker's.

### Processes

Every start of a process, in every scope, unlike tmux, first runs `winter env <scope> --resolve` in its shell, then
exports its `[service.env]`, then runs its `cmd`. So `winter` must be on the `PATH` that `service up` runs with: the
daemon inherits it.

`depends_on` starts a service once each service it names is healthy, or started when that one has no probe, and a
partial `up` starts the services it names with every service they depend on. A `[service.restart]` table alone sets the
restart policy, even `policy = "no"`. Without one, `[service.startup]` with `retries` above 0 restarts the process on
failure, up to `retries` times, `retry_delay` seconds apart, for the whole life of the process, not only its start.

A repeated `up` updates the running daemon: a process whose declaration is unchanged keeps running with its pid, a
changed one restarts, and one no longer declared is stopped and removed.

### Probes

A probe runs once a second, and the process is unhealthy once it has failed for `--timeout` seconds of `service up`,
rounded up. A `url` probe is healthy on a 200 answer to a GET, and no other status, a 204 included; a `cmd` probe is
healthy on exit 0; each answers within its `timeout`. `${NAME}` in a `target` is replaced at `up` from the scope's
environment, that of `service up` with the scope's own variables laid over it, not from `[service.env]`; an unset name
fails the `up`. The substituted `target` and the failure threshold are both written into the scope's `config.json`, so
on the next `up` a changed substituted value restarts its process, and a changed `--timeout` restarts every probed
process. `provision` starts services with a budget of 120 seconds, so a provision after an `up` with another `--timeout`
restarts them too.

### State and logs

The provider's state is under `.winter/process-compose/` in the scope root, `<state>` below: the project file
`config.json`, the daemon's record `state.json`, the daemon's own `daemon.log`, and the control socket. A process logs
to `<state>/logs/<name>.log`. Each start of the process truncates its log, and nothing rotates it or keeps earlier
output. `service logs --follow` starts over at a truncated log and does not repeat the lines it already printed.

The control socket is `<state>/pc.sock` when that path is at most 107 bytes. Otherwise it is
`<runtime>/winter-pc-<uid>/<16 hex>.sock`, where `<runtime>` is `XDG_RUNTIME_DIR` when set and not empty, else the first
writable of `TMPDIR`, `TEMP`, `TMP`, `/tmp`, `/var/tmp`, `/usr/tmp`, and the working directory. When neither path fits,
`up` exits 1 and says to set a shorter `XDG_RUNTIME_DIR`.

### Recovery

A daemon that refuses the calls at its socket is stale. On Linux, `service down` and `service up` read the daemon that
`state.json` records, the leader of its own session. When that daemon is no longer running, they end every process left
in its session and remove the socket file and `state.json`. When it is still running, they exit 1 naming the session and
the socket, and signal nothing: end the daemon, then run `service down` on the scope again. With no readable
`state.json`, which `up` does not write when the daemon does not lead its own session and warns that recovery is
limited, they remove the socket file and end nothing. On any other system a stale daemon makes them exit 1 and change
nothing; by hand, stop the daemon's processes, remove the socket file, then run `service down` on the scope again.

A stopped daemon, such as one sent SIGSTOP, is not stale: it takes the connection and never answers, so every call to it
waits, with no limit and whatever `--timeout` says, until the daemon resumes. Send it SIGCONT, or end it.

### Prerequisites

process-compose 1.122.0 or newer must be on `PATH`. The doctor checks of the process-compose provider report its
version, and `service up` refuses an older one, naming the version found and the one required, and one whose version it
cannot read, showing what `process-compose version` printed.
## tmux

`.winter/config/service-tmux/config.toml` activates the tmux provider. It runs each service in a pane of a tmux session
on a dedicated server, `tmux -L winter`, which is shared by every workspace on the host.

### Configuration

A `config.local.toml` beside the file is an overlay. It replaces the top-level keys `session_prefix`, `env_file`,
`layout_hook`, and `workspace_layout_hook`, merges `[logs]` key by key, and merges a `[[service]]` entry into the
committed one of the same name, key by key (`env` too); any other key of it is not read. The keys of `config.toml`, all
optional:

- `env_file`: a file, relative to the scope root, sourced into the environment of every service.
- `layout_hook`, `workspace_layout_hook`: an executable, relative to the configuration directory, that lays out the
  panes of a new feature session or workspace session; see Sessions, below.
- `session_prefix`: deprecated. It still wins over the workspace's `service_prefix`, with a warning. Set `service_prefix`
  in `.winter/config.toml` instead.
- `[logs]`: `rotate_size_bytes` (10485760), `max_rotations` (5), and `retention_seconds` (604800), all integers.
- `[[service]]`: one table per service, with a `name` and a `target`; the keys below.

A service has these keys: `target`, a pane written `<window>.<pane>`; `cmd`, the command, where an empty one leaves an
interactive shell; `command`, the deprecated name of `cmd`, which warns; `scope`, `project` (the default, a feature
environment) or `workspace`; `log`; `cwd`, relative to the scope root; `depends_on`, a list of patterns; `port`; `[service.env]`,
a table of strings that may reference `${NAME}`; `[service.health]`, with a `type` of `url`, `cmd`, `log`, or `uptime`, a
`target`, and an optional `timeout` in seconds; and `[service.startup]`, with `retries` (0) and `retry_delay` (2 seconds).
A key not named here is ignored, with no warning, unlike Docker's. `log = "memory"` is refused: use `file` or `pane`.
A value of the wrong type is refused when the file loads, naming the key.

### Sessions

A scope runs as the session `<prefix>-<scope>`, such as `myapp-alpha` or `myapp-workspace`, where the prefix is the
workspace's `service_prefix`. Attach with `tmux -L winter attach -t '=<session>:'`. The session carries the user options
`@winter-workspace`, the workspace path, and `@winter-scope`, the scope. Only a session with both marks, of this
workspace, is the provider's: `up` and `down` on a session of the same name without them exit 1, change nothing, and
say it carries no workspace mark. `tmux -L winter list-sessions -F '#{session_name} #{@winter-workspace}'` shows what
runs.

A new session has one pane, `0.0`, and the provider never splits it. A service whose `target` is any other pane needs a
layout hook that makes it: `layout_hook` for the feature scope and `workspace_layout_hook` for the `workspace` scope.
Without one, `up` tears the session down again and exits 1.

A service's launch line runs in its pane's shell. For a feature scope, and for a workspace service with a
`[service.env]`, it first runs `winter env <scope> --resolve`, so `winter` must be on the pane's login-shell `PATH`.

### Logs

`log = "file"` (the default) captures the output of a service to `.winter/logs/<name>.log` under the scope root, each
line stamped with a UTC time and a tab. A segment is `<name>.log`, then `<name>.log.1` to `<name>.log.<max_rotations>`,
the newest first. A log rotates when it reaches `rotate_size_bytes`; each launch, by `up` or `restart`, also moves a
non-empty current log to `.1`. `max_rotations = 0` keeps no rotated segment, and `retention_seconds = 0` disables
retention; neither disables the other, and `rotate_size_bytes` must be positive. An `up` that creates the session
removes rotated segments older than `retention_seconds`, and nothing else is pruned.

`log = "pane"` leaves the output on the pane's screen and captures nothing. `service logs` reads what the pane shows.
Following one emits the lines past a count of the visible pane, so once the pane is full it emits nothing more. This is
on top of the two warnings `service logs` already prints about pane-mode services.

### Ports and probes

A `port` is a number in `1..=65535`, or `WINTER_PORT_BASE + <offset>`; the workspace scope reads
`WINTER_WORKSPACE_PORT_BASE` instead. A `url` probe is healthy on a 2xx answer to a GET, and a `cmd` probe on exit 0, both
within `timeout` (5 seconds when none); `uptime` takes a count and `s`, `m`, `h`, or `d`; and `log` takes a regular
expression in Python's `re` dialect, searched in the last 64 KiB of the log file or the visible pane. A pattern with no
equivalent in this build never reads healthy. A service is `running` only while its pane's shell has a child process, and
its uptime is the longest-running direct child's, never the shell's.

### Recovery

`down` and `restart` end a service by signalling the processes under its pane, which only Linux supports. On any other
system nothing is signalled: a whole or partial `down`, a `restart`, and a startup retry each exit 1 and leave the
session. By hand, list the pane processes with `tmux -L winter list-panes -s -t '=<session>:' -F '#{pane_pid}'`, end
each tree with `pgrep -P` and `kill`, then remove the session with `tmux -L winter kill-session -t '=<session>:'`.

### Prerequisites

The doctor checks of the tmux provider fail when `tmux` is not on `PATH` (`tmux -V`), when `winter` is not on a login
shell's `PATH` (`$SHELL -l -c 'command -v winter'`), and when process inspection is missing (Linux, `pgrep`, and `ps`).
Every other check only warns. The server loads `~/.tmux.conf`, whose `base-index` and `pane-base-index` move the pane
numbers a `target` names, so leave them at 0.

## Use the result

Before starting services in a scratch workspace, create the feature environment with `winter-workspace env create alpha`
if it does not exist, then run `winter-workspace provision alpha` and verify it succeeds. See
`winter-workspace context env/create` and `winter-workspace context provision`. Startup does not check that
provisioning succeeded.

With a provider active and `alpha` provisioned:

- `winter-workspace service up alpha` starts the services of the feature environment `alpha`, after the workspace's
  shared services. `winter-workspace context service/up` gives the patterns and options.
- `winter-workspace service status` reports the state of every service. `winter-workspace context service/status` says
  how to read it.
- `winter-workspace service down alpha` stops the services of `alpha` and leaves the shared ones running.
  `winter-workspace context service/down` gives the patterns.

With none active, each of these exits 1 and names the configuration files that would activate one.

Return to `winter-workspace context guide/walkthrough` for any step left.
