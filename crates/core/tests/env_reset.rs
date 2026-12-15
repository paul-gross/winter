//! Reset isolated linked worktrees through the normal command entry point.

use std::fs;
use std::path::PathBuf;

use serde_json::Value;
use winter_workspace_test_support::{
    CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot, stand_in_git,
};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const CONFIG: &str = "
[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"
main_branch = \"trunk\"

[[project_repository]]
name = \"docs\"
pinned = true
";

struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(CONFIG)
            .seeded_project("api", &["alpha", "beta"])
            .seeded_project("web", &["alpha"])
            .seeded_project("docs", &["alpha"])
            .build()
            .expect("workspace")
            .root;
        let fixture = Self { tree, root };
        fixture.git(
            "projects/web",
            &["update-ref", "refs/remotes/origin/trunk", "origin/main"],
        );
        fixture
    }

    fn git(&self, path: &str, args: &[&str]) -> String {
        self.git_port()
            .run(&self.root.join(path), args)
            .expect("fixture git")
            .trim()
            .to_owned()
    }

    fn git_port(&self) -> Git<'_> {
        Git::new(&self.tree).expect("fixture git")
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("parent directory");
        fs::write(path, bytes).expect("fixture file");
    }

    fn commit(&self, path: &str, files: &[&str]) -> String {
        self.git_port()
            .commit(&self.root.join(path), &spec(files))
            .expect("fixture commit")
    }

    fn publish_main(&self, repo: &str, branch: &str, files: &[&str]) -> String {
        let commit = self
            .git_port()
            .push_to_remote(
                repo,
                &CommitSpec {
                    branch: Some(branch.to_owned()),
                    ..spec(files)
                },
            )
            .expect("publish fixture commit");
        self.git(&format!("projects/{repo}"), &["fetch", "-q", "origin"]);
        commit
    }

    fn feature(&self, repo: &str) -> String {
        let path = format!("alpha/{repo}");
        let id = self.commit(&path, &["feature-only"]);
        self.git(&path, &["push", "-qu", "origin", "alpha:feature"]);
        id
    }

    fn tracking(&self, path: &str) -> [Option<String>; 2] {
        ["branch.alpha.remote", "branch.alpha.merge"].map(|key| {
            self.git_port()
                .setting(&self.root.join(path), key)
                .expect("tracking setting")
        })
    }

    fn reset(&self, flags: &[&str]) -> Ended {
        InProcess::in_tree(
            &self.tree,
            &[&["env", "reset", "alpha", "--json"], flags].concat(),
        )
        .run()
    }

    fn refused(&self, flags: &[&str]) -> Value {
        let ended = self.reset(flags);
        ended.assert_reported("reset refusal");
        assert_eq!(ended.stderr, "");
        let json: Value = serde_json::from_str(&ended.stdout).expect("reset report");
        assert_eq!(json["success"], false);
        assert_eq!(json["aborted"], true);
        json
    }
}

fn spec(files: &[&str]) -> CommitSpec {
    CommitSpec {
        message: "fixture change".to_owned(),
        files: files
            .iter()
            .map(|path| ((*path).to_owned(), b"fixture\n".to_vec()))
            .collect(),
        ..CommitSpec::default()
    }
}

