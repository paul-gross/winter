//! Plugin action bindings: the session's table of enabled plugin actions, and the keys that run them in each
//! focused area beside the native keymap.
//!
//! A binding is compiled per area a focus can be in, never per screen alone: an action is active in an area when
//! its declared scopes meet that area's scope chain. Fixed exits, tab navigation, screen-owned keys and the resolved
//! native bindings always win; a plugin key that would shadow one of them, or be a prefix of one, is refused. Two
//! plugin actions binding the same keys in an area are both left out of that area only.

use std::collections::HashMap;

use crate::config_model::Keybindings;
use crate::dashboard::keys::{ActionId, PluginHandle};
use crate::dashboard::plugin_manifest::{Command, Mode, Scope};
use crate::dashboard::plugins::{MIGRATION_GUIDE, PluginRegistry};
use crate::dashboard::selection::resolve_scope;
use crate::dashboard::tabs::Tab;
use crate::dashboard::terminal::{Key, KeyCode, Modifiers};
use crate::dashboard::{ScreenKind, quits};
use crate::termination::repr;

use super::actions::EXTENSION_PREFIX;
use super::spec;

/// One enabled plugin action as the session knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginEntry {
    pub plugin: String,
    pub action: String,
    pub title: String,
    /// The key as declared.
    pub key: String,
    pub scopes: Vec<Scope>,
    /// The owner declares the required observer for every action scope.
    pub dependency_valid: bool,
    pub requires: Option<String>,
    pub mode: Mode,
    pub command: Command,
}

impl PluginEntry {
    /// The binding id, `plugin.<plugin>.<action>`.
    pub(crate) fn binding_id(&self) -> String {
        format!("{EXTENSION_PREFIX}{}.{}", self.plugin, self.action)
    }
}

/// Every action of every enabled plugin, in registry order. A [`PluginHandle`] is a position in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PluginActions {
    entries: Vec<PluginEntry>,
}

impl PluginActions {
    pub(crate) fn from_registry(registry: &PluginRegistry) -> Self {
        let entries = registry
            .sources()
            .iter()
            .filter(|source| source.is_enabled())
            .filter_map(|source| Some((source.id.as_ref()?, source)))
            .flat_map(|(plugin, source)| {
                source.actions.iter().map(|action| PluginEntry {
                    plugin: plugin.clone(),
                    action: action.id.clone(),
                    title: action.title.clone(),
                    key: action.key.clone(),
                    scopes: action.scopes.clone(),
                    dependency_valid: action.requires.as_ref().is_none_or(|id| {
                        source.observations.iter().any(|observer| {
                            observer.id == *id
                                && action
                                    .scopes
                                    .iter()
                                    .all(|scope| observer.scopes.contains(scope))
                        })
                    }),
                    requires: action.requires.clone(),
                    mode: action.mode,
                    command: action.command.clone(),
                })
            })
            .collect();
        Self { entries }
    }

    #[cfg(test)]
    pub(crate) fn from_entries(entries: Vec<PluginEntry>) -> Self {
        Self { entries }
    }

    pub(crate) fn get(&self, handle: PluginHandle) -> Option<&PluginEntry> {
        self.entries.get(handle.0 as usize)
    }

    fn handles(&self) -> impl Iterator<Item = (PluginHandle, &PluginEntry)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| Some((PluginHandle(u32::try_from(index).ok()?), entry)))
    }
}

/// A focused area plugin keys are compiled for: a screen and the most specific scope its focus applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Area {
    pub screen: ScreenKind,
    pub scope: Scope,
}

/// Every area a focus can be in, in report order.
pub(crate) const AREAS: [Area; 8] = {
    use Scope::{Environment, Standalone, Workspace, Worktree};
    const fn area(screen: ScreenKind, scope: Scope) -> Area {
        Area { screen, scope }
    }
    [
        area(ScreenKind::Workspace, Worktree),
        area(ScreenKind::Workspace, Environment),
        area(ScreenKind::Workspace, Standalone),
        area(ScreenKind::Workspace, Workspace),
        area(ScreenKind::Worktree, Worktree),
        area(ScreenKind::Worktree, Environment),
        area(ScreenKind::Standalone, Standalone),
        area(ScreenKind::Standalone, Workspace),
    ]
};

impl Area {
    /// The scopes a focus in this area applies to, most specific first.
    fn chain(self) -> &'static [Scope] {
        match self.scope {
            Scope::Worktree => &[Scope::Worktree, Scope::Environment, Scope::Workspace],
            Scope::Environment => &[Scope::Environment, Scope::Workspace],
            Scope::Standalone => &[Scope::Standalone, Scope::Workspace],
            Scope::Workspace => &[Scope::Workspace],
        }
    }

    /// How the area reads in a report or in Diagnostics.
    pub(crate) fn label(self) -> String {
        format!(
            "{} focus on the {}",
            self.scope.name(),
            screen_name(self.screen)
        )
    }
}

