//! The process boundary: the file that names the process streams and snapshots the process environment, and
//! that ends every invocation an interrupt does not, which the handler of `interrupt.rs` ends itself. Outside a
//! test module no other file of the binary names a stream, and one other names the environment: `trace.rs`
//! removes from it the variables this file tells it to hide. Tests of the handler, tracer, and HTTP adapter start
//! guarded fixtures using their own test executable; those fixtures read their pinned environment.
//!
//! `main` snapshots what the process supplies, builds the home directories a leading `~` names, its own from `HOME`
//! (the password database when that is unset) and a named user's from the password database, detects whether the
//! process has a controlling terminal, builds the tracer, and hands all of it to the run; [`conclude`] turns what the
//! run answers, a panic included, into the last bytes on stderr and the exit code, and has the tracer end its span in
//! between. `main` returns that exit code and joins no thread: the tracer's export and a timed-out HTTP client
//! initializer may still be at work then, and end with the process. HTTP permits only one initializer at a time; an
//! abandoned initializer can never send a request.

use std::any::Any;
use std::backtrace::{Backtrace, BacktraceStatus};
use std::env;
use std::ffi::{CStr, CString, OsStr};
use std::fs::OpenOptions;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{SystemTime, UNIX_EPOCH};

use winter_workspace_core::{
    HoldPanics, Homes, Identity, InternalError, Invocation, ProcessEnv, Termination, TraceSettings,
    run, settings,
};

mod http;
mod interrupt;
mod terminal;
mod trace;

// The tracer's in-memory invocations never make HTTP requests.
#[cfg(test)]
struct RefusingHttp;

#[cfg(test)]
impl winter_workspace_core::HttpGet for RefusingHttp {
    fn get(
        &self,
        _: &str,
        _: std::time::Duration,
        _: &winter_workspace_core::Proxies,
    ) -> Result<u16, winter_workspace_core::HttpError> {
        Err(winter_workspace_core::HttpError::Connect(
            "HTTP is not configured".into(),
        ))
    }
}

// The tracer's in-memory invocations open no terminal.
#[cfg(test)]
struct NoTerminal;

#[cfg(test)]
impl winter_workspace_core::OpenTerminal for NoTerminal {
    fn open(
        &self,
    ) -> Result<Box<dyn winter_workspace_core::Terminal + '_>, winter_workspace_core::OpenError>
    {
        Err(winter_workspace_core::OpenError::NoTerminal)
    }
}

