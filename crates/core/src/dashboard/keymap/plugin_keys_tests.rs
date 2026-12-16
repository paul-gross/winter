use std::time::Duration;

use super::plugin_keys::{Area, PluginActions, PluginEntry};
use super::*;
use crate::dashboard::detail::TableTarget;
use crate::dashboard::plugin_manifest::Scope::{
    self, Environment, Standalone, Workspace, Worktree,
};
use crate::dashboard::plugin_manifest::{Command, Mode};
use crate::dashboard::selection::FocusIdentity;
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

fn entry(id: &str, key: &str, scopes: &[Scope]) -> PluginEntry {
    let (plugin, action) = id.split_once('.').unwrap();
    PluginEntry {
        plugin: plugin.into(),
        action: action.into(),
        title: format!("Title of {id}"),
        key: key.into(),
        scopes: scopes.to_vec(),
        dependency_valid: false,
        requires: None,
        mode: Mode::Background,
        command: Command::of(&["true"]),
    }
}

fn key(text: &str) -> Key {
    spec::parse(text, &spec::parse_leader("\\").unwrap())
        .unwrap()
        .keys[0]
}

/// A focus on `kind` naming `name`, whose chain starts at `scope`.
fn focus(kind: ScreenKind, scope: Scope, name: &str, generation: u64) -> Focus {
    let (identity, scopes) = match scope {
        Worktree => (
            FocusIdentity::Worktree {
                environment: "feat".into(),
                repository: name.into(),
            },
            vec![Worktree, Environment, Workspace],
        ),
        Environment => (
            FocusIdentity::Environment {
                environment: name.into(),
            },
            vec![Environment, Workspace],
        ),
        Standalone => (
            FocusIdentity::Table {
                name: name.into(),
                kind: TableTarget::Standalone,
            },
            vec![Standalone, Workspace],
        ),
        Workspace => (FocusIdentity::Workspace, vec![Workspace]),
    };
    Focus {
        screen: 7,
        kind,
        identity,
        scopes,
        generation,
    }
}

fn reports(map: &Keymap) -> Vec<String> {
    map.plugin_keys().all_reports()
}

fn bound(map: &Keymap, screen: ScreenKind, scope: Scope) -> Vec<(String, u32)> {
    map.plugin_keys()
        .area(Area { screen, scope })
        .iter()
        .map(|(keys, handle)| (plugin_keys::keys_text(keys), handle.0))
        .collect()
}

fn fed_in(map: &mut Keymap, kind: ScreenKind, scope: Scope, text: &str) -> Vec<Fed> {
    map.focus(&focus(kind, scope, "web", 1));
    map.feed(kind, key(text), Duration::ZERO)
}

fn area_actions() -> PluginActions {
    let mut requires = entry("obs.diff", "d", &[Workspace]);
    requires.requires = Some("status".into());
    PluginActions::from_entries(vec![
        // 0: `o` at a worktree or a standalone.
        entry("nvim.open", "o", &[Worktree, Standalone]),
        // 1: `o` at an environment, so also at a worktree's environment.
        entry("finder.reveal", "o", &[Environment]),
        // 2 and 3: `b` in areas that never meet.
        entry("gitlab.browse", "b", &[Standalone]),
        entry("tig.log", "b", &[Environment]),
        // 4: a native key on every dashboard screen.
        entry("x.refresh", "r", &[Workspace]),
        // 5: an invalid override falls back to the declared key.
        entry("y.go", "g", &[Workspace]),
        // 6: an override on a native key falls back to the declared key.
        entry("y.zip", "z", &[Workspace]),
        // 7 to 9: a hard exit, a tab key and an invalid default are left unbound.
        entry("bad.quit", "a<C-c>", &[Workspace]),
        entry("bad.tab", "1", &[Workspace]),
        entry("bad.spec", "<oops", &[Workspace]),
        // 10: cannot be dispatched, so binds nothing and shadows nothing.
        requires,
    ])
}

fn area_map() -> Keymap {
    Keymap::build_with(
        &config(&[
            ("plugin.y.go", "<C-r"),
            ("plugin.y.zip", "q"),
            ("plugin.gone.away", "x"),
        ]),
        &area_actions(),
    )
    .unwrap()
}

