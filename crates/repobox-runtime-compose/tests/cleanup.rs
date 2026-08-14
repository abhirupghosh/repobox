#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use repobox_core::runtime::RuntimeDriver;
use repobox_process::{
    OperationCancellation, RuntimeCleanupDriver, RuntimeCleanupIdentity,
    RuntimeResourceDisposition, RuntimeResourceKind,
};
use repobox_runtime_compose::ComposeRuntime;
use serde_json::{Value, json};

struct FakeDocker {
    _temporary: tempfile::TempDir,
    state: PathBuf,
    executable: PathBuf,
}

impl FakeDocker {
    fn new(project: Value) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        let bin = temporary.path().join("bin");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            state.join("project.json"),
            serde_json::to_vec(&project).unwrap(),
        )
        .unwrap();
        let executable = bin.join("docker");
        fs::write(&executable, FAKE_DOCKER).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        Self {
            _temporary: temporary,
            state,
            executable,
        }
    }

    fn command_environment(&self) -> BTreeMap<String, String> {
        let previous = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.executable.parent().unwrap().to_path_buf()];
        paths.extend(std::env::split_paths(&previous));
        BTreeMap::from([
            (
                "FAKE_DOCKER_STATE".to_owned(),
                self.state.display().to_string(),
            ),
            (
                "PATH".to_owned(),
                std::env::join_paths(paths)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
        ])
    }

    fn runtime(&self) -> ComposeRuntime {
        ComposeRuntime::new(
            self.state.clone(),
            vec![PathBuf::from("compose.yml")],
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            self.command_environment(),
        )
        .with_docker_program(&self.executable)
    }

    fn set_project(&self, project: Value) {
        fs::write(
            self.state.join("project.json"),
            serde_json::to_vec(&project).unwrap(),
        )
        .unwrap();
    }

    fn set_ids(&self, phase: &str, kind: &str, ids: &[&str]) {
        fs::write(
            self.state.join(format!("{phase}_{kind}_ids")),
            ids.join("\n") + if ids.is_empty() { "" } else { "\n" },
        )
        .unwrap();
    }

    fn set_inspect(&self, phase: &str, kind: &str, id: &str, value: Value) {
        fs::write(
            self.state.join(format!("{phase}_{kind}_{id}.json")),
            serde_json::to_vec(&vec![value]).unwrap(),
        )
        .unwrap();
    }

    fn commands(&self) -> Vec<String> {
        fs::read_to_string(self.state.join("commands"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn clear_commands(&self) {
        fs::write(self.state.join("commands"), "").unwrap();
    }

    fn reset_phase(&self) {
        let _ = fs::remove_file(self.state.join("post_phase"));
    }

    fn enable(&self, flag: &str) {
        fs::write(self.state.join(flag), "").unwrap();
    }

    fn active_pid(&self) -> u32 {
        fs::read_to_string(self.state.join("active_pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

const FAKE_DOCKER: &str = r#"#!/bin/sh
set -eu
state=${FAKE_DOCKER_STATE:?}
printf '%s\n' "$*" >> "$state/commands"
if [ "$1" = compose ]; then
  shift
  case " $* " in
    *" config --format json "*) cat "$state/project.json" ;;
    *) cat >/dev/null; touch "$state/started" ;;
  esac
  exit 0
fi
kind=$1
verb=$2
shift 2
if [ -f "$state/hang_$verb" ]; then
  printf '%s\n' "$$" > "$state/active_pid"
  while :; do :; done
fi
if [ -f "$state/oversize_$verb" ]; then
  printf '%s\n' "$$" > "$state/active_pid"
  while :; do printf '%01024d\n' 0; done
fi
if [ "$verb" = ls ]; then
  phase=pre
  [ ! -f "$state/post_phase" ] || phase=post
  file="$state/${phase}_${kind}_ids"
  [ ! -f "$file" ] || cat "$file"
  exit 0
fi
if [ "$verb" = inspect ]; then
  phase=pre
  [ ! -f "$state/post_phase" ] || phase=post
  file="$state/${phase}_${kind}_$1.json"
  [ -f "$file" ] || file="$state/pre_${kind}_$1.json"
  cat "$file"
  exit 0
fi
if [ "$verb" = rm ]; then
  id=$1
  [ "$kind" != container ] || { [ "$id" != --force ] || id=$2; }
  if [ -f "$state/spin_rm" ]; then
    touch "$state/rm_started"
    while [ -f "$state/spin_rm" ]; do :; done
  fi
  if [ -f "$state/fail_${kind}_${id}" ]; then
    exit 17
  fi
  touch "$state/post_phase"
  exit 0
fi
exit 64
"#;

fn base_project() -> Value {
    json!({
        "services": {"api": {"image": "example.invalid/api:latest", "networks": ["default"]}},
        "networks": {"default": {}}
    })
}

fn project_with_external() -> Value {
    json!({
        "services": {"api": {
            "image": "example.invalid/api:latest",
            "volumes": ["shared:/shared"],
            "networks": ["shared-net", "default"],
            "environment": {"SECRET_SENTINEL": "must-not-enter-authority"},
            "command": ["sh", "-c", "echo must-not-enter-authority"]
        }},
        "volumes": {"shared": {"external": true, "name": "shared-volume"}},
        "networks": {
            "shared-net": {"external": true, "name": "shared-network"},
            "default": {}
        }
    })
}

fn bare_identity() -> RuntimeCleanupIdentity {
    RuntimeCleanupIdentity::new(
        "00000000-0000-0000-0000-000000000157",
        "rbx-test",
        "compose",
        "rbx-test",
        None,
    )
    .unwrap()
}

async fn durable_runtime(fake: &FakeDocker) -> (ComposeRuntime, RuntimeCleanupIdentity) {
    let runtime = fake.runtime();
    let identity = runtime
        .prepare_cleanup_identity(bare_identity(), &BTreeMap::new())
        .await
        .unwrap();
    let runtime = runtime.with_cleanup_identity(identity.clone()).unwrap();
    (runtime, identity)
}

fn labels(identity: &RuntimeCleanupIdentity) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("com.neura.repobox.managed".to_owned(), "true".to_owned()),
        (
            "com.neura.repobox.invocation".to_owned(),
            identity.invocation_id.to_string(),
        ),
        (
            "com.neura.repobox.instance".to_owned(),
            "rbx-test".to_owned(),
        ),
        (
            "com.neura.repobox.driver".to_owned(),
            "compose".to_owned(),
        ),
        (
            "com.neura.repobox.driver-resource".to_owned(),
            "rbx-test".to_owned(),
        ),
        (
            "com.docker.compose.project".to_owned(),
            "rbx-test".to_owned(),
        ),
    ])
}

fn container(id: &str, name: &str, labels: BTreeMap<String, String>) -> Value {
    json!({
        "Id": id,
        "Name": format!("/{name}"),
        "Config": {"Labels": labels},
        "Mounts": [],
        "NetworkSettings": {"Networks": {}}
    })
}

fn container_with_attachments(
    id: &str,
    name: &str,
    labels: BTreeMap<String, String>,
    volume: &str,
    network: &str,
) -> Value {
    json!({
        "Id": id,
        "Name": format!("/{name}"),
        "Config": {"Labels": labels},
        "Mounts": [{"Type": "volume", "Name": volume}],
        "NetworkSettings": {"Networks": {network: {"NetworkID": "external-network-id"}}}
    })
}

fn network(id: &str, name: &str, labels: BTreeMap<String, String>) -> Value {
    network_with_containers(id, name, labels, &[])
}

fn network_with_containers(
    id: &str,
    name: &str,
    labels: BTreeMap<String, String>,
    container_ids: &[&str],
) -> Value {
    let containers = container_ids
        .iter()
        .map(|id| ((*id).to_owned(), json!({})))
        .collect::<serde_json::Map<_, _>>();
    json!({"Id": id, "Name": name, "Labels": labels, "Containers": containers})
}

fn volume(name: &str, labels: BTreeMap<String, String>) -> Value {
    json!({"Name": name, "Labels": labels})
}

fn configure_owned_pair(fake: &FakeDocker, identity: &RuntimeCleanupIdentity) {
    fake.set_ids("pre", "container", &["container-id"]);
    fake.set_ids("pre", "network", &["network-id"]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_ids("post", "container", &[]);
    fake.set_ids("post", "network", &[]);
    fake.set_ids("post", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "container-id",
        container("container-id", "rbx-test-api-1", labels(identity)),
    );
    fake.set_inspect(
        "pre",
        "network",
        "network-id",
        network("network-id", "rbx-test_default", labels(identity)),
    );
}

fn assert_no_broad_mutation(commands: &[String]) {
    assert!(
        commands
            .iter()
            .all(|command| !command.contains("--remove-orphans"))
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.contains("compose down"))
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.contains("volume rm"))
    );
}

