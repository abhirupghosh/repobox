#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use assert_cmd::Command;
use repobox_core::stack_errors::StackErrorCode;

const STACK_ERROR_HEADER: &str = "| Error code | Exit | Meaning | Agent action |";
const STACK_ERROR_DIVIDER: &str = "|---|---:|---|---|";

fn fence_marker(line: &str) -> Option<char> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn rendered_stack_error_table(section: &str) -> Result<Vec<&str>, String> {
    let lines = section.lines().collect::<Vec<_>>();
    let mut active_fence = None;
    let mut table_start = None;

    for (index, line) in lines.iter().enumerate() {
        if let Some(marker) = fence_marker(line) {
            active_fence = match active_fence {
                Some(active) if active == marker => None,
                None => Some(marker),
                current => current,
            };
            continue;
        }
        if *line == STACK_ERROR_HEADER {
            if active_fence.is_some() {
                return Err(
                    "stack error catalog must be a rendered Markdown table, not a fenced code block"
                        .to_owned(),
                );
            }
            table_start = Some(index);
            break;
        }
        if line.starts_with('|') && active_fence.is_none() {
            return Err(format!(
                "stack error table header must be exactly `{STACK_ERROR_HEADER}`"
            ));
        }
    }

    let table_start = table_start.ok_or_else(|| {
        "stack error section must contain one rendered, contiguous Markdown table".to_owned()
    })?;
    let table_end = lines[table_start..]
        .iter()
        .position(|line| !line.starts_with('|'))
        .map_or(lines.len(), |offset| table_start + offset);
    if lines[table_end..]
        .iter()
        .any(|line| !line.trim().is_empty())
    {
        return Err(
            "stack error table must be contiguous and the final content in its section".to_owned(),
        );
    }
    Ok(lines[table_start..table_end].to_vec())
}

