# Architecture

How the repository is divided and where a change belongs. Back to the [context root](../index.md).

| Document                             | Read when                                                                                                                   |
| ------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| [structure.md](./structure.md)       | You plan where a change goes, add a package edge or dependency, or touch a port, thread, service, or reconciliation step.   |
| [binary.md](./binary.md)             | You change `crates/cli/`: startup, panics, interrupts, the terminal, tracing export, or the HTTP adapter.                   |
| [extensions.md](./extensions.md)     | A step consumes anything from the workspace's extensions: membership, adoption, manifests, or warnings.                     |
| [test-support.md](./test-support.md) | You need what a test-support helper (`TempTree`, `invoke`, `Git`, `WorkspaceBuilder`, `Collector`) provides and guarantees. |