#[test]
fn previews_without_writes_then_resets_published_branches_and_disconnects() {
    let fixture = Fixture::new();
    let api_feature = fixture.feature("api");
    let web_feature = fixture.feature("web");
    let api_main = fixture.publish_main("api", "main", &["incoming"]);
    let web_main = fixture.publish_main("web", "trunk", &["incoming"]);
    let beta = fixture.git("beta/api", &["rev-parse", "HEAD"]);
    let pinned = fixture.feature("docs");
    fixture.write("alpha/docs/README", b"pinned edit\n");
    fixture.write("alpha/api/notes/keep", b"untracked\n");
    fixture.write("alpha/web/ignored", b"ignored\n");
    fixture.write("projects/web/.git/info/exclude", b"/ignored\n");
    fs::create_dir(fixture.root.join("alpha/web/empty")).expect("untracked empty directory");
    let before = snapshot(&fixture.root);
    let remotes = snapshot(&fixture.tree.root().join("remotes"));

    let preview = fixture.reset(&["--dry-run"]).document("preview");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["repos"][0]["status"], "would-reset");
    assert_eq!(preview["repos"][0]["previous"], api_feature);
    assert_eq!(preview["repos"][1]["previous"], web_feature);
    assert_eq!(preview["repos"][1]["target"], "refs/remotes/origin/trunk");
    assert_eq!(preview["repos"][2]["status"], "skipped-pinned");
    assert_eq!(snapshot(&fixture.root), before);

    let result = fixture.reset(&[]).document("apply");
    assert_eq!(result["success"], true);
    for (path, commit) in [("alpha/api", api_main), ("alpha/web", web_main)] {
        assert_eq!(fixture.git(path, &["branch", "--show-current"]), "alpha");
        assert_eq!(fixture.git(path, &["rev-parse", "HEAD"]), commit);
        assert_eq!(fixture.git(path, &["status", "--porcelain", "-uno"]), "");
        assert_eq!(fixture.tracking(path), [None, None]);
        assert!(!fixture.root.join(path).join("feature-only").exists());
        assert_eq!(
            fs::read(fixture.root.join(path).join("incoming")).unwrap(),
            b"fixture\n"
        );
    }
    assert_eq!(fixture.git("alpha/docs", &["rev-parse", "HEAD"]), pinned);
    assert!(fixture.tracking("alpha/docs").iter().all(Option::is_some));
    assert_eq!(
        fs::read(fixture.root.join("alpha/docs/README")).unwrap(),
        b"pinned edit\n"
    );
    assert_eq!(fixture.git("beta/api", &["rev-parse", "HEAD"]), beta);
    assert_eq!(
        fs::read(fixture.root.join("alpha/api/notes/keep")).unwrap(),
        b"untracked\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("alpha/web/ignored")).unwrap(),
        b"ignored\n"
    );
    assert!(fixture.root.join("alpha/web/empty").is_dir());
    assert_eq!(snapshot(&fixture.tree.root().join("remotes")), remotes);
    let reset = snapshot(&fixture.root);
    fixture
        .reset(&[])
        .assert_success("already reset and disconnected");
    assert_eq!(snapshot(&fixture.root), reset);
}

#[test]
fn all_collision_kinds_refuse_before_the_other_repository_changes() {
    for kind in [
        "file",
        "ignored file",
        "empty directory",
        "ignored child",
        "empty child in tracked directory",
        "ancestor",
    ] {
        let fixture = Fixture::new();
        fixture.feature("api");
        if kind == "empty child in tracked directory" {
            fixture.commit("alpha/web", &["incoming/tracked"]);
            fixture.git("alpha/web", &["push", "-qu", "origin", "alpha:feature"]);
        }
        fixture.publish_main(
            "web",
            "trunk",
            &[if kind == "ancestor" {
                "incoming/child"
            } else {
                "incoming"
            }],
        );
        fixture.write("projects/web/.git/info/exclude", b"/incoming\n");
        match kind {
            "file" => {
                fixture.write("projects/web/.git/info/exclude", b"");
                fixture.write("alpha/web/incoming", b"keep");
            }
            "empty directory" => {
                fs::create_dir(fixture.root.join("alpha/web/incoming")).expect("empty directory")
            }
            "empty child in tracked directory" => {
                fs::create_dir(fixture.root.join("alpha/web/incoming/empty"))
                    .expect("empty directory")
            }
            "ignored child" => fixture.write("alpha/web/incoming/child", b"keep"),
            _ => fixture.write("alpha/web/incoming", b"keep"),
        }
        let before = snapshot(&fixture.root);
        for flags in [&[][..], &["--dry-run"][..]] {
            let report = fixture.refused(flags);
            assert_eq!(
                report["repos"][0]["status"], "unattempted",
                "{kind}: {report}"
            );
            assert_eq!(report["repos"][1]["status"], "refused", "{kind}: {report}");
            assert!(
                report["repos"][1]["error"]
                    .as_str()
                    .unwrap()
                    .contains("would be overwritten"),
                "{kind}: {report}"
            );
            assert_eq!(snapshot(&fixture.root), before, "{kind}");
        }
    }
}

