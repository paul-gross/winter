//! The bounded run of groups of per-repository tasks on scoped workers.
//!
//! Each group runs on a worker of its own, its tasks one after another, and at most a bound of groups run at
//! once. The calling thread alone is told of each diagnostic line and each result, in the order they happen.

use std::any::Any;
use std::backtrace::Backtrace;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;

use crate::diagnostics::Diagnostics;
use crate::logging::Log;
use crate::termination::{InternalError, Termination};

/// The groups in flight of a run of remote tasks.
pub const REMOTE_TASKS: usize = 4;

/// The groups in flight of a run of worktree probes.
pub const STATUS_PROBES: usize = 8;

/// One unit of work. Tasks of one group run one after another on one worker; groups run at once up to the bound.
pub struct Group<T> {
    /// The name of the Git store the tasks of the group share. [`fan_out`] neither reads it nor merges groups by
    /// it, and two groups of one key run at once: the caller puts every task that touches one store in one group.
    pub key: String,
    pub tasks: Vec<T>,
}

/// The stream a line of a worker is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Err,
}

/// What a worker sends the coordinating thread, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<R> {
    /// A complete line the worker's `Diagnostics` wrote, without its newline.
    Line(Stream, String),
    /// The result of a task, and the position of that task in the flattened input.
    Done(usize, R),
}

/// Runs `work` for every task of every group with at most `bound` groups in flight, a bound of zero counting as
/// one. `on_message` runs on the calling thread as each message arrives. The results are in input order,
/// whatever the completion order.
///
/// The `Diagnostics` a task is handed carries [`Log::DEFAULT`]: a task that reports under the log of the
/// invocation builds its own over the same handle.
///
/// An `Err` from `on_message` starts no further task and tells it nothing more; the running tasks finish, and
/// that `Termination` is the answer. A task that panics ends its group alone; once every other worker has
/// finished, the answer is `InternalError::Panic`, whatever `on_message` answered.
pub fn fan_out<T: Sync, R: Send>(
    bound: usize,
    groups: Vec<Group<T>>,
    work: &(dyn Fn(&T, &mut Diagnostics<'_>) -> R + Sync),
    on_message: &mut dyn FnMut(&Message<R>) -> Result<(), Termination>,
) -> Result<Vec<R>, Termination> {
    let stop = &AtomicBool::new(false);
    let mut results: Vec<Option<R>> = groups
        .iter()
        .flat_map(|group| &group.tasks)
        .map(|_| None)
        .collect();
    thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        // Each group with the position of its first task in the flattened input.
        let mut waiting = groups.iter().scan(0, |next, group| {
            let first = *next;
            *next += group.tasks.len();
            Some((first, group.tasks.as_slice()))
        });
        let start = |(first, tasks)| {
            let send = send.clone();
            scope.spawn(move || run_group(first, tasks, work, stop, &send))
        };
        let mut workers: Vec<_> = waiting.by_ref().take(bound.max(1)).map(start).collect();
        let mut active = workers.len();
        let mut refused = None;
        while active > 0 {
            match receive.recv().expect("this thread holds a sender") {
                Event::Told(message) if refused.is_none() => match on_message(&message) {
                    Ok(()) => {
                        if let Message::Done(index, result) = message {
                            results[index] = Some(result);
                        }
                    }
                    Err(termination) => {
                        stop.store(true, Ordering::SeqCst);
                        refused = Some(termination);
                    }
                },
                Event::Told(_) => {}
                Event::Ended => {
                    active -= 1;
                    if refused.is_none()
                        && let Some(group) = waiting.next()
                    {
                        workers.push(start(group));
                        active += 1;
                    }
                }
            }
        }
        // Every worker is joined here, so the scope has no panic left to raise.
        let mut panicked = None;
        for worker in workers {
            if let Err(payload) = worker.join() {
                panicked.get_or_insert(payload);
            }
        }
        if let Some(payload) = panicked {
            return Err(panic_ending(payload.as_ref()));
        }
        refused.map_or(Ok(()), Err)
    })?;
    Ok(results
        .into_iter()
        .map(|result| result.expect("every task of a run nothing stopped sent its result"))
        .collect())
}

