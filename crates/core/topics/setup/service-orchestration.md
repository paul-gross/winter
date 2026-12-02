---
id: setup/service-orchestration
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
- `process-compose`: this build does not yet hold this backend, so its configuration activates nothing.
- `tmux`: this build holds this backend; `.winter/config/service-tmux/config.toml` activates it.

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
workspace's only when its compose-file label holds the scope's compose file; a container of the project with another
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

## Use the result

With a provider active:

- `winter-workspace service up alpha` starts the services of the feature environment `alpha`, after the workspace's
  shared services. `winter-workspace context service/up` gives the patterns and options.
- `winter-workspace service status` reports the state of every service. `winter-workspace context service/status` says
  how to read it.
- `winter-workspace service down alpha` stops the services of `alpha` and leaves the shared ones running.
  `winter-workspace context service/down` gives the patterns.

With none active, each of these exits 1 and names the configuration files that would activate one.

Return to `winter-workspace context setup/walkthrough` for any step left.
