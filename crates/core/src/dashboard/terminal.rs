//! The terminal port: what the dashboard draws through and reads keys from, and ratatui's backend over it.
//!
//! The library never touches the process's terminal; the binary implements [`OpenTerminal`].

use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use ratatui_core::backend::{Backend, ClearType, WindowSize};
use ratatui_core::buffer::Cell;
use ratatui_core::layout::{Position, Size};

use crate::programs::TerminalLoan;

/// An open terminal. Dropping it restores the terminal as it was before [`OpenTerminal::open`].
pub trait Terminal {
    fn size(&self) -> io::Result<Size>;
    /// Draws `cells`, each at its column and row.
    fn draw(&mut self, cells: &[(u16, u16, Cell)]) -> io::Result<()>;
    fn clear(&mut self) -> io::Result<()>;
    fn set_cursor_visible(&mut self, visible: bool) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
    /// The next event, waiting at most `timeout`; `Ok(None)` when none arrived.
    fn next_event(&mut self, timeout: Duration) -> io::Result<Option<TerminalEvent>>;
    /// Lends the terminal to a program: leaves the modes the terminal was opened in, so that the program finds it
    /// as it was before, and answers what the program port starts the program with. `request` is what the program
    /// reads from its descriptor 3. The caller [`reclaims`](Terminal::reclaim) before it uses the terminal again,
    /// and dropping the terminal first restores it as it was before [`OpenTerminal::open`].
    fn lend(&mut self, request: &[u8]) -> io::Result<TerminalLoan>;
    /// Takes the terminal back after [`Terminal::lend`], once the program has ended: the modes are entered again
    /// and what was typed during the loan is dropped. The next frame is drawn in full.
    fn reclaim(&mut self) -> io::Result<()>;
}

/// Enters raw mode and the alternate screen; dropping the returned terminal leaves both.
pub trait OpenTerminal: Sync {
    fn open(&self) -> Result<Box<dyn Terminal + '_>, OpenError>;
}

/// Why a terminal did not open.
#[derive(Debug)]
pub enum OpenError {
    /// The process has no terminal to open.
    NoTerminal,
    Io(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    Key(Key),
    Resize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub code: KeyCode,
    pub modifiers: Modifiers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Esc,
    Backspace,
    Delete,
    Insert,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

/// The modifiers held with a key. Shift on a `Char` is folded into the character itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// ratatui's [`Backend`] over a [`Terminal`]: `draw` hands the port the diff ratatui gives it as one slice.
///
/// What the backend asks and the port cannot express answers [`io::ErrorKind::Unsupported`]: the cursor
/// position, the window size, and any clear but of the whole screen. A full-screen ratatui terminal calls
/// none of them while it draws.
pub(crate) struct PortBackend<'t> {
    terminal: &'t mut dyn Terminal,
    pending_keys: VecDeque<Key>,
}

impl<'t> PortBackend<'t> {
    pub(crate) fn new(terminal: &'t mut dyn Terminal) -> Self {
        Self {
            terminal,
            pending_keys: VecDeque::new(),
        }
    }

    /// The port's [`Terminal::next_event`], for a caller whose ratatui terminal holds the port.
    pub(crate) fn next_event(&mut self, timeout: Duration) -> io::Result<Option<TerminalEvent>> {
        if let Some(key) = self.pending_keys.pop_front() {
            return Ok(Some(TerminalEvent::Key(key)));
        }
        self.terminal.next_event(timeout)
    }

    /// A shrink and restore can leave the size unchanged but invalidate the
    /// presented frame. Look past queued keys without executing or losing them.
    /// Under continuous input, refuse dispatch rather than starve the loop or
    /// authorize without reaching the end of the queue.
    pub(crate) fn viewport_current(&mut self) -> io::Result<bool> {
        let mut current = true;
        for _ in self.pending_keys.len()..256 {
            match self.terminal.next_event(Duration::ZERO)? {
                Some(TerminalEvent::Key(key)) => self.pending_keys.push_back(key),
                Some(TerminalEvent::Resize) => current = false,
                None => return Ok(current),
            }
        }
        Ok(false)
    }

