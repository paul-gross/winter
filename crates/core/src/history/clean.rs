//! The removal of the untracked content of each selected worktree, as `ws clean` does.

use crate::termination::{ConfigError, EnvNameError, InternalError, RepoError, SelectionError};

/// Why `ws clean` ended before anything was removed.
#[derive(Debug, thiserror::Error)]
pub enum CleanError {
    /// The workspace root was not found, or the configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    /// A git call that lists what would be removed failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git could not be started, or a candidate directory could not be listed.
    #[error(transparent)]
    Internal(Box<InternalError>),
}
