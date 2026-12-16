//! Observation messages: the subjects of an accepted snapshot, the bounded requests that ask an observer about
//! them, and what its reply says of each.
//!
//! Nothing here starts a program or draws. A subject is the logical identity of what it names, so the host alone
//! maps a request's opaque ref back to it, and a reply supplies only presentation: it names no owner, observer,
//! subject, or native status. A target and a command are private and never rendered. Plugin text is sanitized
//! into one line as it is decoded.

use std::collections::HashMap;
use std::fmt;

use ratatui_core::text::Span as Measure;
use serde_json::{Map, Value, json};

use super::collect::{Environment as EnvironmentRead, Read};
use super::plugin_manifest::Scope;
use super::programs::BACKGROUND;
use super::selection::{
    self, EnvironmentInfo, Refusal, Snapshot, WorkspaceInfo, Worktree, environment_json,
    workspace_json, worktree_json,
};
use super::text::safe;
use crate::config_model::Workspace as Loaded;
use crate::programs::{Exchanged, Outcome};

#[cfg(test)]
mod tests;

/// What one item of a request asks about. Two equal subjects read the same identity, so a subject that no longer
/// equals the current one is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Subject {
    /// An environment header, with every present worktree in configuration order.
    Environment(EnvironmentInfo),
    /// One present worktree. It carries no sibling list.
    Worktree {
        environment: String,
        environment_path: String,
        repository: Worktree,
    },
}

impl Subject {
    fn to_json(&self) -> Value {
        match self {
            Self::Environment(environment) => json!({
                "scope": "environment",
                "environment": environment_json(environment),
            }),
            Self::Worktree {
                environment,
                environment_path,
                repository,
            } => json!({
                "scope": "worktree",
                "environment": {"name": environment, "path": environment_path},
                "repository": worktree_json(repository),
            }),
        }
    }
}

/// A subject that cannot be sent, and why. An absent worktree is no subject at all and is not listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unavailable {
    pub scope: Scope,
    pub environment: String,
    /// The worktree's repository; `None` for a header, or when the environment could not be listed.
    pub repository: Option<String>,
    pub refusal: Refusal,
}

/// The subjects of a snapshot for one observer.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Subjects {
    pub present: Vec<Subject>,
    pub unavailable: Vec<Unavailable>,
}

/// The subjects `scopes` names, per environment in snapshot order: its header, then its worktrees in
/// configuration order. A header needs every member read; a worktree needs only its own.
pub(crate) fn subjects(snapshot: &Snapshot<'_>, scopes: &[Scope]) -> Subjects {
    let mut subjects = Subjects::default();
    for read in snapshot.environments {
        if scopes.contains(&Scope::Environment) {
            match selection::environment(snapshot.workspace, read) {
                Ok(environment) => subjects.present.push(Subject::Environment(environment)),
                Err(refusal) => subjects.unavailable.push(Unavailable {
                    scope: Scope::Environment,
                    environment: read.name.clone(),
                    repository: None,
                    refusal,
                }),
            }
        }
        if scopes.contains(&Scope::Worktree) {
            worktrees(snapshot.workspace, read, &mut subjects);
        }
    }
    subjects
}

fn worktrees(workspace: &Loaded, read: &EnvironmentRead, subjects: &mut Subjects) {
    let unavailable = |repository: Option<&str>, refusal| Unavailable {
        scope: Scope::Worktree,
        environment: read.name.clone(),
        repository: repository.map(str::to_owned),
        refusal,
    };
    let cells = match selection::inventory(workspace, read) {
        Ok(cells) => cells,
        Err(refusal) => {
            subjects.unavailable.push(unavailable(None, refusal));
            return;
        }
    };
    let environment_path = selection::utf8(&workspace.root.join(&read.name));
    for (name, cell) in cells {
        let subject = match cell {
            Read::Ok(probed) => environment_path.clone().and_then(|environment_path| {
                Ok(Subject::Worktree {
                    environment: read.name.clone(),
                    environment_path,
                    repository: selection::worktree(workspace, &read.name, name, &probed.identity)?,
                })
            }),
            Read::Absent => continue,
            Read::Unreadable => Err(Refusal::Unreadable {
                target: format!("{}/{name}", read.name),
            }),
        };
        match subject {
            Ok(subject) => subjects.present.push(subject),
            Err(refusal) => subjects.unavailable.push(unavailable(Some(name), refusal)),
        }
    }
}

/// One request and the host's map from each ref it carries back to the subject it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub owner: String,
    pub observer: String,
    /// The JSON the observer reads, within the request limit. It is data: never logged or drawn.
    pub request: Vec<u8>,
    refs: Vec<(String, Subject)>,
}

/// The requests of one observer's run, to be sent in order.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    pub batches: Vec<Batch>,
    /// Subjects too large to send even alone. Each fails by itself.
    pub oversized: Vec<Subject>,
}

/// The requests asking the observer `observer` of the plugin `owner` about `subjects`, in order, each within the
/// request limit.
pub(crate) fn plan(
    owner: &str,
    observer: &str,
    workspace: &WorkspaceInfo,
    subjects: Vec<Subject>,
) -> Plan {
    split(owner, observer, workspace, subjects, BACKGROUND.request)
}