fn screen_name(screen: ScreenKind) -> &'static str {
    match screen {
        ScreenKind::Workspace => "overview",
        ScreenKind::Worktree => "environment detail",
        ScreenKind::Standalone => "repository detail",
        ScreenKind::History => "diagnostics",
        ScreenKind::Services => "services",
        ScreenKind::Agents => "agent view",
        ScreenKind::Winter => "winter",
    }
}

/// A plugin binding that takes effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Effective {
    pub area: Area,
    pub keys: Vec<Key>,
    pub handle: PluginHandle,
}

/// The compiled plugin bindings and what compiling them found.
#[derive(Debug, Default)]
pub(crate) struct PluginKeys {
    areas: HashMap<Area, Vec<(Vec<Key>, PluginHandle)>>,
    /// Each report with the screen it is posted on when that screen opens.
    reports: Vec<(ScreenKind, String)>,
}

impl PluginKeys {
    /// The bindings of `area`, in registry order.
    pub(crate) fn area(&self, area: Area) -> &[(Vec<Key>, PluginHandle)] {
        self.areas.get(&area).map_or(&[], Vec::as_slice)
    }

    /// The reports to post when `screen` opens.
    pub(crate) fn reports(&self, screen: ScreenKind) -> impl Iterator<Item = &str> {
        self.reports
            .iter()
            .filter(move |(kind, _)| *kind == screen)
            .map(|(_, text)| text.as_str())
    }

    /// Every report, each once, in the order found.
    pub(crate) fn all_reports(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for (_, text) in &self.reports {
            if !seen.contains(text) {
                seen.push(text.clone());
            }
        }
        seen
    }

    /// Every binding that takes effect, by area in [`AREAS`] order, then registry order.
    pub(crate) fn effective(&self) -> Vec<Effective> {
        AREAS
            .iter()
            .flat_map(|area| {
                self.area(*area).iter().map(|(keys, handle)| Effective {
                    area: *area,
                    keys: keys.clone(),
                    handle: *handle,
                })
            })
            .collect()
    }

    fn report(&mut self, screen: ScreenKind, text: String) {
        if !self
            .reports
            .iter()
            .any(|(kind, seen)| *kind == screen && *seen == text)
        {
            self.reports.push((screen, text));
        }
    }
}

/// The keys of every native binding of a screen, with the action each runs.
pub(crate) type Natives<'a> = &'a dyn Fn(ScreenKind) -> Vec<(Vec<Key>, ActionId)>;

