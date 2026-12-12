//! The terminal of the process: `/dev/tty` opened in raw mode on the alternate screen, drawn through crossterm.
//!
//! This file touches the process's terminal and nothing else of it. crossterm takes raw mode and input from file
//! descriptor 0 when stdin is a terminal and opens `/dev/tty` only otherwise; it installs a SIGWINCH handler on
//! the first event read, and reads `NO_COLOR` from the environment. Mouse reporting is never enabled.
//!
//! crossterm writes its keyboard enhancement query to standard output, so file descriptor 1 names the terminal
//! for the length of that query and nothing reaches what standard output was opened on.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode as CtCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement, window_size,
};
use ratatui_core::backend::{Backend, ClearType};
use ratatui_core::buffer::Cell;
use ratatui_core::layout::Size;
use ratatui_crossterm::CrosstermBackend;
use winter_workspace_core::{
    Key, KeyCode, Modifiers, OpenError, OpenTerminal, Terminal, TerminalEvent,
};

/// Opens the controlling terminal of the process.
pub(crate) struct TtyTerminal;

impl OpenTerminal for TtyTerminal {
    fn open(&self) -> Result<Box<dyn Terminal + '_>, OpenError> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(open_error)?;
        let control = tty.try_clone().map_err(OpenError::Io)?;
        // Buffered, since the backend queues every cell separately; `flush` writes the frame.
        let mut opened = Opened {
            backend: CrosstermBackend::new(BufWriter::new(tty)),
            control,
            entered: Entered::default(),
        };
        // A failure from here on drops `opened`, which undoes what was entered.
        opened.enter().map_err(OpenError::Io)?;
        Ok(Box::new(opened))
    }
}

/// What the answer of `/dev/tty` to `open` means: a process with no terminal, or a failure.
fn open_error(error: io::Error) -> OpenError {
    match error.raw_os_error() {
        Some(libc::ENXIO | libc::ENOENT) => OpenError::NoTerminal,
        _ => OpenError::Io(error),
    }
}

/// Runs `ask` while the descriptor `target` names what `stand_in` names, then gives `target` back what it named,
/// also when `ask` unwinds. `ask` is not run where `target` cannot be saved or replaced.
fn with_fd_naming<T>(
    target: RawFd,
    stand_in: BorrowedFd<'_>,
    ask: impl FnOnce() -> T,
) -> io::Result<T> {
    // SAFETY: `fcntl` with `F_DUPFD_CLOEXEC` takes integers alone, and answers -1 for a `target` that is not open.
    let saved = unsafe { libc::fcntl(target, libc::F_DUPFD_CLOEXEC, 0) };
    if saved == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `saved` is a descriptor `fcntl` has just opened, which nothing else owns.
    let saved = unsafe { OwnedFd::from_raw_fd(saved) };
    point(target, stand_in.as_raw_fd())?;
    let _restore = Restore { target, saved };
    Ok(ask())
}

/// Makes the descriptor `target` name what `source` names.
fn point(target: RawFd, source: RawFd) -> io::Result<()> {
    // SAFETY: `dup2` takes integers alone. It replaces `target` in one step, so the number is never free for
    // another thread to be handed, and whoever owns `target` goes on owning an open descriptor.
    if unsafe { libc::dup2(source, target) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Gives `target` back what `saved` names when it is dropped.
struct Restore {
    target: RawFd,
    saved: OwnedFd,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = point(self.target, self.saved.as_raw_fd());
    }
}

/// The steps taken so far that `Opened::undo` reverses.
#[derive(Default)]
struct Entered {
    raw: bool,
    screen: bool,
    cursor_hidden: bool,
    keyboard: bool,
    paste: bool,
}

struct Opened {
    backend: CrosstermBackend<BufWriter<File>>,
    /// A second handle of the same terminal, which the unbuffered mode changes are written to.
    control: File,
    entered: Entered,
}

impl Opened {
    fn enter(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        self.entered.raw = true;
        self.entered.screen = true;
        crossterm::execute!(&mut self.control, EnterAlternateScreen)?;
        self.entered.cursor_hidden = true;
        crossterm::execute!(&mut self.control, Hide)?;
        // No answer, which crossterm gives up on after two seconds, means no enhancement, and so does a
        // descriptor that could not be pointed at the terminal, which leaves the query unasked.
        let supported = with_fd_naming(
            libc::STDOUT_FILENO,
            self.control.as_fd(),
            supports_keyboard_enhancement,
        );
        if matches!(supported, Ok(Ok(true))) {
            self.entered.keyboard = true;
            crossterm::execute!(
                &mut self.control,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        self.entered.paste = true;
        crossterm::execute!(&mut self.control, EnableBracketedPaste)?;
        Ok(())
    }

    /// Reverses each step taken, last first, attempting each whatever the one before answered.
    fn undo(&mut self) {
        // What a frame left unwritten goes first, so the sequences below follow it.
        let _ = Backend::flush(&mut self.backend);
        let out = &mut self.control;
        if std::mem::take(&mut self.entered.paste) {
            let _ = crossterm::execute!(out, DisableBracketedPaste);
        }
        if std::mem::take(&mut self.entered.keyboard) {
            let _ = crossterm::execute!(out, PopKeyboardEnhancementFlags);
        }
        if std::mem::take(&mut self.entered.cursor_hidden) {
            let _ = crossterm::execute!(out, Show);
        }
        if std::mem::take(&mut self.entered.screen) {
            let _ = crossterm::execute!(out, LeaveAlternateScreen);
        }
        if std::mem::take(&mut self.entered.raw) {
            let _ = disable_raw_mode();
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.undo();
    }
}

impl Terminal for Opened {
    fn size(&self) -> io::Result<Size> {
        // `CrosstermBackend::size` falls back to starting `tput`; the window size does not.
        let size = window_size()?;
        Ok(Size {
            width: size.columns,
            height: size.rows,
        })
    }

    fn draw(&mut self, cells: &[(u16, u16, Cell)]) -> io::Result<()> {
        self.backend
            .draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)))
    }

    fn clear(&mut self) -> io::Result<()> {
        self.backend.clear_region(ClearType::All)
    }

    fn set_cursor_visible(&mut self, visible: bool) -> io::Result<()> {
        if visible {
            self.backend.show_cursor()
        } else {
            self.backend.hide_cursor()
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.backend)
    }

    fn next_event(&mut self, timeout: Duration) -> io::Result<Option<TerminalEvent>> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if !crossterm::event::poll(left)? {
                return Ok(None);
            }
            if let Some(event) = translate(crossterm::event::read()?) {
                return Ok(Some(event));
            }
        }
    }
}

