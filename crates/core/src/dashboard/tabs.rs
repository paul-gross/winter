//! Persistent navigation above the active screen's content.

use ratatui_core::layout::Rect;
use ratatui_core::style::{Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};

use super::{Key, KeyCode, Modifiers, PALETTE, ScreenKind, Session};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Dashboard,
    Services,
    Agents,
    Diagnostics,
    Winter,
}

impl Tab {
    pub(super) fn of(kind: ScreenKind) -> Self {
        match kind {
            ScreenKind::Workspace | ScreenKind::Standalone | ScreenKind::Worktree => {
                Self::Dashboard
            }
            ScreenKind::Services => Self::Services,
            ScreenKind::Agents => Self::Agents,
            ScreenKind::History => Self::Diagnostics,
            ScreenKind::Winter => Self::Winter,
        }
    }

    pub(super) fn shortcut(key: Key) -> Option<Self> {
        let ctrl_only = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        if key.modifiers != Modifiers::default() && key.modifiers != ctrl_only {
            return None;
        }
        match key.code {
            KeyCode::Char('1') => Some(Self::Dashboard),
            KeyCode::Char('2') => Some(Self::Services),
            KeyCode::Char('3') => Some(Self::Agents),
            KeyCode::Char('4') => Some(Self::Diagnostics),
            KeyCode::Char('5') => Some(Self::Winter),
            _ => None,
        }
    }

    fn strip(self, width: u16) -> Line<'static> {
        let (labels, gap) = match width {
            77.. => (
                [
                    " 1 Repositories ",
                    " 2 Services ",
                    " 3 Agent Matrix ",
                    " 4 Diagnostics ",
                    " 5 Winter ",
                ],
                "  ",
            ),
            49.. => (
                [
                    " 1 Repos ",
                    " 2 Services ",
                    " 3 Agents ",
                    " 4 Diag ",
                    " 5 Winter ",
                ],
                "",
            ),
            31.. => (["1 Repos", "2 Svc", "3 AI", "4 Log", "5 Win"], " "),
            15.. => ([" 1 ", " 2 ", " 3 ", " 4 ", " 5 "], ""),
            _ => (["1", "2", "3", "4", "5"], ""),
        };
        let mut line = Line::default();
        let tabs = [
            Self::Dashboard,
            Self::Services,
            Self::Agents,
            Self::Diagnostics,
            Self::Winter,
        ];
        for (tab, label) in tabs.into_iter().zip(labels) {
            if tab != Self::Dashboard {
                line.push_span(gap);
            }
            let style = if tab == self {
                PALETTE.selected().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
                    .fg(PALETTE.tertiary)
                    .add_modifier(Modifier::DIM)
            };
            line.push_span(Span::styled(label, style));
        }
        line.centered()
    }
}

impl Session<'_> {
    /// Draw the shared chrome and leave the last row for the session footer.
    pub(super) fn content(&self, frame: &mut Frame<'_>, kind: ScreenKind) -> Rect {
        let area = frame.area();
        if area.height >= 2 {
            frame.render_widget(self.header(), Rect { height: 1, ..area });
        }
        if area.height >= 3 {
            frame.render_widget(
                Tab::of(kind).strip(area.width),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
        let reserved = if kind == ScreenKind::Winter { 2 } else { 3 };
        Rect::new(
            area.x,
            area.y.saturating_add(2),
            area.width,
            area.height.saturating_sub(reserved),
        )
    }
}
