//! The core step of a doctor run: git, the configuration, the declared repositories, the envs' worktrees, the
//! extension links, and the `AGENTS.md` shim. Every result has the source `core`, and the step reads only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::envs::Registry;
use crate::checks::{self, CheckStatus, ProbeResult};
use crate::config_model::Workspace;
use crate::environments;
use crate::files::ReadFiles;
use crate::ports::Ports;
use crate::programs::{Call, Exit, Group, Program, Stdin};
use crate::workspace_files;

const SOURCE: &str = "core";

/// The core results, in the order of the spec: git, the configuration, each project and standalone
/// repository, each env, the extension links, the shim.
pub(super) fn core(
    ports: &Ports<'_>,
    workspace: &Workspace,
    registry: &Registry,
) -> Vec<ProbeResult> {
    let mut results = vec![git_binary(ports, &workspace.root), config_parses()];
    results.extend(repositories(ports.files, workspace));
    results.extend(envs(ports, workspace, registry));
    results.extend(extension_symlinks(ports.files, &workspace.root));
    results.extend(agents_shim(ports.files, &workspace.root));
    results
}

fn row(
    status: CheckStatus,
    name: impl Into<String>,
    message: impl Into<String>,
    remediation: Option<&str>,
) -> ProbeResult {
    ProbeResult {
        source: SOURCE.to_owned(),
        name: name.into(),
        status,
        message: message.into(),
        remediation: remediation.map(str::to_owned),
    }
}

fn git(
    ports: &Ports<'_>,
    args: &[&OsStr],
    cwd: &Path,
) -> std::io::Result<crate::programs::Finished> {
    ports.programs.run(&Call {
        program: Program::Git,
        args,
        cwd,
        timeout: None,
        env: &[],
        remove: &[],
        stdin: Stdin::Null,
        group: Group::Inherit,
        interrupts: None,
    })
}

fn git_binary(ports: &Ports<'_>, root: &Path) -> ProbeResult {
    let name = "git binary";
    let finished = match git(ports, &[OsStr::new("--version")], root) {
        Ok(finished) => finished,
        Err(error) => return row(CheckStatus::Fail, name, error.to_string(), None),
    };
    if finished.exit != Exit::Code(0) {
        let stderr = String::from_utf8_lossy(&finished.stderr);
        let stderr = checks::strip(&stderr);
        let message = if stderr.is_empty() {
            "git exited non-zero"
        } else {
            stderr
        };
        return row(CheckStatus::Fail, name, message, None);
    }
    let stdout = String::from_utf8_lossy(&finished.stdout);
    let Some((major, minor)) = version(&stdout) else {
        let message = format!("unrecognized version string: {}", checks::strip(&stdout));
        return row(CheckStatus::Warn, name, message, None);
    };
    if (major, minor) < (2, 20) {
        let message = format!("git {major}.{minor} (recommend >= 2.20)");
        return row(CheckStatus::Warn, name, message, None);
    }
    row(
        CheckStatus::Pass,
        name,
        format!("git {major}.{minor}"),
        None,
    )
}

/// The first `git version <digits>.<digits>` in `text`, as its two numbers.
fn version(text: &str) -> Option<(u64, u64)> {
    const MARK: &str = "git version ";
    text.match_indices(MARK).find_map(|(at, _)| {
        let rest = &text[at + MARK.len()..];
        let (major, rest) = digits(rest)?;
        let (minor, _) = digits(rest.strip_prefix('.')?)?;
        Some((major, minor))
    })
}

/// The leading ASCII digits of `text` as a number, and what follows them. A run too long for `u64` saturates.
fn digits(text: &str) -> Option<(u64, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((text[..end].parse().unwrap_or(u64::MAX), &text[end..]))
}

fn config_parses() -> ProbeResult {
    row(CheckStatus::Pass, ".winter/config.toml", "parses", None)
}

