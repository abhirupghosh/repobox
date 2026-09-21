//! Host-only GitHub publication. An uncertain POST is never automatically repeated.
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use repobox_core::{ErrorKind, RepoboxError, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use url::Url;

const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
const MAX_COMMENT_PAGES: usize = 20;

fn failure(code: &str, message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(ErrorKind::Conflict, code, message)
}

#[derive(Debug)]
struct Target {
    url: String,
    host: String,
    endpoint: String,
}

impl Target {
    fn parse(input: &str) -> Result<Self> {
        let url = Url::parse(input)
            .map_err(|_| failure("invalid_pr_url", "Use a full HTTPS pull request URL."))?;
        let host = url.host_str().unwrap_or_default();
        let parts: Vec<_> = url.path().trim_end_matches('/').split('/').collect();
        if url.scheme() != "https"
            || host.is_empty()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || parts.len() != 5
            || parts[3] != "pull"
            || !safe_name(parts[1])
            || !safe_name(parts[2])
            || parts[4].parse::<u64>().ok().is_none_or(|n| n == 0)
        {
            return Err(failure(
                "invalid_pr_url",
                "Use https://HOST/OWNER/REPO/pull/NUMBER without credentials, query, or fragment.",
            ));
        }
        Ok(Self {
            url: format!("https://{host}/{}/{}/pull/{}", parts[1], parts[2], parts[4]),
            host: host.to_owned(),
            endpoint: format!(
                "repos/{}/{}/issues/{}/comments",
                parts[1], parts[2], parts[4]
            ),
        })
    }

    fn api(&self, endpoint: &str) -> Vec<String> {
        vec![
            "api".into(),
            "--hostname".into(),
            self.host.clone(),
            endpoint.into(),
        ]
    }
}

pub(crate) fn validate_pr_url(input: &str) -> Result<String> {
    Ok(Target::parse(input)?.url)
}

fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        && value.as_bytes()[0].is_ascii_alphanumeric()
}

struct Reply {
    success: bool,
    stdout: Vec<u8>,
}
trait Gh {
    async fn run(&self, args: &[String], cwd: Option<&Path>) -> Result<Reply>;
}
struct HostGh;
impl Gh for HostGh {
    async fn run(&self, args: &[String], cwd: Option<&Path>) -> Result<Reply> {
        // Never echo gh's stderr: authentication failures can include credential details.
        let mut command = tokio::process::Command::new("gh");
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let mut child = command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "gh_unavailable",
                    "Install GitHub CLI 2.99 or newer and sign in on this host.",
                )
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| failure("gh_output", "GitHub CLI stdout unavailable."))?;
        let result = tokio::time::timeout(Duration::from_mins(3), async {
            let mut bytes = Vec::new();
            stdout.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).await?;
            if bytes.len() as u64 > MAX_OUTPUT {
                return Err(failure(
                    "gh_output_limit",
                    "GitHub CLI response exceeds the bounded output limit.",
                ));
            }
            let status = child.wait().await?;
            Ok(Reply {
                success: status.success(),
                stdout: bytes,
            })
        })
        .await;
        result.map_err(|_| failure("gh_timeout", "GitHub CLI timed out. Retry publication to reconcile its result; do not post a comment manually."))?
    }
}

async fn api(gh: &impl Gh, target: &Target, endpoint: &str) -> Result<Value> {
    let reply = gh.run(&target.api(endpoint), None).await?;
    if !reply.success {
        return Err(RepoboxError::new(
            ErrorKind::Authentication,
            "github_read_failed",
            "GitHub API read failed. Check host gh authentication, repository access, and connectivity.",
        ));
    }
    serde_json::from_slice(&reply.stdout).map_err(|_| {
        failure(
            "github_invalid_response",
            "GitHub CLI returned an invalid API response.",
        )
    })
}

