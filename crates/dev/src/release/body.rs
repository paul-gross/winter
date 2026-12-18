//! `cargo dev release body <tag>`: puts the install instructions of a published release on its page.
//!
//! cargo-dist writes a Homebrew hint for a tap that is not published. This replaces the hint with the launcher's
//! install command and leaves every other byte of the page alone. It reads and edits the one release of `tag` in the
//! repository that received the tag push, and edits nothing when the instructions are already there. A failure is one
//! line, `release-body: <step>: <detail>`.

use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};

use semver::Version;
use serde_json::{Value, json};

use super::{Env, OFFICIAL, cargo_metadata, parse_tag, release_repository};
use crate::architecture::CLI;

/// The heading of cargo-dist's hint, under its `## Install <package> <version>`.
const HINT: &str = "### Install prebuilt binaries via Homebrew";

/// Edits the release of `tag` and returns 1 when a step failed, and 0 otherwise.
pub(crate) fn body(tag: &str, cargo: &Path, env: Env, root: &Path, err: &mut dyn Write) -> u8 {
    match edit(tag, cargo, env, root) {
        Ok(()) => 0,
        Err((step, detail)) => {
            let detail = detail.trim().replace('\n', "\\n").replace('\r', "\\r");
            let _ = writeln!(err, "release-body: {step}: {detail}");
            1
        }
    }
}

fn edit(tag: &str, cargo: &Path, env: Env, root: &Path) -> Result<(), (&'static str, String)> {
    let version = parse_tag(tag).ok_or_else(|| {
        (
            "tag-format",
            format!("`{tag}` is not vX.Y.Z or vX.Y.Z-rc.N"),
        )
    })?;
    let repository = cargo_metadata(cargo, root)
        .and_then(|metadata| release_repository(tag, &version, &metadata, env))
        .map_err(|e| ("repository", e))?;

    let (id, published) = read(&repository, tag).map_err(|e| ("read", e))?;
    let Some(rendered) =
        render(&published, &version, &repository).map_err(|e| ("instructions", e))?
    else {
        return Ok(());
    };
    let request = json!({ "body": rendered }).to_string();
    gh(
        &[
            "--method",
            "PATCH",
            &format!("repos/{repository}/releases/{id}"),
            "--input",
            "-",
        ],
        &request,
    )
    .map_err(|e| ("write", e))?;
    Ok(())
}

/// The id and body of the published release of `tag`.
fn read(repository: &str, tag: &str) -> Result<(u64, String), String> {
    let answer = gh(&[&format!("repos/{repository}/releases/tags/{tag}")], "")?;
    let release: Value = serde_json::from_slice(&answer)
        .map_err(|e| format!("cannot read the release as JSON: {e}"))?;
    if release["tag_name"].as_str() != Some(tag) {
        return Err(format!(
            "asked for {tag}, GitHub answered {}",
            release["tag_name"]
        ));
    }
    match (release["id"].as_u64(), release["body"].as_str()) {
        (Some(id), Some(body)) => Ok((id, body.to_owned())),
        _ => Err(format!("the release of {tag} has no id or no body")),
    }
}

/// Runs `gh api` with `input` on its stdin and answers its stdout.
fn gh(args: &[&str], input: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("gh")
        .args(["api", "--hostname", "github.com"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run gh: {e}"))?;
    // gh answers only after it has read its whole input. One that ends early says why on stderr.
    let sent = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input.as_bytes()));
    let output = child
        .wait_with_output()
        .map_err(|e| format!("cannot run gh: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh: {}: {}", output.status, stderr.trim()));
    }
    sent.map_err(|e| format!("cannot send the request to gh: {e}"))?;
    Ok(output.stdout)
}

/// `body` with the hint replaced, or `None` when it holds the instructions already. A body with neither is an
/// error: its page would tell nobody how to install the release.
fn render(body: &str, version: &Version, repository: &str) -> Result<Option<String>, String> {
    let instructions = instructions(version, repository);
    match hint(body, version)? {
        Some(hint) => Ok(Some(format!(
            "{}{instructions}{}",
            &body[..hint.start],
            &body[hint.end..]
        ))),
        None if body.replace("\r\n", "\n").contains(&instructions) => Ok(None),
        None => Err(format!(
            "the release body has neither `{HINT}` under `## Install {CLI} {version}` nor the install instructions"
        )),
    }
}