fn validate_stack_error_table(contract: &str) -> Result<(), String> {
    let section = contract
        .split_once("## Stack error codes")
        .ok_or_else(|| "agent contract must contain the stack error-code section".to_owned())?
        .1
        .split("\n## ")
        .next()
        .unwrap();
    let table = rendered_stack_error_table(section)?;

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

fn wrap_stack_error_table_in_fence(contract: &str) -> String {
    let mut found = false;
    let mut in_table = false;
    let mut result = Vec::new();

    for line in contract.lines() {
        if line == STACK_ERROR_HEADER {
            assert!(!found, "fixture contains duplicate stack error tables");
            found = true;
            in_table = true;
            result.push("```".to_owned());
        } else if in_table && !line.starts_with('|') {
            in_table = false;
            result.push("```".to_owned());
        }
        result.push(line.to_owned());
    }
    if in_table {
        result.push("```".to_owned());
    }
    assert!(found, "fixture does not contain the stack error table");
    result.join("\n")
}

fn agent_contract() -> String {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::read_to_string(repository.join("docs/agent-contract.md")).unwrap()
}

fn documented_command_paths(contract: &str) -> Result<BTreeSet<String>, String> {
    let grammar = contract
        .split_once("## Command grammar\n\n```text\n")
        .and_then(|(_, remainder)| remainder.split_once("\n```"))
        .map(|(grammar, _)| grammar)
        .ok_or_else(|| "agent contract must contain a fenced text command grammar".to_owned())?;

    let mut lines = grammar.lines();
    if lines.next() != Some("repobox") {
        return Err("command grammar root must be exactly `repobox`".to_owned());
    }

    let mut paths = BTreeSet::new();
    let mut current_top_level = None;
    for line in lines {
        let top_level = line
            .strip_prefix("├── ")
            .or_else(|| line.strip_prefix("└── "));
        if let Some(entry) = top_level {
            let name = entry.split_whitespace().next().unwrap_or_default();
            if name.is_empty() {
                return Err(format!("empty top-level grammar entry: {line}"));
            }
            current_top_level = Some(name.to_owned());
            if !paths.insert(name.to_owned()) {
                return Err(format!("duplicate command grammar path: {name}"));
            }
            continue;
        }

        let child = line
            .strip_prefix("│   ├── ")
            .or_else(|| line.strip_prefix("│   └── "));
        if let Some(entry) = child {
            let name = entry.split_whitespace().next().unwrap_or_default();
            let top_level = current_top_level
                .as_deref()
                .ok_or_else(|| format!("nested grammar entry has no parent: {line}"))?;
            if name.is_empty() {
                return Err(format!("empty nested grammar entry: {line}"));
            }
            let path = format!("{top_level} {name}");
            if !paths.insert(path.clone()) {
                return Err(format!("duplicate command grammar path: {path}"));
            }
            continue;
        }

        if !line.is_empty() {
            return Err(format!("unrecognized command grammar line: {line}"));
        }
    }
    Ok(paths)
}

fn binary_agent_context() -> serde_json::Value {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["agent-context", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn binary_command_paths(context: &serde_json::Value) -> BTreeSet<String> {
    fn collect(command: &serde_json::Value, prefix: &str, paths: &mut BTreeSet<String>) {
        let Some(subcommands) = command["subcommands"].as_array() else {
            return;
        };
        for subcommand in subcommands {
            let name = subcommand["name"].as_str().expect("command has a name");
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix} {name}")
            };
            paths.insert(path.clone());
            if prefix.is_empty() {
                collect(subcommand, &path, paths);
            }
        }
    }

    let mut paths = BTreeSet::new();
    collect(&context["data"]["commands"], "", &mut paths);
    paths
}

#[test]
fn documented_command_grammar_matches_the_binary() {
    let contract = agent_contract();
    let context = binary_agent_context();
    let documented = documented_command_paths(&contract).unwrap();
    let binary = binary_command_paths(&context);

    assert_eq!(
        documented, binary,
        "the fenced command grammar must exactly match the binary through its second level"
    );
}

#[test]
fn command_grammar_parser_rejects_structural_drift() {
    let contract = agent_contract();
    let grammar = contract
        .split_once("## Command grammar\n\n```text\n")
        .and_then(|(_, remainder)| remainder.split_once("\n```"))
        .map(|(grammar, _)| grammar)
        .expect("agent contract contains a fenced text command grammar");
    let malformed = [
        ("wrong root", grammar.replacen("repobox", "not-repobox", 1)),
        (
            "missing root",
            grammar
                .strip_prefix("repobox\n")
                .expect("fixture starts with the command root")
                .to_owned(),
        ),
        (
            "duplicate path",
            grammar.replacen("├── init\n", "├── init\n├── init\n", 1),
        ),
        (
            "unrecognized line",
            grammar.replacen("├── init\n", "├── init\nhelper\n", 1),
        ),
        (
            "child without parent",
            grammar.replacen("├── init\n", "│   ├── orphan\n├── init\n", 1),
        ),
        (
            "extra child below the second level",
            grammar.replacen("│   ├── up\n", "│   ├── up\n│   │   └── helper\n", 1),
        ),
    ];

    for (case, malformed_grammar) in malformed {
        let fixture = contract.replacen(grammar, &malformed_grammar, 1);
        assert!(
            documented_command_paths(&fixture).is_err(),
            "grammar parser accepted {case}"
        );
    }
}

#[test]
fn stack_error_codes_are_documented() {
    validate_stack_error_table(&agent_contract()).unwrap();
}

#[test]
fn hosted_secret_plan_event_is_documented_names_only() {
    let contract = agent_contract();
    assert!(
        contract.contains("`hosted_secret_plan`"),
        "agent contract must name the hosted_secret_plan event"
    );
    assert!(
        contract.contains(
            "{allowlisted_names, count, injected_names, injected_count, control_names, sources, bundle_divergence_frontend_names}"
        ),
        "hosted_secret_plan data must document the full injected-name payload"
    );
    assert!(
        contract.contains("names only, never values"),
        "hosted_secret_plan must be documented as names only"
    );
}

#[test]
fn hosted_supervisor_contract_event_is_documented_names_only() {
    let contract = agent_contract();
    assert!(
        contract.contains("`hosted_supervisor_contract`"),
        "agent contract must name the hosted_supervisor_contract event"
    );
    assert!(
        contract.contains("{db_mode, data_mode, stack, seed_role, control_names}"),
        "hosted_supervisor_contract data must be documented as its five keys"
    );
    for value in ["`minted`", "`superuser`", "`unknown`"] {
        assert!(
            contract.contains(value),
            "the seed_role vocabulary must document {value}"
        );
    }
    for name in ["MINIO_ROOT_USER", "MINIO_ROOT_PASSWORD"] {
        assert!(
            contract.contains(name),
            "the generated credential {name} must be documented as never emitted"
        );
    }
    assert!(
        contract.contains("are never emitted"),
        "hosted_supervisor_contract must document that generated values stay out of the stream"
    );
    // Kept and pinned rather than dropped: `schema_version: 1` is additive-only
    // and field removal requires a major version.
    assert!(
        contract.contains("dev_login_secret_source"),
        "the deprecated dev_login_secret_source key must stay documented while it is still emitted"
    );
    assert!(
        contract.contains("deprecated"),
        "the contract must say that key is deprecated rather than live"
    );
}

#[test]
fn hosted_supervisor_plan_warnings_are_documented() {
    let contract = agent_contract();
    // The two warnings that survive, and they have different origins: one is
    // read off the supervisor contract, the other off the secret bundle.
    for code in [
        "hosted_seed_mode_superuser_role",
        "hosted_bundle_divergence_collapsed",
    ] {
        assert!(
            contract.contains(code),
            "agent contract must document the {code} plan warning"
        );
    }
    // The warnings are worthless if an agent only meets them after paying for
    // a sandbox, so the contract has to say the preview carries them too.
    assert!(
        contract.contains("`--dry-run` preview plan and the launch plan"),
        "the contract must say which plans carry the hosted warnings"
    );
    // `--branch postgres` is a refusal now, not a warning. Pinning the code
    // alone would pass on a stale paragraph that still called it a warning
    // (this test did exactly that once), so pin the word that decides it.
    assert!(
        contract.contains("`--branch postgres` no longer warns"),
        "the contract must say that branch postgres is refused rather than warned about"
    );
    assert!(
        contract.contains("hosted_branch_unsupported"),
        "the contract must name the refusal that replaced the xata plan warning"
    );
}

/// The exclusion is only trustworthy if an agent can read which side loses and
/// what clears it, so the contract has to name both codes and both escapes.
#[test]
fn launch_time_mutual_exclusion_is_documented_with_both_directions() {
    let contract = agent_contract();
    for code in ["hosted_stack_active", "local_stack_active"] {
        assert!(
            contract.contains(code),
            "the contract must document the {code} launch refusal"
        );
    }
    // The prose is hard-wrapped, so phrase pins compare against a
    // whitespace-normalized copy rather than depending on where a line broke.
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flowed.contains("mutually exclusive"),
        "the contract must state the exclusion in so many words"
    );
    // The two carve-outs an agent will otherwise hit and misread as a bug.
    assert!(
        flowed.contains("Neither fires on `--dry-run`"),
        "the contract must say the exclusion does not refuse a preview"
    );
    assert!(
        flowed.contains("does not block a local launch"),
        "the contract must say a phantom reservation does not block a local launch"
    );
    // The pre-existing-conflict shape.
    assert!(
        contract.contains("hosted_and_local_stack_both_live"),
        "the contract must document the status conflict payload"
    );
}

