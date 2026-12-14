//! One peak per observed second. Blank buckets are gaps, never synthetic zeroes.

use std::time::Duration;

use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::paragraph::Paragraph;

use super::Row;
use crate::dashboard::PALETTE;
use crate::dashboard::services::metrics::History;

impl History {
    fn bins(&self, now: Duration, index: usize, width: usize) -> Vec<Option<f64>> {
        let mut bins = vec![None::<f64>; width];
        for (sec, peak) in &self.points {
            let Some(value) = peak[index] else { continue };
            let age = now.as_secs().saturating_sub(*sec);
            if age >= 60 || width == 0 {
                continue;
            }
            // A wide plot stretches each observed second over its own interval.
            // Narrow plots combine seconds by peak without filling missing intervals.
            let end = width - age as usize * width / 60;
            let start = (width - (age as usize + 1) * width / 60).min(end - 1);
            for bin in &mut bins[start..end] {
                *bin = Some(bin.unwrap_or_default().max(value));
            }
        }
        bins
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect, now: Duration, row: &Row) {
        if area.is_empty() {
            return;
        }
        let values = row
            .usage
            .as_ref()
            .map_or(["—", "—"], |u| [u.cpu.as_str(), u.ram.as_str()]);
        let compact = area.height <= 2;
        let panels: [Rect; 2] = if compact {
            Layout::vertical([Constraint::Length(1); 2]).areas(area)
        } else {
            Layout::horizontal([Constraint::Ratio(1, 2); 2])
                .spacing(2)
                .areas(area)
        };
        for (index, panel) in panels.into_iter().enumerate() {
            let name = ["CPU", "RAM"][index];
            let tone = Style::new().fg([Color::Cyan, Color::LightMagenta][index]);
            let bold = tone.add_modifier(Modifier::BOLD);
            let mut title = Line::from(vec![
                Span::styled(format!(" {name}  "), bold),
                Span::styled(values[index].to_owned(), bold),
            ]);
            let width = usize::from(panel.width);
            let left = if compact {
                title.width().max(17) + 1
            } else {
                12
            };
            let count = width.saturating_sub(left + if compact { 5 } else { 1 });
            let bins = self.bins(now, index, count);
            let peak = bins.iter().flatten().copied().reduce(f64::max);
            let scale = peak
                .unwrap_or_default()
                .max(if index == 0 { 0.1 } else { 1.0 });
            if compact {
                if count > 0 {
                    title.push_span(" ".repeat(left - title.width()));
                    title.push_span(Span::styled(bars(&bins, scale, 1, 0), tone));
                    title.push_span(Span::styled(" 60s", PALETTE.columns()));
                }
                frame.render_widget(title, panel);
                continue;
            }
            let high = peak.map_or_else(|| "—".to_owned(), |n| units(index, n));
            let caption = format!("peak {high} ");
            if title.width() + caption.len() < width {
                title.push_span(" ".repeat(width - title.width() - caption.len()));
                title.push_span(Span::styled(caption, PALETTE.columns()));
            }
            let height = usize::from(panel.height) - 2;
            let mut lines = vec![title];
            for level in (0..height).rev() {
                let tick = if level == height - 1 {
                    units(index, scale)
                } else if level == 0 {
                    "0".to_owned()
                } else if level == height / 2 && height >= 5 {
                    units(index, scale * level as f64 / height as f64)
                } else {
                    String::new()
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{tick:>10} │"), PALETTE.columns()),
                    Span::styled(bars(&bins, scale, height, level), tone),
                    Span::styled("│", PALETTE.columns()),
                ]));
            }
            let middle = count.saturating_sub(8);
            lines.push(Line::styled(
                format!("{}−60s{:^middle$} now", " ".repeat(left), "−30s"),
                PALETTE.columns(),
            ));
            frame.render_widget(Paragraph::new(lines), panel);
        }
    }
}

fn units(index: usize, value: f64) -> String {
    if index == 0 {
        return if value < 1.0 {
            format!("{value:.2}%")
        } else {
            format!("{value:.1}%")
        };
    }
    let mut size = value;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if size < 1024. || unit == "TiB" {
            return format!("{size:.1} {unit}");
        }
        size /= 1024.;
    }
    String::new()
}

fn bars(bins: &[Option<f64>], scale: f64, height: usize, level: usize) -> String {
    const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    bins.iter()
        .map(|bin| match bin {
            None => ' ',
            Some(0.) if level == 0 => '·',
            Some(value) => {
                let eighths = (value / scale * (height * 8) as f64).ceil() as usize;
                BLOCKS[eighths.saturating_sub(level * 8).min(8)]
            }
        })
        .collect()
}
