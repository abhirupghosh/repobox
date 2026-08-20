//! `--wait` is what turns a container that dies during boot from a successful
//! `up` into a failed one — and it is opt-in, because it also fails a project
//! whose author included a service that legitimately runs to completion.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use repobox_core::runtime::RuntimeDriver;
use repobox_runtime_compose::ComposeRuntime;

const FAKE_DOCKER: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FAKE_DOCKER_STATE/commands"
case " $* " in
  *" config --format json "*)
    printf '%s\n' '{"name":"rbx-test","services":{"db":{"image":"postgres:18"}}}'
    ;;
  *)
    cat >/dev/null
    ;;
esac
exit 0
"#;

struct FakeDocker {
    _temporary: tempfile::TempDir,
    state: PathBuf,
    binaries: PathBuf,
    executable: PathBuf,
}

impl FakeDocker {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        let binaries = temporary.path().join("bin");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&binaries).unwrap();
        let executable = binaries.join("docker");
        fs::write(&executable, FAKE_DOCKER).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            _temporary: temporary,
            state,
            binaries,
            executable,
        }
    }

    /// The environment every Docker invocation is given.
    ///
    /// `with_docker_program` only redirects the calls the driver makes itself.
    /// Resolving the Compose project shells out to a bare `docker`, so the shim
    /// also has to be the first `docker` on the path — otherwise the test needs
    /// a real Docker installed and is not hermetic. Built with `join_paths` so
    /// the separator is the platform's, not this file's assumption about it.
    fn command_environment(&self) -> BTreeMap<String, String> {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let mut search = vec![self.binaries.clone()];
        search.extend(std::env::split_paths(&inherited));
        let path = std::env::join_paths(search).expect("shim directory is a valid PATH entry");
        BTreeMap::from([
            (
                "FAKE_DOCKER_STATE".to_owned(),
                self.state.display().to_string(),
            ),
            ("PATH".to_owned(), path.to_string_lossy().into_owned()),
        ])
    }

    fn runtime(&self) -> ComposeRuntime {
        fs::write(self.state.join("compose.yml"), "services: {}\n").unwrap();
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

    /// The single `up` invocation, which is the argv under test.
    fn up_invocation(&self) -> String {
        let commands = fs::read_to_string(self.state.join("commands")).unwrap_or_default();
        let mut ups = commands
            .lines()
            .filter(|line| line.contains(" up"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(
            ups.len(),
            1,
            "expected exactly one up invocation: {commands}"
        );
        ups.pop().expect("up invocation")
    }
}

#[tokio::test]
async fn a_default_runtime_starts_without_wait_so_a_one_shot_service_still_succeeds() {
    let fake = FakeDocker::new();
    fake.runtime()
        .start(&BTreeMap::new(), true)
        .await
        .expect("default detached start");

    let invocation = fake.up_invocation();
    assert!(invocation.contains("up --detach"), "{invocation}");
    // `--wait` fails a project containing a migration or seed container that
    // exits 0, so a Compose file Repobox did not write must not inherit it.
    assert!(!invocation.contains("--wait"), "{invocation}");
}

#[tokio::test]
async fn an_opted_in_runtime_waits_with_a_bounded_timeout() {
    let fake = FakeDocker::new();
    fake.runtime()
        .with_start_wait_timeout(Duration::from_secs(90))
        .start(&BTreeMap::new(), true)
        .await
        .expect("waiting detached start");

    let invocation = fake.up_invocation();
    assert!(invocation.contains("--wait"), "{invocation}");
    // Compose's own default is to wait forever, which would turn a healthcheck
    // that never passes into a hung `stack up`.
    assert!(invocation.contains("--wait-timeout 90"), "{invocation}");
}

#[tokio::test]
async fn an_attached_start_never_waits_because_compose_refuses_the_combination() {
    let fake = FakeDocker::new();
    fake.runtime()
        .with_start_wait_timeout(Duration::from_secs(90))
        .start(&BTreeMap::new(), false)
        .await
        .expect("attached start");

    let invocation = fake.up_invocation();
    assert!(!invocation.contains("--detach"), "{invocation}");
    assert!(!invocation.contains("--wait"), "{invocation}");
}
