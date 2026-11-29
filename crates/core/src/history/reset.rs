//! The move of the pointer of each selected worktree to a ref, as `ws reset` does.

use crate::ref_tokens::RefTokenError;
use crate::termination::{ConfigError, EnvNameError, InternalError, RepoError, SelectionError};

/// Why `ws reset` ended before any effect.
#[derive(Debug, thiserror::Error)]
pub enum ResetError {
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
