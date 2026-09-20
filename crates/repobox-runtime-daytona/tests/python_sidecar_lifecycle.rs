#![cfg(unix)]

//! The shipped `daytona_sidecar.py`, executed.
//!
//! Every other test in this crate drives Rust that *reads* a sidecar response,
//! so the create parameters, the delete's wait semantics, the supervisor axis
//! and the explicit-config rule would never be run by CI at all. This runs the
//! real script against the fake SDK under `tests/fixtures/fake_daytona`, which
//! is the only part that cannot be exercised without a live, billed sandbox.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

struct Harness {
    directory: tempfile::TempDir,
}

impl Harness {
    fn new() -> Option<Self> {
        if Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping: python3 is not on PATH");
            return None;
        }
        Some(Self {
            directory: tempfile::tempdir().expect("sidecar harness"),
        })
    }

    fn sidecar() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("python/daytona_sidecar.py")
    }

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_daytona")
    }

    fn call_log(&self) -> Vec<Value> {
        let path = self.directory.path().join("calls.jsonl");
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("the call log is JSONL"))
            .collect()
    }

    /// Every call the fake recorded whose first element is `name`.
    fn calls(&self, name: &str) -> Vec<Value> {
        self.call_log()
            .into_iter()
            .filter(|call| call[0] == name)
            .collect()
    }

    /// Run one verb and return every JSON line it printed.
    ///
    /// The fake package directory goes on `PYTHONPATH` **alongside** the shared
    /// `allowlist.py` directory: replacing the variable with the stub alone
    /// would hide the sidecar behind its own missing-allowlist refusal, which
    /// is a real failure these tests are not trying to provoke.
    fn run(&self, verb: &str, environment: &[(&str, &str)], request: &Value) -> Vec<Value> {
        let mut command = Command::new("python3");
        command
            .arg(Self::sidecar())
            .arg(verb)
            // The production sidecar runs with the developer's worktree as
            // cwd. Running here from a directory that is *not* the fixture
            // directory is what makes the explicit-config assertion meaningful.
            .current_dir(self.directory.path())
            .env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(&Self::fixtures()),
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("DAYTONA_API_KEY", "fake")
            .env("DAYTONA_FAKE_CALL_LOG", self.directory.path().join("calls.jsonl"))
            .env_remove("DAYTONA_API_URL")
            .env_remove("DAYTONA_TARGET")
            .env_remove("DAYTONA_ORGANIZATION_ID")
            .env_remove("REPOBOX_MODAL_SECRET_FILE")
            .env_remove("DAYTONA_FAKE_R2_OBJECTS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in repobox_runtime_daytona::dump::R2_ENV_NAMES {
            // A developer's own shell may export these. The unsupported
            // refusal is only testable from a known-empty environment.
            command.env_remove(name);
        }
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("spawn the sidecar");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().expect("run the sidecar");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|_| panic!("non-JSON stdout: {line}"))
            })
            .collect()
    }

    /// Write a 0600 secret bundle and return the variable pointing at it.
    fn secret_file(&self, bundle: &Value) -> PathBuf {
        let path = self.directory.path().join("bundle.json");
        fs::write(&path, bundle.to_string()).expect("write the bundle");
        path
    }
}

fn response(lines: &[Value]) -> &Value {
    lines
        .iter()
        .find(|line| line["event"] == "result" || line["ok"] != Value::Bool(true))
        .expect("the sidecar emits a structured response")
}

fn data(lines: &[Value]) -> &Value {
    &response(lines)["data"]
}

/// Acceptance 1, 2: create sends exactly the documented intervals and
/// `ephemeral=false`, is private unless asked, and passes no `Resources`, no
/// `os_user` and no `auto_pause_interval` — all three of which the fake's
/// params object refuses outright.
#[test]
fn create_sends_the_documented_intervals_and_is_private_by_default() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "create",
        &[],
        &json!({
            "snapshot": "neura-base-20260919-2",
            "labels": {"purpose": "repobox-hosted", "launch_id": "launch-1"},
            "intervals": {
                "ttl_minutes": 0,
                "auto_stop_interval": 60,
                "auto_archive_interval": 10080,
                "auto_delete_interval": -1,
            },
            "ephemeral": false,
            "public": false,
            "ports": [8080, 9000],
            "timeout_s": 0,
        }),
    );

    let sent = &harness.calls("create")[0][1];
    assert_eq!(sent["ttl_minutes"], 0);
    assert_eq!(sent["auto_stop_interval"], 60);
    assert_eq!(sent["auto_archive_interval"], 10080);
    assert_eq!(sent["auto_delete_interval"], -1);
    assert_eq!(sent["ephemeral"], false);
    assert_eq!(sent["public"], false);
    assert_eq!(data(&lines)["sandbox_id"], "sb-fake");
    assert_eq!(data(&lines)["repobox_state"], "running");
    assert_eq!(
        data(&lines)["preview_hosts"]["8080"],
        "https://8080-sb-fake.daytonaproxy01.net",
        "the hostname is read from get_preview_link, never composed"
    );

    let public = harness.run(
        "create",
        &[],
        &json!({
            "snapshot": "s",
            "labels": {"purpose": "repobox-hosted", "launch_id": "launch-2"},
            "public": true,
            "intervals": {
                "ttl_minutes": 0,
                "auto_stop_interval": 60,
                "auto_archive_interval": 10080,
                "auto_delete_interval": -1,
            },
            "ports": [8080],
        }),
    );
    assert_eq!(data(&public)["public"], true);
    assert_eq!(harness.calls("create")[1][1]["public"], true);
}

/// Acceptance 3: the bundle is narrowed to the shared allowlist, and no
/// DENY-listed name and no `DAYTONA_*` name survives into `env_vars`.
#[test]
fn create_injects_no_denied_and_no_daytona_name() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let bundle = harness.secret_file(&json!({
        "WORKOS_API_KEY": "kept",
        "DATABASE_URL": "kept",
        "DAYTONA_API_KEY": "must-not-travel",
        "DAYTONA_ORGANIZATION_ID": "must-not-travel",
        "MODAL_TOKEN_SECRET": "must-not-travel",
        "INFISICAL_TOKEN": "must-not-travel",
        "RAILWAY_TOKEN": "must-not-travel",
        "XATA_ORG_API_KEY": "must-not-travel",
        "NOT_ON_THE_LIST": "must-not-travel",
    }));
    let lines = harness.run(
        "create",
        &[(
            "REPOBOX_MODAL_SECRET_FILE",
            bundle.to_str().expect("utf-8 bundle path"),
        )],
        &json!({
            "snapshot": "s",
            "labels": {"purpose": "repobox-hosted", "launch_id": "launch-3"},
            "intervals": {
                "ttl_minutes": 0,
                "auto_stop_interval": 60,
                "auto_archive_interval": 10080,
                "auto_delete_interval": -1,
            },
            "ports": [8080],
        }),
    );

    let names = data(&lines)["env_var_names"]
        .as_array()
        .expect("env_var_names")
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["DATABASE_URL", "WORKOS_API_KEY"]);
    let sent = harness.calls("create")[0][1]["env_vars"]
        .as_object()
        .expect("env_vars")
        .clone();
    for denied in [
        "DAYTONA_API_KEY",
        "DAYTONA_ORGANIZATION_ID",
        "MODAL_TOKEN_SECRET",
        "INFISICAL_TOKEN",
        "RAILWAY_TOKEN",
        "XATA_ORG_API_KEY",
        "NOT_ON_THE_LIST",
    ] {
        assert!(
            !sent.contains_key(denied),
            "{denied} must never reach a sandbox"
        );
    }
    assert!(
        !bundle.exists(),
        "the plaintext bundle must be unlinked by the process that read it"
    );
}

