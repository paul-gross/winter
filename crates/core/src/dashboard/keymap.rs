//! The keymap of `[keybindings]`: the keys that run the dashboard's actions.

pub(crate) mod actions;
pub(crate) mod plugin_keys;
pub(crate) mod spec;

#[cfg(test)]
#[path = "keymap/plugin_keys_tests.rs"]
mod plugin_keys_tests;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::config_model::Keybindings;
use crate::dashboard::{
    Notice, Notices, ScreenKind, Severity,
    keys::{ActionId, Fed, Focus, KeyDispatch, Native, PluginHandle},
    terminal::Key,
};
use crate::termination::{ConfigError, repr};
use actions::{ACTIONS, EXTENSION_PREFIX};
use plugin_keys::{Area, PluginActions, PluginKeys};

pub(crate) struct Keymap {
    timeout: Duration,
    bound: Vec<(ScreenKind, Bound)>,
    reports: Vec<(ScreenKind, Vec<String>)>,
    held: Option<Held>,
    plugins: PluginKeys,
    focus: Option<Focus>,
}

struct Bound {
    natives: Vec<(Key, ActionId)>,
    singles: HashMap<Key, ActionId>,
    sequences: HashMap<Vec<Key>, ActionId>,
}

struct Held {
    screen: ScreenKind,
    keys: Vec<Key>,
    deadline: Duration,
}

impl Keymap {
    fn bindings(&self, screen: ScreenKind) -> Option<&Bound> {
        self.bound
            .iter()
            .find(|(kind, _)| *kind == screen)
            .map(|(_, bound)| bound)
    }

    /// The plugin bindings of the focused area of `screen`; none when the focus is elsewhere or names nothing.
    fn plugin_area(&self, screen: ScreenKind) -> &[(Vec<Key>, PluginHandle)] {
        let Some(focus) = self.focus.as_ref().filter(|focus| focus.kind == screen) else {
            return &[];
        };
        match focus.scopes.first() {
            Some(scope) => self.plugins.area(Area {
                screen,
                scope: *scope,
            }),
            None => &[],
        }
    }

    /// What `keys` completes on `screen` once nothing longer is awaited: a native, then a plugin binding.
    fn complete(&self, screen: ScreenKind, keys: &[Key]) -> Option<Fed> {
        self.resolve(screen, keys).map(Fed::Action).or_else(|| {
            self.plugin_area(screen)
                .iter()
                .find(|(bound, _)| bound == keys)
                .map(|(_, handle)| Fed::Plugin(*handle))
        })
    }

    /// The compiled plugin bindings and their reports.
    pub(crate) fn plugin_keys(&self) -> &PluginKeys {
        &self.plugins
    }

    fn resolve(&self, screen: ScreenKind, keys: &[Key]) -> Option<ActionId> {
        let bound = self.bindings(screen)?;
        if keys.len() == 1 {
            bound.singles.get(&keys[0]).copied()
        } else {
            bound.sequences.get(keys).copied()
        }
    }

    #[cfg(test)]
    pub(crate) fn build(keybindings: &Keybindings) -> Result<Self, ConfigError> {
        Self::build_with(keybindings, &PluginActions::default())
    }

