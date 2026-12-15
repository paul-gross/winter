//! The binary's tracer: the command span, its end, and the export of it and of its spans to a trace collector.
//!
//! Nothing of the tracing stack exists before the library announces a command, and nothing ever does when the
//! settings do not turn tracing on. Beside the process boundary this is the one file of the binary that touches
//! the process environment: [`hide_generic_exporter_variables`] removes variables from it.
//!
//! It is also the one file of the binary that starts a thread. [`Tracer::finish`] ends and exports an open
//! span on the thread `trace-export`. A session ([`CommandTracer::session_started`]) has the thread
//! `trace-flush` instead, which sends the ended spans every [`FLUSH_INTERVAL`] and, on `finish`, ends and
//! exports the command span itself. `finish` waits for either thread no longer than [`EXPORT_CAP`]. A thread
//! that has not answered by then is left to itself and ends with the process, so nothing here or in `main` may
//! wait for it afterwards, by a join or by dropping something that thread owns.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::panic::{self, AssertUnwindSafe};
use std::pin::pin;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::task::{Poll, Wake, Waker};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, SystemTime};

use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{
    Link, Span as _, SpanId, SpanKind, Status, TraceContextExt as _, Tracer as _,
    TracerProvider as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{Protocol, RetryPolicy, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    Sampler, SdkTracer, SdkTracerProvider, Span, SpanData, SpanExporter, SpanLimits,
};
use winter_workspace_core::{
    COMMAND_ATTRIBUTE, CommandTracer, OperationSpan, ProcessEnv, RootSpan, TraceConfig, TraceLog,
    TraceSettings, span_name,
};

/// The longest [`Tracer::finish`] waits for the thread that sends the last spans, from the start of that wait:
/// the bound on what an export costs an invocation beside the start of that thread, whatever the thread is
/// doing when it runs out.
const EXPORT_CAP: Duration = Duration::from_millis(100);

/// The timeout the exporter is given. It ends an ordinary slow export with the exporter's own cause, and it is
/// no bound on the export: the exporter's HTTP client starts it afresh with every read of a response's body.
const EXPORT_TIMEOUT: Duration = EXPORT_CAP;

/// The name of the thread that ends and exports the span.
const EXPORT_THREAD: &str = "trace-export";

/// The name of the thread that sends the ended spans of a session.
const FLUSH_THREAD: &str = "trace-flush";

/// The wait of `trace-flush` between two of its requests.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// The cause of the record about an export thread that had not answered when [`EXPORT_CAP`] ran out.
const CAP_EXPIRED: &str = "the export exceeded its time of 100 ms";

/// The start of the name of every variable the exporter crate reads for itself.
const GENERIC_EXPORTER_PREFIX: &[u8] = b"OTEL_EXPORTER_OTLP_";

/// The key the exporter crate keeps its default `User-Agent` header under, in the map of the headers it sends.
const EXPORTER_USER_AGENT: &str = "User-Agent";

/// The name of the instrumentation scope the span is recorded under.
const SCOPE: &str = "winter-workspace";

/// The attribute that names how an invocation that failed ended.
const ERROR_TYPE_ATTRIBUTE: &str = "error.type";

/// The most attributes, events, and links the provider keeps for a span: the SDK's defaults, written out so
/// that no variable sets them.
const SPAN_LIMIT: u32 = 128;

/// What stands in for the construction of the exporter.
type Build<E> = Box<dyn FnOnce(&TraceConfig) -> Result<E, String> + Send>;

/// The result of the one export, as the exporter answered it: `None` until it was called.
type Kept = Arc<Mutex<Option<Result<(), String>>>>;

/// The tracer of one invocation. `E` is the exporter the span is handed to: the OTLP exporter in `main`.
pub(crate) struct Tracer<E> {
    state: Mutex<State<E>>,
}

/// Where the tracer of an invocation stands.
enum State<E> {
    /// Tracing is off, or the invocation is over: nothing is built and nothing will be.
    Idle,
    /// Tracing is on and no command was announced yet.
    Waiting {
        config: Box<TraceConfig>,
        build: Build<E>,
    },
    /// Tracing is on and cannot be carried out; `log` is `None` until a command is announced.
    Unavailable {
        cause: String,
        log: Option<TraceLog>,
    },
    /// The command span is open.
    Open {
        provider: SdkTracerProvider,
        span: Box<Span>,
        /// The name of the command span.
        name: String,
        log: TraceLog,
        kept: Kept,
        /// What the provider's exporter and its ended spans are held in. Weak: a strong handle here would
        /// let the exporter drop on the thread that ends the invocation.
        outbox: Weak<Outbox<E>>,
        /// The names of the configured headers the export goes out without, for their records.
        skipped_headers: Vec<String>,
        /// The thread of the session, once one is started.
        session: Option<Session>,
    },
}

impl Tracer<opentelemetry_otlp::SpanExporter> {
    /// The tracer of `settings` that exports over OTLP. It constructs nothing of the tracing stack.
    pub(crate) fn new(settings: TraceSettings) -> Self {
        Self::with_exporter(settings, Box::new(otlp_exporter))
    }
}

impl<E: SpanExporter + 'static> Tracer<E> {
    /// The tracer of `settings` whose exporter `build` makes, when a command is announced with tracing on and
    /// never otherwise.
    pub(crate) fn with_exporter(settings: TraceSettings, build: Build<E>) -> Self {
        let state = match settings {
            TraceSettings::Off => State::Idle,
            TraceSettings::Unavailable(cause) => State::Unavailable { cause, log: None },
            TraceSettings::On(config) => State::Waiting {
                config: Box::new(config),
                build,
            },
        };
        Self {
            state: Mutex::new(state),
        }
    }

    /// Ends the invocation's tracing, and writes its records to `stderr`: with a span open, one for each
    /// configured header that is not sent, in their order, and then at most one about the export.
    ///
    /// An open span gains the attribute `error.type` and an error status with an empty message when
    /// `error_type` names one, and the instant of its end is read, both on this thread.
    ///
    /// Without a session, the span and the provider then go to the export thread, which
    /// [`export_within_the_cap`] starts and waits for no longer than [`EXPORT_CAP`]; an export that failed, or
    /// that had not ended by then, is reported through the log of the invocation. With a session they go to
    /// `trace-flush`, as [`Session::finish`] says: an export that had not ended by then is a debug record of
    /// its own.
    ///
    /// A tracer that is unavailable reports that, when a command was announced, and names no header: nothing
    /// was to be sent. Anything else does nothing, and starts no thread.
    pub(crate) fn finish(&self, error_type: Option<&'static str>, stderr: &mut dyn Write) {
        let state = std::mem::replace(
            &mut *self.state.lock().unwrap_or_else(PoisonError::into_inner),
            State::Idle,
        );
        match state {
            State::Idle | State::Waiting { .. } | State::Unavailable { log: None, .. } => {}
            State::Unavailable {
                cause,
                log: Some(log),
            } => log.unavailable(stderr, &cause),
            State::Open {
                provider,
                mut span,
                log,
                kept,
                skipped_headers,
                session,
                ..
            } => {
                if let Some(error_type) = error_type {
                    span.set_attribute(KeyValue::new(ERROR_TYPE_ATTRIBUTE, error_type));
                    span.set_status(Status::error(""));
                }
                let ended = SystemTime::now();
                for name in &skipped_headers {
                    log.header_skipped(stderr, name);
                }
                let exported = Exported { span, provider };
                let sent = match session {
                    Some(session) => session.finish(exported, ended, kept),
                    None => Sent::Answered(export_within_the_cap(exported, ended, kept)),
                };
                match sent {
                    Sent::Answered(Ok(())) => {}
                    Sent::Answered(Err(cause)) => log.export_failed(stderr, &cause),
                    Sent::Dropped => log.final_spans_dropped(stderr, &CAP_EXPIRED),
                }
            }
        }
    }
}

/// What the thread that sends the last spans owns outright: the open span, and the provider with its exporter
/// and the HTTP client of that exporter. Dropping the span would end and export it, and dropping the provider
/// waits for the helper thread of the client, so neither is ever dropped on the thread that ends the
/// invocation.
struct Exported {
    span: Box<Span>,
    provider: SdkTracerProvider,
}

/// Has `exported` ended at `ended`, exported, shut down, and dropped on a thread of its own, and waits for that
/// thread for [`EXPORT_CAP`] at most, from the moment the thread is started. The error is the cause of the
/// record about an export that failed.
///
/// - An answer in time: the thread is joined, which has nothing left to do, and its answer is returned.
/// - No answer in time: the handle of the thread is dropped and the thread is not joined. It runs on with
///   everything it owns and ends with the process; what it answers later is read by no one.
/// - A thread that cannot be started: what it was to own is forgotten, not dropped, because a drop here would
///   export on this thread with no bound from outside. The error is the one of the system.
///
/// The thread takes what it owns from a slot it shares with this function, so that a start that failed leaves
/// it here to forget; once the thread has taken it, this function holds nothing of the tracing stack.
fn export_within_the_cap(exported: Exported, ended: SystemTime, kept: Kept) -> Result<(), String> {
    let slot = Arc::new(Mutex::new(Some(exported)));
    let (answer, answered) = mpsc::channel();
    let started = thread::Builder::new()
        .name(EXPORT_THREAD.to_owned())
        .spawn({
            let slot = Arc::clone(&slot);
            move || {
                let result = end_and_export(&slot, ended, &kept);
                // The answer is the last thing this thread does: the thread that reads it joins this one.
                drop((slot, kept));
                let _ = answer.send(result);
            }
        });
    let thread = match started {
        Ok(thread) => thread,
        Err(error) => {
            std::mem::forget(take(&slot));
            return Err(error.to_string());
        }
    };
    match answered.recv_timeout(EXPORT_CAP) {
        Ok(result) => {
            let _ = thread.join();
            result
        }
        Err(RecvTimeoutError::Timeout) => {
            drop(thread);
            Err(CAP_EXPIRED.to_owned())
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            Err("the export thread ended without an answer".to_owned())
        }
    }
}

/// How the last export of an invocation went.
enum Sent {
    /// The exporter answered, or the export could not be made; the error is the cause of the record.
    Answered(Result<(), String>),
    /// The session's last spans were not sent within [`EXPORT_CAP`], and are dropped.
    Dropped,
}

/// The calling side of the thread `trace-flush`.
struct Session {
    /// Signals the end of the session, with the instant the command span ends at.
    signal: Sender<SystemTime>,
    /// Answers the last export. It disconnects without an answer when the thread ended without making it.
    answered: Receiver<Result<(), String>>,
    handoff: Arc<Handoff>,
    thread: JoinHandle<()>,
}