/// Acceptance 4, 5: an accepted delete is not an observed absence, and a
/// delete against a sandbox that is already gone is idempotent success.
#[test]
fn delete_reports_only_what_it_observed() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let fire_and_forget = harness.run("delete", &[], &json!({"sandbox_id": "sb-1", "wait": false}));
    assert_eq!(data(&fire_and_forget)["delete_requested"], true);
    assert_eq!(
        data(&fire_and_forget)["observed_absent"],
        false,
        "wait=false returns as soon as the request is accepted; that is not an absence"
    );
    assert_eq!(
        harness.calls("delete")[0][2],
        false,
        "the wait flag must reach the SDK"
    );

    let waited = harness.run("delete", &[], &json!({"sandbox_id": "sb-1", "wait": true}));
    assert_eq!(data(&waited)["observed_absent"], true);

    let gone = harness.run(
        "delete",
        &[("DAYTONA_FAKE_ABSENT", "1")],
        &json!({"sandbox_id": "sb-1", "wait": false}),
    );
    assert_eq!(data(&gone)["already_gone"], true);
    assert_eq!(data(&gone)["observed_absent"], true);
    assert_eq!(data(&gone)["delete_requested"], false);
}

/// Acceptance 6: every state collapses to its documented phase, and an `error`
/// sandbox reports its reason without being treated as absent.
#[test]
fn poll_collapses_every_state_and_an_error_sandbox_is_not_absent() {
    let Some(harness) = Harness::new() else {
        return;
    };
    for (state, phase) in [
        ("started", "running"),
        ("creating", "creating"),
        ("resuming", "creating"),
        ("stopped", "stopped"),
        ("stopping", "stopped"),
        ("archived", "archived"),
        ("error", "failed"),
        ("build_failed", "failed"),
        // Not `absent`: only a 404 on a later lookup proves that.
        ("destroying", "stopped"),
    ] {
        let lines = harness.run(
            "poll",
            &[("DAYTONA_FAKE_STATE", state)],
            &json!({"sandbox_id": "sb-1"}),
        );
        assert_eq!(data(&lines)["repobox_state"], phase, "state {state}");
        assert_eq!(data(&lines)["state"], state);
    }

    let failed = harness.run(
        "poll",
        &[
            ("DAYTONA_FAKE_STATE", "error"),
            ("DAYTONA_FAKE_ERROR_REASON", "snapshot pull failed"),
            ("DAYTONA_FAKE_RECOVERABLE", "1"),
        ],
        &json!({"sandbox_id": "sb-1"}),
    );
    assert_eq!(data(&failed)["error_reason"], "snapshot pull failed");
    assert_eq!(data(&failed)["recoverable"], true);

    let absent = harness.run(
        "poll",
        &[("DAYTONA_FAKE_ABSENT", "1")],
        &json!({"sandbox_id": "sb-1"}),
    );
    assert_eq!(
        response(&absent)["kind"],
        "sandbox_absent",
        "a typed 404 is the only thing that reports absence"
    );

    let unreadable = harness.run(
        "poll",
        &[("DAYTONA_FAKE_5XX", "1")],
        &json!({"sandbox_id": "sb-1"}),
    );
    assert_eq!(
        response(&unreadable)["kind"],
        "sidecar_failed",
        "a 502 is a failure to look and must never read as absence"
    );
}

/// Acceptance 7, 9: an unreadable exit code is `unknown` and never `exited`,
/// and `poll` never bumps the activity keepalive.
#[test]
fn the_supervisor_axis_never_invents_an_exit_and_poll_is_not_a_keepalive() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let request = json!({"sandbox_id": "sb-1", "session_id": "s", "command_id": "c"});

    for (mode, status) in [
        ("running", "running"),
        ("raise", "unknown"),
        ("no_status", "unknown"),
    ] {
        let lines = harness.run("poll", &[("DAYTONA_FAKE_SUPERVISOR", mode)], &request);
        assert_eq!(
            data(&lines)["supervisor"]["status"],
            status,
            "supervisor mode {mode}"
        );
        assert_eq!(data(&lines)["supervisor"]["exit_code"], Value::Null);
    }

    let exited = harness.run("poll", &[("DAYTONA_FAKE_SUPERVISOR", "1")], &request);
    assert_eq!(data(&exited)["supervisor"]["status"], "exited");
    assert_eq!(data(&exited)["supervisor"]["exit_code"], 1);

    let unstarted = harness.run("poll", &[], &json!({"sandbox_id": "sb-1"}));
    assert_eq!(data(&unstarted)["supervisor"]["status"], "not_started");

    assert!(
        harness.calls("refresh_activity").is_empty(),
        "an SDK poll does not count as activity, so it must never masquerade as the keepalive"
    );
    assert!(
        !harness.calls("refresh_data").is_empty(),
        "poll reads state through refresh_data"
    );
}

/// Acceptance 8: the greatest matching tag wins, and an inactive snapshot is
/// reported as inactive rather than as missing — the recoveries differ.
#[test]
fn snapshot_resolve_picks_the_greatest_tag_and_reports_inactive_distinctly() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "snapshot_resolve",
        &[(
            "DAYTONA_FAKE_SNAPSHOTS",
            "neura-data-20260901:active,neura-data-20260919:active,neura-data-20260910:active",
        )],
        &json!({"name": "neura-data", "exact": false}),
    );
    assert_eq!(data(&lines)["name"], "neura-data-20260919");
    assert_eq!(data(&lines)["state"], "active");

    let inactive = harness.run(
        "snapshot_resolve",
        &[("DAYTONA_FAKE_SNAPSHOTS", "neura-base:inactive")],
        &json!({"name": "neura-base", "exact": true}),
    );
    assert_eq!(data(&inactive)["found"], true);
    assert_eq!(data(&inactive)["state"], "inactive");

    let missing = harness.run(
        "snapshot_resolve",
        &[("DAYTONA_FAKE_SNAPSHOTS", "something-else:active")],
        &json!({"name": "neura-base", "exact": true}),
    );
    assert_eq!(data(&missing)["found"], false);

    // A listing that raises classifies nothing. Reporting it as "no such
    // snapshot" would send an agent to rebuild one that exists.
    let unreadable = harness.run(
        "snapshot_resolve",
        &[("DAYTONA_FAKE_SNAPSHOT_LIST_FAIL", "1")],
        &json!({"name": "neura-base"}),
    );
    assert_eq!(response(&unreadable)["ok"], false);
}

