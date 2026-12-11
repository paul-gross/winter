//! The session's failure history: its entries, the capture every screen records through, and the notification a
//! capture may raise.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use time::OffsetDateTime;

use crate::dashboard::text::safe;
use crate::dashboard::{Notice, Session, Severity};
use crate::services::provider::ProviderFailure;
use crate::termination::{ConfigError, InternalError, RepoError};

/// How long a fingerprint stays quiet after it notified.
pub(crate) const NOTIFY_TTL: Duration = Duration::from_secs(30);
/// How long a failure's notification stays open.
pub(crate) const NOTICE_LASTS: Duration = Duration::from_secs(6);

/// (subcommand, args, cwd): every failure with no call shares (None, [], None).
type Fingerprint = (Option<String>, Vec<String>, Option<PathBuf>);

/// Every failure of the session, oldest first and unbounded; nothing is persisted or exported.
#[derive(Debug, Default)]
pub(crate) struct History {
    entries: Vec<Entry>,
    /// `Clock::monotonic` at each fingerprint's last notification.
    last_notified: HashMap<Fingerprint, Duration>,
}

/// One failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub time: OffsetDateTime,
    /// The screen and action, and the target: "WorkspaceScreen.refresh(alpha/api)".
    pub location: String,
    /// The repository it concerned; `None` for a configuration or tmux failure.
    pub repository: Option<String>,
    pub message: String,
    pub program: Option<String>,
    pub subcommand: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The exit code, or minus the signal number.
    pub exit: Option<i32>,
    pub stderr: Option<String>,
}

impl Entry {
    fn fingerprint(&self) -> Fingerprint {
        (self.subcommand.clone(), self.args.clone(), self.cwd.clone())
    }
}

/// What failed. The structured fields of a call are kept whole; nothing is truncated.
#[derive(Debug)]
pub(crate) enum Cause {
    /// Its program, subcommand, args, cwd, exit, and stderr are kept.
    Repo(Box<RepoError>),
    /// Git or a listing that could not run: the message only.
    Internal(Box<InternalError>),
    Config(Box<ConfigError>),
    /// A tmux probe.
    Tmux(ProviderFailure),
    /// A caller's own message.
    Other(String),
}

impl Cause {
    /// The notification title a screen gives a failure of this cause: `Config` "config error", `Tmux` "tmux
    /// error", every other "git error".
    pub(crate) fn title(&self) -> &'static str {
        match self {
            Self::Config(_) => "config error",
            Self::Tmux(_) => "tmux error",
            Self::Repo(_) | Self::Internal(_) | Self::Other(_) => "git error",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::Repo(error) => error.to_string(),
            Self::Internal(error) => error.to_string(),
            Self::Config(error) => error.to_string(),
            Self::Tmux(failure) => failure.to_string(),
            Self::Other(message) => message.clone(),
        }
    }
}

/// A failure as a screen hands it to the history.
#[derive(Debug)]
pub(crate) struct Failure {
    pub location: String,
    pub repository: Option<String>,
    pub cause: Cause,
    /// The notification's title: "git error", "config error", "tmux error".
    pub title: &'static str,
}

impl History {
    /// Every entry, oldest first.
    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Empties the entries and the notification stamps: the next failure of any fingerprint notifies.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.last_notified.clear();
    }
}

/// Records `failure`, then raises its notification unless its fingerprint notified within [`NOTIFY_TTL`].
pub(crate) fn capture(session: &mut Session<'_>, failure: Failure) {
    let title = failure.title;
    if let Some(message) = record_entry(session, failure) {
        let now = session.clock.monotonic();
        session.notices.notify(
            now,
            Notice {
                severity: Severity::Error,
                title: Some(title.to_owned()),
                text: format!("{}\nPress L for log", safe(&message)),
            },
            NOTICE_LASTS,
        );
    }
}

/// Records `failure` as [`capture`] does, its fingerprint's last notification included, and raises no
/// notification: for a caller that posts its own notice for every occurrence.
pub(crate) fn record(session: &mut Session<'_>, failure: Failure) {
    record_entry(session, failure);
}

