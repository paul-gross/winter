//! The observer lifecycle of one screen instance: what each enabled observer said of each subject of the snapshot
//! the screen accepted, and which batch of its run is next.
//!
//! The lifecycle here is pure data: it starts nothing and draws nothing. [`series`] drives it through the scheduler,
//! and [`chunk`] is the read worker that runs an observer's program for one batch. Each observer has one run at a time, numbered by a
//! generation; a result of another generation changes nothing. A result is kept by the logical identity of its
//! subject, so it survives whatever moves the subject on screen and is dropped once the subject reads differently.

use std::collections::VecDeque;
use std::sync::Arc;

use super::history::{Cause, Failure};
use super::observation::{self, Batch, BatchError, ItemOutcome, Span, Subject, Target};
use super::plugin_manifest::Scope;
use super::plugins::{PluginRegistry, RestartReason};
use super::programs::{exchange_reason, restart_reason};
use super::selection::{self, Snapshot};
use super::text::safe;
use super::work::ReadKey;

pub(super) mod chunk;
mod presentation;
mod series;
pub(crate) use presentation::Permission;

#[cfg(test)]
mod tests;

/// What an observer has said of one subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Not yet answered. `prior` holds what an unchanged subject showed before, and never its target.
    Waiting { prior: Option<Vec<Span>> },
    Spans {
        spans: Vec<Span>,
        target: Option<Target>,
    },
    /// Nothing to show, and nothing wrong.
    Empty,
    /// The observation failed, or its subject is too large to send. Holds the reason the observer gave, if it
    /// gave one.
    Failed(Option<String>),
    /// The subject could not be read, so it was not asked about.
    Unavailable,
}

impl State {
    fn wait(&mut self) {
        let prior = match std::mem::replace(self, Self::Waiting { prior: None }) {
            Self::Spans { spans, .. } => Some(spans),
            Self::Waiting { prior } => prior,
            Self::Empty | Self::Failed(_) | Self::Unavailable => None,
        };
        *self = Self::Waiting { prior };
    }
}

/// One batch to queue: the run it belongs to and what its worker needs.
pub(crate) struct Chunk {
    pub key: ReadKey,
    pub generation: u64,
    registry: Arc<PluginRegistry>,
    batch: Batch,
}

/// Why a whole batch yielded nothing, in words without a path, name, argument, request or output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ChunkError {
    /// The plugin directory is no longer where it was registered.
    #[error("{}", restart_reason(*.0))]
    Restart(RestartReason),
    #[error("{}", batch_reason(*.0))]
    Batch(BatchError),
}

fn batch_reason(error: BatchError) -> String {
    match error {
        BatchError::Failed(outcome) => exchange_reason(outcome),
        BatchError::InvalidReply => error.to_string(),
    }
}

/// What a chunk's worker answers.
pub(crate) struct Observed {
    key: ReadKey,
    generation: u64,
    /// What the batch asked about.
    subjects: Vec<Subject>,
    result: Result<Vec<(Subject, ItemOutcome)>, ChunkError>,
}

/// What a current chunk's result leaves to do.
pub(crate) struct Applied {
    /// The run's next batch.
    pub next: Option<Chunk>,
    /// The record of a batch that failed as a whole.
    pub failure: Option<Failure>,
}

/// The part of a snapshot a subject, or a refusal to name one, is drawn at.
#[derive(Debug)]
struct Place {
    scope: Scope,
    environment: String,
    /// `None` for a header, and for every worktree of an environment that could not be listed.
    repository: Option<String>,
}

impl Place {
    fn of(subject: &Subject) -> Self {
        match subject {
            Subject::Environment(environment) => Self {
                scope: Scope::Environment,
                environment: environment.name.clone(),
                repository: None,
            },
            Subject::Worktree {
                environment,
                repository,
                ..
            } => Self {
                scope: Scope::Worktree,
                environment: environment.clone(),
                repository: Some(repository.repository.name.clone()),
            },
        }
    }
}

struct Entry {
    place: Place,
    /// `None` when the snapshot could not name the subject.
    subject: Option<Subject>,
    state: State,
    shown: presentation::Shown,
}

/// One observer's run over the accepted snapshot.
struct Run {
    key: ReadKey,
    owner: String,
    observer: String,
    scopes: Vec<Scope>,
    generation: u64,
    /// The batches not yet queued.
    remaining: VecDeque<Batch>,
    entries: Vec<Entry>,
}

impl Run {
    fn end(&mut self) {
        self.generation += 1;
        self.remaining.clear();
        for entry in &mut self.entries {
            entry.shown.clear();
            entry.state.wait();
        }
    }

    fn next(&mut self, registry: &Arc<PluginRegistry>) -> Option<Chunk> {
        self.remaining.pop_front().map(|batch| Chunk {
            key: self.key,
            generation: self.generation,
            registry: Arc::clone(registry),
            batch,
        })
    }

    fn set(&mut self, subject: &Subject, state: State) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.subject.as_ref() == Some(subject))
        {
            entry.shown.clear();
            entry.state = state;
        }
    }
}

/// Every enabled observer of one screen instance, ordered by owner id and then observer id.
pub(crate) struct Observers {
    registry: Arc<PluginRegistry>,
    runs: Vec<Run>,
    frame: presentation::Presentation,
}