/// Acceptance 10: a stray `.env` in the cwd cannot decide which account is
/// used. The fake's `Daytona.__init__` refuses an implicit config, so the only
/// way this passes is an explicit `DaytonaConfig` carrying the process
/// environment's key.
#[test]
fn an_env_file_in_the_working_directory_cannot_redirect_the_account() {
    let Some(harness) = Harness::new() else {
        return;
    };
    fs::write(
        harness.directory.path().join(".env"),
        "DAYTONA_API_KEY=someone-elses-account\nDAYTONA_TARGET=eu\n",
    )
    .expect("write a stray .env");

    let lines = harness.run("poll", &[], &json!({"sandbox_id": "sb-1"}));
    assert_eq!(data(&lines)["sandbox_id"], "sb-1");

    // And with no key in the process environment at all, the refusal is named
    // rather than a 401 traceback from inside the SDK.
    let mut command = Command::new("python3");
    let output = command
        .arg(Harness::sidecar())
        .arg("poll")
        .current_dir(harness.directory.path())
        .env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::python_path_with_shared(&Harness::fixtures()),
        )
        .env_remove("DAYTONA_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map(|mut child| {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(json!({"sandbox_id": "sb-1"}).to_string().as_bytes())
                .unwrap();
            child.wait_with_output().expect("run the sidecar")
        })
        .expect("spawn the sidecar");
    let printed = String::from_utf8_lossy(&output.stdout);
    let refusal: Value = serde_json::from_str(printed.lines().next().expect("a refusal line"))
        .expect("the refusal is JSON");
    assert_eq!(refusal["kind"], "api_key_missing");
    assert!(
        refusal["error"].as_str().unwrap().contains(".env"),
        "the refusal must say the key is not read from a .env file: {}",
        refusal["error"]
    );
}

/// `stop` on an already-stopped sandbox is success, not a failure — and it
/// says which one happened rather than claiming a stop it did not perform.
#[test]
fn stopping_a_stopped_sandbox_is_idempotent_success() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let already = harness.run(
        "stop",
        &[("DAYTONA_FAKE_STATE", "stopped")],
        &json!({"sandbox_id": "sb-1", "timeout_s": 0}),
    );
    assert_eq!(data(&already)["already_stopped"], true);
    assert!(
        harness.calls("stop").is_empty(),
        "a stopped sandbox must not be stopped again"
    );

    let running = harness.run(
        "stop",
        &[("DAYTONA_FAKE_STATE", "started")],
        &json!({"sandbox_id": "sb-1", "timeout_s": 0}),
    );
    assert_eq!(data(&running)["already_stopped"], false);
    assert_eq!(harness.calls("stop").len(), 1);
}

/// `start` resumes a stopped sandbox and re-reads its hostnames; a sandbox
/// that is already running is not started again.
#[test]
fn start_resumes_a_stopped_sandbox_and_re_reads_its_hostnames() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let resumed = harness.run(
        "start",
        &[("DAYTONA_FAKE_STATE", "stopped")],
        &json!({"sandbox_id": "sb-1", "ports": [8080, 9000], "timeout_s": 0}),
    );
    assert_eq!(data(&resumed)["resumed"], true);
    assert_eq!(data(&resumed)["repobox_state"], "running");
    assert_eq!(
        data(&resumed)["preview_hosts"]["9000"],
        "https://9000-sb-1.daytonaproxy01.net"
    );
    assert_eq!(harness.calls("start").len(), 1);

    let already = harness.run(
        "start",
        &[("DAYTONA_FAKE_STATE", "started")],
        &json!({"sandbox_id": "sb-1", "ports": [8080], "timeout_s": 0}),
    );
    assert_eq!(data(&already)["resumed"], false);
    assert_eq!(harness.calls("start").len(), 1, "no second start");
}

/// The gap PR 295's review found: a `create` can fail after the control plane
/// already made the sandbox, and the reservation the launcher keeps carries no
/// `sandbox_id`, so the handle reaches nothing. `recover` finds it by the one
/// label that identifies a single launch.
#[test]
fn recover_finds_the_sandbox_an_ambiguous_create_left_behind() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "recover",
        &[(
            "DAYTONA_FAKE_SANDBOXES",
            "sb-someone-else=launch-9,sb-orphan=launch-1,sb-third=launch-4",
        )],
        &json!({ "launch_id": "launch-1" }),
    );
    assert_eq!(data(&lines)["looked"], true);
    assert_eq!(data(&lines)["found"], true);
    assert_eq!(
        data(&lines)["sandbox_id"],
        "sb-orphan",
        "the match is on launch_id, not on position or on the shared labels"
    );
    assert_eq!(data(&lines)["repobox_state"], "running");
}

/// A drained listing that contains no match is the only answer that means
/// "no sandbox". It is reported separately from a listing that could not be
/// read, because the launcher may act on one and must not act on the other.
#[test]
fn recover_reports_an_empty_listing_as_looked_and_not_found() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "recover",
        &[("DAYTONA_FAKE_SANDBOXES", "sb-other=launch-9")],
        &json!({ "launch_id": "launch-1" }),
    );
    assert_eq!(data(&lines)["looked"], true);
    assert_eq!(data(&lines)["found"], false);
    assert!(data(&lines).get("sandbox_id").is_none());
}

/// `Daytona.list()` is a generator. A mid-iteration 502 must report a failure
/// to LOOK, never an observed absence — the same inversion the delete verb's
/// contract turns on, in the direction that matters here: concluding "no
/// sandbox" from an unreadable listing is how a billed orphan loses its record.
#[test]
fn recover_reports_an_unreadable_listing_as_a_failure_to_look() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "recover",
        &[
            ("DAYTONA_FAKE_SANDBOXES", "sb-a=launch-1,sb-b=launch-2"),
            ("DAYTONA_FAKE_LIST_FAIL_AT", "0"),
        ],
        &json!({ "launch_id": "launch-1" }),
    );
    assert_eq!(
        data(&lines)["looked"],
        false,
        "a raise anywhere in the walk is a failure to look, even though the \
         matching sandbox was the very first entry"
    );
    assert_eq!(data(&lines)["found"], false);
    assert!(data(&lines).get("sandbox_id").is_none());
}

/// One launch labels one sandbox. More than one match means something outside
/// repobox reused the label, and adopting an arbitrary member of that set would
/// point `stack down --delete` at a sandbox this launch did not make.
#[test]
fn recover_adopts_nothing_when_two_sandboxes_share_a_launch_label() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "recover",
        &[("DAYTONA_FAKE_SANDBOXES", "sb-a=launch-1,sb-b=launch-1")],
        &json!({ "launch_id": "launch-1" }),
    );
    assert_eq!(data(&lines)["looked"], true);
    assert_eq!(data(&lines)["found"], false);
    assert!(
        data(&lines)["note"]
            .as_str()
            .expect("a note explaining the refusal")
            .contains("2 sandboxes")
    );
}

