//! The capture writer: it copies a stream of lines to an echo handle and appends each, timestamped, to a log file
//! that rotates into numbered segments. Only the named file and its segments are written or removed.

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use time::{OffsetDateTime, UtcOffset};

use crate::files::LogFiles;
use crate::services::host::ProviderHost;
use crate::termination::{InternalError, Termination};

/// Which file the writer captures to, and when it rotates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WriterArgs {
    pub log_file: PathBuf,
    /// The bytes the file is rotated to stay within; a single longer entry is rotated right after it is written.
    pub rotate_size: i64,
    /// How many rotated segments are kept; zero or less never rotates.
    pub max_rotations: i64,
}

/// Why the capture ended before the end of its input.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WriterError {
    #[error("could not read a line to capture: {0}")]
    Input(#[source] io::Error),
    #[error("could not echo a captured line: {0}")]
    Echo(#[source] io::Error),
    #[error("could not write the log file {}: {source}", path.display())]
    LogFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl From<WriterError> for Termination {
    fn from(error: WriterError) -> Self {
        match error {
            WriterError::Echo(source) => Self::from_write_error(source),
            error @ (WriterError::Input(_) | WriterError::LogFile { .. }) => {
                Self::Internal(Box::new(InternalError::unexpected(error)))
            }
        }
    }
}

/// [`run_writer`] for an invocation in `cwd`, which a relative log file is taken against, on the clock of `host`.
pub(crate) fn capture(
    args: &WriterArgs,
    cwd: &Path,
    files: &dyn LogFiles,
    input: &mut dyn BufRead,
    echo: &mut dyn Write,
    host: &dyn ProviderHost,
) -> Result<(), WriterError> {
    let args = WriterArgs {
        log_file: cwd.join(&args.log_file),
        ..args.clone()
    };
    run_writer(&args, files, input, echo, &|| host.now())
}

/// Copies `input` to `echo` line by line, and appends each line with the time `now` gives it to the log file,
/// until the input ends. A line is echoed, then written, and both are flushed before the next is read.
///
/// The file's parent directories are created, and a file that already holds bytes is rotated first, so that each
/// run starts a fresh segment. The file is closed on every return.
pub(crate) fn run_writer(
    args: &WriterArgs,
    files: &dyn LogFiles,
    input: &mut dyn BufRead,
    echo: &mut dyn Write,
    now: &dyn Fn() -> OffsetDateTime,
) -> Result<(), WriterError> {
    let path = args.log_file.as_path();
    let failed = |source| WriterError::LogFile {
        path: path.to_path_buf(),
        source,
    };
    let rotates = args.max_rotations > 0;
    let exceeds = |bytes: u64| i128::from(bytes) > i128::from(args.rotate_size);

    if let Some(parent) = path.parent() {
        files.create_dir_all(parent).map_err(failed)?;
    }
    if rotates && files.len(path).map_err(failed)?.is_some_and(|len| len > 0) {
        rotate(files, path, args.max_rotations).map_err(failed)?;
    }
    let mut file = files.open_append(path).map_err(failed)?;
    let mut size = files.len(path).map_err(failed)?.unwrap_or(0);

    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .read_until(b'\n', &mut line)
            .map_err(WriterError::Input)?
            == 0
        {
            return Ok(());
        }
        echo.write_all(String::from_utf8_lossy(&line).as_bytes())
            .and_then(|()| echo.flush())
            .map_err(WriterError::Echo)?;

        let entry = entry(now(), &line);
        let length = entry.len() as u64;
        if rotates && size > 0 && exceeds(size.saturating_add(length)) {
            drop(file);
            rotate(files, path, args.max_rotations).map_err(failed)?;
            file = files.open_append(path).map_err(failed)?;
            size = 0;
        }
        file.write_all(entry.as_bytes())
            .and_then(|()| file.flush())
            .map_err(failed)?;
        size = size.saturating_add(length);
        if rotates && exceeds(size) {
            drop(file);
            rotate(files, path, args.max_rotations).map_err(failed)?;
            file = files.open_append(path).map_err(failed)?;
            size = 0;
        }
    }
}

/// The log entry of `line` read at `at`: the time in UTC to the microsecond, a tab, and the line.
fn entry(at: OffsetDateTime, line: &[u8]) -> String {
    let at = at.to_offset(UtcOffset::UTC);
    let text = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(line));
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z\t{text}\n",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.microsecond(),
    )
}

