use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeServiceStatus, RuntimeStatus};
use repobox_core::{ErrorKind, RepoboxError, Result};
use repobox_process::{RuntimeChildControl, RuntimeLogDriver, RuntimeLogOptions, RuntimeLogStream};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::detect::{detect_configuration, detect_repository, resolve_project};
use crate::model::ComposeProject;

#[derive(Clone, Copy)]
enum ComposeStdio {
    Inherit,
    Null,
    Capture,
}

enum ComposeExecution {
    Status(ExitStatus),
    Output(Output),
}

#[derive(Clone, Copy)]
enum UnresolvedInterpolation {
    Reject,
    PreserveForLifecycle,
}

#[derive(Clone, Debug)]
pub struct ComposeRuntime {
    repository: PathBuf,
    files: Vec<PathBuf>,
    profiles: Vec<String>,
    project_name: String,
    remote_services: BTreeSet<String>,
    environment_by_service: BTreeMap<String, BTreeMap<String, String>>,
    global_environment: BTreeMap<String, String>,
    active_log_streams: Arc<Mutex<BTreeSet<RuntimeLogOptions>>>,
}

struct LogStreamReservation {
    active: Arc<Mutex<BTreeSet<RuntimeLogOptions>>>,
    options: Option<RuntimeLogOptions>,
}

impl Drop for LogStreamReservation {
    fn drop(&mut self) {
        let Some(options) = self.options.take() else {
            return;
        };
        if let Ok(mut active) = self.active.lock() {
            active.remove(&options);
        }
    }
}

impl ComposeRuntime {
    pub fn new(
        repository: impl Into<PathBuf>,
        files: Vec<PathBuf>,
        profiles: Vec<String>,
        project_name: impl Into<String>,
        remote_services: BTreeSet<String>,
        environment_by_service: BTreeMap<String, BTreeMap<String, String>>,
        global_environment: BTreeMap<String, String>,
    ) -> Self {
        Self {
            repository: repository.into(),
            files,
            profiles,
            project_name: project_name.into(),
            remote_services,
            environment_by_service,
            global_environment,
            active_log_streams: Arc::new(Mutex::new(BTreeSet::new())),
        }
    }