    /// The keymap of `keybindings` with the plugin bindings of `actions` compiled against its natives.
    pub(crate) fn build_with(
        keybindings: &Keybindings,
        actions: &PluginActions,
    ) -> Result<Self, ConfigError> {
        let leader =
            spec::parse_leader(&keybindings.leader).map_err(|reason| ConfigError::Leader {
                leader: keybindings.leader.clone(),
                reason,
            })?;
        let mut bound = Vec::new();
        let mut reports = Vec::new();
        for screen in [
            ScreenKind::Workspace,
            ScreenKind::Worktree,
            ScreenKind::Standalone,
            ScreenKind::Agents,
        ] {
            let mut messages = Vec::new();
            let mut resolved = Vec::new();
            // Keep screen-local natives first if a shared jump binding collides.
            let local = ACTIONS.iter().filter(|action| action.screen == screen);
            let jumps = ACTIONS.iter().filter(|action| {
                matches!(screen, ScreenKind::Worktree | ScreenKind::Agents)
                    && action.id.focus_key().is_some()
            });
            for action in local.chain(jumps) {
                let default = || {
                    spec::parse(action.default, &leader)
                        .expect("registry defaults parse")
                        .keys
                };
                let keys = match keybindings
                    .bindings
                    .iter()
                    .find(|(id, _)| id == action.id.0)
                {
                    None if action.default.is_empty() => continue,
                    None => default(),
                    Some((_, value)) => {
                        let text = spec::spec_text(value);
                        match spec::parse(&text, &leader) {
                            Ok(parsed) => parsed.keys,
                            Err(reason) if action.default.is_empty() => {
                                messages.push(format!("keybindings: action {}: invalid key spec {} ({reason}); left unbound", repr(action.id.0), repr(&text)));
                                continue;
                            }
                            Err(reason) => {
                                messages.push(format!("keybindings: action {}: invalid key spec {} ({reason}); using default {}", repr(action.id.0), repr(&text), repr(action.default)));
                                default()
                            }
                        }
                    }
                };
                resolved.push((keys, action.id));
            }
            let tokens: HashSet<Key> = resolved
                .iter()
                .filter(|(keys, _)| keys.len() > 1)
                .flat_map(|(keys, _)| keys.iter().copied())
                .collect();
            for (index, (keys, _)) in resolved.iter().enumerate() {
                if resolved[..index].iter().any(|(earlier, _)| earlier == keys) {
                    continue;
                }
                let matches: Vec<ActionId> = resolved
                    .iter()
                    .filter(|(other, _)| other == keys)
                    .map(|(_, id)| *id)
                    .collect();
                if matches.len() > 1 {
                    let mut ids: Vec<&str> = matches.iter().map(|id| id.0).collect();
                    ids.sort_unstable();
                    let winner = if keys.len() == 1 && !tokens.contains(&keys[0]) {
                        matches[0]
                    } else {
                        matches[matches.len() - 1]
                    };
                    let text = keys
                        .iter()
                        .map(spec::key_text)
                        .collect::<Vec<_>>()
                        .join(" ");
                    messages.push(format!(
                        "keybindings: {} all bind {}; only {} takes effect",
                        ids.join(", "),
                        repr(&text),
                        winner.0
                    ));
                }
            }
            let mut bindings = Bound {
                natives: Vec::new(),
                singles: HashMap::new(),
                sequences: HashMap::new(),
            };
            for (keys, id) in resolved {
                if keys.len() > 1 {
                    bindings.sequences.insert(keys, id);
                } else if tokens.contains(&keys[0]) {
                    bindings.singles.insert(keys[0], id);
                } else {
                    bindings.natives.push((keys[0], id));
                }
            }
            if screen == ScreenKind::Workspace {
                for (id, _) in &keybindings.bindings {
                    if !id.starts_with(EXTENSION_PREFIX)
                        && !ACTIONS.iter().any(|action| action.id.0 == id)
                    {
                        messages.push(format!(
                            "keybindings: unknown action id {} in config; ignored",
                            repr(id)
                        ));
                    }
                }
            }
            bound.push((screen, bindings));
            reports.push((screen, messages));
        }
        let natives = |screen: ScreenKind| -> Vec<(Vec<Key>, ActionId)> {
            let Some((_, b)) = bound.iter().find(|(kind, _)| *kind == screen) else {
                return Vec::new();
            };
            b.natives
                .iter()
                .map(|(key, id)| (vec![*key], *id))
                .chain(b.singles.iter().map(|(key, id)| (vec![*key], *id)))
                .chain(b.sequences.iter().map(|(keys, id)| (keys.clone(), *id)))
                .collect()
        };
        let plugins = plugin_keys::compile(keybindings, &leader, &natives, actions);
        Ok(Self {
            timeout: Duration::from_millis(keybindings.timeoutlen.max(0) as u64),
            bound,
            reports,
            held: None,
            plugins,
            focus: None,
        })
    }
}

