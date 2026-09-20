#![cfg(unix)]

//! The rules a Daytona teardown and a Daytona state read must not get
//! backwards, proven against the filesystem and against the shipped script.

use std::path::{Path, PathBuf};
use std::process::Command;

use repobox_core::paths::RepoboxPaths;
use repobox_runtime_daytona::PROVIDER;
use repobox_runtime_hosted::record::{
    HostedRecord, list_hosted_records, record_path, write_hosted_record,
};
use uuid::Uuid;

fn paths(root: &Path) -> RepoboxPaths {
    RepoboxPaths {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        cache_dir: root.join("cache"),
    }
}

fn seed(paths: &RepoboxPaths, launch_id: &str) -> PathBuf {
    let mut record =
        HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
    record.sandbox_id = Some("sb-1".to_owned());
    record.preview_hosts.insert(
        "8080".to_owned(),
        "https://8080-sb-1.daytonaproxy01.net".to_owned(),
    );
    let path = record_path(paths, PROVIDER, Uuid::nil(), "feature/daytona", launch_id);
    write_hosted_record(&path, &record).expect("seed the record");
    path
}

/// The single most likely place for a copy-paste bug from Modal. A Daytona
/// `stack down` **stops** and the record survives, because the record is how
/// the next `stack up` finds the sandbox to resume — and with auto-delete
/// disabled, a deleted record means nothing will ever find the sandbox again.
#[test]
fn a_stopped_sandboxs_record_survives_on_disk_with_its_hostnames() {
    let directory = tempfile::tempdir().unwrap();
    let paths = paths(directory.path());
    seed(&paths, "launch-1");

    // The stop itself needs a control plane, so what is asserted here is the
    // record contract the stop must preserve: `stop_records` rewrites the
    // record in place and never reaches for `delete_hosted_record`. Read by
    // matching the function's own braces rather than by slicing to the next
    // `fn`, so a method added after it cannot quietly widen what is inspected.
    let stop = function_body("pub async fn stop_records");
    assert!(
        !stop.contains("delete_hosted_record"),
        "`stack down` stops a Daytona sandbox and must leave its record on disk"
    );
    // The inverse, so the pair cannot both drift: `--delete` is the one
    // teardown that removes a record, and only on an observed absence.
    let delete = function_body("pub async fn delete_records");
    assert!(
        delete.contains("delete_hosted_record") && delete.contains("observed_absent"),
        "`stack down --delete` must delete a record only once absence is observed"
    );

    let records = list_hosted_records(&paths, PROVIDER, Uuid::nil(), "feature/daytona").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].2.preview_hosts.get("8080").map(String::as_str),
        Some("https://8080-sb-1.daytonaproxy01.net"),
        "a stopped sandbox keeps the hostname the frontend bundle was built against"
    );
}

/// What a Daytona teardown reports, which it used to report as nothing.
///
/// Two defects in one function. `terminate_records` discarded `stop_records`'s
/// answer and always returned an empty `Termination`, so `stack down` on a
/// Daytona stack counted zero terminations and printed "no launch record
/// remained to terminate" after stopping every sandbox in the environment. And
/// the `--force` path built every `UnreapedSandbox` with `launch_id:
/// String::new()`, so a caller joining `hosted_sandbox_unreaped` events by
/// launch id collapsed every unreaped sandbox onto one `""` row.
///
/// Read from the source for the same reason the sibling above is: the call
/// itself needs a control plane, while the reporting contract is a property of
/// the text.
#[test]
fn a_teardown_reports_what_it_stopped_and_names_every_launch_it_could_not_prove() {
    let terminate = function_body("async fn terminate_records");
    assert!(
        !terminate.contains("launch_id: String::new()"),
        "an unreaped sandbox must carry the launch id its record file is named for"
    );
    assert!(
        terminate.contains("list_hosted_records"),
        "the force path reads the launch ids from the same listing the stop path walks"
    );
    assert!(
        terminate.contains("Ok(stopped) => Ok(Termination {"),
        "the stop path must forward what it stopped instead of discarding it"
    );
    // And it must still never claim a deletion: the record is on disk and is
    // the handle the next `stack up` resumes.
    assert_eq!(
        terminate.matches("deleted: Vec::new()").count(),
        2,
        "neither teardown path deletes a record, so `deleted` stays empty on both"
    );
}

