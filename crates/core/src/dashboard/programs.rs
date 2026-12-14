//! Dashboard-specific adapters to the shared program port.

use std::ffi::OsStr;
use std::io;

use crate::programs::{Call, Ended, Exit, Finished, Pacing, RunPrograms, Stdin, StreamError};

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
}
