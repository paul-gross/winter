//! `env reset`: reset the non-pinned worktrees of a single environment to their local origin main refs.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::env_reset::{self, Report};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    let path = arguments::invocation(&command);
    command
        .about("Reset unpinned worktrees to their origin main branches and disconnect them")
        .after_help(format!("Requires Git 2.45+ for --no-lazy-fetch. Uses local remote-tracking refs. Preview with '{path} beta --dry-run'."))
        .arg(
            Arg::new("env")
                .required(true)
                .value_name("ENV")
                .help("One existing environment name"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Check every unpinned worktree without changing anything"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let env = match arguments::required::<String>(matches, "env") {
        Ok(env) => env,
        Err(ending) => return ending,
    };
    let dry_run = matches.get_flag("dry-run");
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let report = match env_reset::run(&ports, cx.scratch, cx.cwd, env, dry_run) {
        Ok(report) => report,
        Err(ending) => return ending,
    };
    let written = if matches.get_flag("json") {
        output::document(cx.out, &document(env, dry_run, &report))
    } else {
        let mut diagnostics = Diagnostics {
            err: cx.err,
            log: cx.log,
        };
        report.report_errors(env, &mut diagnostics);
        output::text(cx.out, &text(env, &report))
    };
    if matches!(written, Termination::Success) && !report.success() {
        Termination::Reported
    } else {
        written
    }
}

fn document(env: &str, dry_run: bool, report: &Report) -> Value {
    let repos: Vec<_> = report
        .rows
        .iter()
        .map(|row| {
            json!({
                "repo": row.repo,
                "target": row.target,
                "status": row.status.name(),
                "previous": row.previous(),
                "target_commit": row.commit(),
                "error": row.error.as_ref().map(ToString::to_string),
                "detail": (!row.detail().is_empty()).then(|| row.detail()),
            })
        })
        .collect();
    json!({
        "env": env,
        "dry_run": dry_run,
        "success": report.success(),
        "aborted": report.aborted,
        "repos": repos,
    })
}

fn text(env: &str, report: &Report) -> String {
    let mut text = String::new();
    for row in &report.rows {
        if row.error.is_none() {
            text.push_str(&format!(
                "[{env}/{}] {} ({})\n",
                row.repo,
                row.status.name(),
                row.target
            ));
        }
    }
    if report.aborted {
        text.push_str("Preflight refused; no worktree changed.\n");
    } else if report.rows.is_empty() {
        text.push_str(&format!("No project worktrees configured for {env}.\n"));
    }
    text
}