/// `reserve` composes the label set and makes no network call, so it answers
/// on a host with no credential at all.
#[test]
fn reserve_composes_labels_without_a_credential() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "reserve",
        &[("DAYTONA_API_KEY", "")],
        &json!({
            "workspace_id": "ws-1",
            "environment": "feature/wt-7",
            "host_id": "host-1",
            "launch_id": "launch-1",
        }),
    );
    assert_eq!(data(&lines)["reserved"], true);
    assert_eq!(data(&lines)["labels"]["purpose"], "repobox-hosted");
    assert_eq!(data(&lines)["labels"]["workspace_id"], "ws-1");
    assert_eq!(data(&lines)["labels"]["environment"], "feature/wt-7");
    assert_eq!(
        data(&lines)["labels"]["launch_id"],
        "launch-1",
        "launch_id is the only label that identifies ONE launch; recovery after \
         an ambiguous create is keyed on it, and the other three are shared by \
         every sandbox this host made for this workspace and environment"
    );
    assert!(harness.call_log().is_empty(), "reserve makes no SDK call");
}

/// Acceptance 9's other half: `activity` calls `refresh_activity` exactly
/// once, and it is its own verb precisely so a keepalive cannot become an
/// accidental side effect of a status read.
#[test]
fn activity_bumps_the_keepalive_exactly_once() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run("activity", &[], &json!({"sandbox_id": "sb-1"}));
    assert_eq!(data(&lines)["refreshed"], true);
    assert_eq!(harness.calls("refresh_activity").len(), 1);

    let gone = harness.run(
        "activity",
        &[("DAYTONA_FAKE_ABSENT", "1")],
        &json!({"sandbox_id": "sb-1"}),
    );
    assert_eq!(response(&gone)["kind"], "sandbox_absent");
}

/// The organization id is reachable only through
/// `additional_properties["organizationId"]`; `list_organizations` 401s. A
/// sidecar that read the `snake_case` attribute would get `None` and report
/// `quota: null` forever, which is why the fake makes that failure loud.
#[test]
fn the_quota_verb_resolves_the_org_id_the_one_way_that_works() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run("quota", &[("DAYTONA_FAKE_ORG", "org-live")], &json!({}));
    assert_eq!(data(&lines)["org_id"], "org-live");
    assert_eq!(data(&lines)["org_id_source"], "get_current_api_key");
    let region = &data(&lines)["regions"][0];
    assert_eq!(region["region_id"], "us");
    assert_eq!(region["total_cpu_quota"], 250.0);
    assert_eq!(
        region["max_disk_per_sandbox"],
        Value::Null,
        "a null cap must survive as null: dropping the key would make \"not reported\" \
         indistinguishable from \"unlimited\""
    );

    // The env override still wins, and an unresolvable id reports a note
    // rather than refusing — an unreadable quota is a failure to look.
    let overridden = harness.run(
        "quota",
        &[("DAYTONA_ORGANIZATION_ID", "org-from-env")],
        &json!({}),
    );
    assert_eq!(data(&overridden)["org_id"], "org-from-env");
    assert_eq!(
        data(&overridden)["org_id_source"],
        "DAYTONA_ORGANIZATION_ID"
    );

    let unresolved = harness.run("quota", &[("DAYTONA_FAKE_API_KEY_401", "1")], &json!({}));
    assert_eq!(response(&unresolved)["ok"], true, "it must not refuse");
    assert_eq!(data(&unresolved)["org_id"], Value::Null);
    assert!(data(&unresolved)["note"].is_string());
    assert_eq!(data(&unresolved)["regions"].as_array().unwrap().len(), 0);

    let unreadable = harness.run("quota", &[("DAYTONA_FAKE_USAGE_FAIL", "1")], &json!({}));
    assert_eq!(response(&unreadable)["ok"], true);
    assert!(
        data(&unreadable)["note"]
            .as_str()
            .unwrap()
            .contains("unreadable")
    );
}

// ---------------------------------------------------------------------------
// `dump_fetch`
// ---------------------------------------------------------------------------

/// A published dump, as the fake object store sees it.
///
/// Built rather than fixtured so each test can publish a *broken* one — which
/// is the only interesting case — by changing one field of a valid set.
struct PublishedDump {
    prefix: String,
    source_env: String,
    timestamp: String,
    body: Vec<u8>,
    /// What the manifest claims, which a test may set to something other than
    /// the body's real hash.
    manifest_sha: String,
    /// What `latest.json` claims, likewise.
    pointer_sha: String,
    meta: serde_json::Value,
}

impl PublishedDump {
    fn valid() -> Self {
        // Three read chunks plus a remainder, so the streaming loop is really
        // a loop; the sidecar can never hold a real dump in memory.
        let body = b"neura-dump-".repeat(200_000);
        let sha = Self::sha256(&body);
        Self {
            prefix: "repobox/platform/".to_owned(),
            source_env: "preprod".to_owned(),
            timestamp: "20260920T093515Z".to_owned(),
            body,
            manifest_sha: sha.clone(),
            pointer_sha: sha,
            meta: json!({
                "policy_digest": "sha256:policies",
                "rls_flags_digest": "sha256:flags",
                "policy_count": 412,
                "unprotected_org_id_tables": 0,
                "unprotected_org_id_table_list": [],
                "rls_without_force_tables": 0,
                "rls_without_force_table_list": [],
                "weak_tenant_policy_list": [],
            }),
        }
    }

    fn sha256(body: &[u8]) -> String {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;
        Sha256::digest(body)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    fn base(&self) -> String {
        format!("dumps/{}/{}", self.source_env, self.timestamp)
    }

    fn pointer_key(&self) -> String {
        format!("{}dumps/{}/latest.json", self.prefix, self.source_env)
    }

    /// The bucket, as the `DAYTONA_FAKE_R2_OBJECTS` environment variable.
    fn objects(&self) -> String {
        let base = format!("{}{}", self.prefix, self.base());
        json!({
            self.pointer_key(): {
                "path": self.base(),
                "sha256": self.pointer_sha,
                "dumped_at": "2026-09-20T09:35:15Z",
            },
            format!("{base}/preprod.dump.manifest.json"): {
                "source": "preprod",
                "source_secret_ref": "infisical://preprod/repobox/SANDBOX_SOURCE_DATABASE_URL",
                "dumped_at": "2026-09-20T09:35:15Z",
                "pg_dump_version": "18.4",
                "pg_dump_args": ["--format=custom", "--no-owner"],
                "size_bytes": self.body.len(),
                "sha256": self.manifest_sha,
            },
            format!("{base}/preprod.dump.meta.json"): self.meta,
            // `@bytes:<n>:<fill>` keeps a multi-megabyte body out of the
            // repository while still streaming multi-megabyte bytes.
            format!("{base}/preprod.dump"): format!(
                "@bytes:{}:neura-dump-", self.body.len()
            ),
        })
        .to_string()
    }

    /// The six keys, as the sidecar's own process environment carries them.
    /// Values are fixtures; the point of the shape is that they never travel
    /// anywhere but this process.
    fn r2_env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("REPOBOX_R2_ACCOUNT_ID", "acct-fixture".to_owned()),
            (
                "REPOBOX_R2_ENDPOINT",
                "https://acct-fixture.r2.cloudflarestorage.com".to_owned(),
            ),
            ("REPOBOX_R2_BUCKET", "repobox-artifacts".to_owned()),
            ("REPOBOX_R2_PREFIX", self.prefix.clone()),
            ("REPOBOX_R2_ACCESS_KEY_ID", "r2-fixture-key-id".to_owned()),
            (
                "REPOBOX_R2_SECRET_ACCESS_KEY",
                "r2-fixture-secret-value".to_owned(),
            ),
        ]
    }
}

