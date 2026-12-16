//! The admission policy of one-shot children, as pure data: how many may run, which waits, and what a newer
//! submission displaces. It starts nothing: [`Work`](super::Work) owns the threads, tickets, cancellation, and
//! joins, and asks the policy what to start and what to cancel.
//!
//! At most [`MAX_CHILDREN`] children run at once. One slot is held for a deliberate action, so reads share the
//! remaining [`READ_SLOTS`] and saturating them never keeps an action from starting. A read belongs to a
//! [`ReadKey`] and has at most one chunk in flight; the chunks waiting for a slot run first come, first served, and
//! a key's chunks run in the order they were submitted. A slot is free again only once its worker is reaped, while
//! a read stays judged by its key's series until the loop has consumed its result.

use std::collections::{HashMap, VecDeque};

/// The most one-shot children alive at once.
pub(super) const MAX_CHILDREN: usize = 4;

/// The slots reads share; the last of [`MAX_CHILDREN`] is held for a deliberate action.
pub(super) const READ_SLOTS: usize = MAX_CHILDREN - 1;

/// One piece of one-shot work, from submission until its worker is reaped.
pub(super) type JobId = u64;

/// The series a read chunk belongs to: the screen instance, the handle of the owner that observes, and its observer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ReadKey {
    pub screen: u64,
    pub owner: u64,
    pub observer: u64,
}

/// What the caller of the policy does next, in this order: set the cancel flag of each job in `cancel`, forget each
/// job in `dropped` (it never started), and start each job in `start`.
pub(super) struct Step<T> {
    pub cancel: Vec<JobId>,
    pub dropped: Vec<JobId>,
    pub start: Vec<(JobId, T)>,
}

impl<T> Default for Step<T> {
    fn default() -> Self {
        Self {
            cancel: Vec::new(),
            dropped: Vec::new(),
            start: Vec::new(),
        }
    }
}

struct Flying {
    job: JobId,
    key: ReadKey,
}

struct Waiting<T> {
    job: JobId,
    key: ReadKey,
    epoch: u64,
    payload: T,
}

/// The admission state: what runs, what waits, and the current series of each key.
pub(super) struct Policy<T> {
    next: JobId,
    /// The series each key is on; replacing a series starts the next.
    epochs: HashMap<ReadKey, u64>,
    action: Option<JobId>,
    flying: Vec<Flying>,
    /// The key and series of each started read whose result has not been consumed, reaped or not.
    started: HashMap<JobId, (ReadKey, u64)>,
    waiting: VecDeque<Waiting<T>>,
}

impl<T> Policy<T> {
    pub(super) fn new() -> Self {
        Self {
            next: 1,
            epochs: HashMap::new(),
            action: None,
            flying: Vec::new(),
            started: HashMap::new(),
            waiting: VecDeque::new(),
        }
    }

    /// A fresh job id; ids are never reused.
    pub(super) fn reserve(&mut self) -> JobId {
        let job = self.next;
        self.next += 1;
        job
    }

    /// Takes the action slot for `job`; false, and nothing taken, when a deliberate action holds it.
    pub(super) fn take_action(&mut self, job: JobId) -> bool {
        if self.action.is_some() {
            return false;
        }
        self.action = Some(job);
        true
    }

    /// Replace series: the chunk `payload` starts `key`'s next series. Its pending chunks are dropped and its
    /// in-flight chunk is cancelled, and nothing of another key is touched. The chunk starts once the in-flight one
    /// is released.
    pub(super) fn replace_series(&mut self, key: ReadKey, job: JobId, payload: T) -> Step<T> {
        let mut step = self.revoke(key);
        let epoch = self.epochs[&key];
        self.waiting.push_back(Waiting {
            job,
            key,
            epoch,
            payload,
        });
        self.admit(&mut step);
        step
    }

    /// Revoke series: `key` moves to a new series with nothing in it. Its pending chunks are dropped and its
    /// in-flight chunk is cancelled, and nothing of another key is touched.
    pub(super) fn revoke(&mut self, key: ReadKey) -> Step<T> {
        *self.epochs.entry(key).or_insert(0) += 1;
        let mut step = Step::default();
        step.cancel
            .extend(self.flying.iter().filter(|f| f.key == key).map(|f| f.job));
        self.waiting.retain(|waiting| {
            let keep = waiting.key != key;
            if !keep {
                step.dropped.push(waiting.job);
            }
            keep
        });
        step
    }

