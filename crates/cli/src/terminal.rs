//! The terminal of the process: `/dev/tty` opened in raw mode on the alternate screen, drawn through crossterm.
//!
//! This file touches the process's terminal and nothing else of it. crossterm takes raw mode and input from file
//! descriptor 0 when stdin is a terminal and opens `/dev/tty` only otherwise; it installs a SIGWINCH handler on
//! the first event read, and reads `NO_COLOR` from the environment. Mouse reporting is never enabled.
//!
//! crossterm writes its keyboard enhancement query to standard output, so file descriptor 1 names the terminal
//! for the length of that query and nothing reaches what standard output was opened on.
//!
//! The terminal is also lent to a program the library starts: [`Terminal::lend`] leaves the modes and prepares the
//! descriptors, [`Terminal::reclaim`] takes the terminal back. This file transfers the foreground process group of
//! the terminal and changes a signal mask; it starts, waits on and signals no child.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    Key, KeyCode, Modifiers, OpenError, OpenTerminal, Terminal, TerminalEvent, TerminalLoan,
};

/// Opens the controlling terminal of the process. `temp` is the directory the request files of lent terminals are
/// made in.
pub(crate) struct TtyTerminal {
    pub(crate) temp: PathBuf,
}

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
            temp: self.temp.clone(),
            lent: None,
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
    target: BorrowedFd<'_>,
    stand_in: BorrowedFd<'_>,
    ask: impl FnOnce() -> T,
) -> io::Result<T> {
    let saved = target.try_clone_to_owned()?;
    let target = target.as_raw_fd();
    point(target, stand_in)?;
    let _restore = Restore { target, saved };
    Ok(ask())
}