#[test]
fn other_preflight_refusals_also_leave_every_repository_untouched() {
    for (case, expected) in [
        ("unpublished", "unpublished"),
        ("tracked edit", "tracked changes"),
        ("staged edit", "tracked changes"),
        ("missing", "unsafe worktree"),
        ("wrong branch", "expected the worktree"),
        ("detached", "expected the worktree"),
        ("active operation", "Git operation"),
        ("missing target", "show-ref"),
        ("wrong source", "unsafe worktree"),
    ] {
        let fixture = Fixture::new();
        fixture.feature("api");
        match case {
            "unpublished" => {
                fixture.commit("alpha/web", &["unpublished"]);
            }
            "tracked edit" => fixture.write("alpha/web/README", b"edited\n"),
            "staged edit" => {
                fixture.write("alpha/web/README", b"edited\n");
                fixture.git("alpha/web", &["add", "README"]);
            }
            "missing" => fs::rename(fixture.root.join("alpha/web"), fixture.root.join("away"))
                .expect("move worktree"),
            "wrong branch" => {
                fixture.git("alpha/web", &["switch", "-qc", "wrong"]);
            }
            "detached" => {
                fixture.git("alpha/web", &["switch", "-q", "--detach"]);
            }
            "active operation" => {
                let git_dir = fixture.git("alpha/web", &["rev-parse", "--absolute-git-dir"]);
                fs::write(PathBuf::from(git_dir).join("MERGE_HEAD"), b"operation\n")
                    .expect("operation marker");
            }
            "missing target" => {
                fixture.git(
                    "alpha/web",
                    &["update-ref", "-d", "refs/remotes/origin/trunk"],
                );
            }
            "wrong source" => {
                let pointer = fs::read(fixture.root.join("alpha/api/.git")).expect("api pointer");
                fixture.write("alpha/web/.git", &pointer);
            }
            _ => unreachable!(),
        }
        let before = snapshot(&fixture.root);
        let report = fixture.refused(&[]);
        assert_eq!(
            report["repos"][0]["status"], "unattempted",
            "{case}: {report}"
        );
        assert!(
            report["repos"][1]["error"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{case}: {report}"
        );
        assert_eq!(snapshot(&fixture.root), before, "{case}");
    }
}

#[test]
fn reports_completed_work_when_git_detects_a_late_collision() {
    let fixture = Fixture::new();
    fixture.feature("api");
    let web_before = fixture.feature("web");
    let api_main = fixture.publish_main("api", "main", &["incoming"]);
    fixture.publish_main("web", "trunk", &["incoming"]);
    fixture.write("projects/web/.git/info/exclude", b"/incoming\n");
    let admin = fixture.tree.root().join("calls/private-admin");
    stand_in_git(
        &fixture.tree,
        &format!(
            "case \"${{8-}}:$(pwd)\" in\n\
           checkout:*/alpha/web) printf 'late ignored file\\n' > incoming; printf '%s' \"$GIT_DIR\" >'{}';;\n\
         esac\n\
         exec git \"$@\"",
            admin.display()
        ),
    );
    let ended = fixture.reset(&[]);
    ended.assert_reported("partial reset");
    let report: Value = serde_json::from_str(&ended.stdout).expect("partial report");
    assert_eq!(report["aborted"], false);
    assert_eq!(report["success"], false);
    assert_eq!(report["repos"][0]["status"], "reset");
    assert_eq!(report["repos"][1]["status"], "tree-update-failed");
    assert_eq!(fixture.git("alpha/api", &["rev-parse", "HEAD"]), api_main);
    assert_eq!(fixture.tracking("alpha/api"), [None, None]);
    assert_eq!(fixture.git("alpha/web", &["rev-parse", "HEAD"]), web_before);
    assert!(fixture.tracking("alpha/web").iter().all(Option::is_some));
    let admin = PathBuf::from(fs::read_to_string(admin).expect("recorded private admin"));
    assert!(!admin.exists(), "private admin leaked: {admin:?}");
    assert_eq!(
        fs::read(fixture.root.join("alpha/web/incoming")).unwrap(),
        b"late ignored file\n"
    );
}

#[test]
fn retains_attachment_in_a_reftable_repository() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("[[project_repository]]\nname = \"api\"\n")
        .remote("api", vec![spec(&["seed"])])
        .build()
        .expect("workspace with a local fixture remote")
        .root;
    let fixture = Fixture { tree, root };
    fixture.git(
        ".",
        &[
            "clone",
            "--quiet",
            "--ref-format=reftable",
            "../remotes/api.git",
            "projects/api",
        ],
    );
    fixture
        .git_port()
        .add_worktree(
            &fixture.root.join("projects/api"),
            &fixture.root.join("alpha/api"),
            "alpha",
            "origin/main",
        )
        .expect("reftable worktree");
    fixture.feature("api");
    let target = fixture.publish_main("api", "main", &["incoming"]);
    let ended = fixture.reset(&[]);
    assert_eq!(ended.termination.exit_code(), 0, "{}", ended.stdout);
    assert_eq!(
        fixture.git("alpha/api", &["branch", "--show-current"]),
        "alpha"
    );
    assert_eq!(fixture.git("alpha/api", &["rev-parse", "HEAD"]), target);
    assert_eq!(fixture.tracking("alpha/api"), [None, None]);
}

