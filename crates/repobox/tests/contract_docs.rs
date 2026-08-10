#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use assert_cmd::Command;
use repobox_core::stack_errors::StackErrorCode;

#[test]
fn stack_error_codes_are_documented() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let contract = fs::read_to_string(repository.join("docs/agent-contract.md")).unwrap();
    let section = contract
        .split_once("## Stack error codes")
        .expect("agent contract must contain the stack error-code section")
        .1
        .split("\n## ")
        .next()
        .unwrap();

    let documented = section
        .lines()
        .filter_map(|line| {
            let first_column = line.split('|').nth(1)?.trim();
            first_column
                .strip_prefix('`')
                .and_then(|value| value.strip_suffix('`'))
        })
        .collect::<Vec<_>>();
    let catalog = StackErrorCode::ALL
        .iter()
        .map(|code| code.code())
        .collect::<BTreeSet<_>>();

    assert_eq!(documented.len(), catalog.len(), "duplicate documented code");
    assert_eq!(documented.into_iter().collect::<BTreeSet<_>>(), catalog);
}

#[test]
fn stack_help_topic_exists() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["help", "stack", "--json", "--no-input"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["topic"], "stack");
    let text = value["data"]["text"].as_str().unwrap();
    assert!(text.contains("repobox.workspace.yml"));
    assert!(text.contains("version 1"));
    assert!(text.contains("strict"));
}

#[test]
fn unknown_help_topic_is_not_found() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["help", "stack-nope", "--json", "--no-input"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    let value: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["code"], "help_topic_not_found");
}