/// Compiles the plugin bindings of `actions` against `natives` under `keybindings` and the parsed `leader`.
pub(crate) fn compile(
    keybindings: &Keybindings,
    leader: &[Key],
    natives: Natives<'_>,
    actions: &PluginActions,
) -> PluginKeys {
    let mut compiled = PluginKeys::default();
    let general = ScreenKind::Workspace;
    let mut candidates: HashMap<Area, Vec<(Vec<Key>, PluginHandle)>> = HashMap::new();
    for (handle, entry) in actions.handles() {
        let id = entry.binding_id();
        if let Some(observation) = entry.requires.as_ref().filter(|_| !entry.dependency_valid) {
            compiled.report(
                general,
                format!(
                    "keybindings: {id} requires observation {}, which is missing or does not cover every scope; left unbound",
                    repr(observation)
                ),
            );
            continue;
        }
        let overridden = keybindings
            .bindings
            .iter()
            .find(|(bound, _)| *bound == id)
            .map(|(_, value)| spec::spec_text(value));
        let overridden = overridden.and_then(|text| match spec::parse(&text, leader) {
            Ok(parsed) => Some((text, parsed.keys)),
            Err(reason) => {
                compiled.report(
                    general,
                    format!(
                        "keybindings: {id}: invalid key spec {} ({reason}); trying declared key {}",
                        repr(&text),
                        repr(&entry.key)
                    ),
                );
                None
            }
        });
        let declared = match spec::parse(&entry.key, leader) {
            Ok(parsed) => Some(parsed.keys),
            Err(reason) => {
                // Only reported when the declared key is the one tried.
                let text = format!(
                    "keybindings: {id}: invalid declared key {} ({reason}); left unbound",
                    repr(&entry.key)
                );
                if overridden.is_none() {
                    compiled.report(general, text);
                }
                None
            }
        };
        for area in AREAS {
            if resolve_scope(&entry.scopes, area.chain()).is_none() {
                continue;
            }
            let screen_natives = natives(area.screen);
            let mut chosen = None;
            if let Some((text, keys)) = &overridden {
                match refusal(area.screen, keys, &screen_natives) {
                    None => chosen = Some(keys.clone()),
                    Some(why) => compiled.report(
                        area.screen,
                        format!(
                            "keybindings: {id}: {} {why} on the {}; trying declared key {}",
                            repr(text),
                            screen_name(area.screen),
                            repr(&entry.key)
                        ),
                    ),
                }
            }
            if chosen.is_none() {
                match &declared {
                    Some(keys) => match refusal(area.screen, keys, &screen_natives) {
                        None => chosen = Some(keys.clone()),
                        Some(why) => compiled.report(
                            area.screen,
                            format!(
                                "keybindings: {id}: declared key {} {why} on the {}; left unbound there",
                                repr(&entry.key),
                                screen_name(area.screen)
                            ),
                        ),
                    },
                    None if overridden.is_some() => compiled.report(
                        general,
                        format!(
                            "keybindings: {id}: invalid declared key {}; left unbound",
                            repr(&entry.key)
                        ),
                    ),
                    None => {}
                }
            }
            if let Some(keys) = chosen {
                candidates.entry(area).or_default().push((keys, handle));
            }
        }
    }
    for area in AREAS {
        let Some(bound) = candidates.remove(&area) else {
            continue;
        };
        let mut kept = Vec::new();
        for (index, (keys, handle)) in bound.iter().enumerate() {
            let clashing: Vec<PluginHandle> = bound
                .iter()
                .filter(|(other, _)| other == keys)
                .map(|(_, other)| *other)
                .collect();
            if clashing.len() == 1 {
                kept.push((keys.clone(), *handle));
                continue;
            }
            // Report each clash once, at its first binding.
            if bound[..index].iter().any(|(earlier, _)| earlier == keys) {
                continue;
            }
            let ids: Vec<String> = clashing
                .iter()
                .filter_map(|handle| actions.get(*handle))
                .map(PluginEntry::binding_id)
                .collect();
            compiled.report(
                area.screen,
                format!(
                    "keybindings: {} all bind {} in {}; none takes effect there",
                    ids.join(", "),
                    repr(&keys_text(keys)),
                    area.label()
                ),
            );
        }
        if !kept.is_empty() {
            compiled.areas.insert(area, kept);
        }
    }
    for (id, value) in &keybindings.bindings {
        if id.starts_with(EXTENSION_PREFIX)
            && !actions
                .handles()
                .any(|(_, entry)| entry.binding_id() == *id)
        {
            compiled.report(
                general,
                format!(
                    "keybindings: {} = {} names no enabled plugin action; ignored (read {MIGRATION_GUIDE})",
                    repr(id),
                    value.text
                ),
            );
        }
    }
    compiled
}

/// The text of a key sequence, its keys apart.
pub(crate) fn keys_text(keys: &[Key]) -> String {
    keys.iter()
        .map(spec::key_text)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Why `keys` cannot be a plugin binding on `screen`, or `None` when it can.
fn refusal(screen: ScreenKind, keys: &[Key], natives: &[(Vec<Key>, ActionId)]) -> Option<String> {
    if keys.iter().any(|key| quits(*key)) {
        return Some("holds a key that quits the dashboard".to_owned());
    }
    if reserved(screen, keys[0]) {
        return Some(format!(
            "starts with {}, which the dashboard keeps",
            repr(&spec::key_text(&keys[0]))
        ));
    }
    natives
        .iter()
        .find(|(native, _)| native.starts_with(keys) || keys.starts_with(native))
        .map(|(native, action)| {
            format!(
                "conflicts with {} bound to {}",
                action.0,
                repr(&keys_text(native))
            )
        })
}

/// Whether `key` is one the dashboard keeps for itself as a first key on `screen`: tab navigation, the fixed
/// navigation and exit keys, and the keys the screen takes for its own cursor.
fn reserved(screen: ScreenKind, key: Key) -> bool {
    if Tab::shortcut(key).is_some() {
        return true;
    }
    let fixed = matches!(
        key.code,
        KeyCode::Enter
            | KeyCode::Esc
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
    );
    let cursor = screen == ScreenKind::Workspace
        && key.modifiers == Modifiers::default()
        && matches!(key.code, KeyCode::Char('h' | 'j' | 'k' | 'l'));
    fixed || cursor
}

/// What the session holds of the plugin bindings: the action table its handles index, and the bindings and
/// reports of the compiled keymap, for the footer and Diagnostics.
#[derive(Debug, Default)]
pub(crate) struct PluginBindings {
    pub actions: PluginActions,
    pub effective: Vec<Effective>,
    pub reports: Vec<String>,
}

impl PluginBindings {
    pub(crate) fn new(actions: PluginActions, keys: &PluginKeys) -> Self {
        Self {
            actions,
            effective: keys.effective(),
            reports: keys.all_reports(),
        }
    }
}
