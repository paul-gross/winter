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

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    fn read(arguments: &[&str]) -> Result<WriterArgs, ErrorKind> {
        args(clap::Command::new("tmux-log-writer").no_binary_name(true))
            .try_get_matches_from(arguments)
            .map(|matches| params(&matches).expect("parameters"))
            .map_err(|error| error.kind())
    }

    fn writer(rotate_size: i64, max_rotations: i64) -> WriterArgs {
        WriterArgs {
            log_file: PathBuf::from("a.log"),
            rotate_size,
            max_rotations,
        }
    }

    #[test]
    fn the_log_file_is_required_and_the_defaults_are_10_mib_and_5_segments() {
        args(clap::Command::new("tmux-log-writer")).debug_assert();

        assert_eq!(read(&[]), Err(ErrorKind::MissingRequiredArgument));
        assert_eq!(read(&["a.log"]), Ok(writer(10_485_760, 5)));
    }

    #[test]
    fn each_option_sets_its_own_value_one_that_starts_with_a_hyphen_among_them() {
        assert_eq!(read(&["a.log", "--rotate-size", "200"]), Ok(writer(200, 5)));
        assert_eq!(
            read(&["a.log", "--max-rotations", "2"]),
            Ok(writer(10_485_760, 2))
        );
        assert_eq!(
            read(&["--rotate-size", "-7", "--max-rotations", "-1", "a.log"]),
            Ok(writer(-7, -1))
        );
    }

    #[test]
    fn a_value_that_is_no_integer_is_refused() {
        for option in ["--rotate-size", "--max-rotations"] {
            assert_eq!(
                read(&["a.log", option, "x"]),
                Err(ErrorKind::ValueValidation),
                "{option}"
            );
        }
    }
}