/// Keeps the entry of `failure` and answers its message when it is due a notification.
fn record_entry(session: &mut Session<'_>, failure: Failure) -> Option<String> {
    let Failure {
        location,
        repository,
        cause,
        ..
    } = failure;
    let message = cause.message();
    let mut entry = Entry {
        time: session.clock.now_local(),
        location,
        repository,
        message: message.clone(),
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: None,
        exit: None,
        stderr: None,
    };
    if let Cause::Repo(error) = cause {
        let RepoError {
            program,
            subcommand,
            args,
            cwd,
            exit,
            stderr,
            ..
        } = *error;
        entry.program = program;
        entry.subcommand = subcommand;
        entry.args = args;
        entry.cwd = cwd;
        entry.exit = exit;
        entry.stderr = stderr;
    }
    let now = session.clock.monotonic();
    let fingerprint = entry.fingerprint();
    session.history.entries.push(entry);
    let due = session
        .history
        .last_notified
        .get(&fingerprint)
        .is_none_or(|last| now - *last > NOTIFY_TTL);
    if due {
        session.history.last_notified.insert(fingerprint, now);
        Some(message)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use time::UtcOffset;

    use super::*;
    use crate::config_load;
    use crate::dashboard::{Clock, Notices};
    use crate::files::MemoryFiles;
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::termination::RepoMessage;

    fn a_session(host: &MemoryHost, offset: UtcOffset) -> Session<'_> {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");
        Session {
            title: "Winter Dashboard".to_owned(),
            launch: config_load::load(&files, Path::new("/ws")).expect("a workspace"),
            history: History::default(),
            notices: Notices::default(),
            clock: Clock::new(host, offset),
        }
    }

    fn call(args: &[&str]) -> RepoError {
        RepoError {
            message: RepoMessage::NoUrl {
                name: "api".to_owned(),
            },
            program: Some("git".to_owned()),
            subcommand: Some("fetch".to_owned()),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: Some(PathBuf::from("/ws/api")),
            exit: Some(128),
            stderr: Some("fatal: nope".to_owned()),
        }
    }

    fn failure(cause: Cause) -> Failure {
        Failure {
            location: "WorkspaceScreen.refresh(alpha/api)".to_owned(),
            repository: Some("alpha/api".to_owned()),
            title: cause.title(),
            cause,
        }
    }

    fn repo(args: &[&str]) -> Failure {
        failure(Cause::Repo(Box::new(call(args))))
    }

    fn other(message: &str) -> Failure {
        failure(Cause::Other(message.to_owned()))
    }

    fn open_notices(session: &Session<'_>) -> Vec<Notice> {
        session
            .notices
            .open(session.clock.monotonic())
            .cloned()
            .collect()
    }

    #[test]
    fn the_first_failure_of_a_fingerprint_is_an_entry_and_a_titled_notice() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 1);
        let notices = open_notices(&session);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, Severity::Error);
        assert_eq!(notices[0].title.as_deref(), Some("git error"));
        assert_eq!(
            notices[0].text,
            "no `url` declared in config; cannot clone\nPress L for log"
        );
        host.sleep(Duration::from_millis(5999));
        assert_eq!(open_notices(&session).len(), 1);
        host.sleep(Duration::from_millis(2));
        assert!(open_notices(&session).is_empty());
    }

    #[test]
    fn the_notice_text_is_sanitized_and_the_entry_message_is_whole() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, other("bad \u{1b}[31m"));
        assert_eq!(session.history.entries()[0].message, "bad \u{1b}[31m");
        assert_eq!(
            open_notices(&session)[0].text,
            "bad ^[[31m\nPress L for log"
        );
    }

    #[test]
    fn a_fingerprint_notifies_again_only_after_more_than_thirty_seconds() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        host.sleep(Duration::from_secs(10));
        capture(&mut session, repo(&["origin"]));
        host.sleep(Duration::from_secs(20));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 3);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 1);
        host.sleep(Duration::from_secs(1));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 4);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 2);
    }

    #[test]
    fn a_different_call_is_a_different_fingerprint() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, repo(&["upstream"]));
        assert_eq!(session.notices.open(Duration::ZERO).count(), 2);
    }

    #[test]
    fn failures_with_no_call_share_one_fingerprint() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, other("one"));
        host.sleep(Duration::from_secs(5));
        capture(
            &mut session,
            failure(Cause::Tmux(ProviderFailure {
                exit: 2,
                message: "two".to_owned(),
            })),
        );
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 1);
    }

    #[test]
    fn record_adds_an_entry_stamps_the_fingerprint_and_raises_no_notice() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        record(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 1);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 0);
        host.sleep(Duration::from_secs(10));
        capture(&mut session, repo(&["origin"]));
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 0);
    }

    #[test]
    fn clear_empties_the_entries_and_the_stamps() {
        let host = MemoryHost::default();
        let mut session = a_session(&host, UtcOffset::UTC);
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, other("one"));
        session.history.clear();
        assert!(session.history.entries().is_empty());
        capture(&mut session, repo(&["origin"]));
        capture(&mut session, other("one"));
        assert_eq!(session.history.entries().len(), 2);
        assert_eq!(session.notices.open(Duration::ZERO).count(), 4);
    }

    #[test]
    fn a_repo_entry_carries_its_call_and_the_others_the_message_alone() {
        let host = MemoryHost::default();
        host.sleep(Duration::from_secs(3600));
        let offset = UtcOffset::from_hms(-8, 0, 0).expect("an offset");
        let mut session = a_session(&host, offset);
        capture(&mut session, repo(&["origin", "main"]));
        let entry = &session.history.entries()[0];
        assert_eq!(entry.time, host.now());
        assert_eq!(entry.time.offset(), offset);
        assert_eq!(entry.time.hour(), 17);
        assert_eq!(entry.location, "WorkspaceScreen.refresh(alpha/api)");
        assert_eq!(entry.repository.as_deref(), Some("alpha/api"));
        assert_eq!(entry.message, "no `url` declared in config; cannot clone");
        assert_eq!(entry.program.as_deref(), Some("git"));
        assert_eq!(entry.subcommand.as_deref(), Some("fetch"));
        assert_eq!(entry.args, ["origin", "main"]);
        assert_eq!(entry.cwd.as_deref(), Some(Path::new("/ws/api")));
        assert_eq!(entry.exit, Some(128));
        assert_eq!(entry.stderr.as_deref(), Some("fatal: nope"));

        let causes = [
            Cause::Config(Box::new(ConfigError::RootNotFound {
                start: PathBuf::from("/x"),
            })),
            Cause::Tmux(ProviderFailure {
                exit: 3,
                message: "no server".to_owned(),
            }),
            Cause::Internal(Box::new(InternalError::unexpected("lost"))),
            Cause::Other("mine".to_owned()),
        ];
        let messages = [
            "no workspace found: no .winter/config.toml at or above /x",
            "no server",
            "lost",
            "mine",
        ];
        for (cause, message) in causes.into_iter().zip(messages) {
            let mut fresh = a_session(&host, offset);
            record(&mut fresh, failure(cause));
            let entry = &fresh.history.entries()[0];
            assert!(entry.message.contains(message), "{}", entry.message);
            assert_eq!(entry.program, None);
            assert_eq!(entry.subcommand, None);
            assert!(entry.args.is_empty());
            assert_eq!(entry.cwd, None);
            assert_eq!(entry.exit, None);
            assert_eq!(entry.stderr, None);
        }
    }

    #[test]
    fn the_title_follows_the_cause() {
        let config = Cause::Config(Box::new(ConfigError::RootNotFound {
            start: PathBuf::from("/x"),
        }));
        let tmux = Cause::Tmux(ProviderFailure {
            exit: 1,
            message: String::new(),
        });
        assert_eq!(config.title(), "config error");
        assert_eq!(tmux.title(), "tmux error");
        assert_eq!(Cause::Repo(Box::new(call(&[]))).title(), "git error");
        assert_eq!(
            Cause::Internal(Box::new(InternalError::unexpected("x"))).title(),
            "git error"
        );
        assert_eq!(Cause::Other(String::new()).title(), "git error");
    }
}