/// The directory scratch files are made in: `TMPDIR`, or `/tmp` when it is unset or empty.
fn temp_directory(env: &ProcessEnv) -> PathBuf {
    env.get("TMPDIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

fn main() -> ExitCode {
    interrupt::install(&interrupt::INTERRUPTS);
    install_panic_hook();

    let mut argv = std::env::args_os();
    let program = argv.next().unwrap_or_default();
    let args = argv.collect();
    // The path a launch line names for the log writer; where the system cannot say, the name the process was
    // started as, so no command fails over a path only the tmux launch reads.
    let executable = std::env::current_exe().unwrap_or_else(|_| program.into());
    let cwd = std::env::current_dir();
    let env = ProcessEnv::from_vars(std::env::vars_os());
    let homes = Homes {
        own: std::env::home_dir(),
        user: user_home,
    };
    let stdout_is_terminal = io::stdout().is_terminal();
    let stderr_is_terminal = io::stderr().is_terminal();
    let has_controlling_terminal = has_controlling_terminal();
    let trace_settings = settings(&env, now_unix_nano());
    if matches!(trace_settings, TraceSettings::On(_)) {
        // The process has one thread here, as the removal requires: nothing above starts one, and the
        // interrupt handler, which may run at any instant, reads no variable.
        trace::hide_generic_exporter_variables(&env);
    }
    // The local offset is read here, while the process has one thread: `time` errs once another runs, and the
    // tracer below starts one.
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let tracer = trace::Tracer::new(trace_settings);
    let tty_terminal = terminal::TtyTerminal {
        temp: temp_directory(&env),
    };

    let code = conclude(
        || {
            let mut stdin = io::stdin().lock();
            let mut stdout = io::stdout().lock();
            let mut stderr = io::stderr().lock();
            run(Invocation {
                args,
                cwd,
                env,
                identity: Identity {
                    program: "winter-workspace",
                    version: env!("CARGO_PKG_VERSION"),
                },
                executable,
                stdin: &mut stdin,
                inherit_stdin: true,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal,
                stderr_is_terminal,
                has_controlling_terminal,
                interrupts: &interrupt::INTERRUPTS,
                tracer: &tracer,
                http: &http::Http,
                terminal: &tty_terminal,
                panics: &PanicHold,
                homes,
                local_offset,
            })
        },
        || io::stdout().flush(),
        &mut io::stderr(),
        |error_type, stderr| tracer.finish(error_type, stderr),
    );
    ExitCode::from(code)
}

/// The home directory the password database records for the user `name`, or `None` when the name is unknown, holds
/// a NUL byte, or the lookup fails.
fn user_home(name: &str) -> Option<PathBuf> {
    let name = CString::new(name).ok()?;
    let mut size = 1024;
    loop {
        let mut buffer: Vec<libc::c_char> = vec![0; size];
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `name` is a NUL-terminated string that outlives the call; `entry` is writable storage for one
        // record; `buffer` is owned here and its length is the size passed with it, so the call writes only
        // within it; `found` is a writable pointer. The record's strings point into `buffer`, which lives until
        // the directory is copied out below, and `entry` is read only when `found` points at it.
        let code = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if code == libc::ERANGE && size < 1 << 20 {
            size *= 2;
            continue;
        }
        if code != 0 || found.is_null() {
            return None;
        }
        // SAFETY: a zero result with `found` non-null means the call filled `entry` and `found` points at it;
        // `pw_dir` is null or a NUL-terminated string inside `buffer`, which is still alive.
        let directory = unsafe {
            let entry = entry.assume_init_ref();
            if entry.pw_dir.is_null() {
                return None;
            }
            CStr::from_ptr(entry.pw_dir)
        };
        return Some(PathBuf::from(OsStr::from_bytes(directory.to_bytes())));
    }
}

/// Whether the process has a controlling terminal: `/dev/tty` opens only then. The file is closed at once, and
/// opening it never makes it the controlling terminal.
fn has_controlling_terminal() -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
        .is_ok()
}

/// Runs an invocation to its exit code, and writes its final diagnostic to `stderr`.
///
/// The closures are called one after the other, `run` first and inside an unwind catch:
///
/// 1. A panic of `run` becomes an internal failure that carries what the panic hook stored for this thread.
/// 2. `flush` is the final flush of stdout. When it fails after an ending with exit code 0, the ending becomes
///    what [`Termination::from_write_error`] makes of the error; an ending that already failed stands.
/// 3. The diagnostic of the ending, when it has one, is written to `stderr`, with a newline added when the text
///    lacks one.
/// 4. The backtrace of an internal failure is written after it, when one was captured.
/// 5. `finish` is called with the error type of the ending, which is `None` exactly when the exit code is 0,
///    and with `stderr`, inside an unwind catch of its own: a panic there is dropped and writes nothing.
///
/// A write to `stderr` that fails in step 3 or 4 is ignored, and nothing further of the two is written. Whatever
/// `finish` does, the exit code is the one of the ending.
fn conclude(
    run: impl FnOnce() -> Termination,
    flush: impl FnOnce() -> io::Result<()>,
    stderr: &mut dyn Write,
    finish: impl FnOnce(Option<&'static str>, &mut dyn Write),
) -> u8 {
    let thread = thread::current().id();
    arm(thread);
    let ran = panic::catch_unwind(AssertUnwindSafe(run));
    let stored = disarm(thread);
    let mut termination = ran.unwrap_or_else(|payload| {
        let panicked = stored.unwrap_or_else(|| Panicked {
            message: payload_text(payload.as_ref()).to_owned(),
            backtrace: Backtrace::disabled(),
        });
        Termination::Internal(Box::new(InternalError::Panic {
            message: panicked.message,
            backtrace: panicked.backtrace,
        }))
    });

    if let Err(error) = flush()
        && termination.exit_code() == 0
    {
        termination = Termination::from_write_error(error);
    }

    // What stderr refuses is lost: the exit code stands.
    let _ = write_diagnostic(stderr, &termination);
    // A panic of `finish` is dropped, unwritten: the thread is armed so that the hook keeps it from stderr, and
    // the ending is final by now.
    let error_type = termination.error_type();
    arm(thread);
    let _ = panic::catch_unwind(AssertUnwindSafe(|| finish(error_type, stderr)));
    disarm(thread);
    termination.exit_code()
}

/// The instant of the call in nanoseconds since the Unix epoch, or 0 when the clock reads earlier than that.
fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_nanos()).ok())
        .unwrap_or(0)
}

