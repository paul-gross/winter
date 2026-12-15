//! Replay a literal chain, bottom link first.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::restack::execute::{Outcome, Report, Stop};
use crate::restack::{self, Chain, Link, LinkRepo, Refusal, RestackError, Restacked, Source};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    let path = arguments::invocation(&command);
    command
        .about("Rebase a stack of dependent branches")
        .override_usage(format!("{path} [OPTIONS] <ENV>... <BASE>"))
        .arg(
            Arg::new("tokens")
                .value_name("ENV")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("List environment names from the top down, then the base ref. Replay starts at the bottom."),
        )
        .arg(
            Arg::new("cut")
                .long("cut")
                .allow_hyphen_values(true)
                .value_name("REF")
                .help("Set the replay boundary of the bottom link only"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Show the plan without changing anything"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print one JSON document"),
        )
}

#[derive(Debug)]
struct Params {
    chain: Chain,
    dry_run: bool,
    json: bool,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let tokens = arguments::repeated::<String>(matches, "tokens")?
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let cut = arguments::optional::<String>(matches, "cut")?.cloned();
    let chain = restack::chain(&tokens, cut)
        .map_err(|error| Termination::Command(Box::new(CommandError::Chain(error))))?;
    Ok(Params {
        chain,
        dry_run: matches.get_flag("dry-run"),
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
    let result = match restack::run(&ports, cx.cwd, &params.chain, params.dry_run) {
        Ok(result) => result,
        Err(error) => return ending(error),
    };
    let written = if params.json {
        output::document(cx.out, &document(&result))
    } else {
        output::text(cx.out, &text(&result))
    };
    if !matches!(written, Termination::Success) {
        return written;
    }
    match result {
        Restacked::Planned(_)
        | Restacked::Ran {
            report: Report { stop: None, .. },
            ..
        } => Termination::Success,
        _ => Termination::Reported,
    }
}

fn ending(error: RestackError) -> Termination {
    match error {
        RestackError::Config(error) => Termination::Config(error),
        RestackError::RefToken(error) => {
            Termination::Command(Box::new(CommandError::RefToken(error)))
        }
        RestackError::Repo(error) => Termination::Repo(error),
        RestackError::Internal(error) => Termination::Internal(error),
    }
}

fn refusal_name(result: Refusal) -> &'static str {
    match result {
        Refusal::MissingRef => "refused-missing-ref",
        Refusal::Dirty => "refused-dirty",
        Refusal::RebaseInProgress => "refused-rebase-in-progress",
        Refusal::DetachedHead => "refused-detached-head",
        Refusal::InvertedOrder => "refused-inverted-order",
        Refusal::UnknownBoundary => "refused-unknown-boundary",
        Refusal::CutNotAncestor => "refused-cut-not-ancestor",
    }
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::ForkPoint => "fork-point",
        Source::Cut => "cut",
    }
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::UpToDate => "up-to-date",
        Outcome::Rebased => "rebased",
    }
}

/// Match both environment and repository: a repository can be reached in several links.
fn outcome(link: &Link, repo: &LinkRepo, report: &Report) -> Option<&'static str> {
    if repo.boundary.is_none() {
        return Some("skipped");
    }
    if let Some(completed) = report
        .completed
        .iter()
        .find(|completed| completed.env == link.env && completed.repo_name == repo.repo_name)
    {
        return Some(outcome_name(completed.result));
    }
    if let Some(Stop::Conflict(conflict)) = &report.stop
        && conflict.env == link.env
        && conflict.repo_name == repo.repo_name
    {
        return Some("conflict");
    }
    None
}

fn links_document(links: &[Link], report: Option<&Report>) -> Value {
    Value::Array(
        links
            .iter()
            .map(|link| {
                let repos: Vec<Value> = link
                    .repos
                    .iter()
                    .map(|repo| {
                        let mut value = json!({
                            "repo_name": repo.repo_name,
                            "boundary": repo.boundary,
                            "source": repo.source.map(source_name),
                        });
                        if let Some(report) = report {
                            value["outcome"] = json!(outcome(link, repo, report));
                        }
                        value
                    })
                    .collect();
                json!({"env": link.env, "predecessor": link.predecessor, "repos": repos})
            })
            .collect(),
    )
}