    async fn transformed_yaml(
        &self,
        global_environment: &BTreeMap<String, String>,
        unresolved_interpolation: UnresolvedInterpolation,
    ) -> Result<String> {
        let absolute_files: Vec<_> = self
            .files
            .iter()
            .map(|path| {
                if path.is_absolute() {
                    path.clone()
                } else {
                    self.repository.join(path)
                }
            })
            .collect();
        let mut interpolation_environment = self.global_environment.clone();
        interpolation_environment.extend(global_environment.clone());
        let project = transform_project(
            resolve_project(
                &self.repository,
                &absolute_files,
                &self.profiles,
                &interpolation_environment,
            )
            .await?,
            &self.remote_services,
            &self.environment_by_service,
            &interpolation_environment,
        )?;
        let yaml = serde_yaml_ng::to_string(&project).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_transform_failed",
                error.to_string(),
            )
        })?;
        Ok(finalize_transformed_yaml(yaml, unresolved_interpolation))
    }

    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    async fn spawn_log_child(
        &self,
        service: Option<&str>,
        follow: bool,
        tail: usize,
    ) -> Result<tokio::process::Child> {
        let yaml = self
            .transformed_yaml(
                &BTreeMap::new(),
                UnresolvedInterpolation::PreserveForLifecycle,
            )
            .await?;
        let mut command = Command::new("docker");
        command.current_dir(&self.repository).arg("compose");
        self.add_profiles(&mut command);
        command
            .args(["-p", &self.project_name, "-f", "-", "logs", "--no-color"])
            .arg(format!("--tail={tail}"));
        if follow {
            command.arg("--follow");
        }
        if let Some(service) = service {
            command.arg(service);
        }
        command
            .envs(&self.global_environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_failed",
                format!("could not start Docker Compose logs: {error}"),
            )
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin is available");
        stdin.write_all(yaml.as_bytes()).await.map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_failed",
                format!("could not send the transformed project to Docker Compose logs: {error}"),
            )
        })?;
        drop(stdin);
        Ok(child)
    }

    fn reserve_log_stream(&self, options: &RuntimeLogOptions) -> Result<LogStreamReservation> {
        let mut active = self.active_log_streams.lock().map_err(|_| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_state_unavailable",
                "Docker Compose log-stream state is unavailable",
            )
            .with_suggestion("Retry the log request after the current Repobox process exits.")
        })?;
        if !active.insert(options.clone()) {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_already_active",
                "an identical Docker Compose log stream is already active",
            )
            .with_suggestion(
                "Wait for or cancel the active log stream before requesting the same service, follow, and tail options again.",
            ));
        }
        Ok(LogStreamReservation {
            active: Arc::clone(&self.active_log_streams),
            options: Some(options.clone()),
        })
    }

    async fn compose_with_stdin(
        &self,
        args: &[&str],
        environment: &BTreeMap<String, String>,
        stdio_policy: ComposeStdio,
        error_code: &'static str,
        unresolved_interpolation: UnresolvedInterpolation,
    ) -> Result<ComposeExecution> {
        let yaml = self
            .transformed_yaml(environment, unresolved_interpolation)
            .await?;
        let mut command = Command::new("docker");
        command.current_dir(&self.repository).arg("compose");
        self.add_profiles(&mut command);
        command
            .args(["-p", &self.project_name, "-f", "-"])
            .args(args)
            .envs(&self.global_environment)
            .envs(environment)
            .stdin(Stdio::piped());
        match stdio_policy {
            ComposeStdio::Inherit => {
                command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
            }
            ComposeStdio::Null => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
            ComposeStdio::Capture => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
        }
        let mut child = command.spawn().map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                error_code,
                format!("could not start Docker Compose: {error}"),
            )
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin is available");
        stdin.write_all(yaml.as_bytes()).await.map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                error_code,
                format!("could not send the transformed project to Docker Compose: {error}"),
            )
        })?;
        drop(stdin);
        match stdio_policy {
            ComposeStdio::Capture => child
                .wait_with_output()
                .await
                .map(ComposeExecution::Output)
                .map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        error_code,
                        format!("could not wait for Docker Compose: {error}"),
                    )
                }),
            ComposeStdio::Inherit | ComposeStdio::Null => child
                .wait()
                .await
                .map(ComposeExecution::Status)
                .map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        error_code,
                        format!("could not wait for Docker Compose: {error}"),
                    )
                }),
        }
    }

    pub async fn start_quiet(&self, environment: &BTreeMap<String, String>) -> Result<()> {
        self.start_internal(environment, true, true).await
    }

    pub async fn stop_quiet(&self) -> Result<()> {
        self.stop_internal(true).await
    }

    pub async fn restart_quiet(&self, service: Option<&str>) -> Result<()> {
        self.restart_internal(service, true).await
    }

    async fn start_internal(
        &self,
        environment: &BTreeMap<String, String>,
        detach: bool,
        quiet: bool,
    ) -> Result<()> {
        let args = if detach {
            vec!["up", "--detach", "--remove-orphans"]
        } else {
            vec!["up", "--remove-orphans"]
        };
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &args,
                environment,
                stdio,
                "compose_start_failed",
                UnresolvedInterpolation::Reject,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_runtime_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    async fn stop_internal(&self, quiet: bool) -> Result<()> {
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &["stop"],
                &BTreeMap::new(),
                stdio,
                "compose_stop_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_stop_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    async fn restart_internal(&self, service: Option<&str>, quiet: bool) -> Result<()> {
        let mut args = vec!["restart"];
        if let Some(service) = service {
            args.push(service);
        }
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &args,
                &BTreeMap::new(),
                stdio,
                "compose_restart_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_restart_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    fn add_profiles(&self, command: &mut Command) {
        for profile in &self.profiles {
            command.arg("--profile").arg(profile);
        }
    }
}

fn finalize_transformed_yaml(
    yaml: String,
    unresolved_interpolation: UnresolvedInterpolation,
) -> String {
    if matches!(
        unresolved_interpolation,
        UnresolvedInterpolation::PreserveForLifecycle
    ) {
        escape_compose_interpolation(&yaml)
    } else {
        yaml
    }
}