/// Writes the diagnostic of `termination`, and the backtrace an internal failure captured, each as one
/// write that ends with a newline. The first write that fails ends the function.
fn write_diagnostic(stderr: &mut dyn Write, termination: &Termination) -> io::Result<()> {
    if let Some(diagnostic) = termination.diagnostic() {
        stderr.write_all(line_ended(diagnostic).as_bytes())?;
    }
    if let Termination::Internal(error) = termination {
        let (InternalError::Unexpected { backtrace, .. } | InternalError::Panic { backtrace, .. }) =
            &**error;
        if backtrace.status() == BacktraceStatus::Captured {
            stderr.write_all(line_ended(backtrace.to_string()).as_bytes())?;
        }
    }
    Ok(())
}

/// `text` with a newline added when it does not end with one.
fn line_ended(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// What the panic hook keeps of one panic.
struct Panicked {
    /// Where the panic was raised, then its message.
    message: String,
    backtrace: Backtrace,
}

/// One slot per armed thread, keyed by the thread's id. A slot is empty until that thread panics.
///
/// A thread is armed while [`conclude`] runs its `run` or its `finish` on it. The threads `trace.rs` starts arm
/// themselves: `trace-export` for as long as it ends, exports, and drops the span and the provider, and
/// `trace-flush` for its life. The panic
/// hook stores a panic only in the slot of the thread that panics, so two threads that panic at once each keep
/// their own.
static SLOTS: Mutex<Vec<(ThreadId, Option<Panicked>)>> = Mutex::new(Vec::new());

/// The slots. A lock a panicking holder left poisoned is taken all the same: the hook must not panic.
fn slots() -> MutexGuard<'static, Vec<(ThreadId, Option<Panicked>)>> {
    SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Gives `thread` an empty slot.
fn arm(thread: ThreadId) {
    slots().push((thread, None));
}

/// Removes the slot of `thread` and returns what the hook stored in it.
fn disarm(thread: ThreadId) -> Option<Panicked> {
    let mut slots = slots();
    let at = slots.iter().position(|(armed, _)| *armed == thread)?;
    slots.swap_remove(at).1
}

/// The reports kept while the panic hold is on, in the order raised; `None` while it is off.
static HELD: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// The kept reports, under the same rule for a poisoned lock as [`slots`].
fn held() -> MutexGuard<'static, Option<Vec<String>>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The panic hold of the hook [`install_panic_hook`] installs.
struct PanicHold;

impl PanicHold {
    /// Ends the hold and writes each kept report to `writer`, in order. The first write that fails ends the
    /// function, and the reports are gone all the same.
    fn release_to(&self, writer: &mut dyn Write) {
        // Taken first, so that the lock is not held while writing.
        let reports = held().take().unwrap_or_default();
        for report in reports {
            if writer.write_all(report.as_bytes()).is_err() {
                return;
            }
        }
    }
}

impl HoldPanics for PanicHold {
    fn hold(&self) {
        held().get_or_insert_default();
    }

    fn release(&self) {
        self.release_to(&mut io::stderr());
    }
}

/// Replaces the process's panic hook with one that writes nothing for an armed thread, nor, while the panic hold
/// is on, for any other.
///
/// For a panic on an armed thread the hook stores the message with its location, and a backtrace captured as
/// the process's backtrace variables ask, in that thread's slot. A panic on any other thread is kept for
/// [`PanicHold`] while the hold is on, and goes to the hook that was installed before while it is off.
fn install_panic_hook() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if !store(info) && !keep(info) {
            previous(info);
        }
    }));
}

/// Keeps the report of the panic of `info` when the hold is on, and answers whether it is.
///
/// The report is formatted here, because `info` does not outlive the hook, in the layout of the standard
/// library's hook.
fn keep(info: &PanicHookInfo<'_>) -> bool {
    let mut held = held();
    let Some(reports) = held.as_mut() else {
        return false;
    };
    let thread = thread::current();
    let at = info
        .location()
        .map(|location| format!(" at {location}"))
        .unwrap_or_default();
    let asked = env::var_os("RUST_BACKTRACE");
    reports.push(held_report(
        thread.name().unwrap_or("<unnamed>"),
        os_thread_id(),
        &at,
        payload_text(info.payload()),
        &trace_of(asked.as_deref(), &NOTE_OWED),
    ));
    true
}