/// The maturity claim is the one an agent plans its whole run around, so it is
/// pinned to what the code does rather than left to drift. It said hosted
/// Modal was control-plane-only and could not reach a ready state; two cold
/// boots served a host-observed 200 six days before v0.3.0 was tagged (#261).
/// What replaces it must stay honest in both directions: `stack up` reports
/// success only behind the readiness gate, and reaching it depends on the
/// consuming supervisor providing an RLS-subject role.
#[test]
fn hosted_modal_maturity_and_auth_posture_are_documented() {
    let contract = agent_contract();
    assert!(
        !contract.contains("control-plane-only"),
        "a hosted sandbox serves; the contract must not still claim otherwise"
    );
    assert!(
        contract.contains("**A hosted sandbox serves, and `stack up` says so only when it did.**"),
        "the contract must say plainly that a successful hosted launch is one whose API answered"
    );
    assert!(
        contract.contains("exits 0 only after `hosted_ready` reports an observed `200`"),
        "the maturity claim must be anchored to the readiness gate that backs it"
    );
    assert!(
        contract.contains("tests/governance/test_modal_seed_app_role.py"),
        "the contract must name the consuming repo's check that proves the seed role"
    );
    assert!(
        contract.contains("`seed_role_verified`"),
        "the contract must name the supervisor phase that stamps the minted role"
    );
    for name in ["NEURA_SANDBOX_E2E_AUTH", "NEURA_FGA_STUB_ALLOW_ALL"] {
        assert!(
            contract.contains(name),
            "the sandbox's auth posture ({name}) must be documented, not implied"
        );
    }
}

#[test]
fn hosted_image_and_tunnel_events_are_documented_secret_free() {
    let contract = agent_contract();
    assert!(
        contract.contains("`hosted_image`"),
        "agent contract must name the hosted_image event"
    );
    assert!(
        contract.contains("{cache_hit, db_mode, stack}"),
        "hosted_image data must be documented as cache_hit, db_mode, and stack"
    );
    assert!(
        contract.contains("no layer contents"),
        "hosted_image must omit layer contents"
    );
    assert!(
        contract.contains("`hosted_tunnel`"),
        "agent contract must name the hosted_tunnel event"
    );
    assert!(
        contract.contains("{port, role, url}"),
        "hosted_tunnel data must be documented as port, role, and url"
    );
    assert!(
        contract.contains("https URLs and no query strings"),
        "hosted_tunnel URLs must be documented as https without query strings"
    );
}

/// `hosted_sandbox_unreaped` is the one hosted event whose payload carries text
/// the sidecar produced — `reason` is built from a provider error string. Pin
/// both the shape and the redaction claim so neither can drift silently.
#[test]
fn hosted_sandbox_unreaped_event_is_documented_and_claims_redaction() {
    let contract = agent_contract();
    assert!(
        contract.contains("`hosted_sandbox_unreaped`"),
        "agent contract must name the hosted_sandbox_unreaped event"
    );
    assert!(
        contract.contains("{launch_id, sandbox_id, sandbox_name, reason, forced}"),
        "hosted_sandbox_unreaped data must be documented field by field"
    );
    assert!(
        contract.contains("passed through the same redactor as the sidecar's stderr"),
        "the reason field's redaction guarantee must be stated"
    );
    assert!(
        contract.contains("provider token prefixes"),
        "the redactor's value-shaped masking must be documented, not just name filtering"
    );
}

/// The checkout lock is per-worktree while records are per-environment; the
/// contract must say a foreign-environment `down` cannot release it, because
/// that is what stops one checkout billing two concurrent sandboxes.
#[test]
fn checkout_lock_environment_scoping_is_documented() {
    let contract = agent_contract();
    assert!(
        contract.contains("records its owning environment"),
        "the contract must state that the checkout lock records its owner"
    );
    assert!(
        contract.contains("never releases it"),
        "the contract must state that a foreign-environment down does not release the lock"
    );
    // Ownership alone does not identify a lock: a replacement taken out by the
    // same environment is indistinguishable without the nonce, which is what
    // stops a stalled teardown unlinking a live launch's lock.
    assert!(
        contract.contains("per-acquire nonce"),
        "the contract must state that the lock also records a per-acquire identity"
    );
    // Every outcome an agent can read off the event.
    for outcome in [
        "`released`",
        "`absent`",
        "`foreign_owner`",
        "`owner_unknown`",
        "`superseded`",
    ] {
        assert!(
            contract.contains(outcome),
            "the contract must document the {outcome} checkout-lock release outcome"
        );
    }
}

#[test]
fn hosted_readiness_events_are_documented_with_the_000_502_200_rule() {
    let contract = agent_contract();
    for event in ["`hosted_not_ready`", "`hosted_ready`"] {
        assert!(
            contract.contains(event),
            "agent contract must name the {event} event"
        );
    }
    assert!(
        contract.contains("{path, http_class, attempt}"),
        "hosted readiness event data must be documented as path, http_class, and attempt"
    );
    assert!(
        contract.contains("`000`\nand `502` are not ready, only `200` is ready")
            || contract.contains("`000` and `502` are not ready, only `200` is ready"),
        "the contract must state that only 200 is ready"
    );
    assert!(
        contract.contains("/minio/health/ready"),
        "the browser MinIO leg's health path must be documented"
    );
    assert!(
        contract.contains("never exits 0 for\na stack that never served")
            || contract.contains("never exits 0 for a stack that never served"),
        "the contract must promise a hosted launch cannot report success for a dead stack"
    );
}

