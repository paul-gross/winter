//! The hidden `service tmux-log-writer`: what a run captures from stdin, and that help does not list it.

use winter_workspace_core::Termination;
use winter_workspace_test_support::TempTree;

#[path = "support/in_process.rs"]
mod in_process;

use in_process::InProcess;

/// Whether `text` reads as a UTC time to the microsecond: `2026-01-02T03:04:05.000006Z`.
fn is_timestamp(text: &str) -> bool {
    let shape = "0000-00-00T00:00:00.000000Z";
    text.len() == shape.len()
        && text.bytes().zip(shape.bytes()).all(|(byte, expected)| {
            if expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == expected
            }
        })
}

#[test]
fn it_echoes_stdin_and_enters_it_in_a_file_of_its_working_directory() {
    let tree = TempTree::new().expect("a tree");

    let ended = InProcess::in_tree(&tree, &["service", "tmux-log-writer", "logs/a.log"])
        .stdin(b"one\ntwo\n")
        .run();

    ended.assert_success("capture");
    assert_eq!(ended.stdout, "one\ntwo\n");
    let text = std::fs::read_to_string(tree.workspace_dir().join("logs/a.log")).expect("the log");
    let entries: Vec<(&str, &str)> = text
        .lines()
        .map(|line| line.split_once('\t').expect("a time and a line"))
        .collect();
    assert_eq!(
        entries.iter().map(|(_, line)| *line).collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(entries.iter().all(|(at, _)| is_timestamp(at)), "{text}");
    assert!(!tree.workspace_dir().join(".winter/config.toml").exists());
}

#[test]
fn service_help_does_not_list_it() {
    let ended = InProcess::new(&["service", "--help"]).run();

    ended.assert_success("help");
    assert!(ended.stdout.contains("logs"), "{}", ended.stdout);
    assert!(
        !ended.stdout.contains("tmux-log-writer"),
        "{}",
        ended.stdout
    );
}

#[test]
fn without_a_log_file_it_is_a_usage_error() {
    let ended = InProcess::new(&["service", "tmux-log-writer"]).run();

    assert!(
        matches!(ended.termination, Termination::Usage(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.termination.exit_code(), 2);
    assert_eq!(ended.stdout, "");
}
