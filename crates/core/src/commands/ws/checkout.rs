//! `ws checkout`: adopt a feature branch into every worktree of one feature environment that is not pinned.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::HistoryCheckoutError;
use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::history::{self, CheckoutReport, CheckoutResult, Previous, RepoCheckout, Step, Stop};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets;
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Adopt a feature branch into every non-pinned worktree of one feature environment")
        .arg(
            Arg::new("env")
                .value_name("ENV")
                .required(true)
                .help("The feature environment, by name"),
        )
        .arg(
            Arg::new("feature-branch")
                .value_name("FEATURE_BRANCH")
                .required(true)
                .help("The branch of origin to adopt; {main} names each repository's main branch"),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Discard local changes, unpushed commits, and untracked files in the way"),
        )
        .arg(
            Arg::new("new")
                .long("new")
                .action(ArgAction::SetTrue)
                .help("Start a branch no repository has from each repository's main branch"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

#[derive(Debug)]
struct Params<'m> {
    env: &'m String,
    feature_branch: &'m String,
    force: bool,
    new: bool,
    json: bool,
}

fn params(matches: &ArgMatches) -> Result<Params<'_>, Termination> {
    Ok(Params {
        env: arguments::required::<String>(matches, "env")?,
        feature_branch: arguments::required::<String>(matches, "feature-branch")?,
        force: matches.get_flag("force"),
        new: matches.get_flag("new"),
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
    let adopted = history::checkout(
        &ports,
        &mut diagnostics,
        cx.cwd,
        params.env,
        params.feature_branch,
        params.force,
        params.new,
    );
    let report = match adopted {
        Ok(report) => report,
        Err(HistoryCheckoutError::Config(error)) => return Termination::Config(error),
        Err(HistoryCheckoutError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(HistoryCheckoutError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(HistoryCheckoutError::RefToken(error)) => {
            return Termination::Command(Box::new(CommandError::RefToken(error)));
        }
        Err(HistoryCheckoutError::History(error)) => {
            return Termination::Command(Box::new(CommandError::History(error)));
        }
        Err(HistoryCheckoutError::Repo(error)) => return Termination::Repo(error),
        Err(HistoryCheckoutError::Internal(error)) => return Termination::Internal(error),
    };
    let written = if params.json {
        output::document(cx.out, &document(&report))
    } else {
        output::text(cx.out, &text(&report, cx.out_is_terminal))
    };
    match written {
        Termination::Success if !report.success() => Termination::Reported,
        ending => ending,
    }
}

fn document(report: &CheckoutReport) -> Value {
    let repos: Vec<Value> = report
        .repos
        .iter()
        .map(|row| {
            let previous = row
                .previous
                .as_ref()
                .map(|previous| json!({"head": previous.head, "branch": previous.branch}));
            let blocking =
                (row.result == CheckoutResult::RefusedUntracked).then_some(&row.blocking);
            json!({
                "repo_name": row.repo_name,
                "result": row.result.name(),
                "previous": previous,
                "error": row.error,
                "blocking": blocking,
            })
        })
        .collect();
    json!({
        "env": report.env,
        "feature_branch": report.feature_branch,
        "aborted": report.aborted,
        "repos": repos,
        "missing": targets::missing_entries(&report.missing, &[]),
    })
}

/// The text of a report: the table of its rows, where each moved worktree was before, and then what the run
/// came to: refused with nothing changed, complete, or stopped at a failure.
fn text(report: &CheckoutReport, terminal: bool) -> String {
    let mut cells = vec![vec!["REPO".to_owned(), "RESULT".to_owned()]];
    cells.extend(
        report
            .repos
            .iter()
            .map(|row| vec![row.repo_name.clone(), row.result.name().to_owned()]),
    );
    let mut text = output::table(&cells);
    let mut line = |written: &str| {
        text.push_str(written);
        text.push('\n');
    };

    let moved: Vec<(&RepoCheckout, &Previous)> = report
        .repos
        .iter()
        .filter_map(|row| row.previous.as_ref().map(|previous| (row, previous)))
        .collect();
    if !moved.is_empty() {
        line("\nPrevious commits:");
    }
    for (row, previous) in moved {
        let commit = |id: &Option<String>| id.clone().unwrap_or_else(|| "no commit".to_owned());
        line(&format!(
            "  {}: HEAD was at {}, {} at {}",
            row.repo_name,
            commit(&previous.head),
            report.env,
            commit(&previous.branch),
        ));
    }

    let env = output::bold(&report.env, terminal);
    let failed = report
        .repos
        .iter()
        .find(|row| row.result == CheckoutResult::Failed);
    if report.aborted {
        let blocked = report.repos.iter().filter(|row| !row.blocking.is_empty());
        for (index, row) in blocked.enumerate() {
            if index == 0 {
                line("\nUntracked files in the way:");
            }
            for path in &row.blocking {
                line(&format!("  {}: {path}", row.repo_name));
            }
        }
        line(&format!(
            "\n✗ {env} not checked out — refused (no changes made). {}",
            hint(report, terminal)
        ));
    } else if let Some(failed) = failed {
        line(&format!(
            "\n✗ {env} stopped at {} — nothing was rolled back.",
            failed.repo_name
        ));
        for written in failed.error.iter().flat_map(|error| error.lines()) {
            line(&format!("  {written}"));
        }
        if let Some(stop) = &failed.stop {
            let kept = retained(&report.env, &failed.repo_name, stop, &report.feature_branch);
            line(&format!("  {kept}"));
        }
        for (label, result) in [
            ("Already moved", None),
            ("Not attempted", Some(CheckoutResult::Unattempted)),
        ] {
            let names: Vec<&str> = report
                .repos
                .iter()
                .filter(|row| match result {
                    Some(result) => row.result == result,
                    None => row.result.adopted(),
                })
                .map(|row| row.repo_name.as_str())
                .collect();
            if !names.is_empty() {
                line(&format!("  {label}: {}", names.join(", ")));
            }
        }
    } else {
        let count = |result| {
            let rows = report.repos.iter();
            rows.filter(|row| row.result == result).count()
        };
        let mut details = format!("{} to feature", count(CheckoutResult::ResetFeature));
        match count(CheckoutResult::ResetMain) {
            0 => {}
            from_main => details.push_str(&format!(", {from_main} from main")),
        }
        line(&format!(
            "\n✓ Checked out {env} → {} ({details})",
            output::bold(&report.feature_branch, terminal)
        ));
    }
    text
}

/// The one hint of a refused run: to fetch or to start the branch when no repository has it, to fetch when a
/// repository has nothing to move to, and otherwise to force.
fn hint(report: &CheckoutReport, terminal: bool) -> String {
    let bold = |command: &str| output::bold(command, terminal);
    let all = |result| report.repos.iter().all(|row| row.result == result);
    let any = |result| report.repos.iter().any(|row| row.result == result);
    if all(CheckoutResult::RefusedUnknownBranch) {
        format!(
            "origin/{} doesn't resolve in any repo. Run {} first if the branch exists on the remote, or \
             re-run with {} to start it from each repo's origin/<main-branch>.",
            report.feature_branch,
            bold("winter ws fetch"),
            bold("--new"),
        )
    } else if any(CheckoutResult::RefusedMissingRef) {
        format!(
            "Some repos have no local ref to reset to — run {} first.",
            bold("winter ws fetch")
        )
    } else {
        format!("Re-run with {} to bypass.", bold("--force"))
    }
}

/// What the failed worktree `repo` of a stopped run was left with, by the step it stopped at.
fn retained(env: &str, repo: &str, stop: &Stop, feature_branch: &str) -> String {
    let target = &stop.target_rev;
    match stop.step {
        Step::Move => format!(
            "{repo} did not move: its HEAD, branch, and tracking are as they were. git may have updated its \
             files: check git status there."
        ),
        Step::PartialMove => format!(
            "{repo} moved before git failed: its HEAD, its branch {env}, or both are on {target}, with its old \
             tracking. Check git status there."
        ),
        Step::Tracking => format!("{repo} is on {target} with its old tracking."),
        Step::PushDefault => format!(
            "{repo} is on {target} tracking {feature_branch}, without push.default=upstream."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("checkout").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn row(repo: &str, result: CheckoutResult) -> RepoCheckout {
        RepoCheckout {
            repo_name: repo.to_owned(),
            result,
            previous: None,
            error: None,
            blocking: Vec::new(),
            stop: None,
        }
    }

    fn moved(repo: &str, result: CheckoutResult, head: &str, branch: Option<&str>) -> RepoCheckout {
        RepoCheckout {
            previous: Some(Previous {
                head: Some(head.to_owned()),
                branch: branch.map(str::to_owned),
            }),
            ..row(repo, result)
        }
    }

    fn stopped(repo: &str, step: Step, previous: bool) -> RepoCheckout {
        let base = if previous {
            moved(repo, CheckoutResult::Failed, "c3", Some("c3"))
        } else {
            row(repo, CheckoutResult::Failed)
        };
        RepoCheckout {
            error: Some("git failed\n  exit 255".to_owned()),
            stop: Some(Stop {
                step,
                target_rev: "origin/feat/x".to_owned(),
            }),
            ..base
        }
    }

    fn report(aborted: bool, repos: Vec<RepoCheckout>) -> CheckoutReport {
        CheckoutReport {
            env: "alpha".to_owned(),
            feature_branch: "feat/x".to_owned(),
            aborted,
            repos,
            missing: Vec::new(),
        }
    }

    #[test]
    fn the_two_positionals_alone_ask_for_a_plain_run_in_text() {
        args(clap::Command::new("checkout")).debug_assert();

        let matches = parsed(&["alpha", "feat/x"]).expect("parsed");
        let params = params(&matches).expect("parameters");

        assert_eq!(
            (params.env.as_str(), params.feature_branch.as_str()),
            ("alpha", "feat/x")
        );
        assert_eq!(
            (params.force, params.new, params.json),
            (false, false, false)
        );
    }

    #[test]
    fn each_flag_sets_its_parameter_wherever_it_stands() {
        let matches = parsed(&["--new", "alpha", "--json", "{main}", "--force"]).expect("parsed");
        let params = params(&matches).expect("parameters");

        assert_eq!(
            (params.env.as_str(), params.feature_branch.as_str()),
            ("alpha", "{main}")
        );
        assert_eq!((params.force, params.new, params.json), (true, true, true));
        for (flag, expected) in [
            ("--force", (true, false, false)),
            ("--new", (false, true, false)),
            ("--json", (false, false, true)),
        ] {
            let matches = parsed(&["alpha", "feat/x", flag]).expect("parsed");
            let params = super::params(&matches).expect("parameters");
            assert_eq!((params.force, params.new, params.json), expected, "{flag}");
        }
    }

    #[test]
    fn a_missing_or_an_extra_positional_is_a_usage_error_of_the_parser() {
        for arguments in [&[][..], &["alpha"], &["--force"], &["alpha", "--json"]] {
            assert_eq!(
                parsed(arguments).expect_err("too few").kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{arguments:?}"
            );
        }
        assert_eq!(
            parsed(&["alpha", "feat/x", "more"])
                .expect_err("too many")
                .kind(),
            clap::error::ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn a_complete_run_counts_the_moves_and_tells_where_each_worktree_was() {
        let both = report(
            false,
            vec![
                moved("api", CheckoutResult::ResetFeature, "c1", Some("c1")),
                moved("web", CheckoutResult::ResetMain, "c2", None),
            ],
        );
        let feature = report(
            false,
            vec![moved("api", CheckoutResult::ResetFeature, "c1", Some("c0"))],
        );

        assert_eq!(
            text(&both, false),
            "REPO  RESULT\n\
             api   reset-feature\n\
             web   reset-main\n\
             \nPrevious commits:\n\
             \x20 api: HEAD was at c1, alpha at c1\n\
             \x20 web: HEAD was at c2, alpha at no commit\n\
             \n✓ Checked out alpha → feat/x (1 to feature, 1 from main)\n"
        );
        assert_eq!(
            text(&feature, true),
            "REPO  RESULT\napi   reset-feature\n\nPrevious commits:\n\
             \x20 api: HEAD was at c1, alpha at c0\n\
             \n✓ Checked out \x1b[1malpha\x1b[0m → \x1b[1mfeat/x\x1b[0m (1 to feature)\n"
        );
        assert_eq!(
            text(&report(false, Vec::new()), false),
            "REPO  RESULT\n\n✓ Checked out alpha → feat/x (0 to feature)\n"
        );
    }

    #[test]
    fn a_refused_run_says_nothing_changed_and_gives_the_hint_of_its_refusals() {
        let unknown = report(
            true,
            vec![
                row("api", CheckoutResult::RefusedUnknownBranch),
                row("web", CheckoutResult::RefusedUnknownBranch),
            ],
        );
        let missing = report(
            true,
            vec![
                row("api", CheckoutResult::RefusedDirty),
                row("web", CheckoutResult::RefusedMissingRef),
            ],
        );
        let local = report(
            true,
            vec![
                row("api", CheckoutResult::RefusedDirty),
                row("web", CheckoutResult::RefusedAbandonment),
            ],
        );

        assert_eq!(
            text(&unknown, false),
            "REPO  RESULT\n\
             api   refused-unknown-branch\n\
             web   refused-unknown-branch\n\
             \n✗ alpha not checked out — refused (no changes made). origin/feat/x doesn't resolve in any \
             repo. Run winter ws fetch first if the branch exists on the remote, or re-run with --new to \
             start it from each repo's origin/<main-branch>.\n"
        );
        assert!(
            text(&missing, false).ends_with(
                "\n✗ alpha not checked out — refused (no changes made). Some repos have no local ref to \
                 reset to — run winter ws fetch first.\n"
            ),
            "{}",
            text(&missing, false)
        );
        assert_eq!(
            text(&local, true),
            "REPO  RESULT\n\
             api   refused-dirty\n\
             web   refused-abandonment\n\
             \n✗ \x1b[1malpha\x1b[0m not checked out — refused (no changes made). Re-run with \
             \x1b[1m--force\x1b[0m to bypass.\n"
        );
    }

    #[test]
    fn a_run_refused_for_untracked_files_lists_them_by_repository() {
        let blocked = |repo: &str, paths: &[&str]| RepoCheckout {
            blocking: paths.iter().map(|&path| path.to_owned()).collect(),
            ..row(repo, CheckoutResult::RefusedUntracked)
        };
        let refused = report(
            true,
            vec![
                blocked("api", &["added.txt", "dir/"]),
                row("web", CheckoutResult::RefusedDirty),
                blocked("lib", &["x"]),
            ],
        );

        assert_eq!(
            text(&refused, false),
            "REPO  RESULT\n\
             api   refused-untracked\n\
             web   refused-dirty\n\
             lib   refused-untracked\n\
             \nUntracked files in the way:\n\
             \x20 api: added.txt\n\
             \x20 api: dir/\n\
             \x20 lib: x\n\
             \n✗ alpha not checked out — refused (no changes made). Re-run with --force to bypass.\n"
        );
    }

    #[test]
    fn a_stopped_run_tells_the_error_what_the_failed_worktree_kept_and_the_others() {
        let run = |failed: RepoCheckout| {
            report(
                false,
                vec![
                    moved("api", CheckoutResult::ResetFeature, "c1", Some("c1")),
                    moved("docs", CheckoutResult::ResetMain, "c2", Some("c2")),
                    failed,
                    row("lib", CheckoutResult::Unattempted),
                    row("cli", CheckoutResult::Unattempted),
                ],
            )
        };

        assert_eq!(
            text(&run(stopped("web", Step::Tracking, true)), false),
            "REPO  RESULT\n\
             api   reset-feature\n\
             docs  reset-main\n\
             web   failed\n\
             lib   unattempted\n\
             cli   unattempted\n\
             \nPrevious commits:\n\
             \x20 api: HEAD was at c1, alpha at c1\n\
             \x20 docs: HEAD was at c2, alpha at c2\n\
             \x20 web: HEAD was at c3, alpha at c3\n\
             \n✗ alpha stopped at web — nothing was rolled back.\n\
             \x20 git failed\n\
             \x20   exit 255\n\
             \x20 web is on origin/feat/x with its old tracking.\n\
             \x20 Already moved: api, docs\n\
             \x20 Not attempted: lib, cli\n"
        );
        let last_step = text(&run(stopped("web", Step::PushDefault, true)), false);
        assert!(
            last_step.contains(
                "\n  web is on origin/feat/x tracking feat/x, without push.default=upstream.\n"
            ),
            "{last_step}"
        );
    }

    #[test]
    fn a_run_stopped_at_a_move_tells_whether_the_worktree_moved() {
        let first = report(
            false,
            vec![
                stopped("api", Step::Move, false),
                row("web", CheckoutResult::Unattempted),
            ],
        );

        assert_eq!(
            text(&first, false),
            "REPO  RESULT\n\
             api   failed\n\
             web   unattempted\n\
             \n✗ alpha stopped at api — nothing was rolled back.\n\
             \x20 git failed\n\
             \x20   exit 255\n\
             \x20 api did not move: its HEAD, branch, and tracking are as they were. git may have updated its \
             files: check git status there.\n\
             \x20 Not attempted: web\n"
        );
        let partly = text(
            &report(false, vec![stopped("api", Step::PartialMove, true)]),
            false,
        );
        assert!(
            partly.ends_with(
                "\n  api moved before git failed: its HEAD, its branch alpha, or both are on origin/feat/x, \
                 with its old tracking. Check git status there.\n"
            ),
            "{partly}"
        );
    }

    #[test]
    fn the_document_has_its_members_and_the_keys_of_a_repository() {
        let blocked = RepoCheckout {
            blocking: vec!["added.txt".to_owned()],
            ..row("api", CheckoutResult::RefusedUntracked)
        };

        assert_eq!(
            document(&report(
                true,
                vec![blocked, row("web", CheckoutResult::RefusedDirty)]
            )),
            json!({
                "env": "alpha", "feature_branch": "feat/x", "aborted": true,
                "repos": [
                    {
                        "repo_name": "api", "result": "refused-untracked", "previous": null,
                        "error": null, "blocking": ["added.txt"],
                    },
                    {
                        "repo_name": "web", "result": "refused-dirty", "previous": null,
                        "error": null, "blocking": null,
                    },
                ],
                "missing": [],
            })
        );
        assert_eq!(
            document(&report(
                false,
                vec![
                    moved("api", CheckoutResult::ResetMain, "c1", None),
                    stopped("web", Step::Tracking, true),
                    stopped("lib", Step::Move, false),
                ]
            ))["repos"],
            json!([
                {
                    "repo_name": "api", "result": "reset-main",
                    "previous": {"head": "c1", "branch": null}, "error": null, "blocking": null,
                },
                {
                    "repo_name": "web", "result": "failed",
                    "previous": {"head": "c3", "branch": "c3"}, "error": "git failed\n  exit 255",
                    "blocking": null,
                },
                {
                    "repo_name": "lib", "result": "failed", "previous": null,
                    "error": "git failed\n  exit 255", "blocking": null,
                },
            ])
        );
    }
}