/// What a worker puts on the channel: a message for the caller, or the end of its group.
enum Event<R> {
    Told(Message<R>),
    Ended,
}

/// Sends the end of a group when dropped, so that a worker that unwinds still frees its place.
struct Ending<'a, R>(&'a Sender<Event<R>>);

impl<R> Drop for Ending<'_, R> {
    fn drop(&mut self) {
        // A receiver that is gone belongs to a caller that is unwinding.
        let _ = self.0.send(Event::Ended);
    }
}

fn run_group<T, R>(
    first: usize,
    tasks: &[T],
    work: &(dyn Fn(&T, &mut Diagnostics<'_>) -> R + Sync),
    stop: &AtomicBool,
    send: &Sender<Event<R>>,
) {
    let _ending = Ending(send);
    for (offset, task) in tasks.iter().enumerate() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut lines = Lines {
            send,
            pending: Vec::new(),
        };
        let result = work(
            task,
            &mut Diagnostics {
                err: &mut lines,
                log: Log::DEFAULT,
            },
        );
        // An unfinished line goes out before the result of its task.
        drop(lines);
        let _ = send.send(Event::Told(Message::Done(first + offset, result)));
    }
}

/// The stderr handle of one task: it holds what is written until a line is complete, and sends the line.
struct Lines<'a, R> {
    send: &'a Sender<Event<R>>,
    pending: Vec<u8>,
}

impl<R> Lines<'_, R> {
    fn send_line(&self, line: &[u8]) {
        let line = String::from_utf8_lossy(line).into_owned();
        let _ = self
            .send
            .send(Event::Told(Message::Line(Stream::Err, line)));
    }
}

impl<R> Write for Lines<'_, R> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            self.pending.extend_from_slice(piece);
            if self.pending.ends_with(b"\n") {
                self.send_line(&self.pending[..self.pending.len() - 1]);
                self.pending.clear();
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<R> Drop for Lines<'_, R> {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            self.send_line(&self.pending);
        }
    }
}

