//! The dashboard's key seam: the name of an action a screen performs, the dispatch that turns keys into actions, and
//! the default key of each action.

use std::time::Duration;

use super::terminal::{Key, KeyCode, Modifiers};
use super::{Notices, ScreenKind};

/// The name of an action of the keymap's action registry, such as `workspace.refresh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ActionId(pub &'static str);

/// What a fed key completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fed {
    Action(ActionId),
    /// A key no sequence or single binding consumed, with the action natively bound to it on that screen, if any.
    Key {
        key: Key,
        native: Option<ActionId>,
    },
}

pub(crate) trait KeyDispatch {
    /// Feeds one key at `now`; answers what it completes, in order.
    fn feed(&mut self, screen: ScreenKind, key: Key, now: Duration) -> Vec<Fed>;
    /// Called at launch and on every push with the opened screen's kind.
    fn opened(&mut self, screen: ScreenKind, now: Duration, notices: &mut Notices);
    /// The instant a held sequence fires on its own; `None` when nothing is held.
    fn deadline(&self) -> Option<Duration>;
    fn fire_due(&mut self, screen: ScreenKind, now: Duration) -> Vec<ActionId>;
    /// The footer's natives of `screen`, in footer order.
    fn natives(&self, screen: ScreenKind) -> Vec<Native>;
    /// The action natively bound to `key` on `screen`, read without feeding.
    fn native(&self, screen: ScreenKind, key: Key) -> Option<ActionId>;
}

/// A native binding as the footer shows it: the footer filters on `key` and draws `text` and `label`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Native {
    pub action: ActionId,
    pub key: Key,
    pub text: String,
    pub label: &'static str,
}

const fn plain(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        modifiers: Modifiers {
            ctrl: false,
            alt: false,
            shift: false,
        },
    }
}

const fn ctrl(c: char) -> Key {
    Key {
        code: KeyCode::Char(c),
        modifiers: Modifiers {
            ctrl: true,
            alt: false,
            shift: false,
        },
    }
}

const ENTER: Key = Key {
    code: KeyCode::Enter,
    modifiers: Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
    },
};

/// One default binding: the action, its screen, its key, the key as the footer writes it, and the footer label when
/// the footer shows it.
#[allow(
    dead_code,
    reason = "retire-default-keys removes the superseded table entries"
)]
struct Default {
    id: ActionId,
    screen: ScreenKind,
    key: Key,
    text: &'static str,
    footer: Option<&'static str>,
}

const fn bind(
    id: &'static str,
    screen: ScreenKind,
    key: Key,
    text: &'static str,
    footer: Option<&'static str>,
) -> Default {
    Default {
        id: ActionId(id),
        screen,
        key,
        text,
        footer,
    }
}

/// Every action's default, in the order of the keymap's action registry.
#[allow(
    dead_code,
    reason = "retire-default-keys removes the superseded binding table"
)]
const DEFAULTS: &[Default] = &[
    bind(
        "workspace.refresh",
        ScreenKind::Workspace,
        plain('r'),
        "r",
        Some("Refresh"),
    ),
    bind(
        "workspace.open_log",
        ScreenKind::Workspace,
        plain('L'),
        "L",
        Some("Log"),
    ),
    bind(
        "workspace.cycle_layout",
        ScreenKind::Workspace,
        plain('t'),
        "t",
        Some("Cycle layout"),
    ),
    bind(
        "workspace.open_agent_matrix",
        ScreenKind::Workspace,
        plain('M'),
        "M",
        Some("Agent matrix"),
    ),
    bind(
        "app.quit",
        ScreenKind::Workspace,
        plain('q'),
        "q",
        Some("Quit"),
    ),
    bind(
        "worktree.open_detail",
        ScreenKind::Workspace,
        ENTER,
        "Enter",
        None,
    ),
    bind(
        "workspace.jump_prev",
        ScreenKind::Workspace,
        ctrl('k'),
        "^k",
        None,
    ),
    bind(
        "workspace.jump_next",
        ScreenKind::Workspace,
        ctrl('j'),
        "^j",
        None,
    ),
    bind(
        "worktree.refresh",
        ScreenKind::Worktree,
        plain('r'),
        "r",
        Some("Refresh"),
    ),
    bind(
        "worktree.open_log",
        ScreenKind::Worktree,
        plain('L'),
        "L",
        Some("Log"),
    ),
    bind(
        "worktree.back",
        ScreenKind::Worktree,
        plain('q'),
        "q",
        Some("Back"),
    ),
    bind(
        "worktree.cursor_left",
        ScreenKind::Worktree,
        plain('h'),
        "h",
        None,
    ),
    bind(
        "worktree.cursor_down",
        ScreenKind::Worktree,
        plain('j'),
        "j",
        None,
    ),
    bind(
        "worktree.cursor_up",
        ScreenKind::Worktree,
        plain('k'),
        "k",
        None,
    ),
    bind(
        "worktree.cursor_right",
        ScreenKind::Worktree,
        plain('l'),
        "l",
        None,
    ),
    bind(
        "standalone.refresh",
        ScreenKind::Standalone,
        plain('r'),
        "r",
        Some("Refresh"),
    ),
    bind(
        "standalone.open_log",
        ScreenKind::Standalone,
        plain('L'),
        "L",
        Some("Log"),
    ),
    bind(
        "standalone.back",
        ScreenKind::Standalone,
        plain('q'),
        "q",
        Some("Back"),
    ),
    bind(
        "agent_matrix.refresh",
        ScreenKind::Agents,
        plain('r'),
        "r",
        Some("Refresh"),
    ),
    bind(
        "agent_matrix.ws_init",
        ScreenKind::Agents,
        plain('i'),
        "i",
        Some("ws init"),
    ),
];