/// Whether the note that says how to have a backtrace is still to be written: a held report carries it once in
/// the process, as the standard library's hook writes it.
static NOTE_OWED: AtomicBool = AtomicBool::new(true);

/// What follows the message in a held report.
enum Trace {
    Note,
    Nothing,
    Stack(String),
}

/// What `asked`, the value of `RUST_BACKTRACE`, has follow the message of a report.
fn trace_of(asked: Option<&OsStr>, note_owed: &AtomicBool) -> Trace {
    if asked.is_some_and(|value| value != "0") {
        Trace::Stack(Backtrace::force_capture().to_string())
    } else if note_owed.swap(false, Ordering::Relaxed) {
        Trace::Note
    } else {
        Trace::Nothing
    }
}

/// One held report, ending its last line.
fn held_report(name: &str, id: u64, at: &str, text: &str, trace: &Trace) -> String {
    let head = format!("\nthread '{name}' ({id}) panicked{at}:\n{text}\n");
    match trace {
        Trace::Note => format!(
            "{head}note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
        ),
        Trace::Nothing => head,
        Trace::Stack(stack) => line_ended(format!("{head}stack backtrace:\n{stack}")),
    }
}

/// The number the operating system gives the calling thread, which the standard library's hook names.
#[cfg(target_os = "linux")]
fn os_thread_id() -> u64 {
    // SAFETY: `gettid` takes nothing and cannot fail.
    let id = unsafe { libc::syscall(libc::SYS_gettid) };
    u64::try_from(id).unwrap_or_default()
}

/// The number the operating system gives the calling thread, which the standard library's hook names.
#[cfg(target_os = "macos")]
fn os_thread_id() -> u64 {
    let mut id = 0;
    // SAFETY: a thread of 0 names the calling one, and `id` is a `u64` the call may write.
    unsafe { libc::pthread_threadid_np(0, &raw mut id) };
    id
}

/// Stores the panic of `info` in the slot of the panicking thread, and answers whether that thread has one.
fn store(info: &PanicHookInfo<'_>) -> bool {
    let thread = thread::current().id();
    let mut slots = slots();
    let Some((_, slot)) = slots.iter_mut().find(|(armed, _)| *armed == thread) else {
        return false;
    };
    let text = payload_text(info.payload());
    let message = match info.location() {
        Some(location) => format!("panicked at {location}: {text}"),
        None => format!("panicked: {text}"),
    };
    *slot = Some(Panicked {
        message,
        backtrace: Backtrace::capture(),
    });
    true
}