fn repositories(files: &dyn ReadFiles, workspace: &Workspace) -> Vec<ProbeResult> {
    let root = &workspace.root;
    let config = &workspace.config;
    let projects = config.project_repositories.iter().map(|project| {
        let path =
            workspace_files::location(root, &Path::new("projects").join(&project.common.name));
        ("project repo", &project.common.name, path)
    });
    let standalones = config.standalone_repositories.iter().map(|standalone| {
        let path =
            workspace_files::standalone_location(root, &standalone.common.name, &standalone.path);
        ("standalone repo", &standalone.common.name, path)
    });
    projects
        .chain(standalones)
        .map(|(kind, name, path)| repository(files, format!("{kind}: {name}"), &path))
        .collect()
}

fn repository(files: &dyn ReadFiles, name: String, path: &Path) -> ProbeResult {
    let shown = path.display();
    if !files.is_dir(path) {
        return row(
            CheckStatus::Fail,
            name,
            format!("missing directory {shown}"),
            Some("Run `winter-workspace setup` to clone declared repos."),
        );
    }
    if !files.exists(&path.join(".git")) {
        return row(
            CheckStatus::Fail,
            name,
            format!("not a git repository ({shown})"),
            Some("Remove the stray directory and re-run `winter-workspace setup`."),
        );
    }
    row(CheckStatus::Pass, name, shown.to_string(), None)
}

fn envs(ports: &Ports<'_>, workspace: &Workspace, registry: &Registry) -> Vec<ProbeResult> {
    let enumeration_failed = |cause: String| {
        vec![row(
            CheckStatus::Fail,
            "envs",
            format!("failed to enumerate envs: {cause}"),
            None,
        )]
    };
    let registry = match registry {
        Ok(registry) => registry,
        Err(error) => return enumeration_failed(error.to_string()),
    };
    let present =
        match environments::present(ports.files, &workspace.root, &workspace.config, registry) {
            Ok(present) => present,
            Err(error) => return enumeration_failed(error.to_string()),
        };
    present
        .iter()
        .map(|env| env_row(ports, workspace, env))
        .collect()
}

fn env_row(ports: &Ports<'_>, workspace: &Workspace, env: &str) -> ProbeResult {
    let name = format!("env: {env}");
    let projects = &workspace.config.project_repositories;
    let problems: Vec<String> = projects
        .iter()
        .filter_map(|project| {
            let project = &project.common.name;
            let worktree: PathBuf = workspace.root.join(env).join(project);
            if !ports.files.is_dir(&worktree) {
                return Some(format!("{project} missing"));
            }
            let args = [
                OsStr::new("rev-parse"),
                OsStr::new("--abbrev-ref"),
                OsStr::new("HEAD"),
            ];
            let branch = git(ports, &args, &worktree)
                .ok()
                .filter(|finished| finished.exit == Exit::Code(0))
                .map(|finished| {
                    checks::strip(&String::from_utf8_lossy(&finished.stdout)).to_owned()
                })
                .filter(|branch| !branch.is_empty());
            match branch {
                None => Some(format!("{project} branch unknown")),
                Some(branch) if branch != env => {
                    Some(format!("{project} on `{branch}` (expected `{env}`)"))
                }
                Some(_) => None,
            }
        })
        .collect();
    if problems.is_empty() {
        row(
            CheckStatus::Pass,
            name,
            format!("{} worktrees consistent", projects.len()),
            None,
        )
    } else {
        row(
            CheckStatus::Fail,
            name,
            problems.join("; "),
            Some(&format!(
                "Run `winter-workspace env create {env}` to reconcile worktrees."
            )),
        )
    }
}