/// One key per action, each action's default. Every default is native: `feed`
/// answers `[Key { key, native }]`.
#[allow(
    dead_code,
    reason = "retire-default-keys removes the superseded dispatch"
)]
pub(crate) struct DefaultKeys;

impl KeyDispatch for DefaultKeys {
    fn feed(&mut self, screen: ScreenKind, key: Key, _now: Duration) -> Vec<Fed> {
        vec![Fed::Key {
            key,
            native: self.native(screen, key),
        }]
    }

    fn opened(&mut self, _screen: ScreenKind, _now: Duration, _notices: &mut Notices) {}

    fn deadline(&self) -> Option<Duration> {
        None
    }

    fn fire_due(&mut self, _screen: ScreenKind, _now: Duration) -> Vec<ActionId> {
        Vec::new()
    }

    fn natives(&self, screen: ScreenKind) -> Vec<Native> {
        DEFAULTS
            .iter()
            .filter(|d| d.screen == screen)
            .filter_map(|d| {
                Some(Native {
                    action: d.id,
                    key: d.key,
                    text: d.text.to_owned(),
                    label: d.footer?,
                })
            })
            .collect()
    }

    fn native(&self, screen: ScreenKind, key: Key) -> Option<ActionId> {
        DEFAULTS
            .iter()
            .find(|d| d.screen == screen && d.key == key)
            .map(|d| d.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(screen: ScreenKind, key: Key) -> Vec<Fed> {
        DefaultKeys.feed(screen, key, Duration::ZERO)
    }

    fn native_of(screen: ScreenKind, key: Key) -> Option<ActionId> {
        match feed(screen, key).as_slice() {
            [Fed::Key { native, .. }] => *native,
            other => panic!("expected one Fed::Key, got {other:?}"),
        }
    }

    #[test]
    fn a_default_key_feeds_its_action_as_the_native_of_the_key() {
        assert_eq!(
            feed(ScreenKind::Workspace, plain('r')),
            [Fed::Key {
                key: plain('r'),
                native: Some(ActionId("workspace.refresh"))
            }]
        );
        assert_eq!(native_of(ScreenKind::Workspace, plain('x')), None);
    }

    #[test]
    fn the_unshown_defaults_are_bound() {
        assert_eq!(
            native_of(ScreenKind::Workspace, ENTER),
            Some(ActionId("worktree.open_detail"))
        );
        assert_eq!(
            native_of(ScreenKind::Workspace, ctrl('k')),
            Some(ActionId("workspace.jump_prev"))
        );
        assert_eq!(
            native_of(ScreenKind::Workspace, ctrl('j')),
            Some(ActionId("workspace.jump_next"))
        );
    }

    #[test]
    fn a_key_is_bound_on_its_own_screen_kind_only() {
        assert_eq!(
            native_of(ScreenKind::Worktree, plain('h')),
            Some(ActionId("worktree.cursor_left"))
        );
        assert_eq!(native_of(ScreenKind::Workspace, plain('h')), None);
        assert_eq!(native_of(ScreenKind::History, plain('r')), None);
        assert_eq!(
            native_of(ScreenKind::Agents, plain('i')),
            Some(ActionId("agent_matrix.ws_init"))
        );
    }

    #[test]
    fn no_default_is_a_sequence_and_nothing_is_reported() {
        let mut keys = DefaultKeys;
        let mut notices = Notices::default();
        for key in [plain('r'), plain('x'), ENTER] {
            keys.feed(ScreenKind::Workspace, key, Duration::ZERO);
            assert_eq!(keys.deadline(), None);
            assert!(
                keys.fire_due(ScreenKind::Workspace, Duration::MAX)
                    .is_empty()
            );
        }
        keys.opened(ScreenKind::Workspace, Duration::ZERO, &mut notices);
        assert_eq!(notices.open(Duration::ZERO).count(), 0);
    }

    fn shown(screen: ScreenKind) -> Vec<(String, &'static str)> {
        DefaultKeys
            .natives(screen)
            .into_iter()
            .map(|n| (n.text, n.label))
            .collect()
    }

    #[test]
    fn natives_are_the_footer_actions_in_registry_order() {
        let pairs = |v: &[(&str, &'static str)]| -> Vec<(String, &'static str)> {
            v.iter().map(|(t, l)| ((*t).to_owned(), *l)).collect()
        };
        assert_eq!(
            shown(ScreenKind::Workspace),
            pairs(&[
                ("r", "Refresh"),
                ("L", "Log"),
                ("t", "Cycle layout"),
                ("M", "Agent matrix"),
                ("q", "Quit")
            ])
        );
        assert_eq!(
            shown(ScreenKind::Agents),
            pairs(&[("r", "Refresh"), ("i", "ws init")])
        );
        assert!(shown(ScreenKind::History).is_empty());
    }

    #[test]
    fn a_native_carries_its_action_and_key() {
        let natives = DefaultKeys.natives(ScreenKind::Worktree);
        assert_eq!(natives[2].action, ActionId("worktree.back"));
        assert_eq!(natives[2].key, plain('q'));
    }
}
