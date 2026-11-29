//! The failures of resolving the bands of a scope into its variables. No variant carries a resolved value or a
//! rendered command.

use crate::config_model::EnvFormat;
use crate::scope_env::lookup::LookupError;

/// Why the bands of a scope do not resolve.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolutionError {
    /// A `${…}` that is no reference. `token` is the token as the entry declares it.
    #[error(
        "{band} key '{key}': unsupported substitution token '{token}'. Use ${{NAME}} or ${{NAME+N}} referencing a managed base var or another band entry."
    )]
    Token {
        band: String,
        key: String,
        token: String,
    },
    /// A `${NAME+N}` whose value is no integer, or whose sum does not fit.
    #[error(
        "{band} key '{key}': cannot apply +{offset} to '{name}': its value is not an integer, or the sum does not fit in 64 bits"
    )]
    Offset {
        band: String,
        key: String,
        name: String,
        offset: String,
    },
    /// A `shell = true` entry that references a key command output holds.
    #[error(
        "{band} key '{key}': a shell = true entry may not reference '{name}', a command-derived key — interpolating one command's output into another's shell command string is not supported."
    )]
    ShellReference {
        band: String,
        key: String,
        name: String,
    },
    /// Every entry still pending when a round accepts nothing, sorted by key and then by referenced name.
    #[error(
        "unable to resolve env-band entries after iteration made no further progress:{}",
        each_on_its_line(.0)
    )]
    Unresolved(Vec<Unresolved>),
    #[error(transparent)]
    Lookup(#[from] LookupError),
}

/// One line of an unresolved halt: an entry and why it stayed pending.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{band} key '{key}': {cause}")]
pub struct Unresolved {
    pub band: String,
    pub key: String,
    pub cause: UnresolvedCause,
}

/// Why a pending entry was never resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnresolvedCause {
    /// Nothing visible to the entry can ever supply the name.
    #[error(
        "reference to undefined variable '{name}' — reference a managed base var or another band entry."
    )]
    Undefined { name: String },
    /// The command entry that declares the name ran and did not claim it.
    #[error("reference to '{name}' can never be supplied — '{name}' {why}.")]
    Unclaimed { name: String, why: Unclaimed },
    /// The name reaches itself through pending references.
    #[error(
        "reference to '{name}' is part of a resolution cycle — '{name}' is itself never resolved."
    )]
    Cycle { name: String },
    /// The name is pending for a reason its own line gives.
    #[error(
        "reference to '{name}' is blocked — '{name}' is itself unresolved for a reason reported on its own line."
    )]
    Blocked { name: String },
    /// The name is resolved, but is no workspace-band key, and a workspace-band entry reads it.
    #[error(
        "reference to '{name}' is resolved but not visible here — '{name}' is resolved elsewhere, but is not itself a workspace-band key, and this entry only sees other workspace-band keys."
    )]
    NotVisible { name: String },
    /// A shell entry that was held back for the whole run.
    #[error(
        "a shell = true entry withheld for the whole run — its own references are satisfied, but a format = \"dotenv\"/\"json\" command entry elsewhere in the band set never resolved, so the shell refusal could never be decided."
    )]
    ShellWithheld,
}

/// Why a command entry that ran did not claim its declared key. It renders as what follows the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unclaimed {
    /// The key starts with `_`.
    #[error("is `_`-prefixed, an anonymous import slot that is never exported itself")]
    Anonymous,
    /// The key is outside the entry's `exports`.
    #[error("is excluded by the command entry's `exports` allow-list")]
    NotExported,
    /// The entry's format imports the keys of its output, and its declared key is only a label.
    #[error(
        "is a `format = \"{}\"` command entry's declared key, used only as a diagnostic label — its own key is never written; reference one of the keys its output emits instead",
        format_name(*.0)
    )]
    MultiValueLabel(EnvFormat),
    #[error("was not present in the command's own output")]
    NotInOutput,
}

/// The format as the configuration spells it.
fn format_name(format: EnvFormat) -> &'static str {
    match format {
        EnvFormat::Raw => "raw",
        EnvFormat::Dotenv => "dotenv",
        EnvFormat::Json => "json",
    }
}

