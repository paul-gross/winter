//! The failures of the process-compose provider's actions.

use std::path::{Path, PathBuf};

use crate::programs::Exit;
use crate::services::provider::ProviderFailure;

/// Where process-compose is installed from, and the oldest version the provider drives.
pub(super) const INSTALL_URL: &str = "https://f1bonacc1.github.io/process-compose/installation/";
pub(super) const REQUIRED_VERSION: &str = "1.122.0";

/// Why a process-compose action ended; every failure exits 1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PcFailure {
    /// The root of the scope is gone, and a removed root is never recreated.
    #[error("scope {scope}: its root {} does not exist", root.display())]
    MissingRoot { scope: String, root: PathBuf },
    /// Neither the primary nor the fallback control socket path fits the socket address limit.
    #[error(
        "scope {scope}: neither control socket path fits {limit} bytes: {} or {}; set a shorter \
         XDG_RUNTIME_DIR",
        primary.display(),
        fallback.display()
    )]
    EndpointTooLong {
        scope: String,
        primary: PathBuf,
        fallback: PathBuf,
        limit: usize,
    },
    /// `process-compose` is not on `PATH`; `left` is the scope and socket of an instance that could not be
    /// stopped for want of it.
    #[error("{}", binary_missing(left.as_ref()))]
    BinaryMissing { left: Option<(String, PathBuf)> },
    /// The daemon was not launched or did not answer; the tail is the end of its own log, when readable.
    #[error("{}", launch_failed(headline, daemon_log_tail))]
    Launch {
        headline: String,
        daemon_log_tail: Vec<String>,
    },
    /// A supervisor call that must succeed did not.
    #[error("process-compose {call} failed: {}", ending(*exit, stderr))]
    Call {
        call: String,
        exit: Exit,
        stderr: String,
    },
    /// The instance is stale on a system where its leftover processes cannot be found.
    #[error(
        "scope {scope}: the daemon at {} did not answer and crash recovery is not supported on this \
         system; stop the daemon's processes by hand, remove the socket file, then run `winter service \
         down {scope}` again",
        socket.display()
    )]
    RecoveryUnsupported { scope: String, socket: PathBuf },
    /// The daemon recorded for the instance is still running but did not answer.
    #[error(
        "scope {scope}: the daemon of session {sid} is running but did not answer at {}",
        socket.display()
    )]
    AliveNotAnswering {
        scope: String,
        sid: u32,
        socket: PathBuf,
    },
    #[error("process-compose could not be started: {cause}")]
    Start { cause: String },
    #[error("{}: {cause}", path.display())]
    Io { path: PathBuf, cause: String },
}

fn binary_missing(left: Option<&(String, PathBuf)>) -> String {
    let mut message = format!(
        "process-compose is not on PATH; install process-compose {REQUIRED_VERSION} or newer from \
         {INSTALL_URL} and put it on PATH"
    );
    if let Some((scope, socket)) = left {
        let socket: &Path = socket;
        message.push_str(&format!(
            "; the instance of scope {scope} at {} was left running",
            socket.display()
        ));
    }
    message
}

/// How a call ended, with what it wrote on stderr when it wrote anything.
fn ending(exit: Exit, stderr: &str) -> String {
    let ended = match exit {
        Exit::Code(code) => format!("exit {code}"),
        Exit::Signal(signal) => format!("ended by signal {signal}"),
    };
    match stderr.trim() {
        "" => ended,
        written => format!("{ended}: {written}"),
    }
}

fn launch_failed(headline: &str, tail: &[String]) -> String {
    if tail.is_empty() {
        headline.to_owned()
    } else {
        format!("{headline}; daemon log:\n{}", tail.join("\n"))
    }
}

