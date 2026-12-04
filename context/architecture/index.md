# Architecture

How the repository is divided into packages and modules, and where each kind of change goes.

| Document                       | Read when                                                                           |
| ------------------------------ | ----------------------------------------------------------------------------------- |
| [structure.md](./structure.md) | You locate code or plan test scaffolding, change HTTP adapter or provider-host wiring, add a module or dependency, or need to know what may depend on what. For workspace skill projection, follow its [reconciliation boundary](./structure.md#reconciliation-boundary): bootstrap coordination, harness installation, and shared `init_events`. |
| [changes.md](./changes.md)     | You add a command, an error kind, or a domain module and need the files it touches, or you change a step that reads extensions. |
