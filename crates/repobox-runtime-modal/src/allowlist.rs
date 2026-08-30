use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use uuid::Uuid;

use crate::supervisor::is_supervisor_control;

/// Env var carrying the path of the post-allowlist secret tempfile. Never argv.
pub const SECRET_FILE_ENV: &str = "REPOBOX_MODAL_SECRET_FILE";

/// Exact 23-name certified sandbox allowlist. Drift versus `python/allowlist.py` fails tests.
pub const SECRET_ALLOWLIST: [&str; 23] = [
    "WORKOS_API_KEY",
    "WORKOS_CLIENT_ID",
    "WORKOS_WEBHOOK_SECRET",
    "WORKOS_SSO_REDIRECT_URI",
    "WORKOS_SSO_PROVIDERS",
    "SESSION_COOKIE_PASSWORD",
    "INVITATION_TOKEN_HMAC_KEY",
    "SEED_TOKEN_HMAC_KEY",
    "BILLING_DEK_MASTER_KEY",
    "SALESFORCE_OAUTH_STATE_HMAC_KEY",
    "WORKOS_COOKIE_NAME",
    "WORKOS_COOKIE_PASSWORD",
    "NEXT_PUBLIC_WORKOS_REDIRECT_URI",
    "PEPPER_API_URL",
    "NEURA_API_BASE_URL",
    "DEV_LOGIN_EMAIL",
    "DEV_LOGIN_PASSWORD",
    "E2E_TEST_EMAIL",
    "E2E_TEST_PASSWORD",
    "E2E_TEST_ORG_ID",
    "HARNESS_REPO_TOKEN",
    "GITHUB_TOKEN",
    "NPM_TOKEN",
];

const DENY_EXACT: [&str; 8] = [
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET",
    "INFISICAL_CLIENT_ID",
    "INFISICAL_CLIENT_SECRET",
    "INFISICAL_TOKEN",
    "XATA_ORG_API_KEY",
];

const NPMRC_CREDENTIAL_KEYS: [&str; 3] = ["_authToken", "_auth", "_password"];

pub fn is_allowlisted(name: &str) -> bool {
    SECRET_ALLOWLIST.contains(&name)
}

pub fn is_denied_secret(name: &str) -> bool {
    DENY_EXACT.contains(&name) || name.starts_with("RAILWAY_")
}

