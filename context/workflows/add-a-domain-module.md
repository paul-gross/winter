# Add a domain module

A domain module is `crates/core/src/<domain>.rs`, with its children in `crates/core/src/<domain>/`, declared by one
`mod` line in `lib.rs` or in its parent's file. Modules stay private: whatever the binary or a test needs is re-exported
by name from `lib.rs`. Where the module sits among the others, and what it may depend on, is in
[structure.md](../architecture/structure.md).

## The entry and its outcome

The entry a command calls takes the ports it is handed and returns a typed value or the module's own error. It writes no
result; the command file does that (see [add-a-command.md](./add-a-command.md)). An entry that reports a condition on
stderr takes a `&mut Diagnostics` and writes through `crates/core/src/diagnostics.rs`. `Diagnostics` is not a port, so
neither `Context` nor `Invocation` carries it. An entry that reports each step as it is reached takes an event sink
instead of returning rows.

A step that runs a declared hook, probe, or lint script goes through the preflight and call in
`crates/core/src/scripts.rs`. Its tests write the scripts into the isolated tree.

## Mapping the error to a `Termination`

The module's error enum has one variant per kind of failure, and each variant maps onto the `Termination` of the same
kind. A configuration failure becomes `Config`, a failed git call becomes `Repo`, an internal failure becomes
`Internal`, and something wrong with what the user asked for, such as an environment name, a selection, or a ref token,
becomes `Command` through the `CommandError` variant that wraps it. A variant that holds its error already boxed is
handed on as it is, so the command file never names the type of an internal failure.

A completed run whose result carries failures, such as a repository that failed, becomes `Termination::Reported` once
the result is written. A run that a sink stopped ends with the ending the sink gave, and an interrupt with
`Termination::Aborted { interrupted: true }`.

The command file usually does the mapping. When more than one command file maps the same error, implement `From` for
`Termination` once, beside the entry, as `provision.rs` does for `ProvisionError`. Defining a new error type is covered
in [add-an-error.md](./add-an-error.md).

## Who may call it

If only domain entries may call the module, add its name to `COMMAND_FILE_NAMES` in `crates/dev/src/architecture.rs` so
that command files are kept away from it. The `mod` line, a `pub use` in `lib.rs`, and that list are all shared edits;
see [split-work-into-parallel-changes.md](./split-work-into-parallel-changes.md).