#[derive(Clone)]
struct Artifact {
    name: String,
    kind: String,
    hash: String,
    bytes: u64,
    label: Option<String>,
}
fn artifacts(run_dir: &Path, manifest: &Value) -> Result<Vec<Artifact>> {
    if fs::symlink_metadata(run_dir)?.file_type().is_symlink() {
        return Err(failure(
            "evidence_symlink",
            "Evidence run directory must not be a symlink.",
        ));
    }
    let entries = manifest["artifacts"].as_array().ok_or_else(|| {
        failure(
            "evidence_manifest",
            "Evidence manifest has no artifacts array.",
        )
    })?;
    if entries.is_empty() || entries.len() > 50 {
        return Err(failure(
            "evidence_artifact_count",
            "Publish between 1 and 50 evidence attachments.",
        ));
    }
    let mut names = HashSet::new();
    entries.iter().map(|entry| {
        let name = entry["filename"].as_str().unwrap_or_default();
        let kind = entry["kind"].as_str().unwrap_or_default();
        let hash = entry["sha256"].as_str().unwrap_or_default();
        let bytes = entry["bytes"].as_u64().unwrap_or_default();
        let supported = match kind { "image" => Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("png")), "video" => Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")), _ => false };
        if !safe_name(name) || !supported || !names.insert(name.to_owned()) || hash.len() != 64
            || !hash.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) || bytes == 0
        {
            return Err(failure("evidence_artifact", "Evidence artifact name, format, digest, or size is invalid."));
        }
        let limit = if kind == "image" { 10_000_000 } else { 100_000_000 };
        if bytes > limit {
            return Err(failure("evidence_attachment_size", format!("{name} exceeds GitHub's attachment size limit. Record a shorter run; free repositories may also limit videos to 10 MB.")));
        }
        let path = run_dir.join(name);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() != bytes || digest(&path)? != hash {
            return Err(failure("evidence_integrity", format!("{name} is not a regular, intact evidence artifact.")));
        }
        let label = match entry.get("label") {
            None | Some(Value::Null) => None,
            Some(Value::String(label)) if label.len() <= 500 => Some(label.clone()),
            _ => return Err(failure("evidence_artifact_label", "Artifact labels must be strings of at most 500 bytes.")),
        };
        Ok(Artifact { name: name.into(), kind: kind.into(), hash: hash.into(), bytes, label })
    }).collect()
}

fn open_artifact(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(failure(
            "evidence_integrity",
            "Evidence must be a regular file.",
        ));
    }
    Ok(file)
}

