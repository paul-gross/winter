//! The entry of `winter lint`. Its children are `pub(crate)` submodules no command file names.

pub(crate) mod builtin;
pub(crate) mod ignore;
pub(crate) mod scopes;

use crate::termination::{ConfigError, InternalError, LintScopeError, SelectionError};

/// What `winter lint` refuses or cannot do.
#[derive(Debug, thiserror::Error)]
pub enum LintError {
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Scope(LintScopeError),
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Internal(Box<InternalError>),
}
