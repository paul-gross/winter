//! Visibility belongs to an occurrence, not its text. Carry a frame-local index in the
//! unused underline colour through table layout, clipping, wrapping and overlays. Strip
//! it from the final buffer before terminal output. Two partial copies (table and
//! detail panel) cannot add up to one complete occurrence.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use ratatui_core::{
    buffer::Buffer,
    style::{Color, Style},
    text::Span,
};

use super::{Observers, State, Subject};
use crate::dashboard::{decorate, selection::Selection};

type Address = (usize, usize);

struct Occurrence {
    address: Address,
    expected: usize,
    visible: usize,
}

#[derive(Default)]
pub(super) struct Presentation {
    drawing: RefCell<Option<Vec<Occurrence>>>,
}

/// One continuous interval of full visibility for this result. A held key can
/// only use an interval that already existed when the sequence began.
#[derive(Default)]
pub(super) struct Shown {
    current: Option<Arc<AtomicBool>>,
    at_press: bool,
}

impl Shown {
    pub(super) fn clear(&mut self) {
        if let Some(current) = self.current.take() {
            current.store(false, Ordering::SeqCst);
        }
        self.at_press = false;
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Non-cloneable. Moving this into consume is the single dispatch point;
/// the atomic read orders dispatch against revocation on the UI thread.
pub(crate) struct Permission(Arc<AtomicBool>);

impl Permission {
    pub(crate) fn consume(self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

fn occurrence(drawing: &mut [Occurrence], color: Color) -> Option<&mut Occurrence> {
    let Color::Rgb(r, g, b) = color else {
        return None;
    };
    drawing.get_mut(u32::from_le_bytes([r, g, b, 0]) as usize)
}

impl Observers {
    /// A separator consumed by an explicit detail line break accounts for one
    /// column of this occurrence only. Clipping never earns this credit.
    pub(crate) fn wrapped_separator(&self, color: Option<Color>) {
        if let Some(color) = color
            && let Some(drawing) = self.frame.drawing.borrow_mut().as_mut()
            && let Some(mark) = occurrence(drawing, color)
        {
            mark.visible += 1;
        }
    }

    pub(crate) fn begin_frame(&self) {
        self.frame.drawing.replace(Some(Vec::new()));
    }

    pub(crate) fn segments<'a>(
        &'a self,
        environment: &'a str,
        repository: Option<&'a str>,
    ) -> impl Iterator<Item = (Vec<Span<'static>>, Option<&'a str>)> {
        self.at(environment, repository)
            .filter_map(|(address, owner, entry)| {
                let mut segment = decorate::segment(owner, &entry.state)?;
                if matches!(
                    entry.state,
                    State::Spans {
                        target: Some(_),
                        ..
                    }
                ) && let Some(drawing) = self.frame.drawing.borrow_mut().as_mut()
                    && drawing.len() < 1 << 24
                {
                    // Count display columns including spaces. A wide glyph cut
                    // at the viewport edge leaves only one blank column.
                    let expected = segment
                        .iter()
                        .flat_map(|span| span.styled_graphemes(Style::new()))
                        .map(|glyph| Span::raw(glyph.symbol).width())
                        .sum();
                    let [r, g, b, ..] = drawing.len().to_le_bytes();
                    for span in &mut segment {
                        span.style.underline_color = Some(Color::Rgb(r, g, b));
                    }
                    drawing.push(Occurrence {
                        address,
                        expected,
                        visible: 0,
                    });
                }
                let reason = match &entry.state {
                    State::Failed(reason) => reason.as_deref(),
                    _ => None,
                };
                Some((segment, reason))
            })
    }

    pub(crate) fn finish_frame(&self, buffer: &mut Buffer) -> HashSet<Address> {
        let mut drawing = self.frame.drawing.take().unwrap_or_default();
        if drawing.is_empty() {
            return HashSet::new();
        }
        for cell in &mut buffer.content {
            if let Some(mark) = occurrence(&mut drawing, cell.underline_color) {
                cell.underline_color = Color::Reset;
                mark.visible += Span::raw(cell.symbol()).width();
            }
        }
        drawing
            .into_iter()
            .filter(|m| m.expected > 0 && m.visible == m.expected)
            .map(|m| m.address)
            .collect()
    }

    pub(crate) fn presented(&mut self, visible: &HashSet<Address>) {
        for (r, run) in self.runs.iter_mut().enumerate() {
            for (e, entry) in run.entries.iter_mut().enumerate() {
                if visible.contains(&(r, e)) {
                    entry
                        .shown
                        .current
                        .get_or_insert_with(|| Arc::new(AtomicBool::new(true)));
                } else {
                    entry.shown.clear();
                }
            }
        }
    }

    pub(crate) fn begin_key(&mut self) {
        for entry in self.runs.iter_mut().flat_map(|run| &mut run.entries) {
            entry.shown.at_press = entry.shown.current.is_some();
        }
    }

    pub(crate) fn permission(
        &self,
        owner: &str,
        observer: &str,
        selection: &Selection,
    ) -> Option<(Permission, &super::Target)> {
        let run = self
            .runs
            .iter()
            .find(|run| run.owner == owner && run.observer == observer)?;
        let entry = run
            .entries
            .iter()
            .find(|entry| match (&entry.subject, selection) {
                (Some(Subject::Environment(subject)), Selection::Environment(environment)) => {
                    subject == environment
                }
                (
                    Some(Subject::Worktree {
                        environment,
                        environment_path,
                        repository,
                    }),
                    Selection::Worktree {
                        environment: env,
                        repository: repo,
                    },
                ) => {
                    environment == &env.name && environment_path == &env.path && repository == repo
                }
                _ => false,
            })?;
        if entry.shown.at_press
            && let State::Spans {
                target: Some(target),
                ..
            } = &entry.state
        {
            Some((Permission(entry.shown.current.clone()?), target))
        } else {
            None
        }
    }
}
