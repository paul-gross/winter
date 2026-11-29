//! The ref tokens of a ref the user types: `{main}`, `{master}`, and `{default}`, each for the main branch of
//! the repository the ref is expanded against.

use crate::termination::repr;

/// Why a ref cannot be expanded. `token` is the name between the braces.
#[derive(Debug, thiserror::Error)]
pub enum RefTokenError {
    #[error(
        "unknown ref token '{{{token}}}' in {}; accepted aliases: {{main}}, {{master}}, {{default}}",
        repr(.r#ref)
    )]
    Unknown { token: String, r#ref: String },
    #[error(
        "repository {} has no main_branch configured; cannot expand '{{{token}}}' in {}",
        repr(.repo),
        repr(.r#ref)
    )]
    NoMainBranch {
        repo: String,
        token: String,
        r#ref: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_token_names_the_token_the_ref_and_the_aliases() {
        let error = RefTokenError::Unknown {
            token: "mian".to_owned(),
            r#ref: "origin/{mian}".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "unknown ref token '{mian}' in 'origin/{mian}'; accepted aliases: {main}, {master}, {default}"
        );
    }

    #[test]
    fn a_missing_main_branch_names_the_repository_the_token_and_the_ref() {
        let error = RefTokenError::NoMainBranch {
            repo: "api".to_owned(),
            token: "main".to_owned(),
            r#ref: "origin/{main}".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "repository 'api' has no main_branch configured; cannot expand '{main}' in 'origin/{main}'"
        );
    }
}