/// What the two sides of a session share for its end.
#[derive(Default)]
struct Handoff {
    /// The command span and the provider, from `finish` to the thread that ends them.
    exported: Mutex<Option<Exported>>,
    /// Set when `finish` stops waiting: a last batch the exporter has not been handed by then is never sent.
    abandoned: Mutex<bool>,
}

impl Session {
    /// Starts `trace-flush` over the exporter and the queue of `outbox`. `None` when the thread cannot be
    /// started: the spans are then held for the one export of [`Tracer::finish`], and nothing is reported.
    fn start<E: SpanExporter + 'static>(outbox: Weak<Outbox<E>>, kept: Kept) -> Option<Self> {
        let handoff = Arc::new(Handoff::default());
        let (signal, signalled) = mpsc::channel();
        let (answer, answered) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(FLUSH_THREAD.to_owned())
            .spawn({
                let handoff = Arc::clone(&handoff);
                move || {
                    // The answer is the last thing this thread does: `flush` has dropped what it held, and
                    // the thread that reads the answer joins this one.
                    if let Some(result) = flush(outbox, &signalled, handoff, kept) {
                        let _ = answer.send(result);
                    }
                }
            })
            .ok()?;
        Some(Self {
            signal,
            answered,
            handoff,
            thread,
        })
    }

    /// Hands `exported` to `trace-flush`, which ends the command span at `ended` and sends it with every span
    /// not yet sent, and waits for the answer for [`EXPORT_CAP`] at most, from the signal. A thread that ended
    /// after a panicked flush answers nothing: the export then goes out as one without a session does.
    fn finish(self, exported: Exported, ended: SystemTime, kept: Kept) -> Sent {
        let Self {
            signal,
            answered,
            handoff,
            thread,
        } = self;
        *handoff
            .exported
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(exported);
        // A thread that is gone takes no signal, and the wait below says so.
        let _ = signal.send(ended);
        match answered.recv_timeout(EXPORT_CAP) {
            Ok(result) => {
                let _ = thread.join();
                Sent::Answered(result)
            }
            Err(RecvTimeoutError::Timeout) => {
                *handoff
                    .abandoned
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = true;
                // The thread takes what was handed to it when it gets there. Should it end before that, this
                // handle keeps the span and the provider from dropping here.
                std::mem::forget(handoff);
                drop(thread);
                Sent::Dropped
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
                match take(&handoff.exported) {
                    Some(exported) => Sent::Answered(export_within_the_cap(exported, ended, kept)),
                    None => {
                        Sent::Answered(Err("the flush thread ended without an answer".to_owned()))
                    }
                }
            }
        }
    }
}

/// The body of `trace-flush`, up to its answer: runs [`flush_until_signalled`], and on the signal of `finish`
/// ends and exports the command span as [`end_and_export`] does. The answer is that of this last export; there
/// is none when the thread makes no last export.
///
/// The thread is armed for its life, here and then by [`end_and_export`], so a panic on it writes nothing.
fn flush<E: SpanExporter + 'static>(
    outbox: Weak<Outbox<E>>,
    signalled: &Receiver<SystemTime>,
    handoff: Arc<Handoff>,
    kept: Kept,
) -> Option<Result<(), String>> {
    let thread = thread::current().id();
    crate::arm(thread);
    let ended = flush_until_signalled(outbox, signalled, &handoff);
    let _ = crate::disarm(thread);
    ended.map(|ended| end_and_export(&handoff.exported, ended, &kept))
}

/// Takes the exporter out of `outbox`, so that every span that ends from then on is only queued, and sends the
/// queue every [`FLUSH_INTERVAL`] until `signalled`. A flush that fails drops its batch and writes nothing.
///
/// On the signal it gives the exporter back and answers the instant the command span ends at. After the wait
/// for the last export was abandoned it sends nothing, drops the span and the provider, and answers `None`. A
/// panic of a flush is caught: the batch is lost, the exporter goes back to `outbox` for the export of
/// `finish`, and the answer is `None`. Whatever it holds of the tracing stack is dropped before it returns.
fn flush_until_signalled<E: SpanExporter + 'static>(
    outbox: Weak<Outbox<E>>,
    signalled: &Receiver<SystemTime>,
    handoff: &Handoff,
) -> Option<SystemTime> {
    let outbox = outbox.upgrade()?;
    let exporter = take(&outbox.exporter)?;
    let signal = panic::catch_unwind(AssertUnwindSafe(|| {
        loop {
            match signalled.recv_timeout(FLUSH_INTERVAL) {
                Ok(ended) => return Some(ended),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    let batch = std::mem::take(
                        &mut *outbox.held.lock().unwrap_or_else(PoisonError::into_inner),
                    );
                    if !batch.is_empty() {
                        let _ = block_on(exporter.export(batch));
                    }
                }
            }
        }
    }));
    let abandoned = handoff
        .abandoned
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let give_back = || {
        *outbox
            .exporter
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&exporter));
    };
    match signal {
        Ok(Some(ended)) if !*abandoned => {
            give_back();
            Some(ended)
        }
        Ok(Some(_)) => {
            // The exporter is not given back, so the command span is queued when it ends and nothing sends it.
            if let Some(Exported { span, provider }) = take(&handoff.exported) {
                drop(span);
                let _ = provider.shutdown();
            }
            None
        }
        Ok(None) => None,
        Err(_) => {
            if !*abandoned {
                give_back();
            }
            None
        }
    }
}

/// Polls `future` on this thread to its end, parking while it is pending.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

/// The body of the export thread, up to its answer, and the last part of that of `trace-flush`: takes what `slot`
/// holds, ends the span at `ended`, which has the processor hand a recorded span to the exporter on this thread,
/// reads the result of that export from `kept`, shuts the provider down, and drops the span and the provider, the
/// exporter and its HTTP client with them. A span the sampler did not record is handed to no exporter, and the
/// answer is `Ok` as for an export that was delivered.
///
/// A panic of any of that is the answer of a failed export. The thread is armed for the whole of it, so the panic
/// hook writes nothing for the panic and stores its message, which is the cause; a thread that is still at work
/// when the wait for it has run out is still armed.
fn end_and_export(
    slot: &Mutex<Option<Exported>>,
    ended: SystemTime,
    kept: &Mutex<Option<Result<(), String>>>,
) -> Result<(), String> {
    let thread = thread::current().id();
    crate::arm(thread);
    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        let Exported { mut span, provider } = take(slot)?;
        span.end_with_timestamp(ended);
        let result = kept.lock().unwrap_or_else(PoisonError::into_inner).take();
        // The span is out or lost by now: what a shutdown answers changes nothing.
        let _ = provider.shutdown();
        drop(span);
        drop(provider);
        result
    }));
    let stored = crate::disarm(thread);
    match ran {
        Ok(None | Some(Ok(()))) => Ok(()),
        Ok(Some(Err(cause))) => Err(cause),
        Err(payload) => Err(match stored {
            Some(panicked) => panicked.message,
            None => crate::payload_text(payload.as_ref()).to_owned(),
        }),
    }
}

/// Takes what `slot` holds, whatever a holder of its lock did before.
fn take<T>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

impl<E: SpanExporter + 'static> CommandTracer for Tracer<E> {
    fn set_command_attribute(&self, key: &'static str, value: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let State::Open { span, .. } = &mut *state
            && span.is_recording()
        {
            span.set_attribute(KeyValue::new(key, value.to_owned()));
        }
    }

    /// Opens a child of the command span, recorded only when the command span is. The span is ended when the
    /// handle drops, and is sent in the command span's export, or in an earlier flush of a session.
    fn operation(
        &self,
        name: &'static str,
        attributes: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        let Some((tracer, parent)) = self.operation_parent() else {
            return Box::new(NotRecorded);
        };
        Box::new(Operation::open(&tracer, &parent, name, attributes))
    }

    /// Starts `trace-flush` when the command span is open and recording, and has no session yet.
    fn session_started(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let State::Open {
            span,
            outbox,
            kept,
            session,
            ..
        } = &mut *state
            && span.is_recording()
            && session.is_none()
        {
            *session = Session::start(Weak::clone(outbox), Arc::clone(kept));
        }
    }

    /// Opens a span with no parent, a link to the command span, and `winter.workspace.command` set to the command span's
    /// name, when that span is open and recording. It is sampled as the command span was: the sampler follows a
    /// parent, and a root has none.
    fn root(&self, name: &'static str) -> Option<Box<dyn RootSpan + '_>> {
        let (tracer, link, command) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let State::Open {
                provider,
                span,
                name,
                ..
            } = &*state
            else {
                return None;
            };
            if !span.is_recording() {
                return None;
            }
            (
                provider.tracer(SCOPE),
                Link::with_context(span.span_context().clone()),
                name.clone(),
            )
        };
        let span = tracer
            .span_builder(name)
            .with_kind(SpanKind::Internal)
            .with_links(vec![link])
            .with_attributes([KeyValue::new(COMMAND_ATTRIBUTE, command)])
            .start_with_context(&tracer, &Context::new());
        let context = Context::new().with_remote_span_context(span.span_context().clone());
        Some(Box::new(Root {
            operation: Operation { span },
            under: Under { tracer, context },
        }))
    }

    /// The context of the command span as [`injected`] gives it, when that span is open and recording.
    fn child_context(&self) -> Option<(String, Option<String>)> {
        let (_, context) = self.operation_parent()?;
        injected(&context)
    }

    /// Builds the exporter and the provider and opens the command span, when tracing is on. A tracer that is
    /// unavailable keeps `log` for its record, and so does one whose exporter cannot be built, or whose
    /// building panics: the panic is caught here and leaves tracing unavailable, with its message as the cause.
    fn command_started(&self, command_path: &[String], log: TraceLog) {
        let state = std::mem::replace(
            &mut *self.state.lock().unwrap_or_else(PoisonError::into_inner),
            State::Idle,
        );
        let next = match state {
            State::Waiting { config, build } => {
                // A panic of the tracing stack while it is built is caught here, so that it ends neither the
                // command nor the invocation: tracing is unavailable instead. The panic hook has kept it from
                // stderr, because the boundary armed this thread for the run.
                let built = panic::catch_unwind(AssertUnwindSafe(|| {
                    build(&config).map(|exporter| open(exporter, &config, command_path, log))
                }));
                match built {
                    Ok(Ok(opened)) => opened,
                    Ok(Err(cause)) => State::Unavailable {
                        cause,
                        log: Some(log),
                    },
                    Err(payload) => State::Unavailable {
                        cause: format!(
                            "the tracing stack panicked: {}",
                            crate::payload_text(payload.as_ref())
                        ),
                        log: Some(log),
                    },
                }
            }
            State::Unavailable { cause, .. } => State::Unavailable {
                cause,
                log: Some(log),
            },
            other => other,
        };
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }
}

