//! How observation marks read on every screen: each observer's segment is its plugin's id, then what it said.

use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::{Line, Span};

use super::PALETTE;
use super::observation::Tone;
use super::observers::State;
use super::text::safe;

const WAITING: &str = "~";
const FAILED: &str = "!";
const UNAVAILABLE: &str = "?";

/// Dim alone, also on a bold header row, where bold would hide it.
pub(super) fn muted() -> Style {
    Style::new()
        .add_modifier(Modifier::DIM)
        .remove_modifier(Modifier::BOLD)
}

fn tone(tone: Tone) -> Style {
    match tone {
        Tone::Normal => Style::new(),
        Tone::Muted => muted(),
        Tone::Accent => PALETTE.accent(),
        Tone::Success => Style::new().fg(Color::Green),
        Tone::Warning => Style::new().fg(Color::Yellow),
        Tone::Error => Style::new().fg(Color::Red),
    }
}

/// The segment of one observer, or `None` when it shows nothing.
pub(super) fn segment(owner: &str, state: &State) -> Option<Vec<Span<'static>>> {
    let content = match state {
        State::Spans { spans, .. } => spans
            .iter()
            .map(|span| Span::styled(span.text.clone(), tone(span.tone)))
            .collect(),
        State::Waiting { prior: Some(prior) } => prior
            .iter()
            .map(|span| {
                let style = tone(span.tone).patch(muted());
                Span::styled(span.text.clone(), style)
            })
            .collect(),
        State::Waiting { prior: None } => vec![Span::styled(WAITING, muted())],
        State::Failed(_) => vec![Span::styled(FAILED, tone(Tone::Error))],
        State::Unavailable => vec![Span::styled(UNAVAILABLE, muted())],
        State::Empty => return None,
    };
    let owner = safe(owner).replace('\n', "^J");
    let mut segment = vec![Span::styled(format!("{owner}:"), muted())];
    segment.extend::<Vec<_>>(content);
    Some(segment)
}

/// Appends each mark that shows something to `line`, in the order given. Answers whether any did.
pub(super) fn append<'a>(
    line: &mut Line<'static>,
    marks: impl Iterator<Item = (&'a str, &'a State)>,
) -> bool {
    let mut appended = false;
    for segment in marks.filter_map(|(owner, state)| segment(owner, state)) {
        line.spans.push(Span::raw(" "));
        line.spans.extend(segment);
        appended = true;
    }
    appended
}

/// The legend's entries for the marks that are not a plugin's own text.
pub(super) fn legend() -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (mark, explanation, style) in [
        (WAITING, " observing  ", muted()),
        (FAILED, " observer failed  ", tone(Tone::Error)),
        (UNAVAILABLE, " not observed  ", muted()),
        ("…", " clipped", muted()),
    ] {
        spans.push(Span::styled(mark, style));
        spans.push(Span::styled(explanation, muted()));
    }
    spans
}
