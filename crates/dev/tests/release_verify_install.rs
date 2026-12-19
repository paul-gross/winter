//! `scripts/release-verify-install.sh`, run in a scratch checkout with a stand-in `curl` serving local files, a
//! stand-in launcher archive and a stand-in for the install probe, which `release_install.rs` tests. Nothing reaches the
//! network, and a launcher or probe that ran has left a line in `calls/`.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use winter_workspace_test_support::{Exit, Observation, TempTree, invoke};

const OFFICIAL: &str = "c5xlabs/winter-workspace";
const FORK: &str = "Example/Workspace-Fork";
const FORK_LOWER: &str = "example/workspace-fork";
const TAG: &str = "v0.1.0-rc.1";
const TARGET: &str = "aarch64-apple-darwin";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const LAUNCHER: &str =
    "https://github.com/c5xlabs/winter/releases/download/v1.9.0/winter-aarch64-apple-darwin.tar.xz";

struct Published {
    tree: TempTree,
    repository: &'static str,
    /// The digest the verification handed over.
    digest: String,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Published {
    fn new(repository: &'static str) -> Self {
        let tree = TempTree::new().expect("a tree");
        let root = tree.root().to_path_buf();
        let shown = root.display().to_string();
        let real =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/release-verify-install.sh");
        let scripts = root.join("bin/repo/scripts");
        tree.executable(
            &scripts.join("release-verify-install.sh"),
            &std::fs::read_to_string(real).unwrap(),
        )
        .unwrap();
        tree.executable(
            &scripts.join("release-install.sh"),
            &format!(
                "#!/bin/sh\nwinter=$1; shift\n\
                 echo \"probe $(\"$winter\" --version) $1 $2 $(cat \"$3\") $4 $5\" >> '{shown}/calls/probe'\n\
                 [ ! -f '{shown}/bin/probe-fails' ] || {{ echo 'release-install: the step: the reason' >&2; exit 1; }}\n\
                 echo 'launcher=winter 1.9.0'\necho 'direct=pass'\n"
            ),
        )
        .unwrap();
        tree.executable(
            &root
                .join("bin/staging")
                .join(format!("winter-{TARGET}/winter")),
            &format!("#!/bin/sh\necho launched >> '{shown}/calls/launcher'\necho winter-1.9.0\n"),
        )
        .unwrap();
        tree.executable(
            &root.join("bin/curl"),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{shown}/calls/curl'\n\
                 for url; do [ \"$previous\" = --output ] && out=$url; previous=$url; done\n\
                 file='{shown}/bin/served/'$(echo \"$url\" | tr '/:' '__')\n\
                 [ -f \"$file\" ] || {{ echo 'curl: (22) 404' >&2; exit 22; }}\ncat \"$file\" > \"$out\"\n"
            ),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("bin/served")).unwrap();
        let mut pack = tree.invocation(Path::new("/bin/sh"));
        pack.args = vec![
            "-c".into(),
            "tar -cJf \"$1\" -C \"$2\" \"$3\"".into(),
            "pack".into(),
            root.join("bin/launcher.tar.xz").into(),
            root.join("bin/staging").into(),
            format!("winter-{TARGET}").into(),
        ];
        assert_eq!(invoke(pack).expect("tar runs").exit, Exit::Code(0));
        let launcher = std::fs::read(root.join("bin/launcher.tar.xz")).unwrap();
        let published = Published {
            tree,
            repository,
            digest: sha256(b"the archive"),
        };
        published.pin(&sha256(&launcher));
        published.serve(LAUNCHER, &launcher);
        published.serve(&published.archive(), b"the archive");
        published
    }

    fn archive(&self) -> String {
        format!(
            "https://github.com/{}/releases/download/{TAG}/winter-workspace-{TARGET}.tar.xz",
            self.repository.to_lowercase()
        )
    }

    fn path(&self, file: &str) -> PathBuf {
        self.tree.root().join(file)
    }

    fn pin(&self, digest: &str) {
        std::fs::write(
            self.path("bin/repo/dev-tools.env"),
            format!(
                "CARGO_DIST_VERSION=0.0.1\nWINTER_VERSION=1.9.0\n\
                 WINTER_SHA256_AARCH64_APPLE_DARWIN={digest}\n"
            ),
        )
        .unwrap();
    }

    fn serve(&self, url: &str, bytes: &[u8]) {
        let name = url.replace(['/', ':'], "_");
        std::fs::write(self.path("bin/served").join(name), bytes).unwrap();
    }

    fn run(&self) -> Observation {
        let mut invocation = self.tree.invocation(Path::new("/bin/sh"));
        invocation.args = vec![
            self.path("bin/repo/scripts/release-verify-install.sh")
                .into(),
            TARGET.into(),
            TAG.into(),
            self.digest.clone().into(),
        ];
        let summary = self.path("calls/summary").display().to_string();
        for (key, value) in [
            ("GITHUB_REPOSITORY", self.repository),
            ("GITHUB_SHA", COMMIT),
            ("GITHUB_STEP_SUMMARY", &summary),
        ] {
            invocation.env.set(key, value);
        }
        let observed = invoke(invocation).expect("the script runs");
        let tmp: Vec<_> = std::fs::read_dir(self.path("tmp")).unwrap().collect();
        assert!(tmp.is_empty(), "a temporary directory was left behind");
        observed
    }

