//! Dashboard-specific adapters to the shared program port.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::time::Duration;

use super::plugins::RestartReason;
use crate::process::Interrupts;
use crate::programs::{
    Call, Ended, Exchange, ExchangeLimits, Exchanged, Exit, Finished, Outcome, Pacing, Refusal,
    RunPrograms, Stdin, StreamError, TerminalLaunch, TerminalLoan,
};
use crate::trace;

/// How long a group that is ended has between SIGTERM and SIGKILL.
const GRACE: Duration = Duration::from_millis(500);

/// The bounds of a background action or observation batch: 10 s from spawn, a request and a reply of at most
/// 1 MiB each, and 500 ms between SIGTERM and SIGKILL of a stopped group.
pub(super) const BACKGROUND: ExchangeLimits = ExchangeLimits {
    request: 1 << 20,
    reply: 1 << 20,
    deadline: Duration::from_secs(10),
    grace: GRACE,
};

/// Why a plugin program's run did not succeed, without a path, name, argument, or output of anything it ran.
pub(super) fn exchange_reason(outcome: Outcome) -> String {
    match outcome {
        Outcome::Success => "succeeded".to_owned(),
        Outcome::Refused(Refusal::Command) => "its command is not runnable".to_owned(),
        Outcome::Refused(Refusal::Request) => "its request is too large".to_owned(),
        Outcome::Refused(Refusal::Unsupported) => "this host cannot run plugin programs".to_owned(),
        Outcome::LaunchError(kind) => format!("its program could not be started ({kind})"),
        Outcome::Deadline => "its program did not end in time".to_owned(),
        Outcome::Cancelled => "was cancelled before it ended".to_owned(),
        Outcome::Limit => "its program wrote more output than allowed".to_owned(),
        Outcome::IncompleteInput => "its program ended before it read the request".to_owned(),
        Outcome::Exit(Exit::Code(code)) => format!("its program exited with status {code}"),
        Outcome::Exit(Exit::Signal(signal)) => format!("its program was ended by signal {signal}"),
    }
}

/// Why a plugin program was not launched from a directory that is no longer where it was registered.
pub(super) fn restart_reason(reason: RestartReason) -> String {
    format!("{reason}; restart the dashboard")
}

/// Runs the plugin program `argv` of a terminal action on the terminal lent as `loan`, in `cwd` with the invocation's
/// environment, `remove` taken out and `env` laid over. It has no deadline; an interrupt of the session ends it.
pub(super) fn terminal(
    programs: &dyn RunPrograms,
    argv: &[OsString],
    cwd: &Path,
    env: &[(&OsStr, &OsStr)],
    remove: &[&OsStr],
    loan: &TerminalLoan,
    interrupts: &Interrupts,
) -> Outcome {
    let args: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    programs.terminal(&TerminalLaunch {
        args: &args,
        cwd,
        env,
        remove,
        loan,
        interrupts,
        grace: GRACE,
    })
}

/// Hands `request` once to the plugin program `argv`, run literally in `cwd` with the invocation's environment, in
/// a session of its own. The trace `context` is laid over that environment, for this call alone.
/// Whatever the outcome, it is never retried here; its output is never copied into diagnostics.
pub(super) fn background(
    programs: &dyn RunPrograms,
    argv: &[String],
    cwd: &Path,
    request: &[u8],
    context: Option<(String, Option<String>)>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Exchanged {
    let args: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
    let mut env: Vec<(OsString, OsString)> = Vec::new();
    let mut remove: Vec<OsString> = Vec::new();
    trace::lay_context(context, &mut env, &mut remove);
    let env: Vec<(&OsStr, &OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
        .collect();
    let remove: Vec<&OsStr> = remove.iter().map(OsString::as_os_str).collect();
    programs.exchange(&Exchange {
        args: &args,
        cwd,
        env: &env,
        remove: &remove,
        request,
        limits: BACKGROUND,
        cancel,
    })
}

/// Deny terminal input even to setup commands that normally inherit stdin.
pub(super) struct NonInteractive<'p>(pub &'p dyn RunPrograms);

fn isolated<T>(call: &Call<'_>, forward: impl FnOnce(&Call<'_>) -> T) -> T {
    // The program port applies removals first, then overlays in order.
    let mut env = call.env.to_vec();
    env.push((OsStr::new("GIT_TERMINAL_PROMPT"), OsStr::new("0")));
    forward(&Call {
        stdin: Stdin::Null,
        env: &env,
        ..*call
    })
}

