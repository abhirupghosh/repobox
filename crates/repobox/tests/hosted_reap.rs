#![cfg(unix)]

//! ADR 0001 §9's TTL reap, end to end through `repobox stack prune` and the
//! stub-sidecar seam (`REPOBOX_MODAL_SIDECAR`). No Modal launch happens here.
//!
//! The reap is the named backstop for the double-bill window ADR 0001 §8
//! accepts: a create that fails without proving its sandbox died leaves its
//! record behind on purpose, and nothing else on the machine will ever clear
//! it. Every assertion below is one of the ways that backstop can be wrong —
//! reaping a live launch, releasing another checkout's lock, claiming a
//! terminate it never proved, or touching state on a dry run.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use chrono::{Duration, Utc};
use repobox_core::paths::RepoboxPaths;
use repobox_runtime_modal::{
    HostedCheckoutLock, HostedCheckoutLockRef, HostedRecord, record_path, write_hosted_record,
};
use serde_json::Value;
use uuid::Uuid;

const ENVIRONMENT: &str = "feature/hosted-reap";
const WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e681";

/// Deliberately carries no `state.postgres.branch`: this is the shape a hosted
/// workspace has, and the shape whose `stack prune` used to refuse outright —
/// leaving a billed sandbox with no reaper anywhere on the machine.
const MANIFEST: &str = r#"version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e681
  name: hosted-reap
members:
  - { name: backend, repo: abhirupghosh/hosted-reap, path: ., git: { base_branch: main } }
data:
  base_environment: preprod
