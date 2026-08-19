use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use repobox_core::workspace::valid_environment_name;
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::Serialize;

const INVALID_ENVIRONMENT_KEY_SUGGESTION: &str =
    "Pass bare environment variable names such as DATABASE_URL; never KEY=value.";

/// A deterministic, secret-free Compose project assembled by the stack supervisor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedComposeSpec {
    pub project_name: String,
    pub services: Vec<GeneratedService>,
}

/// One generated Compose service and its workspace-member provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedService {
    pub name: String,
    pub member: String,
    pub image: Option<String>,
    pub build: Option<GeneratedBuild>,
    pub command: Option<Vec<String>>,
    pub ports: Vec<String>,
    pub environment_keys: Vec<String>,
    pub depends_on: Vec<String>,
    pub healthcheck: Option<GeneratedHealthcheck>,
}

/// A Compose healthcheck, which is what turns `up --wait` from "the container
/// is running" into "the service is ready".
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedHealthcheck {
    /// Compose's `test` argv. Its order is semantic, like `command`.
    pub test: Vec<String>,
    pub interval_seconds: Option<u32>,
    pub timeout_seconds: Option<u32>,
    pub retries: Option<u32>,
    pub start_period_seconds: Option<u32>,
}

/// A Compose build whose context is absolute because the generated file lives in XDG state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedBuild {
    pub context: PathBuf,
    pub dockerfile: Option<PathBuf>,
    pub args: Vec<String>,
}

#[derive(Serialize)]
struct SerializableProject {
    name: String,
    services: BTreeMap<String, SerializableService>,
}

#[derive(Serialize)]
struct SerializableService {
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<SerializableBuild>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ports: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    environment: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    healthcheck: Option<SerializableHealthcheck>,
}

#[derive(Serialize)]
struct SerializableHealthcheck {
    test: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interval: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_period: Option<String>,
}

#[derive(Serialize)]
struct SerializableBuild {
    context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    dockerfile: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    args: Vec<String>,
}

/// Generate deterministic Compose YAML without persisting environment values.
pub fn generate_project(spec: &GeneratedComposeSpec) -> Result<String> {
    if spec.services.is_empty() {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "compose_generate_empty",
            "generated Compose project must contain at least one service",
        )
        .with_suggestion("Select at least one container-backed local binding."));
    }

    if !valid_project_name(&spec.project_name) {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "compose_generate_invalid_project_name",
            "generated Compose project name is invalid",
        )
        .with_suggestion(
            "Use lowercase letters, digits, hyphens, or underscores, starting with a letter or digit.",
        ));
    }

    let mut services = BTreeMap::new();
    let mut sorted_services = spec.services.iter().collect::<Vec<_>>();
    sorted_services.sort_by(|left, right| left.name.cmp(&right.name));
    let service_names = sorted_services
        .iter()
        .map(|service| service.name.as_str())
        .collect::<BTreeSet<_>>();
    if service_names.len() != sorted_services.len() {
        return Err(topology_error(
            "compose_generate_duplicate_service",
            "generated Compose project contains duplicate service names",
            "Use a unique Compose service name for every generated workspace service.",
        ));
    }

    for generated in sorted_services {
        if !valid_service_name(&generated.name) {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "compose_generate_invalid_service_name",
                "generated Compose project contains an invalid service name",
            )
            .with_suggestion(
                "Use a non-empty service name containing only letters, digits, dots, underscores, or hyphens.",
            ));
        }
        let has_image = generated
            .image
            .as_deref()
            .is_some_and(|image| !image.trim().is_empty());
        if generated.image.is_some() && !has_image {
            return Err(topology_error(
                "compose_generate_invalid_image",
                format!(
                    "generated Compose service `{}` has an empty image reference",
                    generated.name
                ),
                "Provide a non-empty image reference or omit image and provide an absolute build context.",
            ));
        }
        if !has_image && generated.build.is_none() {
            return Err(topology_error(
                "compose_generate_missing_service_source",
                format!(
                    "generated Compose service `{}` has neither an image nor a build",
                    generated.name
                ),
                "Provide either an image or an absolute build context for every generated service.",
            ));
        }
        for dependency in &generated.depends_on {
            if dependency == &generated.name {
                return Err(topology_error(
                    "compose_generate_dependency_cycle",
                    format!(
                        "generated Compose service `{}` depends on itself",
                        generated.name
                    ),
                    "Remove cyclic service dependencies from the generated topology.",
                ));
            }
            if !service_names.contains(dependency.as_str()) {
                return Err(topology_error(
                    "compose_generate_unknown_dependency",
                    format!(
                        "generated Compose service `{}` depends on unknown service `{dependency}`",
                        generated.name
                    ),
                    "Retain depends_on entries only for services present in the generated project.",
                ));
            }
        }
        validate_keys(generated, "environment", &generated.environment_keys)?;
        if let Some(healthcheck) = &generated.healthcheck
            && (healthcheck.test.len() < 2
                || healthcheck.test.iter().any(|part| part.trim().is_empty()))
        {
            // Compose would reject this at parse time, which is the late,
            // hard-to-attribute failure a generated project exists to prevent.
            return Err(topology_error(
                "compose_generate_invalid_healthcheck",
                format!(
                    "generated Compose service `{}` has an incomplete healthcheck test",
                    generated.name
                ),
                "Give every generated healthcheck a CMD or CMD-SHELL form followed by a non-empty command.",
            ));
        }
        if let Some(build) = &generated.build {
            if !build.context.is_absolute() {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "compose_generate_relative_context",
                    format!(
                        "generated Compose service `{}` has a relative build context",
                        generated.name
                    ),
                )
                .with_suggestion("Resolve every member checkout to an absolute build context."));
            }
            validate_keys(generated, "build.args", &build.args)?;
        }

        let environment = sorted_values(&generated.environment_keys);
        let depends_on = sorted_values(&generated.depends_on);
        services.insert(
            generated.name.clone(),
            SerializableService {
                image: generated.image.clone(),
                build: generated.build.as_ref().map(serializable_build),
                // Command is argv, not a set. Its caller-provided order is semantic.
                command: generated.command.clone(),
                ports: sorted_values(&generated.ports),
                environment,
                depends_on,
                healthcheck: generated.healthcheck.as_ref().map(serializable_healthcheck),
            },
        );
    }

    reject_dependency_cycles(spec)?;

    serde_yaml_ng::to_string(&SerializableProject {
        name: spec.project_name.clone(),
        services,
    })
    .map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "compose_generate_failed",
            error.to_string(),
        )
        .with_suggestion("Verify the generated Compose specification and retry.")
    })
}