/// Readiness is not liveness. The Wave-1 gate proved the two are different
/// facts by probing a corpse for four minutes and then reporting it as running,
/// so the contract has to name the poll, its four states, the fail-fast, and —
/// most importantly — that the timeout no longer asserts liveness.
#[test]
fn hosted_liveness_is_documented_as_distinct_from_readiness() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        contract.contains("`hosted_liveness`"),
        "agent contract must name the hosted_liveness event"
    );
    assert!(
        contract.contains("{sandbox_id, state, exit_code}"),
        "the liveness payload must be documented field by field"
    );
    assert!(
        flowed.contains("Readiness is not liveness"),
        "the contract must say the two are different observations"
    );
    for state in ["`running`", "`exited`", "`unknown`", "`not_checked`"] {
        assert!(
            contract.contains(state),
            "the liveness enum must document {state}"
        );
    }
    // The exact overclaim the audit caught, denied in so many words.
    assert!(
        flowed
            .contains("never asserts that a sandbox is running on the strength of a gateway probe"),
        "the contract must deny that a readiness timeout can claim liveness"
    );
    assert!(
        flowed.contains(
            "a death the provider reported without a code stays `null` rather than becoming `0`"
        ),
        "an unreported exit code must be documented as null, not zero"
    );
    assert!(
        contract.contains("`REPOBOX_HOSTED_LIVENESS_INTERVAL_MILLIS`"),
        "the liveness poll cadence control must be named"
    );
    assert!(
        contract.contains("`hosted_sandbox_exited`"),
        "the fail-fast refusal must be named in the prose, not only the table"
    );
    // The read-surface half.
    assert!(
        flowed.contains("additive `liveness` object"),
        "stack status must document its liveness key"
    );
    assert!(
        flowed.contains(
            "A sandbox whose `liveness.state` is `exited` reports `health_state: unhealthy`"
        ),
        "status must document that an exited sandbox is unhealthy, not starting"
    );
    // The gate's half of the same arithmetic. A poll awaited under the
    // sidecar's 300s control deadline could push `stack up` minutes past the
    // budget it promised, so the bound is part of the contract, not an
    // implementation detail.
    assert!(
        flowed.contains("A poll can never outlive the readiness budget that started it"),
        "the contract must promise that a liveness poll cannot overshoot the readiness budget"
    );
    assert!(
        flowed.contains("the smaller of a 60s ceiling and the budget still left"),
        "the gate's liveness bound must be stated, not merely asserted to exist"
    );
    // The cost of the poll, quantified. "dearer than the HTTP probe" is not a
    // budget; a read surface has to name its ceiling.
    assert!(
        flowed.contains("the poll runs under a 15s ceiling of its own"),
        "the status liveness poll's ceiling must be documented next to the 10s HTTP figure"
    );
    assert!(
        flowed.contains(
            "the worst case for a hosted `stack status` is one 10s HTTP request timeout plus one 15s poll"
        ),
        "the worst case for a hosted stack status must be stated"
    );
}

/// ADR 0001 PR5. The pins here assert the **live** behaviour — the source
/// vocabulary, the redaction guarantee, the honest EOF, and the follow-cancel
/// semantics — rather than the absence of the "lands in Wave 2" prose, which
/// deleting the feature would also satisfy.
#[test]
fn hosted_log_streaming_is_documented_end_to_end() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        contract.contains("### Hosted stack logs"),
        "the contract must have a hosted logs section"
    );
    assert!(
        contract.contains("/tmp/neura-logs/"),
        "the certified log surface must be named"
    );
    // The design choice the ADR made, stated where an agent will read it.
    assert!(
        flowed.contains("It does **not** read the sandbox's entrypoint stdout"),
        "the rejected alternative must be documented, not implied"
    );
    // Every source an agent may pass, and the alias table.
    for (source, _) in repobox_runtime_modal::HOSTED_LOG_SOURCES {
        assert!(
            contract.contains(&format!("`{source}`")),
            "the hosted log source `{source}` must be documented"
        );
    }
    assert!(
        flowed.contains("`web` -> `frontend`"),
        "the binding alias table must be documented"
    );
    // Events, field by field.
    assert!(contract.contains("`hosted_log_source`"));
    assert!(
        contract.contains("{binding, source, path, tail, follow, sandbox_id}"),
        "the hosted_log_source payload must be documented field by field"
    );
    assert!(contract.contains("`hosted_log`"));
    assert!(
        flowed.contains("`hosted_log` stays `{binding, stream, line}` per line"),
        "the per-line payload must be documented"
    );
    assert!(contract.contains("`hosted_log_eof`"));
    assert!(
        contract.contains("{binding, source, lines, stream_errors, exit_code, reason}"),
        "the hosted_log_eof payload must be documented field by field"
    );
    assert!(
        flowed.contains("`hosted_log` also carries an additive `source`"),
        "the joinable key between the two log events must be documented"
    );
    // The redaction guarantee, stated as a guarantee.
    assert!(
        flowed.contains("**Every line is redacted**, by name-adjacency and by shape"),
        "the redaction claim must be explicit and say how it works"
    );
    assert!(
        flowed.contains("[redacted: line named a secret]"),
        "the whole-line replacement must be documented verbatim"
    );
    // …and the limit of it, in the same place. A guarantee stated without its
    // boundary is the failure this pin exists to stop: the shape redactor
    // cannot see a credential it was never handed the value of.
    assert!(
        flowed.contains("This is a *shape* redactor, not a literal-value one"),
        "the redaction guarantee must state what it does not cover"
    );
    assert!(
        flowed.contains("any bare 32+ character alphanumeric value"),
        "the rule that catches the launcher's own generated credentials must be documented"
    );
    assert!(
        flowed.contains("Merely *naming* a secret does not delete a line"),
        "the contract must say the supervisor's own diagnostics survive"
    );
    // Honest EOF.
    assert!(
        flowed.contains("it is `null` — not `0` — when no exit was observed"),
        "an unobserved remote exit must be documented as null, not zero"
    );
    for reason in ["`remote_exit`", "`stream_ended`", "`interrupted`"] {
        assert!(
            contract.contains(reason),
            "the {reason} EOF reason must be documented"
        );
    }
    // Follow-cancel semantics: the ADR's constraint, in the contract.
    assert!(
        flowed
            .contains("An interrupt closes the sidecar's stdin, which cancels the **remote** read"),
        "the follow-cancel mechanism must be documented"
    );
    assert!(
        contract.contains("`hosted_log_source_unknown`")
            && contract.contains("`hosted_log_unavailable`"),
        "both hosted log refusals must be named in the prose"
    );
}

