# Command and replay checks

Choose the check for the CLI or replay behavior that changed. Return to [Verification](./index.md).

| Check | Read when |
| ----- | --------- |
| [`workspace:manual-registration`](./matrix.md#workspacemanual-registration) | You change command discovery, argument parsing, or context topics. |
| [`workspace:manual-env`](./matrix.md#workspacemanual-env) | You change `env export`, shell rendering, scope resolution, or export guidance. |
| [`workspace:manual-env-show`](./matrix.md#workspacemanual-env-show) | You change how `env show` reports environment layout, tracking, or runtime state. |
| [`workspace:manual-agents`](./matrix.md#workspacemanual-agents) | You change how `inspect agents` resolves or presents model and effort settings. |
| [`workspace:manual-doctor`](./matrix.md#workspacemanual-doctor) | You change `doctor` wiring, reporting, or events. |
| [`workspace:manual-dashboard`](./matrix.md#workspacemanual-dashboard) | You change dashboard interaction, terminal handling, or runtime display. |
| [`workspace:manual-gates`](./matrix.md#workspacemanual-gates) | You change the gate driver, a Cargo alias, or the scenario target's manifest entry. |
| [Replay a recorded scenario](./scenarios.md#replay) | You compare behavior against a recording using `workspace:scenario`. |
| [Read a replay failure](./scenarios.md#read-a-replay-failure) | You diagnose a mismatch against a recording. |
