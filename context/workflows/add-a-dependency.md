# Add a dependency

A third-party crate goes in the `Cargo.toml` of the package whose source uses it, and in `Cargo.lock`. The gates resolve
nothing over the network, so after `Cargo.lock` changes, run the bootstrap in
[development.md](../tooling/development.md) again.

A dependency between two workspace packages must be one of the edges allowed in
[structure.md](../architecture/structure.md), and adding a fifth package fails the architecture test. Either change
means editing the rules in `crates/dev/src/architecture.rs` and in structure.md, not just a manifest.
