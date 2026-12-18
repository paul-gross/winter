//! `scripts/bootstrap-tools.sh`, run against local archives through a stand-in `curl`: no network, and nothing
//! written outside a scratch directory.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Each bootstrapped tool: its pin prefix, name, archive suffix, and the path of its binary inside the archive.
const TOOLS: [(&str, &str, &str); 2] = [
    ("CARGO_ABOUT", "cargo-about", "tar.gz"),
    ("CARGO_DIST", "dist", "tar.xz"),
];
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
    digests: Vec<(&'static str, String, String)>,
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
    for (prefix, binary, suffix) in TOOLS {
        for target in TARGETS {
            // cargo-about unpacks `cargo-about-<version>-<target>/cargo-about`, cargo-dist `cargo-dist-<target>/dist`.
            let release = if binary == "dist" {
                format!("cargo-dist-{target}")
            } else {
                format!("cargo-about-{VERSION}-{target}")
            };
            let banner = if binary == "dist" {
                "cargo-dist"
            } else {
                "cargo-about"
            };
            executable(
                &dir.join("build").join(&release).join(binary),
                &format!(
                    "#!/bin/sh\necho {binary} >> '{}'\necho '{banner} {VERSION}'\n",
                    marker.display()
                ),
            );
            let flag = if suffix == "tar.xz" { "J" } else { "z" };
            let digest = sh(
                &format!(
                    "mkdir -p served && tar -c{flag}f served/{release}.{suffix} -C build {release} && \
                     (sha256sum served/{release}.{suffix} 2>/dev/null || shasum -a 256 served/{release}.{suffix}) | cut -d' ' -f1"
                ),
                dir,
            );
            digests.push((
                prefix,
                target.to_uppercase().replace('-', "_"),
                digest.trim().to_owned(),
            ));
        }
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
        let mut pins = format!("CARGO_ABOUT_VERSION={VERSION}\nCARGO_DIST_VERSION={VERSION}\n");
        for (prefix, target, real) in &self.digests {
            pins += &format!("{prefix}_SHA256_{target}={}\n", digest(real));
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

    fn installed(&self, binary: &str) -> PathBuf {
        self.repo.join(".tools/bin").join(binary)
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
    for (_, binary, _) in TOOLS {
        assert!(
            !fixture.installed(binary).exists(),
            "the unverified {binary} was installed"
        );
    }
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
    for (_, binary, _) in TOOLS {
        assert!(fixture.installed(binary).is_file(), "{binary}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("installed cargo-about") && stdout.contains("installed cargo-dist"));
    assert!(stdout.contains("checksum verified"));

    let out = fixture.bootstrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("reusing cargo-about") && stdout.contains("reusing cargo-dist"));

    // A changed pin no longer matches what was installed, so the next run verifies again and refuses.
    fixture.pin(|_| "cd".repeat(32));
    let out = fixture.bootstrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));
}

#[test]
fn a_bad_digest_of_one_tool_rejects_it_before_it_is_unpacked_or_run() {
    let fixture = fixture();
    fixture.pin(|real| real.to_owned());
    let pins = fs::read_to_string(fixture.repo.join("dev-tools.env")).unwrap();
    let tampered: String = pins
        .lines()
        .map(|line| match line.split_once('=') {
            Some((key, _)) if key.starts_with("CARGO_DIST_SHA256_") => {
                format!("{key}={}\n", "ab".repeat(32))
            }
            _ => format!("{line}\n"),
        })
        .collect();
    fs::write(fixture.repo.join("dev-tools.env"), tampered).unwrap();

    let out = fixture.bootstrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("checksum mismatch for cargo-dist"),
        "{stderr}"
    );
    assert!(!fixture.installed("dist").exists());
    let ran = fs::read_to_string(&fixture.marker).unwrap_or_default();
    assert!(
        !ran.contains("dist"),
        "the unverified cargo-dist ran: {ran}"
    );
}
