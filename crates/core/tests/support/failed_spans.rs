//! A tracer that records the operation spans marked failed, for the component tests that assert them.

use std::sync::Mutex;

use winter_workspace_core::{CommandTracer, OperationSpan, TraceLog};

/// Records, for each mark, the name of the span and the `error.type` it was given, in order.
#[derive(Default)]
pub struct Failures(pub Mutex<Vec<(String, String)>>);

struct Marked<'a>(&'a Failures, &'static str);

impl OperationSpan for Marked<'_> {
    fn failed(&mut self, error_type: &'static str) {
        self.0
            .0
            .lock()
            .expect("the failures")
            .push((self.1.to_owned(), error_type.to_owned()));
    }
}

impl CommandTracer for Failures {
    fn command_started(&self, _: &[String], _: TraceLog) {}

    fn operation(
        &self,
        name: &'static str,
        _: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        Box::new(Marked(self, name))
    }
}