#[test]
fn never_replaces_a_branch_tip_that_changes_as_the_ref_is_written() {
    let fixture = Fixture::new();
    let before = fixture.feature("api");
    fixture.publish_main("api", "main", &["incoming"]);
    stand_in_git(
        &fixture.tree,
        "case \"${8-}:$(pwd)\" in\n\
           update-ref:*/alpha/api) git update-ref refs/heads/alpha refs/remotes/origin/feature^;;\n\
         esac\n\
         exec git \"$@\"",
    );
    let ended = fixture.reset(&[]);
    ended.assert_reported("stale ref");
    let report: Value = serde_json::from_str(&ended.stdout).expect("partial report");
    assert_eq!(report["repos"][0]["status"], "ref-update-failed");
    assert_eq!(report["repos"][1]["status"], "unattempted");
    assert_eq!(
        fixture.git("alpha/api", &["rev-parse", "refs/heads/alpha"]),
        fixture.git("alpha/api", &["rev-parse", &format!("{before}^")])
    );
    assert_eq!(
        fixture.git("alpha/api", &["branch", "--show-current"]),
        "alpha"
    );
    assert!(fixture.tracking("alpha/api").iter().all(Option::is_some));
    assert_eq!(
        fs::read(fixture.root.join("alpha/api/incoming")).unwrap(),
        b"fixture\n"
    );
}

#[test]
fn keeps_branch_ownership_when_another_worktree_attempts_to_attach_at_update_ref() {
    let fixture = Fixture::new();
    let old = fixture.feature("api");
    let beta = fixture.git("beta/api", &["rev-parse", "HEAD"]);
    let target = fixture.publish_main("api", "main", &["incoming"]);
    let attempted = fixture.tree.root().join("calls/branch-attachment");
    stand_in_git(
        &fixture.tree,
        &format!(
            "case \"${{8-}}:$(pwd)\" in\n\
           update-ref:*/alpha/api)\n\
             git -C ../../beta/api switch -q alpha >'{}' 2>&1 && exit 91;;\n\
         esac\n\
         exec git \"$@\"",
            attempted.display(),
        ),
    );

    fixture
        .reset(&[])
        .assert_success("reset retains branch ownership");
    let refusal = fs::read_to_string(attempted).expect("the competing checkout ran");
    assert!(refusal.contains("alpha/api"), "{refusal}");
    assert_eq!(
        fixture.git("alpha/api", &["branch", "--show-current"]),
        "alpha"
    );
    assert_eq!(fixture.git("alpha/api", &["rev-parse", "HEAD"]), target);
    assert_ne!(old, target);
    assert_eq!(
        fixture.git("beta/api", &["branch", "--show-current"]),
        "beta"
    );
    assert_eq!(fixture.git("beta/api", &["rev-parse", "HEAD"]), beta);
}

#[test]
fn aborts_the_prepared_transaction_if_a_second_worktree_forcibly_attached() {
    let fixture = Fixture::new();
    let old = fixture.feature("api");
    fixture.publish_main("api", "main", &["incoming"]);
    stand_in_git(
        &fixture.tree,
        "case \"${8-}:$(pwd)\" in\n\
           update-ref:*/alpha/api) git -C ../../beta/api switch -q --ignore-other-worktrees alpha || exit 91;;\n\
         esac\n\
         exec git \"$@\"",
    );
    let ended = fixture.reset(&[]);
    ended.assert_reported("duplicate branch holder");
    let report: Value = serde_json::from_str(&ended.stdout).expect("partial report");
    assert_eq!(
        report["repos"][0]["status"], "ref-update-failed",
        "{report}"
    );
    assert_eq!(report["repos"][1]["status"], "unattempted", "{report}");
    assert_eq!(
        fixture.git("beta/api", &["branch", "--show-current"]),
        "alpha"
    );
    assert_eq!(fixture.git("beta/api", &["rev-parse", "HEAD"]), old);
    assert_eq!(
        fs::read(fixture.root.join("beta/api/feature-only")).unwrap(),
        b"fixture\n"
    );
    assert!(fixture.tracking("alpha/api").iter().all(Option::is_some));
}