impl RunPrograms for NonInteractive<'_> {
    fn pacing(&self) -> Pacing {
        self.0.pacing()
    }
    fn has_controlling_terminal(&self) -> bool {
        self.0.has_controlling_terminal()
    }
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        isolated(call, |c| self.0.run(c))
    }
    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        isolated(call, |c| self.0.stream(c, line))
    }
    fn stream_until(
        &self,
        call: &Call<'_>,
        stop: &(dyn Fn() -> bool + Sync),
        line: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Ended> {
        isolated(call, |c| self.0.stream_until(c, stop, line))
    }
    /// An exchange already has piped input and no terminal; it passes through unchanged.
    fn exchange(&self, exchange: &Exchange<'_>) -> Exchanged {
        self.0.exchange(exchange)
    }
    /// A terminal launch is the one dashboard call that is given the terminal; it passes through unchanged.
    fn terminal(&self, launch: &TerminalLaunch<'_>) -> Outcome {
        self.0.terminal(launch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Interrupts;
    use crate::programs::{Group, Program};
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    struct Recorder<'a> {
        original: Call<'a>,
        methods: Mutex<Vec<&'static str>>,
    }
    impl Recorder<'_> {
        fn check(&self, method: &'static str, call: &Call<'_>) {
            let original = &self.original;
            assert_eq!(call.stdin, Stdin::Null);
            let mut env = original.env.to_vec();
            env.push((OsStr::new("GIT_TERMINAL_PROMPT"), OsStr::new("0")));
            assert_eq!(call.env, env);
            assert_eq!(call.remove, original.remove);
            assert_eq!(call.timeout, original.timeout);
            assert_eq!(call.group, original.group);
            assert!(std::ptr::eq(
                call.interrupts.unwrap(),
                original.interrupts.unwrap()
            ));
            assert_eq!(call.program, original.program);
            assert_eq!(call.args, original.args);
            assert_eq!(call.cwd, original.cwd);
            self.methods.lock().unwrap().push(method);
        }
    }
    impl RunPrograms for Recorder<'_> {
        fn pacing(&self) -> Pacing {
            Pacing {
                sleep: |d| assert_eq!(d, Duration::ZERO),
                draw: || 0.75,
            }
        }
        fn has_controlling_terminal(&self) -> bool {
            true
        }
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.check("run", call);
            Ok(Finished {
                exit: Exit::Code(3),
                stdout: vec![],
                stderr: vec![],
            })
        }
        fn stream(
            &self,
            call: &Call<'_>,
            line: &mut dyn FnMut(&[u8]),
        ) -> Result<Exit, StreamError> {
            self.check("stream", call);
            line(b"one");
            Ok(Exit::Code(4))
        }
        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            self.check("until", call);
            assert!(stop());
            line(b"two");
            Ok(Ended::Stopped)
        }
    }
    #[test]
    fn every_child_denies_input_and_overrides_prompts_last() {
        let prompt = OsStr::new("GIT_TERMINAL_PROMPT");
        let interrupts = Interrupts::new();
        let original = Call {
            program: Program::Git,
            args: &[OsStr::new("status")],
            cwd: Path::new("/ws"),
            timeout: Some(Duration::from_secs(9)),
            env: &[
                (prompt, OsStr::new("1")),
                (OsStr::new("OTHER"), OsStr::new("value")),
            ],
            remove: &[prompt],
            stdin: Stdin::Inherit,
            group: Group::Own,
            interrupts: Some(&interrupts),
        };
        let inner = Recorder {
            original,
            methods: Mutex::default(),
        };
        let port = NonInteractive(&inner);
        assert!(port.has_controlling_terminal());
        assert_eq!((port.pacing().draw)(), 0.75);
        (port.pacing().sleep)(Duration::ZERO);
        assert_eq!(port.run(&original).unwrap().exit, Exit::Code(3));
        let mut lines = Vec::new();
        let mut line = |bytes: &[u8]| lines.extend_from_slice(bytes);
        assert_eq!(port.stream(&original, &mut line).unwrap(), Exit::Code(4));
        assert!(matches!(
            port.stream_until(&original, &|| true, &mut line),
            Ok(Ended::Stopped)
        ));
        assert_eq!(lines, b"onetwo");
        assert_eq!(*inner.methods.lock().unwrap(), ["run", "stream", "until"]);
    }

    mod terminal {
        use super::super::*;
        use crate::process::Interrupts;
        use crate::programs::TerminalLoan;
        use std::sync::Mutex;

        /// Answers one scripted outcome and records what the launch was handed.
        struct Scripted(Mutex<Vec<(Vec<String>, usize, Duration)>>);
        impl RunPrograms for Scripted {
            fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
                unreachable!("a terminal launch runs nothing else")
            }
            fn terminal(&self, launch: &TerminalLaunch<'_>) -> Outcome {
                self.0.lock().unwrap().push((
                    launch
                        .args
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect(),
                    std::ptr::from_ref(launch.loan) as usize,
                    launch.grace,
                ));
                Outcome::Exit(Exit::Code(5))
            }
        }

        #[test]
        fn a_terminal_launch_passes_through_unchanged_without_a_null_stdin() {
            let inner = Scripted(Mutex::default());
            let port = NonInteractive(&inner);
            let loan = TerminalLoan::empty();
            let launch = TerminalLaunch {
                args: &[OsStr::new("./plugin"), OsStr::new("x")],
                cwd: Path::new("/ws"),
                env: &[],
                remove: &[],
                loan: &loan,
                interrupts: &Interrupts::new(),
                grace: Duration::from_millis(500),
            };

            assert_eq!(port.terminal(&launch), Outcome::Exit(Exit::Code(5)));

            assert_eq!(
                *inner.0.lock().unwrap(),
                [(
                    vec!["./plugin".to_owned(), "x".to_owned()],
                    std::ptr::from_ref(&loan) as usize,
                    Duration::from_millis(500)
                )]
            );
        }

        #[test]
        fn a_bare_port_refuses_a_terminal_launch_as_unsupported() {
            struct Bare;
            impl RunPrograms for Bare {
                fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
                    unreachable!()
                }
            }
            let loan = TerminalLoan::empty();

            let outcome = NonInteractive(&Bare).terminal(&TerminalLaunch {
                args: &[OsStr::new("./plugin")],
                cwd: Path::new("/ws"),
                env: &[],
                remove: &[],
                loan: &loan,
                interrupts: &Interrupts::new(),
                grace: Duration::ZERO,
            });

            assert_eq!(outcome, Outcome::Refused(Refusal::Unsupported));
        }
    }

    mod exchange {
        use super::super::*;
        use crate::programs::Outcome;
        use std::sync::Mutex;

        /// What one exchange was handed: argv, cwd, request and limits.
        type Seen = (Vec<String>, String, Vec<u8>, ExchangeLimits);

        /// Answers one scripted outcome per exchange and records what it was handed.
        struct Scripted {
            outcome: Outcome,
            seen: Mutex<Vec<Seen>>,
        }
        impl RunPrograms for Scripted {
            fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
                unreachable!("an exchange runs nothing else")
            }
            fn exchange(&self, exchange: &Exchange<'_>) -> Exchanged {
                assert!(exchange.env.is_empty() && exchange.remove.is_empty());
                assert!(!(exchange.cancel)());
                self.seen.lock().unwrap().push((
                    exchange
                        .args
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect(),
                    exchange.cwd.display().to_string(),
                    exchange.request.to_vec(),
                    exchange.limits,
                ));
                Exchanged {
                    outcome: self.outcome,
                    reply: if self.outcome == Outcome::Success {
                        b"{}".to_vec()
                    } else {
                        Vec::new()
                    },
                    stdout_bytes: 7,
                    stderr_bytes: 9,
                }
            }
        }

        #[test]
        fn every_scripted_outcome_is_answered_distinctly_after_exactly_one_exchange() {
            let outcomes = [
                Outcome::Success,
                Outcome::Refused(Refusal::Request),
                Outcome::IncompleteInput,
                Outcome::LaunchError(io::ErrorKind::NotFound),
                Outcome::Deadline,
                Outcome::Limit,
                Outcome::Cancelled,
                Outcome::Exit(Exit::Code(2)),
            ];
            let mut answered = Vec::new();
            for outcome in outcomes {
                let port = Scripted {
                    outcome,
                    seen: Mutex::default(),
                };
                let argv = ["python3".to_owned(), "a b".to_owned(), "$X".to_owned()];
                let got = background(
                    &NonInteractive(&port),
                    &argv,
                    Path::new("/plugins/p"),
                    b"{\"version\":1}",
                    None,
                    &|| false,
                );
                assert_eq!(got.outcome, outcome);
                assert_eq!(got.reply.is_empty(), outcome != Outcome::Success);
                assert_eq!((got.stdout_bytes, got.stderr_bytes), (7, 9));
                let seen = port.seen.into_inner().unwrap();
                assert_eq!(seen.len(), 1, "{outcome:?} is not retried");
                assert_eq!(seen[0].0, argv);
                assert_eq!(seen[0].1, "/plugins/p");
                assert_eq!(seen[0].2, b"{\"version\":1}");
                assert_eq!(seen[0].3, BACKGROUND);
                answered.push(got.outcome);
            }
            for (i, a) in answered.iter().enumerate() {
                assert!(!answered[i + 1..].contains(a), "{a:?} distinct");
            }
        }
    }
}
