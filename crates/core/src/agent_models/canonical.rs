//! The canonical agent record an agent file is read into.

use super::yaml::YamlMapping;
use crate::config_model::Vendor;

/// An agent as its canonical file declares it.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalAgent {
    /// The identity: `<prefix>-<name>` names every installed copy.
    pub name: String,
    pub description: String,
    /// A label, checked against the tier table only when resolved.
    pub model_tier: String,
    pub tools: Option<Tools>,
    pub body: String,
    /// The `claude:`, `codex:`, and `opencode:` blocks as written, key order kept.
    pub blocks: Vec<(Vendor, YamlMapping)>,
}

/// The tools an agent is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tools {
    /// `"*"`.
    All,
    /// A list of strings, possibly empty.
    List(Vec<String>),
}
