# Add an error

`Termination`, in `crates/core/src/termination.rs`, has one variant for each way an invocation ends, and each error enum
it carries has one variant for each kind of failure. Add a variant together with the behaviour that first returns it. If
the work is split into parallel changes, add it ahead of that behaviour in the first change (see
[split-work-into-parallel-changes.md](./split-work-into-parallel-changes.md)).

- A `Termination` variant that carries an error type holds it in a `Box`.
- A new `Termination` variant also adds its name, as a literal, to `Termination::error_type`. That name is the
  `error.type` attribute of a trace span. The names are a closed vocabulary: a name is never renamed and never reused
  for a different ending. The match has no catch-all arm, so the compiler points you to it.
- A domain module's own error enum lives in that module. If its failures end the invocation as `Command`, give
  `CommandError` a variant that wraps the enum, and re-export the enum from `lib.rs` together with the types its
  variants carry.

[rust.md](../standards/rust.md) has the rules every error type follows. How a module's error maps onto `Termination` is
covered in [add-a-domain-module.md](./add-a-domain-module.md).
