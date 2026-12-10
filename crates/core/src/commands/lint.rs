//! `lint`: run the lint checks over the selected scopes and report each scope's findings, as events or as a
//! grouped report.

use clap::{Arg, ArgAction, ArgMatches};

use crate::checks::{CheckStatus, LintFinding};
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::lint::{self, LintEnd, LintError, LintEvent, Request, Summary};
use crate::output::{self, Results};
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

/// What a scope with no contributing check reports.
const NO_CONTRIBUTORS: &str = "no lint checks are contributed by any installed extension";

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Run the lint checks over projects, feature envs, or changed files")
        .arg(
            Arg::new("scopes")
                .value_name("SCOPES")
                .num_args(0..)
                .help("Project or env names or globs to lint"),
        )
        .arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Lint every project and env"),
        )
        .arg(
            Arg::new("changed")
                .long("changed")
                .action(ArgAction::SetTrue)
                .help("Lint the files the current repository has changed"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
        .arg(
            Arg::new("show-ignored")
                .long("show-ignored")
                .action(ArgAction::SetTrue)
                .help("Report the findings an ignore rule suppressed"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let json = matches.get_flag("json");
    let show_ignored = matches.get_flag("show-ignored");
    let request = Request {
        names: matches
            .get_many::<String>("scopes")
            .map(|names| names.cloned().collect())
            .unwrap_or_default(),
        all: matches.get_flag("all"),
        changed: matches.get_flag("changed"),
    };
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let out_is_terminal = cx.out_is_terminal;
    let mut results = Results::new(&mut *cx.out);
    let mut block: Option<Block> = None;
    let mut sink = |event: &LintEvent<'_>, diagnostics: &mut Diagnostics<'_>| {
        if json {
            return match json_event(event, show_ignored) {
                Some(value) => results.event(&value),
                None => Ok(()),
            };
        }
        match event {
            LintEvent::Started(resolved) => {
                block = Some(Block::new(resolved.label.clone()));
                Ok(())
            }
            LintEvent::Finding(finding) => {
                if let Some(block) = &mut block {
                    block.findings.push((*finding).clone());
                }
                Ok(())
            }
            LintEvent::Ignored(finding, rule) => {
                if show_ignored && let Some(block) = &mut block {
                    block.ignored.push(((*finding).clone(), rule.label()));
                }
                Ok(())
            }
            LintEvent::Finished(summary) => {
                let Some(block) = block.take() else {
                    return Ok(());
                };
                let rendered = render(&block, summary, out_is_terminal);
                results.line(&rendered.out.join("\n"))?;
                for line in &rendered.err {
                    diagnostics::notice(diagnostics.err, line);
                }
                Ok(())
            }
        }
    };
    let ran = lint::run(
        &ports,
        cx.host,
        cx.interrupts,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &request,
        &mut sink,
    );
    match ran {
        Ok(LintEnd::NoMatch(names)) => {
            output::line(cx.out, &format!("No scope matched: {}", names.join(" ")))
        }
        Ok(LintEnd::Completed { failed: true }) => Termination::Reported,
        Ok(LintEnd::Completed { failed: false }) => Termination::Success,
        Ok(LintEnd::Stopped(ending)) => ending,
        Err(LintError::Selection(error)) => {
            Termination::Command(Box::new(CommandError::Selection(error)))
        }
        Err(LintError::Scope(error)) => Termination::Command(Box::new(CommandError::Lint(error))),
        Err(LintError::Config(error)) => Termination::Config(error),
        Err(LintError::Internal(error)) => Termination::Internal(error),
    }
}

fn status(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Pass => "pass",
        CheckStatus::Warn => "warn",
        CheckStatus::Fail => "fail",
    }
}

/// The event as the JSON line it is written as; `None` for an `ignored` event no one asked to see.
fn json_event(event: &LintEvent<'_>, show_ignored: bool) -> Option<serde_json::Value> {
    Some(match event {
        LintEvent::Started(resolved) => serde_json::json!({
            "type": "started",
            "scope": resolved.scope.kind.word(),
            "label": resolved.label,
            "paths": resolved
                .scope
                .paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
        }),
        LintEvent::Finding(finding) => finding_json("finding", finding, None),
        LintEvent::Ignored(finding, rule) => {
            if !show_ignored {
                return None;
            }
            finding_json("ignored", finding, Some(rule.label()))
        }
        LintEvent::Finished(summary) => serde_json::json!({
            "type": "finished",
            "contributors": summary.contributors,
            "total": summary.total,
            "fails": summary.fails,
            "warns": summary.warns,
            "ignored": summary.ignored,
        }),
    })
}

fn finding_json(kind: &str, finding: &LintFinding, rule: Option<String>) -> serde_json::Value {
    let mut value = serde_json::json!({
        "type": kind,
        "source": finding.source,
        "check": finding.check,
        "status": status(finding.status),
        "message": finding.message,
        "file": finding.file,
        "line": finding.line,
        "remediation": finding.remediation,
    });
    if let (Some(rule), Some(object)) = (rule, value.as_object_mut()) {
        object.insert("rule".to_owned(), serde_json::Value::String(rule));
    }
    value
}

/// What one scope's events add up to, until its `Finished` arrives.
struct Block {
    label: String,
    findings: Vec<LintFinding>,
    /// Each suppressed finding with the label of the rule that matched it.
    ignored: Vec<(LintFinding, String)>,
}

impl Block {
    fn new(label: String) -> Self {
        Self {
            label,
            findings: Vec::new(),
            ignored: Vec::new(),
        }
    }
}

/// The lines of one scope's report.
#[derive(Debug, PartialEq, Eq)]
struct Rendered {
    out: Vec<String>,
    err: Vec<String>,
}

/// `text` in the colour of `status`.
fn paint(status: CheckStatus, text: &str, terminal: bool) -> String {
    match status {
        CheckStatus::Pass => output::green(text, terminal),
        CheckStatus::Warn => output::yellow(text, terminal),
        CheckStatus::Fail => output::red(text, terminal),
    }
}

/// `<check>[ <location>][ — <message>]`.
fn describe(finding: &LintFinding) -> String {
    let mut text = finding.check.clone();
    match (&finding.file, finding.line) {
        (Some(file), Some(line)) => text.push_str(&format!(" {file}:{line}")),
        (Some(file), None) => text.push_str(&format!(" {file}")),
        (None, _) => {}
    }
    if !finding.message.is_empty() {
        text.push_str(&format!(" — {}", finding.message));
    }
    text
}

/// The report of one scope: the stdout lines, and the stderr lines of a footer that reports failures.
fn render(block: &Block, summary: &Summary, terminal: bool) -> Rendered {
    let mut out = vec![format!("lint scope: {}", block.label)];
    if summary.contributors == 0 {
        out.push(output::yellow(NO_CONTRIBUTORS, terminal));
        if block.findings.is_empty() && block.ignored.is_empty() && summary.ignored == 0 {
            return Rendered { out, err: vec![] };
        }
    }
    let mut sources: Vec<&str> = Vec::new();
    for finding in &block.findings {
        if !sources.contains(&finding.source.as_str()) {
            sources.push(&finding.source);
        }
    }
    for source in sources {
        out.push(String::new());
        out.push(format!("[{source}]"));
        for finding in block.findings.iter().filter(|f| f.source == source) {
            let glyph = match finding.status {
                CheckStatus::Pass => "✓",
                CheckStatus::Warn => "!",
                CheckStatus::Fail => "✗",
            };
            out.push(format!(
                "  {} {}",
                paint(finding.status, glyph, terminal),
                describe(finding)
            ));
            if finding.status == CheckStatus::Fail
                && let Some(remediation) = finding.remediation.as_deref().filter(|r| !r.is_empty())
            {
                out.push(format!("      → {remediation}"));
            }
        }
    }
    if !block.ignored.is_empty() {
        out.push(String::new());
        out.push("[ignored]".to_owned());
        let mut rules: Vec<&str> = Vec::new();
        for (_, rule) in &block.ignored {
            if !rules.contains(&rule.as_str()) {
                rules.push(rule);
            }
        }
        for rule in rules {
            out.push(format!("  {}", output::cyan(rule, terminal)));
            for (finding, _) in block.ignored.iter().filter(|(_, r)| r == rule) {
                out.push(format!(
                    "    {} {}",
                    paint(finding.status, "-", terminal),
                    describe(finding)
                ));
            }
        }
    }
    let ignored = if summary.ignored > 0 {
        format!(" / {} ignored", summary.ignored)
    } else {
        String::new()
    };
    if summary.fails > 0 {
        let footer = format!(
            "✗ {} fail / {} warn / {} finding(s){ignored}",
            summary.fails, summary.warns, summary.total
        );
        return Rendered {
            out,
            err: vec![String::new(), footer],
        };
    }
    out.push(String::new());
    out.push(if summary.warns > 0 {
        output::yellow(
            &format!(
                "! {} warn / {} finding(s){ignored}",
                summary.warns, summary.total
            ),
            terminal,
        )
    } else {
        output::green(&format!("✓ no findings{ignored}"), terminal)
    });
    Rendered { out, err: vec![] }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(
        source: &str,
        check: &str,
        status: CheckStatus,
        message: &str,
        file: Option<&str>,
        line: Option<i64>,
        remediation: Option<&str>,
    ) -> LintFinding {
        LintFinding {
            source: source.to_owned(),
            check: check.to_owned(),
            status,
            message: message.to_owned(),
            file: file.map(str::to_owned),
            line,
            remediation: remediation.map(str::to_owned),
        }
    }

    fn summary(
        contributors: usize,
        total: usize,
        fails: usize,
        warns: usize,
        ignored: usize,
    ) -> Summary {
        Summary {
            contributors,
            total,
            fails,
            warns,
            ignored,
        }
    }

    /// The events of the example of the lint spec.
    fn example() -> (Block, Summary) {
        let mut block = Block::new("env: alpha".to_owned());
        block.findings.push(finding(
            "core",
            "file-size",
            CheckStatus::Fail,
            "too big",
            Some("alpha/api/docs/guide.md"),
            None,
            Some("Trim it."),
        ));
        block.findings.push(finding(
            "core",
            "lint-ignore",
            CheckStatus::Warn,
            "stale ignore rule",
            Some(".winter/config.toml"),
            Some(7),
            Some("Remove it."),
        ));
        block.ignored.push((
            finding(
                "core",
                "file-size",
                CheckStatus::Fail,
                "big too",
                Some("alpha/api/fixtures/big.md"),
                None,
                None,
            ),
            "api [lint.ignore.checks] file-size = \"fixtures/**\"".to_owned(),
        ));
        (block, summary(5, 2, 1, 1, 1))
    }

    #[test]
    fn the_arguments_are_well_formed() {
        args(clap::Command::new("lint")).debug_assert();
    }

    #[test]
    fn the_example_report_is_its_stdout_lines_then_its_stderr_footer() {
        let (block, counts) = example();

        let rendered = render(&block, &counts, false);

        assert_eq!(
            rendered.out,
            [
                "lint scope: env: alpha",
                "",
                "[core]",
                "  ✗ file-size alpha/api/docs/guide.md — too big",
                "      → Trim it.",
                "  ! lint-ignore .winter/config.toml:7 — stale ignore rule",
                "",
                "[ignored]",
                "  api [lint.ignore.checks] file-size = \"fixtures/**\"",
                "    - file-size alpha/api/fixtures/big.md — big too",
            ]
        );
        assert_eq!(
            rendered.err,
            ["", "✗ 1 fail / 1 warn / 2 finding(s) / 1 ignored"]
        );
    }

    #[test]
    fn a_terminal_gets_the_glyph_and_rule_colours_and_a_stream_that_is_none_gets_no_escape() {
        let (block, counts) = example();

        let plain = render(&block, &counts, false);
        let styled = render(&block, &counts, true);

        assert!(plain.out.iter().all(|line| !line.contains('\x1b')));
        assert!(styled.out.contains(
            &"  \x1b[31m✗\x1b[0m file-size alpha/api/docs/guide.md — too big".to_owned()
        ));
        assert!(styled.out.contains(
            &"  \x1b[33m!\x1b[0m lint-ignore .winter/config.toml:7 — stale ignore rule".to_owned()
        ));
        assert!(styled.out.contains(
            &"  \x1b[36mapi [lint.ignore.checks] file-size = \"fixtures/**\"\x1b[0m".to_owned()
        ));
        assert_eq!(styled.err, plain.err, "the stderr footer is unstyled");
    }

    #[test]
    fn a_passing_scope_ends_green_and_a_warning_scope_yellow() {
        let mut block = Block::new("repo: api".to_owned());
        block.findings.push(finding(
            "project",
            "x",
            CheckStatus::Pass,
            "",
            None,
            None,
            None,
        ));

        let passing = render(&block, &summary(4, 1, 0, 0, 0), true);
        assert_eq!(
            passing.out.last().map(String::as_str),
            Some("\x1b[32m✓ no findings\x1b[0m")
        );
        assert_eq!(passing.out[3], "  \x1b[32m✓\x1b[0m x");

        let warning = render(&block, &summary(4, 1, 0, 1, 0), false);
        assert_eq!(
            warning.out.last().map(String::as_str),
            Some("! 1 warn / 1 finding(s)")
        );
    }

    #[test]
    fn a_scope_with_one_suppressed_finding_and_nothing_else_ends_with_its_count() {
        let block = Block::new("env: alpha".to_owned());

        let rendered = render(&block, &summary(3, 0, 0, 0, 1), false);

        assert_eq!(
            rendered.out,
            ["lint scope: env: alpha", "", "✓ no findings / 1 ignored"]
        );
        assert!(rendered.err.is_empty());
    }

    #[test]
    fn a_scope_without_contributors_ends_after_its_notice() {
        let block = Block::new("changed".to_owned());

        let rendered = render(&block, &summary(0, 0, 0, 0, 0), false);

        assert_eq!(rendered.out, ["lint scope: changed", NO_CONTRIBUTORS]);
        assert!(rendered.err.is_empty());
    }
}