/// The `hosted_operation_unsupported` suggestion is pinned byte-for-byte by the
/// error table, so it can only stop naming hosted logs as pending if the doc
/// moves with the catalog. Guard the direction that matters: after PR5 nothing
/// in the contract may still tell an agent hosted log streaming is unshipped.
#[test]
fn the_contract_no_longer_defers_hosted_logs_to_a_future_wave() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    for stale in [
        "hosted log streaming lands in Wave 2",
        "Hosted `repobox stack logs` streaming lands in Wave 2",
        "hosted streaming, exec, and restart land in Wave 2",
    ] {
        assert!(
            !flowed.contains(stale),
            "the contract still defers hosted logs: {stale}"
        );
    }
    // And the positive claim, so this pin cannot be satisfied by deletion.
    assert!(
        flowed.contains("`repobox stack logs` reads the sandbox's log surface"),
        "the maturity note must say hosted logs work"
    );
}

#[test]
fn the_contract_denies_that_detach_skips_the_hosted_readiness_gate() {
    let contract = agent_contract();
    assert!(
        contract.contains("`--detach` does **not** skip the gate"),
        "the contract must state that --detach cannot opt out of the readiness gate"
    );
    assert!(
        contract.contains("`REPOBOX_HOSTED_SKIP_READY=1`"),
        "the one readiness opt-out must be named"
    );
    assert!(
        contract.contains("`REPOBOX_HOSTED_STATUS_PROBE=0`"),
        "the status probe's cost and its opt-out must be documented"
    );
}

/// Hosted `stack exec` used to be a refusal, and the pin that guarded it was a
/// bare `` `stack exec` `` substring — satisfiable by any prose, including prose
/// announcing the refusal's removal. These pin the *live* behaviour instead:
/// the event and its exact payload, exit-code propagation, argv-as-a-vector,
/// and the redaction guarantee on streamed output.
#[test]
fn hosted_exec_is_documented_with_exit_code_propagation_and_redaction() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        contract.contains("`hosted_exec`"),
        "agent contract must name the hosted_exec event"
    );
    assert!(
        contract.contains("{argv_head, returncode}"),
        "hosted_exec data must be documented as argv_head and returncode"
    );
    assert!(
        flowed.contains("`argv_head` is `argv[0]` alone, never the command's arguments"),
        "the contract must say the command's own arguments never reach the event"
    );
    assert!(
        flowed.contains("runs **inside the sandbox**"),
        "the contract must say hosted exec runs in the sandbox, not on the host"
    );
    assert!(
        flowed.contains("The command's own exit status is then this process's exit status"),
        "exit-code propagation is the whole point of this increment and must be promised"
    );
    assert!(
        flowed.contains("fails with `hosted_sidecar_failed` rather than reporting success"),
        "a returncode-less response must be documented as a failure, not a zero"
    );
    assert!(
        flowed.contains("never joined into a shell string"),
        "argv must be documented as a vector so an agent knows quoting is not needed"
    );
    assert!(
        flowed.contains("`[redacted: line named a secret]`"),
        "streamed remote output must document what a dropped line looks like"
    );
    assert!(
        contract.contains(r#"{service: "sandbox", stream, line}"#),
        "the streamed log event's shape must be documented"
    );
    assert!(
        flowed.contains("`{command, environment, runtime, argv_head, workdir, executed: false}`"),
        "the hosted exec preview's receipt shape must be documented"
    );
    // Two facts an agent will otherwise discover by having a command hang or a
    // sandbox keep billing.
    assert!(
        flowed.contains("Stdin is **not** forwarded"),
        "the contract must say the remote command reads no input"
    );
    assert!(
        flowed.contains("does not stop the remote command immediately"),
        "the contract must not overclaim what killing the sidecar cancels"
    );
}

/// The corrections a verification pass found by executing this path. Each of
/// these is a promise the contract used to make that the code did not keep, or
/// a limit an agent would otherwise discover by leaking a secret, losing a
/// command's output, or waiting out a command it thought it had cancelled.
#[test]
fn hosted_exec_documents_the_limits_that_bite_an_agent() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    // Redaction is by shape, so it is best-effort — saying so is the only
    // thing that stops an agent trusting it with `printenv`.
    assert!(
        flowed.contains("best-effort"),
        "the contract must not present shape-based redaction as complete"
    );
    assert!(
        flowed.contains("Do not `exec` a command whose job is to print a secret value"),
        "the contract must tell an agent what the redactor cannot cover"
    );
    for shape in [
        r#"`"name": "value"`"#,
        "`Authorization:`",
        "credential-bearing header",
    ] {
        assert!(
            flowed.contains(shape),
            "the redactor's {shape} coverage must be documented"
        );
    }
    // An interrupt now answers; it used to be swallowed while the contract
    // claimed a mechanism no code implemented.
    assert!(
        flowed.contains("fails the command with `operation_interrupted`"),
        "the contract must say what an interrupt actually does"
    );
    // Output is bounded at both ends, and a lost line says so.
    assert!(
        flowed.contains("reported as dropped rather than silently discarded"),
        "the contract must say a dropped output line is reported"
    );
    assert!(
        flowed.contains("lost part of the command's output"),
        "losing a command's output must be documented as a failure, not a zero"
    );
    // The command runs where the receipt says it runs.
    assert!(
        flowed.contains("a command that ran anywhere else fails"),
        "the contract must say the working directory is verified, not assumed"
    );
    // The exec budget is not the launch budget.
    assert!(
        contract.contains("`REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS`"),
        "the exec-specific deadline override must be named"
    );
    // And a failed exec must never send an agent to tear the sandbox down.
    assert!(
        flowed.contains("**not** to run `repobox stack down`"),
        "the contract must say an exec failure leaves the sandbox up"
    );
}

