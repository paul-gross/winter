# Split work into parallel changes

Most changes add a file that something discovers and edit no file that another change also edits. Parallel changes stay
independent as long as each one only fills files it alone owns. Before splitting, land every shared edit the work needs
in one first change, with the module files it declares present and empty.

These are added without touching a shared file:

- a command file under `crates/core/src/commands/`, which the build script discovers;
- a test file under `crates/core/tests/` or `crates/cli/tests/`, which Cargo discovers.

These are shared edits:

| Change                                    | Files                                                                                          |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------- |
| A domain module                           | Its `mod` line in `crates/core/src/lib.rs` or its parent's file, and any `pub use` in `lib.rs` |
| A module only domain entries may call     | `COMMAND_FILE_NAMES` in `crates/dev/src/architecture.rs`                                       |
| A command's topic, or a new group         | The reference from the group's topic or `root`; for a group, both `GROUPS` lists               |
| A `Termination` or `CommandError` variant | `crates/core/src/termination.rs`                                                               |
| A port, or a field of `Context`           | `crates/core/src/context.rs` and `crates/core/src/process.rs`                                  |
| A service interface item                  | Its module under `crates/core/src/services/`, and its re-export in `lib.rs`                    |
| A provider host method                    | `crates/core/src/services/host.rs` and every implementation                                    |
| A `Contribution` kind                     | `crates/core/src/extensions.rs`: the variant and its arm in `extensions::adopts`               |
| A third-party crate                       | The package's `Cargo.toml`, and `Cargo.lock`                                                   |
| A context document                        | The index of its area                                                                          |

The procedures for each kind of change are in [add-a-command.md](./add-a-command.md),
[add-a-domain-module.md](./add-a-domain-module.md), [add-an-error.md](./add-an-error.md), and
[add-a-dependency.md](./add-a-dependency.md).