fn assert_process_reaped(pid: u32) {
    let status = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success(), "fake Docker process {pid} survived");
}

#[tokio::test(flavor = "current_thread")]
async fn exact_owned_resources_are_removed() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    configure_owned_pair(&fake, &identity);
    fake.clear_commands();
    let report = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert_eq!(report.deleted.len(), 2);
    assert!(report.remaining.is_empty());
    let commands = fake.commands();
    assert!(
        commands
            .iter()
            .any(|command| command == "container rm --force container-id")
    );
    assert!(
        commands
            .iter()
            .any(|command| command == "network rm network-id")
    );
    assert_no_broad_mutation(&commands);
}

#[tokio::test(flavor = "current_thread")]
async fn same_name_foreign_project_fails_before_mutation() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &["foreign-id"]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "foreign-id",
        container("foreign-id", "rbx-test-api-1", BTreeMap::new()),
    );
    fake.clear_commands();
    let failure = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap_err();
    assert_eq!(failure.error.code, "compose_cleanup_identity_ambiguous");
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
    assert_no_broad_mutation(&commands);
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_same_project_resource_created_after_snapshot_survives_exact_id_cleanup() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    configure_owned_pair(&fake, &identity);
    fake.set_ids("post", "container", &["foreign-after"]);
    fake.set_inspect(
        "post",
        "container",
        "foreign-after",
        container("foreign-after", "rbx-test-foreign-1", BTreeMap::new()),
    );
    let report = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert!(report.preserved.iter().any(|resource| {
        resource.immutable_id.as_deref() == Some("foreign-after")
            && resource.disposition == RuntimeResourceDisposition::NonOwned
    }));
    assert!(
        fake.commands()
            .iter()
            .all(|command| { !(command.contains(" rm ") && command.contains("foreign-after")) })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_same_project_orphan_blocks_start_without_pruning() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &["orphan-id"]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "orphan-id",
        container("orphan-id", "rbx-test-orphan-1", BTreeMap::new()),
    );
    fake.clear_commands();
    let error = runtime.start(&BTreeMap::new(), true).await.unwrap_err();
    assert_eq!(error.code, "compose_cleanup_identity_ambiguous");
    assert!(
        fake.commands()
            .iter()
            .all(|command| !command.contains(" up"))
    );

    fake.set_inspect(
        "pre",
        "container",
        "orphan-id",
        container("orphan-id", "rbx-test-orphan-1", labels(&identity)),
    );
    fake.clear_commands();
    runtime.start(&BTreeMap::new(), true).await.unwrap();
    let commands = fake.commands();
    assert!(
        commands
            .iter()
            .any(|command| command.contains(" up --detach"))
    );
    assert_no_broad_mutation(&commands);
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_container_attached_to_owned_network_blocks_start_without_mutation() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &[]);
    fake.set_ids("pre", "network", &["network-id"]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_inspect(
        "pre",
        "network",
        "network-id",
        network_with_containers(
            "network-id",
            "rbx-test_default",
            labels(&identity),
            &["foreign-id"],
        ),
    );
    fake.set_inspect(
        "pre",
        "container",
        "foreign-id",
        container("foreign-id", "foreign-container", BTreeMap::new()),
    );
    fake.clear_commands();

    let error = runtime.start(&BTreeMap::new(), true).await.unwrap_err();

    assert_eq!(error.code, "compose_cleanup_identity_ambiguous");
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" up")));
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
    assert_no_broad_mutation(&commands);
}