impl<E: SpanExporter + 'static> Tracer<E> {
    /// The tracer and the context an operation span starts under, which is that of the command span, when
    /// that span is open and recording.
    fn operation_parent(&self) -> Option<(SdkTracer, Context)> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let State::Open { provider, span, .. } = &*state else {
            return None;
        };
        if !span.is_recording() {
            return None;
        }
        let context = Context::new().with_remote_span_context(span.span_context().clone());
        Some((provider.tracer(SCOPE), context))
    }
}

/// The operation span of a tracer whose command span is not open or not recording.
struct NotRecorded;

impl OperationSpan for NotRecorded {
    fn failed(&mut self, _: &'static str) {}
}

/// An operation span of the binary's tracer: a child of the command span or of a root, ended when it drops.
/// The span reaches the exporter, which holds it until the command span's export, or until the next flush of a
/// session.
struct Operation {
    span: Span,
}

impl Operation {
    /// Opens the span `name` under the span of `parent`.
    fn open(
        tracer: &SdkTracer,
        parent: &Context,
        name: &'static str,
        attributes: &[(&'static str, &str)],
    ) -> Self {
        let span = tracer
            .span_builder(name)
            .with_kind(SpanKind::Internal)
            .with_attributes(
                attributes
                    .iter()
                    .map(|(key, value)| KeyValue::new(*key, (*value).to_owned())),
            )
            .start_with_context(tracer, parent);
        Self { span }
    }
}

/// A root span of the binary's tracer, and the tracer its work runs under.
struct Root {
    operation: Operation,
    under: Under,
}

impl OperationSpan for Root {
    fn failed(&mut self, error_type: &'static str) {
        self.operation.failed(error_type);
    }

    fn set_attribute(&mut self, key: &'static str, value: &str) {
        self.operation.set_attribute(key, value);
    }

    fn child_context(&self) -> Option<(String, Option<String>)> {
        self.operation.child_context()
    }
}

impl RootSpan for Root {
    fn tracer(&self) -> &dyn CommandTracer {
        &self.under
    }
}

/// The tracer under a root: an operation is a child of the root, and a child process continues the root's
/// trace.
struct Under {
    tracer: SdkTracer,
    /// The context of the root.
    context: Context,
}

impl CommandTracer for Under {
    /// A root is opened once a command runs, so none is announced here.
    fn command_started(&self, _: &[String], _: TraceLog) {}

    fn operation(
        &self,
        name: &'static str,
        attributes: &[(&'static str, &str)],
    ) -> Box<dyn OperationSpan + '_> {
        Box::new(Operation::open(
            &self.tracer,
            &self.context,
            name,
            attributes,
        ))
    }

    fn child_context(&self) -> Option<(String, Option<String>)> {
        injected(&self.context)
    }
}

impl OperationSpan for Operation {
    fn failed(&mut self, error_type: &'static str) {
        self.span
            .set_attribute(KeyValue::new(ERROR_TYPE_ATTRIBUTE, error_type));
        self.span.set_status(Status::error(""));
    }

    fn set_attribute(&mut self, key: &'static str, value: &str) {
        self.span
            .set_attribute(KeyValue::new(key, value.to_owned()));
    }

    /// The context of this operation span as [`injected`] gives it. It is recording: it is a child of a
    /// recording command span or of a root of one, under a sampler that follows its parent.
    fn child_context(&self) -> Option<(String, Option<String>)> {
        injected(&Context::new().with_remote_span_context(self.span.span_context().clone()))
    }
}

/// Builds the provider over `exporter` and opens the command span of `command_path`.
///
/// The sampler, the span limits, and the resource are each given, so the SDK reads no variable for any of them:
/// the resource starts from the empty one and holds exactly what `config` lists.
fn open<E: SpanExporter + 'static>(
    exporter: E,
    config: &TraceConfig,
    command_path: &[String],
    log: TraceLog,
) -> State<E> {
    let kept = Kept::default();
    let command = Arc::new(Mutex::new(None));
    let resource = Resource::builder_empty()
        .with_attributes(
            config
                .resource
                .iter()
                .map(|(key, value)| KeyValue::new(key.clone(), value.clone())),
        )
        .build();
    let outbox = Arc::new(Outbox {
        exporter: Mutex::new(Some(Arc::new(exporter))),
        held: Mutex::default(),
    });
    let held_in = Arc::downgrade(&outbox);
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(Keeping {
            outbox,
            kept: Arc::clone(&kept),
            command: Arc::clone(&command),
        })
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
        .with_span_limits(SpanLimits {
            max_attributes_per_span: SPAN_LIMIT,
            max_events_per_span: SPAN_LIMIT,
            max_links_per_span: SPAN_LIMIT,
            ..SpanLimits::default()
        })
        .with_resource(resource)
        .build();

    let name = span_name(command_path);
    let tracer = provider.tracer(SCOPE);
    let mut builder = tracer
        .span_builder(name.clone())
        .with_kind(SpanKind::Internal)
        .with_attributes([KeyValue::new(COMMAND_ATTRIBUTE, name.clone())]);
    if let Some(launched) = config.launch_time_unix_nano {
        builder = builder.with_start_time(SystemTime::UNIX_EPOCH + Duration::from_nanos(launched));
    }
    let span = builder.start_with_context(&tracer, &parent(config.traceparent.as_deref()));
    *command.lock().unwrap_or_else(PoisonError::into_inner) = Some(span.span_context().span_id());
    State::Open {
        provider,
        span: Box::new(span),
        name,
        log,
        kept,
        outbox: held_in,
        skipped_headers: config.skipped_headers.clone(),
        session: None,
    }
}

/// The context the span starts under: what the W3C trace-context propagator reads from `traceparent`, given as
/// the one entry of its carrier. No value, and a value the propagator does not accept, give a context without a
/// parent.
fn parent(traceparent: Option<&str>) -> Context {
    let Some(traceparent) = traceparent else {
        return Context::new();
    };
    let carrier = HashMap::from([("traceparent".to_owned(), traceparent.to_owned())]);
    TraceContextPropagator::new().extract_with_context(&Context::new(), &carrier)
}

/// The `traceparent` and `tracestate` the W3C trace-context propagator injects for the span of `context`. An
/// empty `tracestate`, which the propagator writes for a span without one, is `None`.
fn injected(context: &Context) -> Option<(String, Option<String>)> {
    let mut carrier = HashMap::<String, String>::new();
    TraceContextPropagator::new().inject_context(context, &mut carrier);
    let traceparent = carrier.remove("traceparent")?;
    let tracestate = carrier
        .remove("tracestate")
        .filter(|state| !state.is_empty());
    Some((traceparent, tracestate))
}

/// Builds the OTLP exporter of `config`: HTTP with protobuf, the configured headers, the export timeout, and
/// no retry. The error is the text of what the exporter crate refused.
///
/// The exporter percent-decodes each header value it is handed, and `config` holds the values decoded already,
/// so each `%` is handed as `%25` and the exporter holds the value of `config`. The headers of `config` hold no
/// `content-type` and no value that is not legal in an HTTP header, so the exporter is handed nothing that
/// takes the place of its protobuf content type and nothing it leaves out for its value.
///
/// The exporter keeps its own `User-Agent` under that spelling in a map keyed by text, beside the headers it is
/// handed, and sends one of two keys that differ in case alone, whichever its map yields last. A configured
/// `user-agent` is therefore handed under the exporter's spelling, so that it always replaces the default.
fn otlp_exporter(config: &TraceConfig) -> Result<opentelemetry_otlp::SpanExporter, String> {
    let headers: HashMap<String, String> = config
        .headers
        .iter()
        .map(|(name, value)| (exporter_key(name), value.replace('%', "%25")))
        .collect();
    opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(config.endpoint.clone())
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(EXPORT_TIMEOUT)
        .with_headers(headers)
        .with_retry_policy(RetryPolicy::disabled())
        .build()
        .map_err(|error| error.to_string())
}

/// The key the exporter is handed the header `name` under: its own spelling of `User-Agent` for that header,
/// whatever the case of `name`, and `name` itself for any other.
fn exporter_key(name: &str) -> String {
    if name.eq_ignore_ascii_case(EXPORTER_USER_AGENT) {
        EXPORTER_USER_AGENT.to_owned()
    } else {
        name.to_owned()
    }
}

/// The exporter of a provider and the spans it has not been handed yet.
#[derive(Debug)]
struct Outbox<E> {
    /// `None` while `trace-flush` has it.
    exporter: Mutex<Option<Arc<E>>>,
    /// The ended spans not yet exported: the session's queue, once there is one.
    held: Mutex<Vec<SpanData>>,
}

/// The exporter the provider is given: it keeps what the exporter of its outbox answers to the command span's
/// export, for the export thread to read once the span has ended: the processor that calls it reports that
/// answer to no one.
///
/// It holds the other ended spans until the command span's export, and sends them in it: an invocation without a
/// session makes one export. While `trace-flush` has the exporter it only queues.
#[derive(Debug)]
struct Keeping<E> {
    outbox: Arc<Outbox<E>>,
    kept: Kept,
    /// The id of the command span, once it is started.
    command: Arc<Mutex<Option<SpanId>>>,
}

impl<E> Keeping<E> {
    fn exporter(&self) -> Option<Arc<E>> {
        self.outbox
            .exporter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl<E: SpanExporter> SpanExporter for Keeping<E> {
    fn export(&self, batch: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
        let command = *self.command.lock().unwrap_or_else(PoisonError::into_inner);
        let ends_command = batch
            .iter()
            .any(|span| Some(span.span_context.span_id()) == command);
        let exporter = self.exporter().filter(|_| ends_command);
        let mut held = self
            .outbox
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let export = if let Some(exporter) = exporter {
            let mut all = std::mem::take(&mut *held);
            all.extend(batch);
            Some((exporter, all))
        } else {
            held.extend(batch);
            None
        };
        drop(held);
        let kept = Arc::clone(&self.kept);
        async move {
            let Some((exporter, batch)) = export else {
                return Ok(());
            };
            let result = exporter.export(batch).await;
            let answer = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(error.to_string()),
            };
            *kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
            result
        }
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter()
            .map_or(Ok(()), |exporter| exporter.shutdown_with_timeout(timeout))
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter()
            .map_or(Ok(()), |exporter| exporter.force_flush())
    }

    fn set_resource(&mut self, resource: &Resource) {
        let mut exporter = self
            .outbox
            .exporter
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // The provider gives the resource while it is built, when nothing else holds the exporter.
        if let Some(exporter) = exporter.as_mut().and_then(Arc::get_mut) {
            exporter.set_resource(resource);
        }
    }
}

/// Removes from the process environment every variable of `env` whose name starts with `OTEL_EXPORTER_OTLP_`.
///
/// The exporter crate reads those variables from the process environment when it builds an exporter: it lets
/// some stand in where the program set nothing and adds the headers of others to the programmed ones. `env`
/// itself is not changed.
///
/// Two conditions bind every caller, and each call site says how it meets the first:
///
/// - The process has one thread during the call. The function does not check it. `main` calls this once,
///   directly after it took the snapshot `env`, before it starts a thread and before anything it calls has
///   started one, and only when tracing is on.
/// - After the call the process environment is no longer what the process was started with. The environment of
///   a child process is therefore built from the snapshot `env`, which was taken before the removal, and never
///   inherited from the process: an inherited one would lack these variables in every traced invocation.
pub(crate) fn hide_generic_exporter_variables(env: &ProcessEnv) {
    for name in env.names().filter(|name| is_generic_exporter(name)) {
        // SAFETY: changing the process environment is sound while no other thread reads or writes it, which
        // is the first condition this function puts on its caller. `main` meets it: it calls this before it
        // starts a thread and before anything it calls has started one, so the process has one thread here.
        unsafe { std::env::remove_var(name) };
    }
}

/// Whether `name` is a variable the exporter crate reads for itself.
fn is_generic_exporter(name: &OsStr) -> bool {
    name.as_bytes().starts_with(GENERIC_EXPORTER_PREFIX)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender};
    use std::thread::ThreadId;

    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
    use opentelemetry_sdk::error::OTelSdkError;
    use winter_workspace_core::{
        ENV_ATTRIBUTE, EXIT_CODE_ATTRIBUTE, Homes, Identity, Interrupts, Invocation,
        REPO_ATTRIBUTE, run, settings,
    };
    use winter_workspace_test_support::{Answer, Collector, Exit, Observation, TempTree, invoke};

    use super::*;
    use crate::interrupt;

    /// What the exporter of a test was handed, shared with the test that built it.
    #[derive(Debug, Clone, Default)]
    struct Handed {
        spans: Arc<Mutex<Vec<SpanData>>>,
        resource: Arc<Mutex<Option<Resource>>>,
        /// The thread of each call of the export.
        exported_on: Arc<Mutex<Vec<ThreadId>>>,
        /// The thread the exporter was dropped on, once it was.
        dropped_on: Arc<Mutex<Option<ThreadId>>>,
        /// Each call of the export, with the name of its thread and its batch.
        batches: Arc<(Mutex<Vec<Batch>>, Condvar)>,
        /// The name of the thread the exporter was dropped on, once it was.
        dropped_by: Arc<(Mutex<Option<String>>, Condvar)>,
    }

    /// One call of the export.
    #[derive(Debug, Clone)]
    struct Batch {
        thread: String,
        spans: Vec<SpanData>,
    }

    impl Batch {
        /// The names of the spans, sorted.
        fn names(&self) -> Vec<&str> {
            let mut names: Vec<_> = self.spans.iter().map(|span| &*span.name).collect();
            names.sort_unstable();
            names
        }
    }

    fn thread_name() -> String {
        thread::current().name().unwrap_or_default().to_owned()
    }

    /// The longest a test waits for what `trace-flush` does after one interval.
    const FLUSHED: Duration = Duration::from_secs(8);

    impl Handed {
        fn spans(&self) -> Vec<SpanData> {
            self.spans.lock().expect("the spans").clone()
        }

        /// The one span the exporter was handed.
        fn span(&self) -> SpanData {
            let spans = self.spans();
            assert_eq!(spans.len(), 1, "{spans:?}");
            spans.into_iter().next().expect("one span")
        }

        /// The resource the exporter was given, as pairs sorted by key.
        fn resource(&self) -> Vec<(String, String)> {
            let resource = self.resource.lock().expect("the resource");
            let mut pairs: Vec<_> = resource
                .as_ref()
                .expect("a resource")
                .iter()
                .map(|(key, value)| (key.as_str().to_owned(), value.as_str().into_owned()))
                .collect();
            pairs.sort();
            pairs
        }

        /// The one thread the export was called on.
        fn exported_on(&self) -> ThreadId {
            let threads = self.exported_on.lock().expect("the threads");
            assert_eq!(threads.len(), 1, "{threads:?}");
            threads[0]
        }

        fn dropped_on(&self) -> Option<ThreadId> {
            *self.dropped_on.lock().expect("the thread of the drop")
        }

        fn batches(&self) -> Vec<Batch> {
            self.batches.0.lock().expect("the batches").clone()
        }

        /// Waits up to `limit` for the `count`th call of the export, and answers whether it came.
        fn called(&self, count: usize, limit: Duration) -> bool {
            let (batches, changed) = &*self.batches;
            let (_held, waited) = changed
                .wait_timeout_while(batches.lock().expect("the batches"), limit, |batches| {
                    batches.len() < count
                })
                .expect("the batches");
            !waited.timed_out()
        }

        /// The name of the thread the exporter is dropped on, waiting for the drop.
        fn dropped_by(&self) -> String {
            let (dropped, changed) = &*self.dropped_by;
            let (name, _) = changed
                .wait_timeout_while(
                    dropped.lock().expect("the name of the drop"),
                    FLUSHED,
                    |name| name.is_none(),
                )
                .expect("the name of the drop");
            name.clone().expect("the exporter is dropped")
        }
    }

    /// An exporter that opens no socket: it records what it is handed and on which thread, and then does what
    /// `then` says.
    #[derive(Debug)]
    struct Recorder {
        handed: Handed,
        then: Then,
    }

    /// What an export of a [`Recorder`] does once it has recorded what it was handed.
    #[derive(Debug)]
    enum Then {
        Succeeds,
        Fails,
        Panics,
        Blocks(Blocked),
        /// Fails the first call and succeeds at every later one.
        FailsFirst,
        /// Panics in the first call and succeeds at every later one.
        PanicsFirst,
    }

    /// How long an export that blocks stays inside its export when the test does not release it. A `finish`
    /// that waits for the exporter returns only after it, and its test then fails.
    const UNRELEASED: Duration = Duration::from_secs(30);

    /// The exporter's side of an export that does not return before the test releases it.
    #[derive(Debug)]
    struct Blocked {
        /// Told once the export is entered.
        entered: Mutex<Sender<()>>,
        /// Answers once the test releases the export.
        released: Mutex<Receiver<()>>,
        /// Set when the export is left.
        left: Arc<AtomicBool>,
    }

    /// The test's side of the same export.
    struct Blocking {
        entered: Receiver<()>,
        release: Sender<()>,
        left: Arc<AtomicBool>,
    }

    impl SpanExporter for Recorder {
        fn export(&self, batch: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
            let handed = batch.clone();
            self.handed.spans.lock().expect("the spans").extend(batch);
            self.handed
                .exported_on
                .lock()
                .expect("the threads")
                .push(thread::current().id());
            let (batches, changed) = &*self.handed.batches;
            let calls = {
                let mut batches = batches.lock().expect("the batches");
                batches.push(Batch {
                    thread: thread_name(),
                    spans: handed,
                });
                batches.len()
            };
            changed.notify_all();
            let away = || {
                Err(OTelSdkError::InternalFailure(
                    "the collector is away".to_owned(),
                ))
            };
            let answer = match &self.then {
                Then::Succeeds => Ok(()),
                Then::Fails => away(),
                Then::FailsFirst if calls == 1 => away(),
                Then::PanicsFirst if calls == 1 => panic!("the exporter gave up"),
                Then::FailsFirst | Then::PanicsFirst => Ok(()),
                Then::Panics => panic!("the exporter gave up"),
                Then::Blocks(blocked) => {
                    let _ = blocked.entered.lock().expect("the sender").send(());
                    let _ = blocked
                        .released
                        .lock()
                        .expect("the receiver")
                        .recv_timeout(UNRELEASED);
                    blocked.left.store(true, Ordering::SeqCst);
                    Ok(())
                }
            };
            std::future::ready(answer)
        }

        fn set_resource(&mut self, resource: &Resource) {
            *self.handed.resource.lock().expect("the resource") = Some(resource.clone());
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            *self
                .handed
                .dropped_on
                .lock()
                .expect("the thread of the drop") = Some(thread::current().id());
            let (dropped, changed) = &*self.handed.dropped_by;
            *dropped.lock().expect("the name of the drop") = Some(thread_name());
            changed.notify_all();
        }
    }

    /// A tracer over an exporter of the test's own, with what that exporter is handed and how often its
    /// builder was called.
    struct Probe {
        tracer: Tracer<Recorder>,
        handed: Handed,
        built: Arc<AtomicUsize>,
    }

    enum Exporter {
        Records,
        Fails,
        Panics,
        Blocks(Blocked),
        FailsFirst,
        PanicsFirst,
        CannotBeBuilt,
        BuildPanics,
    }

    fn probe(settings: TraceSettings, exporter: Exporter) -> Probe {
        let handed = Handed::default();
        let built = Arc::new(AtomicUsize::new(0));
        let build: Build<Recorder> = {
            let handed = handed.clone();
            let built = Arc::clone(&built);
            Box::new(move |_| {
                built.fetch_add(1, Ordering::SeqCst);
                let then = match exporter {
                    Exporter::Records => Then::Succeeds,
                    Exporter::Fails => Then::Fails,
                    Exporter::Panics => Then::Panics,
                    Exporter::Blocks(blocked) => Then::Blocks(blocked),
                    Exporter::FailsFirst => Then::FailsFirst,
                    Exporter::PanicsFirst => Then::PanicsFirst,
                    Exporter::CannotBeBuilt => {
                        return Err("the endpoint is no address".to_owned());
                    }
                    Exporter::BuildPanics => panic!("the client could not start"),
                };
                Ok(Recorder { handed, then })
            })
        };
        Probe {
            tracer: Tracer::with_exporter(settings, build),
            handed,
            built,
        }
    }

    /// The two sides of an export that does not return before the test releases it.
    fn blocking() -> (Blocked, Blocking) {
        let (entered, was_entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let left = Arc::new(AtomicBool::new(false));
        (
            Blocked {
                entered: Mutex::new(entered),
                released: Mutex::new(released),
                left: Arc::clone(&left),
            },
            Blocking {
                entered: was_entered,
                release,
                left,
            },
        )
    }

    fn on() -> TraceConfig {
        TraceConfig {
            endpoint: "http://collector.invalid:4318/v1/traces".to_owned(),
            headers: Vec::new(),
            skipped_headers: Vec::new(),
            resource: vec![
                ("service.name".to_owned(), "winter-workspace".to_owned()),
                ("deployment".to_owned(), "test".to_owned()),
            ],
            traceparent: None,
            launch_time_unix_nano: None,
        }
    }

    /// How an invocation asks for its log records.
    #[derive(Clone, Copy, Debug)]
    enum Logging {
        /// No switch: warnings and above, unswitched.
        Unswitched,
        /// `-v`: every record, switched.
        Debug,
        /// `WINTER_LOG_LEVEL=ERROR`: errors and above, switched.
        Error,
    }

    /// Runs the library over `args` with in-memory handles and `tracer` as its tracer, which is how a tracer is
    /// told a command with the log of an invocation.
    fn run_library(tracer: &dyn CommandTracer, logging: Logging, args: &[&str]) {
        let mut stdin: &[u8] = &[];
        let interrupts = Interrupts::new();
        let verbose: &[&str] = match logging {
            Logging::Debug => &["-v"],
            Logging::Unswitched | Logging::Error => &[],
        };
        let env = match logging {
            Logging::Error => vec![(OsString::from("WINTER_LOG_LEVEL"), OsString::from("ERROR"))],
            Logging::Unswitched | Logging::Debug => Vec::new(),
        };
        run(Invocation {
            args: verbose.iter().chain(args).map(OsString::from).collect(),
            cwd: Ok(PathBuf::from("/")),
            env: ProcessEnv::from_vars(env),
            identity: Identity {
                program: "winter-workspace",
                version: "0.1.0",
            },
            executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
            stdin: &mut stdin,
            inherit_stdin: false,
            stdout: &mut Vec::new(),
            stderr: &mut Vec::new(),
            stdout_is_terminal: false,
            stderr_is_terminal: false,
            has_controlling_terminal: false,
            interrupts: &interrupts,
            tracer,
            http: &crate::RefusingHttp,
            terminal: &crate::NoTerminal,
            panics: &crate::PanicHold,
            local_offset: time::UtcOffset::UTC,
            homes: Homes {
                own: None,
                user: |_| None,
            },
        });
    }

    /// Announces the command `env index` to `tracer`: a usage error of that command, which reads no file.
    fn announce(tracer: &dyn CommandTracer, logging: Logging) {
        run_library(tracer, logging, &["env", "index", "--bogus"]);
    }

    /// What `finish` writes to a stderr of the test's own.
    fn finished<E: SpanExporter + 'static>(
        tracer: &Tracer<E>,
        error_type: Option<&'static str>,
    ) -> String {
        let mut stderr = Vec::new();
        tracer.finish(error_type, &mut stderr);
        String::from_utf8(stderr).expect("UTF-8 on stderr")
    }

    fn attributes(span: &SpanData) -> Vec<(String, String)> {
        span.attributes
            .iter()
            .map(|pair| {
                (
                    pair.key.as_str().to_owned(),
                    pair.value.as_str().into_owned(),
                )
            })
            .collect()
    }

    fn pairs(literal: &[(&str, &str)]) -> Vec<(String, String)> {
        literal
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn command_attributes_are_owned_without_changing_children_or_exporting_early() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        probe.tracer.set_command_attribute("before", "ignored");
        assert_eq!(probe.built.load(Ordering::SeqCst), 0);
        announce(&probe.tracer, Logging::Debug);
        let tracer: &dyn CommandTracer = &probe.tracer;
        tracer.set_command_attribute(ENV_ATTRIBUTE, &String::from("feature"));
        {
            let _child = tracer.operation("operation", &[]);
            tracer.set_command_attribute("winter.scope", &String::from("project"));
        }
        assert!(probe.handed.spans().is_empty());
        assert_eq!(finished(&probe.tracer, None), "");
        tracer.set_command_attribute("after", "ignored");
        assert_eq!(finished(&probe.tracer, None), "");

        let spans = probe.handed.spans();
        assert_eq!(spans.len(), 2);
        let command = spans
            .iter()
            .find(|span| span.name == "winter env index")
            .expect("command");
        assert_eq!(
            attributes(command),
            pairs(&[
                (COMMAND_ATTRIBUTE, "winter env index"),
                (ENV_ATTRIBUTE, "feature"),
                ("winter.scope", "project")
            ])
        );
        let child = spans
            .iter()
            .find(|span| span.name == "operation")
            .expect("child");
        assert!(attributes(child).is_empty());
        assert_eq!(child.parent_span_id, command.span_context.span_id());
        probe.handed.exported_on();
        assert_eq!(probe.built.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn command_attributes_are_inert_without_a_recording_command() {
        let unsampled = TraceConfig {
            traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".to_owned()),
            ..on()
        };
        for (settings, exporter, builds) in [
            (TraceSettings::Off, Exporter::Records, 0),
            (
                TraceSettings::Unavailable("unavailable".to_owned()),
                Exporter::Records,
                0,
            ),
            (TraceSettings::On(on()), Exporter::CannotBeBuilt, 1),
            (TraceSettings::On(unsampled), Exporter::Records, 1),
        ] {
            let probe = probe(settings, exporter);
            probe.tracer.set_command_attribute(ENV_ATTRIBUTE, "before");
            assert_eq!(probe.built.load(Ordering::SeqCst), 0);
            announce(&probe.tracer, Logging::Unswitched);
            probe.tracer.set_command_attribute(ENV_ATTRIBUTE, "during");
            assert_eq!(finished(&probe.tracer, None), "");
            probe.tracer.set_command_attribute(ENV_ATTRIBUTE, "after");
            assert_eq!(probe.built.load(Ordering::SeqCst), builds);
            assert!(probe.handed.spans().is_empty());
        }
    }

    #[test]
    fn scoped_workers_open_children_of_the_command_and_export_once_after_they_join() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        announce(&probe.tracer, Logging::Debug);
        let tracer: &dyn CommandTracer = &probe.tracer;
        let together = std::sync::Barrier::new(2);

        thread::scope(|scope| {
            for operation in ["first", "second"] {
                let together = &together;
                scope.spawn(move || {
                    let mut span = tracer.operation(operation, &[(REPO_ATTRIBUTE, operation)]);
                    // Both handles stay open at once: neither owns the tracer's state lock.
                    together.wait();
                    if operation == "second" {
                        span.failed("Git");
                    }
                });
            }
        });

        assert!(probe.handed.spans().is_empty(), "workers do not export");
        assert_eq!(finished(&probe.tracer, None), "");
        let spans = probe.handed.spans();
        assert_eq!(spans.len(), 3);
        let command = spans
            .iter()
            .find(|span| span.name == "winter env index")
            .expect("the command span");
        for name in ["first", "second"] {
            let child = spans
                .iter()
                .find(|span| span.name == name)
                .expect("a worker span");
            assert_eq!(child.parent_span_id, command.span_context.span_id());
            assert_eq!(
                child.span_context.trace_id(),
                command.span_context.trace_id()
            );
            assert!(attributes(child).contains(&(REPO_ATTRIBUTE.to_owned(), name.to_owned())));
            assert_eq!(
                child.status,
                if name == "second" {
                    Status::error("")
                } else {
                    Status::Unset
                }
            );
        }
        assert_ne!(probe.handed.exported_on(), thread::current().id());
        assert_eq!(finished(&probe.tracer, None), "");
    }

    #[test]
    fn with_tracing_off_the_builder_is_never_called_and_finish_writes_nothing() {
        for announced in [false, true] {
            let probe = probe(TraceSettings::Off, Exporter::Records);
            if announced {
                announce(&probe.tracer, Logging::Debug);
            }

            assert_eq!(finished(&probe.tracer, Some("Usage")), "", "{announced}");
            assert_eq!(probe.built.load(Ordering::SeqCst), 0, "{announced}");
            assert_eq!(probe.handed.spans(), [], "{announced}");
        }
    }

    #[test]
    fn with_tracing_on_and_no_command_announced_the_builder_is_never_called() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);

        run_library(&probe.tracer, Logging::Debug, &["--version"]);

        assert_eq!(finished(&probe.tracer, None), "");
        assert_eq!(probe.built.load(Ordering::SeqCst), 0);
        assert_eq!(probe.handed.spans(), []);
    }

    #[test]
    fn an_announced_command_is_exported_as_one_internal_span_named_for_it_under_the_resource_of_the_settings()
     {
        let began = SystemTime::now();
        let probe = probe(TraceSettings::On(on()), Exporter::Records);

        announce(&probe.tracer, Logging::Debug);
        assert_eq!(
            probe.handed.spans(),
            [],
            "nothing is exported before the end"
        );
        let written = finished(&probe.tracer, None);

        assert_eq!(written, "");
        assert_eq!(probe.built.load(Ordering::SeqCst), 1);
        let span = probe.handed.span();
        assert_eq!(span.name, "winter env index");
        assert_eq!(span.span_kind, SpanKind::Internal);
        assert_eq!(
            attributes(&span),
            pairs(&[(COMMAND_ATTRIBUTE, "winter env index")])
        );
        assert_eq!(span.status, Status::Unset);
        assert_eq!(span.parent_span_id, SpanId::INVALID);
        assert!(span.start_time >= began, "{:?}", span.start_time);
        assert!(span.end_time >= span.start_time, "{:?}", span.end_time);
        assert_eq!(span.events.len(), 0);
        assert_eq!(span.links.len(), 0);
        assert_eq!(
            probe.handed.resource(),
            pairs(&[("deployment", "test"), ("service.name", "winter-workspace")])
        );
    }

    #[test]
    fn the_span_is_named_for_the_command_path_that_was_announced() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);