    /// Continue series: the chunk `payload` is `key`'s next, appended at the back. It supersedes nothing: the
    /// series' pending and in-flight chunks stand.
    pub(super) fn continue_series(&mut self, key: ReadKey, job: JobId, payload: T) -> Step<T> {
        let epoch = *self.epochs.entry(key).or_insert(0);
        self.waiting.push_back(Waiting {
            job,
            key,
            epoch,
            payload,
        });
        let mut step = Step::default();
        self.admit(&mut step);
        step
    }

    /// Frees the slot of `job`, whose worker was reaped, and starts what now fits.
    pub(super) fn release(&mut self, job: JobId) -> Step<T> {
        if self.action == Some(job) {
            self.action = None;
        }
        self.flying.retain(|flying| flying.job != job);
        let mut step = Step::default();
        self.admit(&mut step);
        step
    }

    /// Whether `job` is the action, or a started read still of its key's current series, whether or not it has been
    /// released.
    pub(super) fn current(&self, job: JobId) -> bool {
        self.action == Some(job)
            || self
                .started
                .get(&job)
                .is_some_and(|(key, epoch)| self.epochs.get(key) == Some(epoch))
    }

    /// Forgets the read `job`, whose result the loop has taken.
    pub(super) fn consume(&mut self, job: JobId) {
        self.started.remove(&job);
    }

    /// Everything not yet reaped, for a shutdown to cancel: the waiting jobs are dropped, never started.
    pub(super) fn shut(&mut self) -> Step<T> {
        let mut step = Step::default();
        step.cancel.extend(self.action);
        step.cancel.extend(self.flying.iter().map(|f| f.job));
        step.dropped.extend(self.waiting.drain(..).map(|w| w.job));
        step
    }

