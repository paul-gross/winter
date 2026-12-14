//! The Winter tab's snowfall and the first overview's loading screen.

use std::time::Duration;

use ratatui_core::layout::Rect;
use ratatui_core::style::{Modifier, Style};
use ratatui_core::terminal::Frame;
use ratatui_core::text::Line;

use super::super::{PALETTE, TICK};

// Clockwise from noon, stretched horizontally for terminal cells.
const RING: [(u16, u16); 12] = [
    (4, 0),
    (6, 0),
    (7, 1),
    (8, 2),
    (7, 3),
    (6, 4),
    (4, 4),
    (2, 4),
    (1, 3),
    (0, 2),
    (1, 1),
    (2, 0),
];

fn ring(frame: &mut Frame<'_>, left: u16, top: u16, tick: u64) {
    let head = (tick % RING.len() as u64) as usize;
    for (index, &(x, y)) in RING.iter().enumerate() {
        let age = (head + RING.len() - index) % RING.len();
        let (dot, style) = match age {
            0 => ('⬤', PALETTE.columns()),
            1 => ('●', PALETTE.section()),
            2 => ('●', PALETTE.accent()),
            3..=4 => ('•', Style::new().fg(PALETTE.primary)),
            5..=7 => ('•', Style::new().fg(PALETTE.selection)),
            _ => ('·', Style::new().fg(PALETTE.selection)),
        };
        frame.buffer_mut()[(left + x, top + y)]
            .set_char(dot)
            .set_style(style);
    }
}

/// Session-local animation clock. Integrate the old velocity before changing course so
/// all layers keep their current positions, even between two dashboard ticks.
pub(in crate::dashboard) struct Snow {
    seed: u64,
    anchor: Duration,
    position: (f64, f64),
    angle: i32,
    speed: i32,
}

fn sample(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 32) as f64 / 4_294_967_296.0
}

impl Snow {
    pub(in crate::dashboard) fn new(mut seed: u64, now: Duration) -> Self {
        // A bell-shaped core with wider tails for the occasional blizzard.
        let spread = if sample(&mut seed) < 0.1 { 42.0 } else { 12.0 };
        let centered = (0..6).map(|_| sample(&mut seed)).sum::<f64>() - 3.0;
        Self {
            seed,
            anchor: now,
            position: (0.0, 0.0),
            angle: (centered * spread).round().clamp(-60.0, 60.0) as i32,
            speed: 5,
        }
    }

    fn displacement(&self, now: Duration) -> (f64, f64) {
        let distance = now.saturating_sub(self.anchor).as_secs_f64() * f64::from(self.speed) / 5.0;
        let (across, down) = f64::from(self.angle).to_radians().sin_cos();
        // A terminal row is roughly twice as tall as a column is wide.
        (
            self.position.0 + 2.0 * distance * across,
            self.position.1 + distance * down,
        )
    }

    pub(in crate::dashboard) fn adjust(&mut self, now: Duration, turn: i32, speed: i32) {
        self.position = self.displacement(now);
        self.anchor = now;
        self.angle = (self.angle + turn).clamp(-60, 60);
        self.speed = (self.speed + speed).clamp(1, 15);
    }

    pub(in crate::dashboard) fn draw(&self, frame: &mut Frame<'_>, body: Rect, now: Duration) {
        field(frame, body, self, now, Scene::Winter);
    }
}

pub(super) fn loading(frame: &mut Frame<'_>, body: Rect, now: Duration, snow: &Snow) {
    if body.is_empty() {
        return;
    }
    let message = Line::from("Checking git status...").centered();
    let large = body.width >= 13 && body.height >= 7;
    let gap = if large {
        6
    } else if body.height >= 3 {
        2
    } else {
        0
    };
    let top = (body.height - gap) / 2;
    let message_y = top + gap;
    let pocket = body.width.saturating_sub(message.width() as u16) / 2;
    let tick = (now.as_millis() / TICK.as_millis()) as u64;
    field(
        frame,
        body,
        snow,
        now,
        Scene::Loading {
            top,
            message_y,
            pocket,
        },
    );
    if large {
        ring(frame, body.x + (body.width - 9) / 2, body.y + top, tick);
    } else if gap > 0 {
        let dot = super::spinner_frame(Duration::ZERO, now);
        frame.render_widget(
            Line::styled(dot.to_string(), PALETTE.accent()).centered(),
            Rect::new(body.x, body.y + top, body.width, 1),
        );
    }
    frame.render_widget(
        message,
        Rect::new(body.x, body.y + message_y, body.width, 1),
    );
}

#[derive(Clone, Copy)]
enum Scene {
    Loading {
        top: u16,
        message_y: u16,
        pocket: u16,
    },
    Winter,
}

fn field(frame: &mut Frame<'_>, body: Rect, snow: &Snow, now: Duration, scene: Scene) {
    let width = f64::from(body.width);
    let height = f64::from(body.height);
    let (dx, dy) = snow.displacement(now);
    let mut seed = snow.seed;
    let base = (u32::from(body.width) * u32::from(body.height) / 46).min(512);
    let count = match scene {
        Scene::Loading { .. } => base,
        Scene::Winter => base * 4,
    };
    for index in 0..count {
        let (glyph, style, rate, band) = match index % 16 {
            0 => ('❄', PALETTE.columns(), 5.0, 4),
            3 | 8 => ('✧', PALETTE.section(), 3.7, 3),
            1 | 5 | 9 => ('•', Style::new().fg(PALETTE.primary), 2.6, 2),
            2 | 6 | 10 | 14 => ('∙', Style::new().fg(PALETTE.secondary), 1.7, 1),
            _ => (
                '·',
                Style::new()
                    .fg(PALETTE.secondary)
                    .add_modifier(Modifier::DIM),
                0.9,
                0,
            ),
        };
        // Three speeds per glyph band. The 3- and 16-flake cycles are coprime,
        // so every band gets all three depths without adding extra particles.
        let rate = match scene {
            Scene::Loading { .. } => rate,
            Scene::Winter => {
                let sublayer = index % 3;
                // Center the 15 layers on zero, with the back at -1 and front at +1.
                let depth = (f64::from(band * 3 + sublayer) - 7.0) / 7.0;
                let scale = 1.0 + depth * (0.55 - 0.05 * depth);
                rate * [0.9, 1.0, 1.1][sublayer as usize] * scale * 3.5
            }
        };
        let x = (sample(&mut seed) * width + dx * rate)
            .floor()
            .rem_euclid(width) as u16;
        let y = (sample(&mut seed) * height + dy * rate)
            .floor()
            .rem_euclid(height) as u16;
        if let Scene::Loading {
            top,
            message_y,
            pocket,
        } = scene
        {
            let edge = x.min(body.width - 1 - x);
            if (y.abs_diff(message_y) <= 1 && edge >= pocket.saturating_sub(3))
                || ((top.saturating_sub(1)..message_y).contains(&y)
                    && edge >= body.width.saturating_sub(15) / 2)
            {
                continue;
            }
        }
        frame.buffer_mut()[(body.x + x, body.y + y)]
            .set_char(glyph)
            .set_style(style);
    }
}