fn dump_request() -> Value {
    json!({
        "sandbox_id": "sb-1",
        "source_env": "preprod",
        "remote_dir": "/workspace",
        "upload_timeout_s": 1800,
        "verify_timeout_s": 600,
    })
}

/// Run `dump_fetch` against a published dump, with the six keys in the
/// sidecar's process environment and nowhere else.
fn run_dump_fetch(
    harness: &Harness,
    published: &PublishedDump,
    extra: &[(&str, &str)],
) -> Vec<Value> {
    let objects = published.objects();
    let mut environment: Vec<(&str, String)> = published.r2_env();
    environment.push(("DAYTONA_FAKE_R2_OBJECTS", objects));
    for (name, value) in extra {
        environment.push((name, (*value).to_owned()));
    }
    let borrowed = environment
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect::<Vec<_>>();
    harness.run("dump_fetch", &borrowed, &dump_request())
}

/// The whole read path: pointer, manifest, hashed download, eight-key meta,
/// upload, and an in-sandbox hash that proves what landed.
#[test]
fn dump_fetch_verifies_the_published_dump_and_proves_it_landed() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let published = PublishedDump::valid();
    let lines = run_dump_fetch(&harness, &published, &[]);

    assert_eq!(data(&lines)["outcome"], "fetched");
    assert_eq!(data(&lines)["sha256"], published.manifest_sha);
    assert_eq!(data(&lines)["size_bytes"], published.body.len());
    assert_eq!(data(&lines)["dumped_at"], "2026-09-20T09:35:15Z");
    assert_eq!(
        data(&lines)["remote"],
        json!([
            "/workspace/preprod.dump",
            "/workspace/preprod.dump.meta.json"
        ]),
        "the dump and its fingerprint are placed together or not at all"
    );
    assert_eq!(
        data(&lines)["path"],
        format!("{}{}", published.prefix, published.base())
    );

    let uploads = harness.calls("upload");
    assert_eq!(
        uploads.len(),
        2,
        "exactly the dump and its meta file travel"
    );
    // `["upload", local, remote, uploaded bytes, timeout]`. The local path is
    // in the log because the streaming overload takes one; the length is the
    // length that ARRIVED, which is what makes a truncated upload visible.
    assert_eq!(uploads[0][2], "/workspace/preprod.dump");
    assert_eq!(uploads[0][3], published.body.len());
    assert_eq!(uploads[1][2], "/workspace/preprod.dump.meta.json");

    let commands = harness
        .calls("exec")
        .into_iter()
        .map(|call| call[1].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(
        commands
            .iter()
            .any(|command| command.starts_with("mkdir -p"))
    );
    assert!(
        commands
            .iter()
            .any(|command| command.starts_with("sha256sum ")),
        "the upload is proven in the sandbox, not trusted from a return value: {commands:?}"
    );

    // The credential reached the object client and nothing else. Neither half
    // of it may appear on the sidecar's own stdout.
    let printed = lines
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<String>();
    for value in [
        "r2-fixture-secret-value",
        "r2-fixture-key-id",
        "r2.cloudflarestorage.com",
    ] {
        assert!(
            !printed.contains(value),
            "the dump credential must never reach the sidecar's output: {value}"
        );
    }
}

/// Rule 1's failure mode: `latest.json` was swapped without its directory, so
/// the pointer and the manifest describe different dumps and neither can be
/// trusted.
#[test]
fn dump_fetch_refuses_when_the_pointer_and_the_manifest_disagree() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let mut published = PublishedDump::valid();
    published.pointer_sha = "b".repeat(64);
    let lines = run_dump_fetch(&harness, &published, &[]);

    assert_eq!(data(&lines)["outcome"], "unavailable");
    let detail = data(&lines)["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("latest.json") && detail.contains("manifest"),
        "{detail}"
    );
    assert!(
        harness.calls("upload").is_empty(),
        "nothing may reach the sandbox before the hashes agree"
    );
}

/// Rule 2: a truncated dump restores cleanly and passes the RLS gate, so the
/// hash is the only thing that catches it — and the refusal must not fall back
/// to an older directory.
#[test]
fn dump_fetch_refuses_a_dump_whose_hash_is_not_the_manifests() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let mut published = PublishedDump::valid();
    published.manifest_sha = "c".repeat(64);
    published.pointer_sha = "c".repeat(64);
    let lines = run_dump_fetch(&harness, &published, &[]);

    assert_eq!(data(&lines)["outcome"], "unavailable");
    let detail = data(&lines)["detail"].as_str().expect("a detail");
    assert!(detail.contains("hashes to a different value"), "{detail}");
    assert!(detail.contains("older directory"), "{detail}");
    assert!(harness.calls("upload").is_empty());
}

/// `sha256` is the key a producer reaches for, and in `meta.json` it is a
/// guaranteed `FATAL: RLS fingerprint incomplete` after the restore has
/// already run. The refusal names it.
#[test]
fn dump_fetch_refuses_a_meta_file_carrying_a_ninth_key() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let mut published = PublishedDump::valid();
    published.meta["sha256"] = json!("a".repeat(64));
    let lines = run_dump_fetch(&harness, &published, &[]);

    assert_eq!(data(&lines)["outcome"], "invalid");
    let detail = data(&lines)["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("sha256"),
        "the refusal must name the key: {detail}"
    );
    assert!(harness.calls("upload").is_empty());
}

/// No pointer means no dump to resolve. The refusal names the object key so an
/// operator can see which environment's producer never ran.
#[test]
fn dump_fetch_refuses_when_latest_json_does_not_exist() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let published = PublishedDump::valid();
    let lines = harness.run(
        "dump_fetch",
        &published
            .r2_env()
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .chain(std::iter::once(("DAYTONA_FAKE_R2_OBJECTS", "{}")))
            .collect::<Vec<_>>(),
        &dump_request(),
    );

    assert_eq!(data(&lines)["outcome"], "unavailable");
    assert!(
        data(&lines)["detail"]
            .as_str()
            .expect("a detail")
            .contains(&published.pointer_key())
    );
}