#[tokio::test(flavor = "current_thread")]
async fn hanging_docker_inspection_times_out_and_reaps_before_start() {
    let fake = FakeDocker::new(base_project());
    let (runtime, _) = durable_runtime(&fake).await;
    fake.clear_commands();
    fake.enable("hang_ls");

    let started = std::time::Instant::now();
    let error = runtime.start(&BTreeMap::new(), true).await.unwrap_err();

    assert_eq!(error.code, "compose_cleanup_identity_ambiguous");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_process_reaped(fake.active_pid());
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" up")));
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_docker_inspection_reaps_without_cleanup_mutation() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.clear_commands();
    fake.enable("hang_ls");
    let cancellation = OperationCancellation::default();
    let cancelling = cancellation.clone();
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancelling.cancel();
    });

    let failure = runtime.cleanup(&identity, &cancellation).await.unwrap_err();
    trigger.await.unwrap();

    assert_eq!(failure.error.code, "operation_interrupted");
    assert_process_reaped(fake.active_pid());
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
    assert!(commands.iter().all(|command| !command.contains(" up")));
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_docker_inspection_is_bounded_and_reaped_before_start() {
    let fake = FakeDocker::new(base_project());
    let (runtime, _) = durable_runtime(&fake).await;
    fake.clear_commands();
    fake.enable("oversize_ls");

    let error = runtime.start(&BTreeMap::new(), true).await.unwrap_err();

    assert_eq!(error.code, "compose_cleanup_identity_ambiguous");
    assert!(error.message.len() < 256);
    assert!(error.message.contains("diagnostics were redacted"));
    assert!(error.suggestion.is_some());
    assert_process_reaped(fake.active_pid());
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" up")));
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
}

