//! The agent models: the canonical agent record, the tier table, and the resolution of an agent's model.
//!
//! The module may call `config_load`, `config_model`, `extensions`, `diagnostics`, the read side of the file
//! port, and the error types of `termination`; nothing under `config_model` calls it, and it names no harness type.

pub(crate) mod canonical;
pub(crate) mod matrix;
pub(crate) mod native;
pub(crate) mod overrides;
pub(crate) mod resolve;
pub(crate) mod tiers;
pub(crate) mod yaml;