/// A keymap binding the plugin action `y` and the longer `yp` in every scope, for tests that hold `y`.
#[cfg(test)]
pub(crate) fn y_and_yp_keymap() -> Keymap {
    use crate::dashboard::plugin_manifest::{self, Scope};
    use plugin_keys::PluginEntry;
    let entry = |action: &str, key: &str| PluginEntry {
        plugin: "yank".into(),
        action: action.into(),
        title: action.into(),
        key: key.into(),
        scopes: vec![
            Scope::Workspace,
            Scope::Environment,
            Scope::Worktree,
            Scope::Standalone,
        ],
        dependency_valid: false,
        requires: None,
        mode: plugin_manifest::Mode::Background,
        command: plugin_manifest::Command::of(&["true"]),
    };
    let keybindings = Keybindings {
        leader: "\\".into(),
        timeoutlen: 1000,
        bindings: Vec::new(),
    };
    let actions = PluginActions::from_entries(vec![entry("path", "y"), entry("pr", "yp")]);
    Keymap::build_with(&keybindings, &actions).expect("a keymap")
}

/// Holds `y` in the focus of `screen`, lets `change` act on the screen, refocuses, and answers what is due at the
/// deadline: `y`'s action when the hold survived, nothing when it was dropped.
#[cfg(test)]
pub(crate) fn held_y_after<S: crate::dashboard::Screen>(
    screen: &mut S,
    change: impl FnOnce(&mut S),
) -> Vec<Fed> {
    let mut map = y_and_yp_keymap();
    let y = spec::parse("y", &[]).expect("y").keys[0];
    map.focus(&Focus::of(screen));
    assert!(
        map.feed(screen.kind(), y, Duration::ZERO).is_empty(),
        "y is held"
    );
    change(screen);
    map.focus(&Focus::of(screen));
    map.fire_due(screen.kind(), Duration::from_secs(1))
}

impl KeyDispatch for Keymap {
    fn feed(&mut self, screen: ScreenKind, key: Key, now: Duration) -> Vec<Fed> {
        let key = spec::normalize(key);
        if self.held.as_ref().is_some_and(|held| held.screen != screen) {
            self.held = None;
        }
        let mut candidate = self
            .held
            .as_ref()
            .map_or_else(Vec::new, |held| held.keys.clone());
        candidate.push(key);
        let plugin_longer = self
            .plugin_area(screen)
            .iter()
            .any(|(seq, _)| seq.len() > candidate.len() && seq.starts_with(&candidate));
        if let Some(bound) = self.bindings(screen) {
            let longer = plugin_longer
                || bound
                    .sequences
                    .keys()
                    .any(|seq| seq.len() > candidate.len() && seq.starts_with(&candidate));
            if longer {
                self.held = Some(Held {
                    screen,
                    keys: candidate,
                    deadline: now + self.timeout,
                });
                return Vec::new();
            }
            if let Some(action) = bound.sequences.get(&candidate) {
                let action = *action;
                self.held = None;
                return vec![Fed::Action(action)];
            }
        }
        if candidate.len() > 1
            && let Some(handle) = self
                .plugin_area(screen)
                .iter()
                .find(|(seq, _)| *seq == candidate)
                .map(|(_, handle)| *handle)
        {
            self.held = None;
            return vec![Fed::Plugin(handle)];
        }
        if let Some(held) = self.held.take() {
            let mut result: Vec<Fed> = self.complete(screen, &held.keys).into_iter().collect();
            result.push(Fed::Restart);
            result.extend(self.feed(screen, key, now));
            return result;
        }
        if let Some(fed) = self.complete(screen, &[key]) {
            return vec![fed];
        }
        vec![Fed::Key {
            key,
            native: self.native(screen, key),
        }]
    }

    fn opened(&mut self, screen: ScreenKind, now: Duration, notices: &mut Notices) {
        let native = self
            .reports
            .iter()
            .find(|(kind, _)| *kind == screen)
            .map(|(_, reports)| reports.as_slice())
            .unwrap_or_default();
        let plugin = self.plugins.reports(screen).map(str::to_owned);
        for text in native.iter().cloned().chain(plugin) {
            notices.notify(
                now,
                Notice {
                    hidden_on: Some(ScreenKind::History),
                    batch: None,
                    severity: Severity::Error,
                    title: Some("keybindings".into()),
                    text,
                },
                Duration::from_secs(8),
            );
        }
    }

    fn deadline(&self) -> Option<Duration> {
        self.held.as_ref().map(|held| held.deadline)
    }

    fn fire_due(&mut self, screen: ScreenKind, now: Duration) -> Vec<Fed> {
        if self.held.as_ref().is_some_and(|held| held.screen != screen) {
            self.held = None;
        }
        match self.held.take() {
            Some(held) if now >= held.deadline => {
                self.complete(screen, &held.keys).into_iter().collect()
            }
            kept => {
                self.held = kept;
                Vec::new()
            }
        }
    }