#[tokio::test(flavor = "current_thread")]
async fn external_and_foreign_resources_are_preserved() {
    let fake = FakeDocker::new(project_with_external());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &["container-id"]);
    fake.set_ids("pre", "network", &["network-id"]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_ids("post", "container", &[]);
    fake.set_ids("post", "network", &[]);
    fake.set_ids("post", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "container-id",
        container_with_attachments(
            "container-id",
            "rbx-test-api-1",
            labels(&identity),
            "shared-volume",
            "shared-network",
        ),
    );
    fake.set_inspect(
        "pre",
        "network",
        "network-id",
        network("network-id", "rbx-test_default", labels(&identity)),
    );
    fake.set_inspect(
        "pre",
        "volume",
        "shared-volume",
        volume("shared-volume", BTreeMap::new()),
    );
    fake.set_inspect(
        "pre",
        "network",
        "shared-network",
        network("external-network-id", "shared-network", BTreeMap::new()),
    );
    let report = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert_eq!(report.deleted.len(), 2);
    assert_eq!(
        report
            .preserved
            .iter()
            .filter(|resource| resource.disposition == RuntimeResourceDisposition::NonOwned)
            .count(),
        2
    );
    let commands = fake.commands();
    assert!(
        commands
            .iter()
            .all(|command| !command.contains("shared-volume") || !command.contains(" rm "))
    );
    assert!(
        commands
            .iter()
            .all(|command| !command.contains("external-network-id") || !command.contains(" rm "))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn durable_external_authority_is_not_broadened_by_mutated_input() {
    let fake = FakeDocker::new(project_with_external());
    let (runtime, identity) = durable_runtime(&fake).await;
    let encoded = serde_json::to_vec(&identity).unwrap();
    assert!(!String::from_utf8_lossy(&encoded).contains("must-not-enter-authority"));
    let identity: RuntimeCleanupIdentity = serde_json::from_slice(&encoded).unwrap();
    fake.set_project(json!({
        "services": {"api": {"image": "changed", "volumes": ["new-shared:/data"]}},
        "volumes": {"new-shared": {"external": true, "name": "new-shared-volume"}}
    }));
    fake.set_ids("pre", "container", &["container-id"]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_ids("post", "container", &[]);
    fake.set_ids("post", "network", &[]);
    fake.set_ids("post", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "container-id",
        container_with_attachments(
            "container-id",
            "rbx-test-api-1",
            labels(&identity),
            "shared-volume",
            "shared-network",
        ),
    );
    fake.set_inspect(
        "pre",
        "volume",
        "shared-volume",
        volume("shared-volume", BTreeMap::new()),
    );
    fake.set_inspect(
        "pre",
        "network",
        "shared-network",
        network("external-network-id", "shared-network", BTreeMap::new()),
    );
    let report = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert_eq!(report.deleted.len(), 1);
    assert_eq!(report.preserved.len(), 2);

    fake.reset_phase();
    fake.set_ids("pre", "container", &[]);
    fake.set_ids("pre", "volume", &["new-shared-volume"]);
    fake.set_inspect(
        "pre",
        "volume",
        "new-shared-volume",
        volume("new-shared-volume", BTreeMap::new()),
    );
    fake.clear_commands();
    let failure = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap_err();
    assert_eq!(failure.error.code, "compose_cleanup_identity_ambiguous");
    assert!(
        fake.commands()
            .iter()
            .all(|command| !command.contains(" rm "))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn anonymous_volumes_are_rejected_before_resource_creation() {
    let fake = FakeDocker::new(json!({
        "services": {"api": {"image": "example.invalid/api", "volumes": ["/data"]}}
    }));
    fake.clear_commands();
    let error = fake
        .runtime()
        .prepare_cleanup_identity(bare_identity(), &BTreeMap::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "compose_cleanup_anonymous_volume_unsupported");
    let commands = fake.commands();
    assert!(commands.iter().all(|command| !command.contains(" up")));
    assert!(commands.iter().all(|command| !command.contains(" rm ")));
}

#[tokio::test(flavor = "current_thread")]
async fn named_volumes_without_immutable_delete_authority_are_preserved_and_reported() {
    let fake = FakeDocker::new(json!({
        "services": {"api": {"image": "example.invalid/api", "volumes": ["data:/data"]}},
        "volumes": {"data": {}}
    }));
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &[]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &["rbx-test_data"]);
    fake.set_ids("post", "container", &[]);
    fake.set_ids("post", "network", &[]);
    fake.set_ids("post", "volume", &["rbx-test_data"]);
    fake.set_inspect(
        "pre",
        "volume",
        "rbx-test_data",
        volume("rbx-test_data", labels(&identity)),
    );
    fake.set_inspect(
        "post",
        "volume",
        "rbx-test_data",
        volume("rbx-test_data", labels(&identity)),
    );
    let failure = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap_err();
    assert_eq!(failure.error.code, "compose_cleanup_incomplete");
    assert_eq!(failure.report.preserved.len(), 1);
    assert_eq!(failure.report.remaining.len(), 1);
    assert_eq!(
        failure.report.remaining[0].kind,
        RuntimeResourceKind::Volume
    );
    assert!(
        fake.commands()
            .iter()
            .all(|command| !command.contains("volume rm"))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn partial_removal_reports_exact_remaining_resources() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    configure_owned_pair(&fake, &identity);
    fake.set_ids("post", "network", &["network-id"]);
    fake.set_inspect(
        "post",
        "network",
        "network-id",
        network("network-id", "rbx-test_default", labels(&identity)),
    );
    fs::write(fake.state.join("fail_network_network-id"), "").unwrap();
    let failure = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap_err();
    assert_eq!(failure.error.code, "compose_cleanup_incomplete");
    assert_eq!(failure.report.deleted.len(), 1);
    assert_eq!(failure.report.remaining.len(), 1);
    assert_eq!(
        failure.report.remaining[0].immutable_id.as_deref(),
        Some("network-id")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_is_reaped_and_retry_is_idempotent() {
    let fake = FakeDocker::new(base_project());
    let (runtime, identity) = durable_runtime(&fake).await;
    fake.set_ids("pre", "container", &["container-id"]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &[]);
    fake.set_ids("post", "container", &[]);
    fake.set_ids("post", "network", &[]);
    fake.set_ids("post", "volume", &[]);
    fake.set_inspect(
        "pre",
        "container",
        "container-id",
        container("container-id", "rbx-test-api-1", labels(&identity)),
    );
    fs::write(fake.state.join("spin_rm"), "").unwrap();
    let cancellation = OperationCancellation::default();
    let cancelling = cancellation.clone();
    let rm_started = fake.state.join("rm_started");
    let trigger = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !rm_started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fake Docker removal starts before cancellation");
        cancelling.cancel();
    });
    let failure = runtime.cleanup(&identity, &cancellation).await.unwrap_err();
    trigger.await.unwrap();
    assert_eq!(failure.error.code, "compose_cleanup_incomplete");
    assert_eq!(failure.report.remaining.len(), 1);

    fs::remove_file(fake.state.join("spin_rm")).unwrap();
    fake.reset_phase();
    let retry = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert!(retry.remaining.is_empty());
    let absent = runtime
        .cleanup(&identity, &OperationCancellation::default())
        .await
        .unwrap();
    assert!(absent.deleted.is_empty());
    assert!(absent.remaining.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn missing_or_invalid_authority_fails_closed() {
    let fake = FakeDocker::new(base_project());
    fake.set_ids("pre", "container", &[]);
    fake.set_ids("pre", "network", &[]);
    fake.set_ids("pre", "volume", &[]);
    fake.clear_commands();
    let runtime = fake.runtime();
    let failure = runtime
        .cleanup(&bare_identity(), &OperationCancellation::default())
        .await
        .unwrap_err();
    assert_eq!(failure.error.code, "compose_cleanup_identity_ambiguous");
    assert!(fake.commands().is_empty());
}

#[allow(dead_code)]
fn _assert_paths_are_scoped(path: &Path) {
    assert!(path.is_absolute());
}