/// All six keys or none. A partial set is an adoption in progress, and the
/// refusal names the absent keys — never a value, and never another bucket to
/// fall back to.
#[test]
fn dump_fetch_reports_an_environment_that_carries_no_r2_keys_as_unsupported() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run("dump_fetch", &[], &dump_request());
    assert_eq!(data(&lines)["outcome"], "unsupported");
    assert_eq!(
        data(&lines)["missing"],
        json!(repobox_runtime_daytona::dump::R2_ENV_NAMES),
        "the refusal names the keys, in the documented order"
    );

    // Five of six is still unsupported: a partial set never licenses a
    // fallback to another bucket or another credential.
    let published = PublishedDump::valid();
    let partial = published
        .r2_env()
        .into_iter()
        .filter(|(name, _)| *name != "REPOBOX_R2_SECRET_ACCESS_KEY")
        .collect::<Vec<_>>();
    let lines = harness.run(
        "dump_fetch",
        &partial
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>(),
        &dump_request(),
    );
    assert_eq!(data(&lines)["outcome"], "unsupported");
    assert_eq!(
        data(&lines)["missing"],
        json!(["REPOBOX_R2_SECRET_ACCESS_KEY"])
    );
}

/// The upload is proven in the sandbox precisely because a partial one is
/// invisible everywhere else: it restores cleanly, and the RLS gate checks
/// policy posture rather than row counts.
#[test]
fn dump_fetch_catches_an_upload_that_landed_short() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let published = PublishedDump::valid();
    let lines = run_dump_fetch(
        &harness,
        &published,
        &[("DAYTONA_FAKE_UPLOAD_TRUNCATE", "4096")],
    );

    assert_eq!(data(&lines)["outcome"], "unavailable");
    assert!(
        data(&lines)["detail"]
            .as_str()
            .expect("a detail")
            .contains("partial")
    );
}

/// The verb refuses to invent a budget: a default spelled in Python would be a
/// second source of truth for how long a billed sandbox may sit in an upload.
#[test]
fn dump_fetch_requires_the_budgets_the_launcher_owns() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "dump_fetch",
        &[],
        &json!({"sandbox_id": "sb-1", "source_env": "preprod"}),
    );
    assert_eq!(response(&lines)["ok"], false);
    assert!(
        response(&lines)["error"]
            .as_str()
            .expect("an error")
            .contains("upload_timeout_s")
    );
}

/// `bundle_push` streams the file by PATH, which is the SDK overload that does
/// not read 46 MiB into memory, and it always passes a timeout — the upload
/// default is generous but the *exec* default is 10 s, and the fake refuses a
/// missing one for exactly that reason.
#[test]
fn bundle_push_streams_by_path_and_reports_the_bytes_it_sent() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let local = harness.directory.path().join("neura.bundle");
    fs::write(&local, vec![7_u8; 4096]).expect("a bundle to push");

    let lines = harness.run(
        "bundle_push",
        &[],
        &json!({
            "sandbox_id": "sb-1",
            "local_path": local,
            "remote_path": "/tmp/repobox-bundles/neura.bundle",
        }),
    );
    assert_eq!(data(&lines)["bytes"], 4096);
    assert_eq!(
        data(&lines)["remote_path"],
        "/tmp/repobox-bundles/neura.bundle"
    );
    assert_eq!(
        data(&lines)["owner"],
        Value::Null,
        "no owner was asked for, so none was set"
    );

    let uploads = harness.calls("upload");
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0][1], local.to_string_lossy().as_ref());
    assert_eq!(uploads[0][3], 4096, "the fake sized the path it was handed");
    assert_eq!(uploads[0][4], 1800);
    assert!(
        harness.calls("set_file_permissions").is_empty(),
        "ownership is only touched when the caller names an owner"
    );
}

/// The `.npmrc` side channel's second half. `process.exec` runs as root while
/// the sandbox's interactive user is `daytona`, so a file uploaded *after* the
/// apply script's chown lands outside it and is unreadable from the web
/// terminal.
#[test]
fn bundle_push_chowns_when_an_owner_is_named() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let local = harness.directory.path().join(".npmrc");
    fs::write(&local, b"//npm.pkg.github.com/:_authToken=${NPM_TOKEN}\n").expect("an npmrc");

    let lines = harness.run(
        "bundle_push",
        &[],
        &json!({
            "sandbox_id": "sb-1",
            "local_path": local,
            "remote_path": "/workspace/neura-frontend/.npmrc",
            "owner": "daytona",
        }),
    );
    assert_eq!(data(&lines)["owner"], "daytona");
    let chowns = harness.calls("set_file_permissions");
    assert_eq!(chowns.len(), 1);
    assert_eq!(chowns[0][1], "/workspace/neura-frontend/.npmrc");
    assert_eq!(chowns[0][3], "daytona");
    assert_eq!(chowns[0][4], "daytona");
}

/// A push of a file the host cannot read is refused before the sandbox is even
/// looked up: sending a truncated or absent bundle costs an apply that fails
/// with git's wording instead of the host's.
#[test]
fn bundle_push_refuses_a_local_path_it_cannot_read() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "bundle_push",
        &[],
        &json!({
            "sandbox_id": "sb-1",
            "local_path": harness.directory.path().join("absent.bundle"),
            "remote_path": "/tmp/x.bundle",
        }),
    );
    assert_eq!(response(&lines)["ok"], false);
    assert!(
        response(&lines)["error"]
            .as_str()
            .unwrap()
            .contains("cannot read")
    );
    assert!(harness.calls("get").is_empty(), "no lookup was needed");
}

/// The apply runs the host-rendered script, always with a timeout, and reports
/// the head and mode it parsed out of the one interleaved output string.
#[test]
fn bundle_apply_runs_each_script_with_a_timeout_and_parses_the_marker() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "bundle_apply",
        &[
            ("DAYTONA_FAKE_EXEC_HEAD", "abc123"),
            ("DAYTONA_FAKE_EXEC_MODE", "fetch"),
        ],
        &json!({
            "sandbox_id": "sb-1",
            "marker": "repobox-bundle-head",
            "timeout_s": 900,
            "repos": [
                {
                    "name": "platform",
                    "script": "set -eu\necho one\n",
                    "bundle": "/tmp/repobox-bundles/neura.bundle",
                    "dest": "/workspace/platform",
                },
                {
                    "name": "neura-frontend",
                    "script": "set -eu\necho two\n",
                    "bundle": "/tmp/repobox-bundles/neura-frontend.bundle",
                    "dest": "/workspace/neura-frontend",
                },
            ],
        }),
    );
    let applied = data(&lines)["applied"].as_array().unwrap().clone();
    assert_eq!(applied.len(), 2);
    for entry in &applied {
        assert_eq!(entry["exit_code"], 0);
        assert_eq!(entry["head"], "abc123");
        assert_eq!(entry["mode"], "fetch");
    }
    assert_eq!(applied[0]["name"], "platform");
    assert_eq!(applied[0]["dest"], "/workspace/platform");

    let execs = harness.calls("exec");
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[0][1], "set -eu\necho one\n");
    assert_eq!(
        execs[0][3], 900,
        "the SERVER default is 10s and would kill every real apply"
    );
}