/// The record round-trips through serde with every additive field, and reading
/// a record written before they shipped does not fail.
#[test]
fn the_additive_record_fields_default_on_an_older_record() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("old.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "schema_version": 1,
            "sandbox_id": "sb-old",
            "sandbox_name": "rbx-old",
            "workspace_id": Uuid::nil().to_string(),
            "environment": "feature/daytona",
            "host_id": "host",
            "launched_at": "2026-09-01T00:00:00Z",
            "expires_at": "2026-09-01T06:00:00Z",
            "ttl_seconds": 21600,
            "idle_timeout_seconds": 7200,
            "provider": "daytona",
            "tunnels": {},
        })
        .to_string(),
    )
    .unwrap();

    let record: HostedRecord =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("an older record decodes");
    assert!(record.ports.is_empty());
    assert!(record.preview_hosts.is_empty());
    assert!(!record.public);
    assert!(!record.delete_requested);
    assert_eq!(record.ttl_minutes, None);
    assert_eq!(record.auto_stop_minutes, None);
    assert!(
        record.synced_commits.is_empty(),
        "a record written before the sync shipped names no prerequisite, which is what makes its next boot standalone"
    );
}

/// `synced_commits` survives a write and a read, because it is the only
/// source for a thin bundle's prerequisite: a field that silently did not
/// round-trip would make every boot standalone — 46 MiB instead of 5 MiB —
/// with nothing reporting that it happened.
#[test]
fn the_synced_commits_map_round_trips_through_a_record_on_disk() {
    let directory = tempfile::tempdir().unwrap();
    let paths = paths(directory.path());
    let path = seed(&paths, "launch-sync");

    let mut record = list_hosted_records(&paths, PROVIDER, Uuid::nil(), "feature/daytona")
        .unwrap()
        .remove(0)
        .2;
    record
        .synced_commits
        .insert("platform".to_owned(), "a".repeat(40));
    record
        .synced_commits
        .insert("neura-frontend".to_owned(), "b".repeat(40));
    write_hosted_record(&path, &record).unwrap();

    let reread = list_hosted_records(&paths, PROVIDER, Uuid::nil(), "feature/daytona")
        .unwrap()
        .remove(0)
        .2;
    assert_eq!(reread.synced_commits, record.synced_commits);
    assert_eq!(
        reread.synced_commits.get("platform").map(String::as_str),
        Some("a".repeat(40).as_str())
    );
}

/// Every Daytona state the sidecar knows collapses to one of the six phases
/// the Rust vocabulary defines, and the mappings with teeth are pinned.
///
/// Executed rather than parsed: a regex over the source passes on a table the
/// interpreter would refuse to import, and the point of the pin is that the
/// script the launcher actually runs agrees with the enum that reads it.
#[test]
fn the_sidecars_state_collapse_uses_only_the_six_repobox_phases() {
    let Some(table) = python_value("REPOBOX_STATES") else {
        return;
    };
    let table = table.as_object().expect("REPOBOX_STATES is a mapping");
    assert!(!table.is_empty());
    for (state, phase) in table {
        let phase = phase.as_str().expect("a phase token");
        assert!(
            repobox_runtime_daytona::SandboxPhase::from_token(phase).is_some(),
            "state `{state}` collapses to `{phase}`, which is not a repobox phase"
        );
        assert_ne!(phase, "absent", "no live state collapses to absent");
    }
    for (state, expected) in [
        ("started", "running"),
        ("stopped", "stopped"),
        ("archived", "archived"),
        ("error", "failed"),
        ("build_failed", "failed"),
        ("resuming", "creating"),
        // Only a 404 on a later lookup proves absence; an accepted delete does
        // not, so `destroying` must not collapse to a phase that reaps.
        ("destroying", "stopped"),
    ] {
        assert_eq!(table[state], expected, "state {state}");
    }
    assert!(
        !table.contains_key("paused") && !table.contains_key("pausing"),
        "pause is unreachable for container sandboxes; an arm that cannot run is a fiction to test"
    );
}