/// The event the port gives for one crossterm event, or nothing for one it skips.
fn translate(event: Event) -> Option<TerminalEvent> {
    match event {
        Event::Key(key) => key_of(key).map(TerminalEvent::Key),
        Event::Resize(..) => Some(TerminalEvent::Resize),
        // A paste, a mouse event, and focus changes: no screen takes them.
        _ => None,
    }
}

fn key_of(event: KeyEvent) -> Option<Key> {
    if !matches!(event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }
    // A key held with Super, Hyper, or Meta has no `Key`; dropping the modifier would turn Super+r into r.
    if event
        .modifiers
        .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
    {
        return None;
    }
    let mut modifiers = Modifiers {
        ctrl: event.modifiers.contains(KeyModifiers::CONTROL),
        alt: event.modifiers.contains(KeyModifiers::ALT),
        shift: event.modifiers.contains(KeyModifiers::SHIFT),
    };
    let code = match event.code {
        CtCode::Char(c) => {
            if modifiers.shift {
                let mut upper = c.to_uppercase();
                if let (Some(only), None) = (upper.next(), upper.next()) {
                    modifiers.shift = false;
                    KeyCode::Char(only)
                } else {
                    KeyCode::Char(c)
                }
            } else {
                KeyCode::Char(c)
            }
        }
        CtCode::BackTab => {
            modifiers.shift = false;
            KeyCode::BackTab
        }
        CtCode::Enter => KeyCode::Enter,
        CtCode::Tab => KeyCode::Tab,
        CtCode::Esc => KeyCode::Esc,
        CtCode::Backspace => KeyCode::Backspace,
        CtCode::Delete => KeyCode::Delete,
        CtCode::Insert => KeyCode::Insert,
        CtCode::Up => KeyCode::Up,
        CtCode::Down => KeyCode::Down,
        CtCode::Left => KeyCode::Left,
        CtCode::Right => KeyCode::Right,
        CtCode::Home => KeyCode::Home,
        CtCode::End => KeyCode::End,
        CtCode::PageUp => KeyCode::PageUp,
        CtCode::PageDown => KeyCode::PageDown,
        CtCode::F(n) => KeyCode::F(n),
        _ => return None,
    };
    Some(Key { code, modifiers })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crossterm::event::{KeyEventState, MouseEvent, MouseEventKind};
    use winter_workspace_test_support::TempTree;

    use super::*;

    #[test]
    fn a_descriptor_names_its_stand_in_for_the_length_of_the_call_alone() {
        let tree = TempTree::new().expect("a tree");
        let (target_path, stand_in_path) =
            (tree.root().join("target"), tree.root().join("stand-in"));
        let mut target = File::create(&target_path).expect("the target");
        let stand_in = File::create(&stand_in_path).expect("the stand-in");

        target.write_all(b"before ").expect("a write");
        let written = with_fd_naming(target.as_raw_fd(), stand_in.as_fd(), || {
            (&target).write_all(b"during")
        });
        target.write_all(b"after").expect("a write");

        written.expect("the swap").expect("a write");
        assert_eq!(
            std::fs::read_to_string(target_path).expect("read"),
            "before after"
        );
        assert_eq!(
            std::fs::read_to_string(stand_in_path).expect("read"),
            "during"
        );
    }

    #[test]
    fn a_descriptor_is_given_back_when_the_call_unwinds() {
        let tree = TempTree::new().expect("a tree");
        let target_path = tree.root().join("target");
        let mut target = File::create(&target_path).expect("the target");
        let stand_in = File::create(tree.root().join("stand-in")).expect("the stand-in");

        let fd = target.as_raw_fd();
        let unwound = std::thread::scope(|scope| {
            scope
                .spawn(|| with_fd_naming(fd, stand_in.as_fd(), || -> () { panic!("gave up") }))
                .join()
        });
        target.write_all(b"after").expect("a write");

        assert!(unwound.is_err());
        assert_eq!(std::fs::read_to_string(target_path).expect("read"), "after");
    }

    fn press(code: CtCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn key(code: KeyCode, ctrl: bool, alt: bool, shift: bool) -> Option<TerminalEvent> {
        Some(TerminalEvent::Key(Key {
            code,
            modifiers: Modifiers { ctrl, alt, shift },
        }))
    }

    #[test]
    fn shift_folds_into_the_uppercase_of_a_char() {
        assert_eq!(
            translate(press(CtCode::Char('a'), KeyModifiers::SHIFT)),
            key(KeyCode::Char('A'), false, false, false)
        );
    }

    #[test]
    fn shift_folds_whatever_other_modifiers_are_held() {
        assert_eq!(
            translate(press(
                CtCode::Char('s'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            key(KeyCode::Char('S'), true, false, false)
        );
    }

    #[test]
    fn a_char_whose_uppercase_is_not_one_character_keeps_its_shift() {
        assert_eq!(
            translate(press(CtCode::Char('ß'), KeyModifiers::SHIFT)),
            key(KeyCode::Char('ß'), false, false, true)
        );
    }

    #[test]
    fn back_tab_loses_its_shift() {
        assert_eq!(
            translate(press(CtCode::BackTab, KeyModifiers::SHIFT)),
            key(KeyCode::BackTab, false, false, false)
        );
    }

    #[test]
    fn other_keys_keep_their_modifiers() {
        assert_eq!(
            translate(press(CtCode::Up, KeyModifiers::ALT | KeyModifiers::SHIFT)),
            key(KeyCode::Up, false, true, true)
        );
        assert_eq!(
            translate(press(CtCode::F(5), KeyModifiers::NONE)),
            key(KeyCode::F(5), false, false, false)
        );
        assert_eq!(
            translate(press(CtCode::Char('c'), KeyModifiers::CONTROL)),
            key(KeyCode::Char('c'), true, false, false)
        );
    }

    #[test]
    fn a_repeat_is_kept_and_a_release_is_nothing() {
        let with_kind = |kind| {
            Event::Key(KeyEvent {
                code: CtCode::Char('j'),
                modifiers: KeyModifiers::NONE,
                kind,
                state: KeyEventState::NONE,
            })
        };
        assert_eq!(
            translate(with_kind(KeyEventKind::Repeat)),
            key(KeyCode::Char('j'), false, false, false)
        );
        assert_eq!(translate(with_kind(KeyEventKind::Release)), None);
    }

    #[test]
    fn a_paste_a_mouse_click_and_a_focus_change_are_nothing() {
        assert_eq!(translate(Event::Paste("hello".to_owned())), None);
        assert_eq!(
            translate(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })),
            None
        );
        assert_eq!(translate(Event::FocusGained), None);
    }

    #[test]
    fn a_resize_is_a_resize() {
        assert_eq!(
            translate(Event::Resize(80, 24)),
            Some(TerminalEvent::Resize)
        );
    }

    #[test]
    fn a_key_held_with_super_hyper_or_meta_is_nothing() {
        for held in [KeyModifiers::SUPER, KeyModifiers::HYPER, KeyModifiers::META] {
            assert_eq!(translate(press(CtCode::Char('r'), held)), None);
            assert_eq!(
                translate(press(CtCode::Char('r'), held | KeyModifiers::CONTROL)),
                None
            );
        }
    }

    #[test]
    fn a_key_code_with_no_port_key_is_nothing() {
        assert_eq!(translate(press(CtCode::Null, KeyModifiers::NONE)), None);
        assert_eq!(translate(press(CtCode::CapsLock, KeyModifiers::NONE)), None);
    }

    #[test]
    fn no_terminal_is_what_enxio_and_enoent_mean() {
        for errno in [libc::ENXIO, libc::ENOENT] {
            assert!(matches!(
                open_error(io::Error::from_raw_os_error(errno)),
                OpenError::NoTerminal
            ));
        }
        assert!(matches!(
            open_error(io::Error::from_raw_os_error(libc::EACCES)),
            OpenError::Io(error) if error.raw_os_error() == Some(libc::EACCES)
        ));
    }
}