impl Observers {
    pub(crate) fn new(screen: u64, registry: &PluginRegistry) -> Self {
        let mut runs = Vec::new();
        for (owner, source) in registry.sources().iter().enumerate() {
            let Some(id) = source.id.as_ref().filter(|_| source.is_enabled()) else {
                continue;
            };
            for (observer, observation) in source.observations.iter().enumerate() {
                runs.push(Run {
                    key: ReadKey {
                        screen,
                        owner: owner as u64,
                        observer: observer as u64,
                    },
                    owner: id.clone(),
                    observer: observation.id.clone(),
                    scopes: observation.scopes.clone(),
                    generation: 0,
                    remaining: VecDeque::new(),
                    entries: Vec::new(),
                });
            }
        }
        runs.sort_by(|a, b| (&a.owner, &a.observer).cmp(&(&b.owner, &b.observer)));
        Self {
            registry: Arc::new(registry.clone()),
            runs,
            frame: Default::default(),
        }
    }

    /// Ends every run: each observation waits and holds no target. Answers the series to revoke.
    pub(crate) fn revoke(&mut self) -> Vec<ReadKey> {
        self.runs.iter_mut().for_each(Run::end);
        self.runs.iter().map(|run| run.key).collect()
    }

    /// Makes the observations exactly those of the subjects of `snapshot`, an unchanged subject keeping what it
    /// showed. With `observe`, starts each run anew and answers its first batch.
    pub(crate) fn accept(&mut self, snapshot: &Snapshot<'_>, observe: bool) -> Vec<Chunk> {
        let workspace = selection::workspace_info(snapshot.workspace);
        let mut first = Vec::new();
        for run in &mut self.runs {
            run.end();
            let subjects = observation::subjects(snapshot, &run.scopes);
            let mut before = std::mem::take(&mut run.entries);
            let plan = workspace.as_ref().ok().map(|workspace| {
                observation::plan(
                    &run.owner,
                    &run.observer,
                    workspace,
                    subjects.present.clone(),
                )
            });
            for subject in subjects.present {
                let state = match &plan {
                    None => State::Unavailable,
                    Some(plan) if plan.oversized.contains(&subject) => State::Failed(None),
                    Some(_) => before
                        .iter()
                        .position(|entry| entry.subject.as_ref() == Some(&subject))
                        .map_or(State::Waiting { prior: None }, |at| {
                            before.swap_remove(at).state
                        }),
                };
                run.entries.push(Entry {
                    shown: Default::default(),
                    place: Place::of(&subject),
                    subject: Some(subject),
                    state,
                });
            }
            run.entries
                .extend(subjects.unavailable.into_iter().map(|refused| Entry {
                    shown: Default::default(),
                    place: Place {
                        scope: refused.scope,
                        environment: refused.environment,
                        repository: refused.repository,
                    },
                    subject: None,
                    state: State::Unavailable,
                }));
            if let Some(plan) = plan.filter(|_| observe) {
                run.remaining = plan.batches.into();
                first.extend(run.next(&self.registry));
            }
        }
        first
    }

    /// Applies a chunk's result to its own run and subjects, or answers `None`, changing nothing, when that run has
    /// ended.
    pub(crate) fn complete(&mut self, observed: Observed) -> Option<Applied> {
        let run = self
            .runs
            .iter_mut()
            .find(|run| run.key == observed.key && run.generation == observed.generation)?;
        let failure = match observed.result {
            Ok(outcomes) => {
                for (subject, outcome) in outcomes {
                    let state = match outcome {
                        ItemOutcome::Spans { spans, target } => State::Spans { spans, target },
                        ItemOutcome::Empty => State::Empty,
                        ItemOutcome::Reported(reason) => {
                            State::Failed(Some(reason).filter(|reason| !reason.is_empty()))
                        }
                        ItemOutcome::Missing | ItemOutcome::Duplicate | ItemOutcome::Malformed => {
                            State::Failed(None)
                        }
                    };
                    run.set(&subject, state);
                }
                None
            }
            Err(error) => {
                for subject in &observed.subjects {
                    run.set(subject, State::Failed(None));
                }
                Some(Failure {
                    location: format!(
                        "Plugin {}: observer {}",
                        safe(&run.owner),
                        safe(&run.observer)
                    ),
                    repository: None,
                    cause: Cause::Other(error.to_string()),
                    title: "plugin error",
                })
            }
        };
        Some(Applied {
            next: run.next(&self.registry),
            failure,
        })
    }

    /// Whether some enabled plugin declares an observer.
    pub(crate) fn declared(&self) -> bool {
        !self.runs.is_empty()
    }

    /// What each observer says at a place of the snapshot, as (owner id, state) in drawing order: the header of
    /// `environment` without a repository, otherwise the worktree of `repository` in it. An observer with no
    /// subject there is left out.
    #[cfg(test)]
    pub(crate) fn marks<'a>(
        &'a self,
        environment: &'a str,
        repository: Option<&'a str>,
    ) -> impl Iterator<Item = (&'a str, &'a State)> {
        self.at(environment, repository)
            .map(|(_, owner, entry)| (owner, &entry.state))
    }

    fn at<'a>(
        &'a self,
        environment: &'a str,
        repository: Option<&'a str>,
    ) -> impl Iterator<Item = ((usize, usize), &'a str, &'a Entry)> {
        let scope = match repository {
            Some(_) => Scope::Worktree,
            None => Scope::Environment,
        };
        self.runs.iter().enumerate().filter_map(move |(r, run)| {
            run.entries
                .iter()
                .enumerate()
                .find(|(_, entry)| {
                    let place = &entry.place;
                    place.scope == scope
                        && place.environment == environment
                        && (place.repository.is_none() || place.repository.as_deref() == repository)
                })
                .map(move |(e, entry)| ((r, e), run.owner.as_str(), entry))
        })
    }
}
