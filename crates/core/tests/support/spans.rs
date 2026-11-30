//! A tracer that records the operation spans a test opens, for the component tests that assert them.

use std::sync::Mutex;

use winter_workspace_core::{CommandTracer, OperationSpan, TraceLog};

/// The name of a span and its attributes: those it opened with, then those set on it since.
pub type Span = (String, Vec<(String, String)>);

/// Records every operation span opened through it, in order.
///
/// The second field is the `error.type` of each span marked failed, by the position of that span in the first.
/// The span at position `n` answers [`traceparent`] of `n` as its child context.
#[derive(Default)]
pub struct Spans(pub Mutex<Vec<Span>>, pub Mutex<Vec<(usize, String)>>);

/// The `traceparent` the span at `position` answers: one of its own, so a test can tell which span a child was
/// handed.
#[allow(
    dead_code,
    reason = "not every file that records spans reads a context"
)]
pub fn traceparent(position: usize) -> String {
    format!("00-{:032x}-{:016x}-01", 1, position + 1)
}

struct Open<'a>(&'a Spans, usize);

impl OperationSpan for Open<'_> {
    fn failed(&mut self, error_type: &'static str) {
        self.0
            .1
            .lock()
            .expect("the failed spans")
            .push((self.1, error_type.to_owned()));
    }

    fn set_attribute(&mut self, key: &'static str, value: &str) {
        self.0.0.lock().expect("the spans")[self.1]
            .1
            .push((key.to_owned(), value.to_owned()));
    }

    fn child_context(&self) -> Option<(String, Option<String>)> {
        Some((traceparent(self.1), None))
    }
}

impl CommandTracer for Spans {
    fn command_started(&self, _: &[String], _: TraceLog) {}

    fn operation(
        &self,
        name: &'static str,
        attributes: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        let attributes = attributes
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let mut spans = self.0.lock().expect("the spans");
        spans.push((name.to_owned(), attributes));
        Box::new(Open(self, spans.len() - 1))
    }
}