#[test]
fn o_binds_by_area_reuses_disjoint_keys_and_suppresses_an_overlap_only_where_it_is_active() {
    let map = area_map();
    for screen in [ScreenKind::Workspace, ScreenKind::Worktree] {
        assert!(
            !bound(&map, screen, Worktree)
                .iter()
                .any(|(text, _)| text == "o"),
            "{screen:?}"
        );
        assert!(bound(&map, screen, Worktree).contains(&("b".into(), 3)));
        assert!(bound(&map, screen, Environment).contains(&("o".into(), 1)));
        assert!(bound(&map, screen, Environment).contains(&("b".into(), 3)));
    }
    for screen in [ScreenKind::Workspace, ScreenKind::Standalone] {
        assert!(bound(&map, screen, Standalone).contains(&("o".into(), 0)));
        assert!(bound(&map, screen, Standalone).contains(&("b".into(), 2)));
    }
    let overlaps: Vec<String> = reports(&map)
        .into_iter()
        .filter(|text| text.contains("all bind"))
        .collect();
    assert_eq!(
        overlaps,
        [
            "keybindings: plugin.nvim.open, plugin.finder.reveal all bind 'o' in worktree focus on the overview; none takes effect there",
            "keybindings: plugin.nvim.open, plugin.finder.reveal all bind 'o' in worktree focus on the environment detail; none takes effect there",
        ]
    );
}

#[test]
fn natives_exits_tabs_and_bad_specs_are_reported_and_left_unbound() {
    let map = area_map();
    let all = reports(&map);
    let has = |needle: &str| all.iter().any(|text| text.contains(needle));
    assert!(has(
        "plugin.x.refresh: declared key 'r' conflicts with workspace.refresh bound to 'r' on the overview; left unbound there"
    ));
    assert!(has(
        "plugin.y.go: invalid key spec '<C-r' (unclosed '<' in '<C-r'); trying declared key 'g'"
    ));
    assert!(has(
        "plugin.y.zip: 'q' conflicts with app.quit bound to 'q' on the overview; trying declared key 'z'"
    ));
    assert!(has(
        "plugin.bad.quit: declared key 'a<C-c>' holds a key that quits"
    ));
    assert!(has(
        "plugin.bad.tab: declared key '1' starts with '1', which the dashboard keeps"
    ));
    assert!(has("plugin.bad.spec: invalid declared key '<oops'"));
    assert!(has("plugin.obs.diff requires observation 'status'"));
    assert!(has(
        "'plugin.gone.away' = \"x\" names no enabled plugin action; ignored"
    ));
    let workspace = bound(&map, ScreenKind::Workspace, Workspace);
    assert_eq!(workspace, [("g".into(), 5), ("z".into(), 6)]);
    // Reports are posted on the screen they concern; nothing is fatal.
    let mut notices = Notices::default();
    let mut map = map;
    map.opened(ScreenKind::Workspace, Duration::ZERO, &mut notices);
    assert!(
        notices
            .open(Duration::ZERO)
            .any(|notice| notice.text.contains("plugin.gone.away"))
    );
}

#[test]
fn a_key_resolves_to_the_binding_of_the_focused_area_and_natives_still_win() {
    let mut map = area_map();
    let o = key("o");
    let none = |key| vec![Fed::Key { key, native: None }];
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Worktree, "o"),
        none(o)
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Environment, "o"),
        [Fed::Plugin(PluginHandle(1))]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Standalone, Standalone, "o"),
        [Fed::Plugin(PluginHandle(0))]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Workspace, "o"),
        none(o)
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Standalone, "b"),
        [Fed::Plugin(PluginHandle(2))]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Worktree, Worktree, "b"),
        [Fed::Plugin(PluginHandle(3))]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Workspace, "r"),
        [Fed::Key {
            key: key("r"),
            native: Some(ActionId("workspace.refresh"))
        }]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Workspace, "q"),
        [Fed::Key {
            key: key("q"),
            native: Some(ActionId("app.quit"))
        }]
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Workspace, "<C-c>"),
        none(key("<C-c>"))
    );
    assert_eq!(
        fed_in(&mut map, ScreenKind::Workspace, Workspace, "z"),
        [Fed::Plugin(PluginHandle(6))]
    );
    // An unfocused screen and other tabs bind no plugin key.
    map.focus(&Focus {
        screen: 9,
        kind: ScreenKind::Workspace,
        identity: FocusIdentity::None,
        scopes: Vec::new(),
        generation: 0,
    });
    assert_eq!(map.feed(ScreenKind::Workspace, o, Duration::ZERO), none(o));
    assert_eq!(
        map.feed(ScreenKind::History, key("z"), Duration::ZERO),
        none(key("z"))
    );
}