/// Makes the descriptor `target` name what `source` names.
fn point(target: RawFd, source: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: `dup2` takes integers alone. It replaces `target` in one step, so the number is never free for
    // another thread to be handed, and whoever owns `target` goes on owning an open descriptor.
    if unsafe { libc::dup2(source.as_raw_fd(), target) } == -1 {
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
        let _ = point(self.target, self.saved.as_fd());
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
    temp: PathBuf,
    /// What a reclaim restores, while the terminal is lent.
    lent: Option<Lent>,
}

/// The terminal as it stood when it was lent.
struct Lent {
    /// The foreground process group of the terminal, which was the dashboard's.
    foreground: libc::pid_t,
    /// The terminal's settings with the modes undone.
    cooked: libc::termios,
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
            io::stdout().as_fd(),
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

impl Opened {
    /// Gives the terminal back to the dashboard, the foreground group first: until it holds the foreground, the
    /// dashboard is stopped by SIGTTOU at any change of the terminal's settings.
    fn restore(&self, lent: &Lent) -> io::Result<()> {
        set_foreground(self.control.as_raw_fd(), lent.foreground)?;
        set_settings(self.control.as_fd(), &lent.cooked)
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        // A terminal still lent goes back first: its modes are undone already, and the writes of `undo` are
        // those of a background process until the foreground is the dashboard's again.
        if let Some(lent) = self.lent.take() {
            let _ = self.restore(&lent);
        }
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

    fn lend(&mut self, request: &[u8]) -> io::Result<TerminalLoan> {
        if self.lent.is_some() {
            return Err(io::Error::other("the terminal is lent already"));
        }
        // Nothing of the terminal changes until every descriptor is made.
        let request = request_file(&self.temp, request)?;
        let tty = |control: &File| control.try_clone().map(OwnedFd::from);
        let (stdin, stdout, stderr) = (
            tty(&self.control)?,
            tty(&self.control)?,
            tty(&self.control)?,
        );
        let foreground = foreground_of(self.control.as_fd())?;
        self.undo();
        let cooked = match settings(self.control.as_fd()) {
            Ok(cooked) => cooked,
            Err(error) => {
                // The dashboard goes on as it was.
                if self.enter().is_err() {
                    self.undo();
                }
                return Err(error);
            }
        };
        self.lent = Some(Lent { foreground, cooked });
        Ok(TerminalLoan::new(
            stdin,
            stdout,
            stderr,
            request,
            claim_foreground,
        ))
    }

    fn reclaim(&mut self) -> io::Result<()> {
        let Some(lent) = self.lent.take() else {
            return Err(io::Error::other("the terminal is not lent"));
        };
        if let Err(error) = self.restore(&lent) {
            // The drop tries again.
            self.lent = Some(lent);
            return Err(error);
        }
        // What was typed while the program ran is not the dashboard's: the kernel's queue, then what crossterm
        // parsed of it before the loan.
        flush_input(self.control.as_fd())?;
        while crossterm::event::poll(Duration::ZERO)? {
            crossterm::event::read()?;
        }
        if let Err(error) = self.enter() {
            self.undo();
            return Err(error);
        }
        Ok(())
    }
}

/// An unlinked file holding `request`, open read-only at its start. It is made in `temp`, private to the user.
fn request_file(temp: &Path, request: &[u8]) -> io::Result<OwnedFd> {
    let (mut writer, reader) = unlinked_pair(temp)?;
    writer.write_all(request)?;
    writer.flush()?;
    Ok(reader.into())
}

/// Open both descriptions while the file is empty. Even a failed unlink or an
/// interrupted write must never leave a named file containing request bytes.
fn unlinked_pair(temp: &Path) -> io::Result<(File, File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (writer, path) = loop {
        let path = temp.join(format!(
            "winter-request-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => break (file, path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    let reader = File::open(&path);
    std::fs::remove_file(&path)?;
    let reader = reader?;
    let write = writer.metadata()?;
    let read = reader.metadata()?;
    if write.nlink() != 0 || (write.dev(), write.ino()) != (read.dev(), read.ino()) {
        return Err(io::Error::other("request file changed before unlink"));
    }
    Ok((writer, reader))
}

/// The foreground process group of the terminal `tty` names.
fn foreground_of(tty: BorrowedFd<'_>) -> io::Result<libc::pid_t> {
    // SAFETY: `tcgetpgrp` takes an integer and has no other effect.
    match unsafe { libc::tcgetpgrp(tty.as_raw_fd()) } {
        -1 => Err(io::Error::last_os_error()),
        group => Ok(group),
    }
}

fn settings(tty: BorrowedFd<'_>) -> io::Result<libc::termios> {
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `tcgetattr` writes the whole structure when it answers 0, and only then is it read.
    unsafe {
        if libc::tcgetattr(tty.as_raw_fd(), termios.as_mut_ptr()) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(termios.assume_init())
    }
}

/// Sets the settings of the terminal `tty` names and drops what is queued unread.
fn set_settings(tty: BorrowedFd<'_>, termios: &libc::termios) -> io::Result<()> {
    // SAFETY: `termios` is a valid structure for the length of the call, which only reads it.
    if unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSAFLUSH, termios) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn flush_input(tty: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: `tcflush` takes integers alone.
    if unsafe { libc::tcflush(tty.as_raw_fd(), libc::TCIFLUSH) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Makes the process group `group` the foreground group of the terminal `tty` names, with SIGTTOU blocked in this
/// thread for the call alone: a process of a background group that calls `tcsetpgrp` is otherwise stopped by it.
/// Async-signal-safe.
fn set_foreground(tty: RawFd, group: libc::pid_t) -> io::Result<()> {
    let _blocked = BlockedTtou::new()?;
    // SAFETY: `tcsetpgrp` takes integers alone.
    if unsafe { libc::tcsetpgrp(tty, group) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The claim a program the terminal is lent to runs in its own new group before it executes: its group becomes the
/// foreground of the terminal on its descriptor 0. Async-signal-safe: it allocates nothing and makes system calls
/// alone.
fn claim_foreground() -> io::Result<()> {
    // SAFETY: `getpgrp` has no failure and no effect.
    set_foreground(libc::STDIN_FILENO, unsafe { libc::getpgrp() })
}

/// SIGTTOU blocked in the calling thread until this is dropped. No signal disposition changes.
struct BlockedTtou {
    before: libc::sigset_t,
}

impl BlockedTtou {
    fn new() -> io::Result<Self> {
        let mut block = MaybeUninit::<libc::sigset_t>::uninit();
        let mut before = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `sigemptyset` initializes the set, `sigaddset` adds a valid signal to it, and `pthread_sigmask`
        // reads it and writes the previous mask, which is read only when it answered 0. All three are
        // async-signal-safe and allocate nothing.
        unsafe {
            libc::sigemptyset(block.as_mut_ptr());
            libc::sigaddset(block.as_mut_ptr(), libc::SIGTTOU);
            let answer =
                libc::pthread_sigmask(libc::SIG_BLOCK, block.as_ptr(), before.as_mut_ptr());
            if answer != 0 {
                return Err(io::Error::from_raw_os_error(answer));
            }
            Ok(Self {
                before: before.assume_init(),
            })
        }
    }
}

impl Drop for BlockedTtou {
    fn drop(&mut self) {
        // SAFETY: `before` is the mask this thread had; setting it back is async-signal-safe.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.before, std::ptr::null_mut());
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
        let written = with_fd_naming(target.as_fd(), stand_in.as_fd(), || {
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

        let fd = target.as_fd();
        let unwound = std::thread::scope(|scope| {
            scope
                .spawn(|| with_fd_naming(fd, stand_in.as_fd(), || -> () { panic!("gave up") }))
                .join()
        });
        target.write_all(b"after").expect("a write");

        assert!(unwound.is_err());
        assert_eq!(std::fs::read_to_string(target_path).expect("read"), "after");
    }

    #[test]
    fn the_request_writer_has_no_name_before_it_receives_any_bytes() {
        let tree = TempTree::new().expect("a tree");
        let (writer, reader) = unlinked_pair(tree.root()).expect("private descriptors");
        for file in [writer, reader] {
            let metadata = file.metadata().expect("file metadata");
            assert_eq!(metadata.nlink(), 0);
            assert_eq!(metadata.len(), 0);
        }
    }

    #[test]
    fn a_request_file_is_read_only_unlinked_and_read_from_its_start() {
        let tree = TempTree::new().expect("a tree");
        let temp = tree.root().join("temp");
        std::fs::create_dir(&temp).expect("a directory");
        let request = request_file(&temp, b"{\"request\":1}\n").expect("a request file");

        let mut file = File::from(request);
        // SAFETY: `fcntl` with `F_GETFL` takes integers alone.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        assert!(file.write_all(b"more").is_err());
        assert_eq!(std::fs::read_dir(&temp).expect("a listing").count(), 0);
        let mut read = String::new();
        io::Read::read_to_string(&mut file, &mut read).expect("a read");
        assert_eq!(read, "{\"request\":1}\n");
    }

    #[test]
    fn a_request_file_that_cannot_be_made_leaves_nothing() {
        let tree = TempTree::new().expect("a tree");
        let missing = tree.root().join("missing");

        assert!(request_file(&missing, b"x").is_err());
        assert!(!missing.exists());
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
