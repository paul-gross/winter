//! The read worker of one observation batch: check the plugin directory, hand the batch to the observer program
//! once under its own trace root, and decode what it replies.
//!
//! The request, the reply, the argument vector and the program's output are data: none of them reaches a span or a
//! diagnostic.

use std::ffi::{OsStr, OsString};

use super::{Chunk, ChunkError, Observed};
use crate::dashboard::observation::{BatchError, ItemOutcome, Subject};
use crate::dashboard::plugins::Recheck;
use crate::dashboard::programs::{self, NonInteractive};
use crate::dashboard::work::{Outcome, WorkerPorts};
use crate::diagnostics::Diagnostics;
use crate::programs::Outcome as Exchange;
use crate::trace::{self, PLUGIN_ATTRIBUTE, PLUGIN_OBSERVER_ATTRIBUTE, PLUGIN_OUTCOME_ATTRIBUTE};

/// The operation under the chunk's root.
const OPERATION: &str = "plugin observation";

/// The work that observes `chunk`.
pub(crate) fn task(
    chunk: Chunk,
) -> impl FnOnce(&WorkerPorts<'_>, &mut Diagnostics<'_>) -> Outcome + Send {
    move |ports, _| Outcome::Observed(Box::new(run(ports, chunk)))
}

fn run(ports: &WorkerPorts<'_>, chunk: Chunk) -> Observed {
    let mut span = ports.tracer.operation(
        OPERATION,
        &[
            (PLUGIN_ATTRIBUTE, &chunk.batch.owner),
            (PLUGIN_OBSERVER_ATTRIBUTE, &chunk.batch.observer),
        ],
    );
    let result = observe(ports, &chunk, span.child_context());
    let kind = kind(&result);
    span.set_attribute(PLUGIN_OUTCOME_ATTRIBUTE, kind);
    if result.is_err() {
        span.failed(kind);
    }
    Observed {
        key: chunk.key,
        generation: chunk.generation,
        subjects: chunk.batch.subjects(),
        result,
    }
}

/// The kind of ending, as a span records it: a name, never a value.
fn kind(result: &Result<Vec<(Subject, ItemOutcome)>, ChunkError>) -> &'static str {
    match result {
        Ok(_) => "succeeded",
        Err(ChunkError::Restart(_)) => "restart",
        Err(ChunkError::Batch(BatchError::Failed(Exchange::Cancelled))) => "cancelled",
        Err(ChunkError::Batch(BatchError::Failed(_))) => "failed",
        Err(ChunkError::Batch(BatchError::InvalidReply)) => "invalid_reply",
    }
}

fn observe(
    ports: &WorkerPorts<'_>,
    chunk: &Chunk,
    context: Option<(String, Option<String>)>,
) -> Result<Vec<(Subject, ItemOutcome)>, ChunkError> {
    // A key is built from these indexes of this registry.
    let source = &chunk.registry.sources()[chunk.key.owner as usize];
    let command = &source.observations[chunk.key.observer as usize].command;
    if let Recheck::Restart(reason) = chunk.registry.recheck(ports.files, source) {
        return Err(ChunkError::Restart(reason));
    }
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let mut remove: Vec<OsString> = Vec::new();
    trace::lay_context(context, &mut env, &mut remove);
    let env: Vec<(&OsStr, &OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
        .collect();
    let remove: Vec<&OsStr> = remove.iter().map(OsString::as_os_str).collect();
    let exchanged = programs::background(
        &NonInteractive(ports.programs),
        command.argv(),
        &source.directory,
        &chunk.batch.request,
        &env,
        &remove,
        ports.cancelled,
    );
    chunk.batch.decode(&exchanged).map_err(ChunkError::Batch)
}
