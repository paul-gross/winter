//! `service tmux-log-writer`: captures stdin to a log file, echoing it. A launch line pipes a service's output
//! through it; it reads no configuration and looks for no workspace.

use std::path::PathBuf;

use clap::{Arg, ArgMatches, value_parser};

use crate::arguments;
use crate::context::Context;
use crate::log_writer::{self, WriterArgs};
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: true,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Append stdin to a rotating log file and echo it")
        .arg(
            Arg::new("log-file")
                .value_name("LOG_FILE")
                .required(true)
                .value_parser(value_parser!(PathBuf))
                .help("The file to append to"),
        )
        .arg(
            Arg::new("rotate-size")
                .long("rotate-size")
                .value_name("BYTES")
                .default_value("10485760")
                .allow_hyphen_values(true)
                .value_parser(value_parser!(i64))
                .help("The size the file is rotated to stay within"),
        )
        .arg(
            Arg::new("max-rotations")
                .long("max-rotations")
                .value_name("COUNT")
                .default_value("5")
                .allow_hyphen_values(true)
                .value_parser(value_parser!(i64))
                .help("How many rotated files to keep; 0 never rotates"),
        )
}

fn params(matches: &ArgMatches) -> Result<WriterArgs, Termination> {
    Ok(WriterArgs {
        log_file: arguments::required::<PathBuf>(matches, "log-file")?.clone(),
        rotate_size: *arguments::required::<i64>(matches, "rotate-size")?,
        max_rotations: *arguments::required::<i64>(matches, "max-rotations")?,
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ending) => return ending,
    };
    match log_writer::capture(
        &params,
        cx.cwd,
        cx.log_files,
        &mut *cx.stdin,
        &mut *cx.out,
        cx.host,
    ) {
        Ok(()) => Termination::Success,
        Err(error) => Termination::from(error),
    }
}