impl From<PcFailure> for ProviderFailure {
    fn from(failure: PcFailure) -> Self {
        Self {
            exit: 1,
            message: failure.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::PcFailure;
    use crate::programs::Exit;
    use crate::services::provider::ProviderFailure;

    #[test]
    fn a_failure_converts_to_exit_1_with_its_display() {
        let failure = PcFailure::Io {
            path: PathBuf::from("/ws/.winter/lock"),
            cause: "denied".to_owned(),
        };
        let converted = ProviderFailure::from(failure.clone());
        assert_eq!(converted.exit, 1);
        assert_eq!(converted.message, failure.to_string());
        assert_eq!(converted.message, "/ws/.winter/lock: denied");
    }

    #[test]
    fn too_long_names_both_paths_the_limit_and_the_remedy() {
        let message = PcFailure::EndpointTooLong {
            scope: "alpha".to_owned(),
            primary: PathBuf::from("/a/pc.sock"),
            fallback: PathBuf::from("/b/x.sock"),
            limit: 107,
        }
        .to_string();
        for part in ["/a/pc.sock", "/b/x.sock", "107", "XDG_RUNTIME_DIR", "alpha"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_missing_binary_names_the_install_page_the_version_and_what_was_left() {
        let message = PcFailure::BinaryMissing { left: None }.to_string();
        for part in [
            "not on PATH",
            "1.122.0",
            "https://f1bonacc1.github.io/process-compose/installation/",
        ] {
            assert!(message.contains(part), "{message}");
        }
        assert!(!message.contains("left running"), "{message}");

        let message = PcFailure::BinaryMissing {
            left: Some(("alpha".to_owned(), PathBuf::from("/ws/alpha/pc.sock"))),
        }
        .to_string();
        for part in ["1.122.0", "alpha", "/ws/alpha/pc.sock", "left running"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_launch_failure_shows_the_daemon_log_tail_when_there_is_one() {
        let bare = PcFailure::Launch {
            headline: "process-compose up failed".to_owned(),
            daemon_log_tail: Vec::new(),
        };
        assert_eq!(bare.to_string(), "process-compose up failed");
        let tailed = PcFailure::Launch {
            headline: "process-compose daemon did not come up".to_owned(),
            daemon_log_tail: vec!["one".to_owned(), "two".to_owned()],
        };
        assert_eq!(
            tailed.to_string(),
            "process-compose daemon did not come up; daemon log:\none\ntwo"
        );
    }

    #[test]
    fn a_failed_call_names_the_call_its_ending_and_its_stderr() {
        let coded = PcFailure::Call {
            call: "project update".to_owned(),
            exit: Exit::Code(3),
            stderr: "bad project\n".to_owned(),
        };
        assert_eq!(
            coded.to_string(),
            "process-compose project update failed: exit 3: bad project"
        );
        let signalled = PcFailure::Call {
            call: "stop api".to_owned(),
            exit: Exit::Signal(9),
            stderr: String::new(),
        };
        assert_eq!(
            signalled.to_string(),
            "process-compose stop api failed: ended by signal 9"
        );
    }

    #[test]
    fn a_start_failure_carries_the_operating_system_message() {
        let message = PcFailure::Start {
            cause: "No such file or directory".to_owned(),
        }
        .to_string();
        assert_eq!(
            message,
            "process-compose could not be started: No such file or directory"
        );
    }

    #[test]
    fn an_unsupported_recovery_names_the_scope_the_socket_and_what_to_do() {
        let message = PcFailure::RecoveryUnsupported {
            scope: "alpha".to_owned(),
            socket: PathBuf::from("/ws/alpha/pc.sock"),
        }
        .to_string();
        for part in [
            "alpha",
            "/ws/alpha/pc.sock",
            "stop the daemon's processes by hand",
            "remove the socket file",
            "winter service down alpha",
        ] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_live_daemon_that_does_not_answer_names_the_scope_the_sid_and_the_socket() {
        let message = PcFailure::AliveNotAnswering {
            scope: "alpha".to_owned(),
            sid: 4242,
            socket: PathBuf::from("/ws/alpha/pc.sock"),
        }
        .to_string();
        for part in ["alpha", "4242", "/ws/alpha/pc.sock"] {
            assert!(message.contains(part), "{message}");
        }
    }
}