/// The generic refusal row has to describe the verbs that actually raise it.
///
/// It outlived every verb that raised it once — PR5 implemented `logs`, PR7
/// implemented `exec` and gave `restart` its own code, and
/// `hosted_exec_unsupported` left the catalog entirely — and the row then said
/// "no stack verb emits this today" for long enough that `stack sync` shipped
/// raising it and the sentence went quietly false. `documented == catalog`
/// compares code *sets*, not narrative, so neither shape is visible to it.
///
/// So the pin is on the live claim rather than on the absence of one: the row
/// names `sync` and `restart`, and still refuses the vocabulary of a verb
/// deferred to a future increment.
#[test]
fn the_generic_hosted_refusal_row_names_the_verbs_that_raise_it() {
    let contract = agent_contract();
    let row = contract
        .lines()
        .find(|line| line.starts_with("| `hosted_operation_unsupported` |"))
        .expect("the contract documents hosted_operation_unsupported");
    for verb in ["`stack sync`", "`stack restart`"] {
        assert!(
            row.contains(verb),
            "the row must name {verb}, which raises this code on a --runtime the record contradicts: {row}"
        );
    }
    assert!(
        !row.contains("No stack verb emits this today"),
        "`stack sync` raises it, so the row may not claim nothing does: {row}"
    );
    for stale in [
        "`stack logs` is the only verb",
        "lands in Wave 2",
        "ADR 0001 PR5)",
        "has no hosted implementation in this release. No stack verb",
    ] {
        assert!(
            !row.contains(stale),
            "the row still defers a shipped verb to a future increment: {row}"
        );
    }
    assert!(
        StackErrorCode::from_code("hosted_exec_unsupported").is_none(),
        "the removed code must stay removed"
    );
}

/// The restart refusal survives, so its pin must be the *reason* — a pin on the
/// code alone would still pass if the row degraded back to "not implemented
/// yet", which is the claim this increment proved wrong.
#[test]
fn hosted_restart_refusal_documents_why_modal_cannot_restart_in_place() {
    let contract = agent_contract();
    let flowed = contract.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        contract.contains("hosted_restart_unsupported"),
        "the contract must name the restart refusal"
    );
    assert!(
        flowed.contains("Modal has no in-place restart"),
        "the contract must say why restart is refused, not merely that it is"
    );
    assert!(
        flowed.contains("a sandbox's entrypoint is the sandbox"),
        "the contract must give the reason in Modal's own terms"
    );
    assert!(
        flowed.contains(
            "Use `repobox stack down` then `repobox stack up --hosted modal` for that, or `repobox stack exec` to run something inside the sandbox you already have."
        ),
        "the contract must name what to do instead"
    );
}

