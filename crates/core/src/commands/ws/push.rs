//! `ws push`: pushes the matched worktrees to the branch each tracks on `origin`, and the standalones.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::output;
use crate::ports::Ports;
use crate::push::{
    self, LocalFastForward, PinnedScope, PushError, PushOutcome, PushReport, PushStatus,
};
use crate::refresh::{Scope, ScopeError};
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Push project worktrees matched by PATTERNS to their tracked upstreams")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(1..)
                .action(ArgAction::Append)
                .help(
                    "The worktrees to push, as <env>/<repo> patterns; every one when none is given",
                ),
        )
        .arg(
            Arg::new("standalone")
                .long("standalone")
                .action(ArgAction::SetTrue)
                .help("Push the standalone repositories only"),
        )
        .arg(Arg::new("all").long("all").action(ArgAction::SetTrue).help(
            "Also push every standalone repository, in addition to the matched project worktrees",
        ))
        .arg(
            Arg::new("include-pinned")
                .long("include-pinned")
                .action(ArgAction::SetTrue)
                .help("Include pinned project worktrees in the push set"),
        )
        .arg(
            Arg::new("only-pinned")
                .long("only-pinned")
                .action(ArgAction::SetTrue)
                .help("Push only pinned project worktrees"),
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
    patterns: Vec<Pattern>,
    scope: Scope,
    pinned: PinnedScope,
    json: bool,
}

/// The parsed arguments: the combinations of patterns and options checked, then the shape of each pattern.
/// Patterns with `--standalone` are refused first, then a pinned option with it, then `--all` with it, then
/// the two pinned options together.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let refused = |error: CommandError| Termination::Command(Box::new(error));
    let typed = arguments::repeated::<String>(matches, "patterns")?;
    let standalone = matches.get_flag("standalone");
    if standalone && !typed.is_empty() {
        return Err(refused(ScopeError::PatternsWithStandalone.into()));
    }
    // Neither refusal of the pinned options can overtake that of `--all`, which needs `--standalone`.
    let pinned = PinnedScope::of(
        standalone,
        matches.get_flag("include-pinned"),
        matches.get_flag("only-pinned"),
    )
    .map_err(|error| refused(error.into()))?;
    let scope = Scope::of(!typed.is_empty(), standalone, matches.get_flag("all"))
        .map_err(|error| refused(error.into()))?;
    let patterns = targets::parse_all(&typed).map_err(|error| refused(error.into()))?;
    Ok(Params {
        patterns,
        scope,
        pinned,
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
    let pushed = push::push(
        &ports,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.scope,
        params.pinned,
    );
    let report = match pushed {
        Ok(report) => report,
        Err(PushError::Config(error)) => return Termination::Config(error),
        Err(PushError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(PushError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(PushError::Internal(error)) => return Termination::Internal(error),
    };
    let written = if params.json {
        output::document(cx.out, &document(&report))
    } else {
        let standalones = params.scope != Scope::Project;
        output::text(cx.out, &text(&report, standalones, cx.out_is_terminal))
    };
    match written {
        Termination::Success if !report.success() => Termination::Reported,
        ending => ending,
    }
}

fn document(report: &PushReport) -> Value {
    let envs: Vec<Value> = report
        .envs
        .iter()
        .map(|env| json!({"env": env.env, "repos": outcomes(&env.repos)}))
        .collect();
    let skipped: Vec<Value> = report
        .skipped
        .iter()
        .map(|skip| json!({"env": skip.env, "reason": skip.reason}))
        .collect();
    json!({
        "envs": envs,
        "standalone": outcomes(&report.standalone),
        "skipped": skipped,
        "missing": targets::missing_entries(&report.missing_worktrees, &report.missing_standalones),
    })
}

fn outcomes(rows: &[PushOutcome]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            let local_ff = row.local_ff.as_ref().map(|copy| {
                json!({
                    "branch": copy.branch,
                    "advanced": copy.advanced,
                    "commits": copy.commits,
                    "skipped_reason": copy.skipped_reason,
                })
            });
            json!({
                "repo_name": row.repo_name,
                "pushed": row.pushed,
                "commits": row.commits,
                "error": row.error,
                "local_ff": local_ff,
                "status": row.status.name(),
            })
        })
        .collect()
}

/// The text of a report, `standalones` saying whether they were in scope.
///
/// A run with nothing to tell, no repository pushed or at fault and no environment skipped, says that alone.
/// More than one environment, or one beside the standalones, are each named above their table.
fn text(report: &PushReport, standalones: bool, terminal: bool) -> String {
    let telling = report
        .envs
        .iter()
        .flat_map(|env| &env.repos)
        .chain(&report.standalone)
        .any(|row| {
            matches!(
                row.status,
                PushStatus::Pushed | PushStatus::Failed | PushStatus::NoUpstream
            )
        });
    if !telling && report.skipped.is_empty() {
        return format!(
            "{}\n",
            output::dim("No repos with commits to push", terminal)
        );
    }

    let sectioned = report.envs.len() > 1 || (!report.envs.is_empty() && standalones);
    let mut text = String::new();
    let mut line = |written: &str| {
        text.push_str(written);
        text.push('\n');
    };
    for env in &report.envs {
        if sectioned {
            line(&output::bold(&env.env, terminal));
        }
        line(table(&env.repos).trim_end_matches('\n'));
        if sectioned {
            line("");
        }
    }
    for skip in &report.skipped {
        line(&format!("! {}: {}", skip.env, skip.reason));
    }
    if standalones {
        if sectioned {
            line(&output::bold("standalone", terminal));
        }
        if report.standalone.is_empty() {
            line(&output::dim("No standalone repos to push", terminal));
        } else {
            line(table(&report.standalone).trim_end_matches('\n'));
        }
    }
    line(if report.success() {
        "\n✓ push complete"
    } else {
        "\n! push had errors or skipped envs"
    });
    text
}

/// The table of `rows`, with the column of the local copies only when one of them has one.
fn table(rows: &[PushOutcome]) -> String {
    let copies = rows.iter().any(|row| row.local_ff.is_some());
    let mut header = ["REPO", "PUSHED", "COMMITS"].map(str::to_owned).to_vec();
    if copies {
        header.push("LOCAL".to_owned());
    }
    let mut cells = vec![header];
    cells.extend(rows.iter().map(|row| {
        let mut cells = vec![
            row.repo_name.clone(),
            label(row.status).to_owned(),
            row.error.clone().unwrap_or_else(|| row.commits.to_string()),
        ];
        if copies {
            cells.push(row.local_ff.as_ref().map(copy).unwrap_or_default());
        }
        cells
    }));
    output::table(&cells)
}

/// The `PUSHED` cell of a status.
fn label(status: PushStatus) -> &'static str {
    match status {
        PushStatus::Pushed => "yes",
        PushStatus::UpToDate => "up to date",
        PushStatus::Failed => "failed",
        PushStatus::NoUpstream => "no upstream",
        PushStatus::SkippedPinned => "skipped (pinned)",
        PushStatus::HeldPin => "held",
    }
}