fn escape_compose_interpolation(yaml: &str) -> String {
    // `docker compose config` escapes resolved literal dollars as `$$`, while the
    // `--no-interpolate` fallback leaves unresolved expressions as a single `$`.
    // The transformed model is parsed by Compose once more, so escape only those
    // unresolved single dollars and preserve already escaped pairs byte-for-byte.
    let mut escaped = String::with_capacity(yaml.len());
    let mut characters = yaml.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '$' {
            escaped.push(character);
            continue;
        }
        escaped.push('$');
        if characters.peek() == Some(&'$') {
            escaped.push(characters.next().expect("peeked dollar is available"));
        } else {
            escaped.push('$');
        }
    }
    escaped
}

fn transform_project(
    mut project: ComposeProject,
    remote_services: &BTreeSet<String>,
    environment_by_service: &BTreeMap<String, BTreeMap<String, String>>,
    global_environment: &BTreeMap<String, String>,
) -> Result<ComposeProject> {
    for remote in remote_services {
        project.services.remove(remote);
    }
    for (name, service) in &mut project.services {
        service.remove_dependencies(remote_services);
        if let Some(environment) = environment_by_service.get(name) {
            for (key, source_key) in environment {
                if let Some(value) = global_environment.get(source_key) {
                    service.environment.insert(key.clone(), value.clone());
                }
            }
        }
    }

    let mut offenders = Vec::new();
    for (service_name, service) in &project.services {
        for field in ["links", "network_mode", "volumes_from"] {
            let Some(value) = service.extra.get(field) else {
                continue;
            };
            for (reference, target) in compose_service_references(field, value) {
                if remote_services.contains(target) {
                    offenders.push((service_name.as_str(), field, reference));
                }
            }
        }
    }
    offenders.sort_unstable();
    if !offenders.is_empty() {
        let details = offenders
            .iter()
            .map(|(service, field, reference)| format!("{service}.{field}={reference:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "compose_pinned_service_reference_unsupported",
            format!("Compose services reference removed services: {details}"),
        )
        .with_suggestion(
            "remove each links/network_mode/volumes_from reference or stop pinning its target service",
        ));
    }

    Ok(project)
}

