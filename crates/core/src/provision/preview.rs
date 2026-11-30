//! The preview of a provision run: what it reports without running anything.

/// What a preview cannot establish without running something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unverified {
    /// Bands and lookups are not resolved; the scope's identity alone is checked.
    ScopeEnvironment,
    /// Required services are not observed, started, or waited for.
    ServiceState,
}