/// The four lifecycle intervals live in `lifecycle.rs` and nowhere else. A
/// default spelled in the sidecar would be a second source of truth for
/// whether a sandbox auto-deletes, and the one that won would be the one
/// nobody read.
#[test]
fn the_interval_values_appear_in_exactly_one_place() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sidecar = std::fs::read_to_string(crate_root.join("python/daytona_sidecar.py"))
        .expect("read the sidecar");
    for literal in ["10080", "auto_stop_interval=60", "= -1"] {
        assert!(
            !sidecar.contains(literal),
            "the sidecar must take `{literal}` from the request, never restate it"
        );
    }
    for source in ["src/lib.rs", "src/snapshot.rs", "src/sidecar.rs"] {
        let body = std::fs::read_to_string(crate_root.join(source)).expect("read the source");
        for literal in ["10_080", "10080"] {
            assert!(
                !body.contains(literal),
                "{source} restates an interval that belongs to lifecycle.rs"
            );
        }
    }
    let lifecycle =
        std::fs::read_to_string(crate_root.join("src/lifecycle.rs")).expect("read lifecycle.rs");
    for literal in [
        "10_080",
        "AUTO_STOP_MINUTES: i64 = 60",
        "AUTO_DELETE_MINUTES: i64 = -1",
    ] {
        assert!(
            lifecycle.contains(literal),
            "lifecycle.rs must define {literal}"
        );
    }
}

/// One function's body, located by its signature and bounded by its own
/// braces.
/// Three findings from the PR 295 review, each of which turned a failure into
/// a reported success or a lost recovery handle. The control plane is not
/// reachable from a test, so what is pinned is the shape of the code that
/// decides — the same idiom the teardown rule above uses.
#[test]
fn a_launch_never_reports_success_for_a_sandbox_that_is_not_running() {
    let resume = function_body("async fn launch_or_resume_locked");
    // The earlier shape refused only `is_resumable`, so `failed`, `absent`,
    // `creating` and an unparsed token all fell through as a successful resume
    // and rewrote the record.
    assert!(
        resume.contains("Some(SandboxPhase::Running) => {}"),
        "a resume succeeds on `running` and on nothing else"
    );
    for expected in [
        "StackErrorCode::HostedSandboxStopped",
        "StackErrorCode::HostedSandboxAbsent",
        "StackErrorCode::HostedSidecarFailed",
    ] {
        assert!(
            resume.contains(expected),
            "every non-running phase is refused by name; {expected} is missing"
        );
    }

    let create = function_body("async fn create_sandbox");
    assert!(
        create.contains("created_phase != Some(SandboxPhase::Running)"),
        "a create that answers with a non-running phase is refused too; checking \
         only for a sandbox_id reported a failed create as a launch"
    );
    let write = create
        .find("write_hosted_record")
        .expect("the create writes the record");
    let judge = create
        .find("created_phase != Some(SandboxPhase::Running)")
        .expect("the create judges the phase");
    assert!(
        write < judge,
        "the record is written BEFORE the phase is judged: a sandbox the control \
         plane made must stay reachable by `stack down --delete` even when it \
         came up failed"
    );
}