    /// The port's [`Terminal::lend`].
    pub(crate) fn lend(&mut self, request: &[u8]) -> io::Result<TerminalLoan> {
        self.terminal.lend(request)
    }

    /// The port's [`Terminal::reclaim`].
    pub(crate) fn reclaim(&mut self) -> io::Result<()> {
        self.pending_keys.clear();
        self.terminal.reclaim()
    }
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("the terminal port has no {what}"),
    )
}

impl Backend for PortBackend<'_> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let cells: Vec<(u16, u16, Cell)> =
            content.map(|(x, y, cell)| (x, y, cell.clone())).collect();
        self.terminal.draw(&cells)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.terminal.set_cursor_visible(false)
    }

    /// A refusal is dropped. ratatui shows the cursor only as its terminal is dropped here, the port shows it again
    /// when it is itself dropped, and ratatui prints a refusal to the process's stderr.
    fn show_cursor(&mut self) -> io::Result<()> {
        let _ = self.terminal.set_cursor_visible(true);
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Err(unsupported("cursor position"))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, _: P) -> io::Result<()> {
        Err(unsupported("cursor position"))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.terminal.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        match clear_type {
            ClearType::All => self.terminal.clear(),
            _ => Err(unsupported("partial clear")),
        }
    }

    fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Err(unsupported("window size in pixels"))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.terminal.flush()
    }
}

#[cfg(test)]
pub(crate) use scripted::{NoTerminal, Scripted, ScriptedTerminal};

#[cfg(test)]
mod scripted {
    use std::collections::VecDeque;

    use ratatui_core::buffer::Buffer;
    use ratatui_core::layout::Rect;

    use super::*;
    use crate::services::host::ProviderHost;

    /// An [`OpenTerminal`] for a process with no terminal.
    pub(crate) struct NoTerminal;