    fn focus(&mut self, focus: &Focus) {
        if self.focus.as_ref() != Some(focus) {
            self.held = None;
            self.focus = Some(focus.clone());
        }
    }

    fn clear_held(&mut self) {
        self.held = None;
    }

    fn plugin_footer(&self, screen: ScreenKind) -> Vec<(String, PluginHandle)> {
        let bound = self.plugin_area(screen);
        let held = self
            .held
            .as_ref()
            .filter(|held| held.screen == screen)
            .map(|held| held.keys.as_slice());
        match held {
            Some(prefix) => bound
                .iter()
                .filter(|(seq, _)| seq.len() > prefix.len() && seq.starts_with(prefix))
                .map(|(seq, handle)| (plugin_keys::keys_text(seq), *handle))
                .collect(),
            None => bound
                .iter()
                .map(|(seq, handle)| (plugin_keys::keys_text(seq), *handle))
                .collect(),
        }
    }

    fn natives(&self, screen: ScreenKind) -> Vec<Native> {
        let Some(bound) = self.bindings(screen) else {
            return Vec::new();
        };
        ACTIONS
            .iter()
            .filter(|action| action.screen == screen)
            .filter_map(|action| {
                let label = action.footer?;
                let (key, _) = bound.natives.iter().find(|(_, id)| *id == action.id)?;
                if self.native(screen, *key) != Some(action.id) {
                    return None;
                }
                Some(Native {
                    action: action.id,
                    key: *key,
                    text: spec::key_text(key),
                    label,
                })
            })
            .collect()
    }

    fn native(&self, screen: ScreenKind, key: Key) -> Option<ActionId> {
        self.bindings(screen)?
            .natives
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, id)| *id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::termination::{ConfigValue, ValueType};

    fn config(entries: &[(&str, &str)]) -> Keybindings {
        Keybindings {
            leader: "\\".into(),
            timeoutlen: 1000,
            bindings: entries
                .iter()
                .map(|(id, value)| {
                    (
                        id.to_string(),
                        ConfigValue {
                            text: format!("{value:?}"),
                            found: ValueType::String,
                        },
                    )
                })
                .collect(),
        }
    }

    fn bound(map: &Keymap, screen: ScreenKind) -> &Bound {
        &map.bound
            .iter()
            .find(|(kind, _)| *kind == screen)
            .unwrap()
            .1
    }

    fn reports(map: &Keymap, screen: ScreenKind) -> &[String] {
        &map.reports
            .iter()
            .find(|(kind, _)| *kind == screen)
            .unwrap()
            .1
    }

    fn keys(text: &str) -> Vec<Key> {
        spec::parse(text, &spec::parse_leader("\\").unwrap())
            .unwrap()
            .keys
    }

    #[test]
    fn agents_gets_q_as_a_key_before_its_native_refresh() {
        let mut map = Keymap::build(&config(&[("agent_matrix.refresh", "q")])).unwrap();
        let q = keys("q")[0];
        assert_eq!(
            map.feed(ScreenKind::Agents, q, Duration::ZERO),
            [Fed::Key {
                key: q,
                native: Some(ActionId("agent_matrix.refresh"))
            }]
        );
    }

    #[test]
    fn agent_init_can_be_remapped_to_lowercase_i() {
        let mut map = Keymap::build(&config(&[("agent_matrix.setup", "i")])).unwrap();
        let i = keys("i")[0];
        assert_eq!(
            map.feed(ScreenKind::Agents, i, Duration::ZERO),
            [Fed::Key {
                key: i,
                native: Some(ActionId("agent_matrix.setup"))
            }]
        );
        assert_eq!(map.native(ScreenKind::Agents, keys("I")[0]), None);
    }