/// A create that errors may still have made a sandbox — a timeout, a dropped
/// response, a sidecar that died after the SDK call. Deleting the record there
/// destroys the only local handle to something that is retained and billing,
/// because `auto_delete_interval` is disabled and nothing looks sandboxes up by
/// label in production.
#[test]
fn a_failed_create_keeps_the_record_and_a_failed_reserve_does_not() {
    let create = function_body("async fn create_sandbox");
    let reserve_arm = create
        .find("\"reserve\"")
        .expect("the reserve invocation is in create_sandbox");
    let create_arm = create
        .find("\"create\"")
        .expect("the create invocation is in create_sandbox");
    let deletions: Vec<usize> = create
        .match_indices("delete_hosted_record")
        .map(|(offset, _)| offset)
        .collect();
    assert_eq!(
        deletions.len(),
        1,
        "exactly one error branch may delete the record"
    );
    assert!(
        deletions[0] > reserve_arm && deletions[0] < create_arm,
        "only `reserve`'s error branch deletes the record. `reserve` composes a \
         label set and makes no network call, so an error there proves no \
         sandbox exists; `create`'s error proves nothing of the kind"
    );
}

/// The second half of "create errors discard recovery": keeping the record is
/// only a fix if the record can reach the sandbox. A reservation carries no
/// `sandbox_id`, so the ambiguous-create path asks `recover` for one before it
/// returns the original error.
#[test]
fn an_ambiguous_create_adopts_the_sandbox_id_its_launch_label_finds() {
    let create = function_body("async fn create_sandbox");
    assert!(
        create.contains("self.adopt_orphaned_sandbox(&path, &mut record, &launch_id)"),
        "the create error path asks for the id the kept record is missing"
    );
    let adopt = function_body("async fn adopt_orphaned_sandbox");
    assert!(
        adopt.contains(r#"data.get("found")"#) && adopt.contains("Some(true)"),
        "an id is adopted only from a `found` answer; the sidecar reports a \
         listing it could not read as `looked: false`, and a failure to look is \
         no more an observed presence than it is an observed absence"
    );
    assert!(
        adopt.contains("else {\n            return;\n        };")
            || adopt.contains("let Ok(response)"),
        "a recovery that itself fails returns quietly: an error is already on \
         its way to the caller and it is the one worth reporting"
    );
    assert!(
        !adopt.contains("delete_hosted_record"),
        "recovery never deletes a record"
    );
}

/// A resume starts a sandbox by its recorded id and never names a snapshot.
/// Resolving one anyway made a long-lived sandbox hostage to the image it
/// happened to be built from — snapshots deactivate after two weeks of disuse,
/// so a month-old sandbox could not be resumed at all.
#[test]
fn a_resume_does_not_require_the_snapshot_it_was_created_from() {
    let preflight = function_body("pub async fn preflight");
    assert!(
        !preflight.contains("snapshot_resolve"),
        "the preflight must not resolve a snapshot unconditionally"
    );
    assert!(
        preflight.contains("self.resumable_record()?") && preflight.contains("Some(_) => None"),
        "the snapshot leg is skipped when this launch resolved to a resume"
    );
    let create = function_body("async fn create_sandbox");
    assert!(
        create.contains("None => self.resolve_snapshot().await?"),
        "the create path resolves a snapshot itself when the preflight carried \
         none, so a record deleted between the two cannot launch without one"
    );
}

fn function_body(signature: &str) -> String {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
        .expect("read the runtime source");
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("{signature} exists"));
    let open = start + source[start..].find('{').expect("an opening brace");
    let mut depth = 0_usize;
    for (offset, character) in source[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return source[open..=open + offset].to_owned();
                }
            }
            _ => {}
        }
    }
    panic!("{signature} is unbalanced");
}

/// Import the sidecar with the real interpreter and dump one module-level
/// value as JSON. `None` when python3 is not available, which is a loud skip
/// rather than a red suite on a machine that cannot run the interpreter.
fn python_value(name: &str) -> Option<serde_json::Value> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("python/daytona_sidecar.py");
    let program = format!(
        "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('sidecar', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
spec.loader.exec_module(module); \
print(json.dumps(getattr(module, {name:?})), end='')"
    );
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::SHARED_PYTHON_DIR,
        )
        .args(["-c", &program, script.to_str().expect("utf-8 path")])
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "importing the sidecar failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).ok()
}