/// Keep allowlisted names and drop the defense-in-depth deny list.
pub fn overlay_secret_allowlist(bundle: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    bundle
        .iter()
        .filter(|(name, _)| is_allowlisted(name) && !is_denied_secret(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// `DATABASE_URL` may enter after overlay; denied and other names may not.
pub fn insert_database_url(
    overlay: &mut BTreeMap<String, String>,
    database_url: Option<String>,
) -> Result<()> {
    if let Some(value) = database_url {
        overlay.insert("DATABASE_URL".to_owned(), value);
    }
    ensure_from_dict_keys(overlay)
}

/// Compose the exact environment the sandbox receives.
///
/// The Infisical bundle is narrowed to the allowlist first, so the injection
/// allowlist stays an intersection no manifest can widen.  The supervisor's
/// launcher-owned control names are then applied on top, and any copy of those
/// names that came out of the secret store is dropped first: a control name is
/// the launcher's to set, never the vault's.
pub fn compose_sandbox_env(
    bundle: &BTreeMap<String, String>,
    control: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    for name in control.keys() {
        if !is_supervisor_control(name) {
            return Err(StackErrorCode::HostedSecretNotAllowlisted.error(format!(
                "hosted Modal supervisor variable `{name}` is not a launcher-owned control name"
            )));
        }
    }
    let mut environment = overlay_secret_allowlist(bundle);
    environment.retain(|name, _| !is_supervisor_control(name));
    for (name, value) in control {
        environment.insert(name.clone(), value.clone());
    }
    ensure_from_dict_keys(&environment)?;
    Ok(environment)
}

pub fn ensure_from_dict_keys(secrets: &BTreeMap<String, String>) -> Result<()> {
    for name in secrets.keys() {
        let accepted =
            name == "DATABASE_URL" || is_allowlisted(name) || is_supervisor_control(name);
        if is_denied_secret(name) || !accepted {
            return Err(StackErrorCode::HostedSecretNotAllowlisted.error(format!(
                "hosted Modal secret `{name}` is not allowlisted for sandbox injection"
            )));
        }
    }
    Ok(())
}

pub fn hosted_frontend_root(
    checkout: &Path,
    env_override: Option<&Path>,
    member_path: Option<&Path>,
) -> PathBuf {
    if let Some(path) = env_override {
        return path.to_path_buf();
    }
    if let Some(path) = member_path {
        return if path.is_absolute() {
            path.to_path_buf()
        } else {
            checkout.join(path)
        };
    }
    checkout
        .parent()
        .unwrap_or(checkout)
        .join("neura-frontend")
}

const NPMRC_WALK_SKIP: &[&str] = &[
    ".git",
    ".next",
    ".venv",
    "node_modules",
    "dist",
    "target",
    "__pycache__",
    ".turbo",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".claude",
];

pub fn refuse_frontend_npmrc(frontend_root: &Path) -> Result<()> {
    refuse_npmrc_file(&frontend_root.join(".npmrc"))
}

/// Refuse literal credentials in every `.npmrc` under `root`, not only the root file.
pub fn refuse_npmrc_tree(root: &Path) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    walk_npmrc_tree(root)
}

fn walk_npmrc_tree(dir: &Path) -> Result<()> {
    refuse_npmrc_file(&dir.join(".npmrc"))?;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(StackErrorCode::HostedRecordPermission.error(format!(
                "could not scan `{dir}` for `.npmrc` files: {error}",
                dir = dir.display()
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            StackErrorCode::HostedRecordPermission.error(format!(
                "could not scan `{dir}` for `.npmrc` files: {error}",
                dir = dir.display()
            ))
        })?;
        let file_type = entry.file_type().map_err(|error| {
            StackErrorCode::HostedRecordPermission.error(format!(
                "could not scan `{dir}` for `.npmrc` files: {error}",
                dir = dir.display()
            ))
        })?;
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if NPMRC_WALK_SKIP
            .iter()
            .any(|skip| name.as_os_str() == std::ffi::OsStr::new(skip))
        {
            continue;
        }
        walk_npmrc_tree(&entry.path())?;
    }
    Ok(())
}

fn refuse_npmrc_file(npmrc: &Path) -> Result<()> {
    let text = match fs::read_to_string(npmrc) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(StackErrorCode::HostedRecordPermission.error(format!(
                "could not read frontend `.npmrc` to inspect credentials: {error}"
            )));
        }
    };
    for (key, value) in npmrc_credential_values(&text) {
        match env_ref_name(&value) {
            None => {
                return Err(StackErrorCode::HostedNpmrcLiteralCredential.error(format!(
                    "frontend `.npmrc` sets `{key}` to a literal credential instead of an env-ref"
                )));
            }
            Some(name) if !is_allowlisted(&name) || is_denied_secret(&name) => {
                return Err(StackErrorCode::HostedSecretNotAllowlisted.error(format!(
                    "frontend `.npmrc` `{key}` references `{name}` which is not hosted-allowlisted"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn npmrc_credential_values(text: &str) -> Vec<(String, String)> {
    let mut values = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if let Some(suffix) = NPMRC_CREDENTIAL_KEYS
            .iter()
            .copied()
            .find(|suffix| key.ends_with(suffix))
        {
            values.push((suffix.to_owned(), value.trim().to_owned()));
        }
    }
    values
}

fn env_ref_name(value: &str) -> Option<String> {
    let value = value.trim();
    let name = value.strip_prefix("${")?.strip_suffix('}')?;
    if name.is_empty()
        || !name
            .chars()
            .next()
            .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        || !name
            .chars()
            .all(|character| character == '_' || character.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(name.to_owned())
}

/// Where the post-allowlist plaintext bundle lives for the seconds between
/// spawning the sidecar and the sidecar's own `os.unlink`.
pub fn hosted_secret_directory(paths: &RepoboxPaths) -> PathBuf {
    paths.cache_dir.join("hosted/modal")
}

/// Age past which a `secrets-*.json` cannot belong to a live launch.
///
/// The sidecar reads and unlinks the file at the top of `create`
/// (`python/modal_sidecar.py` `load_secret_dict`), before `Sandbox.create` is
/// entered and long before the image bake finishes, so the honest window
/// between the write and the unlink is the sidecar's spawn time — seconds,
/// or tens of seconds when `uv` has to resolve its environment first.
///
/// Five minutes keeps two orders of magnitude of headroom over that window
/// (the sweep must never delete a *concurrent* launch's live bundle: the
/// checkout lock is per checkout, and two checkouts share this directory)
/// while bounding how long a `SIGKILL`ed launch's plaintext can survive.
const STALE_SECRET_FILE_AGE: Duration = Duration::from_mins(5);

/// Remove orphaned plaintext bundles left behind by a killed launch.
///
/// Every in-process deletion path needs the repobox process to survive; a
/// `SIGKILL` between the write and the sidecar's unlink defeats all of them.
/// Best effort by construction: a sweep failure must never fail a launch.
pub fn sweep_stale_hosted_secret_files(paths: &RepoboxPaths) -> usize {
    let directory = hosted_secret_directory(paths);
    let Ok(entries) = fs::read_dir(&directory) else {
        return 0;
    };
    let mut swept = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("secrets-")
            || Path::new(name)
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("json")
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                SystemTime::now()
                    .duration_since(modified)
                    .is_ok_and(|age| age >= STALE_SECRET_FILE_AGE)
            });
        if stale && fs::remove_file(entry.path()).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// A `0600` plaintext bundle that is removed when this value is dropped.
///
/// The guard exists so the file cannot outlive the call that needs it: every
/// `?`, every panic, and every early return past the write site unlinks it.
#[derive(Debug)]
pub struct HostedSecretFile {
    path: PathBuf,
}

impl HostedSecretFile {
    /// Write the bundle as late as possible — immediately before the sidecar
    /// that consumes it is spawned.
    pub fn write(paths: &RepoboxPaths, secrets: &BTreeMap<String, String>) -> Result<Self> {
        Ok(Self {
            path: write_hosted_secret_file(paths, secrets)?,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the file now, before the guard goes out of scope.
    pub fn remove(self) {
        drop(self);
    }
}

impl Drop for HostedSecretFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn write_hosted_secret_file(
    paths: &RepoboxPaths,
    secrets: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    ensure_from_dict_keys(secrets)?;
    let directory = hosted_secret_directory(paths);
    fs::create_dir_all(&directory).map_err(secret_file_io)?;
    // The bundle is plaintext; the directory listing should not be world
    // readable either. Applied after creation so a pre-existing directory is
    // tightened too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    }
    let path = directory.join(format!("secrets-{}.json", Uuid::new_v4()));
    let bytes = serde_json::to_vec(secrets).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_secret_encode_failed",
            error.to_string(),
        )
    })?;
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        let mut file = options.open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    if written.is_err() {
        let _ = fs::remove_file(&path);
    }
    written.map_err(secret_file_io)?;
    Ok(path)
}

fn secret_file_io(error: std::io::Error) -> RepoboxError {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        StackErrorCode::HostedRecordPermission.error(format!(
            "could not write the hosted Modal secret file with mode 0600: {error}"
        ))
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HostedSecretFile, SECRET_ALLOWLIST, STALE_SECRET_FILE_AGE, compose_sandbox_env,
        env_ref_name, hosted_frontend_root, hosted_secret_directory, insert_database_url,
        is_denied_secret, overlay_secret_allowlist, refuse_frontend_npmrc, refuse_npmrc_tree,
        sweep_stale_hosted_secret_files, write_hosted_secret_file,
    };
    use crate::supervisor::{
        SUPERVISOR_CONTROL_NAMES, SUPERVISOR_DB_POSTGRES, SupervisorContract,
        supervisor_control_env,
    };
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::stack_errors::StackErrorCode;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn names_only(bundle: &BTreeMap<String, String>) -> Vec<&str> {
        bundle.keys().map(String::as_str).collect()
    }

    fn python3() -> Command {
        let mut command = Command::new("python3");
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        command
    }

    /// Import a python module by path and dump the named sets as sorted JSON.
    fn python_name_sets(script: &Path, sets: &[&str]) -> serde_json::Value {
        let program = format!(
            "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('dumped', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
sys.path.insert(0, str(__import__('pathlib').Path(sys.argv[1]).resolve().parent)); \
spec.loader.exec_module(module); \
print(json.dumps({{name: sorted(getattr(module, name)) for name in {sets:?}}}, \
separators=(',', ':'), sort_keys=True), end='')"
        );
        let output = python3()
            .args(["-c", &program, script.to_str().expect("utf-8 script path")])
            .output()
            .expect("python3 can dump the requested name sets");
        assert!(
            output.status.success(),
            "python name-set dump failed for {}: {}",
            script.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("python name-set json")
    }

    fn sorted_json(names: &[&str]) -> serde_json::Value {
        let mut names = names.to_vec();
        names.sort_unstable();
        serde_json::to_value(names).expect("serialize rust names")
    }

    #[test]
    fn rust_and_python_secret_allowlists_match() {
        let expected = serde_json::json!({
            "SECRET_ALLOWLIST": sorted_json(&SECRET_ALLOWLIST),
            "SUPERVISOR_CONTROL": sorted_json(&SUPERVISOR_CONTROL_NAMES),
        });
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for script in ["python/allowlist.py", "python/modal_sidecar.py"] {
            let dumped = python_name_sets(
                &manifest.join(script),
                &["SECRET_ALLOWLIST", "SUPERVISOR_CONTROL"],
            );
            assert_eq!(dumped, expected, "{script} drifted from the Rust constants");
        }
    }

    #[test]
    fn python_sidecar_from_dict_keeps_allowlist_and_database_url_only() {
        let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
        let output = python3()
            .args([
                "-c",
                "import importlib.util, json, sys; spec = importlib.util.spec_from_file_location('modal_sidecar', sys.argv[1]); module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module); names = ['NPM_TOKEN', 'DATABASE_URL', 'MODAL_TOKEN_SECRET', 'RAILWAY_TOKEN', 'UNRELATED', 'NEURA_MODAL_DB', 'MINIO_ROOT_PASSWORD', 'NEURA_SANDBOX_ERROR_DEMO']; print(json.dumps({name: module.accepted_from_dict(name) for name in names}, separators=(',', ':'), sort_keys=True), end='')",
                sidecar.to_str().expect("utf-8 sidecar path"),
            ])
            .output()
            .expect("python3 can evaluate sidecar accepted_from_dict");
        assert!(
            output.status.success(),
            "sidecar accepted_from_dict failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let accepted: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("sidecar accepted json");
        assert_eq!(
            accepted,
            serde_json::json!({
                "DATABASE_URL": true,
                "MINIO_ROOT_PASSWORD": true,
                "MODAL_TOKEN_SECRET": false,
                "NPM_TOKEN": true,
                "RAILWAY_TOKEN": false,
                "NEURA_MODAL_DB": true,
                "NEURA_SANDBOX_ERROR_DEMO": false,
                "UNRELATED": false
            })
        );
    }

    #[test]
    fn overlay_keeps_allowlisted_names_and_strips_deny_list() {
        let bundle = BTreeMap::from([
            (
                "WORKOS_API_KEY".to_owned(),
                "allowlisted-fixture".to_owned(),
            ),
            ("MODAL_TOKEN_ID".to_owned(), "denied-modal-id".to_owned()),
            (
                "MODAL_TOKEN_SECRET".to_owned(),
                "denied-modal-secret".to_owned(),
            ),
            (
                "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID".to_owned(),
                "denied-infisical-id".to_owned(),
            ),
            (
                "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET".to_owned(),
                "denied-infisical-secret".to_owned(),
            ),
            (
                "INFISICAL_CLIENT_ID".to_owned(),
                "denied-client-id".to_owned(),
            ),
            (
                "INFISICAL_CLIENT_SECRET".to_owned(),
                "denied-client-secret".to_owned(),
            ),
            (
                "INFISICAL_TOKEN".to_owned(),
                "denied-infisical-token".to_owned(),
            ),
            (
                "RAILWAY_TOKEN".to_owned(),
                "denied-railway-token".to_owned(),
            ),
            (
                "RAILWAY_API_TOKEN".to_owned(),
                "denied-railway-api".to_owned(),
            ),
            ("XATA_ORG_API_KEY".to_owned(), "denied-xata-org".to_owned()),
            (
                "DATABASE_URL".to_owned(),
                "postgres://bundle.example/db".to_owned(),
            ),
            ("UNRELATED".to_owned(), "dropped-fixture".to_owned()),
        ]);
        let overlay = overlay_secret_allowlist(&bundle);
        assert_eq!(names_only(&overlay), ["WORKOS_API_KEY"]);
        assert!(!overlay.keys().any(|name| is_denied_secret(name)));
        assert!(!overlay.contains_key("DATABASE_URL"));
    }

    #[test]
    fn database_url_may_enter_after_allowlist_overlay() {
        let mut overlay = overlay_secret_allowlist(&BTreeMap::from([(
            "NPM_TOKEN".to_owned(),
            "allowlisted-npm".to_owned(),
        )]));
        insert_database_url(
            &mut overlay,
            Some("postgres://after-overlay.example/db".to_owned()),
        )
        .expect("database url overlay");
        assert_eq!(names_only(&overlay), ["DATABASE_URL", "NPM_TOKEN"]);
    }

    #[test]
    fn from_dict_rejects_denied_names_even_if_forced() {
        let secrets = BTreeMap::from([(
            "MODAL_TOKEN_SECRET".to_owned(),
            "denied-modal-secret".to_owned(),
        )]);
        let error = insert_database_url(&mut secrets.clone(), None).unwrap_err();
        assert_eq!(
            error.code,
            StackErrorCode::HostedSecretNotAllowlisted.code()
        );
        assert!(!error.message.contains("denied-modal-secret"));
    }

    #[test]
    fn npmrc_env_ref_is_accepted_and_literals_are_refused() {
        assert_eq!(env_ref_name("${NPM_TOKEN}").as_deref(), Some("NPM_TOKEN"));
        assert_eq!(env_ref_name("literal-fixture-not-a-credential"), None);
        let directory = tempfile::tempdir().unwrap();
        let env_ref = directory.path().join("env-ref");
        fs::create_dir_all(&env_ref).unwrap();
        fs::write(
            env_ref.join(".npmrc"),
            "//npm.pkg.github.com/:_authToken=${NPM_TOKEN}\n",
        )
        .unwrap();
        refuse_frontend_npmrc(&env_ref).expect("env-ref npmrc");

        let literal = directory.path().join("literal");
        fs::create_dir_all(&literal).unwrap();
        fs::write(
            literal.join(".npmrc"),
            "//npm.pkg.github.com/:_authToken=literal-fixture-not-a-credential\n",
        )
        .unwrap();
        let error = refuse_frontend_npmrc(&literal).unwrap_err();
        assert_eq!(
            error.code,
            StackErrorCode::HostedNpmrcLiteralCredential.code()
        );
        assert!(!error.message.contains("literal-fixture-not-a-credential"));
    }

    #[test]
    fn npmrc_env_ref_outside_allowlist_is_not_allowlisted() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join(".npmrc"),
            "//registry.example.com/:_auth=${MODAL_TOKEN_SECRET}\n",
        )
        .unwrap();
        let error = refuse_frontend_npmrc(directory.path()).unwrap_err();
        assert_eq!(
            error.code,
            StackErrorCode::HostedSecretNotAllowlisted.code()
        );
        assert!(error.message.contains("MODAL_TOKEN_SECRET"));
        assert!(!error.message.contains("${"));
    }

    #[test]
    fn missing_npmrc_is_skipped() {
        let directory = tempfile::tempdir().unwrap();
        refuse_frontend_npmrc(directory.path()).expect("no npmrc");
    }

    #[test]
    fn nested_literal_npmrc_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("packages/pkg");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            nested.join(".npmrc"),
            "//npm.pkg.github.com/:_authToken=nested-literal-fixture\n",
        )
        .unwrap();
        let error = refuse_npmrc_tree(directory.path()).unwrap_err();
        assert_eq!(
            error.code,
            StackErrorCode::HostedNpmrcLiteralCredential.code()
        );
        assert!(!error.message.contains("nested-literal-fixture"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_npmrc_is_not_treated_as_absent() {
        let directory = tempfile::tempdir().unwrap();
        let npmrc = directory.path().join(".npmrc");
        fs::write(&npmrc, "//npm.pkg.github.com/:_authToken=should-not-skip\n").unwrap();
        fs::set_permissions(&npmrc, fs::Permissions::from_mode(0o000)).unwrap();
        let error = refuse_frontend_npmrc(directory.path()).unwrap_err();
        fs::set_permissions(&npmrc, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(error.code, StackErrorCode::HostedRecordPermission.code());
        assert!(!error.message.contains("should-not-skip"));
    }

    #[test]
    fn image_bake_copies_certified_ignore_patterns_and_skips_secrets() {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/image.py");
        let output = python3()
            .args([
                "-c",
                "import importlib.util, json, sys; spec = importlib.util.spec_from_file_location('image', sys.argv[1]); module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module); print(json.dumps({'ignore': module.IGNORE_PATTERNS, 'apt': list(module.APT_PACKAGES), 'pg': module.PG_MAJOR}, separators=(',', ':')), end='')",
                script.to_str().expect("utf-8 image path"),
            ])
            .output()
            .expect("python3 can load image.py");
        assert!(
            output.status.success(),
            "image.py import failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("image.py json");
        let ignore = parsed["ignore"]
            .as_array()
            .expect("ignore")
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>();
        assert!(ignore.contains(&"**/.modal-neura-sandbox*.json"));
        assert!(ignore.contains(&"**/.git/**"));
        assert!(ignore.contains(&"**/.env"));
        assert!(ignore.contains(&"**/.env.*"));
        assert!(ignore.contains(&"**/.aws/credentials"));
        assert!(ignore.contains(&"**/.netrc"));
        assert!(ignore.contains(&"**/credentials.json"));
        assert!(ignore.contains(&"**/.npmrc"));
        let apt = parsed["apt"]
            .as_array()
            .expect("apt")
            .iter()
            .filter_map(|value| value.as_str())
            .collect::<Vec<_>>();
        assert!(apt.contains(&"nginx"));
        assert!(apt.contains(&"redis-server"));
        assert_eq!(parsed["pg"], "18");
        let source = fs::read_to_string(&script).expect("read image.py");
        assert!(source.contains("/workspace/neura-frontend/.npmrc"));
        assert!(!source.contains("Secret.from_dict"));
        assert!(!source.contains("_authToken"));
        assert!(!source.contains("dev_login_url"));
    }

    #[test]
    fn frontend_root_prefers_env_then_member_then_sibling() {
        let checkout = PathBuf::from("/tmp/workspace/backend");
        assert_eq!(
            hosted_frontend_root(&checkout, None, None),
            PathBuf::from("/tmp/workspace/neura-frontend")
        );
        assert_eq!(
            hosted_frontend_root(
                &checkout,
                None,
                Some(PathBuf::from("../frontend-member").as_path())
            ),
            PathBuf::from("/tmp/workspace/backend/../frontend-member")
        );
        assert_eq!(
            hosted_frontend_root(
                &checkout,
                Some(PathBuf::from("/explicit/frontend").as_path()),
                Some(PathBuf::from("../ignored").as_path())
            ),
            PathBuf::from("/explicit/frontend")
        );
    }

    fn test_paths(directory: &std::path::Path) -> RepoboxPaths {
        RepoboxPaths {
            config_dir: directory.join("config"),
            state_dir: directory.join("state"),
            cache_dir: directory.join("cache"),
        }
    }

    #[test]
    fn compose_puts_the_supervisor_contract_beside_the_allowlisted_overlay() {
        let bundle = BTreeMap::from([
            ("WORKOS_API_KEY".to_owned(), "allowlisted-workos".to_owned()),
            (
                "SESSION_COOKIE_PASSWORD".to_owned(),
                "allowlisted-session".to_owned(),
            ),
            ("MODAL_TOKEN_ID".to_owned(), "denied-modal-id".to_owned()),
            ("UNRELATED".to_owned(), "dropped-fixture".to_owned()),
        ]);
        let control = supervisor_control_env(
            &SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES),
            None,
        );
        let environment = compose_sandbox_env(&bundle, &control).expect("compose sandbox env");
        assert_eq!(
            names_only(&environment),
            [
                "DEV_LOGIN_ENABLED",
                "DEV_LOGIN_SECRET",
                "MINIO_ROOT_PASSWORD",
                "MINIO_ROOT_USER",
                "NEURA_MODAL_DB",
                "NEURA_SANDBOX_DATA_MODE",
                "NEURA_SANDBOX_STACK",
                "SESSION_COOKIE_PASSWORD",
                "WORKOS_API_KEY",
            ]
        );
        assert_eq!(environment["NEURA_MODAL_DB"], "postgres");
        assert!(!environment.keys().any(|name| is_denied_secret(name)));
    }

    #[test]
    fn infisical_can_never_supply_a_supervisor_control_name() {
        let mut bundle = BTreeMap::from([("NPM_TOKEN".to_owned(), "allowlisted-npm".to_owned())]);
        for name in SUPERVISOR_CONTROL_NAMES {
            bundle.insert(name.to_owned(), format!("vault-supplied-{name}"));
        }
        let control = supervisor_control_env(
            &SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES),
            None,
        );
        let environment = compose_sandbox_env(&bundle, &control).expect("compose sandbox env");
        for name in SUPERVISOR_CONTROL_NAMES {
            assert_eq!(
                environment.get(name),
                control.get(name),
                "{name} must come from the launcher, not the secret store"
            );
        }
    }

    #[test]
    fn compose_refuses_a_control_map_carrying_an_unowned_name() {
        let control = BTreeMap::from([("WORKOS_API_KEY".to_owned(), "smuggled".to_owned())]);
        let error = compose_sandbox_env(&BTreeMap::new(), &control).unwrap_err();
        assert_eq!(
            error.code,
            StackErrorCode::HostedSecretNotAllowlisted.code()
        );
        assert!(error.message.contains("WORKOS_API_KEY"));
        assert!(!error.message.contains("smuggled"));
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_guard_removes_the_bundle_on_drop_and_tightens_the_directory() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        let secrets = BTreeMap::from([("NPM_TOKEN".to_owned(), "allowlisted-npm".to_owned())]);
        let path = {
            let guard = HostedSecretFile::write(&paths, &secrets).expect("write guarded bundle");
            let path = guard.path().to_path_buf();
            assert!(path.is_file());
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(hosted_secret_directory(&paths))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            path
        };
        assert!(!path.exists(), "the guard must unlink the bundle on drop");
    }

    #[test]
    fn stale_bundles_are_swept_and_fresh_ones_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        let secrets = BTreeMap::from([("NPM_TOKEN".to_owned(), "allowlisted-npm".to_owned())]);
        let fresh = write_hosted_secret_file(&paths, &secrets).expect("fresh bundle");
        // A launch whose sidecar is still starting up: inside the window, kept.
        let starting = write_hosted_secret_file(&paths, &secrets).expect("in-flight bundle");
        let stale = write_hosted_secret_file(&paths, &secrets).expect("stale bundle");
        let unrelated = hosted_secret_directory(&paths).join("keep-me.json");
        fs::write(&unrelated, "{}").unwrap();
        let now = std::time::SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&starting)
            .unwrap()
            .set_modified(now - (STALE_SECRET_FILE_AGE / 2))
            .unwrap();
        // Ten minutes: past the tightened bound, nowhere near the old hour.
        let ten_minutes_ago = now - std::time::Duration::from_mins(10);
        for path in [&stale, &unrelated] {
            let handle = fs::File::options().write(true).open(path).unwrap();
            handle.set_modified(ten_minutes_ago).unwrap();
        }
        assert_eq!(sweep_stale_hosted_secret_files(&paths), 1);
        assert!(fresh.is_file(), "an in-flight bundle must survive");
        assert!(
            starting.is_file(),
            "a bundle inside the spawn window must survive"
        );
        assert!(!stale.exists(), "an orphaned bundle must be swept");
        assert!(unrelated.is_file(), "only secrets-*.json is swept");
        let _ = fs::remove_file(&fresh);
        let _ = fs::remove_file(&starting);
    }

    #[test]
    fn sweeping_a_missing_directory_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            sweep_stale_hosted_secret_files(&test_paths(directory.path())),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_is_mode_0600_and_names_only_on_disk_keys() {
        let directory = tempfile::tempdir().unwrap();
        let paths = RepoboxPaths {
            config_dir: directory.path().join("config"),
            state_dir: directory.path().join("state"),
            cache_dir: directory.path().join("cache"),
        };
        let overlay = overlay_secret_allowlist(&BTreeMap::from([
            ("GITHUB_TOKEN".to_owned(), "allowlisted-github".to_owned()),
            ("MODAL_TOKEN_ID".to_owned(), "denied-modal-id".to_owned()),
        ]));
        let path = write_hosted_secret_file(&paths, &overlay).expect("write secret file");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let parsed: BTreeMap<String, String> =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(names_only(&parsed), ["GITHUB_TOKEN"]);
        assert!(path.starts_with(&paths.cache_dir));
    }
}
