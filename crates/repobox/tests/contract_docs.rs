#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use assert_cmd::Command;
use repobox_core::stack_errors::StackErrorCode;

const STACK_ERROR_HEADER: &str = "| Error code | Exit | Meaning | Agent action |";
const STACK_ERROR_DIVIDER: &str = "|---|---:|---|---|";

fn validate_stack_error_table(contract: &str) -> Result<(), String> {
    let section = contract
        .split_once("## Stack error codes")
        .ok_or_else(|| "agent contract must contain the stack error-code section".to_owned())?
        .1
        .split("\n## ")
        .next()
        .unwrap();
    let table = section
        .lines()
        .filter(|line| line.starts_with('|'))
        .collect::<Vec<_>>();

    if table.first().copied() != Some(STACK_ERROR_HEADER) {
        return Err(format!(
            "stack error table header must be exactly `{STACK_ERROR_HEADER}`"
        ));
    }
    if table.get(1).copied() != Some(STACK_ERROR_DIVIDER) {
        return Err(format!(
            "stack error table divider must be exactly `{STACK_ERROR_DIVIDER}`"
        ));
    }

    let mut documented = BTreeSet::new();
    for row in table.iter().skip(2) {
        let columns = row.split('|').collect::<Vec<_>>();
        if columns.len() != 6
            || !columns.first().unwrap().trim().is_empty()
            || !columns.last().unwrap().trim().is_empty()
        {
            return Err(format!("malformed stack error table row: {row}"));
        }

        let code_name = columns[1]
            .trim()
            .strip_prefix('`')
            .and_then(|value| value.strip_suffix('`'))
            .ok_or_else(|| format!("stack error code must be wrapped in backticks: {row}"))?;
        let code = StackErrorCode::ALL
            .iter()
            .copied()
            .find(|code| code.code() == code_name)
            .ok_or_else(|| format!("phantom documented stack error code `{code_name}`"))?;
        if !documented.insert(code_name) {
            return Err(format!(
                "duplicate documented stack error code `{code_name}`"
            ));
        }

        let documented_exit = columns[2]
            .trim()
            .parse::<u8>()
            .map_err(|_| format!("invalid exit code for `{code_name}`"))?;
        let catalog_exit = code.kind().exit_code();
        if documented_exit != catalog_exit {
            return Err(format!(
                "documented exit for `{code_name}` is {documented_exit}, catalog requires {catalog_exit}"
            ));
        }

        if columns[3].trim().is_empty() {
            return Err(format!("meaning for `{code_name}` must be non-empty"));
        }
        let action = columns[4].split_whitespace().collect::<Vec<_>>().join(" ");
        if action.is_empty() {
            return Err(format!("agent action for `{code_name}` must be non-empty"));
        }
        let catalog_action = code
            .suggestion()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if action != catalog_action {
            return Err(format!(
                "agent action for `{code_name}` must match the catalog suggestion"
            ));
        }
    }

    let catalog = StackErrorCode::ALL
        .iter()
        .map(|code| code.code())
        .collect::<BTreeSet<_>>();
    if documented != catalog {
        return Err(format!(
            "documented stack error codes differ from catalog: documented={documented:?}, catalog={catalog:?}"
        ));
    }
    Ok(())
}

fn replace_table_cell(contract: &str, code: &str, column: usize, replacement: &str) -> String {
    let prefix = format!("| `{code}` |");
    let mut replaced = false;
    let result = contract
        .lines()
        .map(|line| {
            if line.starts_with(&prefix) {
                assert!(!replaced, "fixture contains duplicate `{code}` rows");
                replaced = true;
                let mut columns = line.split('|').collect::<Vec<_>>();
                columns[column] = replacement;
                columns.join("|")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(replaced, "fixture does not contain `{code}`");
    result
}

fn agent_contract() -> String {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(repository.join("docs/agent-contract.md")).unwrap()
}

#[test]
fn stack_error_codes_are_documented() {
    validate_stack_error_table(&agent_contract()).unwrap();
}

#[test]
fn stack_error_table_rejects_wrong_exit_code() {
    let contract = replace_table_cell(&agent_contract(), "workspace_manifest_not_found", 2, " 2 ");
    let error = validate_stack_error_table(&contract).unwrap_err();

    assert!(error.contains("catalog requires 3"), "{error}");
}

#[test]
fn stack_error_table_rejects_blank_agent_action() {
    let contract = replace_table_cell(&agent_contract(), "unknown_binding", 4, " ");
    let error = validate_stack_error_table(&contract).unwrap_err();

    assert!(error.contains("must be non-empty"), "{error}");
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
