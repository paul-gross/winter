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

- `docker`: this build holds this backend, so `.winter/config/service-docker/config.toml` activates its provider.
- `process-compose`: this build does not yet hold this backend, so its configuration activates nothing.
- `tmux`: this build does not yet hold this backend, so its configuration activates nothing.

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
