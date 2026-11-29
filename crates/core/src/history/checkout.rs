//! The adoption of a feature branch into every non-pinned worktree of one environment, as `ws checkout` does.

use crate::ref_tokens::RefTokenError;
use crate::termination::{ConfigError, EnvNameError, InternalError, RepoError, SelectionError};

/// Why `ws checkout` ended before any effect.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// The workspace root was not found, or the configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    RefToken(RefTokenError),
    /// A git call of a safety probe failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git could not be started, or a candidate directory could not be listed.
    #[error(transparent)]
    Internal(Box<InternalError>),
}
