//! The keymap of `[keybindings]`: the keys that run the dashboard's actions.

pub(crate) mod actions;
pub(crate) mod spec;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::config_model::Keybindings;
use crate::dashboard::{ScreenKind, keys::ActionId, terminal::Key};
use crate::termination::{ConfigError, repr};
use actions::{ACTIONS, EXTENSION_PREFIX};

pub(crate) struct Keymap {
    timeout: Duration,
    bound: Vec<(ScreenKind, Bound)>,
    reports: Vec<(ScreenKind, Vec<String>)>,
    held: Option<Held>,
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
    pub(crate) fn build(keybindings: &Keybindings) -> Result<Self, ConfigError> {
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
            for action in ACTIONS.iter().filter(|action| action.screen == screen) {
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
                    None => default(),
                    Some((_, value)) => {
                        let text = spec::spec_text(value);
                        match spec::parse(&text, &leader) {
                            Ok(parsed) => parsed.keys,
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
        Ok(Self {
            timeout: Duration::from_millis(keybindings.timeoutlen.max(0) as u64),
            bound,
            reports,
            held: None,
        })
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
    fn defaults_and_registry() {
        let map = Keymap::build(&config(&[])).unwrap();
        assert_eq!(map.timeout, Duration::from_millis(1000));
        assert!(map.held.is_none());
        for action in ACTIONS {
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
        assert_eq!(ACTIONS.len(), 20);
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