fn compose_service_references<'a>(
    field: &str,
    value: &'a serde_json::Value,
) -> Vec<(&'a str, &'a str)> {
    match field {
        "links" => string_list(value)
            .filter_map(|reference| {
                let target = reference
                    .split_once(':')
                    .map_or(reference, |(name, _)| name);
                (!target.is_empty()).then_some((reference, target))
            })
            .collect(),
        "network_mode" => value
            .as_str()
            .and_then(|reference| {
                reference
                    .strip_prefix("service:")
                    .filter(|target| !target.is_empty())
                    .map(|target| (reference, target))
            })
            .into_iter()
            .collect(),
        "volumes_from" => string_list(value)
            .filter_map(|reference| {
                if reference.starts_with("container:") {
                    return None;
                }
                let target = reference
                    .split_once(':')
                    .map_or(reference, |(name, _)| name);
                (!target.is_empty()).then_some((reference, target))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn string_list(value: &serde_json::Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
}

#[async_trait]
impl RuntimeDriver for ComposeRuntime {
    fn name(&self) -> &'static str {
        "compose"
    }

    fn instance(&self) -> &str {
        &self.project_name
    }

    async fn detect(&self, repository: &Path) -> Result<RuntimeDetection> {
        if self.files.is_empty() {
            detect_repository(repository).await
        } else {
            detect_configuration(
                repository,
                &self.files,
                &self.profiles,
                &self.global_environment,
            )
            .await
        }
    }

    async fn status(&self) -> Result<RuntimeStatus> {
        let ComposeExecution::Output(output) = self
            .compose_with_stdin(
                &["ps", "--format", "json", "--all"],
                &BTreeMap::new(),
                ComposeStdio::Capture,
                "compose_runtime_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
            )
            .await?
        else {
            unreachable!("capturing Compose execution returns output")
        };
        if !output.status.success() {
            return Ok(RuntimeStatus {
                running: false,
                services: vec![],
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut services = vec![];
        let values = parse_status_values(&stdout)?;
        for value in values {
            services.push(RuntimeServiceStatus {
                name: value
                    .get("Service")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                state: value
                    .get("State")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                health: value
                    .get("Health")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                instance: Some(self.project_name.clone()),
            });
        }
        Ok(RuntimeStatus {
            running: services.iter().any(|service| service.state == "running"),
            services,
        })
    }

    async fn start(&self, environment: &BTreeMap<String, String>, detach: bool) -> Result<()> {
        self.start_internal(environment, detach, false).await
    }

    async fn stop(&self) -> Result<()> {
        self.stop_internal(false).await
    }

    async fn restart(&self, service: Option<&str>) -> Result<()> {
        self.restart_internal(service, false).await
    }
}

#[async_trait]
impl RuntimeLogDriver for ComposeRuntime {
    async fn take_log_stream(&self, options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
        let reservation = self.reserve_log_stream(options)?;
        let child = self
            .spawn_log_child(options.service.as_deref(), options.follow, options.tail)
            .await?;
        let stream = RuntimeLogStream::new(
            child,
            RuntimeChildControl::Immediate,
            true,
            "docker",
            "compose_logs_failed",
            "Docker Compose logs",
        )
        .await?;
        Ok(stream.with_release_on_drop(move || drop(reservation)))
    }
}

fn parse_status_values(stdout: &str) -> Result<Vec<serde_json::Value>> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(values)) => Ok(values),
        Ok(value @ serde_json::Value::Object(_)) => Ok(vec![value]),
        Ok(_) => Ok(vec![]),
        Err(_) => trimmed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        "compose_status_invalid",
                        format!("invalid Docker Compose status JSON: {error}"),
                    )
                })
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ComposeEnvironment, ComposeService};

    #[test]
    fn compose_log_stream_policy_rejects_only_concurrent_identical_requests() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let options = RuntimeLogOptions {
            service: Some("api".to_owned()),
            follow: true,
            tail: 200,
        };

        let release = runtime.reserve_log_stream(&options).unwrap();
        let Err(error) = runtime.reserve_log_stream(&options) else {
            panic!("identical concurrent stream must be rejected");
        };
        assert_eq!(error.code, "compose_logs_already_active");
        assert!(error.suggestion.is_some());

        let distinct = RuntimeLogOptions {
            service: Some("worker".to_owned()),
            ..options.clone()
        };
        let release_distinct = runtime.reserve_log_stream(&distinct).unwrap();
        drop(release_distinct);
        drop(release);
        assert!(runtime.reserve_log_stream(&options).is_ok());
    }

    #[tokio::test]
    async fn cancelled_log_spawn_releases_reservation_for_retry() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let options = RuntimeLogOptions {
            service: Some("api".to_owned()),
            follow: true,
            tail: 200,
        };
        let task_runtime = runtime.clone();
        let task_options = options.clone();
        let (reserved, reserved_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _reservation = task_runtime.reserve_log_stream(&task_options).unwrap();
            reserved.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        reserved_rx.await.unwrap();
        let Err(error) = runtime.reserve_log_stream(&options) else {
            panic!("the pending request must hold its reservation");
        };
        assert_eq!(error.code, "compose_logs_already_active");

        task.abort();
        let error = task.await.unwrap_err();
        assert!(error.is_cancelled());
        assert!(runtime.reserve_log_stream(&options).is_ok());
    }

    #[test]
    fn compose_runtime_uses_project_name_as_instance_identity() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert_eq!(runtime.instance(), "rbx-test");
    }

    #[test]
    fn transformation_removes_remote_db_and_injects_process_environment() {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("db".to_owned(), ComposeService::default());
        project.services.insert(
            "app".to_owned(),
            ComposeService {
                depends_on: serde_json::json!({"db": {"condition": "service_healthy"}}),
                ..ComposeService::default()
            },
        );
        let remote = ["db".to_owned()].into_iter().collect();
        let mappings = [(
            "app".to_owned(),
            [("DATABASE_URL".to_owned(), "DATABASE_URL".to_owned())]
                .into_iter()
                .collect(),
        )]
        .into_iter()
        .collect();
        let secrets = [(
            "DATABASE_URL".to_owned(),
            "postgresql://user:secret@example.test/app".to_owned(),
        )]
        .into_iter()
        .collect();
        let transformed = transform_project(project, &remote, &mappings, &secrets).unwrap();
        assert!(!transformed.services.contains_key("db"));
        let app = &transformed.services["app"];
        assert!(app.dependencies().is_empty());
        assert_eq!(
            app.environment.as_map()["DATABASE_URL"],
            "postgresql://user:secret@example.test/app"
        );
        assert!(matches!(app.environment, ComposeEnvironment::Map(_)));
    }

    fn project_with_reference(field: &str, reference: serde_json::Value) -> ComposeProject {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("db".to_owned(), ComposeService::default());
        let mut app = ComposeService::default();
        app.extra.insert(field.to_owned(), reference);
        project.services.insert("app".to_owned(), app);
        project
    }

    fn assert_removed_service_reference_error(error: RepoboxError) {
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_pinned_service_reference_unsupported");
        assert!(error.suggestion.is_some());
    }

    #[test]
    fn links_to_a_removed_service_are_rejected() {
        let project = project_with_reference("links", serde_json::json!(["db:database"]));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("links to a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn network_mode_service_reference_to_a_removed_service_is_rejected() {
        let project = project_with_reference("network_mode", serde_json::json!("service:db"));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("network_mode to a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn volumes_from_a_removed_service_is_rejected() {
        let project = project_with_reference("volumes_from", serde_json::json!(["db:ro"]));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("volumes_from a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn references_to_surviving_services_are_preserved() {
        let links = serde_json::json!(["worker:jobs"]);
        let network_mode = serde_json::json!("service:worker");
        let volumes_from = serde_json::json!(["worker:ro", "container:db"]);
        let mut project = project_with_reference("links", links.clone());
        let app = project.services.get_mut("app").unwrap();
        app.extra
            .insert("network_mode".to_owned(), network_mode.clone());
        app.extra
            .insert("volumes_from".to_owned(), volumes_from.clone());
        project
            .services
            .insert("worker".to_owned(), ComposeService::default());
        let remote = ["db".to_owned()].into_iter().collect();

        let transformed =
            transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new()).unwrap();
        let extra = &transformed.services["app"].extra;

        assert_eq!(extra["links"], links);
        assert_eq!(extra["network_mode"], network_mode);
        assert_eq!(extra["volumes_from"], volumes_from);
    }

    #[test]
    fn removed_service_reference_error_names_every_offender_deterministically() {
        let mut project = project_with_reference("links", serde_json::json!(["db:database"]));
        project
            .services
            .insert("cache".to_owned(), ComposeService::default());
        let app = project.services.get_mut("app").unwrap();
        app.extra.insert(
            "network_mode".to_owned(),
            serde_json::json!("service:cache"),
        );
        let mut worker = ComposeService::default();
        worker
            .extra
            .insert("volumes_from".to_owned(), serde_json::json!(["db:ro"]));
        project.services.insert("worker".to_owned(), worker);
        let remote = ["cache".to_owned(), "db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("every reference to a removed service must be rejected");

        assert_eq!(
            error.message,
            "Compose services reference removed services: app.links=\"db:database\", app.network_mode=\"service:cache\", worker.volumes_from=\"db:ro\""
        );
    }

    #[test]
    fn status_parser_accepts_array_and_json_lines() {
        let array = r#"[{"Service":"web","State":"running"}]"#;
        let lines = "{\"Service\":\"web\",\"State\":\"running\"}\n{\"Service\":\"worker\",\"State\":\"exited\"}\n";
        assert_eq!(parse_status_values(array).unwrap().len(), 1);
        assert_eq!(parse_status_values(lines).unwrap().len(), 2);
    }

    #[test]
    fn transformed_yaml_cannot_be_interpolated_a_second_time() {
        let yaml =
            "required: ${MISSING:?required}\nliteral: $$HOME\nshorthand: $MISSING\n".to_owned();
        assert_eq!(
            finalize_transformed_yaml(yaml.clone(), UnresolvedInterpolation::PreserveForLifecycle),
            "required: $${MISSING:?required}\nliteral: $$HOME\nshorthand: $$MISSING\n"
        );
        assert_eq!(
            finalize_transformed_yaml(yaml.clone(), UnresolvedInterpolation::Reject),
            yaml
        );
    }
}
