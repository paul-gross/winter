//! The restack of a chain of environments. This file holds the errors of `ws restack`.

pub(crate) mod execute;

use crate::ref_tokens::RefTokenError;
use crate::termination::{ConfigError, InternalError, RepoError};

/// Why the tokens of a chain are refused, before anything is read. `element` is one element of the chain as typed.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("restack requires at least one ENV and a trailing BASE")]
    OneToken,
    #[error("Empty chain element is not allowed")]
    EmptyElement,
    #[error("Invalid chain element '{element}' — restack takes literal env names, not globs")]
    GlobElement { element: String },
    #[error("Invalid chain element '{element}' — restack has no '<env>/<repo>' scoping")]
    ScopedElement { element: String },
    #[error("Empty BASE is not allowed")]
    EmptyBase,
}

/// Why a restack could not be planned. The run ends before any write.
#[derive(Debug, thiserror::Error)]
pub enum RestackError {
    /// Root discovery and the load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A token of BASE or of the cut that cannot be expanded.
    #[error(transparent)]
    RefToken(RefTokenError),
    /// A git read of a worktree that failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git that could not be started.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_chain_error_renders_the_specs_wording() {
        let element = || "it's*".to_owned();
        let cases = [
            (
                ChainError::OneToken,
                "restack requires at least one ENV and a trailing BASE",
            ),
            (
                ChainError::EmptyElement,
                "Empty chain element is not allowed",
            ),
            (
                ChainError::GlobElement { element: element() },
                "Invalid chain element 'it's*' — restack takes literal env names, not globs",
            ),
            (
                ChainError::ScopedElement { element: element() },
                "Invalid chain element 'it's*' — restack has no '<env>/<repo>' scoping",
            ),
            (ChainError::EmptyBase, "Empty BASE is not allowed"),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }
}