    #[test]
    fn chord_completion_timeout_and_break() {
        let make = || {
            Keymap::build(&config(&[
                ("workspace.open_log", "gl"),
                ("workspace.cycle_layout", "g"),
            ]))
            .unwrap()
        };
        let screen = ScreenKind::Workspace;
        let (g, l, r) = (keys("g")[0], keys("l")[0], keys("r")[0]);
        let ms = Duration::from_millis;
        let mut map = make();
        assert!(map.feed(screen, g, ms(0)).is_empty());
        assert_eq!(map.deadline(), Some(ms(1000)));
        assert_eq!(
            map.feed(screen, l, ms(500)),
            [Fed::Action(ActionId("workspace.open_log"))]
        );
        assert_eq!(map.deadline(), None);
        map.feed(screen, g, ms(0));
        assert!(map.fire_due(screen, ms(999)).is_empty());
        assert_eq!(
            map.fire_due(screen, ms(1000)),
            [Fed::Action(ActionId("workspace.cycle_layout"))]
        );
        assert_eq!(map.deadline(), None);
        map.feed(screen, g, ms(0));
        assert_eq!(
            map.feed(screen, r, ms(10)),
            [
                Fed::Action(ActionId("workspace.cycle_layout")),
                Fed::Restart,
                Fed::Key {
                    key: r,
                    native: Some(ActionId("workspace.refresh"))
                },
            ]
        );
        map.feed(screen, g, ms(0));
        assert_eq!(
            map.feed(screen, g, ms(10)),
            [
                Fed::Action(ActionId("workspace.cycle_layout")),
                Fed::Restart
            ]
        );
        assert_eq!(map.deadline(), Some(ms(1010)));
    }

    #[test]
    fn complete_sequence_prefix_resolves_on_completion_timeout_or_break() {
        let mut map = Keymap::build(&config(&[
            ("workspace.open_log", "ab"),
            ("workspace.cycle_layout", "abc"),
        ]))
        .unwrap();
        let screen = ScreenKind::Workspace;
        let (a, b, c, r) = (keys("a")[0], keys("b")[0], keys("c")[0], keys("r")[0]);
        let ms = Duration::from_millis;
        for start in [0, 2000, 4000] {
            assert!(map.feed(screen, a, ms(start)).is_empty());
            assert!(map.feed(screen, b, ms(start + 100)).is_empty());
            assert_eq!(map.deadline(), Some(ms(start + 1100)));
            match start {
                0 => assert_eq!(
                    map.feed(screen, c, ms(200)),
                    [Fed::Action(ActionId("workspace.cycle_layout"))]
                ),
                2000 => {
                    assert!(map.fire_due(screen, ms(3099)).is_empty());
                    assert_eq!(
                        map.fire_due(screen, ms(3100)),
                        [Fed::Action(ActionId("workspace.open_log"))]
                    );
                }
                _ => assert_eq!(
                    map.feed(screen, r, ms(4200)),
                    [
                        Fed::Action(ActionId("workspace.open_log")),
                        Fed::Restart,
                        Fed::Key {
                            key: r,
                            native: Some(ActionId("workspace.refresh"))
                        }
                    ]
                ),
            }
            assert_eq!(map.deadline(), None);
        }
    }