fn document(result: &Restacked) -> Value {
    match result {
        Restacked::Refused(refusals) => {
            let refusals: Vec<Value> = refusals
                .iter()
                .map(|refusal| {
                    json!({
                        "result": refusal_name(refusal.result), "env": refusal.env,
                        "predecessor": refusal.predecessor, "repos": refusal.repos,
                        "element": refusal.element,
                    })
                })
                .collect();
            json!({"refusals": refusals})
        }
        Restacked::Planned(links) => json!({"links": links_document(links, None)}),
        Restacked::Ran { links, report } => {
            let completed: Vec<Value> = report
                .completed
                .iter()
                .map(|completed| {
                    json!({
                        "env": completed.env, "repo_name": completed.repo_name,
                        "result": outcome_name(completed.result),
                    })
                })
                .collect();
            let (conflict, failure) = match &report.stop {
                Some(Stop::Conflict(conflict)) => (
                    json!({
                        "env": conflict.env, "predecessor": conflict.predecessor,
                        "repo_name": conflict.repo_name, "replayed_commit": conflict.replayed_commit,
                        "conflicted_paths": conflict.conflicted_paths,
                    }),
                    Value::Null,
                ),
                Some(Stop::Failure(failure)) => (
                    Value::Null,
                    json!({
                        "env": failure.env, "repo_name": failure.repo_name, "message": failure.message,
                    }),
                ),
                None => (Value::Null, Value::Null),
            };
            json!({
                "links": links_document(links, Some(report)), "completed": completed,
                "conflict": conflict, "failure": failure,
                "remaining": {"links": links_document(&report.remaining, None), "refusals": []},
            })
        }
    }
}

fn link_text(links: &[Link], report: Option<&Report>) -> Vec<String> {
    let mut lines = Vec::new();
    for link in links {
        lines.push(format!("{} onto {}", link.env, link.predecessor));
        let mut header = vec!["REPO", "BOUNDARY", "SOURCE"];
        if report.is_some() {
            header.push("OUTCOME");
        }
        let mut cells = vec![header.into_iter().map(str::to_owned).collect()];
        for repo in &link.repos {
            let mut row = vec![
                repo.repo_name.clone(),
                repo.boundary.clone().unwrap_or_else(|| "-".to_owned()),
                repo.source.map(source_name).unwrap_or("-").to_owned(),
            ];
            if let Some(report) = report {
                row.push(outcome(link, repo, report).unwrap_or("-").to_owned());
            }
            cells.push(row);
        }
        lines.push(output::table(&cells));
    }
    lines
}