    impl OpenTerminal for NoTerminal {
        fn open(&self) -> Result<Box<dyn Terminal + '_>, OpenError> {
            Err(OpenError::NoTerminal)
        }
    }

    /// One scripted event.
    pub(crate) enum Scripted {
        Key(Key),
        Resize,
    }

    /// A [`Terminal`] of a fixed size that answers a script of events and keeps what it is given.
    ///
    /// Each event is due its `after` past the one before it was due, the first counted from construction. The
    /// clock is the host's, which `next_event` advances by the time it waits, so no real time passes.
    pub(crate) struct ScriptedTerminal<'h> {
        host: &'h dyn ProviderHost,
        size: Size,
        /// Each event with the host's monotonic time at which it is due.
        script: VecDeque<(Duration, Scripted)>,
        screen: Buffer,
        /// What each `draw` was given, in order.
        pub(crate) draws: Vec<Vec<(u16, u16, Cell)>>,
        /// The screen as it stood at each `flush`, in order.
        pub(crate) frames: Vec<Buffer>,
        pub(crate) cursor_visible: bool,
        pub(crate) clears: usize,
        /// The request of each lend, in order.
        pub(crate) lends: Vec<Vec<u8>>,
        /// How many times the terminal was reclaimed.
        pub(crate) reclaims: usize,
        /// Whether a reclaim answers an error.
        pub(crate) reclaim_fails: bool,
        /// Whether a lend answers an error.
        pub(crate) lend_fails: bool,
    }

    impl<'h> ScriptedTerminal<'h> {
        pub(crate) fn new(
            host: &'h dyn ProviderHost,
            size: Size,
            script: impl IntoIterator<Item = (Scripted, Duration)>,
        ) -> Self {
            let mut due = host.monotonic();
            let script = script
                .into_iter()
                .map(|(event, after)| {
                    due += after;
                    (due, event)
                })
                .collect();
            Self {
                host,
                size,
                script,
                screen: Buffer::empty(Rect::new(0, 0, size.width, size.height)),
                draws: Vec::new(),
                frames: Vec::new(),
                cursor_visible: true,
                clears: 0,
                lends: Vec::new(),
                reclaims: 0,
                reclaim_fails: false,
                lend_fails: false,
            }
        }
    }

    impl Terminal for ScriptedTerminal<'_> {
        fn size(&self) -> io::Result<Size> {
            Ok(self.size)
        }

        fn draw(&mut self, cells: &[(u16, u16, Cell)]) -> io::Result<()> {
            for (x, y, cell) in cells {
                self.screen[(*x, *y)] = cell.clone();
            }
            self.draws.push(cells.to_vec());
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            self.screen = Buffer::empty(self.screen.area);
            self.clears += 1;
            Ok(())
        }

        fn set_cursor_visible(&mut self, visible: bool) -> io::Result<()> {
            self.cursor_visible = visible;
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.frames.push(self.screen.clone());
            Ok(())
        }

        fn next_event(&mut self, timeout: Duration) -> io::Result<Option<TerminalEvent>> {
            let now = self.host.monotonic();
            let wait = match self.script.front() {
                Some((due, _)) => due.saturating_sub(now),
                None => timeout,
            };
            if self.script.is_empty() || wait > timeout {
                self.host.sleep(timeout);
                return Ok(None);
            }
            self.host.sleep(wait);
            let (_, event) = self.script.pop_front().expect("a scripted event is due");
            Ok(Some(match event {
                Scripted::Key(key) => TerminalEvent::Key(key),
                Scripted::Resize => TerminalEvent::Resize,
            }))
        }

        fn lend(&mut self, request: &[u8]) -> io::Result<TerminalLoan> {
            self.lends.push(request.to_vec());
            if self.lend_fails {
                return Err(io::Error::other("the terminal could not be lent"));
            }
            Ok(TerminalLoan::empty())
        }

        fn reclaim(&mut self) -> io::Result<()> {
            self.reclaims += 1;
            if self.reclaim_fails {
                return Err(io::Error::other("the terminal could not be reclaimed"));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui_core::terminal::Terminal as Ratatui;

    use super::*;
    use crate::services::host::{MemoryHost, ProviderHost};

    const SIZE: Size = Size {
        width: 3,
        height: 2,
    };

    fn key(c: char) -> Key {
        Key {
            code: KeyCode::Char(c),
            modifiers: Modifiers::default(),
        }
    }

    fn fill(frame: &mut ratatui_core::terminal::Frame<'_>, changed: bool) {
        for y in 0..SIZE.height {
            for x in 0..SIZE.width {
                let symbol = if changed && (x, y) == (1, 1) {
                    "b"
                } else {
                    "a"
                };
                frame.buffer_mut()[(x, y)].set_symbol(symbol);
            }
        }
    }

    #[test]
    fn a_frame_drawn_twice_with_one_cell_changed_reaches_the_port_as_all_cells_then_that_one() {
        let host = MemoryHost::default();
        let mut port = ScriptedTerminal::new(&host, SIZE, []);
        {
            let mut terminal = Ratatui::new(PortBackend::new(&mut port)).expect("terminal");
            terminal
                .draw(|frame| fill(frame, false))
                .expect("first frame");
            terminal
                .draw(|frame| fill(frame, true))
                .expect("second frame");
        }
        assert_eq!(port.draws.len(), 2);
        assert_eq!(port.draws[0].len(), 6);
        let second: Vec<_> = port.draws[1]
            .iter()
            .map(|(x, y, cell)| (*x, *y, cell.symbol().to_owned()))
            .collect();
        assert_eq!(second, [(1, 1, "b".to_owned())]);
        assert_eq!(port.frames.len(), 2);
        assert_eq!(port.frames[1][(1, 1)].symbol(), "b");
        assert_eq!(port.frames[1][(0, 0)].symbol(), "a");
    }

    #[test]
    fn the_backend_answers_the_scripted_size_and_refuses_what_the_port_cannot_express() {
        let host = MemoryHost::default();
        let mut port = ScriptedTerminal::new(&host, SIZE, []);
        {
            let mut backend = PortBackend::new(&mut port);
            assert_eq!(backend.size().expect("size"), SIZE);
            let kind = |result: io::Result<()>| result.expect_err("refused").kind();
            assert_eq!(
                backend.get_cursor_position().expect_err("refused").kind(),
                io::ErrorKind::Unsupported
            );
            assert_eq!(
                backend.window_size().expect_err("refused").kind(),
                io::ErrorKind::Unsupported
            );
            assert_eq!(
                kind(backend.clear_region(ClearType::CurrentLine)),
                io::ErrorKind::Unsupported
            );
            backend.clear_region(ClearType::All).expect("clear all");
        }
        assert_eq!(port.clears, 1);
    }

    /// A port that refuses every call.
    struct Refusing;

    impl Terminal for Refusing {
        fn size(&self) -> io::Result<Size> {
            Err(io::Error::other("refused"))
        }
        fn draw(&mut self, _: &[(u16, u16, Cell)]) -> io::Result<()> {
            Err(io::Error::other("refused"))
        }
        fn clear(&mut self) -> io::Result<()> {
            Err(io::Error::other("refused"))
        }
        fn set_cursor_visible(&mut self, _: bool) -> io::Result<()> {
            Err(io::Error::other("refused"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("refused"))
        }
        fn next_event(&mut self, _: Duration) -> io::Result<Option<TerminalEvent>> {
            Err(io::Error::other("refused"))
        }
        fn lend(&mut self, _: &[u8]) -> io::Result<TerminalLoan> {
            Err(io::Error::other("refused"))
        }
        fn reclaim(&mut self) -> io::Result<()> {
            Err(io::Error::other("refused"))
        }
    }

    #[test]
    fn a_refusal_to_show_the_cursor_is_dropped_and_one_to_hide_it_is_not() {
        let mut port = Refusing;
        let mut backend = PortBackend::new(&mut port);

        assert!(backend.show_cursor().is_ok());
        assert!(backend.hide_cursor().is_err());
    }

    #[test]
    fn viewport_check_coalesces_resizes_and_replays_keys_in_order_without_waiting() {
        let host = MemoryHost::default();
        let start = host.monotonic();
        let mut port = ScriptedTerminal::new(
            &host,
            SIZE,
            [
                (Scripted::Key(key('a')), Duration::ZERO),
                (Scripted::Resize, Duration::ZERO),
                (Scripted::Key(key('b')), Duration::ZERO),
                (Scripted::Resize, Duration::ZERO),
                (Scripted::Key(key('c')), Duration::from_secs(1)),
            ],
        );
        let mut backend = PortBackend::new(&mut port);
        assert!(!backend.viewport_current().unwrap());
        for c in ['a', 'b'] {
            assert_eq!(
                backend.next_event(Duration::ZERO).unwrap(),
                Some(TerminalEvent::Key(key(c)))
            );
        }
        assert!(backend.viewport_current().unwrap());
        assert_eq!(host.monotonic(), start);
    }

    #[test]
    fn the_scripted_terminal_waits_on_the_hosts_clock_for_a_key_due_later() {
        let host = MemoryHost::default();
        let start = host.monotonic();
        let mut port = ScriptedTerminal::new(
            &host,
            SIZE,
            [(Scripted::Key(key('x')), Duration::from_secs(2))],
        );
        let hundred = Duration::from_millis(100);
        assert_eq!(port.next_event(hundred).expect("event"), None);
        assert_eq!(host.monotonic() - start, hundred);
        host.sleep(Duration::from_millis(1900));
        assert_eq!(
            port.next_event(hundred).expect("event"),
            Some(TerminalEvent::Key(key('x')))
        );
        assert_eq!(host.monotonic() - start, Duration::from_secs(2));
    }

    #[test]
    fn the_scripted_terminal_answers_a_scripted_resize_and_waits_only_until_it_is_due() {
        let host = MemoryHost::default();
        let start = host.monotonic();
        let mut port =
            ScriptedTerminal::new(&host, SIZE, [(Scripted::Resize, Duration::from_millis(30))]);
        assert_eq!(
            port.next_event(Duration::from_secs(1)).expect("event"),
            Some(TerminalEvent::Resize)
        );
        assert_eq!(host.monotonic() - start, Duration::from_millis(30));
        assert_eq!(
            port.next_event(Duration::from_millis(5)).expect("event"),
            None
        );
    }
}
