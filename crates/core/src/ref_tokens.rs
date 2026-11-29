//! The ref tokens of a ref the user types: `{main}`, `{master}`, and `{default}`, each for the main branch of
//! the repository the ref is expanded against.

use crate::termination::repr;

/// The names a token may hold. Each stands for the main branch of the repository.
pub(crate) const ALIASES: [&str; 3] = ["main", "master", "default"];

/// `ref` with every token replaced by `main_branch`, and every other character as typed.
///
/// A token is `{`, a run of characters that holds no brace, and `}`, where the `{` does not follow `@`, so that
/// git's own `@{…}` reaches git unchanged. Tokens are taken left to right, and what replaces one is not read for
/// another. The first token that cannot be expanded refuses the ref: one that is no alias, or any token when
/// `main_branch` is empty. `repo` is the name that the second refusal carries.
pub fn expand(r#ref: &str, repo: &str, main_branch: &str) -> Result<String, RefTokenError> {
    let mut expanded = String::new();
    let mut kept_from = 0;
    let mut open = None;
    for (at, character) in r#ref.char_indices() {
        match character {
            '{' => open = (!r#ref[..at].ends_with('@')).then_some(at),
            '}' => {
                let Some(start) = open.take() else {
                    continue;
                };
                let token = &r#ref[start + 1..at];
                if !ALIASES.contains(&token) {
                    return Err(RefTokenError::Unknown {
                        token: token.to_owned(),
                        r#ref: r#ref.to_owned(),
                    });
                }
                if main_branch.is_empty() {
                    return Err(RefTokenError::NoMainBranch {
                        repo: repo.to_owned(),
                        token: token.to_owned(),
                        r#ref: r#ref.to_owned(),
                    });
                }
                expanded.push_str(&r#ref[kept_from..start]);
                expanded.push_str(main_branch);
                kept_from = at + 1;
            }
            _ => {}
        }
    }
    expanded.push_str(&r#ref[kept_from..]);
    Ok(expanded)
}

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

    fn expanded(r#ref: &str, main_branch: &str) -> String {
        expand(r#ref, "api", main_branch).expect("the ref expands")
    }

    fn refused(r#ref: &str, main_branch: &str) -> RefTokenError {
        expand(r#ref, "api", main_branch).expect_err("the ref is refused")
    }

    #[test]
    fn each_alias_expands_to_the_main_branch_wherever_it_stands() {
        assert_eq!(expanded("{main}", "master"), "master");
        assert_eq!(expanded("origin/{default}", "trunk"), "origin/trunk");
        assert_eq!(expanded("{master}..HEAD", "main"), "main..HEAD");
        assert_eq!(
            expanded("{main}...{master}~{default}", "trunk"),
            "trunk...trunk~trunk"
        );
    }

    #[test]
    fn a_ref_with_no_token_comes_back_as_typed() {
        for r#ref in [
            "",
            "HEAD@{1}",
            "@{u}",
            "main@{yesterday}",
            "{a@{u}",
            "{main",
            "main}",
            "}{",
            "release/é {",
        ] {
            assert_eq!(expanded(r#ref, "trunk"), r#ref);
            assert_eq!(expanded(r#ref, ""), r#ref);
        }
    }

    #[test]
    fn a_token_starts_at_the_last_open_brace_before_its_close() {
        assert_eq!(expanded("{a{main}", "trunk"), "{atrunk");
        assert_eq!(expanded("{{main}}", "trunk"), "{trunk}");
        assert_eq!(expanded("é{main}é", "trunk"), "étrunké");
        assert_eq!(expanded("@{u}..{main}", "trunk"), "@{u}..trunk");
    }

    #[test]
    fn the_main_branch_that_replaces_a_token_is_not_expanded_again() {
        assert_eq!(expanded("origin/{main}", "{default}"), "origin/{default}");
        assert_eq!(expanded("{main}", "{mian}"), "{mian}");
    }

    #[test]
    fn a_name_that_is_no_alias_is_unknown() {
        for (r#ref, name) in [
            ("origin/{mian}", "mian"),
            ("{}", ""),
            ("{Main}", "Main"),
            ("{ main }", " main "),
        ] {
            assert!(
                matches!(
                    refused(r#ref, "trunk"),
                    RefTokenError::Unknown { token, r#ref: typed }
                        if token == name && typed == r#ref
                ),
                "{ref}"
            );
        }
    }

    #[test]
    fn a_token_with_an_empty_main_branch_is_refused() {
        assert!(matches!(
            refused("origin/{default}", ""),
            RefTokenError::NoMainBranch { repo, token, r#ref }
                if repo == "api" && token == "default" && r#ref == "origin/{default}"
        ));
    }

    #[test]
    fn the_first_token_that_cannot_be_expanded_refuses_the_ref() {
        assert!(matches!(
            refused("{main}/{one}/{two}", "trunk"),
            RefTokenError::Unknown { token, .. } if token == "one"
        ));
        assert!(matches!(
            refused("{mian}..{main}", ""),
            RefTokenError::Unknown { token, .. } if token == "mian"
        ));
        assert!(matches!(
            refused("{main}..{mian}", ""),
            RefTokenError::NoMainBranch { token, .. } if token == "main"
        ));
    }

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
