//! `doctor`: check the workspace and report each result, as events or as a grouped report.

use clap::{Arg, ArgAction, ArgMatches};

use crate::checks::{CheckStatus, ProbeResult};
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::doctor::{self, DoctorEnd, DoctorEvent, Summary};
use crate::output::{self, Results};
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Check the workspace and report each result")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each result as one line of JSON"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let json = matches.get_flag("json");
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
    let mut results = Results::new(&mut *cx.out);
    let mut collected: Vec<ProbeResult> = Vec::new();
    let mut sink = |event: DoctorEvent<'_>| match (event, json) {
        (DoctorEvent::Started, true) => results.event(&serde_json::json!({"type": "started"})),
        (DoctorEvent::Result(result), true) => results.event(&probe_result(result)),
        (DoctorEvent::Started, false) => Ok(()),
        (DoctorEvent::Result(result), false) => {
            collected.push(result.clone());
            Ok(())
        }
    };
    let ran = doctor::run(
        &ports,
        cx.host,
        cx.interrupts,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &mut sink,
    );
    let summary = match ran {
        Ok(summary) => summary,
        Err(DoctorEnd::Config(error)) => return Termination::Config(error),
        Err(DoctorEnd::Ended(termination)) => return termination,
    };
    if json {
        if let Err(ended) = results.event(&finished(&summary)) {
            return ended;
        }
    } else {
        let written = output::text(
            cx.out,
            &doctor::text(&collected, &summary, cx.out_is_terminal),
        );
        if !matches!(written, Termination::Success) {
            return written;
        }
        if summary.fails > 0 {
            doctor::report_failed(&summary, cx.err_is_terminal, &mut diagnostics);
        }
    }
    if summary.fails > 0 {
        Termination::Reported
    } else {
        Termination::Success
    }
}

fn status(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pass => "pass",
        CheckStatus::Warn => "warn",
        CheckStatus::Fail => "fail",
    }
}

fn probe_result(result: &ProbeResult) -> serde_json::Value {
    serde_json::json!({
        "type": "probe_result",
        "source": result.source,
        "name": result.name,
        "status": status(result.status),
        "message": result.message,
        "remediation": result.remediation,
    })
}

fn finished(summary: &Summary) -> serde_json::Value {
    serde_json::json!({
        "type": "finished",
        "total": summary.total,
        "fails": summary.fails,
        "warns": summary.warns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_well_formed() {
        args(clap::Command::new("doctor")).debug_assert();
    }
}
