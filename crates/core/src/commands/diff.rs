//! Produce one unified diff across the matched worktrees.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::diff::{self, DiffError, DiffMode, Diffs, EnvDiff, RepoDiff};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, SelectionError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

/// What the command selects when it is given no pattern.
const EVERY_WORKTREE: &str = "*/*";

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Show changes across selected worktrees")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(0..)
                .action(ArgAction::Append)
                .help("<env>/<repo> patterns; every worktree when none is given"),
        )
        .arg(
            Arg::new("staged")
                .long("staged")
                .action(ArgAction::SetTrue)
                .help("Diff the staged changes"),
        )
        .arg(
            Arg::new("branch")
                .long("branch")
                .action(ArgAction::SetTrue)
                .help("Diff the commits since HEAD left origin/<main>"),
        )
        .arg(
            Arg::new("no-headers")
                .long("no-headers")
                .action(ArgAction::SetTrue)
                .help("Print the diffs alone, for git apply"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

#[derive(Debug)]
struct Params {
    /// The patterns as typed, or the default.
    typed: Vec<String>,
    patterns: Vec<Pattern>,
    mode: DiffMode,
    headers: bool,
    json: bool,
}

/// The parsed arguments: the two modes refused together, then the shape of each pattern checked.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let refused = |error| Termination::Command(Box::new(CommandError::Selection(error)));
    let mode = match (matches.get_flag("staged"), matches.get_flag("branch")) {
        (true, true) => return Err(refused(SelectionError::StagedWithBranch)),
        (true, false) => DiffMode::Staged,
        (false, true) => DiffMode::Branch,
        (false, false) => DiffMode::Uncommitted,
    };
    let mut typed: Vec<String> = arguments::repeated::<String>(matches, "patterns")?
        .into_iter()
        .cloned()
        .collect();
    if typed.is_empty() {
        typed.push(EVERY_WORKTREE.to_owned());
    }
    let patterns = targets::parse_all(&typed.iter().collect::<Vec<_>>()).map_err(refused)?;
    Ok(Params {
        typed,
        patterns,
        mode,
        headers: !matches.get_flag("no-headers"),
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ending) => return ending,
    };
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let read = diff::diff(
        &ports,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.mode,
    );
    let diffs = match read {
        Ok(diffs) => diffs,
        Err(DiffError::Config(error)) => return Termination::Config(error),
        Err(DiffError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(DiffError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(DiffError::Repo(error)) => return Termination::Repo(error),
        Err(DiffError::Internal(error)) => return Termination::Internal(error),
    };
    if params.json {
        output::document(cx.out, &document(&params, &diffs))
    } else {
        output::bytes(
            cx.out,
            &text(&diffs.envs, params.headers, cx.out_is_terminal),
        )
    }
}

/// The diffs of `envs`, each ended by a newline, a blank line between those of one environment. With
/// `headers`, each is named by a line above it, and more than one environment are told apart.
fn text(envs: &[EnvDiff], headers: bool, terminal: bool) -> Vec<u8> {
    let sectioned = headers && envs.len() > 1;
    let mut text = Vec::new();
    for (env_number, env) in envs.iter().enumerate() {
        if sectioned {
            if env_number > 0 {
                text.push(b'\n');
            }
            text.extend(output::bold(&env.env, terminal).bytes());
            text.push(b'\n');
        }
        for (repo_number, repo) in env.repos.iter().enumerate() {
            if repo_number > 0 {
                text.push(b'\n');
            }
            if headers {
                text.extend(header(repo).bytes());
                text.push(b'\n');
            }
            text.extend_from_slice(&repo.text);
            if !repo.text.ends_with(b"\n") {
                text.push(b'\n');
            }
        }
    }
    text
}

/// The line above the diff of `repo`, which counts its commits ahead when it has any.
fn header(repo: &RepoDiff) -> String {
    let RepoDiff { name, ahead, .. } = repo;
    match ahead {
        0 => format!("=== {name} ==="),
        1 => format!("=== {name} (+1 commit) ==="),
        _ => format!("=== {name} (+{ahead} commits) ==="),
    }
}

fn document(params: &Params, diffs: &Diffs) -> Value {
    let results: Vec<Value> = diffs
        .envs
        .iter()
        .map(|env| {
            let repos: Vec<Value> = env
                .repos
                .iter()
                .map(|repo| {
                    json!({
                        "name": repo.name,
                        "files_changed": repo.files_changed,
                        "insertions": repo.insertions,
                        "deletions": repo.deletions,
                    })
                })
                .collect();
            json!({"env": env.env, "repos": repos})
        })
        .collect();
    json!({
        "patterns": params.typed,
        "mode": params.mode.name(),
        "results": results,
        "missing": targets::missing_entries(&diffs.missing, &[]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> ArgMatches {
        args(clap::Command::new("diff").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser")
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match params(&parsed(arguments)) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn repo(name: &str, ahead: u64) -> RepoDiff {
        RepoDiff {
            name: name.to_owned(),
            text: format!("diff of {name}\n").into_bytes(),
            ahead,
            files_changed: 1,
            insertions: 1,
            deletions: 0,
        }
    }

    fn env(name: &str, repos: Vec<RepoDiff>) -> EnvDiff {
        EnvDiff {
            env: name.to_owned(),
            repos,
        }
    }

    #[test]
    fn no_pattern_is_every_worktree_and_each_flag_picks_its_mode() {
        args(clap::Command::new("diff")).debug_assert();

        let bare = params(&parsed(&[])).expect("parameters");
        let staged = params(&parsed(&["alpha", "--staged", "--no-headers"])).expect("parameters");
        let branch = params(&parsed(&["--branch", "--json"])).expect("parameters");

        assert_eq!(bare.typed, ["*/*"]);
        assert_eq!(bare.mode, DiffMode::Uncommitted);
        assert!(bare.headers && !bare.json);
        assert_eq!(staged.typed, ["alpha"]);
        assert_eq!(staged.mode, DiffMode::Staged);
        assert!(!staged.headers);
        assert_eq!(branch.mode, DiffMode::Branch);
        assert!(branch.json);
    }

    #[test]
    fn the_two_modes_together_are_refused_before_a_pattern_shape() {
        assert!(matches!(
            refused(&["a/b/c", "--staged", "--branch"]),
            CommandError::Selection(SelectionError::StagedWithBranch)
        ));
        assert!(matches!(
            refused(&["a/b/c"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
        assert!(matches!(
            refused(&[""]),
            CommandError::Selection(SelectionError::EmptyPattern)
        ));
    }

    /// [`super::text`] of envs whose diffs are UTF-8.
    fn shown(envs: &[EnvDiff], headers: bool, terminal: bool) -> String {
        String::from_utf8(text(envs, headers, terminal)).expect("UTF-8")
    }

    #[test]
    fn without_headers_the_diffs_of_one_environment_have_a_blank_line_between_them() {
        let envs = [env("alpha", vec![repo("api", 1), repo("web", 0)])];

        assert_eq!(shown(&envs, false, true), "diff of api\n\ndiff of web\n");
    }

    #[test]
    fn a_diff_with_no_final_newline_is_given_one() {
        let mut unended = repo("api", 0);
        unended.text = b"diff of api".to_vec();
        let envs = [env("alpha", vec![unended, repo("web", 0)])];

        assert_eq!(shown(&envs, false, false), "diff of api\n\ndiff of web\n");
    }

    #[test]
    fn one_environment_is_not_named_and_a_header_counts_the_commits_ahead() {
        let envs = [env(
            "alpha",
            vec![repo("api", 0), repo("web", 1), repo("lib", 2)],
        )];

        assert_eq!(
            shown(&envs, true, true),
            "=== api ===\ndiff of api\n\n=== web (+1 commit) ===\ndiff of web\n\n\
             === lib (+2 commits) ===\ndiff of lib\n"
        );
        assert_eq!(shown(&[], true, true), "");
    }

    #[test]
    fn more_than_one_environment_are_named_only_with_headers() {
        let envs = [
            env("alpha", vec![repo("api", 0)]),
            env("beta", vec![repo("web", 0)]),
        ];

        assert_eq!(
            shown(&envs, true, false),
            "alpha\n=== api ===\ndiff of api\n\nbeta\n=== web ===\ndiff of web\n"
        );
        assert!(shown(&envs, true, true).starts_with("\x1b[1malpha\x1b[0m\n"));
        assert_eq!(shown(&envs, false, true), "diff of api\ndiff of web\n");
    }
}
