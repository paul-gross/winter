# Workspace lifecycle checks

Choose the matrix exercise for the lifecycle step that changed. Return to [Verification](./index.md).

| Exercise | Read when |
| -------- | --------- |
| [`workspace:manual-init`](./matrix.md#workspacemanual-init) | You change `init` or the workspace files it creates. |
| [`workspace:manual-ws-init`](./matrix.md#workspacemanual-ws-init) | You change setup or reconciliation, including environment creation or nested project delegation. |
| [`workspace:manual-provision`](./matrix.md#workspacemanual-provision) | You change what `provision` or `provision clean` runs or how it handles interruption. |
| [`workspace:manual-ws-clean`](./matrix.md#workspacemanual-ws-clean) | You change what `env clean` selects, removes, or reports. |
| [`workspace:manual-ws-prune`](./matrix.md#workspacemanual-ws-prune) | You change `prune` retention, removal, or refresh of extension excludes. |
| [`workspace:manual-ws-destroy`](./matrix.md#workspacemanual-ws-destroy) | You change `env destroy` selection, teardown, hooks, or recovery. |
| [`workspace:manual-interrupt`](./matrix.md#workspacemanual-interrupt) | You change the CLI's SIGINT handling or hook execution. |
| [`workspace:manual-hook-context`](./matrix.md#workspacemanual-hook-context) | As the evaluator, you check whether a cold agent finds hook ownership or isolated script-test guidance. |