fn split(
    owner: &str,
    observer: &str,
    workspace: &WorkspaceInfo,
    subjects: Vec<Subject>,
    limit: usize,
) -> Plan {
    let envelope = |items: Vec<Value>| {
        json!({
            "version": 1,
            "kind": "observe",
            "id": observer,
            "workspace": workspace_json(workspace),
            "items": items,
        })
        .to_string()
        .into_bytes()
    };
    let batch = |items: Vec<Value>, refs| Batch {
        owner: owner.to_owned(),
        observer: observer.to_owned(),
        request: envelope(items),
        refs,
    };
    // What a request holds besides its items and the commas between them.
    let empty = envelope(Vec::new()).len();
    let mut plan = Plan::default();
    let (mut items, mut refs, mut size) = (Vec::new(), Vec::new(), empty);
    for (index, subject) in subjects.into_iter().enumerate() {
        let id = format!("r{index}");
        let item = json!({"ref": id, "selection": subject.to_json()});
        let length = item.to_string().len();
        if empty + length > limit {
            plan.oversized.push(subject);
            continue;
        }
        if !items.is_empty() && size + 1 + length > limit {
            plan.batches
                .push(batch(std::mem::take(&mut items), std::mem::take(&mut refs)));
            size = empty;
        }
        size += length + usize::from(!items.is_empty());
        items.push(item);
        refs.push((id, subject));
    }
    if !items.is_empty() {
        plan.batches.push(batch(items, refs));
    }
    plan
}

/// The palette role of a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Normal,
    Muted,
    Accent,
    Success,
    Warning,
    Error,
}

impl Tone {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "normal" => Self::Normal,
            "muted" => Self::Muted,
            "accent" => Self::Accent,
            "success" => Self::Success,
            "warning" => Self::Warning,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

/// One run of attributed text, sanitized into one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub text: String,
    pub tone: Tone,
}

/// The private object a later action of the same plugin is handed. Its values are never rendered.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target(Map<String, Value>);

impl Target {
    #[allow(dead_code, reason = "action dispatch reads the target")]
    pub(crate) fn object(&self) -> &Map<String, Value> {
        &self.0
    }
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Target(<private>)")
    }
}

/// What a reply says of one subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ItemOutcome {
    /// At least one span shows something.
    Spans {
        spans: Vec<Span>,
        target: Option<Target>,
    },
    /// Nothing to show, and nothing wrong.
    Empty,
    /// The observer said it could not observe this subject.
    Reported(#[allow(dead_code, reason = "worktree detail shows the reason")] String),
    /// The reply has no result for this ref.
    Missing,
    /// The reply has more than one result for this ref.
    Duplicate,
    /// The result is not one of the three alternatives, or a part of it is invalid.
    Malformed,
}

/// Why a whole batch yielded nothing. Its subjects have no outcome of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum BatchError {
    #[error("the observer program did not succeed")]
    Failed(Outcome),
    #[error("the reply is not one JSON object with an `items` array")]
    InvalidReply,
}

impl Batch {
    /// The subjects this batch asks about, in request order.
    pub(crate) fn subjects(&self) -> Vec<Subject> {
        self.refs
            .iter()
            .map(|(_, subject)| subject.clone())
            .collect()
    }

    /// The outcome of each subject of this batch, in request order, whatever order the reply answers in. A result
    /// for a ref this batch did not send is discarded, as is every field the protocol does not name.
    pub(crate) fn decode(
        &self,
        exchanged: &Exchanged,
    ) -> Result<Vec<(Subject, ItemOutcome)>, BatchError> {
        if exchanged.outcome != Outcome::Success {
            return Err(BatchError::Failed(exchanged.outcome));
        }
        let reply: Value =
            serde_json::from_slice(&exchanged.reply).map_err(|_| BatchError::InvalidReply)?;
        let Some(Value::Array(results)) = reply.get("items") else {
            return Err(BatchError::InvalidReply);
        };
        // `None` marks a ref answered more than once.
        let mut answers: HashMap<&str, Option<&Value>> = HashMap::new();
        for result in results {
            if let Some(id) = result.get("ref").and_then(Value::as_str) {
                answers
                    .entry(id)
                    .and_modify(|answer| *answer = None)
                    .or_insert(Some(result));
            }
        }
        Ok(self
            .refs
            .iter()
            .map(|(id, subject)| {
                let outcome = match answers.get(id.as_str()) {
                    None => ItemOutcome::Missing,
                    Some(None) => ItemOutcome::Duplicate,
                    Some(Some(result)) => item(result).unwrap_or(ItemOutcome::Malformed),
                };
                (subject.clone(), outcome)
            })
            .collect())
    }
}

/// The one alternative `result` holds, or `None` when it is malformed.
fn item(result: &Value) -> Option<ItemOutcome> {
    match (
        result.get("spans"),
        result.get("empty"),
        result.get("error"),
    ) {
        (Some(Value::Array(spans)), None, None) => {
            let visible = spans
                .iter()
                .any(|span| span.get("text").and_then(Value::as_str).is_some_and(shows));
            let spans = spans.iter().map(span).collect::<Option<Vec<_>>>()?;
            let target = match result.get("target") {
                None => None,
                Some(Value::Object(object)) => Some(Target(object.clone())),
                Some(_) => return None,
            };
            visible.then_some(ItemOutcome::Spans { spans, target })
        }
        (None, Some(Value::Bool(true)), None) => Some(ItemOutcome::Empty),
        (None, None, Some(Value::String(error))) => Some(ItemOutcome::Reported(one_line(error))),
        _ => None,
    }
}

fn span(value: &Value) -> Option<Span> {
    Some(Span {
        text: one_line(value.get("text")?.as_str()?),
        tone: Tone::parse(value.get("tone")?.as_str()?)?,
    })
}

fn one_line(text: &str) -> String {
    safe(text).replace('\n', "\\n")
}

/// Whether `text`, as the observer wrote it, holds a character that is neither blank, a control, nor of no width.
/// Text of controls alone does not count, although its escapes would draw.
fn shows(text: &str) -> bool {
    text.chars()
        .any(|c| !c.is_whitespace() && !c.is_control() && Measure::raw(c.to_string()).width() > 0)
}