#[test]
fn hosted_read_surfaces_are_documented_including_the_readiness_opt_out() {
    let contract = agent_contract();
    assert!(
        contract.contains("`runtime.readiness: \"not_checked\"`"),
        "an opted-out gate must be documented as reporting not_checked readiness"
    );
    assert!(
        contract.contains(
            "{driver, location, sandbox_id, sandbox_name, gateway_url, minio_url, readiness}"
        ),
        "the runtime block's key set must be documented"
    );
    assert!(
        contract.contains("`not_checked`, `unknown`, `not_ready`, or `ready`"),
        "the readiness enum must be documented"
    );
    assert!(
        contract.contains("data is `{workspace, environment, running, runtime}`"),
        "stack list must document its hosted runtime key"
    );
    assert!(
        contract.contains("`urls.api` = `{gateway}/api-backend/`"),
        "stack url must document the hosted gateway mapping"
    );
    assert!(
        contract.contains("`detail: in-sandbox process`"),
        "hosted status rows must be documented as in-sandbox"
    );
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
fn stack_error_table_rejects_code_fenced_pseudo_table() {
    let contract = wrap_stack_error_table_in_fence(&agent_contract());
    let error = validate_stack_error_table(&contract).unwrap_err();

    assert!(error.contains("rendered Markdown table"), "{error}");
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
fn config_help_topic_names_both_manifests_and_workspace_init() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["help", "config", "--json", "--no-input"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["topic"], "config");
    let text = value["data"]["text"].as_str().unwrap();
    assert!(text.contains(".repobox.yml"), "{text}");
    assert!(text.contains("repobox.workspace.yml"), "{text}");
    assert!(text.contains("init --workspace"), "{text}");
    assert!(text.contains("config validate"), "{text}");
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

/// The TTL reap's contract, pinned on the claims that only hold while the reap
/// actually works. Each assertion below names a behaviour a reader would act
/// on — the selection rule, the identity rule, the honesty rules — so prose
/// that merely announced the feature's removal could not satisfy it.
/// `crates/repobox/tests/hosted_reap.rs` pins the two event payloads against
/// what `stack prune` really emits, so the shapes here cannot drift either.
#[test]
fn hosted_reap_events_and_their_selection_rule_are_documented() {
    let contract = agent_contract();
    for event in ["`hosted_reap_planned`", "`hosted_reaped`"] {
        assert!(
            contract.contains(event),
            "agent contract must name the {event} event"
        );
    }
    assert!(
        contract.contains(
            "{sandbox_id, reason, owned_xata, launch_id, sandbox_name, environment, expires_at, proven}"
        ),
        "hosted_reap_planned data must be documented field by field"
    );
    assert!(
        contract.contains(
            "{sandbox_id, already_gone, launch_id, record_deleted, lock_release, unproven}"
        ),
        "hosted_reaped data must be documented field by field"
    );
    assert!(
        contract.contains("it is never emitted under `--dry-run`"),
        "the contract must say a dry run reaps nothing"
    );
    assert!(
        contract.contains("A record's own expiry governs, alone"),
        "the expiry-vs-`--older-than` precedence must be stated, not inferred"
    );
    assert!(
        contract.contains("cannot terminate a sandbox that is inside its TTL"),
        "the contract must promise prune never ends a live hosted launch"
    );
    // The promise above is only true because an unreadable `expires_at` still
    // has `launched_at + ttl_seconds` behind it. Without the fallback named
    // here, one mangled timestamp drops a seconds-old launch onto the floor and
    // `--older-than 0h` ends it — the contract would be promising something the
    // product does not do.
    assert!(
        contract.contains("or `launched_at + ttl_seconds` when `expires_at` cannot be read"),
        "the derived expiry that makes the TTL promise true must be documented"
    );
    assert!(
        contract.contains(
            "`--older-than` is the floor only for a record with no readable expiry at all"
        ),
        "the floor's narrow role must be documented"
    );
    assert!(
        contract.contains("the one classification that can end a launch whose remaining TTL nothing on disk can name"),
        "the residual case the floor still decides must not be hidden"
    );
    assert!(
        contract.contains("`stack prune` requires `--older-than DURATION`"),
        "the flag the hosted backstop is unreachable without must be documented as required"
    );
}

/// The reap's three honesty rules: an unreadable tree is not a clean machine, a
/// lock is released by identity or not at all, and an unproven terminate says
/// so instead of claiming a kill.
#[test]
fn the_hosted_reaps_honesty_rules_are_documented() {
    let contract = agent_contract();
    assert!(
        contract
            .contains("`null` — never an empty list — when the state tree could not be enumerated"),
        "the contract must deny that an unreadable tree reads as a clean machine"
    );
    assert!(
        contract.contains(
            "released only when the record names that exact lock by fingerprint and per-acquire nonce"
        ),
        "lock release must be documented as an identity operation, not a pathname one"
    );
    assert!(
        contract.contains(
            "a reap can never free another checkout's lock even when both name the same environment"
        ),
        "the same-environment case is the one ownership alone cannot decide"
    );
    assert!(
        contract.contains("keeps both its record and its lock"),
        "a proven record whose terminate failed must be documented as kept"
    );
    assert!(
        contract.contains(
            "`Sandbox.list()` tag matches are a hint for that lookup, never authority to terminate"
        ),
        "ADR 0001 §9's terminate-authority rule must be in the contract"
    );
    assert!(
        contract.contains("a clean prune here says nothing about sandboxes another host launched"),
        "the per-machine registry must not be documented as global cleanliness"
    );
    assert!(
        contract.contains("may keep billing until its own timeout"),
        "an unproven terminate's cost must be stated"
    );
    // The general rule, not the special case it replaced. A local toolchain
    // failure was only ever one shape of "we did not observe anything"; an
    // unreadable listing and a lookup that errored are others, and the earlier
    // pin on the toolchain sentence alone would have passed while those two
    // still deleted a live sandbox's only handle.
    assert!(
        contract.contains("**Every other failure keeps the record and its lock**"),
        "only proven absence may delete; every other failure must be documented as kept"
    );
    assert!(
        contract.contains("a fate that could not be determined is not a sandbox that is gone"),
        "the contract must name the inversion this reap must never perform"
    );
    assert!(
        contract.contains("which the sidecar reports as `hosted_sandbox_absent`"),
        "the one code that licenses a delete must be named, not left implicit"
    );
    assert!(
        contract.contains("the next prune pass retries it"),
        "keeping a record is only honest if the retry is documented"
    );
    assert!(
        contract.contains("still names every sandbox it already terminated"),
        "the per-record streaming guarantee is what an interrupted prune is read from"
    );
    assert!(
        contract.contains(
            "a Xata *credential* that will not load runs the machine-wide hosted reap **before** the refusal is raised"
        ),
        "the credential path must document that the billing backstop still runs"
    );
    // Issue #252's per-provider rule. Each pin is a promise an agent branches
    // on: which key names the absent surface, that a skipped half is `null`
    // rather than a zero, and that skipping one provider cannot enlarge what
    // the other one deletes.
    assert!(
        contract.contains("**Remote surfaces are reported per provider.**"),
        "the per-provider credential rule must be documented"
    );
    for key in [
        "`data.providers`",
        "`data.skipped_providers`",
        "`modal_credentials_missing`",
        "`data.hosted.sandboxes`",
    ] {
        assert!(
            contract.contains(key),
            "the per-provider envelope must document {key}"
        );
    }
    assert!(
        contract.contains(
            "Only a posture carrying **neither** credential refuses, with `xata_api_key_missing` and exit 4 exactly as before"
        ),
        "the one posture that still refuses must be named, with its code and exit status"
    );
    assert!(
        contract.contains("**A skip on one provider never widens what the other reaps**"),
        "the guard invariant the per-provider gate must not weaken has to be stated"
    );
    assert!(
        contract.contains("a malformed workspace manifest, a project config that will not parse"),
        "the refusals that are raised as themselves rather than diverted must be named"
    );
}

/// `lock_release` is the field an agent reads to decide whether a checkout is
/// free again, so its whole vocabulary has to be documented — including the two
/// tokens the reap adds to the lock's own five, and the failure shape.
#[test]
fn the_hosted_reaps_lock_release_vocabulary_is_documented() {
    let contract = agent_contract();
    assert!(
        contract.contains(
            "`unrecorded` when the record named no resolvable lock, `not_attempted` when the record was kept"
        ),
        "the two tokens the reap adds to the lock's own five must be documented"
    );
    assert!(
        contract.contains("`failed:<error code>` when the removal itself errored"),
        "a lock removal that errored must be documented as its own outcome, not as a release"
    );
}

/// The ADR 0002 error ledger, pinned to the catalog it claims to describe.
///
/// This table drifted three separate times in one day — exits that were
/// guessed before the code existed, `planned` rows for codes that had landed,
/// and a prose count that no longer matched the rows beneath it. Each time a
/// commit fixed it and the next increment re-broke it, because the one thing
/// the table did not have was a test. `docs/agent-contract.md` has had one
/// since the first error code shipped and has never drifted.
///
/// Three properties, and deliberately only three. The ledger is prose about a
/// design and must stay free to say things the catalog cannot: which PR
/// introduced a code, and which codes are still ahead of the branch. What it
/// may not do is disagree with the catalog about a code's **name**, its
/// **exit**, or claim a code has **landed** when nothing raises it.
#[test]
fn adr_0002_error_ledger_matches_the_catalog() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let adr = fs::read_to_string(repository.join("docs/decisions/0002-runtime-daytona.md"))
        .expect("ADR 0002 is part of this crate's documentation contract");
    let section = adr
        .split_once("## 10. New error codes")
        .expect("ADR 0002 must keep its error-code section")
        .1
        .split("\n## ")
        .next()
        .unwrap();

    let mut rows = Vec::new();
    for line in section.lines() {
        let columns = line.split('|').collect::<Vec<_>>();
        // `| code | exit | first PR | on the branch |` is six pieces once the
        // empty edges are counted; the header and divider are skipped by the
        // backtick test, which only a code row passes.
        if columns.len() != 6 {
            continue;
        }
        let code = columns[1].trim().trim_matches('*').trim_matches('`');
        let Ok(exit) = columns[2].trim().parse::<u8>() else {
            continue;
        };
        if !columns[1].contains('`') {
            continue;
        }
        rows.push((code.to_owned(), exit, columns[4].trim().to_owned()));
    }
    assert!(
        rows.len() >= 15,
        "the ADR error ledger parsed {} rows, which means its shape changed and this test stopped reading it",
        rows.len()
    );

    let catalog = StackErrorCode::ALL
        .iter()
        .map(|code| (code.code(), code.kind().exit_code()))
        .collect::<std::collections::BTreeMap<_, _>>();

    let mut landed = 0_usize;
    let mut removed = 0_usize;
    for (code, exit, state) in &rows {
        match state.as_str() {
            "landed" => {
                landed += 1;
                let actual = catalog.get(code.as_str()).unwrap_or_else(|| {
                    panic!("ADR 0002 marks `{code}` as landed, but no such code is in the catalog")
                });
                assert_eq!(
                    actual, exit,
                    "ADR 0002 gives `{code}` exit {exit}; the catalog assigns {actual}, and the catalog is what an agent observes"
                );
            }
            "planned" => assert!(
                !catalog.contains_key(code.as_str()),
                "ADR 0002 still marks `{code}` as planned, but it is in the catalog now"
            ),
            // A code a later addendum deleted with the behaviour it reported.
            // The row stays as the record; the catalog must not carry it.
            "removed" => {
                removed += 1;
                assert!(
                    !catalog.contains_key(code.as_str()),
                    "ADR 0002 marks `{code}` as removed, but it is still in the catalog"
                );
            }
            other => panic!(
                "ADR 0002's `on the branch` column must be `landed`, `planned` or `removed`, not `{other}` (for `{code}`)"
            ),
        }
    }

    // The prose count above the table is part of the same claim, and it is
    // what drifted on the pass that fixed the rows.
    let spelled = [
        (0, "zero"),
        (1, "one"),
        (2, "two"),
        (3, "three"),
        (4, "four"),
        (5, "five"),
        (6, "six"),
        (7, "seven"),
        (8, "eight"),
        (9, "nine"),
        (10, "ten"),
        (11, "eleven"),
        (12, "twelve"),
        (13, "thirteen"),
        (14, "fourteen"),
        (15, "fifteen"),
        (16, "sixteen"),
        (17, "seventeen"),
        (18, "eighteen"),
        (19, "nineteen"),
        (20, "twenty"),
    ]
    .into_iter()
    .collect::<std::collections::BTreeMap<usize, &str>>();
    let expect_landed = spelled[&landed];
    let expect_planned = spelled[&(rows.len() - landed - removed)];
    assert!(
        section.contains(&format!("the {expect_landed} marked **landed**")),
        "the ADR says something other than `the {expect_landed} marked **landed**`, but {landed} of its {} rows are landed",
        rows.len()
    );
    assert!(
        section.contains(&format!("the other {expect_planned} arrive")),
        "the ADR says something other than `the other {expect_planned} arrive`, but {} of its rows are planned",
        rows.len() - landed - removed
    );
    let expect_removed = spelled[&removed];
    assert!(
        removed == 0 || section.contains(&format!("the {expect_removed} marked **removed**")),
        "the ADR says something other than `the {expect_removed} marked **removed**`, but {removed} of its rows are removed"
    );
}
