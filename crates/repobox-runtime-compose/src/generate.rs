use std::collections::BTreeMap;
use std::path::PathBuf;

use repobox_core::{ErrorKind, RepoboxError, Result};
use serde_json::{Map, Value};

use crate::model::{ComposeEnvironment, ComposeProject, ComposeService};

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
}

/// A Compose build whose context is absolute because the generated file lives in XDG state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedBuild {
    pub context: PathBuf,
    pub dockerfile: Option<PathBuf>,
    pub args: Vec<String>,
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

    let mut services = BTreeMap::new();
    let mut sorted_services = spec.services.iter().collect::<Vec<_>>();
    sorted_services.sort_by(|left, right| left.name.cmp(&right.name));

    for generated in sorted_services {
        validate_keys(generated, "environment", &generated.environment_keys)?;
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
        let mut extra = BTreeMap::new();
        if let Some(build) = &generated.build {
            extra.insert("build".to_owned(), build_value(build));
        }
        if let Some(command) = &generated.command {
            // Command is argv, not a set. Its caller-provided order is semantic.
            extra.insert("command".to_owned(), string_array(command));
        }
        if !generated.ports.is_empty() {
            extra.insert(
                "ports".to_owned(),
                string_array(&sorted_values(&generated.ports)),
            );
        }

        services.insert(
            generated.name.clone(),
            ComposeService {
                image: generated.image.clone(),
                environment: if environment.is_empty() {
                    ComposeEnvironment::Empty
                } else {
                    ComposeEnvironment::List(environment)
                },
                depends_on: if depends_on.is_empty() {
                    Value::Null
                } else {
                    string_array(&depends_on)
                },
                extra,
            },
        );
    }

    serde_yaml_ng::to_string(&ComposeProject {
        name: Some(spec.project_name.clone()),
        services,
        extra: BTreeMap::new(),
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

fn validate_keys(service: &GeneratedService, list: &str, keys: &[String]) -> Result<()> {
    if keys.iter().all(|key| valid_environment_key(key)) {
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

fn valid_environment_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn sorted_values(values: &[String]) -> Vec<String> {
    let mut values = values.to_vec();
    values.sort();
    values
}

fn string_array(values: &[String]) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

fn build_value(build: &GeneratedBuild) -> Value {
    let mut value = Map::new();
    value.insert(
        "context".to_owned(),
        Value::String(build.context.display().to_string()),
    );
    if let Some(dockerfile) = &build.dockerfile {
        value.insert(
            "dockerfile".to_owned(),
            Value::String(dockerfile.display().to_string()),
        );
    }
    if !build.args.is_empty() {
        value.insert("args".to_owned(), string_array(&sorted_values(&build.args)));
    }
    Value::Object(value)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use repobox_core::ErrorKind;

    use super::{GeneratedBuild, GeneratedComposeSpec, GeneratedService, generate_project};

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
                    depends_on: vec!["redis".to_owned(), "api".to_owned()],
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
                },
            ],
        }
    }

    #[test]
    fn two_member_project_matches_snapshot_and_preserves_command_order() {
        let yaml = generate_project(&fixture()).expect("generate Compose project");

        assert_eq!(
            yaml,
            "name: rbx-workspace\nservices:\n  api:\n    image: example/api@sha256:deadbeef\n    environment:\n    - DATABASE_URL\n    depends_on: null\n  web:\n    image: null\n    environment:\n    - API_URL\n    - NODE_ENV\n    depends_on:\n    - api\n    - redis\n    build:\n      args:\n      - API_TOKEN\n      - NEXT_PUBLIC_URL\n      context: /workspace/frontend\n      dockerfile: Dockerfile\n    command:\n    - bun\n    - run\n    - serve\n    ports:\n    - 3000:3000\n    - 3517:3517\n"
        );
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
