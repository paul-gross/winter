//! The generated release workflow and the workflows it calls, read as YAML and run as a model of GitHub's job rules:
//! which jobs run for a tag, given the jobs that fail. No test runs a workflow.
//!
//! The model follows GitHub: a job whose condition calls no status function also needs every job before it in the
//! chain, not only the ones it names, to have succeeded; `always()` lifts that.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use winter_workspace_dev::dist::{PLAN_BLOCKED, PLAN_CLEARED, PLAN_MARKER};
use yaml_rust2::{Yaml, YamlLoader};

const PUBLISH: [&str; 3] = [
    "custom-release-check",
    "custom-release-smoke",
    "custom-release-formula",
];
const POST_ANNOUNCE: [&str; 2] = ["custom-release-verify", "custom-release-body"];
const PLAN_CHECK: &str = "custom-release-check-plan";

fn text(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows")
        .join(format!("{name}.yml"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn workflow(name: &str) -> Yaml {
    YamlLoader::load_from_str(&text(name)).unwrap().remove(0)
}

/// The text of a scalar, or of each item of a list.
fn strings(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::String(one) => vec![one.clone()],
        Yaml::Array(items) => items.iter().flat_map(strings).collect(),
        _ => Vec::new(),
    }
}

/// The keys and text values of a mapping.
fn entries(value: &Yaml) -> BTreeMap<String, String> {
    value
        .as_hash()
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            (
                key.as_str().unwrap().to_owned(),
                value.as_str().unwrap_or("?").to_owned(),
            )
        })
        .collect()
}

fn pairs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// The jobs of a workflow by name.
fn jobs(workflow: &Yaml) -> Vec<(String, &Yaml)> {
    workflow["jobs"]
        .as_hash()
        .unwrap()
        .iter()
        .map(|(name, job)| (name.as_str().unwrap().to_owned(), job))
        .collect()
}

/// A condition being evaluated: `||`, `&&`, `!`, parentheses, `==`, `!=`, and the operands `value` knows.
struct Condition<'a> {
    tokens: Vec<String>,
    at: usize,
    value: &'a dyn Fn(&str) -> String,
}

impl<'a> Condition<'a> {
    fn holds(text: &str, value: &'a dyn Fn(&str) -> String) -> bool {
        let text = text.trim().trim_start_matches("${{").trim_end_matches("}}");
        let mut tokens = Vec::new();
        let mut rest = text.trim_start();
        while !rest.is_empty() {
            let length = if let Some(operator) = ["&&", "||", "==", "!="]
                .into_iter()
                .find(|o| rest.starts_with(o))
            {
                operator.len()
            } else if rest.starts_with(['!', '(', ')']) {
                1
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                quoted.find('\'').unwrap() + 2
            } else {
                // An operand, a call with its argument included.
                let mut depth = 0;
                rest.char_indices()
                    .find(|(_, c)| {
                        match c {
                            '(' => depth += 1,
                            ')' if depth == 0 => return true,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        depth == 0 && (c.is_whitespace() || "!=&|".contains(*c))
                    })
                    .map_or(rest.len(), |(index, _)| index)
            };
            tokens.push(rest[..length].to_owned());
            rest = rest[length..].trim_start();
        }
        let mut condition = Condition {
            tokens,
            at: 0,
            value,
        };
        let result = condition.any() == "true";
        assert_eq!(condition.at, condition.tokens.len(), "unread: {text}");
        result
    }

    fn take(&mut self, token: &str) -> bool {
        let found = self.tokens.get(self.at).is_some_and(|t| t == token);
        self.at += usize::from(found);
        found
    }

    fn any(&mut self) -> String {
        let mut result = self.all();
        while self.take("||") {
            let right = self.all();
            result = (result == "true" || right == "true").to_string();
        }
        result
    }

    fn all(&mut self) -> String {
        let mut result = self.equal();
        while self.take("&&") {
            let right = self.equal();
            result = (result == "true" && right == "true").to_string();
        }
        result
    }

    fn equal(&mut self) -> String {
        let left = self.operand();
        if self.take("==") {
            (left == self.operand()).to_string()
        } else if self.take("!=") {
            (left != self.operand()).to_string()
        } else {
            left
        }
    }

    fn operand(&mut self) -> String {
        if self.take("!") {
            return (self.operand() != "true").to_string();
        }
        if self.take("(") {
            let result = self.any();
            assert!(self.take(")"));
            return result;
        }
        let token = self.tokens[self.at].clone();
        self.at += 1;
        match token.strip_prefix('\'') {
            Some(quoted) => quoted.trim_end_matches('\'').to_owned(),
            None if token == "null" => token,
            None => (self.value)(&token),
        }
    }
}

/// The result of every job of the release workflow for a pushed tag, when the jobs of `failing` fail if they run.
/// `stopped` is whether the host job fails on the marker of a plan check that did not pass.
fn simulate(
    failing: &[&str],
    prerelease: bool,
    publish_prereleases: bool,
    stopped: bool,
) -> BTreeMap<String, &'static str> {
    let release = workflow("release");
    let jobs = jobs(&release);
    let mut results: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut before: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    while results.len() < jobs.len() {
        let ready = jobs
            .iter()
            .find(|(name, job)| {
                !results.contains_key(name)
                    && strings(&job["needs"])
                        .iter()
                        .all(|n| results.contains_key(n))
            })
            .expect("a job whose needs are done");
        let (name, job) = ready;
        let mut chain: BTreeSet<String> = strings(&job["needs"]).into_iter().collect();
        for need in strings(&job["needs"]) {
            chain.extend(before[&need].iter().cloned());
        }
        let succeeded = chain.iter().all(|n| results[n] == "success");
        let value = |operand: &str| -> String {
            if let Some(need) = operand
                .strip_prefix("needs.")
                .and_then(|o| o.strip_suffix(".result"))
            {
                return results[need].to_owned();
            }
            match operand {
                "always()" => "true".to_owned(),
                "needs.plan.outputs.publishing" => (results["plan"] == "success").to_string(),
                "fromJson(needs.plan.outputs.val).announcement_is_prerelease" => {
                    prerelease.to_string()
                }
                "fromJson(needs.plan.outputs.val).publish_prereleases" => {
                    publish_prereleases.to_string()
                }
                "fromJson(needs.plan.outputs.val).ci.github.artifacts_matrix.include" => {
                    "the targets".to_owned()
                }
                "fromJson(needs.plan.outputs.val).ci.github.pr_run_mode" => "skip".to_owned(),
                _ => panic!("{name}: unknown operand {operand}"),
            }
        };
        let condition = job["if"].as_str().unwrap_or("always()");
        let lifted = job["if"].as_str().is_some_and(|c| c.contains("always()"));
        let runs = (lifted || succeeded) && Condition::holds(condition, &value);
        let held = stopped && name == "host" && results[PLAN_CHECK] != "success";
        let result = match runs {
            false => "skipped",
            true if held || failing.contains(&name.as_str()) => "failure",
            true => "success",
        };
        results.insert(name.clone(), result);
        before.insert(name.clone(), chain);
    }
    results
}