fn topology_error(
    code: &'static str,
    message: impl Into<String>,
    suggestion: &'static str,
) -> RepoboxError {
    RepoboxError::new(ErrorKind::Usage, code, message).with_suggestion(suggestion)
}

fn valid_project_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'0'..=b'9'))
        && bytes
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

fn valid_service_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn reject_dependency_cycles(spec: &GeneratedComposeSpec) -> Result<()> {
    fn visit<'a>(
        name: &'a str,
        services: &BTreeMap<&'a str, &'a GeneratedService>,
        visiting: &mut BTreeSet<&'a str>,
        visited: &mut BTreeSet<&'a str>,
    ) -> bool {
        if visited.contains(name) {
            return false;
        }
        if !visiting.insert(name) {
            return true;
        }
        let cyclic = services[name]
            .depends_on
            .iter()
            .any(|dependency| visit(dependency, services, visiting, visited));
        visiting.remove(name);
        visited.insert(name);
        cyclic
    }

    let services = spec
        .services
        .iter()
        .map(|service| (service.name.as_str(), service))
        .collect::<BTreeMap<_, _>>();
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    if services
        .keys()
        .any(|name| visit(name, &services, &mut visiting, &mut visited))
    {
        return Err(topology_error(
            "compose_generate_dependency_cycle",
            "generated Compose project contains a dependency cycle",
            "Remove cyclic service dependencies from the generated topology.",
        ));
    }
    Ok(())
}

fn validate_keys(service: &GeneratedService, list: &str, keys: &[String]) -> Result<()> {
    if keys.iter().all(|key| valid_environment_name(key)) {
        return Ok(());
    }
    Err(RepoboxError::new(
        ErrorKind::Usage,
        "compose_generate_invalid_environment_key",
        format!(
            "generated Compose service `{}` has an invalid bare name in {list}",
            service.name
        ),
    )
    .with_suggestion(INVALID_ENVIRONMENT_KEY_SUGGESTION))
}

fn sorted_values(values: &[String]) -> Vec<String> {
    let mut values = values.to_vec();
    values.sort();
    values
}