/// The message of a panic payload: the payload itself when it is text, otherwise a fixed text.
fn payload_text(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "a panic whose payload is no text"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Once, RwLock};

    use winter_workspace_core::{ParseFault, Usage, UsageError};

    use super::*;

    /// The threads whose panic reached the hook that was installed before the boundary's own.
    static FORWARDED: Mutex<Vec<ThreadId>> = Mutex::new(Vec::new());

    /// Installs the boundary's hook, once for the test process, over a hook that notes the panicking thread
    /// and then reports the panic as the test harness always does.
    pub(crate) fn install() {
        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(|| {
            let harness = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                FORWARDED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(thread::current().id());
                harness(info);
            }));
            install_panic_hook();
        });
    }

    pub(crate) fn was_forwarded(thread: ThreadId) -> bool {
        FORWARDED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&thread)
    }

    /// The hold is one for the process: a test that turns it on takes this for writing, and a test that asserts
    /// that a panic of an unarmed thread is forwarded takes it for reading.
    static HOLD_USE: RwLock<()> = RwLock::new(());

    /// Panics on a new unarmed thread named `name` with `message`, and returns the id of that thread.
    fn panic_on_thread(name: &str, message: &'static str) -> ThreadId {
        let joined = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || -> () { panic!("{message}") })
            .expect("a thread");
        let id = joined.thread().id();
        assert!(joined.join().is_err());
        id
    }

    /// A stderr whose every write fails, and that counts them.
    #[derive(Default)]
    struct Refusing {
        writes: usize,
    }

    impl Write for Refusing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            Err(io::Error::other("stderr refuses the write"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn text(stderr: Vec<u8>) -> String {
        String::from_utf8(stderr).expect("UTF-8 on stderr")
    }

    fn internal(backtrace: Backtrace) -> Termination {
        Termination::Internal(Box::new(InternalError::Unexpected {
            source: Box::new(io::Error::other("disk on fire")),
            backtrace,
        }))
    }

    fn usage() -> Termination {
        Termination::Usage(Box::new(UsageError::Parse {
            command_path: vec!["env".to_owned(), "index".to_owned()],
            usage: Usage {
                line: "Usage: winter-workspace env index [OPTIONS] <NAME>".to_owned(),
                help_command: "winter-workspace env index --help".to_owned(),
            },
            fault: ParseFault::UnknownOption {
                name: "--nope".to_owned(),
            },
        }))
    }

    /// [`super::conclude`] with a `finish` that does nothing, for a test that asserts nothing about it.
    fn conclude(
        run: impl FnOnce() -> Termination,
        flush: impl FnOnce() -> io::Result<()>,
        stderr: &mut dyn Write,
    ) -> u8 {
        super::conclude(run, flush, stderr, |_, _| {})
    }

    fn flush_failing(kind: io::ErrorKind) -> impl FnOnce() -> io::Result<()> {
        move || Err(io::Error::new(kind, "stdout refuses the flush"))
    }

    #[test]
    fn a_run_that_succeeds_and_a_flush_that_succeeds_exit_0_and_write_nothing() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(|| Termination::Success, || Ok(()), &mut stderr);

        assert_eq!(code, 0);
        assert_eq!(text(stderr), "");
    }

    #[test]
    fn the_flush_is_called_after_the_run() {
        install();
        let mut order = Vec::new();
        let mut stderr = Vec::new();
        let events = std::cell::RefCell::new(&mut order);

        conclude(
            || {
                events.borrow_mut().push("run");
                Termination::Success
            },
            || {
                events.borrow_mut().push("flush");
                Ok(())
            },
            &mut stderr,
        );

        assert_eq!(order, ["run", "flush"]);
    }

    #[test]
    fn a_run_that_panics_exits_1_and_its_error_line_holds_the_panic_message() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(
            || panic!("the index is out of range"),
            || Ok(()),
            &mut stderr,
        );

        assert_eq!(code, 1);
        let stderr = text(stderr);
        let first = stderr.lines().next().expect("an error line");
        assert!(first.starts_with("error: "), "{stderr}");
        assert!(first.contains("the index is out of range"), "{stderr}");
        assert!(first.contains(file!()), "{stderr}");
        assert!(!was_forwarded(thread::current().id()));
    }

    #[test]
    fn a_panic_whose_payload_is_no_text_exits_1_with_an_error_line() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(|| panic::panic_any(7_u8), || Ok(()), &mut stderr);

        assert_eq!(code, 1);
        let stderr = text(stderr);
        let first = stderr.lines().next().expect("an error line");
        assert!(first.starts_with("error: "), "{stderr}");
        assert!(first.contains("payload is no text"), "{stderr}");
    }

    /// An unwind that is resumed calls no panic hook, so the slot of the armed thread stays empty.
    #[test]
    fn an_unwind_no_hook_saw_exits_1_with_one_error_line_that_holds_the_payload() {
        install();
        let unwinds: [(Box<dyn Any + Send>, &str); 3] = [
            (Box::new("resumed with a str"), "resumed with a str"),
            (
                Box::new("resumed with a string".to_owned()),
                "resumed with a string",
            ),
            (Box::new(7_u8), "a panic whose payload is no text"),
        ];
        for (payload, message) in unwinds {
            let mut stderr = Vec::new();

            let code = conclude(|| panic::resume_unwind(payload), || Ok(()), &mut stderr);

            assert_eq!(code, 1, "{message}");
            assert_eq!(text(stderr), format!("error: {message}\n"));
        }
        assert!(!was_forwarded(thread::current().id()));
    }

    #[test]
    fn a_panic_leaves_no_slot_behind_and_a_later_run_on_the_thread_starts_empty() {
        install();
        let thread = thread::current().id();

        conclude(|| panic!("the first run"), || Ok(()), &mut Vec::new());

        assert!(slots().iter().all(|(armed, _)| *armed != thread));
        let mut stderr = Vec::new();
        let code = conclude(|| Termination::Success, || Ok(()), &mut stderr);
        assert_eq!(code, 0);
        assert_eq!(text(stderr), "");
    }

    #[test]
    fn an_internal_failure_without_a_backtrace_exits_1_with_one_error_line() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(|| internal(Backtrace::disabled()), || Ok(()), &mut stderr);

        assert_eq!(code, 1);
        assert_eq!(text(stderr), "error: disk on fire\n");
    }

    #[test]
    fn an_internal_failure_with_a_backtrace_writes_the_error_line_and_then_the_backtrace() {
        install();
        let backtrace = Backtrace::force_capture();
        assert_eq!(backtrace.status(), BacktraceStatus::Captured);
        let rendered = line_ended(backtrace.to_string());
        assert!(!rendered.trim().is_empty());
        let mut stderr = Vec::new();

        let code = conclude(|| internal(backtrace), || Ok(()), &mut stderr);

        assert_eq!(code, 1);
        assert_eq!(text(stderr), format!("error: disk on fire\n{rendered}"));
    }

    #[test]
    fn a_panic_on_a_thread_that_is_not_armed_reaches_the_previous_hook_and_leaves_the_armed_slot_empty()
     {
        install();
        let _hold_off = HOLD_USE.read().unwrap_or_else(PoisonError::into_inner);
        let armed = thread::current().id();
        let mut other = None;
        let mut slot_is_empty = false;
        let mut stderr = Vec::new();

        let code = conclude(
            || {
                let joined = thread::spawn(|| -> ThreadId { panic!("a panic of another thread") });
                other = Some(joined.thread().id());
                assert!(joined.join().is_err());
                slot_is_empty = slots()
                    .iter()
                    .any(|(thread, slot)| *thread == armed && slot.is_none());
                Termination::Success
            },
            || Ok(()),
            &mut stderr,
        );

        assert_eq!(text(stderr), "");
        assert_eq!(code, 0);
        assert!(slot_is_empty);
        let other = other.expect("the id of the thread that panicked");
        assert!(was_forwarded(other));
        assert!(slots().iter().all(|(thread, _)| *thread != other));
    }

    // The tests of the hold assert nothing until it is released: a failed assertion of theirs would be kept.

    #[test]
    fn a_held_panic_of_an_unarmed_thread_is_kept_from_the_previous_hook_and_written_at_release_in_order()
     {
        install();
        let _hold_on = HOLD_USE.write().unwrap_or_else(PoisonError::into_inner);

        PanicHold.hold();
        let first = panic_on_thread("first", "the first worker gave up");
        PanicHold.hold();
        let second = panic_on_thread("second", "the second worker gave up");
        let mut written = Vec::new();
        PanicHold.release_to(&mut written);
        let mut again = Vec::new();
        PanicHold.release_to(&mut again);

        assert!(!was_forwarded(first));
        assert!(!was_forwarded(second));
        let written = text(written);
        let at = |name: &str, message: &str| {
            let after_number = format!(") panicked at {}:", file!());
            let head = written
                .find(&format!("\nthread '{name}' ("))
                .expect("the head of the report");
            let line = written[head + 1..].lines().next().expect("a line");
            assert!(line.contains(&after_number), "{written}");
            let message = written.find(message).expect("the message of the report");
            assert!(head < message, "{written}");
            head
        };
        assert!(
            at("first", "the first worker gave up") < at("second", "the second worker gave up"),
            "{written}"
        );
        assert!(written.ends_with('\n'), "{written}");
        assert_eq!(text(again), "");
    }

    #[test]
    fn a_held_report_names_the_thread_by_the_number_of_the_operating_system() {
        install();
        let _hold_on = HOLD_USE.write().unwrap_or_else(PoisonError::into_inner);
        let mut number = None;

        PanicHold.hold();
        let joined = thread::scope(|scope| {
            thread::Builder::new()
                .name("numbered".to_owned())
                .spawn_scoped(scope, || -> () {
                    number = Some(os_thread_id());
                    panic!("gave up");
                })
                .expect("a thread")
                .join()
        });
        let mut written = Vec::new();
        PanicHold.release_to(&mut written);

        assert!(joined.is_err());
        let number = number.expect("the number of the thread");
        let head = format!("thread 'numbered' ({number}) panicked");
        assert!(text(written).contains(&head));
    }

    #[test]
    fn the_note_follows_one_report_alone_where_no_backtrace_is_asked() {
        let owed = AtomicBool::new(true);
        let report = |asked: Option<&str>| {
            held_report(
                "w",
                7,
                " at a.rs:1:2",
                "boom",
                &trace_of(asked.map(OsStr::new), &owed),
            )
        };

        let first = report(None);
        let second = report(Some("0"));

        assert_eq!(
            first,
            "\nthread 'w' (7) panicked at a.rs:1:2:\nboom\n\
             note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
        );
        assert_eq!(second, "\nthread 'w' (7) panicked at a.rs:1:2:\nboom\n");
    }

    #[test]
    fn a_backtrace_asked_for_follows_the_message_and_leaves_the_note_owed() {
        let owed = AtomicBool::new(true);

        let report = held_report("w", 7, "", "boom", &trace_of(Some(OsStr::new("1")), &owed));

        assert!(
            report.starts_with("\nthread 'w' (7) panicked:\nboom\nstack backtrace:\n"),
            "{report}"
        );
        assert!(report.ends_with('\n'), "{report}");
        assert!(owed.load(Ordering::Relaxed));
    }

    #[test]
    fn a_panic_after_the_release_reaches_the_previous_hook() {
        install();
        let _hold_on = HOLD_USE.write().unwrap_or_else(PoisonError::into_inner);

        PanicHold.hold();
        PanicHold.release_to(&mut Vec::new());
        let thread = panic_on_thread("after", "a panic after the release");

        assert!(was_forwarded(thread));
    }

    #[test]
    fn a_panic_of_an_armed_thread_is_stored_and_not_kept_while_the_hold_is_on() {
        install();
        let _hold_on = HOLD_USE.write().unwrap_or_else(PoisonError::into_inner);
        let mut stderr = Vec::new();

        PanicHold.hold();
        let code = conclude(
            || panic!("the armed thread gave up"),
            || Ok(()),
            &mut stderr,
        );
        let mut kept = Vec::new();
        PanicHold.release_to(&mut kept);

        assert_eq!(code, 1);
        let stderr = text(stderr);
        assert!(stderr.starts_with("error: panicked at "), "{stderr}");
        assert!(stderr.contains("the armed thread gave up"), "{stderr}");
        assert!(!text(kept).contains("the armed thread gave up"));
    }

    #[test]
    fn a_flush_that_fails_as_a_broken_pipe_after_a_success_exits_1_and_writes_nothing() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(
            || Termination::Success,
            flush_failing(io::ErrorKind::BrokenPipe),
            &mut stderr,
        );

        assert_eq!(code, 1);
        assert_eq!(text(stderr), "");
    }

    #[test]
    fn a_flush_that_fails_otherwise_after_a_success_exits_1_with_one_error_line() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(
            || Termination::Success,
            flush_failing(io::ErrorKind::StorageFull),
            &mut stderr,
        );

        assert_eq!(code, 1);
        let stderr = text(stderr);
        let error_line = "error: stdout refuses the flush\n";
        assert!(stderr.starts_with(error_line), "{stderr}");
        // The failure is built here, so it carries a backtrace when the test process asks for them, and that
        // backtrace follows the error line.
        if Backtrace::capture().status() != BacktraceStatus::Captured {
            assert_eq!(stderr, error_line);
        }
    }

    #[test]
    fn a_flush_that_fails_after_a_usage_ending_leaves_its_exit_code_and_its_diagnostic() {
        let diagnostic = usage().diagnostic().expect("a diagnostic");
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::StorageFull] {
            install();
            let mut stderr = Vec::new();

            let code = conclude(usage, flush_failing(kind), &mut stderr);

            assert_eq!(code, 2, "{kind:?}");
            assert_eq!(text(stderr), format!("{diagnostic}\n"), "{kind:?}");
        }
    }

    #[test]
    fn a_diagnostic_that_ends_with_a_newline_gains_none() {
        install();
        let mut stderr = Vec::new();

        let code = conclude(
            || Termination::BareGroup {
                help: "Usage: winter-workspace <COMMAND>\n".to_owned(),
            },
            || Ok(()),
            &mut stderr,
        );

        assert_eq!(code, 2);
        assert_eq!(text(stderr), "Usage: winter-workspace <COMMAND>\n");
    }

    #[test]
    fn a_stderr_that_refuses_its_writes_leaves_the_exit_code_of_each_ending() {
        install();

        let mut stderr = Refusing::default();
        assert_eq!(conclude(usage, || Ok(()), &mut stderr), 2);
        assert_eq!(stderr.writes, 1);

        let mut stderr = Refusing::default();
        let code = conclude(
            || internal(Backtrace::force_capture()),
            || Ok(()),
            &mut stderr,
        );
        assert_eq!(code, 1);
        assert_eq!(
            stderr.writes, 1,
            "nothing is tried after the write that failed"
        );

        let mut stderr = Refusing::default();
        let code = conclude(|| panic!("with no stderr"), || Ok(()), &mut stderr);
        assert_eq!(code, 1);

        let mut stderr = Refusing::default();
        assert_eq!(conclude(|| Termination::Success, || Ok(()), &mut stderr), 0);
        assert_eq!(stderr.writes, 0);
    }

    /// What one call of `finish` was given: the error type, and what stderr held by then.
    type Finished = (Option<&'static str>, String);

    /// Runs [`super::conclude`] over `run` and `flush` with a `finish` that records each of its calls, and
    /// returns the exit code with those calls.
    fn concluded(
        run: impl FnOnce() -> Termination,
        flush: impl FnOnce() -> io::Result<()>,
    ) -> (u8, Vec<Finished>) {
        install();
        let mut calls = Vec::new();
        // The stderr of the boundary is shared with `finish` here, which reads what was written before it.
        let written = std::cell::RefCell::new(Vec::new());
        let mut stderr = Shared(&written);

        let code = super::conclude(run, flush, &mut stderr, |error_type, _| {
            calls.push((error_type, text(written.borrow().clone())));
        });

        (code, calls)
    }

    /// A stderr that appends to bytes the test also reads.
    struct Shared<'a>(&'a std::cell::RefCell<Vec<u8>>);

    impl Write for Shared<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn finish_is_called_once_with_no_error_type_after_a_success() {
        let (code, calls) = concluded(|| Termination::Success, || Ok(()));

        assert_eq!(code, 0);
        assert_eq!(calls, [(None, String::new())]);
    }

    #[test]
    fn finish_is_called_once_after_the_diagnostic_of_a_usage_ending_is_written() {
        let diagnostic = usage().diagnostic().expect("a diagnostic");

        let (code, calls) = concluded(usage, || Ok(()));

        assert_eq!(code, 2);
        assert_eq!(calls, [(Some("Usage"), format!("{diagnostic}\n"))]);
    }

    #[test]
    fn finish_is_given_the_ending_a_flush_that_fails_as_a_broken_pipe_makes_of_a_success() {
        let (code, calls) = concluded(
            || Termination::Success,
            flush_failing(io::ErrorKind::BrokenPipe),
        );

        assert_eq!(code, 1);
        assert_eq!(calls, [(Some("BrokenPipe"), String::new())]);
    }

    #[test]
    fn finish_is_called_once_after_the_error_line_of_a_panic_is_written() {
        let (code, calls) = concluded(|| panic!("the index is out of range"), || Ok(()));

        assert_eq!(code, 1);
        let [(error_type, written)] = calls.as_slice() else {
            panic!("expected one call, got {calls:?}");
        };
        assert_eq!(*error_type, Some("Internal"));
        assert!(written.starts_with("error: "), "{written}");
        assert!(written.contains("the index is out of range"), "{written}");
    }

    #[test]
    fn a_finish_that_panics_leaves_the_exit_code_of_each_ending_and_writes_nothing() {
        install();
        let diagnostic = usage().diagnostic().expect("a diagnostic");
        let mut stderr = Vec::new();

        let code = super::conclude(
            || Termination::Success,
            || Ok(()),
            &mut stderr,
            |_, _| panic!("the tracer gave up"),
        );
        assert_eq!(code, 0);
        assert_eq!(text(stderr), "");

        let mut stderr = Vec::new();
        let code = super::conclude(
            usage,
            || Ok(()),
            &mut stderr,
            |_, _| panic!("the tracer gave up"),
        );
        assert_eq!(code, 2);
        assert_eq!(text(stderr), format!("{diagnostic}\n"));

        let thread = thread::current().id();
        assert!(!was_forwarded(thread));
        assert!(slots().iter().all(|(armed, _)| *armed != thread));
    }

    #[test]
    fn a_finish_that_writes_to_a_stderr_that_refuses_leaves_the_exit_code_of_each_ending() {
        install();
        fn writing(_: Option<&'static str>, stderr: &mut dyn Write) {
            // What a tracer does with a record: it writes, and drops the failure.
            let _ = stderr.write_all(b"ERROR trace: the command span was not exported\n");
        }

        let mut stderr = Refusing::default();
        let code = super::conclude(|| Termination::Success, || Ok(()), &mut stderr, writing);
        assert_eq!(code, 0);
        assert_eq!(stderr.writes, 1, "the write of `finish` alone");

        let mut stderr = Refusing::default();
        assert_eq!(super::conclude(usage, || Ok(()), &mut stderr, writing), 2);
        assert_eq!(
            stderr.writes, 2,
            "the diagnostic, then the write of `finish`"
        );
    }
}