/// Each unresolved entry on a line of its own, each line led by its newline.
fn each_on_its_line(unresolved: &[Unresolved]) -> String {
    unresolved
        .iter()
        .map(|entry| format!("\n{entry}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::scope_env::lookup::LookupFailure;

    fn unresolved(cause: UnresolvedCause) -> Unresolved {
        Unresolved {
            band: "env.feature.vars".to_owned(),
            key: "API_URL".to_owned(),
            cause,
        }
    }

    #[test]
    fn a_token_error_names_the_entry_and_renders_the_token_as_declared() {
        let error = ResolutionError::Token {
            band: "env.feature.vars".to_owned(),
            key: "API_URL".to_owned(),
            token: "${a b\\c}".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "env.feature.vars key 'API_URL': unsupported substitution token '${a b\\c}'. Use ${NAME} or \
             ${NAME+N} referencing a managed base var or another band entry."
        );
    }

    #[test]
    fn an_offset_error_names_the_entry_the_reference_and_the_offset() {
        let error = ResolutionError::Offset {
            band: "env.workspace.vars".to_owned(),
            key: "API_PORT".to_owned(),
            name: "BASE".to_owned(),
            offset: "7".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "env.workspace.vars key 'API_PORT': cannot apply +7 to 'BASE': its value is not an integer, or the \
             sum does not fit in 64 bits"
        );
    }

    #[test]
    fn a_shell_reference_error_names_the_entry_and_the_command_derived_key() {
        let error = ResolutionError::ShellReference {
            band: "env.alpha.vars".to_owned(),
            key: "LOGIN".to_owned(),
            name: "TOKEN".to_owned(),
        };

        assert!(
            error.to_string().starts_with(
                "env.alpha.vars key 'LOGIN': a shell = true entry may not reference 'TOKEN'"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_unresolved_error_has_one_line_for_each_entry() {
        let error = ResolutionError::Unresolved(vec![
            unresolved(UnresolvedCause::Undefined {
                name: "HOST".to_owned(),
            }),
            unresolved(UnresolvedCause::ShellWithheld),
        ]);

        let text = error.to_string();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(lines.len(), 3, "{text}");
        for line in &lines[1..] {
            assert!(
                line.starts_with("env.feature.vars key 'API_URL': "),
                "{text}"
            );
        }
    }

    #[test]
    fn each_cause_names_the_entry_and_what_kept_it_pending() {
        let name = || "HOST".to_owned();
        let cases = [
            (
                UnresolvedCause::Undefined { name: name() },
                "reference to undefined variable 'HOST'",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::Anonymous,
                },
                "'HOST' is `_`-prefixed",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::NotExported,
                },
                "'HOST' is excluded by the command entry's `exports` allow-list",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::MultiValueLabel(EnvFormat::Dotenv),
                },
                "'HOST' is a `format = \"dotenv\"` command entry's declared key",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::MultiValueLabel(EnvFormat::Json),
                },
                "'HOST' is a `format = \"json\"` command entry's declared key",
            ),
            (
                UnresolvedCause::Unclaimed {
                    name: name(),
                    why: Unclaimed::NotInOutput,
                },
                "'HOST' was not present in the command's own output",
            ),
            (
                UnresolvedCause::Cycle { name: name() },
                "'HOST' is part of a resolution cycle",
            ),
            (
                UnresolvedCause::Blocked { name: name() },
                "reference to 'HOST' is blocked",
            ),
            (
                UnresolvedCause::NotVisible { name: name() },
                "reference to 'HOST' is resolved but not visible here",
            ),
            (
                UnresolvedCause::ShellWithheld,
                "a shell = true entry withheld for the whole run",
            ),
        ];

        for (cause, expected) in cases {
            let text = unresolved(cause).to_string();

            assert!(
                text.starts_with("env.feature.vars key 'API_URL': "),
                "{text}"
            );
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn a_lookup_error_reads_as_its_own_text() {
        let lookup = LookupError {
            band: "env.feature.vars".to_owned(),
            key: "TOKEN".to_owned(),
            command: "vault read".to_owned(),
            cwd: PathBuf::from("/ws"),
            failure: LookupFailure::Timeout,
        };

        assert_eq!(
            ResolutionError::from(lookup).to_string(),
            "env.feature.vars key 'TOKEN': command `vault read` timed out after 30s"
        );
    }
}
