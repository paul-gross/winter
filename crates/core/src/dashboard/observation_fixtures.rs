//! What the overview's and worktree detail's observation tests share: the scripted observer behind a program port's
//! exchange, the plugins that declare it, and a stand-in for a screen on the stack.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use ratatui_core::terminal::Frame;
use serde_json::{Value, json};

use super::keys::ActionId;
use super::terminal::Key;
use super::work::{Done, Work};
use super::{Screen, ScreenKind, Session, Transition};
use crate::files::MemoryFiles;
use crate::process::Homes;
use crate::programs::{Exchange, Exchanged, Exit, Outcome as Answer};

/// The observer whose exchanges a test scripts, and one beside it.
pub(crate) const FIRST: &str = "alpha-p";
pub(crate) const SECOND: &str = "zeta-p";

/// What a scripted observer replies of a subject, named by the initials of its environment and repository.
pub(crate) type Script = fn(&str) -> Value;

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The first letter of a name in a request, or nothing where it holds none.
fn initial(value: &Value) -> &str {
    value
        .as_str()
        .and_then(|name| name.get(..1))
        .unwrap_or_default()
}

/// `files` with both plugins observing `scopes`, under the launch home of [`homes`].
pub(crate) fn declare(mut files: MemoryFiles, scopes: &str) -> MemoryFiles {
    for plugin in [FIRST, SECOND] {
        files = files.with(
            &format!("/home/me/.config/winter/plugins/{plugin}/winter-plugin.toml"),
            format!(
                "version = 1\nid = \"{plugin}\"\n[[observations]]\nid = \"mr\"\n\
                 scopes = [{scopes}]\ncommand = [\"./observe\"]\n"
            )
            .as_bytes(),
        );
    }
    files
}

pub(crate) fn homes() -> Homes {
    Homes {
        own: Some(PathBuf::from("/home/me")),
        user: |_| None,
    }
}

#[derive(Default)]
pub(crate) struct Observer {
    /// The plugin and repositories of each exchange, in the order they started.
    pub calls: Mutex<VecDeque<(String, Vec<String>)>>,
    /// The repository whose batch of [`FIRST`] exits 3.
    pub fail: Mutex<Option<&'static str>>,
    /// Holds the next exchange of [`FIRST`] until its sender sends or drops.
    pub hold: Mutex<Option<mpsc::Receiver<()>>>,
    /// What a plugin replies of each subject, in place of numbering its exchanges.
    pub scripts: Mutex<Vec<(&'static str, Script)>>,
    /// The held exchanges that found themselves cancelled once released.
    pub cancelled: AtomicUsize,
}

impl Observer {
    pub(crate) fn calls_of(&self, plugin: &str) -> Vec<Vec<String>> {
        locked(&self.calls)
            .iter()
            .filter(|(owner, _)| owner == plugin)
            .map(|(_, repositories)| repositories.clone())
            .collect()
    }

    /// Answers an exchange: unless scripted, each subject gets the number of the plugin's exchange and a target.
    pub(crate) fn exchange(&self, exchange: &Exchange<'_>) -> Exchanged {
        let plugin = exchange
            .cwd
            .file_name()
            .expect("a plugin directory")
            .to_string_lossy()
            .into_owned();
        let request: Value = serde_json::from_slice(exchange.request).expect("a request");
        let items = request["items"].as_array().expect("items");
        let repositories: Vec<String> = items
            .iter()
            .map(|item| {
                item["selection"]["repository"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let call = {
            let mut calls = locked(&self.calls);
            calls.push_back((plugin.clone(), repositories.clone()));
            calls.iter().filter(|(owner, _)| *owner == plugin).count()
        };
        if plugin == FIRST {
            let held = locked(&self.hold).take();
            if let Some(held) = held {
                let _ = held.recv_timeout(Duration::from_secs(10));
                if (exchange.cancel)() {
                    self.cancelled.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        let failed = plugin == FIRST
            && locked(&self.fail).is_some_and(|repo| repositories.iter().any(|held| held == repo));
        let script = locked(&self.scripts)
            .iter()
            .find(|(owner, _)| *owner == plugin)
            .map(|(_, script)| *script);
        let replies: Vec<Value> = items
            .iter()
            .map(|item| {
                if let Some(script) = script {
                    let selection = &item["selection"];
                    let mut reply = script(&format!(
                        "{}{}",
                        initial(&selection["environment"]["name"]),
                        initial(&selection["repository"]["name"])
                    ));
                    reply["ref"] = item["ref"].clone();
                    return reply;
                }
                json!({
                    "ref": item["ref"],
                    "spans": [{"text": format!("#{call}"), "tone": "normal"}],
                    "target": {"private": "t"},
                })
            })
            .collect();
        Exchanged {
            outcome: if failed {
                Answer::Exit(Exit::Code(3))
            } else {
                Answer::Success
            },
            reply: json!({ "items": replies }).to_string().into_bytes(),
            stdout_bytes: 0,
            stderr_bytes: 0,
        }
    }
}

/// Stands for a screen on the stack, so that its results are accepted.
pub(crate) struct OnStack(pub u64);

impl Screen for OnStack {
    fn id(&self) -> u64 {
        self.0
    }
    fn kind(&self) -> ScreenKind {
        ScreenKind::Workspace
    }
    fn render(&mut self, _: &mut Frame<'_>, _: &Session<'_>) {}
    fn on_action(&mut self, _: ActionId, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_key(&mut self, _: Key, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Option<Transition> {
        None
    }
    fn takes(&self, _: Key) -> bool {
        false
    }
    fn handles(&self, _: ActionId) -> bool {
        false
    }
    fn on_done(&mut self, _: Done, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn on_tick(&mut self, _: Duration, _: &mut Session<'_>, _: &mut Work<'_, '_>) -> Transition {
        Transition::Stay
    }
    fn own_footer(&self) -> Vec<(Key, String, &'static str)> {
        Vec::new()
    }
}