/// The `LOCAL` cell of a local copy.
fn copy(copy: &LocalFastForward) -> String {
    match &copy.skipped_reason {
        Some(reason) => format!("{} skipped ({reason})", copy.branch),
        None => format!("{} +{}", copy.branch, copy.commits),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::{EnvPush, EnvSkipped, PinnedScopeError};
    use crate::termination::SelectionError;

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("push").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser");
        params(&matches)
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match read(arguments) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn row(repo: &str, status: PushStatus) -> PushOutcome {
        PushOutcome {
            repo_name: repo.to_owned(),
            pushed: status == PushStatus::Pushed,
            commits: u64::from(status == PushStatus::Pushed),
            error: None,
            local_ff: None,
            status,
        }
    }

    fn env(name: &str, repos: Vec<PushOutcome>) -> EnvPush {
        EnvPush {
            env: name.to_owned(),
            repos,
        }
    }

    fn envs(envs: Vec<EnvPush>) -> PushReport {
        PushReport {
            envs,
            ..PushReport::default()
        }
    }

    #[test]
    fn no_argument_asks_for_every_unpinned_worktree_in_text() {
        args(clap::Command::new("push")).debug_assert();

        let params = read(&[]).expect("parameters");

        assert!(params.patterns.is_empty());
        assert_eq!(
            (params.scope, params.pinned, params.json),
            (Scope::Project, PinnedScope::Exclude, false)
        );
    }

    #[test]
    fn each_option_sets_its_parameter() {
        let params = read(&["alpha", "--all", "--include-pinned", "--json", "beta/api"])
            .expect("parameters");

        assert_eq!(params.patterns.len(), 2);
        assert_eq!(
            (params.scope, params.pinned, params.json),
            (Scope::All, PinnedScope::Include, true)
        );
        assert_eq!(
            read(&["--only-pinned"]).expect("parameters").pinned,
            PinnedScope::Only
        );
        assert_eq!(
            read(&["--standalone"]).expect("parameters").scope,
            Scope::Standalone
        );
    }

    #[test]
    fn the_refusals_come_in_their_order() {
        let every = [
            "a/b/c",
            "--standalone",
            "--all",
            "--include-pinned",
            "--only-pinned",
        ];
        assert!(matches!(
            refused(&every),
            CommandError::Scope(ScopeError::PatternsWithStandalone)
        ));
        assert!(matches!(
            refused(&every[1..]),
            CommandError::PinnedScope(PinnedScopeError::PinnedWithStandalone)
        ));
        assert!(matches!(
            refused(&["--standalone", "--only-pinned"]),
            CommandError::PinnedScope(PinnedScopeError::PinnedWithStandalone)
        ));
        assert!(matches!(
            refused(&["--standalone", "--all"]),
            CommandError::Scope(ScopeError::StandaloneWithAll)
        ));
        assert!(matches!(
            refused(&["a/b/c", "--include-pinned", "--only-pinned"]),
            CommandError::PinnedScope(PinnedScopeError::IncludeWithOnly)
        ));
        assert!(matches!(
            refused(&["a/b/c"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
    }

    #[test]
    fn a_run_with_nothing_to_tell_says_only_that() {
        let quiet = envs(vec![env(
            "alpha",
            vec![
                row("api", PushStatus::UpToDate),
                row("docs", PushStatus::SkippedPinned),
            ],
        )]);
        let held = PushReport {
            standalone: vec![row("tool", PushStatus::HeldPin)],
            ..PushReport::default()
        };

        for report in [&quiet, &held, &PushReport::default()] {
            assert_eq!(text(report, true, false), "No repos with commits to push\n");
        }
        assert_eq!(
            text(&quiet, false, true),
            "\x1b[2mNo repos with commits to push\x1b[0m\n"
        );
    }

    #[test]
    fn one_env_is_not_named_and_each_status_has_its_label() {
        let statuses = [
            PushStatus::Pushed,
            PushStatus::UpToDate,
            PushStatus::NoUpstream,
            PushStatus::SkippedPinned,
            PushStatus::HeldPin,
        ];
        let mut rows: Vec<PushOutcome> = statuses.map(|status| row("r", status)).to_vec();
        rows.push(PushOutcome {
            error: Some("boom".to_owned()),
            ..row("r", PushStatus::Failed)
        });

        assert_eq!(
            text(&envs(vec![env("alpha", rows)]), false, false),
            "REPO  PUSHED            COMMITS\n\
             r     yes               1\n\
             r     up to date        0\n\
             r     no upstream       0\n\
             r     skipped (pinned)  0\n\
             r     held              0\n\
             r     failed            boom\n\
             \n! push had errors or skipped envs\n"
        );
    }

    #[test]
    fn the_local_column_shows_only_in_a_table_with_a_local_copy() {
        let copied = |repo: &str, skipped_reason: Option<&str>| PushOutcome {
            local_ff: Some(LocalFastForward {
                branch: "main".to_owned(),
                advanced: skipped_reason.is_none(),
                commits: u64::from(skipped_reason.is_none()) * 2,
                skipped_reason: skipped_reason.map(str::to_owned),
            }),
            ..row(repo, PushStatus::Pushed)
        };
        let report = envs(vec![
            env(
                "alpha",
                vec![
                    copied("api", None),
                    copied("web", Some("dirty")),
                    row("lib", PushStatus::UpToDate),
                ],
            ),
            env("beta", vec![row("api", PushStatus::Pushed)]),
        ]);

        assert_eq!(
            text(&report, false, false),
            "alpha\n\
             REPO  PUSHED      COMMITS  LOCAL\n\
             api   yes         1        main +2\n\
             web   yes         1        main skipped (dirty)\n\
             lib   up to date  0\n\
             \n\
             beta\n\
             REPO  PUSHED  COMMITS\n\
             api   yes     1\n\
             \n\
             \n✓ push complete\n"
        );
    }

    #[test]
    fn the_skips_and_then_the_standalones_follow_the_tables() {
        let mut report = envs(vec![env("alpha", vec![row("api", PushStatus::Pushed)])]);
        report.skipped = vec![EnvSkipped {
            env: "beta".to_owned(),
            reason: "why".to_owned(),
        }];

        assert_eq!(
            text(&report, true, false),
            "alpha\nREPO  PUSHED  COMMITS\napi   yes     1\n\n! beta: why\nstandalone\n\
             No standalone repos to push\n\n! push had errors or skipped envs\n"
        );

        let alone = PushReport {
            standalone: vec![row("lib", PushStatus::Pushed)],
            ..PushReport::default()
        };
        assert_eq!(
            text(&alone, true, false),
            "REPO  PUSHED  COMMITS\nlib   yes     1\n\n✓ push complete\n"
        );
    }

    #[test]
    fn the_document_has_its_members_and_the_keys_of_an_outcome() {
        let mut copied = row("api", PushStatus::Pushed);
        copied.local_ff = Some(LocalFastForward {
            branch: "main".to_owned(),
            advanced: false,
            commits: 0,
            skipped_reason: Some("dirty".to_owned()),
        });
        let report = envs(vec![env(
            "alpha",
            vec![copied, row("web", PushStatus::UpToDate)],
        )]);

        assert_eq!(
            document(&report),
            json!({
                "envs": [{"env": "alpha", "repos": [
                    {
                        "repo_name": "api", "pushed": true, "commits": 1, "error": null,
                        "local_ff": {
                            "branch": "main", "advanced": false, "commits": 0,
                            "skipped_reason": "dirty",
                        },
                        "status": "pushed",
                    },
                    {
                        "repo_name": "web", "pushed": false, "commits": 0, "error": null,
                        "local_ff": null, "status": "up_to_date",
                    },
                ]}],
                "standalone": [],
                "skipped": [],
                "missing": [],
            })
        );
    }
}
