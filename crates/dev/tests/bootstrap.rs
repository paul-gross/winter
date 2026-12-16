//! `scripts/bootstrap-tools.sh`, run against local archives through a stand-in `curl`: no network, and nothing
//! written outside a scratch directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const VERSION: &str = "0.8.4";
const TARGETS: [&str; 4] = [
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

fn executable(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn sh(script: &str, dir: &Path) -> String {
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

struct Fixture {
    _scratch: tempfile::TempDir,
    repo: PathBuf,
    marker: PathBuf,
    bin: PathBuf,
    /// The digest of each target's archive, as dev-tools.env spells the key's target.
    digests: Vec<(String, String)>,
}

/// A checkout holding the real script, and a release archive per target whose `cargo-about` leaves a marker
/// whenever it runs. A stand-in `curl` serves the archives by their file name.
fn fixture() -> Fixture {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("scripts")).unwrap();
    fs::copy(
        real.join("scripts/bootstrap-tools.sh"),
        repo.join("scripts/bootstrap-tools.sh"),
    )
    .unwrap();

    let marker = dir.join("ran");
    let mut digests = Vec::new();
    for target in TARGETS {
        let release = format!("cargo-about-{VERSION}-{target}");
        executable(
            &dir.join("build").join(&release).join("cargo-about"),
            &format!(
                "#!/bin/sh\necho ran >> '{}'\necho 'cargo-about {VERSION}'\n",
                marker.display()
            ),
        );
        let digest = sh(
            &format!(
                "mkdir -p served && tar -czf served/{release}.tar.gz -C build {release} && \
                 (sha256sum served/{release}.tar.gz 2>/dev/null || shasum -a 256 served/{release}.tar.gz) | cut -d' ' -f1"
            ),
            dir,
        );
        digests.push((
            target.to_uppercase().replace('-', "_"),
            digest.trim().to_owned(),
        ));
    }
    let bin = dir.join("bin");
    executable(
        &bin.join("curl"),
        &format!(
            "#!/bin/sh\nwhile [ \"$1\" != -o ]; do shift; done\ncp '{}'/\"$(basename \"$3\")\" \"$2\"\n",
            dir.join("served").display()
        ),
    );
    Fixture {
        _scratch: scratch,
        repo,
        marker,
        bin,
        digests,
    }
}

impl Fixture {
    fn pin(&self, digest: impl Fn(&str) -> String) {
        let mut pins = format!("CARGO_ABOUT_VERSION={VERSION}\n");
        for (target, real) in &self.digests {
            pins += &format!("CARGO_ABOUT_SHA256_{target}={}\n", digest(real));
        }
        fs::write(self.repo.join("dev-tools.env"), pins).unwrap();
    }

    fn bootstrap(&self) -> Output {
        Command::new("bash")
            .arg(self.repo.join("scripts/bootstrap-tools.sh"))
            .env(
                "PATH",
                format!("{}:/usr/local/bin:/usr/bin:/bin", self.bin.display()),
            )
            .output()
            .unwrap()
    }

    fn installed(&self) -> PathBuf {
        self.repo.join(".tools/bin/cargo-about")
    }
}

#[test]
fn a_bad_digest_is_rejected_before_the_tool_is_unpacked_or_run() {
    let fixture = fixture();
    fixture.pin(|_| "ab".repeat(32));

    let out = fixture.bootstrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("checksum mismatch"), "{stderr}");
    assert!(!fixture.marker.exists(), "the unverified tool ran");
    assert!(
        !fixture.installed().exists(),
        "the unverified tool was installed"
    );
}

#[test]
fn a_pinned_digest_installs_the_tool_and_a_rerun_reuses_it() {
    let fixture = fixture();
    fixture.pin(str::to_owned);

    let out = fixture.bootstrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fixture.installed().is_file());
    assert!(String::from_utf8_lossy(&out.stdout).contains("checksum verified"));

    let out = fixture.bootstrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("reusing cargo-about"));

    // A changed pin no longer matches what was installed, so the next run verifies again and refuses.
    fixture.pin(|_| "cd".repeat(32));
    let out = fixture.bootstrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));
}