fn serializable_healthcheck(healthcheck: &GeneratedHealthcheck) -> SerializableHealthcheck {
    let seconds = |value: Option<u32>| value.map(|value| format!("{value}s"));
    SerializableHealthcheck {
        // Test is argv, not a set. Its caller-provided order is semantic.
        test: healthcheck.test.clone(),
        interval: seconds(healthcheck.interval_seconds),
        timeout: seconds(healthcheck.timeout_seconds),
        retries: healthcheck.retries,
        start_period: seconds(healthcheck.start_period_seconds),
    }
}

fn serializable_build(build: &GeneratedBuild) -> SerializableBuild {
    SerializableBuild {
        context: build.context.display().to_string(),
        dockerfile: build
            .dockerfile
            .as_ref()
            .map(|path| path.display().to_string()),
        args: sorted_values(&build.args),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use repobox_core::ErrorKind;

    use super::{
        GeneratedBuild, GeneratedComposeSpec, GeneratedHealthcheck, GeneratedService,
        generate_project,
    };

    fn fixture() -> GeneratedComposeSpec {
        GeneratedComposeSpec {
            project_name: "rbx-workspace".to_owned(),
            services: vec![
                GeneratedService {
                    name: "web".to_owned(),
                    member: "frontend".to_owned(),
                    image: None,
                    build: Some(GeneratedBuild {
                        context: PathBuf::from("/workspace/frontend"),
                        dockerfile: Some(PathBuf::from("Dockerfile")),
                        args: vec!["NEXT_PUBLIC_URL".to_owned(), "API_TOKEN".to_owned()],
                    }),
                    command: Some(vec!["bun".to_owned(), "run".to_owned(), "serve".to_owned()]),
                    ports: vec!["3517:3517".to_owned(), "3000:3000".to_owned()],
                    environment_keys: vec!["NODE_ENV".to_owned(), "API_URL".to_owned()],
                    depends_on: vec!["api".to_owned()],
                    healthcheck: None,
                },
                GeneratedService {
                    name: "api".to_owned(),
                    member: "backend".to_owned(),
                    image: Some("example/api@sha256:deadbeef".to_owned()),
                    build: None,
                    command: None,
                    ports: vec![],
                    environment_keys: vec!["DATABASE_URL".to_owned()],
                    depends_on: vec![],
                    healthcheck: Some(GeneratedHealthcheck {
                        test: vec!["CMD-SHELL".to_owned(), "pg_isready -U postgres".to_owned()],
                        interval_seconds: Some(2),
                        timeout_seconds: Some(3),
                        retries: Some(15),
                        start_period_seconds: None,
                    }),
                },
            ],
        }
    }

    #[test]
    fn two_member_project_matches_snapshot_and_preserves_command_order() {
        let yaml = generate_project(&fixture()).expect("generate Compose project");

        assert_eq!(
            yaml,
            "name: rbx-workspace\nservices:\n  api:\n    image: example/api@sha256:deadbeef\n    environment:\n    - DATABASE_URL\n    healthcheck:\n      test:\n      - CMD-SHELL\n      - pg_isready -U postgres\n      interval: 2s\n      timeout: 3s\n      retries: 15\n  web:\n    build:\n      context: /workspace/frontend\n      dockerfile: Dockerfile\n      args:\n      - API_TOKEN\n      - NEXT_PUBLIC_URL\n    command:\n    - bun\n    - run\n    - serve\n    ports:\n    - 3000:3000\n    - 3517:3517\n    environment:\n    - API_URL\n    - NODE_ENV\n    depends_on:\n    - api\n"
        );
        assert!(!yaml.contains(": null"));
        let document: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&yaml).expect("generated YAML must be structurally valid");
        assert!(document["services"]["api"].get("build").is_none());
        assert!(document["services"]["api"].get("depends_on").is_none());
        assert!(document["services"]["web"].get("image").is_none());
        // An undeclared healthcheck must stay absent rather than serialize as
        // an empty block Compose would then have to interpret.
        assert!(document["services"]["web"].get("healthcheck").is_none());
        assert!(
            document["services"]["api"]["healthcheck"]
                .get("start_period")
                .is_none()
        );
    }

    #[test]
    fn docker_compose_accepts_generated_yaml_when_available() {
        let available = Command::new("docker")
            .args(["compose", "version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !available {
            return;
        }

        let yaml = generate_project(&fixture()).expect("generate Compose project");
        let mut child = Command::new("docker")
            .args(["compose", "-f", "-", "config", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start docker compose validation");
        child
            .stdin
            .take()
            .expect("docker compose stdin")
            .write_all(yaml.as_bytes())
            .expect("write generated YAML");
        let output = child.wait_with_output().expect("wait for docker compose");
        assert!(
            output.status.success(),
            "docker compose rejected generated YAML: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn invalid_topology_is_rejected_before_serialization() {
        let mut dangling = fixture();
        dangling.services[0].depends_on.push("redis".to_owned());
        let error = generate_project(&dangling).expect_err("dangling dependency must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_unknown_dependency");

        let mut duplicate = fixture();
        duplicate.services.push(duplicate.services[0].clone());
        let error = generate_project(&duplicate).expect_err("duplicate service must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_duplicate_service");

        let mut self_dependent = fixture();
        self_dependent.services[0].depends_on = vec!["web".to_owned()];
        let error = generate_project(&self_dependent).expect_err("self dependency must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_dependency_cycle");

        let mut cycle = fixture();
        cycle.services[1].depends_on = vec!["web".to_owned()];
        let error = generate_project(&cycle).expect_err("dependency cycle must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_dependency_cycle");
    }

    #[test]
    fn compose_names_and_service_sources_are_validated() {
        let mut invalid_project = fixture();
        invalid_project.project_name = "Invalid Project".to_owned();
        let error = generate_project(&invalid_project).expect_err("invalid project must fail");
        assert_eq!(error.code, "compose_generate_invalid_project_name");

        let mut invalid_service = fixture();
        invalid_service.services[0].name = "web/service".to_owned();
        let error = generate_project(&invalid_service).expect_err("invalid service must fail");
        assert_eq!(error.code, "compose_generate_invalid_service_name");

        let mut missing_source = fixture();
        missing_source.services[1].image = None;
        let error = generate_project(&missing_source).expect_err("missing source must fail");
        assert_eq!(error.code, "compose_generate_missing_service_source");

        let mut empty_image = fixture();
        empty_image.services[1].image = Some("  ".to_owned());
        let error = generate_project(&empty_image).expect_err("empty image must fail");
        assert_eq!(error.code, "compose_generate_invalid_image");
    }

    #[test]
    fn relative_build_context_is_rejected() {
        let mut spec = fixture();
        spec.services[0].build.as_mut().expect("web build").context = PathBuf::from("frontend");

        let error = generate_project(&spec).expect_err("relative context must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_relative_context");
    }

    #[test]
    fn invalid_environment_and_build_arg_keys_are_rejected() {
        let invalid = [
            "DATABASE_URL=postgres://user:secret@example.test/db",
            "",
            "1TOKEN",
            "API TOKEN",
            "API-TOKEN",
            "TÖKEN",
        ];
        for field in ["environment", "build.args"] {
            for rejected in invalid {
                let mut spec = fixture();
                if field == "environment" {
                    spec.services[0].environment_keys = vec![rejected.to_owned()];
                } else {
                    spec.services[0].build.as_mut().expect("web build").args =
                        vec![rejected.to_owned()];
                }

                let error = generate_project(&spec).expect_err("invalid key must fail");
                assert_eq!(error.kind, ErrorKind::Usage);
                assert_eq!(error.code, "compose_generate_invalid_environment_key");
                assert_eq!(
                    error.suggestion.as_deref(),
                    Some(
                        "Pass bare environment variable names such as DATABASE_URL; never KEY=value."
                    )
                );
                if !rejected.is_empty() {
                    assert!(!error.message.contains(rejected));
                    assert!(
                        !error
                            .suggestion
                            .as_deref()
                            .unwrap_or_default()
                            .contains(rejected)
                    );
                }
            }
        }
    }

    #[test]
    fn generated_file_contains_no_values() {
        let yaml = generate_project(&fixture()).expect("generate Compose project");
        for secret in [
            "postgres://user:secret@example.test/db",
            "super-secret-token",
        ] {
            assert!(!yaml.contains(secret));
        }
        for line in yaml.lines() {
            if line.trim_start().starts_with("- ") {
                assert!(!line.contains('='));
            }
        }
    }

    #[test]
    fn output_is_deterministic() {
        let spec = fixture();
        assert_eq!(
            generate_project(&spec).expect("first generation"),
            generate_project(&spec).expect("second generation")
        );
    }

    #[test]
    fn empty_project_is_rejected() {
        let error = generate_project(&GeneratedComposeSpec {
            project_name: "empty".to_owned(),
            services: vec![],
        })
        .expect_err("empty project must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_generate_empty");
    }
}