fn text(result: &Restacked) -> String {
    let lines = match result {
        Restacked::Refused(refusals) => {
            let mut lines = vec!["Restack refused; nothing changed.".to_owned()];
            for refusal in refusals {
                let hint = match refusal.result {
                    Refusal::Dirty => "commit or stash the tracked changes".to_owned(),
                    Refusal::RebaseInProgress => {
                        "finish with git rebase --continue, or git rebase --abort".to_owned()
                    }
                    Refusal::DetachedHead => format!("check out {}", refusal.env),
                    Refusal::UnknownBoundary => {
                        "give --cut for the bottom link; rebase an upper link with git itself"
                            .to_owned()
                    }
                    Refusal::CutNotAncestor => "check the --cut ref".to_owned(),
                    Refusal::MissingRef => "check the named ref".to_owned(),
                    Refusal::InvertedOrder => {
                        "list the chain top of stack first, BASE last, each environment once"
                            .to_owned()
                    }
                };
                let element = refusal
                    .element
                    .as_ref()
                    .map(|e| format!("; element: {e}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "{}: {} onto {}; repos: {}{element}; {hint}",
                    refusal_name(refusal.result),
                    refusal.env,
                    refusal.predecessor,
                    refusal.repos.join(", "),
                ));
            }
            lines
        }
        Restacked::Planned(links) => {
            let mut lines = vec!["Restack plan; nothing changed.".to_owned()];
            lines.extend(link_text(links, None));
            lines
        }
        Restacked::Ran { links, report } => {
            let mut lines = link_text(links, Some(report));
            match &report.stop {
                Some(Stop::Conflict(conflict)) => {
                    lines.push(format!(
                        "Conflict replaying {}: {} onto {}, repository {}",
                        conflict.replayed_commit,
                        conflict.env,
                        conflict.predecessor,
                        conflict.repo_name,
                    ));
                    lines.extend(
                        conflict
                            .conflicted_paths
                            .iter()
                            .map(|path| format!("  {path}")),
                    );
                    lines.push(format!(
                        "In {}/{}, resolve with git rebase --continue, or git rebase --abort to return that repository to where it stood; then re-run the same command with the same --cut.",
                        conflict.env, conflict.repo_name,
                    ));
                }
                Some(Stop::Failure(failure)) => lines.push(format!(
                    "Restack failed in {}/{}: {}",
                    failure.env, failure.repo_name, failure.message,
                )),
                None => lines.push("Restack complete.".to_owned()),
            }
            lines
        }
    };
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restack::execute::{Completed, Conflict, Failure};
    use crate::restack::{ChainError, PlanRefusal};

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("restack").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("parsed");
        params(&matches)
    }

    fn link(env: &str) -> Link {
        Link {
            env: env.to_owned(),
            predecessor: "origin/{main}".to_owned(),
            repos: vec![
                LinkRepo {
                    repo_name: "api".to_owned(),
                    boundary: Some("abc".to_owned()),
                    source: Some(Source::Cut),
                    pred_ref: "origin/main".to_owned(),
                },
                LinkRepo {
                    repo_name: "skip".to_owned(),
                    boundary: None,
                    source: None,
                    pred_ref: "origin/main".to_owned(),
                },
            ],
        }
    }

    #[test]
    fn parses_the_chain_and_options_without_reinterpreting_refs() {
        args(clap::Command::new("restack")).debug_assert();
        assert!(
            args(clap::Command::new("restack"))
                .try_get_matches_from(["restack"])
                .is_err()
        );
        let p = read(&[
            "upper",
            "lower",
            "origin/{main}",
            "--cut",
            "old",
            "--dry-run",
            "--json",
        ])
        .expect("params");
        assert_eq!(p.chain.envs, ["upper", "lower"]);
        assert_eq!(p.chain.base, "origin/{main}");
        assert_eq!(p.chain.cut.as_deref(), Some("old"));
        assert!(p.dry_run && p.json);
        let p = read(&["lower", "main"]).expect("defaults");
        assert!(!p.dry_run && !p.json);
        assert!(p.chain.cut.is_none());
        assert_eq!(
            read(&["lower", "main", "--cut", "-old"])
                .expect("hyphen-leading cut")
                .chain
                .cut
                .as_deref(),
            Some("-old")
        );
        for (args, expected) in [
            (vec!["only"], ChainError::OneToken),
            (vec!["", ""], ChainError::EmptyElement),
            (
                vec!["*/repo", ""],
                ChainError::GlobElement {
                    element: "*/repo".to_owned(),
                },
            ),
            (
                vec!["env/repo", ""],
                ChainError::ScopedElement {
                    element: "env/repo".to_owned(),
                },
            ),
            (vec!["env", ""], ChainError::EmptyBase),
        ] {
            let Err(Termination::Command(error)) = read(&args) else {
                panic!("command error")
            };
            let CommandError::Chain(error) = *error else {
                panic!("chain error")
            };
            assert_eq!(error.to_string(), expected.to_string());
        }
    }

    #[test]
    fn plan_is_exactly_plan_shaped_without_expanded_refs_or_outcomes() {
        let result = Restacked::Planned(vec![link("lower")]);
        assert_eq!(
            document(&result),
            json!({"links": [{
                "env": "lower", "predecessor": "origin/{main}", "repos": [
                    {"repo_name": "api", "boundary": "abc", "source": "cut"},
                    {"repo_name": "skip", "boundary": null, "source": null}
                ]
            }]})
        );
        let rendered = text(&result);
        assert!(rendered.contains("nothing changed"));
        assert!(rendered.contains("lower onto origin/{main}"));
        assert!(rendered.contains("BOUNDARY"));
        assert!(!rendered.contains("OUTCOME"));
        assert_eq!(source_name(Source::ForkPoint), "fork-point");
    }

    #[test]
    fn every_refusal_has_its_wire_name_and_recovery_hint() {
        for (result, name, hint) in [
            (
                Refusal::MissingRef,
                "refused-missing-ref",
                "check the named ref",
            ),
            (Refusal::Dirty, "refused-dirty", "commit or stash"),
            (
                Refusal::RebaseInProgress,
                "refused-rebase-in-progress",
                "git rebase --abort",
            ),
            (
                Refusal::DetachedHead,
                "refused-detached-head",
                "check out upper",
            ),
            (
                Refusal::InvertedOrder,
                "refused-inverted-order",
                "BASE last",
            ),
            (
                Refusal::UnknownBoundary,
                "refused-unknown-boundary",
                "upper link with git",
            ),
            (
                Refusal::CutNotAncestor,
                "refused-cut-not-ancestor",
                "check the --cut ref",
            ),
        ] {
            let result = Restacked::Refused(vec![PlanRefusal {
                result,
                env: "upper".to_owned(),
                predecessor: "lower".to_owned(),
                repos: vec!["api".to_owned()],
                element: Some("--cut".to_owned()),
            }]);
            assert_eq!(
                document(&result),
                json!({"refusals": [{
                    "result": name, "env": "upper", "predecessor": "lower",
                    "repos": ["api"], "element": "--cut"
                }]})
            );
            let rendered = text(&result);
            for part in [
                name,
                hint,
                "upper onto lower",
                "api",
                "--cut",
                "nothing changed",
            ] {
                assert!(rendered.contains(part), "{rendered}");
            }
        }
    }

    #[test]
    fn stopped_run_matches_outcomes_by_link_and_preserves_plan_shaped_remaining() {
        let links = vec![link("lower"), link("upper"), link("top")];
        let report = Report {
            completed: vec![Completed {
                env: "lower".to_owned(),
                repo_name: "api".to_owned(),
                result: Outcome::Rebased,
            }],
            stop: Some(Stop::Conflict(Conflict {
                env: "upper".to_owned(),
                predecessor: "lower".to_owned(),
                repo_name: "api".to_owned(),
                replayed_commit: "def".to_owned(),
                conflicted_paths: vec!["file".to_owned()],
            })),
            remaining: links[1..].to_vec(),
        };
        let result = Restacked::Ran { links, report };
        let doc = document(&result);
        assert_eq!(doc["links"][0]["repos"][0]["outcome"], "rebased");
        assert_eq!(doc["links"][1]["repos"][0]["outcome"], "conflict");
        assert_eq!(doc["links"][2]["repos"][0]["outcome"], Value::Null);
        assert_eq!(doc["links"][2]["repos"][1]["outcome"], "skipped");
        assert!(
            doc["remaining"]["links"][0]["repos"][0]
                .get("outcome")
                .is_none()
        );
        assert_eq!(doc["remaining"]["refusals"], json!([]));
        assert_eq!(
            doc["completed"],
            json!([{"env": "lower", "repo_name": "api", "result": "rebased"}])
        );
        assert_eq!(
            doc["conflict"],
            json!({"env": "upper", "predecessor": "lower", "repo_name": "api", "replayed_commit": "def", "conflicted_paths": ["file"]})
        );
        assert_eq!(doc["failure"], Value::Null);
        let rendered = text(&result);
        for part in [
            "OUTCOME",
            "def",
            "file",
            "git rebase --continue",
            "git rebase --abort",
            "same --cut",
        ] {
            assert!(rendered.contains(part), "{rendered}");
        }
        assert!(!rendered.contains("Restack complete"));
    }

    #[test]
    fn failure_and_completion_have_distinct_documents_and_text() {
        let mut report = Report {
            completed: vec![],
            stop: Some(Stop::Failure(Failure {
                env: "lower".to_owned(),
                repo_name: "api".to_owned(),
                message: "failed".to_owned(),
            })),
            remaining: vec![link("lower")],
        };
        let failed = Restacked::Ran {
            links: vec![link("lower")],
            report: report.clone(),
        };
        let doc = document(&failed);
        assert_eq!(
            doc["failure"],
            json!({"env": "lower", "repo_name": "api", "message": "failed"})
        );
        assert_eq!(doc["conflict"], Value::Null);
        assert_eq!(doc["links"][0]["repos"][0]["outcome"], Value::Null);
        assert!(text(&failed).contains("Restack failed in lower/api: failed"));
        report.stop = None;
        report.remaining.clear();
        report.completed.push(Completed {
            env: "lower".to_owned(),
            repo_name: "api".to_owned(),
            result: Outcome::UpToDate,
        });
        let done = Restacked::Ran {
            links: vec![link("lower")],
            report,
        };
        let doc = document(&done);
        assert_eq!(doc["links"][0]["repos"][0]["outcome"], "up-to-date");
        assert_eq!(doc["remaining"], json!({"links": [], "refusals": []}));
        assert_eq!(doc["conflict"], Value::Null);
        assert_eq!(doc["failure"], Value::Null);
        assert!(text(&done).ends_with("Restack complete.\n"));
    }
}
