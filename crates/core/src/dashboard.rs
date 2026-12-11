//! The dashboard: what every screen shares for the session, and the terminal port its screens draw through and read
//! keys from.

#![allow(
    dead_code,
    reason = "the dashboard's seams land before `dashboard::run` calls them"
)]

use std::time::Duration;

use time::{OffsetDateTime, UtcOffset};

use crate::config_model::Workspace;
use crate::services::host::ProviderHost;

use history::History;

pub(crate) mod history;
pub(crate) mod terminal;
pub(crate) mod text;

/// What every screen shares for the session.
pub(crate) struct Session<'h> {
    /// "Winter Dashboard", then " — <source override>" when the root option is set.
    pub title: String,
    /// The configuration loaded at launch: the overview's first last-good.
    pub launch: Workspace,
    pub history: History,
    pub notices: Notices,
    pub clock: Clock<'h>,
}

/// Notifications: each is kept, oldest first, until `now` passes its expiry; a key never dismisses one.
#[derive(Debug, Default)]
pub(crate) struct Notices {
    /// Each notice with the monotonic time it expires at.
    held: Vec<(Duration, Notice)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub severity: Severity,
    pub title: Option<String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    Information,
    Warning,
    Error,
}

impl Notices {
    /// Keeps `notice` for `lasts` from `now`.
    pub(crate) fn notify(&mut self, now: Duration, notice: Notice, lasts: Duration) {
        self.held.push((now + lasts, notice));
    }

    /// The notices still open at `now`, oldest first: one is open until `now` has passed its expiry.
    pub(crate) fn open(&self, now: Duration) -> impl Iterator<Item = &Notice> {
        self.held
            .iter()
            .filter(move |(expiry, _)| now <= *expiry)
            .map(|(_, notice)| notice)
    }
}

/// `monotonic` and `now` of the host, and `now_local`, `now` at the offset the binary read; nothing else in the
/// dashboard reads time.
pub(crate) struct Clock<'h> {
    host: &'h dyn ProviderHost,
    offset: UtcOffset,
}

impl<'h> Clock<'h> {
    pub(crate) fn new(host: &'h dyn ProviderHost, offset: UtcOffset) -> Self {
        Self { host, offset }
    }

    pub(crate) fn monotonic(&self) -> Duration {
        self.host.monotonic()
    }

    pub(crate) fn now(&self) -> OffsetDateTime {
        self.host.now()
    }

    pub(crate) fn now_local(&self) -> OffsetDateTime {
        self.host.now().to_offset(self.offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::host::MemoryHost;

    fn notice(text: &str) -> Notice {
        Notice {
            severity: Severity::Information,
            title: None,
            text: text.to_owned(),
        }
    }

    fn open_texts(notices: &Notices, at: Duration) -> Vec<&str> {
        notices.open(at).map(|n| n.text.as_str()).collect()
    }

    #[test]
    fn a_notice_stays_open_for_its_own_duration() {
        let mut notices = Notices::default();
        notices.notify(Duration::ZERO, notice("five"), Duration::from_secs(5));
        notices.notify(Duration::ZERO, notice("six"), Duration::from_secs(6));
        assert_eq!(
            open_texts(&notices, Duration::from_secs(4)),
            ["five", "six"]
        );
        assert_eq!(open_texts(&notices, Duration::from_millis(5500)), ["six"]);
        assert!(open_texts(&notices, Duration::from_secs(7)).is_empty());
    }

    #[test]
    fn a_notice_is_open_through_its_expiry_instant() {
        let mut notices = Notices::default();
        notices.notify(Duration::from_secs(2), notice("n"), Duration::from_secs(5));
        assert_eq!(open_texts(&notices, Duration::from_secs(7)), ["n"]);
        assert!(open_texts(&notices, Duration::from_millis(7001)).is_empty());
    }

    #[test]
    fn the_clock_answers_the_host_and_now_local_at_the_stored_offset() {
        let host = MemoryHost::default();
        host.sleep(Duration::from_secs(90));
        let offset = UtcOffset::from_hms(5, 30, 0).expect("an offset");
        let clock = Clock::new(&host, offset);
        assert_eq!(clock.monotonic(), Duration::from_secs(90));
        assert_eq!(clock.now(), host.now());
        let local = clock.now_local();
        assert_eq!(local, host.now());
        assert_eq!(local.offset(), offset);
        assert_eq!((local.hour(), local.minute(), local.second()), (5, 31, 30));
    }
}
