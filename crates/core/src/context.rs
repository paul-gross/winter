//! What a command receives.

use std::io::{BufRead, Write};
use std::path::Path;

use crate::dashboard::terminal::OpenTerminal;
use crate::files::{LogFiles, ReadFiles, ScratchFiles, WriteFiles};
use crate::logging::Log;
use crate::process::{HoldPanics, Homes, Identity, Interrupts, ProcessEnv};
use crate::programs::RunPrograms;
use crate::services::host::ProviderHost;
use crate::termination::Usage;
use crate::trace::CommandTracer;

/// The working directory, environment, identity, and stream handles of one invocation, its file, scratch-file,
/// log-file, and program ports, the tracer, the node being run, the root option values, what is logged, the
/// interrupt state of the process, the host's terminal and panic hold, the home directories a leading `~` names, and the local UTC offset.
#[allow(
    dead_code,
    reason = "the command contract: a field stays whether or not a present command reads it"
)]
pub(crate) struct Context<'a> {
    pub cwd: &'a Path,
    pub env: &'a ProcessEnv,
    pub identity: &'a Identity,
    pub stdin: &'a mut dyn BufRead,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub out_is_terminal: bool,
    pub err_is_terminal: bool,
    pub files: &'a dyn ReadFiles,
    pub file_writer: &'a dyn WriteFiles,
    pub scratch: &'a dyn ScratchFiles,
    pub log_files: &'a dyn LogFiles,
    pub programs: &'a dyn RunPrograms,
    pub host: &'a dyn ProviderHost,
    pub tracer: &'a dyn CommandTracer,
    pub terminal: &'a dyn OpenTerminal,
    pub panics: &'a dyn HoldPanics,
    pub invoked: &'a Invoked,
    pub root: &'a RootOptions,
    pub log: Log,
    pub interrupts: &'a Interrupts,
    pub homes: &'a Homes,
    /// The local UTC offset the binary read at start, which the dashboard's clock applies.
    pub local_offset: time::UtcOffset,
}

/// The node being run, as the user typed it. For an alias the path holds the alias name.
#[allow(dead_code, reason = "as Context")]
#[derive(Debug)]
pub(crate) struct Invoked {
    /// The command names from the root down: `["env", "index"]`.
    pub path: Vec<String>,
    /// The usage of the node at `path`.
    pub usage: Usage,
}

/// The root option values a command can read. Verbosity is not among them: it reaches logging and nothing else.
#[allow(dead_code, reason = "as Context")]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RootOptions {
    /// The value of `--source-override` as given.
    pub source_override: Option<String>,
}
