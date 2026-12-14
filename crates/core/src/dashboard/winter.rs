//! A snowfall-only tab driven by the existing dashboard clock.

use std::time::Duration;

use ratatui_core::terminal::Frame;

use super::keys::ActionId;
use super::terminal::{Key, KeyCode, Modifiers};
use super::work::{Done, Work};
use super::{Screen, ScreenKind, Session, Transition};

pub(super) struct Winter(pub(super) u64);

impl Screen for Winter {
    fn id(&self) -> u64 {
        self.0
    }

    fn kind(&self) -> ScreenKind {
        ScreenKind::Winter
    }

    fn render(&mut self, frame: &mut Frame<'_>, session: &Session<'_>) {
        let mut body = session.content(frame, self.kind());
        body.height = body.height.saturating_sub(1);
        session
            .clock
            .snow
            .draw(frame, body, session.clock.monotonic());
    }

    fn takes(&self, key: Key) -> bool {
        key.modifiers == Modifiers::default()
            && matches!(
                key.code,
                KeyCode::Char('q' | 'h' | 'H' | 'l' | 'L' | 'j' | 'k')
            )
    }

    fn on_key(
        &mut self,
        key: Key,
        session: &mut Session<'_>,
        _: &mut Work<'_, '_>,
    ) -> Option<Transition> {
        if !self.takes(key) {
            return None;
        }
        let (turn, speed) = match key.code {
            KeyCode::Char('q') => return Some(Transition::Quit),
            KeyCode::Char('h' | 'H') => (-5, 0),
            KeyCode::Char('l' | 'L') => (5, 0),
            KeyCode::Char('j') => (0, -1),
            KeyCode::Char('k') => (0, 1),
            _ => return None,
        };
        let now = session.clock.monotonic();
        session.clock.snow.adjust(now, turn, speed);
        Some(Transition::Stay)
    }

    fn handles(&self, _: ActionId) -> bool {
        false
    }

    fn on_action(&mut self, _: ActionId, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }

    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        let plain = |ch| Key {
            code: KeyCode::Char(ch),
            modifiers: Modifiers::default(),
        };
        vec![
            (plain('h'), "h/l".into(), "Direction"),
            (plain('j'), "j".into(), "Slower"),
            (plain('k'), "k".into(), "Faster"),
            (plain('q'), "q".into(), "Quit"),
        ]
    }
}