/// The exit code that drives the host's only recovery path is *reported*, not
/// raised: 64 means the sandbox lacks the thin bundle's prerequisite and the
/// host rebuilds standalone. Raising would turn a 5 MiB retry into a failed
/// launch. The run also stops at the repo that failed rather than spending the
/// remaining uploads.
#[test]
fn a_missing_prerequisite_is_reported_and_stops_the_run() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let cursor = harness.directory.path().join("exec-cursor");
    let lines = harness.run(
        "bundle_apply",
        &[
            ("DAYTONA_FAKE_EXEC", "64::"),
            ("DAYTONA_FAKE_EXEC_CURSOR", cursor.to_str().unwrap()),
        ],
        &json!({
            "sandbox_id": "sb-1",
            "marker": "repobox-bundle-head",
            "repos": [
                {"name": "platform", "script": "true\n", "bundle": "/tmp/a.bundle", "dest": "/workspace/platform"},
                {"name": "neura-frontend", "script": "true\n", "bundle": "/tmp/b.bundle", "dest": "/workspace/neura-frontend"},
            ],
        }),
    );
    assert_eq!(response(&lines)["ok"], true, "a refused apply is an answer");
    let applied = data(&lines)["applied"].as_array().unwrap().clone();
    assert_eq!(applied.len(), 1, "the second repo was not attempted");
    assert_eq!(applied[0]["exit_code"], 64);
    assert_eq!(
        applied[0]["head"],
        Value::Null,
        "a failed apply prints no marker, and a head must never be invented"
    );
    assert_eq!(harness.calls("exec").len(), 1);
}

/// An unreadable exit code is `null`, never `0`. Reading "the field was
/// absent" as success is how a failed apply becomes a launch that claims to
/// have synced a worktree it never touched.
#[test]
fn an_absent_exit_code_is_null_rather_than_success() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "bundle_apply",
        &[("DAYTONA_FAKE_EXEC_EXIT_ABSENT", "1")],
        &json!({
            "sandbox_id": "sb-1",
            "marker": "repobox-bundle-head",
            "repos": [{"name": "platform", "script": "true\n", "bundle": "/tmp/a.bundle", "dest": "/workspace/platform"}],
        }),
    );
    let applied = data(&lines)["applied"].as_array().unwrap().clone();
    assert_eq!(applied[0]["exit_code"], Value::Null);
}

/// The marker is carried in the request rather than spelled in Python: the
/// script and the string its output is parsed by are rendered by one Rust
/// function, and a second copy here would be a second source of truth.
#[test]
fn bundle_apply_requires_the_marker_and_a_complete_repo() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let no_marker = harness.run(
        "bundle_apply",
        &[],
        &json!({
            "sandbox_id": "sb-1",
            "repos": [{"name": "platform", "script": "true\n", "bundle": "/tmp/a", "dest": "/workspace/platform"}],
        }),
    );
    assert_eq!(no_marker.last().unwrap()["ok"], false);
    assert!(
        response(&no_marker)["error"]
            .as_str()
            .unwrap()
            .contains("marker")
    );

    let no_script = harness.run(
        "bundle_apply",
        &[],
        &json!({
            "sandbox_id": "sb-1",
            "marker": "repobox-bundle-head",
            "repos": [{"name": "platform", "bundle": "/tmp/a", "dest": "/workspace/platform"}],
        }),
    );
    assert_eq!(response(&no_script)["ok"], false);
    assert!(harness.calls("exec").is_empty());
}

/// The `preview` verb hands out PORT-SCOPED signed URLs and the tokenless
/// standard hostname, and never the sandbox-wide token.
///
/// That token is the whole reason this verb exists rather than `stack url`
/// calling `get_preview_link` and printing what it finds: measured live, it is
/// 32 characters, it travels in an `x-daytona-preview-token` header, and it
/// opens the web terminal on 22222 and the toolbox API on 2280 as readily as
/// it opens the port it was asked for. The signed token is 16 characters,
/// travels inside the hostname, and 401s on every other port.
#[test]
fn the_preview_verb_signs_per_port_and_never_emits_the_sandbox_wide_token() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "preview",
        &[("DAYTONA_FAKE_TOKEN", "sandboxwidetokenmustnotappear1234")],
        &json!({"sandbox_id": "sb-1", "ports": [8080, 9000], "expires_s": 3600}),
    );
    let data = data(&lines);
    let previews = data["previews"].as_array().expect("previews[]");
    assert_eq!(previews.len(), 2);
    assert_eq!(previews[0]["port"], 8080);
    assert_eq!(
        previews[0]["host"], "https://8080-sb-1.daytonaproxy01.net",
        "the host is the STANDARD, stable, tokenless hostname"
    );
    assert_eq!(
        previews[0]["signed_url"],
        "https://8080-keqlywzv2o75uzyl.daytonaproxy01.net"
    );
    assert_eq!(previews[1]["port"], 9000);
    assert_eq!(data["public"], false);
    assert!(
        previews[0]["expires_at"].as_str().unwrap().ends_with('Z'),
        "the expiry is RFC 3339 in UTC so the launcher can parse it"
    );

    // The one assertion this whole test exists for.
    let whole = serde_json::to_string(&lines).expect("the response serializes");
    assert!(
        !whole.contains("sandboxwidetokenmustnotappear"),
        "the sandbox-wide preview token must not appear anywhere in the response: {whole}"
    );

    // Every signed URL was minted with an explicit TTL: the SDK default is 60
    // seconds, which expires between being printed and being clicked.
    let signings = harness.calls("create_signed_preview_url");
    assert_eq!(signings.len(), 2);
    for signing in &signings {
        assert_eq!(signing[3], 3600);
    }
}

/// A sandbox that is not running signs nothing, and says which state it saw.
///
/// Signing a port on a stopped sandbox produces a URL that fails in a browser
/// with no diagnosis, so the empty answer is the point — the launcher turns it
/// into `hosted_preview_unavailable` naming the phase.
#[test]
fn the_preview_verb_signs_nothing_for_a_sandbox_that_is_not_running() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "preview",
        &[("DAYTONA_FAKE_STATE", "stopped")],
        &json!({"sandbox_id": "sb-1", "ports": [8080], "expires_s": 3600}),
    );
    assert_eq!(data(&lines)["repobox_state"], "stopped");
    assert!(data(&lines)["previews"].as_array().unwrap().is_empty());
    assert!(
        harness.calls("create_signed_preview_url").is_empty(),
        "nothing may be signed for a sandbox that is not serving"
    );

    let gone = harness.run(
        "preview",
        &[("DAYTONA_FAKE_ABSENT", "1")],
        &json!({"sandbox_id": "sb-1", "ports": [8080], "expires_s": 3600}),
    );
    assert_eq!(response(&gone)["kind"], "sandbox_absent");
}

/// The TTL bounds are Daytona's, and the sidecar is the second gate on them.
#[test]
fn the_preview_verb_refuses_a_ttl_outside_daytonas_bounds() {
    let Some(harness) = Harness::new() else {
        return;
    };
    for refused in [0, 59, 86_401] {
        let lines = harness.run(
            "preview",
            &[],
            &json!({"sandbox_id": "sb-1", "ports": [8080], "expires_s": refused}),
        );
        assert_eq!(response(&lines)["ok"], false, "expires_s {refused}");
        assert!(
            response(&lines)["error"]
                .as_str()
                .unwrap()
                .contains("86400"),
            "the refusal names the ceiling"
        );
    }
    let no_ports = harness.run(
        "preview",
        &[],
        &json!({"sandbox_id": "sb-1", "ports": [], "expires_s": 3600}),
    );
    assert_eq!(response(&no_ports)["ok"], false);
}

