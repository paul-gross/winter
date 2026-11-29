//! The environments present, as `ws list` reports them.

use crate::termination::{ConfigError, InternalError, RepoError};

/// Why the environments were not listed.
#[derive(Debug, thiserror::Error)]
pub enum EnvListError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A git call made to read the branch of a worktree failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    #[error(transparent)]
    Internal(Box<InternalError>),
}