    #[test]
    fn incomplete_and_cross_screen_holds_are_dropped() {
        let mut map = Keymap::build(&config(&[
            ("workspace.refresh", "abc"),
            ("agent_matrix.refresh", "qq"),
        ]))
        .unwrap();
        let now = Duration::ZERO;
        for key in keys("ab") {
            assert!(map.feed(ScreenKind::Workspace, key, now).is_empty());
        }
        let x = keys("x")[0];
        assert_eq!(
            map.feed(ScreenKind::Workspace, x, now),
            [
                Fed::Restart,
                Fed::Key {
                    key: x,
                    native: None
                }
            ]
        );
        let q = keys("q")[0];
        assert!(map.feed(ScreenKind::Agents, q, now).is_empty());
        assert!(
            map.fire_due(ScreenKind::Agents, Duration::from_secs(1))
                .is_empty()
        );
        let a = keys("a")[0];
        map.feed(ScreenKind::Workspace, a, now);
        assert_eq!(
            map.feed(ScreenKind::Worktree, x, now),
            [Fed::Key {
                key: x,
                native: None
            }]
        );
        map.feed(ScreenKind::Workspace, a, now);
        assert!(
            map.fire_due(ScreenKind::Worktree, Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(map.deadline(), None);
    }

    #[test]
    fn native_footer_and_normalization() {
        use crate::dashboard::terminal::{KeyCode, Modifiers};
        let mut map = Keymap::build(&config(&[
            ("workspace.open_log", "gl"),
            ("workspace.refresh", "<S-tab>"),
        ]))
        .unwrap();
        let now = Duration::ZERO;
        assert_eq!(
            map.natives(ScreenKind::Workspace)[0],
            Native {
                action: ActionId("workspace.refresh"),
                key: keys("<S-tab>")[0],
                text: "shift+tab".into(),
                label: "Refresh",
            }
        );
        map.feed(ScreenKind::Workspace, keys("g")[0], now);
        assert_eq!(
            map.native(ScreenKind::Worktree, keys("q")[0]),
            Some(ActionId("worktree.back"))
        );
        assert_eq!(map.deadline(), Some(Duration::from_secs(1)));
        let tab = Key {
            code: KeyCode::Tab,
            modifiers: Modifiers {
                shift: true,
                ctrl: false,
                alt: false,
            },
        };
        assert_eq!(
            map.feed(ScreenKind::Workspace, tab, now),
            [
                Fed::Restart,
                Fed::Key {
                    key: keys("<S-tab>")[0],
                    native: Some(ActionId("workspace.refresh"))
                }
            ]
        );
        for key in [keys("r")[0], tab] {
            let normalized = spec::normalize(key);
            assert_eq!(
                map.feed(ScreenKind::History, key, now),
                [Fed::Key {
                    key: normalized,
                    native: None
                }]
            );
        }
        let defaults = Keymap::build(&config(&[])).unwrap();
        assert_eq!(
            defaults
                .natives(ScreenKind::Workspace)
                .iter()
                .map(|n| (n.text.as_str(), n.label))
                .collect::<Vec<_>>(),
            [
                ("r", "Refresh"),
                ("F", "Fetch all"),
                ("I", "Setup all"),
                ("P", "Pull all"),
                ("M", "Merge {main}"),
                ("t", "Cycle layout"),
                ("q", "Quit")
            ]
        );
        assert!(defaults.natives(ScreenKind::History).is_empty());
        let sequence = Keymap::build(&config(&[("workspace.open_log", "<leader>l")])).unwrap();
        assert!(
            !sequence
                .natives(ScreenKind::Workspace)
                .iter()
                .any(|n| n.label == "Log")
        );
        let collision = Keymap::build(&config(&[("workspace.open_log", "r")])).unwrap();
        assert_eq!(
            collision
                .natives(ScreenKind::Workspace)
                .iter()
                .filter(|n| n.text == "r")
                .map(|n| n.label)
                .collect::<Vec<_>>(),
            ["Refresh"]
        );
    }

    #[test]
    fn opened_posts_ordered_reports_without_changing_hold() {
        let mut map = Keymap::build(&config(&[
            ("workspace.refresh", "<C-r"),
            ("workspace.open_log", "r"),
            ("workspace.cycle_layout", "gl"),
            ("unknown", "x"),
        ]))
        .unwrap();
        let now = Duration::from_secs(2);
        map.feed(ScreenKind::Workspace, keys("g")[0], now);
        let deadline = map.deadline();
        let expected = reports(&map, ScreenKind::Workspace).to_vec();
        let mut notices = Notices::default();
        map.opened(ScreenKind::Workspace, now, &mut notices);
        assert_eq!(map.deadline(), deadline);
        let posted: Vec<_> = notices.open(now).collect();
        assert_eq!(posted.len(), 3);
        assert_eq!(
            posted.iter().map(|n| &n.text).collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        assert!(posted.iter().all(|n| n.severity == Severity::Error && n.title.as_deref() == Some("keybindings")));
        assert_eq!(notices.open(now + Duration::from_secs(8)).count(), 3);
        assert_eq!(
            notices
                .open(now + Duration::from_secs(8) + Duration::from_millis(1))
                .count(),
            0
        );
        map.opened(ScreenKind::History, now, &mut notices);
        assert_eq!(notices.open(now).count(), 3);
    }

    #[test]
    fn defaults_and_registry() {
        let map = Keymap::build(&config(&[])).unwrap();
        assert_eq!(map.timeout, Duration::from_millis(1000));
        assert!(map.held.is_none());
        for action in ACTIONS {
            if action.default.is_empty() {
                assert!(
                    !bound(&map, action.screen)
                        .natives
                        .iter()
                        .any(|(_, id)| *id == action.id)
                );
                continue;
            }
            let parsed = keys(action.default);
            assert_eq!(parsed.len(), 1);
            assert!(
                bound(&map, action.screen)
                    .natives
                    .contains(&(parsed[0], action.id))
            );
        }
        assert!(map.reports.iter().all(|(_, messages)| messages.is_empty()));
        assert!(
            !map.bound
                .iter()
                .any(|(screen, _)| *screen == ScreenKind::History)
        );
        assert_eq!(ACTIONS.len(), 24);
    }

    #[test]
    fn invalid_unknown_and_extension() {
        let map = Keymap::build(&config(&[
            ("workspace.refresh", "<C-r"),
            ("history.clear", "x"),
            ("nope", "y"),
            ("plugin.codediff", "<leader>d"),
        ]))
        .unwrap();
        let r = reports(&map, ScreenKind::Workspace);
        assert_eq!(r.len(), 3);
        assert_eq!(
            r[0],
            "keybindings: action 'workspace.refresh': invalid key spec '<C-r' (unclosed '<' in '<C-r'); using default 'r'"
        );
        assert!(r[1].contains("'history.clear'"));
        assert!(r[2].contains("'nope'"));
        assert!(
            bound(&map, ScreenKind::Workspace)
                .natives
                .contains(&(keys("r")[0], ActionId("workspace.refresh")))
        );
        assert!(reports(&map, ScreenKind::Worktree).is_empty());
    }

    #[test]
    fn collisions_and_sequence_tokens() {
        let map = Keymap::build(&config(&[
            ("workspace.open_log", "r"),
            ("worktree.refresh", "q"),
            ("workspace.jump_next", "gd"),
            ("workspace.jump_prev", "gd"),
        ]))
        .unwrap();
        let r = reports(&map, ScreenKind::Workspace);
        assert_eq!(r.len(), 2);
        assert_eq!(
            r[0],
            "keybindings: workspace.open_log, workspace.refresh all bind 'r'; only workspace.refresh takes effect"
        );
        assert!(r[1].contains("only workspace.jump_next takes effect"));
        assert_eq!(
            bound(&map, ScreenKind::Workspace).sequences[&keys("gd")],
            ActionId("workspace.jump_next")
        );
        assert!(
            reports(&map, ScreenKind::Worktree)[0].contains("only worktree.refresh takes effect")
        );
        let map = Keymap::build(&config(&[
            ("workspace.jump_next", "gj"),
            ("workspace.refresh", "j"),
        ]))
        .unwrap();
        let b = bound(&map, ScreenKind::Workspace);
        assert_eq!(b.singles[&keys("j")[0]], ActionId("workspace.refresh"));
        assert_eq!(b.sequences[&keys("gj")], ActionId("workspace.jump_next"));
        assert!(!b.natives.iter().any(|(key, _)| *key == keys("j")[0]));
    }

    #[test]
    fn invalid_before_collision() {
        let map = Keymap::build(&config(&[
            ("workspace.refresh", "<C-r"),
            ("workspace.open_log", "r"),
        ]))
        .unwrap();
        let r = reports(&map, ScreenKind::Workspace);
        assert_eq!(r.len(), 2);
        assert!(r[0].contains("invalid key spec"));
        assert!(r[1].contains("all bind"));
    }

    #[test]
    fn leader_and_timeout() {
        for leader in ["", "<leader>", "<foo>"] {
            let mut c = config(&[]);
            c.leader = leader.into();
            let err = match Keymap::build(&c) {
                Err(err) => err,
                Ok(_) => panic!("invalid leader accepted"),
            };
            assert!(matches!(err, ConfigError::Leader { .. }));
            assert!(err.to_string().contains("keybindings.leader"));
        }
        for (leader, expected) in [(",", ",r"), ("ab", "abr")] {
            let mut c = config(&[("workspace.refresh", "<leader>r")]);
            c.leader = leader.into();
            let map = Keymap::build(&c).unwrap();
            assert_eq!(
                bound(&map, ScreenKind::Workspace).sequences[&keys(expected)],
                ActionId("workspace.refresh")
            );
            assert!(
                !bound(&map, ScreenKind::Workspace)
                    .sequences
                    .contains_key(&keys("\\r"))
            );
        }
        for (input, output) in [(-5, 0), (0, 0), (250, 250)] {
            let mut c = config(&[]);
            c.timeoutlen = input;
            assert_eq!(
                Keymap::build(&c).unwrap().timeout,
                Duration::from_millis(output)
            );
        }
    }
}