bindings:
  api:
    member: backend
    role: http
    shared: { url: https://api.preprod.abhirupghosh.com, health: /health }
    local: { exec: [sh, -c, "exit 0"], url: "http://127.0.0.1:8000", health: /health }
    consumes: [postgres]
state:
  postgres:
    default_mode: local
    local: { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled }
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable: []
  overrides: {}
"#;

/// The same workspace with a full `state.postgres.branch` Xata descriptor —
/// the shape whose prune *does* resolve Xata coordinates and therefore reaches
/// the credential gate. Values track the committed platform fixture's.
fn manifest_with_a_xata_branch() -> String {
    MANIFEST.replace(
        "    default_mode: local\n",
        concat!(
            "    default_mode: local\n",
            "    branch:\n",
            "      provider: xata\n",
            "      organization: 4pki1d\n",
            "      project: prj_oqn12ctbsl58t7ovdg9l5ajomk\n",
            "      base_branch: preprod\n",
            "      region: us-west-2\n",
            "      instance_type: xata.small\n",
            "      postgres_version: \"18\"\n",
            "      replicas: 1\n",
            "      runtime_role: pepper_app\n",
        ),
    )
}

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_manifest(MANIFEST)
    }

    fn with_manifest(manifest: &str) -> Self {
        let directory = tempfile::tempdir().expect("hosted reap fixture");
        let root = directory.path();
        let init = std::process::Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", ENVIRONMENT, "."])
            .status()
            .expect("git init");
        assert!(
            init.success(),
            "git init failed for the hosted reap fixture"
        );
        fs::write(root.join("repobox.workspace.yml"), manifest).unwrap();
        Self { directory }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn paths(&self) -> RepoboxPaths {
        #[cfg(target_os = "macos")]
        {
            let support = self
                .path()
                .join(".test-home/Library/Application Support/dev.abhirupghosh.repobox");
            return RepoboxPaths {
                config_dir: support.clone(),
                state_dir: support,
                cache_dir: self
                    .path()
                    .join(".test-home/Library/Caches/dev.abhirupghosh.repobox"),
            };
        }
        #[cfg(not(target_os = "macos"))]
        RepoboxPaths {
            config_dir: self.path().join(".test-xdg/config/repobox"),
            state_dir: self.path().join(".test-xdg/state/repobox"),
            cache_dir: self.path().join(".test-xdg/cache/repobox"),
        }
    }

    /// A stub sidecar whose `terminate` answers exactly as the Python one does.
    ///
    /// `mode` picks which half of the contract is under test: a proven kill, an
    /// already-dead sandbox, or a control-plane refusal that proves nothing.
    fn sidecar(&self, mode: &str) -> PathBuf {
        let path = self.path().join(format!("stub-sidecar-{mode}"));
        let terminate = match mode {
            "proven" => {
                r#"printf '{"ok":true,"verb":"terminate","sandbox_id":"sb-proven","already_gone":false}\n'"#
            }
            "already-gone" => {
                r#"printf '{"ok":true,"verb":"terminate","sandbox_id":"sb-proven","already_gone":true}\n'"#
            }
            // The recovery ladder resolving a *recorded name* into an id the
            // record never held: the only moment that id is ever observed.
            "recovered" => {
                r#"printf '{"ok":true,"verb":"terminate","sandbox_id":"sb-recovered-by-name","already_gone":false}\n'"#
            }
            // What `recover_sandbox_id` does when the ladder finds nothing, and
            // what a terminate against an unreachable control plane looks like.
            // The control plane answered and the name is nowhere: the ladder ran
            // against a readable inventory. This is the one failure that is
            // evidence of *absence* rather than evidence of nothing.
            "absent" => {
                r#"printf '{"ok":false,"error":"sandbox `rbx-stranded` is in neither this account'"'"'s sandbox list nor its name index","kind":"sandbox_absent"}\n'; exit 1"#
            }
            // The lookup itself failed. Says nothing about whether the sandbox
            // is there.
            "refused" => {
                r#"printf '{"ok":false,"error":"could not recover sandbox_id for `rbx-stranded`: list: ConnectionError","kind":"sidecar_failed"}\n'; exit 1"#
            }
            "sdk_missing" => {
                r#"printf '{"ok":false,"error":"the Modal SDK could not be imported","kind":"sdk_unavailable"}\n'; exit 1"#
            }
            // Proves the streaming order from inside the loop: every terminate
            // after the first asserts that the previous record's `hosted_reaped`
            // is already on the redirected stdout file.
            "sequenced" => {
                concat!(
                    r#"echo call >>"$RBX_CALLS"; "#,
                    r#"if [ "$(wc -l <"$RBX_CALLS")" -gt 1 ] && ! grep -q hosted_reaped "$RBX_OUT"; then echo late >>"$RBX_LATE"; fi; "#,
                    r#"printf '{"ok":true,"verb":"terminate","sandbox_id":"sb-proven","already_gone":false}\n'"#
                )
            }
            other => panic!("unknown stub mode {other}"),
        };
        fs::write(
            &path,
            format!(
                "#!/bin/sh\ncat >/dev/null\ncase \"$1\" in\n  terminate) {terminate} ;;\n  *) printf '{{\"ok\":false,\"error\":\"unsupported stub verb\"}}\\n'; exit 1 ;;\nesac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn command(&self, mode: &str) -> Command {
        Command::from_std(self.bare(&self.sidecar(mode)))
    }

    /// The same invocation as [`Fixture::command`], as a plain
    /// `std::process::Command` so a test can redirect stdout to a file (the
    /// stream ordering proof) or point `REPOBOX_MODAL_SIDECAR` at a path that
    /// does not exist (the toolchain-failure proof).
    ///
    /// The Xata credential environment is cleared explicitly: a developer's own
    /// `XATA_API_KEY` must not decide which branch of `stack prune` these tests
    /// take.
    fn bare(&self, sidecar: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_repobox"));
        command
            .current_dir(self.path())
            .env("HOME", self.path().join(".test-home"))
            .env("XDG_CONFIG_HOME", self.path().join(".test-xdg/config"))
            .env("XDG_STATE_HOME", self.path().join(".test-xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join(".test-xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env("REPOBOX_MODAL_SIDECAR", sidecar)
            .env_remove("REPOBOX_ENV")
            .env_remove("XATA_API_KEY")
            .env_remove("REPOBOX_XATA_API_KEY");
        command
    }

    fn prune(&self, mode: &str, extra: &[&str]) -> std::process::Output {
        self.command(mode)
            .args(["stack", "prune", "--older-than", "0h"])
            .args(extra)
            .args(["--json", "--no-input"])
            .output()
            .expect("run stack prune")
    }

    /// Seed one launch record, optionally proven and optionally holding a lock.
    fn seed(&self, launch_id: &str, expires_in: Duration, sandbox_id: Option<&str>) -> PathBuf {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let mut record = HostedRecord::reservation_for(
            repobox_runtime_modal::PROVIDER,
            format!("rbx-{launch_id}"),
            workspace_id,
            ENVIRONMENT,
        );
        record.sandbox_id = sandbox_id.map(str::to_owned);
        record.expires_at = Utc::now() + expires_in;
        let path = record_path(&self.paths(), workspace_id, ENVIRONMENT, launch_id);
        write_hosted_record(&path, &record).expect("seed hosted record");
        path
    }

    /// Take a checkout lock and hand its identity back the way a launch does.
    fn lock(&self, checkout: &Path) -> HostedCheckoutLockRef {
        fs::create_dir_all(checkout).unwrap();
        let lock = HostedCheckoutLock::acquire(&self.paths(), checkout, ENVIRONMENT)
            .expect("checkout lock");
        let reference = lock.identity();
        lock.retain();
        reference
    }

    fn attach_lock(record_path: &Path, reference: &HostedCheckoutLockRef) {
        let mut record: HostedRecord =
            serde_json::from_slice(&fs::read(record_path).unwrap()).unwrap();
        record.checkout_lock = Some(reference.clone());
        write_hosted_record(record_path, &record).unwrap();
    }

    /// Every file under XDG state with its bytes: the state-tree diff that
    /// proves a dry run touched nothing.
    fn state_tree(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut tree = BTreeMap::new();
        let mut stack = vec![self.paths().state_dir];
        while let Some(directory) = stack.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(bytes) = fs::read(&path) {
                    tree.insert(path, bytes);
                }
            }
        }
        tree
    }
}

fn stream(output: &std::process::Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .map(|value| value.expect("JSON stdout value"))
        .collect()
}

fn events<'a>(stream: &'a [Value], name: &str) -> Vec<&'a Value> {
    stream
        .iter()
        .filter(|envelope| envelope["event"] == name)
        .map(|envelope| &envelope["data"])
        .collect()
}

