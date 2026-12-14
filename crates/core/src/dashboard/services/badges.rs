//! Availability of workloads, excluding interactive utility panes and workspace services.

use std::collections::HashMap;

use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::Span;

use super::{Snapshot, State, WORKSPACE_SCOPE};

#[derive(Clone, Copy)]
pub(crate) enum Badge {
    Down,
    Partial,
    Up,
    Unknown,
}

impl Badge {
    pub(crate) fn span(self) -> Span<'static> {
        let dim = Style::new().add_modifier(Modifier::DIM);
        match self {
            Self::Down => Span::styled("○", dim),
            Self::Partial => Span::styled("◐", Style::new().fg(Color::Yellow)),
            Self::Up => Span::styled("●", Style::new().fg(Color::Green)),
            Self::Unknown => Span::styled("—", dim),
        }
    }
}

#[derive(Default)]
pub(crate) struct Badges(HashMap<String, Badge>);

impl Badges {
    pub(super) fn from_snapshot(snapshot: &Snapshot) -> Self {
        let mut badges = HashMap::new();
        for row in &snapshot.rows {
            if row.scope == WORKSPACE_SCOPE || row.utility {
                continue;
            }
            let state = match row.status.state {
                _ if row.foreign || row.unavailable.is_some() => Badge::Unknown,
                State::Running => Badge::Up,
                State::Stopped => Badge::Down,
                State::Unknown => Badge::Unknown,
            };
            badges
                .entry(row.scope.clone())
                .and_modify(|previous| {
                    *previous = match (*previous, state) {
                        (Badge::Unknown, _) | (_, Badge::Unknown) => Badge::Unknown,
                        (Badge::Up, Badge::Up) => Badge::Up,
                        (Badge::Down, Badge::Down) => Badge::Down,
                        _ => Badge::Partial,
                    };
                })
                .or_insert(state);
        }
        Self(badges)
    }

    pub(crate) fn get(&self, scope: &str) -> Span<'static> {
        self.0.get(scope).copied().unwrap_or(Badge::Unknown).span()
    }
}
