//! The remappable actions, in binding and footer order.

use crate::dashboard::{ScreenKind, keys::ActionId};

pub(crate) struct Action {
    pub id: ActionId,
    pub screen: ScreenKind,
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
    action("workspace.open_log", Workspace, "L", Some("Log")),
    action(
        "workspace.cycle_layout",
        Workspace,
        "t",
        Some("Cycle layout"),
    ),
    action(
        "workspace.open_agent_matrix",
        Workspace,
        "M",
        Some("Agent matrix"),
    ),
    action("app.quit", Workspace, "q", Some("Quit")),
    action("worktree.open_detail", Workspace, "<enter>", None),
    action("workspace.jump_prev", Workspace, "<C-k>", None),
    action("workspace.jump_next", Workspace, "<C-j>", None),
    action("worktree.refresh", Worktree, "r", Some("Refresh")),
    action("worktree.open_log", Worktree, "L", Some("Log")),
    action("worktree.back", Worktree, "q", Some("Back")),
    action("worktree.cursor_left", Worktree, "h", None),
    action("worktree.cursor_down", Worktree, "j", None),
    action("worktree.cursor_up", Worktree, "k", None),
    action("worktree.cursor_right", Worktree, "l", None),
    action("standalone.refresh", Standalone, "r", Some("Refresh")),
    action("standalone.open_log", Standalone, "L", Some("Log")),
    action("standalone.back", Standalone, "q", Some("Back")),
    action("agent_matrix.refresh", Agents, "r", Some("Refresh")),
    action("agent_matrix.ws_init", Agents, "i", Some("ws init")),
];