#[test]
fn the_release_workflow_starts_on_a_tag_alone() {
    let release = workflow("release");
    let triggers = release["on"].as_hash().unwrap();
    assert_eq!(triggers.len(), 1);
    let push = release["on"]["push"].as_hash().unwrap();
    assert_eq!(push.len(), 1);
    assert_eq!(
        strings(&release["on"]["push"]["tags"]),
        ["**[0-9]+.[0-9]+.[0-9]+*"]
    );
    for called in [
        "release-check-plan",
        "release-check",
        "release-smoke",
        "release-formula",
        "release-verify",
        "release-body",
    ] {
        let workflow = workflow(called);
        let triggers = workflow["on"].as_hash().unwrap();
        assert_eq!(triggers.len(), 1, "{called}");
        assert!(
            !workflow["on"]["workflow_call"].is_badvalue(),
            "{called} is only called"
        );
    }
}

#[test]
fn each_called_job_gets_its_inputs_and_least_permissions() {
    let release = workflow("release");
    let read = ("contents", "read");
    let lookup = pairs(&[read, ("actions", "read")]);
    let expected = [
        ("release-check-plan", lookup.clone()),
        ("release-check", lookup),
        ("release-smoke", pairs(&[read])),
        ("release-formula", pairs(&[read])),
        ("release-verify", pairs(&[read, ("attestations", "read")])),
        ("release-body", pairs(&[("contents", "write")])),
    ];
    for (name, permissions) in &expected {
        let job = &release["jobs"][format!("custom-{name}").as_str()];
        assert_eq!(
            job["uses"].as_str(),
            Some(format!("./.github/workflows/{name}.yml").as_str())
        );
        assert_eq!(entries(&job["permissions"]), *permissions, "{name}");
        let called = workflow(name);
        assert_eq!(entries(&called["permissions"]), *permissions, "{name}");
        for (inner, job) in jobs(&called) {
            assert!(job["permissions"].is_badvalue(), "{name}: {inner}");
            assert!(job["if"].is_badvalue(), "{name}: {inner}");
            assert!(job["continue-on-error"].is_badvalue(), "{name}: {inner}");
        }
        let given: Vec<String> = entries(&job["with"]).into_keys().collect();
        let taken: Vec<String> = called["on"]["workflow_call"]["inputs"]
            .as_hash()
            .into_iter()
            .flatten()
            .map(|(input, _)| input.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(given, taken, "{name}");
        assert!(!text(name).contains("secrets"), "{name}");
    }
    let called = jobs(&release)
        .iter()
        .filter(|(_, job)| !job["uses"].is_badvalue())
        .count();
    assert_eq!(called, expected.len());
    assert_eq!(
        entries(&release["jobs"]["announce"]["permissions"]),
        pairs(&[
            ("attestations", "write"),
            ("contents", "write"),
            ("id-token", "write")
        ])
    );
}

#[test]
fn every_asset_is_attested_before_the_release_exists() {
    let release = workflow("release");
    let steps = release["jobs"]["announce"]["steps"].as_vec().unwrap();
    let position = |key: &str, text: &str| {
        steps
            .iter()
            .position(|step| step[key].as_str().is_some_and(|v| v.contains(text)))
            .unwrap_or_else(|| panic!("no step with {text}"))
    };
    let attest = position("uses", "actions/attest@");
    let create = position("run", "gh release create");
    assert!(attest < create);
    assert_eq!(
        steps[attest]["with"]["subject-path"]
            .as_str()
            .map(str::trim),
        Some("artifacts/*")
    );
    let command = steps[create]["run"].as_str().unwrap();
    assert!(command.trim_end().ends_with(" artifacts/*"), "{command}");
    for (name, job) in jobs(&release) {
        for step in job["steps"].as_vec().into_iter().flatten() {
            let run = step["run"].as_str().unwrap_or_default();
            assert!(
                name == "announce" || !run.contains("gh release"),
                "{name}: {run}"
            );
        }
    }
}

#[test]
fn a_candidate_is_marked_prerelease_and_a_stable_release_is_not() {
    let release = workflow("release");
    let steps = release["jobs"]["announce"]["steps"].as_vec().unwrap();
    let create = steps.last().unwrap();
    assert_eq!(
        create["env"]["PRERELEASE_FLAG"].as_str(),
        Some(
            "${{ fromJson(needs.host.outputs.val).announcement_is_prerelease && '--prerelease' || '' }}"
        )
    );
    let command = create["run"].as_str().unwrap();
    assert!(command.contains(" $PRERELEASE_FLAG "), "{command}");
    assert!(!command.contains("--draft"), "{command}");
}

#[test]
fn a_candidate_and_a_stable_release_run_every_job() {
    for prerelease in [true, false] {
        let results = simulate(&[], prerelease, true, true);
        assert!(
            results.values().all(|result| *result == "success"),
            "prerelease {prerelease}: {results:?}"
        );
    }
}

/// Why `cargo dev dist check` refuses a plan without prerelease publishing: the workflow would not stop.
#[test]
fn without_prerelease_publishing_a_candidate_would_be_announced_unchecked() {
    let results = simulate(&[], true, false, true);
    for job in PUBLISH {
        assert_eq!(results[job], "skipped", "{job}");
    }
    assert_eq!(results["announce"], "success");
}

#[test]
fn no_failure_before_the_announcement_reaches_it() {
    let release = workflow("release");
    let earlier: Vec<String> = jobs(&release)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name != "announce" && !POST_ANNOUNCE.contains(&name.as_str()))
        .collect();
    assert_eq!(earlier.len(), 8, "{earlier:?}");
    for prerelease in [true, false] {
        for failing in &earlier {
            let results = simulate(&[failing], prerelease, true, true);
            assert_eq!(results[failing], "failure");
            for job in ["announce"].into_iter().chain(POST_ANNOUNCE) {
                assert_eq!(results[job], "skipped", "{failing}: {results:?}");
            }
        }
    }
}

