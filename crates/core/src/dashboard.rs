//! The dashboard: what every screen shares for the session, and the terminal port its screens draw through and read
//! keys from.

#![allow(
    dead_code,
    reason = "the dashboard's seams land before `dashboard::run` calls them"
)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ratatui_core::terminal::Frame;
use time::{OffsetDateTime, UtcOffset};

use crate::config_model::Workspace;
use crate::services::host::ProviderHost;

use history::History;
use keys::{ActionId, Native};
use terminal::{Key, KeyCode, Modifiers};
use work::{Done, SESSION, Work};

pub(crate) mod collect;
pub(crate) mod detail;
pub(crate) mod history;
pub(crate) mod keys;
pub(crate) mod terminal;
pub(crate) mod text;
pub(crate) mod work;
pub(crate) mod workspace;

#[cfg(test)]
mod workspace_identity_tests;
#[cfg(test)]
mod workspace_recovery_tests;
#[cfg(test)]
mod workspace_supersession_tests;
#[cfg(test)]
mod workspace_tests;
#[cfg(test)]
mod workspace_trace_tests;

/// What every screen of the dashboard implements.
pub(crate) trait Screen {
    /// The instance id drawn when the screen was built (`Work`, `Ticket`); never `SESSION`.
    fn id(&self) -> u64;

