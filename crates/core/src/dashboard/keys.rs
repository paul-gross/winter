//! The dashboard's key seam: the name of an action a screen performs, the dispatch that turns keys into actions, and
//! its native bindings.

use std::time::Duration;

use super::plugin_manifest::Scope;
use super::selection::FocusIdentity;
use super::terminal::{Key, KeyCode, Modifiers};
use super::{Notices, ScreenKind};

/// The name of an action of the keymap's action registry, such as `workspace.refresh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ActionId(pub &'static str);

impl ActionId {
    /// Use the screen's fixed focus navigation after resolving the remappable action.
    pub(super) fn focus_key(self) -> Option<Key> {
        let code = match self.0 {
            "workspace.jump_next" => KeyCode::Tab,
            "workspace.jump_prev" => KeyCode::BackTab,
            _ => return None,
        };
        Some(Key {
            code,
            modifiers: Modifiers::default(),
        })
    }
}

/// An opaque reference to one enabled plugin action of the session. The session resolves its labels; the keymap
/// only hands it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PluginHandle(pub(crate) u32);

/// The focused area keys are resolved in: the screen instance, what its focus names, the scopes that focus applies
/// to (most specific first), and the generation of the snapshot it was read from. Any change drops a held sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Focus {
    pub screen: u64,
    pub kind: ScreenKind,
    pub identity: FocusIdentity,
    pub scopes: Vec<Scope>,
    pub generation: u64,
}

/// What a fed key completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fed {
    /// The preceding hold broke. The physical key starts a fresh sequence,
    /// even if that sequence produces no action until a later key or timeout.
    Restart,
    Action(ActionId),
    /// A plugin action bound in the focused area.
    Plugin(PluginHandle),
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
    /// The actions of a held sequence that is due: only `Fed::Action` and `Fed::Plugin`.
    fn fire_due(&mut self, screen: ScreenKind, now: Duration) -> Vec<Fed>;
    /// The focused area the next keys are resolved in; a change drops a held sequence.
    fn focus(&mut self, _focus: &Focus) {}
    /// Drops a held key sequence, as when the terminal was away and the keys typed since mean nothing to it.
    fn clear_held(&mut self);
    /// The plugin bindings the footer shows for `screen`: while a sequence is held, the plugin continuations of it;
    /// otherwise every plugin binding of the focused area. Each with its key text, in registry order.
    fn plugin_footer(&self, _screen: ScreenKind) -> Vec<(String, PluginHandle)> {
        Vec::new()
    }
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

#[cfg(test)]
mod tests {
    use super::super::default_test_keymap;
    use super::super::terminal::{KeyCode, Modifiers};
    use super::*;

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

    fn feed(screen: ScreenKind, key: Key) -> Vec<Fed> {
        default_test_keymap().feed(screen, key, Duration::ZERO)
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
            native_of(ScreenKind::Agents, plain('I')),
            Some(ActionId("agent_matrix.setup"))
        );
        assert_eq!(native_of(ScreenKind::Agents, plain('i')), None);
    }

    #[test]
    fn no_default_is_a_sequence_and_nothing_is_reported() {
        let mut keys = default_test_keymap();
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
        default_test_keymap()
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
                ("F", "Fetch all"),
                ("I", "Setup all"),
                ("P", "Pull all"),
                ("M", "Merge {main}"),
                ("t", "Cycle layout"),
                ("q", "Quit")
            ])
        );
        assert_eq!(
            shown(ScreenKind::Agents),
            pairs(&[("r", "Refresh"), ("I", "setup")])
        );
        assert!(shown(ScreenKind::History).is_empty());
    }

    #[test]
    fn a_native_carries_its_action_and_key() {
        let natives = default_test_keymap().natives(ScreenKind::Worktree);
        assert_eq!(natives[1].action, ActionId("worktree.back"));
        assert_eq!(natives[1].key, plain('q'));
    }
}
