//! Availability of workloads, excluding interactive utility panes and workspace services.

use std::collections::HashMap;

use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::Span;

use super::{Snapshot, State, WORKSPACE_SCOPE};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Badge {
    Down,
    Partial,
    Up,
    Unknown,
}

impl Badge {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Up, Self::Up) => Self::Up,
            (Self::Down, Self::Down) => Self::Down,
            _ => Self::Partial,
        }
    }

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
        Self::from_states(snapshot.rows.iter().filter_map(|row| {
            if row.scope == WORKSPACE_SCOPE || row.utility {
                return None;
            }
            let state = match row.status.state {
                _ if row.foreign || row.unavailable.is_some() => Badge::Unknown,
                State::Running => Badge::Up,
                State::Stopped => Badge::Down,
                State::Unknown => Badge::Unknown,
            };
            Some((row.scope.as_str(), state))
        }))
    }

    pub(in crate::dashboard) fn from_states<'a>(
        states: impl IntoIterator<Item = (&'a str, Badge)>,
    ) -> Self {
        let mut badges = HashMap::new();
        for (scope, state) in states {
            badges
                .entry(scope.to_owned())
                .and_modify(|previous: &mut Badge| *previous = previous.combine(state))
                .or_insert(state);
        }
        Self(badges)
    }

    pub(crate) fn get(&self, scope: &str) -> Badge {
        self.0.get(scope).copied().unwrap_or(Badge::Unknown)
    }
}
