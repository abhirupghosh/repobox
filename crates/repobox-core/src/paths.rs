use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{ErrorKind, RepoboxError, Result};

const MAX_STATE_COMPONENT_LEN: usize = 255;
const STATE_DISCRIMINATOR_SUFFIX_LEN: usize = 1 + 32;

#[derive(Clone, Debug)]
pub struct RepoboxPaths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl RepoboxPaths {
    pub fn discover() -> Result<Self> {
        let dirs = ProjectDirs::from("dev", "abhirupghosh", "repobox").ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "home_directory_unavailable",
                "could not determine platform configuration directories",
            )
        })?;
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            state_dir: dirs
                .state_dir()
                .unwrap_or_else(|| dirs.data_local_dir())
                .to_path_buf(),
            cache_dir: dirs.cache_dir().to_path_buf(),
        })
    }

    pub fn project_state(&self, project_id: Uuid) -> PathBuf {
        self.state_dir.join("projects").join(project_id.to_string())
    }

    /// Durable state for one workspace environment.
    ///
    /// Environment names may contain Git-style separators such as `/`; turn
    /// those into a single path component so no generated artifact can escape
    /// the workspace's state directory.
    pub fn workspace_state(&self, workspace_id: Uuid, environment: &str) -> PathBuf {
        self.state_dir
            .join("workspaces")
            .join(workspace_id.to_string())
            .join(environment_state_component(workspace_id, environment))
    }

    pub fn jobs(&self, project_id: Uuid) -> PathBuf {
        self.project_state(project_id).join("jobs.jsonl")
    }

    pub fn state(&self, project_id: Uuid) -> PathBuf {
        self.project_state(project_id).join("state.json")
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.config_dir.join("credentials.json")
    }

    pub fn user_config(&self) -> PathBuf {
        self.config_dir.join("config.yml")
    }

    pub fn ensure_parent(path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

fn environment_state_component(workspace_id: Uuid, environment: &str) -> String {
    // Match the identity module's stable discriminator input so lossy slugs
    // cannot make distinct environments share durable state.
    let digest = Sha256::digest(format!("{workspace_id}:{environment}").as_bytes());
    let discriminator = hex::encode(&digest[..16]);
    let mut slug = slugify_environment(environment);
    // Unix filesystems commonly cap one component at 255 bytes. The slug is
    // ASCII-only, so character truncation is also byte-safe.
    slug.truncate(MAX_STATE_COMPONENT_LEN - STATE_DISCRIMINATOR_SUFFIX_LEN);
    format!("{slug}-{discriminator}")
}

fn slugify_environment(value: &str) -> String {
    let mut output = String::new();
    let mut previous_dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            output.push(character);
            previous_dash = false;
        } else if !previous_dash && !output.is_empty() {
            output.push('-');
            previous_dash = true;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    if output.is_empty() {
        "env".to_owned()
    } else {
        output
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn workspace_state_stays_under_state_directory() {
        let directory = tempdir().expect("state tempdir");
        let paths = RepoboxPaths {
            config_dir: directory.path().join("config"),
            state_dir: directory.path().join("state"),
            cache_dir: directory.path().join("cache"),
        };
        let workspace_id =
            Uuid::parse_str("0a6d2cb9-23ea-4b7f-a74f-70855a32e680").expect("workspace UUID");

        let state = paths.workspace_state(workspace_id, "feature/Config Rewrite");

        assert!(state.starts_with(&paths.state_dir));
        assert_eq!(
            state,
            paths
                .state_dir
                .join("workspaces")
                .join(workspace_id.to_string())
                .join(environment_state_component(
                    workspace_id,
                    "feature/Config Rewrite"
                ))
        );
        assert_eq!(
            state
                .strip_prefix(&paths.state_dir)
                .expect("state path prefix")
                .components()
                .count(),
            3
        );
    }

    #[test]
    fn workspace_state_disambiguates_lossy_slugs_and_case() {
        let directory = tempdir().expect("state tempdir");
        let paths = RepoboxPaths {
            config_dir: directory.path().join("config"),
            state_dir: directory.path().join("state"),
            cache_dir: directory.path().join("cache"),
        };
        let workspace_id = Uuid::new_v4();

        assert_ne!(
            paths.workspace_state(workspace_id, "a/b"),
            paths.workspace_state(workspace_id, "a-b")
        );
        assert_ne!(
            paths.workspace_state(workspace_id, "Feature/API"),
            paths.workspace_state(workspace_id, "feature/api")
        );

        let reviewed_workspace_id =
            Uuid::parse_str("0a6d2cb9-23ea-4b7f-a74f-70855a32e680").unwrap();
        assert_ne!(
            paths.workspace_state(reviewed_workspace_id, "a.a.a+a@a+a+a@a_a"),
            paths.workspace_state(reviewed_workspace_id, "a.a_a/a.a/a_a-a.a")
        );
    }

    #[test]
    fn workspace_state_bounds_maximum_length_environment_component() {
        let directory = tempdir().expect("state tempdir");
        let paths = RepoboxPaths {
            config_dir: directory.path().join("config"),
            state_dir: directory.path().join("state"),
            cache_dir: directory.path().join("cache"),
        };
        let workspace_id = Uuid::new_v4();
        let environment = "a".repeat(256);

        let state = paths.workspace_state(workspace_id, &environment);
        let component = state.file_name().expect("environment component");

        assert!(component.len() <= 255);
        assert_eq!(component.len(), 255);
    }
}