    fn calls(&self, name: &str) -> String {
        std::fs::read_to_string(self.path("calls").join(name)).unwrap_or_default()
    }

    /// The script fails with `detail`, in its one line and in the summary, before anything runs.
    fn stops(&self, detail: &str) {
        let observed = self.run();
        let stderr = String::from_utf8_lossy(&observed.stderr).into_owned();
        assert_eq!(observed.exit, Exit::Code(1), "{stderr}");
        let repository = self.repository.to_lowercase();
        let start = format!("release-verify: install: {repository} {TAG}: {TARGET}: ");
        assert!(stderr.starts_with(&start), "{stderr}");
        assert!(stderr.contains(detail), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert_eq!(self.calls("launcher"), "", "the launcher ran");
        assert_eq!(self.calls("probe"), "", "the probe ran");
        let summary = self.calls("summary");
        assert!(
            summary.starts_with(&format!("### Clean install: {TARGET}: failed\n")),
            "{summary}"
        );
        assert!(
            summary.contains(&stderr) && summary.contains(COMMIT),
            "{summary}"
        );
    }
}

#[test]
fn a_verified_release_is_installed_through_the_pinned_launcher_and_recorded() {
    for (repository, rehearsal) in [
        (OFFICIAL, " ".to_owned()),
        (FORK, format!("--rehearsal-repo {FORK_LOWER}")),
    ] {
        let published = Published::new(repository);

        let observed = published.run();

        assert_eq!(
            observed.exit,
            Exit::Code(0),
            "{}",
            String::from_utf8_lossy(&observed.stderr)
        );
        assert_eq!(
            published.calls("probe"),
            format!("probe winter-1.9.0 0.1.0-rc.1 {TARGET} the archive {rehearsal}\n")
        );
        assert_eq!(
            published.calls("summary"),
            format!(
                "### Clean install: {TARGET}: passed\n\n```text\nlauncher=winter 1.9.0\ndirect=pass\n```\n\n"
            )
        );
        let urls: Vec<String> = published
            .calls("curl")
            .lines()
            .map(|call| call.rsplit(' ').next().unwrap().to_owned())
            .collect();
        assert_eq!(urls, [LAUNCHER.to_owned(), published.archive()]);
    }
}

#[test]
fn a_launcher_that_does_not_match_its_pin_never_runs() {
    for pin in ["ab".repeat(32), "short".to_owned(), String::new()] {
        let published = Published::new(OFFICIAL);
        published.pin(&pin);
        published.stops("dev-tools.env");
        assert_eq!(published.calls("curl").lines().count(), 1);
    }
}

#[test]
fn an_archive_that_is_not_the_verified_one_stops_the_target_before_the_launcher_runs() {
    let published = Published::new(OFFICIAL);
    published.serve(&published.archive(), b"another archive");
    published.stops("the verified release");

    // What a verification without this target's digest hands over.
    let mut published = Published::new(OFFICIAL);
    published.digest = String::new();
    published.stops("no SHA-256 digest");
}

#[test]
fn a_failed_download_stops_the_target() {
    for url in [LAUNCHER.to_owned(), Published::new(FORK).archive()] {
        let published = Published::new(FORK);
        std::fs::remove_file(
            published
                .path("bin/served")
                .join(url.replace(['/', ':'], "_")),
        )
        .unwrap();
        published.stops(&format!("cannot download {url}"));
    }
}

#[test]
fn a_failed_probe_fails_the_target_and_names_the_release() {
    let published = Published::new(FORK);
    std::fs::write(published.path("bin/probe-fails"), "").unwrap();

    let observed = published.run();

    assert_eq!(observed.exit, Exit::Code(1));
    assert_eq!(
        String::from_utf8_lossy(&observed.stderr),
        "release-install: the step: the reason\n"
    );
    let summary = published.calls("summary");
    for line in [
        format!("### Clean install: {TARGET}: failed"),
        "release-install: the step: the reason".to_owned(),
        format!("repository={FORK_LOWER}"),
        format!("tag={TAG}"),
        format!("commit={COMMIT}"),
    ] {
        assert!(summary.lines().any(|l| l == line), "{line}: {summary}");
    }
}

/// The other tests start the scripts through a shell or copy them, and neither needs the committed mode.
#[test]
fn every_script_is_executable_as_the_workflows_and_the_other_scripts_start_it() {
    use std::os::unix::fs::PermissionsExt;

    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let mut seen = 0;
    for entry in std::fs::read_dir(scripts).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "sh") {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{} is not executable", path.display());
            seen += 1;
        }
    }
    assert!(seen > 0, "scripts/ holds no script");
}