/// A failed plan check skips the builds and every publish job, all of which the announcement accepts. Its marker is
/// the only thing that stops the host job, which the announcement needs.
#[test]
fn only_the_marker_of_a_failed_plan_check_stops_the_announcement() {
    let results = simulate(&[PLAN_CHECK], true, true, false);
    for job in ["build-local-artifacts", "build-global-artifacts"]
        .into_iter()
        .chain(PUBLISH)
    {
        assert_eq!(results[job], "skipped", "{job}");
    }
    assert_eq!(results["host"], "success");
    assert_eq!(results["announce"], "success");

    assert_eq!(simulate(&[PLAN_CHECK], true, true, true)["host"], "failure");
}

/// The marker is there before anything can fail and cleared only after everything passed, and the host job reads it.
/// `cargo dev dist check` shows that the pinned tool fails on the one text and ignores the other.
#[test]
fn the_plan_check_blocks_the_host_job_first_and_clears_it_last() {
    let check = workflow("release-check-plan");
    let steps = check["jobs"]["release-check-plan"]["steps"]
        .as_vec()
        .unwrap();
    let write = |text: &str| format!("echo '{text}' > {PLAN_MARKER}");
    let last = steps.len() - 2;
    for (at, text) in [(0, PLAN_BLOCKED), (last, PLAN_CLEARED)] {
        assert_eq!(steps[at]["run"].as_str(), Some(write(text).as_str()));
        let upload = &steps[at + 1];
        assert!(
            upload["uses"]
                .as_str()
                .unwrap()
                .starts_with("actions/upload-artifact@")
        );
        assert_eq!(upload["with"]["path"].as_str(), Some(PLAN_MARKER));
        assert_eq!(
            upload["with"]["name"].as_str(),
            Some("artifacts-release-check-plan")
        );
        assert_eq!(upload["with"]["overwrite"].as_bool(), Some(true));
    }
    assert_eq!(
        steps[last - 1]["run"].as_str(),
        Some("cargo dev release check \"$TAG\"")
    );
    for step in steps {
        assert!(step["if"].is_badvalue() && step["continue-on-error"].is_badvalue());
    }

    let release = workflow("release");
    let host = release["jobs"]["host"]["steps"].as_vec().unwrap();
    let fetch = host
        .iter()
        .position(|step| step["with"]["pattern"].as_str() == Some("artifacts-*"))
        .expect("the host job fetches the artifacts");
    assert_eq!(
        host[fetch]["with"]["path"].as_str(),
        Some("target/distrib/")
    );
    let run = host
        .iter()
        .position(|step| {
            step["run"]
                .as_str()
                .is_some_and(|r| r.contains("dist host "))
        })
        .expect("the host job runs dist host");
    assert!(fetch < run);
    // The cleared marker never becomes an asset.
    assert!(PLAN_MARKER.ends_with("-dist-manifest.json"));
    assert!(text("release").contains("rm -f artifacts/*-dist-manifest.json"));
}