    fn kind(&self) -> ScreenKind;

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>);

    fn on_action(
        &mut self,
        action: ActionId,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// A key no binding consumed: the screen's own keys (its navigation and fixed keys). `None` when the screen
    /// does not take it, so the dispatch's native binding of that key, if any, runs instead.
    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Option<Transition>;

    /// Whether `on_key` takes `key` in the screen's present focus, without taking it: the footer hides a native
    /// whose key the screen takes.
    fn takes(&self, key: Key) -> bool;

    /// Whether `on_action` does something with `action` on this screen; the footer shows no native of an action it
    /// does not handle, so an action whose screen or work has not landed yet is neither run nor shown.
    fn handles(&self, action: ActionId) -> bool;

    /// A finished piece of work this screen started; stale generations never arrive here.
    fn on_done(
        &mut self,
        done: Done,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// Called once per loop turn with the session clock, for polls, countdowns, and spinners.
    fn on_tick(
        &mut self,
        now: Duration,
        session: &mut Session<'_>,
        work: &mut Work<'_, '_>,
    ) -> Transition;

    /// The screen's own fixed keys for the footer, as (key, key text, label), in footer order; the keymap's natives
    /// follow them.
    fn own_footer(&self) -> Vec<(Key, String, &'static str)>;
}

/// The footer of `screen`: its own keys, then each native whose key no own key repeats, that the screen does not
/// take, whose action the screen handles, and that is not Ctrl+C or Ctrl+Q; as (key text, label).
pub(crate) fn footer(screen: &dyn Screen, natives: &[Native]) -> Vec<(String, &'static str)> {
    let own = screen.own_footer();
    let quits = |key: Key| {
        key.modifiers
            == Modifiers {
                ctrl: true,
                ..Modifiers::default()
            }
            && matches!(key.code, KeyCode::Char('c' | 'q'))
    };
    let mut entries: Vec<(String, &'static str)> = own
        .iter()
        .map(|(_, text, label)| (text.clone(), *label))
        .collect();
    entries.extend(
        natives
            .iter()
            .filter(|n| {
                !own.iter().any(|(key, _, _)| *key == n.key)
                    && !screen.takes(n.key)
                    && screen.handles(n.action)
                    && !quits(n.key)
            })
            .map(|n| (n.text.clone(), n.label)),
    );
    entries
}

/// Which screen a [`Screen`] is, for the keymap's per-screen bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScreenKind {
    Workspace,
    Worktree,
    Standalone,
    History,
    Agents,
}

static SCREEN_IDS: AtomicU64 = AtomicU64::new(SESSION + 1);

/// A fresh screen instance id: distinct from every other drawn in the process and never `SESSION`. A screen
/// that opens another draws the other's id here, and derives none from its own.
pub(crate) fn next_screen_id() -> u64 {
    SCREEN_IDS.fetch_add(1, Ordering::Relaxed)
}

/// What a screen asks the loop to do with the stack after it handled an action, key, completion, or tick.
pub(crate) enum Transition {
    Stay,
    Push(Box<dyn Screen>),
    Pop,
    Quit,
}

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
    use super::keys::{DefaultKeys, KeyDispatch};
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

    struct FooterScreen {
        own: Vec<(Key, String, &'static str)>,
        taken: Vec<Key>,
        unhandled: Vec<&'static str>,
    }

    impl Screen for FooterScreen {
        fn id(&self) -> u64 {
            1
        }
        fn kind(&self) -> ScreenKind {
            ScreenKind::Workspace
        }
        fn render(&mut self, _: &mut Frame<'_>, _: &Session<'_>) {}
        fn on_action(
            &mut self,
            _: ActionId,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Transition {
            Transition::Stay
        }
        fn on_key(
            &mut self,
            _: Key,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Option<Transition> {
            None
        }
        fn takes(&self, key: Key) -> bool {
            self.taken.contains(&key)
        }
        fn handles(&self, action: ActionId) -> bool {
            !self.unhandled.contains(&action.0)
        }
        fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
            Transition::Stay
        }
        fn on_tick(
            &mut self,
            _: Duration,
            _: &mut Session<'_>,
            _: &mut Work<'_, '_>,
        ) -> Transition {
            Transition::Stay
        }
        fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
            self.own.clone()
        }
    }

    fn key(c: char) -> Key {
        Key {
            code: KeyCode::Char(c),
            modifiers: Modifiers::default(),
        }
    }

    fn screen() -> FooterScreen {
        FooterScreen {
            own: Vec::new(),
            taken: Vec::new(),
            unhandled: Vec::new(),
        }
    }

    fn texts(screen: &FooterScreen, kind: ScreenKind) -> Vec<String> {
        footer(screen, &DefaultKeys.natives(kind))
            .into_iter()
            .map(|(t, _)| t)
            .collect()
    }

    #[test]
    fn the_default_footer_shows_each_screens_natives() {
        let s = screen();
        assert_eq!(texts(&s, ScreenKind::Workspace), ["r", "L", "t", "M", "q"]);
        assert_eq!(texts(&s, ScreenKind::Worktree), ["r", "L", "q"]);
        assert_eq!(texts(&s, ScreenKind::Standalone), ["r", "L", "q"]);
    }

    #[test]
    fn a_taken_key_an_own_key_or_an_unhandled_action_hides_its_native() {
        let mut s = screen();
        s.taken = vec![key('r')];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["L", "t", "M", "q"]);
        let mut s = screen();
        s.own = vec![(key('r'), "r".to_owned(), "Own")];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["r", "L", "t", "M", "q"]);
        assert_eq!(
            footer(&s, &DefaultKeys.natives(ScreenKind::Workspace))[0].1,
            "Own"
        );
        let mut s = screen();
        s.unhandled = vec!["workspace.open_agent_matrix"];
        assert_eq!(texts(&s, ScreenKind::Workspace), ["r", "L", "t", "q"]);
    }

    #[test]
    fn ctrl_c_and_ctrl_q_never_show() {
        let ctrl = |c| Key {
            code: KeyCode::Char(c),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        };
        let natives = [ctrl('c'), ctrl('q'), key('q')].map(|k| Native {
            action: ActionId("x"),
            key: k,
            text: "t".to_owned(),
            label: "l",
        });
        assert_eq!(footer(&screen(), &natives).len(), 1);
    }

    #[test]
    fn screen_ids_are_distinct_and_never_the_sessions() {
        let ids: Vec<u64> = (0..50).map(|_| next_screen_id()).collect();
        let distinct: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(distinct.len(), ids.len());
        assert!(ids.iter().all(|id| *id != SESSION));
    }
}