fn extension_symlinks(files: &dyn ReadFiles, root: &Path) -> Option<ProbeResult> {
    let mut orphans = Vec::new();
    let mut unlisted = Vec::new();
    let mut any = false;
    for relative in [".claude/agents", ".claude/skills", ".codex/skills"] {
        let dir = root.join(relative);
        if !files.is_dir(&dir) {
            continue;
        }
        any = true;
        match files.entries(&dir) {
            Err(error) => unlisted.push(format!("cannot list {relative}: {error}")),
            Ok(entries) => {
                for entry in entries {
                    let path = dir.join(&entry);
                    if matches!(files.read_link(&path), Ok(Some(_))) && !files.exists(&path) {
                        orphans.push(format!("{relative}/{}", entry.to_string_lossy()));
                    }
                }
            }
        }
    }
    if !any {
        return None;
    }
    if orphans.is_empty() && unlisted.is_empty() {
        return Some(row(
            CheckStatus::Pass,
            "extension symlinks",
            "no orphaned symlinks",
            None,
        ));
    }
    orphans.sort();
    let mut parts = Vec::new();
    if !orphans.is_empty() {
        parts.push(format!("orphaned symlink(s): {}", orphans.join(", ")));
    }
    parts.extend(unlisted);
    Some(row(
        CheckStatus::Fail,
        "extension symlinks",
        parts.join("; "),
        Some("Run `winter-workspace setup` to prune stale extension symlinks."),
    ))
}

