//! `ws destroy`: tear down the feature envs the patterns select, after a confirmation where more than
//! one could be selected.

use std::cell::RefCell;

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::bootstrap::{self, InitEvent, TextStream};
use crate::confirm;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::env_destroy::{self, DestroyError, Destroyed, Options};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

const PATTERNS: &str = "PATTERNS";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    patterns: Vec<String>,
    force: bool,
    dry_run: bool,
    strict: bool,
    provision_teardown: bool,
    json: bool,
}

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Tear down each feature environment the patterns select")
        .arg(
            Arg::new("patterns")
                .value_name(PATTERNS)
                .required(true)
                .action(ArgAction::Append)
                .help("Feature environment names or globs"),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Remove without asking, uncommitted and nested-workspace work included"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Report what would be removed and kept, and remove nothing"),
        )
        .arg(
            Arg::new("strict")
                .long("strict")
                .action(ArgAction::SetTrue)
                .help("Keep the environment when a provision teardown fails"),
        )
        .arg(
            Arg::new("no-provision-teardown")
                .long("no-provision-teardown")
                .action(ArgAction::SetTrue)
                .help("Skip the provision handlers' destroy; services are still stopped"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    Ok(Params {
        patterns: arguments::repeated::<String>(matches, "patterns")?
            .into_iter()
            .cloned()
            .collect(),
        force: matches.get_flag("force"),
        dry_run: matches.get_flag("dry-run"),
        strict: matches.get_flag("strict"),
        provision_teardown: !matches.get_flag("no-provision-teardown"),
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ended) => return ended,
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
    let options = Options {
        force: params.force,
        dry_run: params.dry_run,
        strict: params.strict,
        provision_teardown: params.provision_teardown,
    };
    // The question and the events share stdout, and each borrows it only while it writes.
    let out = RefCell::new(&mut *cx.out);
    let stdin = &mut *cx.stdin;
    let mut ask = |names: &[String]| {
        let mut out = out.borrow_mut();
        let announced = format!(
            "This will destroy {} environment(s): {}",
            names.len(),
            names.join(", ")
        );
        output::Results::new(&mut **out).line(&announced)?;
        confirm::confirm(&mut **out, &mut *stdin, "Continue?")
    };
    let mut sink = |event: &InitEvent, diagnostics: &mut Diagnostics<'_>| {
        let mut out = out.borrow_mut();
        let mut results = output::Results::new(&mut **out);
        if params.json {
            return results.event(&bootstrap::document(event));
        }
        match bootstrap::text(event) {
            Some((TextStream::Stdout, line)) => results.line(&line)?,
            Some((TextStream::Stderr, line)) => diagnostics::notice(diagnostics.err, &line),
            None => {}
        }
        Ok(())
    };
    let destroyed = env_destroy::run(
        &ports,
        cx.host,
        cx.interrupts,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        options,
        &mut ask,
        &mut sink,
    );
    match destroyed {
        Ok(Destroyed::NoMatch { line }) => output::line(cx.out, &line),
        Ok(Destroyed::Ran(RunEnd::Completed { success: true })) => Termination::Success,
        Ok(Destroyed::Ran(RunEnd::Completed { success: false })) => Termination::Reported,
        Ok(Destroyed::Ran(RunEnd::Stopped(ending))) => ending,
        Err(DestroyError::Config(error)) => Termination::Config(error),
        Err(DestroyError::EnvName(error)) => {
            Termination::Command(Box::new(CommandError::EnvName(error)))
        }
        Err(DestroyError::Selection(error)) => {
            Termination::Command(Box::new(CommandError::Selection(error)))
        }
        Err(DestroyError::Internal(error)) => Termination::Internal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("destroy").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Params {
        params(&parsed(arguments).expect("accepted arguments")).expect("parameters")
    }

    #[test]
    fn the_patterns_are_kept_in_order_and_each_option_is_read() {
        args(clap::Command::new("destroy")).debug_assert();
        assert_eq!(
            read(&["beta", "a*", "beta"]),
            Params {
                patterns: ["beta", "a*", "beta"].map(str::to_owned).to_vec(),
                force: false,
                dry_run: false,
                strict: false,
                provision_teardown: true,
                json: false,
            }
        );
        assert_eq!(
            read(&["--force", "alpha", "--dry-run", "--json"]),
            Params {
                patterns: vec!["alpha".to_owned()],
                force: true,
                dry_run: true,
                strict: false,
                provision_teardown: true,
                json: true,
            }
        );
        let both = read(&["alpha", "--strict", "--no-provision-teardown"]);
        assert!(both.strict);
        assert!(!both.provision_teardown);
    }

    #[test]
    fn a_pattern_is_required_and_no_other_option_is_accepted() {
        assert_eq!(
            parsed(&[]).expect_err("no pattern").kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            parsed(&["alpha", "--unknown"])
                .expect_err("unsupported option")
                .kind(),
            clap::error::ErrorKind::UnknownArgument
        );
    }
}
