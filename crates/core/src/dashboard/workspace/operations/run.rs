use super::{Operation, Report};
use crate::bootstrap::InitEvent;
use crate::dashboard::history::Cause;
use crate::dashboard::programs::NonInteractive;
use crate::dashboard::work::MutatingPorts;
use crate::diagnostics::Diagnostics;
use crate::env_create;
use crate::merge::{self, MergeEvent, MergeMode, MergeResult, PinnedScope};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::refresh::{self, Fallback, FetchEvent, Label, PullEvent, Scope, SyncResult};
use crate::targets;

pub(super) fn execute(
    operation: Operation,
    worker: &MutatingPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
) -> Report {
    let read = worker.read;
    let ports = Ports {
        files: read.files,
        writer: worker.writer,
        programs: &NonInteractive(read.programs),
        tracer: read.tracer,
    };
    let mut report = Report {
        operation,
        success: false,
        processed: 0,
        missing: 0,
        failures: Vec::new(),
    };
    let end = match operation {
        Operation::Fetch => refresh::fetch(
            &ports,
            read.env,
            diagnostics,
            read.start,
            &[],
            Scope::All,
            &mut |event, _| {
                match event {
                    FetchEvent::TargetsMissing {
                        worktrees,
                        standalones,
                    } => report.missing_targets(worktrees, standalones),
                    FetchEvent::Fetched { repo, result, .. } => {
                        report.processed += 1;
                        match result {
                            Err(error) => report.issue(Some(repo), Cause::Repo(error.clone())),
                            Ok(sync) => {
                                if let Some(warning) = &sync.warning {
                                    report.issue(Some(repo), Cause::Other(warning.clone()));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .map_err(|error| error.to_string()),
        Operation::Init => env_create::init_all(
            &ports,
            read.env,
            worker.homes,
            diagnostics,
            read.start,
            &mut |event, _| {
                match event {
                    InitEvent::TargetCompleted { target, success } => {
                        report.processed += 1;
                        if !success {
                            report.issue(None, Cause::Other(format!("{target} failed")));
                        }
                    }
                    InitEvent::RepoError { repo, error } => {
                        report.issue(Some(repo), Cause::Other(error.clone()));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .map_err(|error| error.to_string()),
        Operation::Pull => refresh::pull(
            &ports,
            read.env,
            diagnostics,
            read.start,
            &[],
            Scope::All,
            Fallback::None,
            false,
            &mut |event, _| {
                report.pull(event);
                Ok(())
            },
        )
        .map_err(|error| error.to_string()),
        Operation::Merge => targets::parse("*/*")
            .map_err(|error| error.to_string())
            .and_then(|pattern| {
                merge::merge(
                    &ports,
                    diagnostics,
                    read.start,
                    "{main}",
                    &[pattern],
                    Scope::All,
                    MergeMode::FfOnly,
                    false,
                    PinnedScope::Include,
                    &mut |event, _| {
                        report.merge(event);
                        Ok(())
                    },
                )
                .map_err(|error| error.to_string())
            }),
    };
    match end {
        Ok(RunEnd::Completed { success }) => report.success = success,
        Ok(RunEnd::Stopped(_)) => report.issue(None, Cause::Other("Operation stopped".into())),
        Err(message) => report.issue(None, Cause::Other(message)),
    }
    if !report.success && report.failures.is_empty() {
        report.issue(None, Cause::Other(format!("{} failed", operation.label())));
    }
    report
}

impl Report {
    fn missing_targets(
        &mut self,
        worktrees: &[(targets::Selected, targets::Missing)],
        standalones: &[(String, targets::Missing)],
    ) {
        self.missing += worktrees.len() + standalones.len();
        let worktrees = worktrees
            .iter()
            .map(|(target, reason)| (format!("{}/{}", target.env, target.repo), reason));
        let standalones = standalones
            .iter()
            .map(|(name, reason)| (format!("standalone/{name}"), reason));
        for (target, reason) in worktrees.chain(standalones) {
            let message = match reason {
                targets::Missing::Absent => "Target is absent",
                targets::Missing::NotARepository => "Target is not a repository",
            };
            self.issue(Some(&target), Cause::Other(message.into()));
        }
    }

    fn merge(&mut self, event: &MergeEvent) {
        match event {
            MergeEvent::TargetsMissing {
                worktrees,
                standalones,
            } => self.missing_targets(worktrees, standalones),
            MergeEvent::Merged {
                scope,
                repo,
                result,
                ahead,
                behind,
            } => {
                self.processed += 1;
                let cause = match result {
                    MergeResult::FastForwarded
                    | MergeResult::UpToDate
                    | MergeResult::Merged
                    | MergeResult::HeldPin { .. }
                    | MergeResult::SkippedPinned => return,
                    MergeResult::Diverged => Cause::Other(format!("diverged: +{ahead}/-{behind}")),
                    MergeResult::MissingRef => Cause::Other("source ref not found".into()),
                    MergeResult::DirtyBlocked => Cause::Other("local changes blocked merge".into()),
                    MergeResult::AutostashFailed { error, .. }
                    | MergeResult::AbortFailed { error }
                    | MergeResult::Error(error) => Cause::Repo(error.clone()),
                };
                self.issue(Some(&format!("{scope}/{repo}")), cause);
            }
            MergeEvent::Started { .. } | MergeEvent::Completed { .. } => {}
        }
    }

    fn pull(&mut self, event: &PullEvent) {
        match event {
            PullEvent::TargetsMissing {
                worktrees,
                standalones,
            } => self.missing_targets(worktrees, standalones),
            PullEvent::RefreshFailed { repo, error, .. } => {
                self.issue(Some(repo), Cause::Repo(error.clone()));
            }
            PullEvent::SourceWarning { repo, warning } => {
                self.issue(Some(repo), Cause::Other(warning.clone()));
            }
            PullEvent::Synced(sync) => {
                self.processed += 1;
                match sync.result {
                    SyncResult::UpToDate
                    | SyncResult::FastForwarded
                    | SyncResult::Merged
                    | SyncResult::Rebased => return,
                    SyncResult::NoUpstream if sync.label == Label::Project => return,
                    SyncResult::Pin(pin) if !pin.failed() => return,
                    _ => {}
                }
                let reason = sync.result.wire_name().replace('_', " ");
                self.issue(
                    Some(&sync.repo),
                    Cause::Other(format!("{}: {reason}", sync.scope)),
                );
            }
            _ => {}
        }
    }
}
