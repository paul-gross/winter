//! Shared provisioning command reporting.

use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::provision::events::ProvisionEvent;
use crate::provision::{self, Provisioned, Request};
use crate::termination::Termination;

pub(crate) fn run(cx: &mut Context<'_>, request: &Request, json: bool) -> Termination {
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
    let mut results = output::Results::new(&mut *cx.out);
    let mut sink = |event: &ProvisionEvent, diagnostics: &mut Diagnostics<'_>| {
        provision::write_event(&mut results, diagnostics, json, request.action, event)
    };
    let provisioned = provision::run(
        &ports,
        cx.host,
        cx.interrupts,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        request,
        &mut sink,
    );
    match provisioned {
        Ok(Provisioned::NoMatch { line }) => output::line(cx.out, &line),
        Ok(Provisioned::Ran(RunEnd::Completed { success })) => {
            let written = provision::closing_line(request, json)
                .map_or(Termination::Success, |line| output::line(cx.out, line));
            provision::completed(success, written)
        }
        Ok(Provisioned::Ran(RunEnd::Stopped(ending))) => ending,
        Ok(Provisioned::Interrupted) => Termination::Aborted { interrupted: true },
        Err(error) => error.into(),
    }
}