fn sequence_map() -> Keymap {
    Keymap::build_with(
        &config(&[]),
        &PluginActions::from_entries(vec![
            entry("yank.path", "y", &[Worktree]),
            entry("yank.pr", "yp", &[Worktree]),
            entry("zed.zap", "zz", &[Worktree]),
        ]),
    )
    .unwrap()
}

#[test]
fn y_waits_for_yp_completes_on_p_fires_on_timeout_and_breaks_on_a_mismatch() {
    let mut map = sequence_map();
    let screen = ScreenKind::Workspace;
    let ms = Duration::from_millis;
    map.focus(&focus(screen, Worktree, "web", 1));
    let (y, p, r) = (key("y"), key("p"), key("r"));

    assert!(map.feed(screen, y, ms(0)).is_empty());
    assert_eq!(map.deadline(), Some(ms(1000)));
    assert_eq!(map.plugin_footer(screen), [("y p".into(), PluginHandle(1))]);
    assert_eq!(map.feed(screen, p, ms(400)), [Fed::Plugin(PluginHandle(1))]);
    assert_eq!(map.deadline(), None);
    assert_eq!(
        map.plugin_footer(screen),
        [
            ("y".into(), PluginHandle(0)),
            ("y p".into(), PluginHandle(1)),
            ("z z".into(), PluginHandle(2)),
        ]
    );

    assert!(map.feed(screen, y, ms(2000)).is_empty());
    assert!(map.fire_due(screen, ms(2999)).is_empty());
    assert_eq!(
        map.fire_due(screen, ms(3000)),
        [Fed::Plugin(PluginHandle(0))]
    );
    assert_eq!(map.deadline(), None);

    assert!(map.feed(screen, y, ms(4000)).is_empty());
    assert_eq!(
        map.feed(screen, r, ms(4100)),
        [
            Fed::Plugin(PluginHandle(0)),
            Fed::Restart,
            Fed::Key {
                key: r,
                native: Some(ActionId("workspace.refresh"))
            }
        ]
    );

    // A plugin-only prefix with no exact match is dropped on a mismatch, and the new key is processed afresh.
    assert!(map.feed(screen, key("z"), ms(5000)).is_empty());
    assert_eq!(map.plugin_footer(screen), [("z z".into(), PluginHandle(2))]);
    assert_eq!(
        map.feed(screen, y, ms(5100)),
        vec![Fed::Restart],
        "y starts a new hold"
    );
    assert_eq!(
        map.fire_due(screen, ms(6100)),
        [Fed::Plugin(PluginHandle(0))]
    );
}

#[test]
fn a_held_sequence_is_dropped_when_the_selection_target_or_generation_changes() {
    let screen = ScreenKind::Workspace;
    let ms = Duration::from_millis;
    let y = key("y");
    let changes = [
        focus(screen, Worktree, "api", 1),
        focus(screen, Environment, "feat", 1),
        focus(screen, Worktree, "web", 2),
        Focus {
            screen: 8,
            ..focus(screen, Worktree, "web", 1)
        },
    ];
    for changed in changes {
        let mut map = sequence_map();
        map.focus(&focus(screen, Worktree, "web", 1));
        assert!(map.feed(screen, y, ms(0)).is_empty());
        map.focus(&changed);
        assert_eq!(map.deadline(), None, "{changed:?}");
        assert!(map.fire_due(screen, ms(5000)).is_empty());
        // The next key starts afresh in the new focus rather than completing the old sequence.
        let fed = map.feed(screen, key("p"), ms(10));
        assert_eq!(
            fed,
            [Fed::Key {
                key: key("p"),
                native: None
            }],
            "{changed:?}"
        );
    }
    // The same focus fed again keeps the hold.
    let mut map = sequence_map();
    let same = focus(screen, Worktree, "web", 1);
    map.focus(&same);
    map.feed(screen, y, ms(0));
    map.focus(&same);
    assert_eq!(
        map.fire_due(screen, ms(1000)),
        [Fed::Plugin(PluginHandle(0))]
    );
}
