<h1 align="center">Winter Workspace</h1>

<p align="center">An agentic development workspace</p>

https://github.com/user-attachments/assets/c90d9fbd-3d00-4c13-a20b-eeec48fa6b6d

<p align="center">
  <b>More demos:</b>
  <a href="./docs/demos/bug-fix.md">Bug fix</a> |
  <a href="./docs/demos/dashboard.md">Dashboard</a> |
  <a href="./docs/demos/provisioning.md">Provisioning</a> |
  <a href="./docs/demos/services.md">Services</a> |
  <a href="./docs/demos/sync.md">Sync</a> |
  <a href="./docs/demos/push.md">Push</a> |
  <a href="./docs/demos/shared-context.md">Shared context</a>
</p>

Give your agents everything they need to work, without tying them to an ADE. In a Winter workspace, agents create and
manage whole environments, not just worktrees. Each one spans your repositories and has its own running services and its
own data, so many agents can build and test in parallel.

Everything the workspace does is a command an agent can run: creating and tearing down environments, syncing
repositories, starting and stopping services. You steer the agents, and a dashboard in the terminal shows you the whole
workspace at once.

## ✨ Features

- **Dashboard**: `dashboard` shows the whole workspace live in your terminal, with the git state of every repository in
  every environment, the running services, the agents, and the diagnostics, and lets you act on them from the keyboard.
  Your own plugins extend it: a plugin in `~/.config/winter/plugins/` adds actions bound to keys and labels shown beside
  each worktree and environment, in every workspace you open.
- **Feature environments**: `env create` adds a worktree of every project on a branch named for the environment and
  gives it a port window of its own; `env destroy` tears it down, services included.
- **Multi-repo git**: `status`, `diff`, `fetch`, `pull`, `push`, and `merge` act across every repository at once,
  targeted with `<env>/<repo>` patterns; `checkout`, `connect`, `reset`, and `restack` manage environment branches.
- **Provisioning**: `provision` brings an environment to a working state in three re-runnable stages, `dependency`,
  `resource`, and `data`, and `provision clean` takes it back down.
- **Services**: `service up`, `down`, `restart`, `status`, and `logs` drive Docker, process-compose, or tmux through one
  interface, per environment or for the whole workspace.
- **Extensions and agents**: standalone repositories contribute skills, agents, context, and hooks, projected into
  Claude Code, Codex, and OpenCode without touching your application repositories.
- **Diagnostics**: `doctor` and `lint` check the workspace against itself, and `inspect` finds paths, dependencies, and
  configuration.
- **Interfaces**: `--json` output for agents and built-in guidance through `winter-workspace context`.

## 🚀 Installation

Install [winter](https://github.com/c5xlabs/winter#-installation) 0.2.0 or newer, then install an exact Workspace
version:

```sh
winter install workspace <version>
```

This fetches that release and leaves every selection as it was. To choose what `winter` runs, select a version as your
default in `~/.config/winter/config.toml`:

```toml
[versions]
workspace = "<version>"
```

A workspace pins its own version in `.winter/config.toml`, and that pin wins over your default inside that workspace.
Bare `winter install` fetches the selected versions.

Run it as `winter workspace …`; `winter` routes the call to the selected version. The installed `winter-workspace` binary
in the version cache is the same version and runs directly.

| Release target                | Notes                    |
| ----------------------------- | ------------------------ |
| `aarch64-apple-darwin`        | macOS 15 or newer        |
| `x86_64-apple-darwin`         | macOS 15 or newer        |
| `aarch64-unknown-linux-musl`  | Statically linked        |
| `x86_64-unknown-linux-musl`   | Statically linked        |

It needs Git at run time, and 2.45 or newer for `env reset`. Service providers need their own programs, as
`winter-workspace context guide/service-orchestration` explains; which provider and platform combinations are supported
is not settled, and a release target does not imply one.

`winter` installs released packages only. It never installs or runs a local build.

## 🏔️ Quick start

From an empty directory:

```sh
winter workspace init
winter workspace repo add git@github.com:example/api.git --main-branch main
winter workspace setup
winter workspace env create alpha
winter workspace provision alpha
winter workspace service up alpha
```

Or let your agent do it. From an empty directory, prompt it:

> Use the `winter workspace` CLI to set up a Winter workspace for my project.

It finds the built-in setup guide and walks you through each step, asking for your repositories as it goes.

## 🧩 How it works

Each declared project is cloned into `projects/<name>/`, which stays on its main branch. A feature environment is a
top-level directory such as `alpha/` holding a worktree of each project on the branch `alpha`. Standalone repositories,
such as extensions, are cloned where the configuration says. Nothing in your application repositories changes: only the
workspace knows about Winter.

Each environment has a port-offset index, recorded in `.winter/state.toml`, and its ports start at `base_port + index *
ports_per_env` (by default 4000 and 20). `env export alpha` prints the environment's variables for a shell, and `service
up` passes them to the services it starts.

Services are declared per provider, and a provider is switched on by creating its configuration file. For containers,
`.winter/config/service-docker/config.toml` names a compose file for the feature environments and one for the workspace,
and lists the services Winter should start and wait on. Each environment runs as its own compose project, and each of
its services gets its port as `WSD_PORT_<NAME>`, counted from the environment's port base in the order the services are
declared.

For processes on the host, `.winter/config/service-process-compose/config.toml` declares each service with its command,
working directory, environment, port, health check, and the services it depends on. Each environment's services run
under a process-compose daemon of their own. In either provider, a service belongs to every feature environment by
default, or to the workspace as a whole, such as a database they all share, and both providers can be active at once.

## ⚙️ Configuration

The workspace is configured in `.winter/config.toml`, shared with everyone who uses it, and `.winter/config.local.toml`,
which holds machine-local settings such as a git identity and stays out of version control.

These variables change how a command behaves:

| Setting                              | Effect                                                                                              |
| ------------------------------------ | --------------------------------------------------------------------------------------------------- |
| `-v`, `WINTER_LOG_LEVEL`             | Log on stderr at `DEBUG`, or at the named level; [`logging`](./crates/core/topics/logging.md)       |
| `WINTER_OTEL_EXPORTER_OTLP_ENDPOINT` | Sends a trace span for each command; [`tracing`](./crates/core/topics/tracing.md) says what is sent |
| `OTEL_SDK_DISABLED=true`             | Turns tracing off whatever the endpoint                                                             |

## 🧭 Principles

What Winter Workspace is for and why it exists; [PRINCIPLES.md](./PRINCIPLES.md) gives the full rationale.

- **Remove the single-agent-flow bottleneck**
  - **Support local ephemeral environments**
- **Separation of application, harness, workspace, and workflow**
- **The workspace is a git repo**
- **Coordinate agentic work across many repositories**
- **Pluggable, choose your tools or bring your own**
- **Read-only views for humans, tools for agents**
- **Local agentic development over distributed agentic development**

## Contributing

Winter Workspace is built by the [Winter Fleet](https://github.com/paul-gross/blizzard). Its own agents write the code,
working in Winter workspaces like the ones described above, so there is no pull request queue to join. What moves it
forward is ideas and suggestions, and those are very welcome: reach out to share yours, and they can be queued into the
fleet to be built.

## License

Source-available under the Functional Source License 1.1 (FSL-1.1-ALv2). Each release converts to Apache License 2.0 two
years after it ships. See [LICENSE](./LICENSE).