/// The `stack prune` receipt: the last envelope carrying `data.hosted`.
fn receipt(stream: &[Value]) -> Value {
    stream
        .iter()
        .rev()
        .find(|envelope| !envelope["data"]["hosted"].is_null())
        .unwrap_or_else(|| panic!("no prune receipt in {stream:#?}"))["data"]
        .clone()
}

#[test]
fn an_expired_proven_record_is_reaped_end_to_end() {
    let fixture = Fixture::new();
    let record = fixture.seed("expired", -Duration::minutes(1), Some("sb-proven"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("proven", &["--yes"]);
    assert!(
        output.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stream = stream(&output);

    let planned = events(&stream, "hosted_reap_planned");
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0]["reason"], "expired");
    assert_eq!(planned[0]["sandbox_id"], "sb-proven");
    assert_eq!(
        planned[0]["owned_xata"], false,
        "no hosted record owns a Xata branch until A4's provisioning lands"
    );

    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0]["sandbox_id"], "sb-proven");
    assert_eq!(reaped[0]["already_gone"], false);
    assert_eq!(reaped[0]["record_deleted"], true);
    assert_eq!(reaped[0]["lock_release"], "released");
    assert!(reaped[0]["unproven"].is_null());

    assert!(!record.exists(), "the reaped record must be deleted");
    assert!(
        !HostedCheckoutLock::is_held(&fixture.paths(), &checkout),
        "the reaped launch's checkout lock must be released"
    );
    let receipt = receipt(&stream);
    assert_eq!(receipt["hosted"]["reaped"][0]["launch_id"], "expired");
    assert_eq!(receipt["hosted"]["orphaned_secret_bundles"], 0);
    assert_eq!(
        receipt["xata_unavailable"], "workspace_branch_xata_invalid",
        "the Xata half must be reported as unavailable, not as a clean zero"
    );
    assert!(
        receipt["deleted"].is_null(),
        "no Xata branch count was observed"
    );
    // The hosted-only receipt mirrors the unified one's key set for the same
    // `--dry-run` state, with the Xata values `null`. A missing key is not a
    // `null`, so a reader diffing the two must find the Xata half reported as
    // unknown rather than reported in a different shape.
    let keys = receipt.as_object().expect("receipt object");
    for key in ["provider", "deleted", "reconciled_absent", "targets"] {
        assert!(keys[key].is_null(), "{key} must be reported as unknown");
    }
    assert!(
        !keys.contains_key("dry_run") && !keys.contains_key("delete_calls"),
        "the unified mutation receipt carries neither key, so neither may appear here: {:?}",
        keys.keys().collect::<Vec<_>>()
    );
}