fn digest(path: &Path) -> Result<String> {
    let mut input = open_artifact(path)?.take(100_000_001);
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn create_private(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn write_state(path: &Path, value: &Value) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = create_private(&temporary)?;
    file.write_all(
        &serde_json::to_vec_pretty(value)
            .map_err(|_| failure("publish_state", "Cannot serialize publication state."))?,
    )?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

struct Lock {
    file: File,
}
impl Lock {
    fn acquire(dir: &Path) -> Result<Self> {
        let path = dir.join("publish.lock");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(failure(
                "publish_lock_invalid",
                "Publication lock must be a regular file.",
            ));
        }
        file.try_lock().map_err(|_| failure("publish_locked", "Another publisher owns this evidence run.")
            .with_suggestion("Wait for that publisher to finish, then retry this exact run and PR. Process exit releases the lock automatically."))?;
        let mut lock = Self { file };
        lock.file.set_len(0)?;
        writeln!(lock.file, "{}", std::process::id())?;
        lock.file.sync_all()?;
        Ok(lock)
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        // Closing alone can retain the lock while a concurrently forked child still
        // holds this open-file description before its close-on-exec descriptors close.
        let _ = self.file.unlock();
    }
}
// Keep the inode: unlinking a flock-backed lock could let two publishers lock different files.
struct Staging(PathBuf);
impl Staging {
    fn create(dir: &Path) -> Result<Self> {
        let path = dir.join(format!(".publish-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn artifact_marker(artifact: &Artifact) -> String {
    format!(
        "<!-- repobox-artifact:{}:{} -->",
        artifact.name, artifact.hash
    )
}
fn markdown_text(input: &str) -> String {
    let mut output = String::new();
    for character in input.chars().take(500) {
        if character.is_control() {
            output.push(' ');
        } else {
            if "\\`*_[]<>#|".contains(character) {
                output.push('\\');
            }
            output.push(character);
        }
    }
    output
}

fn body(manifest: &Value, files: &[Artifact], extra: &str, head: &str) -> String {
    let id = manifest["id"].as_str().unwrap_or_default();
    let mut body = format!(
        "<!-- repobox-evidence:{id} -->\n## Repobox evidence\n\nRun `{id}` · {} · capture status: **{}**\n\nPR head at publication: `{head}`. This is publication metadata, not a claim that the sandbox contains that commit.\n",
        manifest["preset"].as_str().unwrap_or("unknown"),
        manifest["status"].as_str().unwrap_or("unknown")
    );
    if let Some(label) = manifest["label"].as_str().filter(|s| !s.is_empty()) {
        let _ = write!(body, "\n{}\n", markdown_text(label));
    }
    if let Some(commits) = manifest["provenance"]["synced_commits"].as_object() {
        body.push_str("\nSandbox launch record: last recorded synchronized commits. These do not prove that services restarted at those commits.\n");
        for (repository, sha) in commits {
            if safe_name(repository)
                && let Some(sha) = sha
                    .as_str()
                    .filter(|s| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                let _ = write!(body, "\n- `{repository}`: `{sha}`");
            }
        }
        body.push('\n');
    }
    if !extra.is_empty() {
        let _ = write!(body, "\n{extra}\n");
    }
    for file in files {
        let _ = write!(
            body,
            "\n{}\n\n### {}\n\n![{}]({})\n",
            artifact_marker(file),
            markdown_text(
                file.label
                    .as_deref()
                    .filter(|label| !label.is_empty())
                    .unwrap_or(&file.name)
            ),
            if file.kind == "image" {
                file.name.as_str()
            } else {
                ""
            },
            file.name
        );
    }
    body
}

async fn find_comment(
    gh: &impl Gh,
    target: &Target,
    marker: &str,
    author: u64,
) -> Result<Option<Value>> {
    let mut matches = Vec::new();
    for page in 1..=MAX_COMMENT_PAGES {
        let response = api(
            gh,
            target,
            &format!("{}?per_page=100&page={page}", target.endpoint),
        )
        .await?;
        let comments = response.as_array().ok_or_else(|| {
            failure(
                "github_invalid_comments",
                "GitHub returned invalid comments.",
            )
        })?;
        matches.extend(
            comments
                .iter()
                .filter(|c| {
                    c["user"]["id"].as_u64() == Some(author)
                        && c["body"].as_str().is_some_and(|b| b.contains(marker))
                })
                .cloned(),
        );
        if matches.len() > 1 {
            return Err(failure(
                "publish_ambiguous",
                "Multiple comments match this run and publisher. Inspect the PR; no additional comment was posted.",
            ));
        }
        if comments.len() < 100 {
            return Ok(matches.pop());
        }
    }
    Err(failure(
        "publish_comment_limit",
        "PR comment pagination reached its safety bound. Publication stopped without posting; inspect the PR manually.",
    ))
}

fn hosted_asset(url: &str, host: &str) -> bool {
    Url::parse(url.trim_matches(|c: char| c == ')' || c.is_whitespace())).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|h| {
                h == host
                    || h == "github.com"
                    || h == "user-images.githubusercontent.com"
                    || h == "private-user-images.githubusercontent.com"
            })
            && (url.path().starts_with("/user-attachments/")
                || url
                    .host_str()
                    .is_some_and(|h| h.ends_with(".githubusercontent.com")))
    })
}
fn receipt(comment: &Value, target: &Target, run: &str, files: &[Artifact], head: &str) -> Value {
    let body = comment["body"].as_str().unwrap_or_default();
    let missing: Vec<_> = files
        .iter()
        .filter(|file| {
            let marker = artifact_marker(file);
            let Some(section) = body
                .split_once(&marker)
                .map(|(_, s)| s.split("<!-- repobox-artifact:").next().unwrap_or_default())
            else {
                return true;
            };
            !section.lines().any(|line| {
                let line = line.trim();
                if file.kind == "image" {
                    line.strip_prefix(&format!("![{}](", file.name))
                        .and_then(|line| line.strip_suffix(')'))
                        .is_some_and(|url| hosted_asset(url, &target.host))
                } else {
                    line.starts_with("https://") && hosted_asset(line, &target.host)
                }
            })
        })
        .map(|f| f.name.clone())
        .collect();
    json!({"run_id":run,"pr_url":target.url,"comment_id":comment["id"],"comment_url":comment["html_url"],"status":if missing.is_empty(){"published"}else{"partial"},"missing_artifacts":missing,"pr_head_at_publication":head})
}

/// Publish one verified evidence run using the calling user's host-side `gh` login.
pub async fn publish(
    run_dir: &Path,
    manifest: &Value,
    pr: &str,
    body_file: Option<&Path>,
    dry_run: bool,
) -> Result<Value> {
    publish_with(&HostGh, run_dir, manifest, pr, body_file, dry_run).await
}

async fn publish_with(
    gh: &impl Gh,
    run_dir: &Path,
    manifest: &Value,
    pr: &str,
    body_file: Option<&Path>,
    dry_run: bool,
) -> Result<Value> {
    let target = Target::parse(pr)?;
    if target.host != "github.com" && !target.host.ends_with(".ghe.com") {
        return Err(failure(
            "github_attachments_host",
            "GitHub CLI attachments support GitHub.com and ghe.com cloud tenants; GitHub Enterprise Server is unsupported.",
        ));
    }
    let id = manifest["id"].as_str().unwrap_or_default();
    if !id.starts_with("ev_")
        || !safe_name(id)
        || manifest["schema_version"] != 1
        || !matches!(manifest["preset"].as_str(), Some("phone" | "laptop"))
        || !matches!(manifest["status"].as_str(), Some("complete" | "incomplete"))
    {
        return Err(failure(
            "evidence_not_finalized",
            "Publish a finalized evidence run with a valid versioned manifest.",
        ));
    }
    let files = artifacts(run_dir, manifest)?;
    let extra = if let Some(path) = body_file {
        if fs::metadata(path)?.len() > 32 * 1024 {
            return Err(failure(
                "publish_body_size",
                "Additional evidence commentary must be at most 32 KiB.",
            ));
        }
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    if extra.contains("<!-- repobox-") {
        return Err(failure(
            "publish_reserved_marker",
            "Commentary must not contain reserved repobox publication markers.",
        ));
    }
    let fingerprint = hex::encode(Sha256::digest(
        serde_json::to_vec(manifest)
            .map_err(|_| failure("evidence_manifest", "Cannot serialize evidence manifest."))?,
    ));
    let state_path = run_dir.join("publish.json");
    let _lock = if dry_run {
        None
    } else {
        Some(Lock::acquire(run_dir)?)
    };
    let previous = match fs::read(&state_path) {
        Ok(bytes) => Some(serde_json::from_slice::<Value>(&bytes).map_err(|_| {
            failure(
                "publish_state_corrupt",
                "Publication journal is invalid; inspect it before retrying.",
            )
        })?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(state) = &previous
        && (state["pr_url"] != target.url || state["manifest_sha256"] != fingerprint)
    {
        return Err(failure(
            "publish_target_conflict",
            "This run already has a publication intent for a different PR or manifest. Create a new evidence run.",
        ));
    }
    if dry_run {
        return Ok(
            json!({"dry_run":true,"run_id":id,"pr_url":target.url,"attachments":files.iter().map(|f| &f.name).collect::<Vec<_>>(),"requires":"GitHub CLI >=2.99 with a host user login","status":"planned"}),
        );
    }
    let version = gh.run(&["version".into()], None).await?;
    if !version.success || !supports_attachments(&String::from_utf8_lossy(&version.stdout)) {
        return Err(failure(
            "gh_version",
            "Evidence attachments require GitHub CLI 2.99 or newer.",
        ));
    }
    let user = api(gh, &target, "user").await?;
    let author = user["id"].as_u64().ok_or_else(|| {
        failure(
            "github_user",
            "A GitHub user login is required; installation tokens are unsupported.",
        )
    })?;
    if previous
        .as_ref()
        .is_some_and(|state| state["author_id"] != author)
    {
        return Err(failure(
            "publish_identity_changed",
            "Sign in as the original evidence publisher to reconcile this run.",
        ));
    }
    let repository_endpoint = target.endpoint.split("/issues/").next().unwrap_or_default();
    let repository = api(gh, &target, repository_endpoint).await?;
    if !["push", "maintain", "admin"]
        .iter()
        .any(|permission| repository["permissions"][permission].as_bool() == Some(true))
    {
        return Err(RepoboxError::new(
            ErrorKind::Permission,
            "github_attachment_permission",
            "Uploading evidence attachments requires write, maintain, or admin access to the target repository.",
        ));
    }
    let pull_endpoint = target
        .endpoint
        .replace("/issues/", "/pulls/")
        .trim_end_matches("/comments")
        .to_owned();
    let pull = api(gh, &target, &pull_endpoint).await?;
    let head = pull["head"]["sha"]
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| {
            failure(
                "github_pr_head",
                "GitHub did not return the PR head commit.",
            )
        })?;
    let publication_head = previous
        .as_ref()
        .and_then(|state| state["pr_head_at_publication"].as_str())
        .unwrap_or(head);
    let marker = format!("<!-- repobox-evidence:{id} -->");
    if let Some(comment) = find_comment(gh, &target, &marker, author).await? {
        let result = receipt(&comment, &target, id, &files, publication_head);
        let state = json!({"pr_url":target.url,"manifest_sha256":fingerprint,"author_id":author,"pr_head_at_publication":publication_head,"receipt":result});
        write_state(&state_path, &state)?;
        return Ok(result);
    }
    if previous.is_some() {
        return Err(failure("publish_uncertain", "A publication was attempted but its comment cannot be found. No duplicate was posted.")
            .with_suggestion("Inspect the target PR and publish.json. Restore access or retry reconciliation later; do not remove the intent until the prior POST outcome is known."));
    }
    let staging = Staging::create(run_dir)?;
    for file in &files {
        let destination = staging.0.join(&file.name);
        let mut output = create_private(&destination)?;
        std::io::copy(
            &mut open_artifact(&run_dir.join(&file.name))?.take(file.bytes + 1),
            &mut output,
        )?;
        output.sync_all()?;
        if fs::metadata(&destination)?.len() != file.bytes || digest(&destination)? != file.hash {
            return Err(failure(
                "evidence_changed",
                "Evidence changed while preparing attachments; nothing was published.",
            ));
        }
    }
    let body_path = staging.0.join("comment.md");
    let mut body_handle = create_private(&body_path)?;
    body_handle.write_all(body(manifest, &files, &extra, head).as_bytes())?;
    body_handle.sync_all()?;
    let mut state = json!({"pr_url":target.url,"manifest_sha256":fingerprint,"author_id":author,"pr_head_at_publication":head,"status":"posting"});
    write_state(&state_path, &state)?;
    let mut args = vec![
        "pr".into(),
        "comment".into(),
        target.url.clone(),
        "--body-file".into(),
        body_path.to_string_lossy().into_owned(),
    ];
    for file in &files {
        args.extend([
            "--attach".into(),
            staging.0.join(&file.name).to_string_lossy().into_owned(),
        ]);
    }
    // Even a nonzero exit or timeout can mean the comment was created. Reconcile first.
    let _post = gh.run(&args, Some(&staging.0)).await;
    let comment = find_comment(gh, &target, &marker, author).await
        .map_err(|_| failure("publish_uncertain", "GitHub may have created the evidence comment, but readback failed. The publication intent is saved.")
            .with_suggestion(format!("Inspect {} and rerun this run with the same PR to reconcile; do not create another comment manually.", target.url)))?
        .ok_or_else(|| failure("publish_uncertain", "Publication did not yield a verifiable comment. Its intent is saved; rerun to reconcile without posting a duplicate."))?;
    let result = receipt(&comment, &target, id, &files, head);
    state["receipt"] = result.clone();
    state["status"] = result["status"].clone();
    write_state(&state_path, &state)?;
    Ok(result)
}

fn supports_attachments(version: &str) -> bool {
    version
        .strip_prefix("gh version ")
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| {
            let mut parts = s.split('.');
            Some((
                parts.next()?.parse::<u32>().ok()?,
                parts.next()?.parse::<u32>().ok()?,
            ))
        })
        .is_some_and(|(major, minor)| major > 2 || (major == 2 && minor >= 99))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct MockGh {
        replies: RefCell<VecDeque<(&'static str, bool, Value)>>,
        calls: RefCell<Vec<Vec<String>>>,
    }
    impl MockGh {
        fn new(replies: Vec<(&'static str, bool, Value)>) -> Self {
            Self {
                replies: RefCell::new(replies.into()),
                calls: RefCell::new(Vec::new()),
            }
        }
        fn assert_complete(&self) {
            assert!(self.replies.borrow().is_empty());
        }
    }
    impl Gh for MockGh {
        async fn run(&self, args: &[String], cwd: Option<&Path>) -> Result<Reply> {
            if args[0] == "pr" {
                let cwd =
                    cwd.expect("upload must resolve relative Markdown references from staging");
                let rendered = fs::read_to_string(cwd.join("comment.md")).unwrap();
                assert!(rendered.contains("![page.png](page.png)"));
                assert!(cwd.join("page.png").exists());
            }
            self.calls.borrow_mut().push(args.to_vec());
            let (first, success, value) = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected gh call");
            assert_eq!(args[0], first);
            let stdout = if first == "version" {
                b"gh version 2.100.0 (2026-09-15)\n".to_vec()
            } else {
                serde_json::to_vec(&value).unwrap()
            };
            Ok(Reply { success, stdout })
        }
    }
    fn fixture() -> (tempfile::TempDir, Value) {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"synthetic PNG bytes";
        fs::write(dir.path().join("page.png"), bytes).unwrap();
        let manifest = json!({"schema_version":1,"id":"ev_test","status":"complete","preset":"phone","artifacts":[{"filename":"page.png","kind":"image","sha256":hex::encode(Sha256::digest(bytes)),"bytes":bytes.len()}]});
        (dir, manifest)
    }
    const PR: &str = "https://github.com/example/project/pull/42";
    const HEAD: &str = "0123456789012345678901234567890123456789";
    fn preflight(comments: Value) -> Vec<(&'static str, bool, Value)> {
        vec![
            ("version", true, Value::Null),
            ("api", true, json!({"id":12})),
            ("api", true, json!({"permissions":{"push":true}})),
            ("api", true, json!({"head":{"sha":HEAD}})),
            ("api", true, comments),
        ]
    }
    fn comment(manifest: &Value, complete: bool) -> Value {
        let hash = manifest["artifacts"][0]["sha256"].as_str().unwrap();
        let link = if complete {
            "![page.png](https://github.com/user-attachments/assets/asset-uuid)"
        } else {
            "![page.png](page.png)"
        };
        json!({"id":123,"user":{"id":12},"html_url":format!("{PR}#issuecomment-123"),"body":format!("<!-- repobox-evidence:ev_test -->\n<!-- repobox-artifact:page.png:{hash} -->\n\n{link}")})
    }
    #[tokio::test]
    async fn dry_run_has_no_writes_or_subprocesses() {
        let (dir, manifest) = fixture();
        let gh = MockGh::new(vec![]);
        let result = publish_with(&gh, dir.path(), &manifest, PR, None, true)
            .await
            .unwrap();
        assert_eq!(result["status"], "planned");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(gh.calls.borrow().is_empty());
    }
    #[tokio::test]
    async fn publishes_once_and_reconciles_retry() {
        let (dir, manifest) = fixture();
        let mut replies = preflight(json!([]));
        replies.extend([
            ("pr", true, Value::Null),
            ("api", true, json!([comment(&manifest, true)])),
        ]);
        let gh = MockGh::new(replies);
        let first = publish_with(&gh, dir.path(), &manifest, PR, None, false)
            .await
            .unwrap();
        assert_eq!(first["status"], "published");
        gh.assert_complete();
        let retry = MockGh::new(preflight(json!([comment(&manifest, true)])));
        let second = publish_with(&retry, dir.path(), &manifest, PR, None, false)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert!(retry.calls.borrow().iter().all(|args| args[0] != "pr"));
        assert!(Lock::acquire(dir.path()).is_ok());
    }
    #[tokio::test]
    async fn nonzero_partial_post_is_not_repeated() {
        let (dir, manifest) = fixture();
        let mut replies = preflight(json!([]));
        replies.extend([
            ("pr", false, Value::Null),
            ("api", true, json!([comment(&manifest, false)])),
        ]);
        let gh = MockGh::new(replies);
        let result = publish_with(&gh, dir.path(), &manifest, PR, None, false)
            .await
            .unwrap();
        assert_eq!(result["status"], "partial");
        assert_eq!(result["missing_artifacts"], json!(["page.png"]));
        let retry = MockGh::new(preflight(json!([comment(&manifest, false)])));
        assert_eq!(
            publish_with(&retry, dir.path(), &manifest, PR, None, false)
                .await
                .unwrap()["status"],
            "partial"
        );
        assert!(retry.calls.borrow().iter().all(|args| args[0] != "pr"));
    }
    #[tokio::test]
    async fn uncertain_post_journal_blocks_a_duplicate() {
        let (dir, manifest) = fixture();
        let mut replies = preflight(json!([]));
        replies.extend([("pr", false, Value::Null), ("api", true, json!([]))]);
        let gh = MockGh::new(replies);
        assert_eq!(
            publish_with(&gh, dir.path(), &manifest, PR, None, false)
                .await
                .unwrap_err()
                .code,
            "publish_uncertain"
        );
        let retry = MockGh::new(preflight(json!([])));
        assert_eq!(
            publish_with(&retry, dir.path(), &manifest, PR, None, false)
                .await
                .unwrap_err()
                .code,
            "publish_uncertain"
        );
        assert!(retry.calls.borrow().iter().all(|args| args[0] != "pr"));
    }
    #[tokio::test]
    async fn duplicate_marker_is_ambiguous() {
        let (dir, manifest) = fixture();
        let c = comment(&manifest, true);
        let gh = MockGh::new(preflight(json!([c, c])));
        assert_eq!(
            publish_with(&gh, dir.path(), &manifest, PR, None, false)
                .await
                .unwrap_err()
                .code,
            "publish_ambiguous"
        );
        assert!(!dir.path().join("publish.json").exists());
    }
    #[tokio::test]
    async fn target_change_is_rejected_before_network() {
        let (dir, manifest) = fixture();
        let gh = MockGh::new(preflight(json!([comment(&manifest, true)])));
        publish_with(&gh, dir.path(), &manifest, PR, None, false)
            .await
            .unwrap();
        let gh = MockGh::new(vec![]);
        let error = publish_with(
            &gh,
            dir.path(),
            &manifest,
            "https://github.com/other/project/pull/1",
            None,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "publish_target_conflict");
    }
    #[test]
    fn rejects_path_traversal_and_modified_artifacts() {
        let (dir, mut manifest) = fixture();
        manifest["artifacts"][0]["filename"] = json!("../page.png");
        assert_eq!(
            artifacts(dir.path(), &manifest).err().unwrap().code,
            "evidence_artifact"
        );
        manifest["artifacts"][0]["filename"] = json!("page.png");
        fs::write(dir.path().join("page.png"), b"synthetic PNG bytEs").unwrap();
        assert_eq!(
            artifacts(dir.path(), &manifest).err().unwrap().code,
            "evidence_integrity"
        );
    }
    #[test]
    #[cfg(unix)]
    fn rejects_symlink_artifacts() {
        let (dir, manifest) = fixture();
        fs::rename(dir.path().join("page.png"), dir.path().join("actual.png")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("actual.png"), dir.path().join("page.png"))
            .unwrap();
        assert_eq!(
            artifacts(dir.path(), &manifest).err().unwrap().code,
            "evidence_integrity"
        );
    }
    #[test]
    fn reconciles_each_attachment_independently() {
        let (dir, manifest) = fixture();
        let mut files = artifacts(dir.path(), &manifest).unwrap();
        files.push(Artifact {
            name: "walkthrough.mp4".into(),
            kind: "video".into(),
            hash: "0".repeat(64),
            bytes: 100,
            label: None,
        });
        let mut c = comment(&manifest, true);
        c["body"] = json!(format!(
            "{}\n{}\n\n![](walkthrough.mp4)",
            c["body"].as_str().unwrap(),
            artifact_marker(&files[1])
        ));
        let result = receipt(&c, &Target::parse(PR).unwrap(), "ev_test", &files, HEAD);
        assert_eq!(result["missing_artifacts"], json!(["walkthrough.mp4"]));
        assert!(!hosted_asset(
            "https://example.org/user-attachments/assets/fake",
            "github.com"
        ));
    }

    #[tokio::test]
    async fn insufficient_upload_permission_creates_no_intent() {
        let (dir, manifest) = fixture();
        let gh = MockGh::new(vec![
            ("version", true, Value::Null),
            ("api", true, json!({"id":12})),
            ("api", true, json!({"permissions":{"push":false}})),
        ]);
        assert_eq!(
            publish_with(&gh, dir.path(), &manifest, PR, None, false)
                .await
                .unwrap_err()
                .code,
            "github_attachment_permission"
        );
        assert!(!dir.path().join("publish.json").exists());
    }

    #[test]
    fn captions_are_escaped_and_video_rewrites_remain_standalone() {
        let (dir, mut manifest) = fixture();
        manifest["artifacts"][0]["label"] = json!("Saved [contact]\n<script>!");
        let mut files = artifacts(dir.path(), &manifest).unwrap();
        files.push(Artifact {
            name: "walkthrough.mp4".into(),
            kind: "video".into(),
            hash: "0".repeat(64),
            bytes: 100,
            label: Some("Walkthrough".into()),
        });
        let rendered = body(&manifest, &files, "", HEAD);
        assert!(rendered.contains("### Saved \\[contact\\] \\<script\\>!"));
        assert!(rendered.contains("\n\n![](walkthrough.mp4)\n"));
        // gh 2.100 rewrites image destinations and standalone video images into bare asset URLs.
        let rewritten = rendered
            .replace(
                "![page.png](page.png)",
                "![page.png](https://github.com/user-attachments/assets/image-uuid)",
            )
            .replace(
                "![](walkthrough.mp4)",
                "https://github.com/user-attachments/assets/video-uuid",
            );
        let c = json!({"id":123,"html_url":format!("{PR}#issuecomment-123"),"body":rewritten});
        assert_eq!(
            receipt(&c, &Target::parse(PR).unwrap(), "ev_test", &files, HEAD)["status"],
            "published"
        );
        // A caption that happens to contain an asset URL is not proof of an upload.
        files[1].label = Some("https://github.com/user-attachments/assets/unrelated".into());
        let c = json!({"body":body(&manifest, &files, "", HEAD)});
        assert_eq!(
            receipt(&c, &Target::parse(PR).unwrap(), "ev_test", &files, HEAD)["missing_artifacts"],
            json!(["page.png", "walkthrough.mp4"])
        );
    }

    #[tokio::test]
    async fn failed_readback_after_post_reports_uncertainty() {
        let (dir, manifest) = fixture();
        let mut replies = preflight(json!([]));
        replies.extend([("pr", true, Value::Null), ("api", false, Value::Null)]);
        let gh = MockGh::new(replies);
        let error = publish_with(&gh, dir.path(), &manifest, PR, None, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, "publish_uncertain");
        assert!(error.message.contains("may have created"));
        assert!(dir.path().join("publish.json").exists());
    }

    #[test]
    fn publication_unlocks_even_when_an_inherited_descriptor_remains_open() {
        let dir = tempfile::tempdir().unwrap();
        let lock = Lock::acquire(dir.path()).unwrap();
        // A forked child holds the same open-file description until exec closes it.
        // try_clone reproduces that kernel ownership without unsafe fork in the test runner.
        let inherited = lock.file.try_clone().unwrap();
        drop(lock);
        let next = Lock::acquire(dir.path());
        assert!(
            next.is_ok(),
            "dropping the publisher must release its lock before a child closes inherited descriptors"
        );
        drop(inherited);
    }

    #[test]
    fn publication_lock_releases_without_unlinking_or_stale_pid_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("publish.lock");
        fs::write(&path, "999999 stale publisher\n".repeat(100)).unwrap();
        let first = Lock::acquire(dir.path()).unwrap();
        assert_eq!(
            Lock::acquire(dir.path()).err().unwrap().code,
            "publish_locked"
        );
        drop(first);
        assert!(path.exists());
        assert!(Lock::acquire(dir.path()).is_ok());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
    }

    #[test]
    #[cfg(unix)]
    fn publication_lock_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("untouched");
        fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("publish.lock")).unwrap();
        assert!(Lock::acquire(dir.path()).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    }

    #[test]
    fn validates_target_and_gh_version() {
        for bad in [
            "42",
            "https://user@github.com/a/b/pull/1",
            "https://github.com/a/b/pull/1?x=y",
            "http://github.com/a/b/pull/1",
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/issues/1",
        ] {
            assert!(Target::parse(bad).is_err());
        }
        assert!(Target::parse(PR).is_ok());
        assert!(supports_attachments("gh version 2.99.0 (today)"));
        assert!(supports_attachments("gh version 3.0.0"));
        assert!(!supports_attachments("gh version 2.98.0"));
    }
}