#[test]
fn missing_target_blob_in_second_repository_refuses_preview_and_apply_without_writes() {
    let fixture = Fixture::new();
    fixture.feature("api");
    fixture.publish_main("api", "main", &["present"]);
    fixture.git("projects/web", &["config", "fetch.unpackLimit", "100"]);
    fixture.publish_main("web", "trunk", &["missing"]);
    let oid = fixture.git(
        "projects/web",
        &["rev-parse", "refs/remotes/origin/trunk:missing"],
    );
    let loose = fixture
        .root
        .join("projects/web/.git/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    fs::remove_file(loose).expect("remove the fixture's loose blob");
    fixture.git(
        "projects/web",
        &["config", "remote.origin.promisor", "true"],
    );
    let before = snapshot(&fixture.root);
    for flags in [&["--dry-run"][..], &[][..]] {
        let report = fixture.refused(flags);
        assert_eq!(report["repos"][0]["status"], "unattempted", "{report}");
        let error = report["repos"][1]["error"].as_str().unwrap();
        assert!(
            error.contains("target blob") && error.contains("missing"),
            "{report}"
        );
        assert_eq!(snapshot(&fixture.root), before);
    }
}

#[test]
fn preflight_does_not_run_a_configured_clean_or_process_filter() {
    for kind in ["clean", "process"] {
        let fixture = Fixture::new();
        fixture.feature("api");
        let web = fixture.root.join("alpha/web");
        let record = fixture.tree.root().join("calls/record-filter");
        let program = fixture.tree.root().join("bin/record-filter");
        fixture
            .tree
            .executable(
                &program,
                &format!(
                    "#!/bin/sh\nprintf 'ran\\n' >>'{}'\n{}\n",
                    record.display(),
                    if kind == "clean" { "cat" } else { "exit 1" },
                ),
            )
            .expect("recording filter program");
        fixture.commit("alpha/web", &["keep"]);
        fixture.write("alpha/web/.gitattributes", b"README filter=record\n");
        fixture.git("alpha/web", &["add", ".gitattributes"]);
        fixture.git("alpha/web", &["commit", "-qm", "name a filter"]);
        fixture.git("alpha/web", &["push", "-qu", "origin", "alpha:feature"]);
        fixture.git(
            "alpha/web",
            &[
                "config",
                &format!("filter.record.{kind}"),
                program.to_str().unwrap(),
            ],
        );
        fixture.write("alpha/web/README", b"dirty file\n");
        let before = snapshot(&fixture.root);
        for flags in [&["--dry-run"][..], &[][..]] {
            let report = fixture.refused(flags);
            assert_eq!(report["repos"][0]["status"], "unattempted");
            let error = report["repos"][1]["error"].as_str().unwrap();
            assert!(
                error.contains("Git filter") && error.contains("README"),
                "{report}"
            );
            assert!(!record.exists(), "{kind} ran");
            assert_eq!(snapshot(&fixture.root), before);
        }
        // Confirm Git can actually start this filter when asked to convert the configured path.
        let _ = fixture
            .git_port()
            .run(&web, &["hash-object", "--path=README", "README"]);
        assert_eq!(fs::read(&record).unwrap(), b"ran\n");
    }
}

#[test]
fn unused_global_filter_does_not_block_preview_or_reset() {
    let fixture = Fixture::new();
    fixture.feature("api");
    fixture.publish_main("api", "main", &["incoming"]);
    fixture.git(
        "projects/api",
        &[
            "config",
            "--global",
            "filter.lfs.process",
            "fixture-unused-filter",
        ],
    );
    fixture.git(
        "projects/api",
        &["config", "--global", "filter.lfs.required", "true"],
    );
    let before = snapshot(&fixture.root);
    fixture
        .reset(&["--dry-run"])
        .assert_success("unused filter preview");
    assert_eq!(snapshot(&fixture.root), before);
    fixture.reset(&[]).assert_success("unused filter reset");
}

#[test]
fn refuses_target_only_attributes_before_checkout_can_run_a_smudge_filter() {
    let fixture = Fixture::new();
    let record = fixture.tree.root().join("calls/target-filter");
    let program = fixture.tree.root().join("bin/target-filter");
    fixture
        .tree
        .executable(
            &program,
            &format!("#!/bin/sh\nprintf 'ran\\n' >>'{}'\ncat\n", record.display()),
        )
        .expect("recording filter program");
    fixture.feature("api");
    fixture
        .git_port()
        .push_to_remote(
            "web",
            &CommitSpec {
                branch: Some("trunk".to_owned()),
                files: vec![
                    (
                        ".gitattributes".to_owned(),
                        b"incoming filter=record\n".to_vec(),
                    ),
                    ("incoming".to_owned(), b"new file\n".to_vec()),
                ],
                ..spec(&[])
            },
        )
        .expect("target commit with attributes");
    fixture.git("projects/web", &["fetch", "-q", "origin"]);
    fixture.git(
        "alpha/web",
        &["config", "filter.record.smudge", program.to_str().unwrap()],
    );
    let before = snapshot(&fixture.root);
    for flags in [&["--dry-run"][..], &[][..]] {
        let report = fixture.refused(flags);
        assert_eq!(report["repos"][0]["status"], "unattempted");
        let error = report["repos"][1]["error"].as_str().unwrap();
        assert!(
            error.contains("Git filter") && error.contains("incoming"),
            "{report}"
        );
        assert!(!record.exists());
        assert_eq!(snapshot(&fixture.root), before);
    }
}

#[test]
fn older_git_is_refused_before_repository_probes() {
    let fixture = Fixture::new();
    let calls = fixture.tree.root().join("calls/old-git");
    stand_in_git(
        &fixture.tree,
        &format!(
            "printf '%s\\n' \"$*\" >>'{}'\n\
         case \"$*\" in\n\
           '--no-lazy-fetch --version') printf 'unknown option: --no-lazy-fetch\\n' >&2; exit 129;;\n\
           --version) printf 'git version 2.43.0\\n';;\n\
           *) exit 92;;\n\
         esac",
            calls.display(),
        ),
    );
    let before = snapshot(&fixture.root);
    let report = fixture.refused(&["--dry-run"]);
    assert!(
        report["repos"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Git 2.45 or newer")
    );
    assert_eq!(report["repos"][2]["status"], "skipped-pinned");
    assert_eq!(fs::read(&calls).unwrap(), b"--no-lazy-fetch --version\n");
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn branch_update_is_refused_if_main_or_the_publication_witness_changes() {
    for changed in [
        "git update-ref -d refs/remotes/origin/feature",
        "git update-ref refs/remotes/origin/feature refs/remotes/origin/feature^",
        "git symbolic-ref refs/remotes/origin/feature refs/heads/local-published",
        "git update-ref refs/remotes/origin/main refs/remotes/origin/main^",
    ] {
        let fixture = Fixture::new();
        let old = fixture.feature("api");
        fixture.git("alpha/api", &["branch", "local-published", &old]);
        fixture.publish_main("api", "main", &["incoming"]);
        stand_in_git(
            &fixture.tree,
            &format!(
                "case \"${{8-}}:$(pwd)\" in\n\
                   update-ref:*/alpha/api) {changed} || exit 91;;\n\
                 esac\n\
                 exec git \"$@\"",
            ),
        );
        let ended = fixture.reset(&[]);
        ended.assert_reported(changed);
        let report: Value = serde_json::from_str(&ended.stdout).expect("partial report");
        assert_eq!(
            report["repos"][0]["status"], "ref-update-failed",
            "{changed}: {report}"
        );
        assert_eq!(
            report["repos"][1]["status"], "unattempted",
            "{changed}: {report}"
        );
        assert_eq!(
            fixture.git("alpha/api", &["rev-parse", "refs/heads/alpha"]),
            old,
            "{changed}"
        );
        assert!(
            fixture.tracking("alpha/api").iter().all(Option::is_some),
            "{changed}"
        );
    }
}
