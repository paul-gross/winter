//! The remappable actions, in binding and footer order.

use crate::dashboard::{ScreenKind, keys::ActionId};

pub(crate) struct Action {
    pub id: ActionId,
    pub screen: ScreenKind,
    /// Empty for actions available only through an explicit user binding.
    pub default: &'static str,
    pub footer: Option<&'static str>,
}

pub(crate) const EXTENSION_PREFIX: &str = "plugin.";

const fn action(
    id: &'static str,
    screen: ScreenKind,
    default: &'static str,
    footer: Option<&'static str>,
) -> Action {
    Action {
        id: ActionId(id),
        screen,
        default,
        footer,
    }
}

use ScreenKind::{Agents, Standalone, Workspace, Worktree};
pub(crate) const ACTIONS: &[Action] = &[
    action("workspace.refresh", Workspace, "r", Some("Refresh")),
    action("workspace.ws_fetch_all", Workspace, "F", Some("Fetch all")),
    action("workspace.ws_init_all", Workspace, "I", Some("Init all")),
    action("workspace.ws_pull_all", Workspace, "P", Some("Pull all")),
    action(
        "workspace.ws_merge_all",
        Workspace,
        "M",
        Some("Merge {main}"),
    ),
    action("workspace.open_log", Workspace, "", None),
    action(
        "workspace.cycle_layout",
        Workspace,
        "t",
        Some("Cycle layout"),
    ),
    action("workspace.open_agent_matrix", Workspace, "", None),
    action("app.quit", Workspace, "q", Some("Quit")),
    action("worktree.open_detail", Workspace, "<enter>", None),
    action("workspace.jump_prev", Workspace, "<C-k>", None),
    action("workspace.jump_next", Workspace, "<C-j>", None),
    action("worktree.refresh", Worktree, "r", Some("Refresh")),
    action("worktree.open_log", Worktree, "", None),
    action("worktree.back", Worktree, "q", Some("Back")),
    action("worktree.cursor_left", Worktree, "h", None),
    action("worktree.cursor_down", Worktree, "j", None),
    action("worktree.cursor_up", Worktree, "k", None),
    action("worktree.cursor_right", Worktree, "l", None),
    action("standalone.refresh", Standalone, "r", Some("Refresh")),
    action("standalone.open_log", Standalone, "", None),
    action("standalone.back", Standalone, "q", Some("Back")),
    action("agent_matrix.refresh", Agents, "r", Some("Refresh")),
    action("agent_matrix.ws_init", Agents, "I", Some("ws init")),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::keymap::spec::{parse, parse_leader};

    #[test]
    fn registry_has_the_ordered_actions_and_parseable_defaults() {
        let expected = [
            ("workspace.refresh", Workspace, "r", Some("Refresh")),
            ("workspace.ws_fetch_all", Workspace, "F", Some("Fetch all")),
            ("workspace.ws_init_all", Workspace, "I", Some("Init all")),
            ("workspace.ws_pull_all", Workspace, "P", Some("Pull all")),
            (
                "workspace.ws_merge_all",
                Workspace,
                "M",
                Some("Merge {main}"),
            ),
            ("workspace.open_log", Workspace, "", None),
            (
                "workspace.cycle_layout",
                Workspace,
                "t",
                Some("Cycle layout"),
            ),
            ("workspace.open_agent_matrix", Workspace, "", None),
            ("app.quit", Workspace, "q", Some("Quit")),
            ("worktree.open_detail", Workspace, "<enter>", None),
            ("workspace.jump_prev", Workspace, "<C-k>", None),
            ("workspace.jump_next", Workspace, "<C-j>", None),
            ("worktree.refresh", Worktree, "r", Some("Refresh")),
            ("worktree.open_log", Worktree, "", None),
            ("worktree.back", Worktree, "q", Some("Back")),
            ("worktree.cursor_left", Worktree, "h", None),
            ("worktree.cursor_down", Worktree, "j", None),
            ("worktree.cursor_up", Worktree, "k", None),
            ("worktree.cursor_right", Worktree, "l", None),
            ("standalone.refresh", Standalone, "r", Some("Refresh")),
            ("standalone.open_log", Standalone, "", None),
            ("standalone.back", Standalone, "q", Some("Back")),
            ("agent_matrix.refresh", Agents, "r", Some("Refresh")),
            ("agent_matrix.ws_init", Agents, "I", Some("ws init")),
        ];
        let actual: Vec<_> = ACTIONS
            .iter()
            .map(|a| (a.id.0, a.screen, a.default, a.footer))
            .collect();
        assert_eq!(actual, expected);
        let leader = parse_leader("\\").unwrap();
        for action in ACTIONS {
            assert!(
                action.default.is_empty() || parse(action.default, &leader).is_ok(),
                "{}",
                action.id.0
            );
        }
    }

    #[test]
    fn the_dashboard_topic_tables_every_action_with_its_screen_default_and_label() {
        let topic = crate::topics::find("dashboard").unwrap().text;
        let (_, section) = topic.split_once("\n## Keybindings\n").unwrap();
        let section = section
            .split_once("\n## ")
            .map_or(section, |(body, _)| body);
        // Cells are trimmed, so that a formatter may pad the columns. The header and its separator are no action.
        let rows: Vec<Vec<&str>> = section
            .lines()
            .filter(|line| line.starts_with('|'))
            .skip(2)
            .map(|line| line.trim_matches('|').split('|').map(str::trim).collect())
            .collect();
        let expected: Vec<Vec<String>> = ACTIONS
            .iter()
            .map(|action| {
                let screen = match action.screen {
                    Workspace => "Workspace",
                    Worktree => "Environment",
                    Standalone => "Repository",
                    Agents => "Agent view",
                    crate::dashboard::ScreenKind::History
                    | crate::dashboard::ScreenKind::Services
                    | crate::dashboard::ScreenKind::Winter => {
                        unreachable!("no action is bound there")
                    }
                };
                vec![
                    format!("`{}`", action.id.0),
                    screen.to_owned(),
                    format!("`{}`", action.default),
                    action.footer.unwrap_or("none").to_owned(),
                ]
            })
            .collect();
        assert_eq!(rows, expected);
    }
}