        run_library(&probe.tracer, Logging::Unswitched, &["env", "--help"]);
        finished(&probe.tracer, None);

        let span = probe.handed.span();
        assert_eq!(span.name, "winter env");
        assert_eq!(
            attributes(&span),
            pairs(&[(COMMAND_ATTRIBUTE, "winter env")])
        );
    }

    #[test]
    fn a_launch_time_is_the_start_of_the_span() {
        let launched = 1_700_000_000_123_456_789;
        let probe = probe(
            TraceSettings::On(TraceConfig {
                launch_time_unix_nano: Some(launched),
                ..on()
            }),
            Exporter::Records,
        );

        announce(&probe.tracer, Logging::Unswitched);
        finished(&probe.tracer, None);

        assert_eq!(
            probe.handed.span().start_time,
            SystemTime::UNIX_EPOCH + Duration::from_nanos(launched)
        );
    }

    #[test]
    fn an_error_type_adds_its_attribute_and_an_error_status_with_an_empty_message() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);

        announce(&probe.tracer, Logging::Debug);
        let written = finished(&probe.tracer, Some("Usage"));

        assert_eq!(written, "");
        let span = probe.handed.span();
        assert_eq!(
            attributes(&span),
            pairs(&[
                (COMMAND_ATTRIBUTE, "winter env index"),
                ("error.type", "Usage")
            ])
        );
        assert_eq!(span.status, Status::error(""));
    }

    #[test]
    fn a_sampled_traceparent_gives_the_span_its_trace_and_its_parent() {
        let probe = probe(
            TraceSettings::On(TraceConfig {
                traceparent: Some(
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned(),
                ),
                ..on()
            }),
            Exporter::Records,
        );

        announce(&probe.tracer, Logging::Unswitched);
        finished(&probe.tracer, None);

        let span = probe.handed.span();
        assert_eq!(
            span.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(span.parent_span_id.to_string(), "b7ad6b7169203331");
        assert_ne!(span.span_context.span_id(), span.parent_span_id);
    }

    #[test]
    fn an_invalid_traceparent_gives_the_root_span_of_a_new_trace() {
        for invalid in [
            "not a traceparent",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
        ] {
            let probe = probe(
                TraceSettings::On(TraceConfig {
                    traceparent: Some(invalid.to_owned()),
                    ..on()
                }),
                Exporter::Records,
            );

            announce(&probe.tracer, Logging::Unswitched);
            finished(&probe.tracer, None);

            let span = probe.handed.span();
            assert_eq!(span.parent_span_id, SpanId::INVALID, "{invalid}");
            assert_ne!(span.span_context.trace_id(), TraceId::INVALID, "{invalid}");
            assert_ne!(
                span.span_context.trace_id().to_string(),
                "0af7651916cd43dd8448eb211c80319c",
                "{invalid}"
            );
        }
    }

    #[test]
    fn an_unsampled_traceparent_exports_nothing_and_finish_writes_nothing() {
        let probe = probe(
            TraceSettings::On(TraceConfig {
                traceparent: Some(
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".to_owned(),
                ),
                ..on()
            }),
            Exporter::Fails,
        );

        announce(&probe.tracer, Logging::Debug);
        let written = finished(&probe.tracer, Some("Usage"));

        assert_eq!(written, "");
        assert_eq!(probe.built.load(Ordering::SeqCst), 1);
        assert_eq!(probe.handed.spans(), []);
    }

    #[test]
    fn a_child_context_names_the_recording_command_span() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        assert_eq!(probe.tracer.child_context(), None);

        announce(&probe.tracer, Logging::Unswitched);
        let context = probe.tracer.child_context();
        finished(&probe.tracer, None);

        let span = probe.handed.span().span_context;
        assert_eq!(
            context,
            Some((
                format!("00-{}-{}-01", span.trace_id(), span.span_id()),
                None
            ))
        );
        assert_eq!(probe.tracer.child_context(), None);
    }

    #[test]
    fn an_operation_span_answers_its_own_child_context_and_takes_an_attribute_after_it_opened() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        announce(&probe.tracer, Logging::Unswitched);
        let tracer: &dyn CommandTracer = &probe.tracer;
        let context = {
            let mut span = tracer.operation("operation", &[(REPO_ATTRIBUTE, "api")]);
            span.set_attribute(EXIT_CODE_ATTRIBUTE, &String::from("2"));
            span.child_context()
        };
        finished(&probe.tracer, None);

        let spans = probe.handed.spans();
        let find = |name: &str| {
            spans
                .iter()
                .find(|span| span.name == name)
                .expect("a span")
                .clone()
        };
        let command = find("winter env index").span_context;
        let operation = find("operation");
        assert_eq!(
            context,
            Some((
                format!(
                    "00-{}-{}-01",
                    command.trace_id(),
                    operation.span_context.span_id()
                ),
                None
            ))
        );
        assert_eq!(
            attributes(&operation),
            pairs(&[(REPO_ATTRIBUTE, "api"), (EXIT_CODE_ATTRIBUTE, "2")])
        );
    }

    #[test]
    fn the_trace_state_of_a_span_is_injected_beside_its_traceparent() {
        let span = SpanContext::new(
            TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("a trace id"),
            SpanId::from_hex("b7ad6b7169203331").expect("a span id"),
            TraceFlags::SAMPLED,
            false,
            TraceState::from_key_value([("vendor", "value")]).expect("a trace state"),
        );

        assert_eq!(
            injected(&Context::new().with_remote_span_context(span)),
            Some((
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_owned(),
                Some("vendor=value".to_owned())
            ))
        );
    }

    #[test]
    fn a_command_span_that_is_not_recording_or_not_built_gives_no_child_context() {
        let unsampled = TraceConfig {
            traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".to_owned()),
            ..on()
        };
        for settings in [TraceSettings::On(unsampled), TraceSettings::Off] {
            let probe = probe(settings.clone(), Exporter::Records);

            announce(&probe.tracer, Logging::Unswitched);

            assert_eq!(probe.tracer.child_context(), None, "{settings:?}");
        }
    }

    #[test]
    fn an_export_that_fails_is_one_record_under_a_switched_log_and_nothing_otherwise() {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (
                Logging::Debug,
                "ERROR trace: the command span was not exported: \
                 Operation failed: the collector is away\n",
            ),
            (
                Logging::Error,
                "ERROR trace: the command span was not exported: \
                 Operation failed: the collector is away\n",
            ),
        ] {
            let probe = probe(TraceSettings::On(on()), Exporter::Fails);

            announce(&probe.tracer, logging);
            let written = finished(&probe.tracer, None);

            assert_eq!(written, record, "{logging:?}");
            assert_eq!(probe.handed.spans().len(), 1, "{logging:?}");
        }
    }

    /// Settings that turn tracing on and name two configured headers the export goes out without.
    fn with_skipped_headers() -> TraceConfig {
        TraceConfig {
            skipped_headers: vec!["x-bad".to_owned(), "x-c".to_owned()],
            ..on()
        }
    }

    const SKIPPED_RECORDS: &str = "\
        DEBUG trace: the header x-bad is not sent: its value is not legal in an HTTP header\n\
        DEBUG trace: the header x-c is not sent: its value is not legal in an HTTP header\n";

    #[test]
    fn each_skipped_header_is_one_debug_record_in_order_before_the_record_of_the_export() {
        let failed = "ERROR trace: the command span was not exported: \
                      Operation failed: the collector is away\n";
        for (exporter, logging, records) in [
            (
                Exporter::Records,
                Logging::Debug,
                SKIPPED_RECORDS.to_owned(),
            ),
            (
                Exporter::Fails,
                Logging::Debug,
                format!("{SKIPPED_RECORDS}{failed}"),
            ),
            (Exporter::Fails, Logging::Unswitched, String::new()),
            (Exporter::Fails, Logging::Error, failed.to_owned()),
        ] {
            let probe = probe(TraceSettings::On(with_skipped_headers()), exporter);

            announce(&probe.tracer, logging);
            let written = finished(&probe.tracer, None);

            assert_eq!(written, records, "{logging:?}");
            assert_eq!(
                probe.handed.spans().len(),
                1,
                "{logging:?}: the span is handed to the exporter all the same"
            );
        }
    }

    #[test]
    fn a_span_the_sampler_did_not_record_still_has_its_skipped_headers_named() {
        let probe = probe(
            TraceSettings::On(TraceConfig {
                traceparent: Some(
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".to_owned(),
                ),
                ..with_skipped_headers()
            }),
            Exporter::Fails,
        );

        announce(&probe.tracer, Logging::Debug);

        assert_eq!(finished(&probe.tracer, None), SKIPPED_RECORDS);
        assert_eq!(probe.handed.spans(), []);
    }

    #[test]
    fn no_skipped_header_is_named_when_no_span_was_opened() {
        // No command is announced.
        let unannounced = probe(TraceSettings::On(with_skipped_headers()), Exporter::Records);
        run_library(&unannounced.tracer, Logging::Debug, &["--version"]);
        assert_eq!(finished(&unannounced.tracer, None), "");

        // The settings are unavailable.
        let unavailable = probe(
            TraceSettings::Unavailable("the value is not UTF-8".to_owned()),
            Exporter::Records,
        );
        announce(&unavailable.tracer, Logging::Debug);
        assert_eq!(
            finished(&unavailable.tracer, None),
            "DEBUG trace: tracing is unavailable: the value is not UTF-8\n"
        );

        // The exporter cannot be built.
        let unbuilt = probe(
            TraceSettings::On(with_skipped_headers()),
            Exporter::CannotBeBuilt,
        );
        announce(&unbuilt.tracer, Logging::Debug);
        assert_eq!(
            finished(&unbuilt.tracer, None),
            "DEBUG trace: tracing is unavailable: the endpoint is no address\n"
        );
    }

    #[test]
    fn the_span_is_exported_and_the_exporter_dropped_on_another_thread_before_finish_returns() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        announce(&probe.tracer, Logging::Debug);

        let written = finished(&probe.tracer, None);
        // Read at once: `finish` is back, and nothing here waits for the other thread.
        let spans = probe.handed.spans();
        let dropped_on = probe.handed.dropped_on();

        assert_eq!(written, "");
        assert_eq!(spans.len(), 1, "{spans:?}");
        let exported_on = probe.handed.exported_on();
        assert_ne!(exported_on, thread::current().id());
        assert_eq!(
            dropped_on,
            Some(exported_on),
            "the exporter ends on the thread that exported"
        );
    }

    #[test]
    fn an_export_that_does_not_return_is_left_behind_and_is_one_record_under_a_switched_log() {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (
                Logging::Debug,
                "ERROR trace: the command span was not exported: \
                 the export exceeded its time of 100 ms\n",
            ),
        ] {
            let (blocked, blocking) = blocking();
            let probe = probe(TraceSettings::On(on()), Exporter::Blocks(blocked));
            announce(&probe.tracer, logging);

            let written = finished(&probe.tracer, None);
            // `finish` is back. The export was entered, before or after that, and is left only once it is
            // released below or after `UNRELEASED`, which a `finish` that waited for it would have sat out.
            blocking
                .entered
                .recv()
                .expect("the export is entered on a thread that `finish` started");
            let left = blocking.left.load(Ordering::SeqCst);

            assert!(
                !left,
                "{logging:?}: `finish` returned only after the export"
            );
            assert_eq!(written, record, "{logging:?}");
            assert_ne!(probe.handed.exported_on(), thread::current().id());
            assert_eq!(
                probe.handed.dropped_on(),
                None,
                "{logging:?}: the exporter is still owned by the thread inside it"
            );
            // The thread is let go, and nothing waits for it.
            let _ = blocking.release.send(());
        }
    }

    #[test]
    fn an_export_that_panics_is_one_record_under_a_switched_log_and_reaches_no_other_hook() {
        crate::tests::install();
        for logging in [Logging::Unswitched, Logging::Debug] {
            let probe = probe(TraceSettings::On(on()), Exporter::Panics);
            announce(&probe.tracer, logging);

            let written = finished(&probe.tracer, None);

            match logging {
                Logging::Debug => {
                    assert!(
                        written.starts_with(
                            "ERROR trace: the command span was not exported: panicked at "
                        ),
                        "{written}"
                    );
                    assert!(written.contains(file!()), "{written}");
                    assert!(written.ends_with(": the exporter gave up\n"), "{written}");
                    assert_eq!(written.lines().count(), 1, "{written}");
                }
                Logging::Unswitched | Logging::Error => assert_eq!(written, ""),
            }
            let exported_on = probe.handed.exported_on();
            assert_ne!(exported_on, thread::current().id());
            assert!(!crate::tests::was_forwarded(exported_on), "{logging:?}");
            assert!(
                crate::slots()
                    .iter()
                    .all(|(armed, _)| *armed != exported_on),
                "{logging:?}: the slot of the export thread is emptied"
            );
            assert_eq!(finished(&probe.tracer, None), "", "{logging:?}");
        }
    }

    /// Announces the command `dashboard` to `tracer`: a usage error of that command, which opens nothing.
    fn announce_dashboard(tracer: &dyn CommandTracer, logging: Logging) {
        run_library(tracer, logging, &["dashboard", "--bogus"]);
    }

    /// A tracer with the command span of `dashboard` open and its session started.
    fn session(exporter: Exporter, logging: Logging) -> Probe {
        let probe = probe(TraceSettings::On(on()), exporter);
        announce_dashboard(&probe.tracer, logging);
        probe.tracer.session_started();
        probe
    }

    /// Opens the root `name` and ends it.
    fn root(probe: &Probe, name: &'static str) {
        drop(probe.tracer.root(name).expect("a root"));
    }

    fn has_session<E: SpanExporter>(tracer: &Tracer<E>) -> bool {
        matches!(
            *tracer.state.lock().expect("the state"),
            State::Open {
                session: Some(_),
                ..
            }
        )
    }

    #[test]
    fn only_a_recording_command_span_has_a_session_and_roots() {
        let unsampled = TraceConfig {
            traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00".to_owned()),
            ..on()
        };
        for (settings, recording) in [
            (TraceSettings::Off, false),
            (TraceSettings::Unavailable("unavailable".to_owned()), false),
            (TraceSettings::On(unsampled), false),
            (TraceSettings::On(on()), true),
        ] {
            let probe = probe(settings.clone(), Exporter::Records);
            announce_dashboard(&probe.tracer, Logging::Unswitched);

            probe.tracer.session_started();

            assert_eq!(has_session(&probe.tracer), recording, "{settings:?}");
            assert_eq!(
                probe.tracer.root("dashboard refresh workspace").is_some(),
                recording,
                "{settings:?}"
            );
            finished(&probe.tracer, None);
        }
    }

    #[test]
    fn a_root_starts_a_trace_linked_to_the_session_span_and_parents_its_own_work() {
        let probe = session(Exporter::Records, Logging::Unswitched);
        let contexts = {
            let root = probe
                .tracer
                .root("dashboard refresh workspace")
                .expect("a root");
            drop(root.tracer().operation("git status", &[]));
            (root.child_context(), root.tracer().child_context())
        };

        finished(&probe.tracer, None);

        let spans = probe.handed.spans();
        let find = |name: &str| {
            spans
                .iter()
                .find(|span| span.name == name)
                .expect("a span")
                .clone()
        };
        let command = find("winter dashboard");
        let root = find("dashboard refresh workspace");
        let operation = find("git status");
        assert_eq!(root.parent_span_id, SpanId::INVALID);
        assert_ne!(
            root.span_context.trace_id(),
            command.span_context.trace_id()
        );
        let links: Vec<_> = root.links.iter().map(|link| &link.span_context).collect();
        assert_eq!(links, [&command.span_context]);
        assert_eq!(
            attributes(&root),
            pairs(&[(COMMAND_ATTRIBUTE, "winter dashboard")])
        );
        assert_eq!(operation.parent_span_id, root.span_context.span_id());
        assert_eq!(
            operation.span_context.trace_id(),
            root.span_context.trace_id()
        );
        let context = Some((
            format!(
                "00-{}-{}-01",
                root.span_context.trace_id(),
                root.span_context.span_id()
            ),
            None,
        ));
        assert_eq!(contexts, (context.clone(), context));
    }

    #[test]
    fn ended_spans_are_sent_in_one_request_on_trace_flush_and_an_empty_queue_sends_none() {
        let probe = probe(TraceSettings::On(on()), Exporter::Records);
        announce_dashboard(&probe.tracer, Logging::Unswitched);
        drop(probe.tracer.operation("before the session", &[]));
        probe.tracer.session_started();

        root(&probe, "first");
        root(&probe, "second");

        assert!(probe.handed.called(1, FLUSHED), "the flush");
        // A whole interval with nothing ended: the one wait of these tests that runs out.
        assert!(
            !probe
                .handed
                .called(2, FLUSH_INTERVAL + Duration::from_millis(500)),
            "{:?}",
            probe.handed.batches()
        );
        let batches = probe.handed.batches();
        assert_eq!(batches[0].thread, FLUSH_THREAD);
        assert_eq!(
            batches[0].names(),
            ["before the session", "first", "second"]
        );
        finished(&probe.tracer, None);
        assert_eq!(probe.handed.batches()[1].names(), ["winter dashboard"]);
    }

    #[test]
    fn a_flush_that_fails_is_never_sent_again_and_writes_nothing() {
        let probe = session(Exporter::FailsFirst, Logging::Debug);

        root(&probe, "lost");
        assert!(probe.handed.called(1, FLUSHED), "the flush that fails");
        root(&probe, "next");
        assert!(probe.handed.called(2, FLUSHED), "the next flush");
        root(&probe, "last");
        let written = finished(&probe.tracer, None);

        assert_eq!(written, "");
        let batches = probe.handed.batches();
        let names: Vec<_> = batches.iter().map(Batch::names).collect();
        assert_eq!(
            names,
            [vec!["lost"], vec!["next"], vec!["last", "winter dashboard"]]
        );
    }

    #[test]
    fn finish_sends_one_last_batch_on_trace_flush_and_the_exporter_drops_there() {
        let probe = session(Exporter::Records, Logging::Debug);
        root(&probe, "unflushed");

        let written = finished(&probe.tracer, None);
        // Read at once: `finish` is back, and nothing here waits for the other thread.
        let batches = probe.handed.batches();
        let dropped_on = probe.handed.dropped_on();

        assert_eq!(written, "");
        assert_eq!(batches.len(), 1, "{batches:?}");
        assert_eq!(batches[0].thread, FLUSH_THREAD);
        assert_eq!(batches[0].names(), ["unflushed", "winter dashboard"]);
        assert_eq!(dropped_on, Some(probe.handed.exported_on()));
        assert_ne!(dropped_on, Some(thread::current().id()));
    }

    #[test]
    fn a_flush_that_does_not_return_leaves_the_last_batch_unsent_as_one_debug_record() {
        let (blocked, blocking) = blocking();
        let probe = session(Exporter::Blocks(blocked), Logging::Debug);
        root(&probe, "in flight");
        blocking
            .entered
            .recv_timeout(FLUSHED)
            .expect("the flush is entered");
        root(&probe, "queued");

        let written = finished(&probe.tracer, None);
        let left = blocking.left.load(Ordering::SeqCst);

        assert!(!left, "`finish` returned only after the export");
        assert_eq!(
            written,
            "DEBUG trace: the session's last spans were not sent: \
             the export exceeded its time of 100 ms\n"
        );
        assert_eq!(probe.handed.dropped_on(), None);
        let _ = blocking.release.send(());
        assert_eq!(probe.handed.dropped_by(), FLUSH_THREAD);
        assert_eq!(
            probe.handed.batches().len(),
            1,
            "the batch dropped at the cap is never sent"
        );
    }

    #[test]
    fn a_last_batch_that_does_not_return_is_left_behind() {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (Logging::Error, ""),
            (
                Logging::Debug,
                "DEBUG trace: the session's last spans were not sent: \
                 the export exceeded its time of 100 ms\n",
            ),
        ] {
            let (blocked, blocking) = blocking();
            let probe = session(Exporter::Blocks(blocked), logging);

            let written = finished(&probe.tracer, None);
            let left = blocking.left.load(Ordering::SeqCst);

            assert!(
                !left,
                "{logging:?}: `finish` returned only after the export"
            );
            assert_eq!(written, record, "{logging:?}");
            let _ = blocking.release.send(());
            assert_eq!(probe.handed.dropped_by(), FLUSH_THREAD, "{logging:?}");
        }
    }

    #[test]
    fn after_a_flush_that_panics_the_last_batch_goes_out_on_trace_export() {
        crate::tests::install();
        let probe = session(Exporter::PanicsFirst, Logging::Debug);
        root(&probe, "lost");
        assert!(probe.handed.called(1, FLUSHED), "the flush that panics");

        let written = finished(&probe.tracer, None);

        assert_eq!(written, "");
        let batches = probe.handed.batches();
        assert_eq!(batches.len(), 2, "{batches:?}");
        assert_eq!(batches[1].thread, EXPORT_THREAD);
        assert_eq!(batches[1].names(), ["winter dashboard"]);
        assert_eq!(probe.handed.dropped_by(), EXPORT_THREAD);
        let flushed_on = probe.handed.exported_on.lock().expect("the threads")[0];
        assert!(!crate::tests::was_forwarded(flushed_on));
        assert!(
            crate::slots().iter().all(|(armed, _)| *armed != flushed_on),
            "the slot of the flush thread is emptied"
        );
    }

    #[test]
    fn a_last_batch_that_panics_is_a_failed_export() {
        crate::tests::install();
        let probe = session(Exporter::Panics, Logging::Debug);

        let written = finished(&probe.tracer, None);

        assert!(
            written.starts_with("ERROR trace: the command span was not exported: panicked at "),
            "{written}"
        );
        assert!(written.ends_with(": the exporter gave up\n"), "{written}");
        assert_eq!(probe.handed.batches()[0].thread, FLUSH_THREAD);
    }

    #[test]
    fn an_exporter_that_cannot_be_built_exports_nothing_and_is_one_debug_record_under_a_switched_log()
     {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (
                Logging::Debug,
                "DEBUG trace: tracing is unavailable: the endpoint is no address\n",
            ),
            (Logging::Error, ""),
        ] {
            let probe = probe(TraceSettings::On(on()), Exporter::CannotBeBuilt);

            announce(&probe.tracer, logging);
            let written = finished(&probe.tracer, Some("Usage"));

            assert_eq!(written, record, "{logging:?}");
            assert_eq!(probe.built.load(Ordering::SeqCst), 1, "{logging:?}");
            assert_eq!(probe.handed.spans(), [], "{logging:?}");
        }
    }

    #[test]
    fn a_builder_that_panics_leaves_tracing_unavailable_and_the_command_running() {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (
                Logging::Debug,
                "DEBUG trace: tracing is unavailable: the tracing stack panicked: \
                 the client could not start\n",
            ),
            (Logging::Error, ""),
        ] {
            let probe = probe(TraceSettings::On(on()), Exporter::BuildPanics);

            // The announcement returns: the panic of the builder does not reach the library.
            announce(&probe.tracer, logging);
            let written = finished(&probe.tracer, Some("Usage"));

            assert_eq!(written, record, "{logging:?}");
            assert_eq!(probe.built.load(Ordering::SeqCst), 1, "{logging:?}");
            assert_eq!(probe.handed.spans(), [], "{logging:?}");
            assert_eq!(finished(&probe.tracer, None), "", "{logging:?}");
        }
    }

    #[test]
    fn settings_that_are_unavailable_build_nothing_and_are_one_debug_record_under_a_switched_log() {
        for (logging, record) in [
            (Logging::Unswitched, ""),
            (
                Logging::Debug,
                "DEBUG trace: tracing is unavailable: the value is not UTF-8\n",
            ),
            (Logging::Error, ""),
        ] {
            let probe = probe(
                TraceSettings::Unavailable("the value is not UTF-8".to_owned()),
                Exporter::Records,
            );

            announce(&probe.tracer, logging);
            let written = finished(&probe.tracer, None);

            assert_eq!(written, record, "{logging:?}");
            assert_eq!(probe.built.load(Ordering::SeqCst), 0, "{logging:?}");
            assert_eq!(probe.handed.spans(), [], "{logging:?}");
        }
    }

    #[test]
    fn a_tracer_that_is_unavailable_writes_nothing_when_no_command_was_announced() {
        for settings in [
            TraceSettings::Unavailable("the value is not UTF-8".to_owned()),
            TraceSettings::On(on()),
        ] {
            let probe = probe(settings, Exporter::CannotBeBuilt);

            run_library(&probe.tracer, Logging::Debug, &["nope"]);

            assert_eq!(finished(&probe.tracer, Some("Usage")), "");
            assert_eq!(probe.built.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_second_finish_does_nothing() {
        let probe = probe(TraceSettings::On(on()), Exporter::Fails);
        announce(&probe.tracer, Logging::Debug);
        assert_ne!(finished(&probe.tracer, None), "");

        assert_eq!(finished(&probe.tracer, None), "");
        assert_eq!(probe.handed.spans().len(), 1);
    }

    #[test]
    fn a_user_agent_header_is_handed_to_the_exporter_under_the_exporters_own_key() {
        for name in ["user-agent", "User-Agent", "USER-AGENT"] {
            assert_eq!(exporter_key(name), "User-Agent", "{name}");
        }
        for name in [
            "x-user-agent",
            "user-agent2",
            "authorization",
            "content-type",
        ] {
            assert_eq!(exporter_key(name), name);
        }
    }

    #[test]
    fn only_a_name_that_starts_with_the_generic_exporter_prefix_is_a_generic_exporter_variable() {
        for name in [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "OTEL_EXPORTER_OTLP_",
        ] {
            assert!(is_generic_exporter(OsStr::new(name)), "{name}");
        }
        for name in [
            "WINTER_OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP",
            "OTEL_SERVICE_NAME",
            "otel_exporter_otlp_endpoint",
        ] {
            assert!(!is_generic_exporter(OsStr::new(name)), "{name}");
        }
    }

    /// Names the fixture a child test process was started to run. A fixture does nothing without its own name
    /// here.
    const FIXTURE_VARIABLE: &str = "WINTER_TEST_FIXTURE";

    /// A test of this module that changes the environment of its own process, so it runs only in a child
    /// process, which runs nothing else: beside the thread of the fixture that process has the thread of the
    /// test harness alone, which waits for the fixture.
    const HIDE_TEST: &str = "trace::tests::fixture_the_generic_exporter_variables_are_hidden";

    /// A test of this module that raises SIGINT on its own process with a span open, which ends the process,
    /// so it runs only in a child process.
    const INTERRUPT_TEST: &str = "trace::tests::fixture_an_interrupt_with_the_command_span_open";

    /// What the hiding fixture writes to stdout once every assertion held.
    const HIDDEN_LINE: &str = "the variables are hidden\n";

    /// What the interrupt fixture writes to stdout once the span is open.
    const READY_LINE: &str = "the command span is open\n";

    /// The variable that names the collector, which turns tracing on.
    const ENDPOINT_VARIABLE: &str = "WINTER_OTEL_EXPORTER_OTLP_ENDPOINT";

    /// The certificate a child that builds the real exporter reads as its whole trust store.
    const TRUST_ROOT: &str = include_str!("../tests/data/trust-root.pem");

    /// Whether this process is the child test process a test started to run the fixture `name`.
    fn started_as_fixture(name: &str) -> bool {
        std::env::var_os(FIXTURE_VARIABLE).is_some_and(|fixture| fixture == name)
    }

    /// Runs `fixture` alone in a child process of this test binary, under the pinned environment of `tree`
    /// with `variables` added, and returns what the child wrote and how it ended.
    fn fixture(tree: &TempTree, fixture: &str, variables: &[(&str, &str)]) -> Observation {
        let this_test_binary = std::env::current_exe().expect("the path of the test executable");
        let mut invocation = tree.invocation(&this_test_binary);
        invocation.args = [fixture, "--exact", "--ignored", "--nocapture"]
            .iter()
            .map(Into::into)
            .collect();
        let parent = tree.root().join("tmp");
        invocation.env.set(
            "WINTER_TEST_TMPDIR",
            parent.to_str().expect("a path inside a tree is text"),
        );
        invocation.env.set(FIXTURE_VARIABLE, fixture);
        for (key, value) in variables {
            invocation.env.set(key, value);
        }
        invoke(invocation).expect("the child test process runs to its end")
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// Writes `line` to the stdout of the process itself, past the capture of the test harness, and flushes.
    fn say(line: &str) {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(line.as_bytes()).expect("a stdout");
        stdout.flush().expect("a stdout");
    }

    #[test]
    #[ignore = "a fixture: it changes its own environment, so it runs only as the child of the test that asserts on it"]
    fn fixture_the_generic_exporter_variables_are_hidden() {
        if !started_as_fixture(HIDE_TEST) {
            return;
        }
        let hidden = ["OTEL_EXPORTER_OTLP_ENDPOINT", "OTEL_EXPORTER_OTLP_HEADERS"];
        for name in hidden {
            assert!(std::env::var_os(name).is_some(), "{name} before");
        }
        let snapshot = ProcessEnv::from_vars(std::env::vars_os());

        // This process has two threads, not the one the removal requires: this one, and the thread of the test
        // harness, which started this fixture alone and does nothing but wait for it, so it neither reads nor
        // writes the environment during the call.
        hide_generic_exporter_variables(&snapshot);

        for name in hidden {
            assert_eq!(std::env::var_os(name), None, "{name}");
            assert!(snapshot.get(name).is_some(), "{name} in the snapshot");
        }
        assert!(
            std::env::var_os("OTEL_SERVICE_NAME").is_some(),
            "another variable stays"
        );
        say(HIDDEN_LINE);
    }

    #[test]
    fn hiding_removes_the_generic_exporter_variables_from_the_process_and_leaves_the_snapshot() {
        let tree = TempTree::new().expect("an isolated tree");

        let observation = fixture(
            &tree,
            HIDE_TEST,
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
                ("OTEL_EXPORTER_OTLP_HEADERS", "x-generic=1"),
                ("OTEL_SERVICE_NAME", "kept"),
            ],
        );

        assert_eq!(observation.exit, Exit::Code(0), "{observation:?}");
        let stdout = text(&observation.stdout);
        assert!(stdout.contains(HIDDEN_LINE), "{observation:?}");
        assert!(
            stdout.contains("test result: ok. 1 passed"),
            "{observation:?}"
        );
    }

    #[test]
    #[ignore = "a fixture: it ends its own process, so it runs only as the child of the test that asserts on it"]
    fn fixture_an_interrupt_with_the_command_span_open() {
        if !started_as_fixture(INTERRUPT_TEST) {
            return;
        }
        // SAFETY: `signal` takes a signal number and a disposition, and the disposition is the constant for
        // the default action, which is no function the kernel would call; it touches no memory of the caller.
        // It gives this process the disposition a launcher starts one with, whatever the test run was started
        // with.
        let before = unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        assert_ne!(before, libc::SIG_ERR, "the disposition of SIGINT is set");
        interrupt::install(&interrupt::INTERRUPTS);
        let env = ProcessEnv::from_vars(std::env::vars_os());
        let TraceSettings::On(config) = settings(&env, u64::MAX) else {
            panic!("the environment of the fixture turns tracing on");
        };
        let tracer = Tracer::new(TraceSettings::On(config));

        announce(&tracer, Logging::Unswitched);

        assert!(
            matches!(*tracer.state.lock().expect("the state"), State::Open { .. }),
            "the command span is open"
        );
        say(READY_LINE);
        // SAFETY: `raise` takes a signal number and touches no memory of the caller. What it runs is the
        // handler installed above, which is async-signal-safe and ends the process.
        let raised = unsafe { libc::raise(libc::SIGINT) };
        assert_eq!(raised, 0, "SIGINT is raised");

        say("the handler returned\n");
        tracer.finish(None, &mut Vec::new());
    }

    #[test]
    fn an_interrupt_with_the_command_span_open_exits_1_and_exports_nothing() {
        let tree = TempTree::new().expect("an isolated tree");
        let trust_root = tree.root().join("tmp").join("trust-root.pem");
        std::fs::write(&trust_root, TRUST_ROOT).expect("the certificate file of the tree");
        let collector = Collector::start(Answer::Ok).expect("a collector");

        let observation = fixture(
            &tree,
            INTERRUPT_TEST,
            &[
                (ENDPOINT_VARIABLE, &collector.endpoint()),
                ("OTEL_SDK_DISABLED", "false"),
                (
                    "SSL_CERT_FILE",
                    trust_root.to_str().expect("a path inside a tree is text"),
                ),
            ],
        );

        assert_eq!(observation.exit, Exit::Code(1), "{observation:?}");
        assert_eq!(text(&observation.stderr), "aborted\n", "{observation:?}");
        let stdout = text(&observation.stdout);
        assert!(stdout.ends_with(READY_LINE), "{observation:?}");
        assert_eq!(collector.requests().len(), 0);
    }
}