#[test]
fn both_post_announce_jobs_run_once_the_release_exists_and_either_can_fail_the_run() {
    for job in POST_ANNOUNCE {
        let results = simulate(&[job], true, true, true);
        assert_eq!(results["announce"], "success");
        for other in POST_ANNOUNCE {
            let expected = if other == job { "failure" } else { "success" };
            assert_eq!(results[other], expected, "{job}: {other}");
        }
    }
}

#[test]
fn installs_wait_for_the_verified_digests_and_run_on_each_native_runner() {
    let verify = workflow("release-verify");
    let names: Vec<String> = jobs(&verify).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["release-verify", "release-install"]);

    let assets = &verify["jobs"]["release-verify"];
    assert_eq!(
        assets["outputs"]["digests"].as_str(),
        Some("${{ steps.verify.outputs.digests }}")
    );
    let last = assets["steps"].as_vec().unwrap().last().unwrap();
    assert_eq!(last["id"].as_str(), Some("verify"));
    assert_eq!(
        last["run"].as_str(),
        Some(
            "digests=$(cargo dev release verify \"$TAG\")\necho \"digests=$digests\" >> \"$GITHUB_OUTPUT\"\n"
        )
    );

    // Without a condition of its own, a failed or skipped verification skips it.
    let install = &verify["jobs"]["release-install"];
    assert_eq!(strings(&install["needs"]), ["release-verify"]);
    assert_eq!(install["strategy"]["fail-fast"].as_bool(), Some(false));
    let matrix: BTreeMap<String, String> = install["strategy"]["matrix"]["include"]
        .as_vec()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["target"].as_str().unwrap().to_owned(),
                entry["runner"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let config: toml::Table = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist-workspace.toml"),
    )
    .unwrap()
    .parse()
    .unwrap();
    let mut runners: BTreeMap<String, String> = config["dist"]["github-custom-runners"]
        .as_table()
        .unwrap()
        .iter()
        .map(|(target, runner)| (target.clone(), runner.as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(runners.remove("global").as_deref(), Some("ubuntu-24.04"));
    assert_eq!(matrix, runners);
    let last = install["steps"].as_vec().unwrap().last().unwrap();
    assert_eq!(
        last["run"].as_str(),
        Some("./scripts/release-verify-install.sh \"$TARGET\" \"$TAG\" \"$DIGEST\"")
    );
    assert_eq!(
        entries(&last["env"]),
        pairs(&[
            ("TARGET", "${{ matrix.target }}"),
            ("TAG", "${{ github.ref_name }}"),
            (
                "DIGEST",
                "${{ fromJSON(needs.release-verify.outputs.digests)[matrix.target] }}"
            ),
        ])
    );
}
