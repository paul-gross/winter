//! Print the directory of an artifact kind.

use std::os::unix::ffi::OsStrExt;

use clap::{Arg, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::output;
use crate::registry::Registration;
use crate::space::{self, ResolveError};
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Print an artifact kind's directory")
        .arg(Arg::new("kind").value_name("KIND").required(true))
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let kind = match arguments::required::<String>(matches, "kind") {
        Ok(kind) => kind,
        Err(ended) => return ended,
    };
    let path = match space::resolve(cx.files, cx.cwd, cx.homes, kind) {
        Ok(path) => path,
        Err(ResolveError::Kind(error)) => return Termination::Command(Box::new(error.into())),
        Err(ResolveError::Config(error)) => return Termination::Config(error),
    };
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    bytes.push(b'\n');
    output::bytes(cx.out, &bytes)
}