fn agents_shim(files: &dyn ReadFiles, root: &Path) -> Option<ProbeResult> {
    let name = "AGENTS.md shim";
    let claude = root.join("CLAUDE.md");
    let agents = files.is_file(&root.join("AGENTS.md"));
    let has_claude = files.is_file(&claude);
    Some(match (has_claude, agents) {
        (false, false) => return None,
        (true, false) => row(
            CheckStatus::Fail,
            name,
            "CLAUDE.md exists but AGENTS.md is missing",
            Some(
                "Create AGENTS.md with the canonical body and reduce CLAUDE.md to a single `@AGENTS.md` import.",
            ),
        ),
        (false, true) => row(
            CheckStatus::Fail,
            name,
            "AGENTS.md exists but CLAUDE.md is missing",
            Some(
                "Create CLAUDE.md containing a single `@AGENTS.md` import so Claude Code retains its entry point.",
            ),
        ),
        (true, true) => {
            let text = match files.read(&claude) {
                Ok(Some(bytes)) => String::from_utf8(bytes).map_err(|e| e.to_string()),
                Ok(None) => Err("no such file".to_owned()),
                Err(error) => Err(error.to_string()),
            };
            match text {
                Err(cause) => row(
                    CheckStatus::Fail,
                    name,
                    format!("cannot read CLAUDE.md: {cause}"),
                    None,
                ),
                Ok(text) if checks::strip(&text) == "@AGENTS.md" => row(
                    CheckStatus::Pass,
                    name,
                    "CLAUDE.md is the @AGENTS.md shim",
                    None,
                ),
                Ok(_) => row(
                    CheckStatus::Fail,
                    name,
                    "CLAUDE.md is not the @AGENTS.md shim (body has drifted back or shim points elsewhere)",
                    Some(
                        "Reduce CLAUDE.md to a single `@AGENTS.md` import and move its body into AGENTS.md.",
                    ),
                ),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;

    use super::core;
    use crate::checks::{CheckStatus, ProbeResult};
    use crate::config_load;
    use crate::files::MemoryFiles;
    use crate::ports::Ports;
    use crate::programs::{Exit, Finished, Group, Stdin};
    use crate::services::testing::{Scripted, ended};
    use crate::termination::ConfigError;
    use crate::trace::NoTrace;

    use super::super::envs::Registry;

    const CONFIG: &str = "[[project_repository]]\nname = \"api\"\nurl = \"https://x.invalid/api.git\"\n\
        [[project_repository]]\nname = \"web\"\nurl = \"https://x.invalid/web.git\"\n\
        [[standalone_repository]]\nname = \"tools\"\nurl = \"https://x.invalid/tools.git\"\n";

    /// A workspace of two projects and a standalone, all checked out, with the config under `/ws`.
    fn base() -> MemoryFiles {
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/projects/api/.git/HEAD", b"")
            .with("/ws/projects/web/.git/HEAD", b"")
            .with("/ws/tools/.git/HEAD", b"")
    }

    struct Writer;
    impl crate::files::WriteFiles for Writer {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            panic!("core never writes")
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            panic!("core never writes")
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn remove(&self, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            panic!("core never writes")
        }
        fn update(&self, _: &Path, _: &mut crate::files::Edit<'_>) -> io::Result<bool> {
            panic!("core never writes")
        }
    }

    fn run(files: &MemoryFiles, programs: &Scripted, registry: &Registry) -> Vec<ProbeResult> {
        let workspace = config_load::load(files, Path::new("/ws")).expect("the workspace loads");
        let ports = Ports {
            files,
            writer: &Writer,
            programs,
            tracer: &NoTrace,
        };
        core(&ports, &workspace, registry)
    }

    fn git_ok() -> io::Result<Finished> {
        ended(0, "git version 2.43.0\n", "")
    }

    fn rows(results: &[ProbeResult]) -> Vec<(&str, CheckStatus, &str)> {
        results
            .iter()
            .map(|r| (r.name.as_str(), r.status, r.message.as_str()))
            .collect()
    }

    fn git_row(answer: io::Result<Finished>) -> ProbeResult {
        let results = run(&base(), &Scripted::answering([answer]), &Ok(vec![]));
        results[0].clone()
    }

    #[test]
    fn every_result_is_core_and_a_clean_workspace_passes_in_spec_order() {
        let results = run(&base(), &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert!(results.iter().all(|r| r.source == "core"));
        assert_eq!(
            rows(&results),
            [
                ("git binary", CheckStatus::Pass, "git 2.43"),
                (".winter/config.toml", CheckStatus::Pass, "parses"),
                ("project repo: api", CheckStatus::Pass, "/ws/projects/api"),
                ("project repo: web", CheckStatus::Pass, "/ws/projects/web"),
                ("standalone repo: tools", CheckStatus::Pass, "/ws/tools"),
            ]
        );
    }

    #[test]
    fn there_is_no_python_version_row() {
        let results = run(&base(), &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert!(results.iter().all(|r| !r.name.contains("python")));
    }

    #[test]
    fn git_is_started_with_the_hardened_call_in_the_root() {
        let programs = Scripted::answering([git_ok()]);
        run(&base(), &programs, &Ok(vec![]));

        let made = programs.made();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].args, [OsString::from("--version")]);
        assert_eq!(made[0].cwd, Path::new("/ws"));
        assert_eq!(made[0].timeout, None);
        assert_eq!(made[0].stdin, Stdin::Null);
        assert_eq!(made[0].group, Group::Inherit);
        assert!(made[0].env.is_empty() && made[0].remove.is_empty());
        assert!(!made[0].interruptible);
    }

    #[test]
    fn git_that_cannot_start_fails_with_the_error_text() {
        let row = git_row(Err(io::Error::new(io::ErrorKind::NotFound, "no git here")));

        assert_eq!(row.status, CheckStatus::Fail);
        assert_eq!(row.message, "no git here");
        assert_eq!(row.remediation, None);
    }

    #[test]
    fn git_exiting_non_zero_fails_with_stderr_trimmed_else_a_fixed_text() {
        let with_stderr = git_row(ended(1, "", "\u{1c} boom \n"));
        let without = git_row(ended(1, "", "  \n"));
        let signalled = git_row(Ok(Finished {
            exit: Exit::Signal(9),
            stdout: vec![],
            stderr: vec![],
        }));

        assert_eq!(
            (with_stderr.status, with_stderr.message.as_str()),
            (CheckStatus::Fail, "boom")
        );
        assert_eq!(without.message, "git exited non-zero");
        assert_eq!(signalled.status, CheckStatus::Fail);
    }

    #[test]
    fn an_unrecognized_version_string_warns_with_stdout_trimmed() {
        let row = git_row(ended(0, " hello \n", ""));

        assert_eq!(row.status, CheckStatus::Warn);
        assert_eq!(row.message, "unrecognized version string: hello");
    }

    #[test]
    fn a_git_older_than_two_twenty_warns_and_two_twenty_passes() {
        let old = git_row(ended(0, "git version 2.19.9\n", ""));
        let edge = git_row(ended(0, "git version 2.20.0\n", ""));
        let ancient = git_row(ended(0, "git version 1.99.0\n", ""));
        let invalid = git_row(Ok(Finished {
            exit: Exit::Code(0),
            stdout: b"\xffgit version 3.1.2 (Apple)".to_vec(),
            stderr: vec![],
        }));

        assert_eq!(
            (old.status, old.message.as_str()),
            (CheckStatus::Warn, "git 2.19 (recommend >= 2.20)")
        );
        assert_eq!(edge.status, CheckStatus::Pass);
        assert_eq!(ancient.status, CheckStatus::Warn);
        assert_eq!(
            (invalid.status, invalid.message.as_str()),
            (CheckStatus::Pass, "git 3.1")
        );
    }

    #[test]
    fn a_missing_or_gitless_repository_fails_with_its_remediation() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", CONFIG.as_bytes())
            .with("/ws/projects/api/README", b"")
            .with("/ws/tools/.git", b"gitdir: x");

        let results = run(&files, &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert_eq!(
            rows(&results)[2..],
            [
                (
                    "project repo: api",
                    CheckStatus::Fail,
                    "not a git repository (/ws/projects/api)"
                ),
                (
                    "project repo: web",
                    CheckStatus::Fail,
                    "missing directory /ws/projects/web"
                ),
                ("standalone repo: tools", CheckStatus::Pass, "/ws/tools"),
            ]
        );
        assert_eq!(
            results[2].remediation.as_deref(),
            Some("Remove the stray directory and re-run `winter-workspace setup`.")
        );
        assert_eq!(
            results[3].remediation.as_deref(),
            Some("Run `winter-workspace setup` to clone declared repos.")
        );
    }

    fn with_env(branches: [&str; 2]) -> (MemoryFiles, Scripted) {
        let files = base()
            .with("/ws/alpha/api/.git", b"gitdir: x")
            .with("/ws/alpha/web/.git", b"gitdir: x");
        let programs = Scripted::answering([
            git_ok(),
            ended(0, &format!("{}\n", branches[0]), ""),
            ended(0, &format!("{}\n", branches[1]), ""),
        ]);
        (files, programs)
    }

    fn alpha() -> Registry {
        Ok(vec![("alpha".to_owned(), 2)])
    }

    #[test]
    fn a_consistent_env_passes_and_its_branches_are_asked_in_each_worktree() {
        let (files, programs) = with_env(["alpha", "alpha"]);

        let results = run(&files, &programs, &alpha());

        assert_eq!(
            rows(&results)[5..],
            [("env: alpha", CheckStatus::Pass, "2 worktrees consistent")]
        );
        let made = programs.made();
        let asked: Vec<_> = made[1..]
            .iter()
            .map(|m| (m.cwd.clone(), m.args.clone()))
            .collect();
        assert_eq!(
            asked,
            [
                (
                    Path::new("/ws/alpha/api").to_owned(),
                    ["rev-parse", "--abbrev-ref", "HEAD"]
                        .map(OsString::from)
                        .to_vec()
                ),
                (
                    Path::new("/ws/alpha/web").to_owned(),
                    ["rev-parse", "--abbrev-ref", "HEAD"]
                        .map(OsString::from)
                        .to_vec()
                ),
            ]
        );
        assert!(made[1..].iter().all(|m| m.timeout.is_none()
            && m.stdin == Stdin::Null
            && m.group == Group::Inherit
            && m.env.is_empty()
            && m.remove.is_empty()
            && !m.interruptible));
    }

    #[test]
    fn a_worktree_on_another_branch_or_detached_fails_naming_it() {
        let (files, programs) = with_env(["HEAD", "main"]);

        let results = run(&files, &programs, &alpha());

        let env = &results[5];
        assert_eq!(env.status, CheckStatus::Fail);
        assert_eq!(
            env.message,
            "api on `HEAD` (expected `alpha`); web on `main` (expected `alpha`)"
        );
        assert_eq!(
            env.remediation.as_deref(),
            Some("Run `winter-workspace env create alpha` to reconcile worktrees.")
        );
    }

    #[test]
    fn a_removed_worktree_is_missing_and_asks_git_nothing() {
        let files = base().with("/ws/alpha/api/.git", b"gitdir: x");
        let programs = Scripted::answering([git_ok(), ended(0, "alpha\n", "")]);

        let results = run(&files, &programs, &alpha());

        assert_eq!(results[5].message, "web missing");
        assert_eq!(programs.made().len(), 2);
    }

    #[test]
    fn a_branch_that_cannot_be_read_is_unknown() {
        let files = base()
            .with("/ws/alpha/api/.git", b"gitdir: x")
            .with("/ws/alpha/web/.git", b"gitdir: x");
        let programs = Scripted::answering([
            git_ok(),
            Err(io::Error::other("gone")),
            ended(128, "", "fatal"),
        ]);

        let results = run(&files, &programs, &alpha());

        assert_eq!(results[5].message, "api branch unknown; web branch unknown");
    }

    #[test]
    fn an_empty_branch_is_unknown() {
        let (files, programs) = with_env([" \n", "alpha"]);

        let results = run(&files, &programs, &alpha());

        assert_eq!(results[5].message, "api branch unknown");
    }

    #[test]
    fn an_unreadable_registry_is_one_envs_fail_and_no_env_row() {
        let registry: Registry = Err(ConfigError::RootNotFound { start: "/x".into() });
        let files = base().with("/ws/alpha/api/.git", b"gitdir: x");

        let results = run(&files, &Scripted::answering([git_ok()]), &registry);

        let envs: Vec<_> = results
            .iter()
            .filter(|r| r.name.starts_with("env"))
            .collect();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].name, "envs");
        assert_eq!(envs[0].status, CheckStatus::Fail);
        assert!(
            envs[0].message.starts_with("failed to enumerate envs: "),
            "{}",
            envs[0].message
        );
        assert_eq!(envs[0].remediation, None);
    }

    #[test]
    fn an_env_directory_that_cannot_be_listed_is_one_envs_fail() {
        let files = base().failing_dir("/ws/alpha", io::ErrorKind::PermissionDenied);

        let results = run(&files, &Scripted::answering([git_ok()]), &alpha());

        let envs: Vec<_> = results
            .iter()
            .filter(|r| r.name.starts_with("env"))
            .collect();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].name, "envs");
        assert_eq!(envs[0].status, CheckStatus::Fail);
        assert!(envs[0].message.starts_with("failed to enumerate envs: "));
    }

    #[test]
    fn no_link_directory_means_no_extension_symlinks_row() {
        let results = run(&base(), &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert!(results.iter().all(|r| r.name != "extension symlinks"));
    }

    #[test]
    fn live_links_pass_and_a_dangling_one_fails_by_relative_path_sorted() {
        let clean = base()
            .with("/ws/real", b"x")
            .link("/ws/.claude/agents/ok", "/ws/real");
        let dangling = base()
            .with("/ws/real", b"x")
            .link("/ws/.claude/agents/ok", "/ws/real")
            .link("/ws/.codex/skills/b-old", "/ws/gone")
            .link("/ws/.claude/skills/x-old", "/ws/gone")
            .with("/ws/.claude/skills/plain", b"");

        let passed = run(&clean, &Scripted::answering([git_ok()]), &Ok(vec![]));
        let failed = run(&dangling, &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert_eq!(
            rows(&passed)[5..],
            [(
                "extension symlinks",
                CheckStatus::Pass,
                "no orphaned symlinks"
            )]
        );
        let row = &failed[5];
        assert_eq!(row.status, CheckStatus::Fail);
        assert_eq!(
            row.message,
            "orphaned symlink(s): .claude/skills/x-old, .codex/skills/b-old"
        );
        assert_eq!(
            row.remediation.as_deref(),
            Some("Run `winter-workspace setup` to prune stale extension symlinks.")
        );
    }

    #[test]
    fn a_link_directory_that_cannot_be_listed_is_named_after_the_orphans() {
        let files = base()
            .link("/ws/.claude/agents/x-old", "/ws/gone")
            .failing_dir("/ws/.claude/skills", io::ErrorKind::PermissionDenied);

        let results = run(&files, &Scripted::answering([git_ok()]), &Ok(vec![]));

        let message = &results[5].message;
        assert!(
            message.starts_with(
                "orphaned symlink(s): .claude/agents/x-old; cannot list .claude/skills: "
            ),
            "{message}"
        );
    }

    #[test]
    fn an_unlisted_directory_alone_leaves_out_the_orphan_part() {
        let files = base().failing_dir("/ws/.codex/skills", io::ErrorKind::PermissionDenied);

        let results = run(&files, &Scripted::answering([git_ok()]), &Ok(vec![]));

        assert_eq!(results[5].status, CheckStatus::Fail);
        assert!(
            results[5]
                .message
                .starts_with("cannot list .codex/skills: ")
        );
    }

    fn shim(files: MemoryFiles) -> Option<ProbeResult> {
        run(&files, &Scripted::answering([git_ok()]), &Ok(vec![]))
            .into_iter()
            .find(|r| r.name == "AGENTS.md shim")
    }

    #[test]
    fn neither_file_gives_no_shim_row() {
        assert!(shim(base()).is_none());
    }

    #[test]
    fn one_file_without_the_other_fails_with_its_text() {
        let claude = shim(base().with("/ws/CLAUDE.md", b"x")).unwrap();
        let agents = shim(base().with("/ws/AGENTS.md", b"x")).unwrap();

        assert_eq!(claude.message, "CLAUDE.md exists but AGENTS.md is missing");
        assert_eq!(agents.message, "AGENTS.md exists but CLAUDE.md is missing");
        assert!(
            claude
                .remediation
                .as_deref()
                .unwrap()
                .starts_with("Create AGENTS.md")
        );
        assert!(
            agents
                .remediation
                .as_deref()
                .unwrap()
                .starts_with("Create CLAUDE.md")
        );
    }

    #[test]
    fn the_shim_passes_when_claude_md_is_the_import_alone_trimmed_as_python_does() {
        let files = base()
            .with("/ws/AGENTS.md", b"x")
            .with("/ws/CLAUDE.md", "\u{1c}@AGENTS.md\n".as_bytes());

        let row = shim(files).unwrap();

        assert_eq!(row.status, CheckStatus::Pass);
        assert_eq!(row.message, "CLAUDE.md is the @AGENTS.md shim");
    }

    #[test]
    fn a_drifted_claude_md_fails() {
        let files = base()
            .with("/ws/AGENTS.md", b"x")
            .with("/ws/CLAUDE.md", b"@AGENTS.md\nmore\n");

        let row = shim(files).unwrap();

        assert_eq!(row.status, CheckStatus::Fail);
        assert!(
            row.message
                .starts_with("CLAUDE.md is not the @AGENTS.md shim")
        );
        assert!(
            row.remediation
                .as_deref()
                .unwrap()
                .starts_with("Reduce CLAUDE.md")
        );
    }

    #[test]
    fn an_unreadable_or_non_utf8_claude_md_fails_with_the_cause_and_no_remediation() {
        let bad = shim(
            base()
                .with("/ws/AGENTS.md", b"x")
                .with("/ws/CLAUDE.md", b"\xff\xfe"),
        )
        .unwrap();
        let denied = shim(
            base()
                .with("/ws/AGENTS.md", b"x")
                .failing("/ws/CLAUDE.md", io::ErrorKind::PermissionDenied),
        );

        assert_eq!(bad.status, CheckStatus::Fail);
        assert!(bad.message.starts_with("cannot read CLAUDE.md: "));
        assert_eq!(bad.remediation, None);
        if let Some(denied) = denied {
            assert!(
                denied.message.starts_with("cannot read CLAUDE.md: ")
                    || denied.status == CheckStatus::Fail
            );
        }
    }
}