/// The internal failure of a worker that panicked with `payload`.
fn panic_ending(payload: &(dyn Any + Send)) -> Termination {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a worker panicked");
    Termination::Internal(Box::new(InternalError::Panic {
        message: message.to_owned(),
        backtrace: Backtrace::disabled(),
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::OsStr;
    use std::path::Path;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::programs::{
        Call, Exit, Finished, Group as ProgramGroup, Program, RunPrograms, Stdin,
    };

    /// How long a wait lasts before the test fails rather than hangs.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// How long a call is held for one past the bound to arrive.
    const GRACE: Duration = Duration::from_millis(20);

    /// Marks that one thread raises and another waits for.
    #[derive(Default)]
    struct Marks {
        raised: Mutex<BTreeSet<usize>>,
        changed: Condvar,
    }

    impl Marks {
        fn raise(&self, mark: usize) {
            self.raised.lock().expect("marks").insert(mark);
            self.changed.notify_all();
        }

        fn wait_for(&self, mark: usize) {
            let raised = self.raised.lock().expect("marks");
            let (_raised, waited) = self
                .changed
                .wait_timeout_while(raised, PATIENCE, |raised| !raised.contains(&mark))
                .expect("marks");
            assert!(!waited.timed_out(), "mark {mark} was never raised");
        }

        fn all(&self) -> Vec<usize> {
            self.raised.lock().expect("marks").iter().copied().collect()
        }
    }

    /// One group of one task for each number below `count`, the task being that number.
    fn singles(count: usize) -> Vec<Group<usize>> {
        (0..count)
            .map(|task| Group {
                key: task.to_string(),
                tasks: vec![task],
            })
            .collect()
    }

    #[derive(Default)]
    struct Flight {
        groups: BTreeSet<String>,
        most: usize,
        calls: usize,
        overlapped: bool,
    }

    /// Programs that hold each call until `bound` of them have been in flight together, and then until one more
    /// is or the grace has passed.
    struct Recording {
        bound: usize,
        flight: Mutex<Flight>,
        changed: Condvar,
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let group = call.args[0].to_string_lossy().into_owned();
            let mut flight = self.flight.lock().expect("flight");
            flight.calls += 1;
            flight.overlapped |= !flight.groups.insert(group.clone());
            flight.most = flight.most.max(flight.groups.len());
            self.changed.notify_all();
            let (flight, waited) = self
                .changed
                .wait_timeout_while(flight, PATIENCE, |flight| flight.most < self.bound)
                .expect("flight");
            let reached = !waited.timed_out();
            let (mut flight, _) = self
                .changed
                .wait_timeout_while(flight, GRACE, |flight| flight.most <= self.bound)
                .expect("flight");
            flight.groups.remove(&group);
            drop(flight);
            assert!(reached, "the bound was never reached");
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    #[test]
    fn git_calls_stay_within_the_bound_and_the_tasks_of_one_group_never_overlap() {
        // A bound of zero counts as one.
        for (given, bound) in [
            (0, 1),
            (1, 1),
            (REMOTE_TASKS, REMOTE_TASKS),
            (STATUS_PROBES, STATUS_PROBES),
        ] {
            let programs = Recording {
                bound,
                flight: Mutex::default(),
                changed: Condvar::new(),
            };
            let groups = (0..20)
                .map(|group| Group {
                    key: group.to_string(),
                    tasks: vec![group.to_string(); 3],
                })
                .collect();

            let results = fan_out(
                given,
                groups,
                &|group: &String, _| {
                    let args = [OsStr::new(group)];
                    programs
                        .run(&Call {
                            program: Program::Git,
                            args: &args,
                            cwd: Path::new("/ws"),
                            timeout: None,
                            env: &[],
                            remove: &[],
                            stdin: Stdin::Null,
                            group: ProgramGroup::Inherit,
                            interrupts: None,
                        })
                        .is_ok()
                },
                &mut |_| Ok(()),
            )
            .expect("a run");

            let flight = programs.flight.lock().expect("flight");
            assert_eq!(results, [true; 60], "bound {given}");
            assert_eq!(flight.calls, 60, "bound {given}");
            assert_eq!(flight.most, bound, "bound {given}");
            assert!(!flight.overlapped, "bound {given}");
        }
    }

    #[test]
    fn done_follows_completion_order_and_the_results_follow_input_order() {
        let told = Marks::default();
        let mut seen = Vec::new();

        let results = fan_out(
            4,
            singles(4),
            &|&task, _| {
                if task < 3 {
                    told.wait_for(task + 1);
                }
                task * 10
            },
            &mut |message| {
                if let Message::Done(index, result) = message {
                    seen.push((*index, *result));
                    told.raise(*index);
                }
                Ok(())
            },
        )
        .expect("a run");

        assert_eq!(seen, [(3, 30), (2, 20), (1, 10), (0, 0)]);
        assert_eq!(results, [0, 10, 20, 30]);
    }

    #[test]
    fn a_line_arrives_whole_while_its_task_runs_and_before_its_done() {
        let halves = Marks::default();
        let told = Marks::default();
        let mut seen = Vec::new();

        fan_out(
            2,
            singles(2),
            &|&task, diagnostics| {
                write!(diagnostics.err, "task {task} ").expect("a write");
                // Both first halves are written before either second half.
                halves.raise(task);
                halves.wait_for(1 - task);
                write!(diagnostics.err, "says\nunfinished {task}").expect("a write");
                // The caller is told of the complete line before the task ends.
                told.wait_for(task);
                task
            },
            &mut |message| {
                if let Message::Line(_, line) = message {
                    for task in 0..2 {
                        if *line == format!("task {task} says") {
                            told.raise(task);
                        }
                    }
                }
                seen.push(message.clone());
                Ok(())
            },
        )
        .expect("a run");

        assert_eq!(seen.len(), 6, "{seen:?}");
        for task in 0..2 {
            let position = |wanted: Message<usize>| {
                seen.iter()
                    .position(|message| *message == wanted)
                    .unwrap_or_else(|| panic!("{wanted:?} is not in {seen:?}"))
            };
            let line = |text: String| position(Message::Line(Stream::Err, text));
            let said = line(format!("task {task} says"));
            let unfinished = line(format!("unfinished {task}"));
            let done = position(Message::Done(task, task));
            assert!(said < unfinished && unfinished < done, "{seen:?}");
        }
    }

    #[test]
    fn the_failure_of_one_task_leaves_every_other_result_in_place() {
        let groups = vec![
            Group {
                key: "alpha".to_owned(),
                tasks: vec![0, 1, 2],
            },
            Group {
                key: "beta".to_owned(),
                tasks: vec![3, 4],
            },
        ];

        let results = fan_out(
            2,
            groups,
            &|&task, _| if task == 1 { Err(task) } else { Ok(task) },
            &mut |_| Ok(()),
        )
        .expect("a run");

        assert_eq!(results, [Ok(0), Err(1), Ok(2), Ok(3), Ok(4)]);
    }

    #[test]
    fn a_refused_done_starts_no_further_group_and_is_the_answer() {
        let refused = Marks::default();
        let started = Marks::default();
        let finished = Marks::default();
        let mut told = 0;

        let answer = fan_out(
            2,
            singles(5),
            &|&task, _| {
                started.raise(task);
                // Task 1 is running when the refusal comes, and still runs after it.
                if task == 0 {
                    started.wait_for(1);
                } else {
                    refused.wait_for(0);
                    finished.raise(task);
                }
            },
            &mut |_| {
                told += 1;
                refused.raise(0);
                Err(Termination::Aborted { interrupted: false })
            },
        );

        assert!(
            matches!(answer, Err(Termination::Aborted { interrupted: false })),
            "{answer:?}"
        );
        assert_eq!(told, 1);
        assert_eq!(started.all(), [0, 1]);
        assert_eq!(finished.all(), [1]);
    }

    #[test]
    fn a_panicking_task_ends_as_the_internal_failure_after_the_other_groups_complete() {
        for bound in [1, 4] {
            let completed = Marks::default();

            let answer = fan_out(
                bound,
                singles(6),
                &|&task, _| {
                    assert!(task != 0, "task zero fails");
                    completed.raise(task);
                },
                &mut |_| Ok(()),
            );

            let Err(Termination::Internal(error)) = answer else {
                panic!("bound {bound}: {answer:?}");
            };
            assert!(
                matches!(&*error, InternalError::Panic { message, .. } if message == "task zero fails"),
                "bound {bound}: {error:?}"
            );
            assert_eq!(completed.all(), [1, 2, 3, 4, 5], "bound {bound}");
        }
    }

    #[test]
    fn a_stopped_group_starts_no_further_task() {
        let stop = AtomicBool::new(false);
        let ran = Marks::default();
        let (send, receive) = mpsc::channel();

        run_group(
            0,
            &[0, 1, 2],
            &|&task, _| {
                ran.raise(task);
                stop.store(true, Ordering::SeqCst);
            },
            &stop,
            &send,
        );
        drop(send);

        assert_eq!(ran.all(), [0]);
        let events: Vec<_> = receive.iter().collect();
        assert!(
            matches!(
                events.as_slice(),
                [Event::Told(Message::Done(0, ())), Event::Ended]
            ),
            "{} events",
            events.len()
        );
    }

    #[test]
    fn a_panic_skips_the_rest_of_its_own_group_alone() {
        let completed = Marks::default();
        let groups = vec![
            Group {
                key: "alpha".to_owned(),
                tasks: vec![0, 1],
            },
            Group {
                key: "beta".to_owned(),
                tasks: vec![2, 3],
            },
        ];

        let answer = fan_out(
            1,
            groups,
            &|&task, _| {
                assert!(task != 0, "task zero fails");
                completed.raise(task);
            },
            &mut |_| Ok(()),
        );

        assert!(
            matches!(answer, Err(Termination::Internal(_))),
            "{answer:?}"
        );
        assert_eq!(completed.all(), [2, 3]);
    }

    #[test]
    fn a_panic_is_the_answer_over_a_refusal() {
        let started = Marks::default();
        let refused = Marks::default();

        let answer = fan_out(
            2,
            singles(2),
            &|&task, _| {
                started.raise(task);
                // Task 1 is running when the refusal comes, and panics after it.
                if task == 0 {
                    started.wait_for(1);
                } else {
                    refused.wait_for(0);
                    panic!("task one fails");
                }
            },
            &mut |_| {
                refused.raise(0);
                Err(Termination::Aborted { interrupted: false })
            },
        );

        assert!(
            matches!(answer, Err(Termination::Internal(_))),
            "{answer:?}"
        );
    }
}