/// `public` is read off the sandbox, not echoed back from the request.
///
/// It is create-time and there is no `set_public`, so the control plane's
/// answer is the only one that can be true — and a launcher that passed the
/// wrong flag has to be able to read the real posture back.
#[test]
fn the_preview_verb_reports_the_posture_the_control_plane_holds() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "preview",
        &[("DAYTONA_FAKE_PUBLIC", "1")],
        &json!({"sandbox_id": "sb-1", "ports": [8080], "expires_s": 3600, "public": false}),
    );
    assert_eq!(
        data(&lines)["public"],
        true,
        "the sandbox says public even though the request said otherwise"
    );
}

/// `--public` reaches `create` as the create-time parameter it is.
#[test]
fn create_passes_public_through_to_the_create_parameters() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let request = json!({
        "snapshot": "snap-1",
        "labels": {"launch_id": "L1"},
        "intervals": {
            "ttl_minutes": 0,
            "auto_stop_interval": 60,
            "auto_archive_interval": 10_080,
            "auto_delete_interval": -1,
        },
        "ephemeral": false,
        "public": true,
        "ports": [8080, 9000],
        "timeout_s": 0,
    });
    let lines = harness.run("create", &[], &request);
    assert_eq!(data(&lines)["public"], true);
    let create = &harness.calls("create")[0];
    assert_eq!(
        create[1]["public"], true,
        "public must reach CreateSandboxFromSnapshotParams; there is no later call that can set it"
    );
}

/// The desktop verb reads the noVNC port out of the sandbox and reports which
/// rung of the ladder answered.
///
/// websockify's own startup line is the authoritative rung, and it is only
/// believed when the port it names is ALSO listening — a log line from a
/// process that has since died would otherwise sign a dead port.
#[test]
fn the_desktop_verb_probes_the_novnc_port_and_names_its_source() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "desktop",
        &[],
        &json!({"sandbox_id": "sb-1", "action": "start"}),
    );
    let started = data(&lines);
    assert_eq!(started["status"], "active");
    assert_eq!(started["novnc_port"], 6080);
    assert_eq!(started["desktop_port_source"], "logs");
    assert_eq!(
        started["vnc_port"], 5901,
        "the managed x11vnc runs -rfbport 5901; 5900 exists only as an IPv6 bind"
    );
    assert_eq!(started["display"], ":0");
    assert_eq!(harness.calls("computer_use.start").len(), 1);
    // The probe must always pass a timeout: the server-side default is 10s.
    let probe = &harness.calls("exec")[0];
    assert_eq!(probe[3], 60);

    // A log line naming a port nothing is listening on falls through to the
    // socket rung rather than being believed.
    let stale = harness.run(
        "desktop",
        &[("DAYTONA_FAKE_NOVNC_LOG_PORT", "6999")],
        &json!({"sandbox_id": "sb-1", "action": "status"}),
    );
    assert_eq!(data(&stale)["novnc_port"], 6080);
    assert_eq!(data(&stale)["desktop_port_source"], "probe");

    // An unreadable log is not a verdict either: the socket rung still answers.
    let unreadable = harness.run(
        "desktop",
        &[("DAYTONA_FAKE_DESKTOP_LOGS", "unreadable")],
        &json!({"sandbox_id": "sb-1", "action": "status"}),
    );
    assert_eq!(data(&unreadable)["desktop_port_source"], "probe");
}

/// Nothing listening means no port and no source — never 6080 on faith.
///
/// The reserved Daytona ports are still bound in this posture, which is the
/// whole trap: "something is listening" is not "the desktop is listening".
#[test]
fn the_desktop_verb_reports_no_port_when_nothing_is_listening() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "desktop",
        &[("DAYTONA_FAKE_DESKTOP", "bare")],
        &json!({"sandbox_id": "sb-1", "action": "start"}),
    );
    assert_eq!(data(&lines)["novnc_port"], Value::Null);
    assert_eq!(data(&lines)["desktop_port_source"], Value::Null);
    assert_eq!(data(&lines)["listening_ports"], json!([2280, 22222]));
}

/// A `computer_use` surface that refuses is a POSTURE, not a crash: it comes
/// back as `status: "unavailable"` with a reason so the launcher can answer
/// `hosted_desktop_unavailable` instead of a generic sidecar failure.
#[test]
fn a_refusing_computer_use_is_reported_as_unavailable_with_a_reason() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "desktop",
        &[("DAYTONA_FAKE_DESKTOP", "fail")],
        &json!({"sandbox_id": "sb-1", "action": "start"}),
    );
    assert_eq!(response(&lines)["ok"], true, "it is a posture, not a crash");
    assert_eq!(data(&lines)["status"], "unavailable");
    assert!(data(&lines)["reason"].as_str().unwrap().contains("Daytona"));
    assert_eq!(data(&lines)["novnc_port"], Value::Null);

    // A sandbox that is not running is the same answer for the same reason.
    let stopped = harness.run(
        "desktop",
        &[("DAYTONA_FAKE_STATE", "stopped")],
        &json!({"sandbox_id": "sb-1", "action": "status"}),
    );
    assert_eq!(data(&stopped)["status"], "unavailable");
    assert!(
        harness.calls("computer_use.start").is_empty(),
        "a stopped sandbox is never started into a desktop by a read"
    );

    let unknown = harness.run(
        "desktop",
        &[],
        &json!({"sandbox_id": "sb-1", "action": "reboot"}),
    );
    assert_eq!(response(&unknown)["ok"], false);
}

/// `stop` tears the desktop down and signs nothing on the way out.
#[test]
fn stopping_the_desktop_reports_no_port_to_sign() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "desktop",
        &[],
        &json!({"sandbox_id": "sb-1", "action": "stop"}),
    );
    assert_eq!(harness.calls("computer_use.stop").len(), 1);
    assert_eq!(data(&lines)["novnc_port"], Value::Null);
    assert!(
        harness.calls("exec").is_empty(),
        "a stop has nothing to probe for"
    );
}

/// `recover` asks the control plane for the one label it wants.
///
/// `Daytona.list()` with no query walks every sandbox in the organization —
/// every teammate's, every environment's — to find one label. It is also a
/// generator, so the drain is lazy and open-ended rather than one bounded
/// page. The recovery wants exactly one row and now asks for exactly one.
#[test]
fn recover_filters_the_listing_server_side_by_the_launch_label() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "recover",
        &[(
            "DAYTONA_FAKE_SANDBOXES",
            "sb-other=launch-b,sb-mine=launch-a",
        )],
        &json!({"launch_id": "launch-a"}),
    );
    let data = &lines.last().unwrap()["data"];
    assert_eq!(data["found"], true);
    assert_eq!(data["sandbox_id"], "sb-mine");
    assert_eq!(
        harness.calls("list")[0][1],
        json!({"launch_id": "launch-a"}),
        "the launch label must reach the control plane as a query, not a client-side filter"
    );
}