/// The bytes of the hint in `body`: from its heading to the end of its code block.
fn hint(body: &str, version: &Version) -> Result<Option<Range<usize>>, String> {
    let section = format!("## Install {CLI} {version}");
    let mut in_section = false;
    let mut start = None;
    // The run of backticks or tildes that opened the code block the line is in.
    let mut fence: Option<&str> = None;
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        offset += line.len();
        let text = line.trim_end();
        if let Some(open) = fence {
            if text.starts_with(open) && text.trim_start_matches(&open[..1]).is_empty() {
                fence = None;
                if let Some(start) = start {
                    return Ok(Some(start..offset));
                }
            }
            continue;
        }
        fence = opening_fence(text);
        if text.starts_with("# ") || text.starts_with("## ") {
            in_section = text == section;
        }
        if text.starts_with('#') && start.is_some() {
            break;
        }
        if in_section && text == HINT {
            start = Some(offset - line.len());
        }
    }
    match start {
        Some(_) => Err(format!("`{HINT}` has no complete code block")),
        None => Ok(None),
    }
}

fn opening_fence(line: &str) -> Option<&str> {
    ["`", "~"].into_iter().find_map(|mark| {
        let run = line.len() - line.trim_start_matches(mark).len();
        (run >= 3).then(|| &line[..run])
    })
}

/// How to install `version` from `repository`, in lower case. Only a rehearsal names a repository.
fn instructions(version: &Version, repository: &str) -> String {
    if repository == OFFICIAL {
        return format!(
            "### Install with winter\n\n```sh\nwinter install workspace {version}\n```\n"
        );
    }
    // `.` is the only character of a repository's name that a sed pattern reads as more than itself.
    let pattern = repository.replace('.', "\\.");
    format!(
        r#"### Rehearsal from {repository}

This candidate was published by a fork. Run these steps in one shell. Only the install reads from the fork, and it
keeps the release in a cache home of its own.

1. Install it. This prints the launcher's report, which must name `{repository}`. Stop if it ends in an error.

   ```sh
   reported_home=
   report=$(WINTER_WORKSPACE_RELEASE_REPO={repository} winter install workspace {version} 2>&1) &&
     reported_home=$(printf '%s\n' "$report" | sed -n 's|^winter: workspace rehearsal from {pattern}; XDG_CACHE_HOME=||p')
   printf '%s\n' "$report"
   : "${{reported_home:?not installed from {repository}}}"
   ```

2. Run it from the reported home, offline. It must print `winter-workspace {version}`. An error, such as a release
   missing from that home, fails the rehearsal.

   If `winter --help` lists `--offline`:

   ```sh
   XDG_CACHE_HOME="${{reported_home:?}}" winter --offline run workspace {version} -- --version
   ```

   With an earlier launcher, which always runs offline, select the version in a disposable project:

   ```sh
   (
     project=$(mktemp -d) && cd "$project" || exit 1
     trap 'cd / && rm -rf "$project"' EXIT
     printf '[versions]\nworkspace = "{version}"\n' >.winterrc
     export WINTER_OFFLINE=1
     XDG_CACHE_HOME="${{reported_home:?}}" winter workspace --version
   )
   ```
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HINTED: &str = "## Install winter-workspace 0.1.0\n\n\
        ### Install prebuilt binaries via Homebrew\n\n```sh\nbrew install x\n```\n";

    fn found(body: &str) -> Result<Option<String>, String> {
        hint(body, &Version::new(0, 1, 0)).map(|range| range.map(|range| body[range].to_owned()))
    }

    #[test]
    fn the_hint_ends_with_its_code_block() {
        let hint = "### Install prebuilt binaries via Homebrew\n\n```sh\nbrew install x\n```\n";
        for after in ["", "\n## Download\n", "Kept.\n", "\n### Other installer\n"] {
            let body = format!("Notes.\n\n{HINTED}{after}");
            assert_eq!(found(&body), Ok(Some(hint.to_owned())), "{after:?}");
        }
        let crlf = HINTED.replace('\n', "\r\n");
        assert_eq!(found(&crlf), Ok(Some(hint.replace('\n', "\r\n"))));
    }

    #[test]
    fn a_hint_outside_the_install_section_is_not_one() {
        for body in [
            String::new(),
            HINTED.replace("0.1.0", "0.2.0"),
            HINTED.replace("### Install", "## Other\n\n### Install"),
            format!("````md\n{HINTED}````\n"),
            format!("~~~\n{HINTED}~~~\n"),
        ] {
            assert_eq!(found(&body), Ok(None), "{body}");
        }
    }

    #[test]
    fn a_hint_without_a_complete_code_block_is_an_error() {
        for body in [
            HINTED.replace("```sh\nbrew install x\n```\n", ""),
            HINTED.replace(
                "```sh\nbrew install x\n```\n",
                "## Download\n\n```\nx\n```\n",
            ),
            HINTED.trim_end_matches("```\n").to_owned(),
        ] {
            assert!(found(&body).is_err(), "{body}");
        }
    }
}