/// Moves the file at `path` to its first segment, each segment one number up, and drops the one numbered `max`.
fn rotate(files: &dyn LogFiles, path: &Path, max: i64) -> io::Result<()> {
    files.remove(&segment(path, max))?;
    for number in (1..max).rev() {
        let from = segment(path, number);
        if files.len(&from)?.is_some() {
            files.rename(&from, &segment(path, number + 1))?;
        }
    }
    files.rename(path, &segment(path, 1))
}

/// The segment `number` of the log at `path`: `api.log.1` for `api.log`.
fn segment(path: &Path, number: i64) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(format!(".{number}"));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::rc::Rc;

    use time::{Date, Month};

    use super::*;

    const LOG: &str = "/ws/logs/a.log";
    /// The bytes of an entry besides its line: the time, the tab, and the newline.
    const FRAME: usize = "2026-01-02T03:04:05.000006Z\t\n".len();

    #[derive(Default)]
    struct State {
        files: BTreeMap<PathBuf, Vec<u8>>,
        directories: Vec<PathBuf>,
        open: usize,
        flushes: usize,
        fail_open: bool,
        fail_write: bool,
    }

    /// Log files in memory, which count the handles that are open.
    #[derive(Default)]
    struct MemoryLogs(Rc<RefCell<State>>);

    impl MemoryLogs {
        fn holding(path: &str, bytes: &[u8]) -> Self {
            let logs = Self::default();
            logs.0
                .borrow_mut()
                .files
                .insert(PathBuf::from(path), bytes.to_vec());
            logs
        }

        /// The lines of each file's entries, by path.
        fn lines(&self) -> Vec<(String, Vec<String>)> {
            self.0
                .borrow()
                .files
                .iter()
                .map(|(path, bytes)| {
                    let lines = String::from_utf8_lossy(bytes)
                        .lines()
                        .map(|line| line.rsplit('\t').next().unwrap_or(line).to_owned())
                        .collect();
                    (path.display().to_string(), lines)
                })
                .collect()
        }

        fn text(&self, path: &str) -> String {
            String::from_utf8(self.0.borrow().files[Path::new(path)].clone()).expect("UTF-8")
        }
    }

    struct Handle {
        state: Rc<RefCell<State>>,
        path: PathBuf,
    }

    impl Write for Handle {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut state = self.state.borrow_mut();
            if state.fail_write {
                return Err(io::Error::from(io::ErrorKind::StorageFull));
            }
            state
                .files
                .get_mut(&self.path)
                .expect("the open file")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.state.borrow_mut().flushes += 1;
            Ok(())
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            self.state.borrow_mut().open -= 1;
        }
    }

    impl LogFiles for MemoryLogs {
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            self.0.borrow_mut().directories.push(path.to_path_buf());
            Ok(())
        }

        fn len(&self, path: &Path) -> io::Result<Option<u64>> {
            Ok(self
                .0
                .borrow()
                .files
                .get(path)
                .map(|bytes| bytes.len() as u64))
        }

        fn open_append(&self, path: &Path) -> io::Result<Box<dyn Write>> {
            let mut state = self.0.borrow_mut();
            if state.fail_open {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            state.files.entry(path.to_path_buf()).or_default();
            state.open += 1;
            Ok(Box::new(Handle {
                state: Rc::clone(&self.0),
                path: path.to_path_buf(),
            }))
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            let mut state = self.0.borrow_mut();
            assert_eq!(state.open, 0, "renamed while a handle was open");
            let bytes = state
                .files
                .remove(from)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            state.files.insert(to.to_path_buf(), bytes);
            Ok(())
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            self.0.borrow_mut().files.remove(path);
            Ok(())
        }
    }

    /// An echo handle that keeps what was written and what had been written at the last flush.
    #[derive(Clone, Default)]
    struct Echo {
        written: Rc<RefCell<Vec<u8>>>,
        flushed: Rc<RefCell<Vec<u8>>>,
    }

    impl Write for Echo {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.written.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed.borrow_mut().clone_from(&self.written.borrow());
            Ok(())
        }
    }

    struct FailingEcho(io::ErrorKind);

    impl Write for FailingEcho {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn at() -> OffsetDateTime {
        Date::from_calendar_date(2026, Month::January, 2)
            .and_then(|date| date.with_hms_micro(3, 4, 5, 6))
            .expect("a time")
            .assume_utc()
    }

    fn args(rotate_size: i64, max_rotations: i64) -> WriterArgs {
        WriterArgs {
            log_file: PathBuf::from(LOG),
            rotate_size,
            max_rotations,
        }
    }

    fn run(
        logs: &MemoryLogs,
        args: &WriterArgs,
        input: &[u8],
    ) -> (Result<(), WriterError>, String) {
        let mut input = input;
        let mut echo = Vec::new();
        let result = run_writer(args, logs, &mut input, &mut echo, &at);
        assert_eq!(logs.0.borrow().open, 0, "the file is closed");
        (result, String::from_utf8(echo).expect("UTF-8"))
    }

    /// A size an entry of a one-byte line fits `entries` times and no more.
    fn room_for(entries: usize) -> i64 {
        i64::try_from(entries * (FRAME + 1)).expect("small")
    }

    #[test]
    fn a_line_is_echoed_as_it_is_and_entered_with_its_time() {
        let logs = MemoryLogs::default();

        let (result, echo) = run(&logs, &args(1000, 5), b"line\n");

        result.expect("captured");
        assert_eq!(echo, "line\n");
        assert_eq!(logs.text(LOG), "2026-01-02T03:04:05.000006Z\tline\n");
        assert_eq!(logs.0.borrow().directories, [PathBuf::from("/ws/logs")]);
    }

    #[test]
    fn a_time_of_another_offset_is_entered_in_utc() {
        let east = at().to_offset(UtcOffset::from_hms(5, 0, 0).expect("an offset"));

        assert_eq!(entry(east, b"x"), "2026-01-02T03:04:05.000006Z\tx\n");
    }

    /// Input that gives one line to a refill, and checks at each that the lines before were echoed and entered.
    struct Paced {
        lines: Vec<&'static [u8]>,
        given: usize,
        current: &'static [u8],
        echo: Echo,
        state: Rc<RefCell<State>>,
        checked: Rc<Cell<usize>>,
    }

    impl Read for Paced {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("the writer reads through the buffer")
        }
    }

    impl BufRead for Paced {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.current.is_empty() {
                let before = self.lines[..self.given].concat();
                assert_eq!(*self.echo.flushed.borrow(), before, "echoed and flushed");
                let state = self.state.borrow();
                let entered = state.files[Path::new(LOG)]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count();
                assert_eq!(entered, self.given, "entered");
                assert_eq!(state.flushes, self.given, "flushed");
                self.checked.set(self.checked.get() + 1);
                if let Some(next) = self.lines.get(self.given) {
                    self.current = next;
                    self.given += 1;
                }
            }
            Ok(self.current)
        }

        fn consume(&mut self, amount: usize) {
            self.current = &self.current[amount..];
        }
    }

    #[test]
    fn each_line_is_echoed_and_entered_before_the_next_is_read() {
        let logs = MemoryLogs::default();
        let mut echo = Echo::default();
        let checked = Rc::new(Cell::new(0));
        let mut input = Paced {
            lines: vec![b"one\n", b"two\n"],
            given: 0,
            current: b"",
            echo: echo.clone(),
            state: Rc::clone(&logs.0),
            checked: Rc::clone(&checked),
        };

        run_writer(&args(1000, 5), &logs, &mut input, &mut echo, &at).expect("captured");

        assert_eq!(checked.get(), 3);
    }

    #[test]
    fn a_last_line_without_a_newline_is_echoed_and_entered() {
        let logs = MemoryLogs::default();

        let (result, echo) = run(&logs, &args(1000, 5), b"one\n\ntail");

        result.expect("captured");
        assert_eq!(echo, "one\n\ntail");
        assert_eq!(
            logs.lines(),
            [(LOG.to_owned(), vec!["one".into(), "".into(), "tail".into()])]
        );
        assert!(logs.text(LOG).ends_with("\ttail\n"));
    }

    #[test]
    fn invalid_utf_8_is_echoed_and_entered_with_replacement() {
        let logs = MemoryLogs::default();

        let (result, echo) = run(&logs, &args(1000, 5), b"a\xffb\n");

        result.expect("captured");
        assert_eq!(echo, "a\u{fffd}b\n");
        assert!(logs.text(LOG).ends_with("\ta\u{fffd}b\n"));
    }

    #[test]
    fn an_entry_that_would_pass_the_size_rotates_first() {
        let logs = MemoryLogs::default();

        run(&logs, &args(100, 5), b"a\nb\nc\nd\n")
            .0
            .expect("captured");

        // Three entries of 30 bytes fit in 100; the fourth would not.
        assert_eq!(
            logs.lines(),
            [
                (LOG.to_owned(), vec!["d".into()]),
                (format!("{LOG}.1"), vec!["a".into(), "b".into(), "c".into()]),
            ]
        );
    }

    #[test]
    fn an_entry_that_just_fills_the_size_does_not_rotate() {
        let logs = MemoryLogs::default();

        run(&logs, &args(room_for(2), 5), b"a\nb\n")
            .0
            .expect("captured");

        assert_eq!(
            logs.lines(),
            [(LOG.to_owned(), vec!["a".into(), "b".into()])]
        );
    }

    #[test]
    fn an_entry_over_the_size_on_its_own_is_written_and_then_rotated() {
        let logs = MemoryLogs::default();
        let long = "x".repeat(200);

        run(&logs, &args(100, 5), format!("{long}\n").as_bytes())
            .0
            .expect("captured");

        assert_eq!(
            logs.lines(),
            [(LOG.to_owned(), vec![]), (format!("{LOG}.1"), vec![long]),]
        );
    }

    #[test]
    fn no_more_segments_than_the_maximum_are_kept() {
        let logs = MemoryLogs::default();

        run(&logs, &args(room_for(1), 2), b"a\nb\nc\nd\n")
            .0
            .expect("captured");

        assert_eq!(
            logs.lines(),
            [
                (LOG.to_owned(), vec!["d".into()]),
                (format!("{LOG}.1"), vec!["c".into()]),
                (format!("{LOG}.2"), vec!["b".into()]),
            ]
        );
    }

    #[test]
    fn with_no_rotations_nothing_rotates_and_a_run_appends() {
        let logs = MemoryLogs::holding(LOG, b"earlier\n");

        run(&logs, &args(10, 0), b"a\nb\n").0.expect("captured");

        assert_eq!(
            logs.lines(),
            [(
                LOG.to_owned(),
                vec!["earlier".into(), "a".into(), "b".into()]
            )]
        );
    }

    #[test]
    fn a_run_rotates_a_file_that_holds_bytes_and_no_other() {
        let held = MemoryLogs::holding(LOG, b"earlier\n");
        run(&held, &args(1000, 5), b"a\n").0.expect("captured");
        assert_eq!(
            held.lines(),
            [
                (LOG.to_owned(), vec!["a".into()]),
                (format!("{LOG}.1"), vec!["earlier".into()]),
            ]
        );

        let empty = MemoryLogs::holding(LOG, b"");
        run(&empty, &args(1000, 5), b"a\n").0.expect("captured");
        assert_eq!(empty.lines(), [(LOG.to_owned(), vec!["a".into()])]);
    }

    #[test]
    fn an_echo_failure_closes_the_file_and_ends_with_exit_1() {
        for (kind, closed_pipe) in [
            (io::ErrorKind::BrokenPipe, true),
            (io::ErrorKind::Other, false),
        ] {
            let logs = MemoryLogs::default();
            let mut input: &[u8] = b"a\n";

            let error = run_writer(
                &args(1000, 5),
                &logs,
                &mut input,
                &mut FailingEcho(kind),
                &at,
            )
            .expect_err("the echo fails");

            assert!(matches!(error, WriterError::Echo(_)), "{error:?}");
            assert_eq!(logs.0.borrow().open, 0);
            assert_eq!(logs.text(LOG), "", "the echo comes before the write");
            let ending = Termination::from(error);
            assert_eq!(ending.exit_code(), 1);
            assert_eq!(matches!(ending, Termination::BrokenPipe), closed_pipe);
        }
    }

    #[test]
    fn a_log_file_failure_names_the_file_closes_it_and_ends_with_exit_1() {
        for (fail_open, fail_write) in [(true, false), (false, true)] {
            let logs = MemoryLogs::default();
            logs.0.borrow_mut().fail_open = fail_open;
            logs.0.borrow_mut().fail_write = fail_write;

            let error = run(&logs, &args(1000, 5), b"a\n").0.expect_err("fails");

            assert!(
                matches!(&error, WriterError::LogFile { path, .. } if path == Path::new(LOG)),
                "{error:?}"
            );
            assert!(error.to_string().contains(LOG), "{error}");
            assert_eq!(Termination::from(error).exit_code(), 1);
        }
    }
}
