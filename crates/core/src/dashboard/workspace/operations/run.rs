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
use crate::refresh::{self, Fallback, FetchEvent, PullEvent, Scope, SyncDetail, SyncResult};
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
        blocked: 0,
        errors: 0,
        exceptions: Vec::new(),
        failures: Vec::new(),
    };
    let mut init_target = None;
    let end = match operation {
        Operation::Fetch => refresh::fetch(
            &ports,
            read.env,
            diagnostics,
            read.start,
            &[],
            Scope::All,
            &mut |event, _| {
                report.fetch(event);
                Ok(())
            },
        )
        .map_err(|error| error.to_string()),
        Operation::Setup => env_create::init_all(
            &ports,
            read.env,
            worker.homes,
            diagnostics,
            read.start,
            &mut |event, _| {
                report.init(event, &mut init_target);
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
        Ok(RunEnd::Completed { success }) => {
            report.completed(success);
        }
        Ok(RunEnd::Stopped(_)) => {
            report.exception("Operation", "stopped", true);
            report.issue(None, Cause::Other("Operation stopped".into()));
        }
        Err(message) => {
            report.exception("Operation", "failed", true);
            report.issue(None, Cause::Other(message));
        }
    }
    if !report.success && report.failures.is_empty() {
        report.exception("Operation", "failed", true);
        report.issue(None, Cause::Other(format!("{} failed", operation.label())));
    }
    report
}

impl Report {
    fn completed(&mut self, success: bool) {
        self.success = if matches!(self.operation, Operation::Setup) {
            success
        } else {
            self.errors == 0 && (success || self.blocked > 0)
        };
    }

    fn fetch(&mut self, event: &FetchEvent) {
        match event {
            FetchEvent::TargetsMissing {
                worktrees,
                standalones,
            } => self.missing_targets(worktrees, standalones),
            FetchEvent::Fetched {
                scope,
                repo,
                result,
            } => {
                let target = format!("{}/{repo}", scope.name());
                self.processed += 1;
                match result {
                    Err(error) => {
                        self.exception(&target, "source refresh failed", true);
                        self.issue(Some(&target), Cause::Repo(error.clone()));
                    }
                    Ok(sync) => {
                        if let Some(warning) = &sync.warning {
                            self.exception(&target, &short_reason(warning), false);
                            self.issue(Some(&target), Cause::Other(warning.clone()));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn init(&mut self, event: &InitEvent, active: &mut Option<(String, bool)>) {
        match event {
            InitEvent::TargetStarted { target } => *active = Some((target.clone(), false)),
            InitEvent::RepoError { repo, error } => {
                let target = if let Some((target, detailed)) = active {
                    *detailed = true;
                    format!("{}/{repo}", target.trim_end_matches('/'))
                } else {
                    repo.clone()
                };
                self.exception(&target, &short_reason(error), true);
                self.issue(Some(&target), Cause::Other(error.clone()));
            }
            InitEvent::TargetError { target, error } => {
                if let Some((_, detailed)) = active {
                    *detailed = true;
                }
                self.exception(target, &short_reason(error), true);
                self.issue(Some(target), Cause::Other(error.clone()));
            }
            InitEvent::TargetCompleted { target, success } => {
                self.processed += 1;
                if !success {
                    if !active
                        .as_ref()
                        .is_some_and(|(name, detailed)| name == target && *detailed)
                    {
                        self.exception(target, "initialization failed", true);
                    }
                    self.issue(None, Cause::Other(format!("{target} failed")));
                }
                *active = None;
            }
            _ => {}
        }
    }

    fn missing_targets(
        &mut self,
        worktrees: &[(targets::Selected, targets::Missing)],
        standalones: &[(String, targets::Missing)],
    ) {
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
            self.exception(&target, message, false);
            self.issue(Some(&target), Cause::Other(message.into()));
        }
    }

    pub(super) fn merge(&mut self, event: &MergeEvent) {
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
                let (reason, cause, error) = match result {
                    MergeResult::FastForwarded
                    | MergeResult::UpToDate
                    | MergeResult::Merged
                    | MergeResult::HeldPin { .. }
                    | MergeResult::SkippedPinned => return,
                    MergeResult::Diverged => {
                        let reason = format!("diverged: +{ahead}/-{behind}");
                        (reason.clone(), Cause::Other(reason), false)
                    }
                    MergeResult::MissingRef | MergeResult::DirtyBlocked => {
                        let reason = if matches!(result, MergeResult::MissingRef) {
                            "source ref not found"
                        } else {
                            "local changes blocked merge"
                        };
                        (reason.into(), Cause::Other(reason.into()), false)
                    }
                    MergeResult::AutostashFailed { error, .. }
                    | MergeResult::AbortFailed { error }
                    | MergeResult::Error(error) => {
                        ("merge failed".into(), Cause::Repo(error.clone()), true)
                    }
                };
                let target = format!("{scope}/{repo}");
                self.exception(&target, &reason, error);
                self.issue(Some(&target), cause);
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
            PullEvent::RefreshFailed { scope, repo, error } => {
                let target = format!("{}/{repo}", scope.name());
                self.exception(&target, "source refresh failed", true);
                self.issue(Some(&target), Cause::Repo(error.clone()));
            }
            PullEvent::SourceWarning { repo, warning } => {
                let target = format!("projects/{repo}");
                self.exception(&target, &short_reason(warning), false);
                self.issue(Some(&target), Cause::Other(warning.clone()));
            }
            PullEvent::Synced(sync) => {
                self.processed += 1;
                if let Some(detail) = &sync.detail {
                    let target = format!("{}/{}", sync.scope, sync.repo);
                    let (reason, cause, error) = match detail {
                        SyncDetail::Repo(error) => (
                            short_reason(&error.to_string()),
                            Cause::Repo(error.clone()),
                            true,
                        ),
                        SyncDetail::Other(message) => {
                            (short_reason(message), Cause::Other(message.clone()), true)
                        }
                        SyncDetail::DirtyPin => (
                            short_reason(&sync.pin_ref),
                            Cause::Other(sync.pin_ref.clone()),
                            false,
                        ),
                    };
                    self.exception(&target, &reason, error);
                    self.issue(Some(&target), cause);
                    return;
                }
                match sync.result {
                    SyncResult::UpToDate
                    | SyncResult::FastForwarded
                    | SyncResult::Merged
                    | SyncResult::Rebased => return,
                    SyncResult::Pin(pin) if !pin.failed() => return,
                    _ => {}
                }
                let reason = if sync.result == SyncResult::Diverged {
                    format!("diverged: +{}/-{}", sync.ahead, sync.behind)
                } else if matches!(sync.result, SyncResult::Pin(_)) {
                    format!(
                        "{}: {}",
                        sync.result.wire_name().replace('_', " "),
                        sync.pin_ref
                    )
                } else {
                    sync.result.wire_name().replace('_', " ")
                };
                let error = matches!(
                    sync.result,
                    SyncResult::AutostashFailed(_)
                        | SyncResult::AbortFailed
                        | SyncResult::Error
                        | SyncResult::Pin(_)
                );
                let target = format!("{}/{}", sync.scope, sync.repo);
                self.exception(&target, &reason, error);
                self.issue(
                    Some(&target),
                    Cause::Other(format!("{}: {reason}", sync.scope)),
                );
            }
            _ => {}
        }
    }
}

fn short_reason(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default();
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::{Label, SourceSync};

    fn report() -> Report {
        Report {
            operation: Operation::Setup,
            success: true,
            processed: 0,
            blocked: 0,
            errors: 0,
            exceptions: vec![],
            failures: vec![],
        }
    }

    #[test]
    fn init_scopes_details_and_uses_target_fallback_only_when_needed() {
        let mut r = report();
        let mut active = None;
        r.init(
            &InitEvent::TargetStarted {
                target: "alpha".into(),
            },
            &mut active,
        );
        r.init(
            &InitEvent::RepoError {
                repo: "api".into(),
                error: "checkout failed\nfull detail".into(),
            },
            &mut active,
        );
        r.init(
            &InitEvent::TargetCompleted {
                target: "alpha".into(),
                success: false,
            },
            &mut active,
        );
        r.init(
            &InitEvent::TargetStarted {
                target: "beta".into(),
            },
            &mut active,
        );
        r.init(
            &InitEvent::TargetCompleted {
                target: "beta".into(),
                success: false,
            },
            &mut active,
        );
        assert_eq!(
            r.exceptions
                .iter()
                .map(|(_, row)| row.as_str())
                .collect::<Vec<_>>(),
            ["alpha/api: checkout failed", "beta: initialization failed"]
        );
        assert_eq!(r.failures.len(), 3);
        assert_eq!(r.errors, 2);
        r.completed(false);
        assert!(!r.success);
    }

    #[test]
    fn successful_init_keeps_repository_diagnostics_as_warnings() {
        let mut r = report();
        let mut active = None;
        for target in ["projects/", "standalone/"] {
            r.init(
                &InitEvent::TargetStarted {
                    target: target.into(),
                },
                &mut active,
            );
            r.init(
                &InitEvent::RepoError {
                    repo: "api".into(),
                    error: "finalization warning".into(),
                },
                &mut active,
            );
            r.init(
                &InitEvent::TargetCompleted {
                    target: target.into(),
                    success: true,
                },
                &mut active,
            );
        }
        r.completed(true);
        assert!(r.success);
        assert_eq!(
            r.exceptions
                .iter()
                .map(|(_, row)| row.as_str())
                .collect::<Vec<_>>(),
            [
                "projects/api: finalization warning",
                "standalone/api: finalization warning"
            ]
        );
        assert!(r.summary().1.starts_with("Completed with warnings"));
        assert_eq!(r.failures.len(), 2);
        assert_eq!(r.failures[0].repository.as_deref(), Some("projects/api"));
        assert_eq!(r.failures[1].repository.as_deref(), Some("standalone/api"));
    }

    #[test]
    fn init_distinguishes_target_failure_from_same_named_repo() {
        let mut r = report();
        let mut active = None;
        r.init(
            &InitEvent::TargetStarted {
                target: "alpha".into(),
            },
            &mut active,
        );
        r.init(
            &InitEvent::TargetError {
                target: "alpha".into(),
                error: "directory failed".into(),
            },
            &mut active,
        );
        r.init(
            &InitEvent::RepoError {
                repo: "alpha".into(),
                error: "checkout failed".into(),
            },
            &mut active,
        );
        assert_eq!(r.exceptions[0].1, "alpha: directory failed");
        assert_eq!(r.exceptions[1].1, "alpha/alpha: checkout failed");
        assert_eq!(r.failures[0].repository.as_deref(), Some("alpha"));
        assert_eq!(r.failures[1].repository.as_deref(), Some("alpha/alpha"));
    }

    #[test]
    fn source_warnings_show_the_reason_for_fetch_and_pull() {
        let mut r = report();
        r.fetch(&FetchEvent::Fetched {
            scope: Label::Project,
            repo: "api".into(),
            result: Ok(SourceSync {
                commits: 0,
                warning: Some("on branch feature, not main".into()),
            }),
        });
        r.pull(&PullEvent::SourceWarning {
            repo: "api".into(),
            warning: "on branch feature, not main".into(),
        });
        assert!(
            r.exceptions
                .iter()
                .all(|(_, row)| row.contains("on branch feature, not main"))
        );
        assert_eq!(r.exceptions.len(), 2);
        assert_eq!(r.failures[1].repository.as_deref(), Some("projects/api"));
    }

    #[test]
    fn long_reason_is_bounded_without_losing_diagnostics() {
        let text = format!("{}\nsecond line", "x".repeat(150));
        assert_eq!(short_reason(&text), format!("{}…", "x".repeat(120)));
    }

    #[test]
    fn pull_dirty_pin_is_a_warning_with_its_reason() {
        let mut r = report();
        r.operation = Operation::Pull;
        r.pull(&PullEvent::Synced(crate::refresh::Synced {
            label: Label::Standalone,
            scope: "standalone".into(),
            repo: "lib".into(),
            result: SyncResult::Pin(crate::pins::outcome::PinResult::PinError),
            upstream: None,
            commits: 0,
            ahead: 0,
            behind: 0,
            pin_ref: "branch pin 'lib' has uncommitted changes".into(),
            detail: Some(SyncDetail::DirtyPin),
        }));
        r.completed(false);
        assert!(r.success);
        assert_eq!(r.blocked, 1);
        assert_eq!(r.errors, 0);
        assert!(r.exceptions[0].1.contains("uncommitted changes"));
        assert!(
            matches!(&r.failures[0].cause, Cause::Other(reason) if reason.contains("uncommitted changes"))
        );
    }

    #[test]
    fn pull_git_failure_reaches_diagnostics_with_call_details() {
        use crate::termination::{GitOperation, RepoError, RepoMessage};
        let error = Box::new(RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::Fetch,
                repo: "api".into(),
            },
            program: Some("git".into()),
            subcommand: Some("merge".into()),
            args: vec!["--ff-only".into()],
            cwd: None,
            exit: Some(128),
            stderr: Some("index.lock exists".into()),
        });
        let mut r = report();
        r.pull(&PullEvent::Synced(crate::refresh::Synced {
            label: Label::Project,
            scope: "alpha".into(),
            repo: "api".into(),
            result: SyncResult::Error,
            upstream: None,
            commits: 0,
            ahead: 0,
            behind: 0,
            pin_ref: String::new(),
            detail: Some(SyncDetail::Repo(error.clone())),
        }));
        assert_eq!(r.errors, 1);
        assert!(matches!(&r.failures[0].cause, Cause::Repo(actual) if actual == &error));
        assert_eq!(r.failures[0].repository.as_deref(), Some("alpha/api"));
    }

    #[test]
    fn pull_same_repo_in_different_scopes_has_distinct_sources() {
        let mut r = report();
        for scope in ["alpha", "beta"] {
            r.pull(&PullEvent::Synced(crate::refresh::Synced {
                label: Label::Project,
                scope: scope.into(),
                repo: "api".into(),
                result: SyncResult::Error,
                upstream: None,
                commits: 0,
                ahead: 0,
                behind: 0,
                pin_ref: String::new(),
                detail: Some(SyncDetail::Other("failed".into())),
            }));
        }
        assert_eq!(r.failures[0].repository.as_deref(), Some("alpha/api"));
        assert_eq!(r.failures[1].repository.as_deref(), Some("beta/api"));
    }
}
