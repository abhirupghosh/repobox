use std::path::{Path, PathBuf};

use repobox_core::{ErrorKind, RepoboxError, Result};
use tokio::process::Command;

pub async fn repository_root(start: &Path) -> Result<PathBuf> {
    let output = git(start, &["rev-parse", "--show-toplevel"]).await?;
    Ok(PathBuf::from(output))
}

pub async fn current_environment(repository: &Path) -> Result<String> {
    let branch = git(repository, &["branch", "--show-current"]).await?;
    if !branch.is_empty() {
        return Ok(branch);
    }
    let commit = git(repository, &["rev-parse", "--short=12", "HEAD"]).await?;
    Ok(format!("detached-{commit}"))
}

pub async fn merged_branches(repository: &Path, base: &str, fetch: bool) -> Result<Vec<String>> {
    if fetch {
        let status = Command::new("git")
            .current_dir(repository)
            .args(["fetch", "--prune"])
            .status()
            .await?;
        if !status.success() {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "git_fetch_failed",
                format!("git fetch --prune exited with {status}"),
            ));
        }
    }
    let output = git(
        repository,
        &["branch", "--merged", base, "--format=%(refname:short)"],
    )
    .await?;
    Ok(output
        .lines()
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && *branch != base)
        .map(str::to_owned)
        .collect())
}

pub async fn is_repository(path: &Path) -> bool {
    Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

/// Default branch of `repository`: origin/HEAD, then current branch, then
/// local `init.defaultBranch`, then `main`. Ignores global git config.
pub async fn default_branch(repository: &Path) -> String {
    if let Ok(head) = git(
        repository,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
        && let Some(branch) = head.rsplit('/').next()
        && !branch.is_empty()
    {
        return branch.to_owned();
    }
    if let Ok(branch) = git(repository, &["branch", "--show-current"]).await
        && !branch.is_empty()
    {
        return branch;
    }
    if let Ok(branch) = git(
        repository,
        &["config", "--local", "--get", "init.defaultBranch"],
    )
    .await
        && !branch.is_empty()
    {
        return branch;
    }
    "main".to_owned()
}

/// `origin` remote as `owner/repo` when that shape is obvious, otherwise `None`.
pub async fn origin_repo_slug(repository: &Path) -> Option<String> {
    parse_repo_slug(
        &git(repository, &["remote", "get-url", "origin"])
            .await
            .ok()?,
    )
}

/// A member's `repo` with any embedded credential stripped.
///
/// `repo` is whatever the manifest author wrote, so it can be a bare slug
/// (`abhirupghosh/platform`), an https URL, or an scp-style remote — and an
/// https one can carry `user:token@` userinfo. A global `url.insteadOf` rule
/// rewriting remotes to embed a token is a real configuration on Neura
/// machines, so anything that echoes a `repo` into an envelope, a log, or an
/// error message has to go through here first. Query and fragment are dropped
/// for the same reason: a signed URL keeps its credential there.
pub(crate) fn redact_repository(repository: &str) -> String {
    let component_end = repository.find(['?', '#']).unwrap_or(repository.len());
    let repository = &repository[..component_end];
    match repository.split_once("://") {
        Some((scheme, remainder)) => {
            let authority_end = remainder.find('/').unwrap_or(remainder.len());
            match remainder[..authority_end].rfind('@') {
                Some(at) => format!("{scheme}://{}", &remainder[at + 1..]),
                None => repository.to_owned(),
            }
        }
        // No scheme: an scp-style `user@host:org/repo`, or a bare slug. Here
        // the discriminator is a `:` *inside the userinfo*, which is what a
        // `user:secret` pair looks like. A bare `git@github.com:org/repo` is
        // kept whole — `git` is the standard ssh account, not a credential,
        // and rewriting it would hand back a remote that does not clone.
        None => repository.rfind('@').map_or_else(
            || repository.to_owned(),
            |at| {
                if repository[..at].contains(':') {
                    repository[at + 1..].to_owned()
                } else {
                    repository.to_owned()
                }
            },
        ),
    }
}

pub(crate) fn parse_repo_slug(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let without_git = url.strip_suffix(".git").unwrap_or(url);
    if let Some(scheme_end) = without_git.find("://") {
        let rest = &without_git[scheme_end + 3..];
        let path = rest.split_once('/')?.1.trim_matches('/');
        return (!path.is_empty()).then(|| path.to_owned());
    }
    if let Some((_, path)) = without_git.rsplit_once(':') {
        let path = path.trim_matches('/');
        if !path.is_empty() {
            return Some(path.to_owned());
        }
    }
    Some(without_git.trim_matches('/').to_owned())
}

async fn git(repository: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(repository)
        .args(args)
        .output()
        .await
        .map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "git_unavailable",
                format!("could not execute Git: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "git_command_failed",
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod redaction_tests {
    use super::redact_repository;

    #[test]
    fn a_bare_slug_is_unchanged() {
        assert_eq!(
            redact_repository("abhirupghosh/neura-frontend"),
            "abhirupghosh/neura-frontend"
        );
    }

    #[test]
    fn https_userinfo_is_dropped() {
        assert_eq!(
            redact_repository("https://someone:ghp_canaryvalue@github.com/abhirupghosh/platform"),
            "https://github.com/abhirupghosh/platform"
        );
    }

    #[test]
    fn a_query_or_fragment_never_survives() {
        assert_eq!(
            redact_repository("https://github.com/abhirupghosh/platform?token=canary"),
            "https://github.com/abhirupghosh/platform"
        );
        assert_eq!(
            redact_repository("https://github.com/abhirupghosh/platform#canary"),
            "https://github.com/abhirupghosh/platform"
        );
    }

    /// The ordinary ssh remote survives intact. `git` is the standard account
    /// name, not a secret, and returning `github.com:org/repo` would put a
    /// remote in the suggestion that does not clone.
    #[test]
    fn a_plain_ssh_remote_is_unchanged() {
        assert_eq!(
            redact_repository("git@github.com:abhirupghosh/neura.git"),
            "git@github.com:abhirupghosh/neura.git"
        );
        // No `:` at all before the `@`, so this is a path, not userinfo.
        assert_eq!(
            redact_repository("abhirupghosh/repo@v1"),
            "abhirupghosh/repo@v1"
        );
    }

    /// The case that matters: a `user:secret` pair, in either remote syntax.
    #[test]
    fn a_credential_bearing_remote_loses_its_userinfo() {
        assert_eq!(
            redact_repository("someone:ghp_canaryvalue@github.com:abhirupghosh/neura.git"),
            "github.com:abhirupghosh/neura.git"
        );
        assert_eq!(
            redact_repository("https://x-access-token:ghp_canaryvalue@github.com/abhirupghosh/x"),
            "https://github.com/abhirupghosh/x"
        );
    }
}