    /// Starts waiting chunks in order while a read slot is free; a chunk whose key is busy, or follows a chunk of
    /// its key that is, waits without holding back the others.
    fn admit(&mut self, step: &mut Step<T>) {
        let mut blocked: Vec<ReadKey> = Vec::new();
        let mut at = 0;
        while at < self.waiting.len() && self.flying.len() < READ_SLOTS {
            let key = self.waiting[at].key;
            if blocked.contains(&key) || self.flying.iter().any(|flying| flying.key == key) {
                blocked.push(key);
                at += 1;
                continue;
            }
            let Some(waiting) = self.waiting.remove(at) else {
                break;
            };
            self.flying.push(Flying {
                job: waiting.job,
                key,
            });
            self.started.insert(waiting.job, (key, waiting.epoch));
            step.start.push((waiting.job, waiting.payload));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(observer: u64) -> ReadKey {
        ReadKey {
            screen: 1,
            owner: 1,
            observer,
        }
    }

    fn started(step: &Step<&'static str>) -> Vec<&'static str> {
        step.start.iter().map(|(_, payload)| *payload).collect()
    }

    fn submit(
        policy: &mut Policy<&'static str>,
        key: ReadKey,
        payload: &'static str,
    ) -> (JobId, Step<&'static str>) {
        let job = policy.reserve();
        (job, policy.replace_series(key, job, payload))
    }

    #[test]
    fn reads_share_the_slots_but_the_last_and_an_action_still_starts() {
        let mut policy = Policy::new();
        for observer in 1..=READ_SLOTS as u64 {
            let (_, step) = submit(&mut policy, key(observer), "read");
            assert_eq!(started(&step), ["read"]);
        }
        let (_, step) = submit(&mut policy, key(9), "waits");
        assert!(step.start.is_empty(), "the read slots are saturated");
        let action = policy.reserve();
        assert!(policy.take_action(action), "the held slot is free");
        assert!(!policy.take_action(policy.next), "one action at a time");
        assert!(policy.current(action));
        assert!(policy.release(action).start.is_empty());
        assert!(policy.take_action(policy.next));
    }

    #[test]
    fn a_waiting_chunk_starts_in_order_as_slots_are_released() {
        let mut policy = Policy::new();
        let jobs: Vec<JobId> = (1..=READ_SLOTS as u64)
            .map(|observer| submit(&mut policy, key(observer), "run").0)
            .collect();
        submit(&mut policy, key(10), "first");
        submit(&mut policy, key(11), "second");
        assert_eq!(started(&policy.release(jobs[1])), ["first"]);
        assert_eq!(started(&policy.release(jobs[0])), ["second"]);
    }

    #[test]
    fn a_continuation_waits_behind_its_series_and_never_cancels_it() {
        let mut policy = Policy::new();
        let (running, _) = submit(&mut policy, key(1), "chunk one");
        let next = policy.reserve();
        let step = policy.continue_series(key(1), next, "chunk two");
        assert!(step.cancel.is_empty() && step.dropped.is_empty());
        assert!(step.start.is_empty(), "one chunk per key is in flight");
        assert!(policy.current(running), "the series still stands");
        let step = policy.release(running);
        assert_eq!(started(&step), ["chunk two"]);
    }

    #[test]
    fn a_continuation_queues_at_the_back_of_the_fifo() {
        let mut policy = Policy::new();
        let jobs: Vec<JobId> = (1..=READ_SLOTS as u64)
            .map(|observer| submit(&mut policy, key(observer), "run").0)
            .collect();
        let other = policy.reserve();
        policy.continue_series(key(1), other, "continuation");
        submit(&mut policy, key(10), "later");
        assert_eq!(started(&policy.release(jobs[1])), ["later"]);
        assert_eq!(started(&policy.release(jobs[0])), ["continuation"]);
    }

    #[test]
    fn a_newer_series_replaces_only_its_own_keys_work() {
        let mut policy = Policy::new();
        let (mine, _) = submit(&mut policy, key(1), "mine");
        let (theirs, _) = submit(&mut policy, key(2), "theirs");
        let (pending, _) = {
            let job = policy.reserve();
            (job, policy.continue_series(key(1), job, "my pending"))
        };
        let (_, step) = submit(&mut policy, key(1), "mine, newer");
        assert_eq!(step.cancel, [mine], "only its own in-flight chunk");
        assert_eq!(step.dropped, [pending], "only its own pending chunk");
        assert!(
            step.start.is_empty(),
            "it waits for the cancelled chunk to be reaped"
        );
        assert!(
            !policy.current(mine),
            "the replaced chunk is no longer current"
        );
        assert!(policy.current(theirs));
        assert_eq!(started(&policy.release(mine)), ["mine, newer"]);
        assert!(policy.current(theirs));
    }

    #[test]
    fn a_revoke_cancels_and_drops_only_its_own_keys_work() {
        let mut policy = Policy::new();
        let (mine, _) = submit(&mut policy, key(1), "mine");
        let (theirs, _) = submit(&mut policy, key(2), "theirs");
        let pending = policy.reserve();
        policy.continue_series(key(1), pending, "my pending");
        let their_pending = policy.reserve();
        policy.continue_series(key(2), their_pending, "their pending");

        let step = policy.revoke(key(1));

        assert_eq!(step.cancel, [mine]);
        assert_eq!(step.dropped, [pending]);
        assert!(step.start.is_empty());
        assert!(!policy.current(mine));
        assert!(policy.current(theirs));
        assert!(policy.release(mine).start.is_empty(), "nothing replaced it");
        assert_eq!(started(&policy.release(theirs)), ["their pending"]);
    }

    #[test]
    fn a_released_read_stays_current_until_consumed_unless_revoked() {
        let mut policy = Policy::new();
        let (kept, _) = submit(&mut policy, key(1), "kept");
        let (revoked, _) = submit(&mut policy, key(2), "revoked");
        policy.release(kept);
        policy.release(revoked);
        policy.revoke(key(2));
        assert!(policy.current(kept));
        assert!(!policy.current(revoked));
        policy.consume(kept);
        assert!(!policy.current(kept));
    }

    #[test]
    fn a_busy_key_does_not_hold_back_another_key() {
        let mut policy = Policy::new();
        let (first, _) = submit(&mut policy, key(1), "one");
        let job = policy.reserve();
        policy.continue_series(key(1), job, "one again");
        let (_, step) = submit(&mut policy, key(2), "two");
        assert_eq!(started(&step), ["two"]);
        assert_eq!(started(&policy.release(first)), ["one again"]);
    }

    #[test]
    fn a_shutdown_cancels_what_runs_and_drops_what_waits() {
        let mut policy = Policy::new();
        let action = policy.reserve();
        policy.take_action(action);
        let jobs: Vec<JobId> = (1..=READ_SLOTS as u64)
            .map(|observer| submit(&mut policy, key(observer), "run").0)
            .collect();
        let (waiting, _) = submit(&mut policy, key(10), "waits");
        let step = policy.shut();
        assert_eq!(step.dropped, [waiting]);
        for job in jobs.iter().chain([&action]) {
            assert!(step.cancel.contains(job));
        }
    }
}
