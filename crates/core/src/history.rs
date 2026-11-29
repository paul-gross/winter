//! The commands that move or discard what a worktree holds: `ws checkout`, `ws reset`, and `ws clean`.

pub(crate) mod checkout;
pub(crate) mod clean;
pub(crate) mod reset;

/// A rule of a history command that the invocation violates.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// `ws clean --json` was given neither `--force` nor `--dry-run`, so it could not ask before removing.
    #[error("`ws clean --json` needs `--force` or `--dry-run`")]
    JsonNeedsForce,
}