/// A launch inside its own TTL is not prune's business, whatever floor the
/// operator passed. `--older-than 0h` here is the most aggressive floor there
/// is, and it still must not touch a live sandbox.
#[test]
fn a_record_inside_its_own_ttl_survives_the_most_aggressive_floor() {
    let fixture = Fixture::new();
    let record = fixture.seed("live", Duration::hours(5), Some("sb-live"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("proven", &["--yes"]);
    assert!(output.status.success());
    let stream = stream(&output);

    assert!(
        events(&stream, "hosted_reap_planned").is_empty(),
        "a live launch is never planned for reaping"
    );
    assert!(events(&stream, "hosted_reaped").is_empty());
    assert!(record.exists(), "a live launch's record must survive prune");
    assert!(
        HostedCheckoutLock::is_held(&fixture.paths(), &checkout),
        "a live launch keeps its checkout lock"
    );
    let receipt = receipt(&stream);
    assert_eq!(receipt["hosted"]["planned"][0]["reason"], "live");
    assert_eq!(receipt["hosted"]["planned"][0]["selected"], false);
    assert_eq!(
        receipt["hosted"]["reaped"].as_array().map(Vec::len),
        Some(0),
        "the pass ran and reaped nothing, which is not the same as not running"
    );
}

/// The failed-create case ADR 0001 §8 leaves behind: a reservation that never
/// got a sandbox id. Past its own TTL the recovery ladder is all there is, and
/// when the ladder runs against a readable inventory and finds nothing, the
/// record is cleared — otherwise the checkout it locked stays wedged forever —
/// and what could not be proven is reported rather than dressed up as a kill.
#[test]
fn a_reservation_the_ladder_proves_absent_is_reaped_and_reported_unproven() {
    let fixture = Fixture::new();
    let record = fixture.seed("stranded", -Duration::hours(1), None);
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("absent", &["--yes"]);
    assert!(output.status.success());
    let stream = stream(&output);

    let planned = events(&stream, "hosted_reap_planned");
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0]["proven"], false);
    assert!(planned[0]["sandbox_id"].is_null());

    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(reaped[0]["record_deleted"], true);
    assert_eq!(reaped[0]["lock_release"], "released");
    let unproven = reaped[0]["unproven"].as_str().expect("an honest reason");
    assert!(
        !unproven.is_empty() && reaped[0]["already_gone"] == false,
        "an unrecovered reservation must not be reported as a proven kill: {unproven}"
    );

    assert!(
        !record.exists(),
        "an expired reservation must not wedge its checkout"
    );
    assert!(!HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
}

/// The inversion this reap must never perform: **failing to determine** a
/// sandbox's fate is not evidence that it is gone.
///
/// A reservation names only a sandbox name, so the recovery ladder is the only
/// way to learn anything about it. When that ladder *errors* — an unreadable
/// listing, a lookup that threw, a terminate that threw, a sidecar that died on
/// a missing toolchain — the record is the only remaining handle on a sandbox
/// that may still be running and billing. Deleting it there would make the
/// backstop against orphans into a source of them, on evidence never gathered.
///
/// Every failure shape is asserted, because they arrive as different codes and
/// only one of them (`sandbox_absent`) may ever delete.
#[test]
fn a_reservation_whose_fate_is_undetermined_keeps_its_record_and_lock() {
    for mode in ["refused", "sdk_missing"] {
        let fixture = Fixture::new();
        let record = fixture.seed("stranded", -Duration::hours(1), None);
        let checkout = fixture.path().join("worktree");
        let reference = fixture.lock(&checkout);
        Fixture::attach_lock(&record, &reference);

        let output = fixture.prune(mode, &["--yes"]);
        assert!(output.status.success(), "{mode}: prune reports, never dies");
        let stream = stream(&output);

        let reaped = events(&stream, "hosted_reaped");
        assert_eq!(reaped.len(), 1, "{mode}");
        assert_eq!(
            reaped[0]["record_deleted"], false,
            "{mode}: an undetermined fate must not delete the only handle to a \
             sandbox that may still be billing"
        );
        assert_eq!(
            reaped[0]["lock_release"], "not_attempted",
            "{mode}: a kept record must keep its lock, or a second launch takes \
             the checkout while the first is still recorded as holding it"
        );
        let unproven = reaped[0]["unproven"]
            .as_str()
            .expect("the failure is reported per record");
        assert!(!unproven.is_empty(), "{mode}");

        assert!(record.exists(), "{mode}: the record survives for the retry");
        assert!(
            HostedCheckoutLock::is_held(&fixture.paths(), &checkout),
            "{mode}: the lock survives with its record"
        );
    }
}

/// Keeping the record is only honest if the next pass actually retries it. An
/// expired record does not stop being expired, so once the condition clears —
/// the network returns, `uv` is installed, the control plane answers — the very
/// next prune reaps it with no operator intervention.
#[test]
fn a_kept_record_is_reaped_by_the_next_pass_once_the_condition_clears() {
    let fixture = Fixture::new();
    let record = fixture.seed("stranded", -Duration::hours(1), None);
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    // Pass one: the lookup errors, so nothing is concluded and nothing deleted.
    let first = fixture.prune("refused", &["--yes"]);
    assert!(first.status.success());
    let first_stream = stream(&first);
    assert_eq!(
        events(&first_stream, "hosted_reaped")[0]["record_deleted"],
        false
    );
    assert!(record.exists());

    // Pass two: the control plane answers, and the same record is reaped.
    let second = fixture.prune("absent", &["--yes"]);
    assert!(second.status.success());
    let second_stream = stream(&second);
    let reaped = events(&second_stream, "hosted_reaped");
    assert_eq!(reaped.len(), 1, "the kept record is retried, not skipped");
    assert_eq!(reaped[0]["record_deleted"], true);
    assert_eq!(reaped[0]["lock_release"], "released");

    assert!(!record.exists(), "the retry clears the record");
    assert!(!HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
}

/// exists — the id is the handle the next prune needs.
#[test]
fn a_refused_terminate_leaves_a_proven_record_and_its_lock_alone() {
    let fixture = Fixture::new();
    let record = fixture.seed("refused", -Duration::hours(1), Some("sb-refused"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("refused", &["--yes"]);
    assert!(output.status.success());
    let stream = stream(&output);

    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0]["record_deleted"], false);
    assert_eq!(
        reaped[0]["lock_release"], "not_attempted",
        "a kept record keeps its lock: releasing it would free the checkout for a second billed launch"
    );
    assert!(
        reaped[0]["unproven"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert!(
        reaped[0]["already_gone"] == false,
        "nothing was proven gone"
    );

    assert!(
        record.exists(),
        "the only handle on a live sandbox must survive"
    );
    assert!(HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
}

/// An already-dead sandbox is a successful reap that killed nothing, and the
/// receipt says so rather than claiming a terminate.
#[test]
fn an_already_gone_sandbox_is_reaped_without_claiming_a_kill() {
    let fixture = Fixture::new();
    let record = fixture.seed("gone", -Duration::hours(7), Some("sb-proven"));

    let output = fixture.prune("already-gone", &["--yes"]);
    assert!(output.status.success());
    let reaped = stream(&output);
    let reaped = events(&reaped, "hosted_reaped");
    assert_eq!(reaped[0]["already_gone"], true);
    assert_eq!(reaped[0]["record_deleted"], true);
    assert_eq!(
        reaped[0]["lock_release"], "unrecorded",
        "a record written before checkout_lock shipped names no lock to release"
    );
    assert!(!record.exists());
}

/// `--dry-run` lists and touches nothing — asserted as a byte-for-byte diff of
/// the whole state tree, not as an absence of one particular write.
#[test]
fn a_dry_run_plans_the_reap_and_touches_no_state() {
    let fixture = Fixture::new();
    let expired = fixture.seed("expired", -Duration::hours(2), Some("sb-proven"));
    let live = fixture.seed("live", Duration::hours(3), Some("sb-live"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&expired, &reference);

    let before = fixture.state_tree();
    let output = fixture.prune("proven", &["--dry-run"]);
    let after = fixture.state_tree();
    assert!(
        output.status.success(),
        "dry-run prune failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stream = stream(&output);
    assert_eq!(
        events(&stream, "hosted_reap_planned").len(),
        1,
        "a dry run still lists what it would reap"
    );
    assert!(
        events(&stream, "hosted_reaped").is_empty(),
        "a dry run never reaps"
    );
    let receipt = receipt(&stream);
    assert_eq!(receipt["dry_run"], true);
    assert!(
        receipt["hosted"]["reaped"].is_null(),
        "a dry run performed no reap, which is not a reap that found nothing"
    );
    assert!(receipt["hosted"]["orphaned_secret_bundles"].is_null());
    // Mirrors the unified dry-run receipt's key set, Xata values `null`.
    let keys = receipt.as_object().expect("receipt object");
    for key in ["provider", "targets", "branches", "delete_calls"] {
        assert!(
            keys.contains_key(key) && keys[key].is_null(),
            "the unified dry run reports {key}, so this one must report it as unknown: {:?}",
            keys.keys().collect::<Vec<_>>()
        );
    }

    assert_eq!(before, after, "a dry run must not change one byte of state");
    assert!(expired.exists() && live.exists());
    assert!(HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
}

/// Two checkouts on one machine, same environment: the case where ownership
/// alone cannot tell two locks apart, and where a reap that matched on
/// environment would free a live launch's checkout for a second billed launch.
#[test]
fn a_reap_never_releases_another_checkouts_lock() {
    let fixture = Fixture::new();
    let mine = fixture.path().join("wt-mine");
    let theirs = fixture.path().join("wt-theirs");
    let my_reference = fixture.lock(&mine);
    fixture.lock(&theirs);
    let record = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));
    Fixture::attach_lock(&record, &my_reference);
    // A second, live launch from the other checkout, so the reap has a
    // same-environment neighbour it could get wrong.
    fixture.seed("neighbour", Duration::hours(4), Some("sb-live"));

    let output = fixture.prune("proven", &["--yes"]);
    assert!(output.status.success());

    assert!(!HostedCheckoutLock::is_held(&fixture.paths(), &mine));
    assert!(
        HostedCheckoutLock::is_held(&fixture.paths(), &theirs),
        "a foreign checkout's lock must survive a reap of a same-environment record"
    );
    assert_eq!(
        HostedCheckoutLock::owner(&fixture.paths(), &theirs)
            .expect("the foreign lock keeps its owner")
            .environment,
        ENVIRONMENT
    );
}

/// A machine with no hosted records reaps nothing and says so, and the Xata
/// refusal it would have raised is still reported — as the per-provider skip
/// #259 introduced, not as a failure that hides the pass (#276).
///
/// This case used to refuse outright, so that the hosted union could not turn
/// an unrelated misconfiguration into a success. It no longer needs to: the
/// refusal travels on the envelope under `xata_unavailable` and in
/// `skipped_providers`, and an empty machine is a complete answer to what the
/// reap asks rather than a pass that failed to run. `stack list --remote`
/// already answered this posture at exit 0, and two surfaces the same PR made
/// per-provider must not disagree about one posture. A misconfiguration that
/// really is unrelated — a manifest that will not parse, a descriptor that is
/// present and wrong — still fails as itself; that is the test below.
#[test]
fn a_machine_with_no_hosted_records_reaps_nothing_and_reports_the_xata_refusal() {
    let fixture = Fixture::new();
    let output = fixture.prune("proven", &["--yes"]);

    assert!(
        output.status.success(),
        "an empty machine is an empty reap, not a refusal: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = receipt(&stream(&output));
    assert_eq!(data["xata_unavailable"], "workspace_branch_xata_invalid");
    assert_eq!(
        data["skipped_providers"][0]["code"], "workspace_branch_xata_invalid",
        "the refusal is reported by name, never dropped: {data}"
    );
    assert_eq!(data["hosted"]["reaped"], serde_json::json!([]));
    assert_eq!(
        data["deleted"],
        Value::Null,
        "a Xata half that was never consulted is never a zero"
    );
}

/// A refusal that means *the manifest is broken* must not be answered with a
/// reap. The hosted union diverts on what a refusal means, never on which call
/// raised it — `RemoteRegistryContext::load` reports "no Xata descriptor" and
/// "this manifest does not parse" from the same place, and turning the second
/// into an exit 0 would hide a configuration error behind a billing backstop.
///
/// The second case is also the invariant that makes
/// `workspace_branch_xata_invalid` safe to read as *absent*: a descriptor that
/// is present and wrong is rejected earlier, by `WorkspaceConfig::validate`, so
/// that code can only ever reach the divert from the missing-descriptor branch.
#[test]
fn a_malformed_workspace_manifest_still_fails_as_itself() {
    for (label, manifest) in [
        (
            "an unparseable manifest",
            MANIFEST.replace(
                "members:\n",
                "members: \"this should be a list\"\nignored_members:\n",
            ),
        ),
        (
            "a present but invalid Xata descriptor",
            manifest_with_a_xata_branch().replace("runtime_role: pepper_app", "runtime_role: nope"),
        ),
    ] {
        let fixture = Fixture::with_manifest(&manifest);
        let record = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));
        let checkout = fixture.path().join("worktree");
        let reference = fixture.lock(&checkout);
        Fixture::attach_lock(&record, &reference);

        let output = fixture.prune("proven", &["--yes"]);
        assert!(
            !output.status.success(),
            "{label} must not exit 0: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let error: Value = serde_json::from_slice(&output.stderr).expect("JSON error envelope");
        assert_eq!(
            error["error"]["code"], "workspace_manifest_invalid",
            "{label} must name the manifest"
        );
        assert!(
            events(&stream(&output), "hosted_reaped").is_empty(),
            "{label}: nothing may be reaped behind a broken manifest"
        );
        assert!(record.exists(), "{label}: the record must survive");
        assert!(HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
    }
}

/// The audit's own repro: a normally configured hosted workspace whose Xata
/// credential will not load. The refusal is still the credential's — code and
/// exit status unchanged — but it no longer cancels the billing backstop, which
/// was the only reaper this machine had.
#[test]
fn a_broken_xata_credential_reaps_before_it_fails_as_itself() {
    let fixture = Fixture::with_manifest(&manifest_with_a_xata_branch());
    let record = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("proven", &["--yes"]);
    assert_eq!(
        output.status.code(),
        Some(4),
        "the authentication exit code must survive the reap that now precedes it"
    );
    let error: Value = serde_json::from_slice(&output.stderr).expect("JSON error envelope");
    assert_eq!(
        error["error"]["code"], "xata_api_key_missing",
        "the credential failure must be reported as itself, not as a partial success"
    );

    let stream = stream(&output);
    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(reaped.len(), 1, "the hosted half still ran");
    assert_eq!(reaped[0]["record_deleted"], true);
    assert_eq!(reaped[0]["lock_release"], "released");
    assert!(!record.exists(), "the billed sandbox's record was cleared");
    assert!(!HostedCheckoutLock::is_held(&fixture.paths(), &checkout));
}

/// The same path under `--dry-run`: listing what is billing must not require a
/// working Xata credential either, and it still must not touch a byte.
#[test]
fn a_broken_xata_credential_still_lists_the_hosted_half_on_a_dry_run() {
    let fixture = Fixture::with_manifest(&manifest_with_a_xata_branch());
    let record = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));

    let before = fixture.state_tree();
    let output = fixture.prune("proven", &["--dry-run"]);
    let after = fixture.state_tree();

    assert_eq!(output.status.code(), Some(4));
    let error: Value = serde_json::from_slice(&output.stderr).expect("JSON error envelope");
    assert_eq!(error["error"]["code"], "xata_api_key_missing");
    let stream = stream(&output);
    assert_eq!(
        events(&stream, "hosted_reap_planned").len(),
        1,
        "a dry run must be able to say what is billing"
    );
    assert!(events(&stream, "hosted_reaped").is_empty());
    assert_eq!(before, after, "a dry run must not change one byte of state");
    assert!(record.exists());
}

/// A reap kills billed sandboxes and deletes the only local record of them, so
/// the report cannot wait for the loop to end: an interrupt lands between
/// records. Proven from inside the loop — every terminate after the first
/// asserts the previous record's `hosted_reaped` is already flushed to stdout.
#[test]
fn each_reaped_record_is_streamed_before_the_next_terminate() {
    let fixture = Fixture::new();
    let first = fixture.seed("a-first", -Duration::hours(1), Some("sb-proven"));
    let second = fixture.seed("b-second", -Duration::hours(2), Some("sb-proven"));
    let third = fixture.seed("c-third", -Duration::hours(3), Some("sb-proven"));
    let calls = fixture.path().join("terminate-calls");
    let late = fixture.path().join("late-report");
    let stdout = fixture.path().join("prune-stdout.json");

    let status = fixture
        .bare(&fixture.sidecar("sequenced"))
        .args(["stack", "prune", "--older-than", "0h", "--yes"])
        .args(["--json", "--no-input"])
        .env("RBX_CALLS", &calls)
        .env("RBX_LATE", &late)
        .env("RBX_OUT", &stdout)
        .stdout(fs::File::create(&stdout).expect("stdout file"))
        .status()
        .expect("run stack prune");

    assert!(status.success());
    assert_eq!(
        fs::read_to_string(&calls)
            .expect("terminate calls")
            .lines()
            .count(),
        3,
        "every expired record is terminated"
    );
    assert!(
        !late.exists(),
        "a terminate ran while a previous record's `hosted_reaped` was still unreported"
    );
    assert!(!first.exists() && !second.exists() && !third.exists());
}

/// A failure that never reached Modal proves nothing about any sandbox, so it
/// must not be allowed to clear records — least of all every expired
/// reservation on the machine, whose deletion is only defensible when the
/// sidecar's recovery ladder actually ran and found nothing.
#[test]
fn a_missing_sidecar_keeps_every_record_it_could_not_ask_about() {
    let fixture = Fixture::new();
    let reservation = fixture.seed("stranded", -Duration::hours(1), None);
    let proven = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));
    let checkout = fixture.path().join("worktree");
    let reference = fixture.lock(&checkout);
    Fixture::attach_lock(&reservation, &reference);

    let output = fixture
        .bare(&fixture.path().join("no-such-sidecar"))
        .args(["stack", "prune", "--older-than", "0h", "--yes"])
        .args(["--json", "--no-input"])
        .output()
        .expect("run stack prune");
    assert!(output.status.success());
    let stream = stream(&output);

    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(reaped.len(), 2);
    for outcome in &reaped {
        assert_eq!(
            outcome["record_deleted"], false,
            "a toolchain failure is not evidence about a sandbox: {outcome:#?}"
        );
        assert_eq!(outcome["lock_release"], "not_attempted");
    }
    assert!(
        reservation.exists() && proven.exists(),
        "no record may be cleared by a sidecar that never ran"
    );
    assert!(
        HostedCheckoutLock::is_held(&fixture.paths(), &checkout),
        "the kept record keeps its lock with it"
    );
    let notes = receipt(&stream)["hosted"]["notes"]
        .as_array()
        .expect("notes")
        .clone();
    assert!(
        notes.iter().any(|note| note
            .as_str()
            .is_some_and(|note| note.contains("record and checkout lock were kept"))),
        "the receipt must say the checkout is still held: {notes:?}"
    );
}

/// The field lists in `docs/agent-contract.md` are parsed and compared against
/// what `stack prune` really emits.
///
/// A substring pin in `contract_docs.rs` proves the contract *says* something;
/// this proves the contract says what the product *does*. Without it, both
/// event payloads could drift a field at a time and every doc test would still
/// pass.
#[test]
fn the_documented_event_shapes_are_the_shapes_prune_emits() {
    let fixture = Fixture::new();
    let record = fixture.seed("expired", -Duration::hours(1), Some("sb-proven"));
    let reference = fixture.lock(&fixture.path().join("worktree"));
    Fixture::attach_lock(&record, &reference);

    let output = fixture.prune("proven", &["--yes"]);
    assert!(output.status.success());
    let stream = stream(&output);

    for event in ["hosted_reap_planned", "hosted_reaped"] {
        let emitted = events(&stream, event);
        let emitted = emitted
            .first()
            .unwrap_or_else(|| panic!("{event} must be emitted"))
            .as_object()
            .expect("event data is an object")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        // `serde_json` maps are ordered, so both sides are compared sorted:
        // this pins the field *set*, which is what an agent reads.
        let mut documented = documented_fields(event);
        documented.sort();
        assert_eq!(
            documented, emitted,
            "the agent contract's field list for {event} must be exactly the set prune emits"
        );
    }
}

/// The `{a, b, c}` field list the agent contract documents for one event.
fn documented_fields(event: &str) -> Vec<String> {
    let contract = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/agent-contract.md"),
    )
    .expect("agent contract");
    let marker = format!("`{event}` data is `{{");
    let start = contract
        .find(&marker)
        .unwrap_or_else(|| panic!("the agent contract must document {event}'s data shape"))
        + marker.len();
    let end = start
        + contract[start..]
            .find("}`")
            .expect("the documented field list must be closed");
    contract[start..end]
        .split(',')
        .map(|field| field.trim().to_owned())
        .collect()
}

/// An unproven reservation whose name the recovery ladder *does* resolve must
/// report the id the ladder found. The record never held one, so this is the
/// only place that id is ever observable — reporting the record's `null`
/// instead would lose the single piece of evidence the sandbox existed.
#[test]
fn a_recovered_reservation_reports_the_id_its_name_resolved_to() {
    let fixture = Fixture::new();
    let record = fixture.seed("stranded", -Duration::hours(1), None);

    let output = fixture.prune("recovered", &["--yes"]);
    assert!(output.status.success());
    let stream = stream(&output);

    assert!(
        events(&stream, "hosted_reap_planned")[0]["sandbox_id"].is_null(),
        "the record itself never held an id"
    );
    let reaped = events(&stream, "hosted_reaped");
    assert_eq!(
        reaped[0]["sandbox_id"], "sb-recovered-by-name",
        "the reap must report the id the sidecar proved, not the record's null"
    );
    assert_eq!(reaped[0]["record_deleted"], true);
    assert!(reaped[0]["unproven"].is_null());
    assert!(!record.exists());
}
