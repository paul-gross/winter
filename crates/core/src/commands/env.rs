//! `env`: one scope's variables as POSIX shell export lines.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::scope_env::{self, EnvCommandError};
use crate::termination::{EnvError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

#[derive(Debug, PartialEq, Eq)]
struct Params<'m> {
    scope: &'m str,
    resolve: bool,
}

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Print a scope's environment as shell export lines")
        .arg(Arg::new("scope").value_name("SCOPE").required(true))
        .arg(
            Arg::new("resolve")
                .long("resolve")
                .action(ArgAction::SetTrue)
                .help("Run command lookups and print their real values"),
        )
}

fn params(matches: &ArgMatches) -> Result<Params<'_>, Termination> {
    Ok(Params {
        scope: arguments::required::<String>(matches, "scope")?,
        resolve: matches.get_flag("resolve"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ended) => return ended,
    };
    let name = params.scope.split('/').next().unwrap_or_default();
    if !name.is_empty() && name != scope_env::WORKSPACE_SCOPE {
        cx.tracer.set_command_attribute("winter.env", name);
    }
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let env = match scope_env::print(
        &ports,
        cx.interrupts,
        cx.cwd,
        params.scope,
        params.resolve,
        &mut Diagnostics {
            err: cx.err,
            log: cx.log,
        },
    ) {
        Ok(env) => env,
        Err(EnvCommandError::Config(error)) => return Termination::Config(error),
        Err(EnvCommandError::Env(error)) => {
            return if matches!(*error, EnvError::Interrupted) {
                Termination::Aborted { interrupted: true }
            } else {
                Termination::Env(error)
            };
        }
    };
    let mut lines = String::new();
    for (key, value) in env.vars {
        lines.push_str(&format!("export {key}={}\n", quote(&value)));
    }
    output::text(cx.out, &lines)
}

/// Python's shlex.quote safe alphabet, preserving every other byte inside single quotes.
fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("env").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn arguments_pass_parser_checks_and_preserve_scope() {
        args(clap::Command::new("env")).debug_assert();
        for scope in ["alpha", "", "alpha/x", "/x", "with space"] {
            let matches = parsed(&[scope]).expect("scope");
            assert_eq!(
                params(&matches).expect("params"),
                Params {
                    scope,
                    resolve: false
                }
            );
        }
        for arguments in [["alpha", "--resolve"], ["--resolve", "alpha"]] {
            let matches = parsed(&arguments).expect("resolve");
            assert_eq!(
                params(&matches).expect("params"),
                Params {
                    scope: "alpha",
                    resolve: true
                }
            );
        }
    }

    #[test]
    fn missing_extra_unknown_and_repeated_arguments_are_refused() {
        for arguments in [
            &[][..],
            &["--resolve"],
            &["alpha", "beta"],
            &["alpha", "--json"],
            &["alpha", "--resolve", "--resolve"],
        ] {
            assert!(parsed(arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn quotes_match_shlex_exactly() {
        for (value, expected) in [
            ("", "''"),
            ("a/b:c", "a/b:c"),
            ("AZaz09_@%+=:,./-", "AZaz09_@%+=:,./-"),
            ("it's", "'it'\"'\"'s'"),
            ("one\ntwo", "'one\ntwo'"),
            ("$HOME with space", "'$HOME with space'"),
            ("é", "'é'"),
            ("\\`\";\t", "'\\`\";\t'"),
        ] {
            assert_eq!(quote(value), expected, "{value:?}");
        }
    }
}