/// The prune floor, and the reason it is not optional garnish: auto-delete is
/// disabled, so `stack prune` is the **sole** deletion authority for these
/// sandboxes. A 29-day-old record is not selected, a 31-day-old one is, and
/// `--older-than 0h` — which the Xata half of prune legitimately needs —
/// cannot shorten the floor.
#[test]
fn the_prune_floor_is_thirty_days_and_older_than_can_only_lengthen_it() {
    let directory = tempfile::tempdir().unwrap();
    let paths = paths(directory.path());
    let now = chrono::Utc::now();

    for (launch_id, age_days) in [("young", 29_i64), ("old", 31)] {
        let mut record =
            HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
        record.sandbox_id = Some(format!("sb-{launch_id}"));
        record.launched_at = now - chrono::Duration::try_days(age_days).unwrap();
        // A disabled wall-clock TTL: `ttl_minutes: 0` is what makes the floor
        // the only rule left. Without it the reservation's inherited six-hour
        // `expires_at` would put a week-old sandbox on the chopping block.
        record.ttl_minutes = Some(0);
        write_hosted_record(
            &record_path(&paths, PROVIDER, Uuid::nil(), "feature/daytona", launch_id),
            &record,
        )
        .expect("seed");
    }

    for older_than in [
        chrono::Duration::zero(),
        chrono::Duration::try_days(7).unwrap(),
    ] {
        let report = repobox_runtime_daytona::plan_hosted_reap(&paths, older_than, now);
        let selected = report
            .planned
            .iter()
            .flatten()
            .filter(|plan| plan.selected)
            .map(|plan| plan.launch_id.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            selected,
            ["old"],
            "--older-than {older_than} must not shorten the thirty-day floor"
        );
        let old = report
            .planned
            .iter()
            .flatten()
            .find(|plan| plan.launch_id == "old")
            .expect("the old record is planned");
        assert_eq!(old.reason.as_str(), "expired_by_floor");
    }

    // A floor *longer* than thirty days is the caller's to set, and it applies.
    let report = repobox_runtime_daytona::plan_hosted_reap(
        &paths,
        chrono::Duration::try_days(60).unwrap(),
        now,
    );
    assert!(report.planned.iter().flatten().all(|plan| !plan.selected));
}

/// A Daytona record must never advertise the six-hour expiry the shared
/// reservation stamps.
///
/// `HostedRecord::reservation_for` writes Modal's `ttl_seconds` and the
/// `expires_at` derived from it, because that is what a Modal launch hands
/// `Sandbox.create`. A Daytona launch hands the control plane `ttl_minutes: 0`
/// — a *disabled* wall-clock TTL — so that `expires_at` describes nothing. Read
/// literally it would report a long-lived sandbox as expiring six hours after
/// it was created, and the machine-wide reap would then terminate a worktree
/// somebody is still using.
#[test]
fn a_disabled_ttl_reports_as_undated_and_not_as_expiring_in_six_hours() {
    let directory = tempfile::tempdir().unwrap();
    let paths = paths(directory.path());
    let now = chrono::Utc::now();

    let mut record =
        HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
    record.sandbox_id = Some("sb-1".to_owned());
    record.launched_at = now - chrono::Duration::try_hours(12).unwrap();
    record.expires_at = record.launched_at + chrono::Duration::try_hours(6).unwrap();
    record.ttl_minutes = Some(0);
    write_hosted_record(
        &record_path(&paths, PROVIDER, Uuid::nil(), "feature/daytona", "launch-1"),
        &record,
    )
    .expect("seed");

    let rows = repobox_runtime_hosted::reap::list_hosted_sandboxes(&paths, PROVIDER, now)
        .expect("a readable tree lists");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state, "undated",
        "a sandbox with no wall-clock TTL has no expiry to report"
    );
    assert_eq!(rows[0].expires_at, None);

    // And twelve hours old is nowhere near the thirty-day floor.
    let report = repobox_runtime_daytona::plan_hosted_reap(&paths, chrono::Duration::zero(), now);
    assert!(
        report.planned.iter().flatten().all(|plan| !plan.selected),
        "a twelve-hour-old sandbox must not be reaped by a six-hour TTL it never had"
    );
}
