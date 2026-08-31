use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};

use crate::record::recorded_launch_ids;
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
///
/// WIRING GAP: this has no production call site. It is the injection half of
/// ADR 0001 §4's `--branch postgres` (host Xata) path, whose other half — the
/// host-side Xata fork, `NEURA_MODAL_DB=xata` injection, and ADR §9
/// owned/cleanup semantics — was never written. Until that lands,
/// `--hosted modal --branch postgres` fails closed with
/// `hosted_branch_unsupported` at plan time, so nothing can reach this
/// function. Kept (rather than deleted) because it is the tested contract the
/// Xata increment must call: `DATABASE_URL` is the one name allowed past the
/// allowlist, and only after the overlay.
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

const SECRET_FILE_PREFIX: &str = "secrets-";
const SECRET_FILE_SUFFIX: &str = ".json";

/// Age past which a bundle *whose launch left no record* is debris.
///
/// Age alone is not an ownership signal. The sidecar reads and unlinks the
/// file at the top of `create` (`python/modal_sidecar.py` `load_secret_dict`),
/// but the window before that is the sidecar's spawn time, and a slow `uv`
/// resolve or a cold bake can genuinely reach minutes — so any wall-clock
/// bound that reaps a live bundle is only a question of how loaded the machine
/// is. The hosted cache directory is shared by every workspace and every
/// checkout while the checkout lock is per checkout, so the bundle a bound
/// like that deletes belongs to *another* launch, which then fails in
/// `load_secret_dict` on a path that no longer exists.
///
/// Ownership is what decides, and the launch's hosted record carries it. This
/// threshold is the secondary guard, and it covers the two cases no record
/// can: a bundle written by a repobox old enough to have named it randomly,
/// and the moment on the failure path after `delete_hosted_record` and before
/// the guard's `unlink`.
const ORPHAN_SECRET_FILE_AGE: Duration = Duration::from_mins(5);

/// Remove plaintext bundles whose owning launch is provably gone.
///
/// Every in-process deletion path needs the repobox process to survive; a
/// `SIGKILL` between the write and the sidecar's unlink defeats all of them,
/// and this pass is the backstop for exactly that. It is not the primary
/// cleanup — the success path and the RAII guard are — so it errs toward
/// keeping a file: a bundle is deleted only when its launch id has no hosted
/// record anywhere on the machine **and** it is older than
/// `ORPHAN_SECRET_FILE_AGE`. Best effort by construction: a sweep failure must
/// never fail a launch.
pub fn sweep_orphaned_hosted_secret_files(paths: &RepoboxPaths) -> usize {
    let directory = hosted_secret_directory(paths);
    let Ok(entries) = fs::read_dir(&directory) else {
        return 0;
    };
    // The candidate list is taken before the records are read, and that order
    // is load-bearing. A launch writes its record before its bundle, so a
    // bundle already listed here had its record written earlier still, and the
    // read below is guaranteed to see it. Reading records first would leave
    // room for a launch to slip its whole record-then-bundle sequence into the
    // gap and be reaped as an orphan.
    let candidates: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let launch_id = bundle_launch_id(entry.file_name().to_str()?)?.to_owned();
            Some((entry.path(), launch_id))
        })
        .collect();
    let Some(recorded) = recorded_launch_ids(paths) else {
        return 0;
    };
    let mut swept = 0;
    for (path, launch_id) in candidates {
        if recorded.contains(&launch_id) {
            continue;
        }
        let orphaned = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                SystemTime::now()
                    .duration_since(modified)
                    .is_ok_and(|age| age >= ORPHAN_SECRET_FILE_AGE)
            });
        if orphaned && fs::remove_file(&path).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// The launch id a bundle filename carries, or `None` if it is not a bundle.
fn bundle_launch_id(name: &str) -> Option<&str> {
    name.strip_prefix(SECRET_FILE_PREFIX)?
        .strip_suffix(SECRET_FILE_SUFFIX)
        .filter(|launch_id| !launch_id.is_empty())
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
    ///
    /// `launch_id` must be the id of the launch whose hosted record is already
    /// on disk: it names the file, and it is the only thing that lets a
    /// concurrent checkout's sweep tell this live bundle from debris.
    pub fn write(
        paths: &RepoboxPaths,
        launch_id: &str,
        secrets: &BTreeMap<String, String>,
    ) -> Result<Self> {
        Ok(Self {
            path: write_hosted_secret_file(paths, launch_id, secrets)?,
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
    launch_id: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    ensure_from_dict_keys(secrets)?;
    let file_name = secret_file_name(launch_id)?;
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
    let path = directory.join(file_name);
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

/// `secrets-<launch id>.json`, refusing a launch id that is not one component.
///
/// The id is a UUID everywhere in this crate. Refusing anything outside
/// `[A-Za-z0-9-]` keeps the bundle inside the hosted directory whatever a
/// future caller passes, and keeps the name round-trippable back to the record
/// the sweep reads ownership from.
fn secret_file_name(launch_id: &str) -> Result<String> {
    if launch_id.is_empty()
        || !launch_id
            .chars()
            .all(|character| character == '-' || character.is_ascii_alphanumeric())
    {
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_secret_launch_id_invalid",
            "the hosted secret bundle needs a launch id of ASCII letters, digits, and dashes",
        ));
    }
    Ok(format!(
        "{SECRET_FILE_PREFIX}{launch_id}{SECRET_FILE_SUFFIX}"
    ))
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
        HostedSecretFile, ORPHAN_SECRET_FILE_AGE, SECRET_ALLOWLIST, compose_sandbox_env,
        env_ref_name, hosted_frontend_root, hosted_secret_directory, insert_database_url,
        is_denied_secret, overlay_secret_allowlist, refuse_frontend_npmrc, refuse_npmrc_tree,
        sweep_orphaned_hosted_secret_files, write_hosted_secret_file,
    };
    use crate::record::{HostedRecord, record_path, write_hosted_record};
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
    use std::time::{Duration, SystemTime};
    use uuid::Uuid;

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
            let guard = HostedSecretFile::write(&paths, "launch-a", &secrets)
                .expect("write guarded bundle");
            let path = guard.path().to_path_buf();
            assert!(path.is_file());
            assert_eq!(
                path.file_name().unwrap(),
                "secrets-launch-a.json",
                "the bundle name must carry the launch id the sweep reads ownership from"
            );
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

    fn test_secrets() -> BTreeMap<String, String> {
        BTreeMap::from([("NPM_TOKEN".to_owned(), "allowlisted-npm".to_owned())])
    }

    /// Give `launch_id` the hosted record a live launch writes before its
    /// bundle, in `workspace`'s own state directory.
    fn record_launch(paths: &RepoboxPaths, workspace: Uuid, environment: &str, launch_id: &str) {
        let record = HostedRecord::reservation(format!("rbx-{launch_id}"), workspace, environment);
        write_hosted_record(
            &record_path(paths, workspace, environment, launch_id),
            &record,
        )
        .expect("write hosted record");
    }

    fn backdate(path: &Path, age: Duration) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    /// The regression: a second checkout's `stack up` must not reap a live
    /// launch's plaintext just because that launch has been slow.
    ///
    /// Two checkouts share one hosted cache directory but hold different
    /// checkout locks, so the sweeping process has no lock-based way to see the
    /// other launch. Its record is the signal, and it holds however long the
    /// bake or the `uv` resolve takes.
    #[test]
    fn a_recorded_launchs_bundle_survives_a_sweep_from_another_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        let secrets = test_secrets();
        let neighbour = Uuid::new_v4();

        // A concurrent launch whose sidecar is still spawning.
        let starting = write_hosted_secret_file(&paths, "launch-starting", &secrets).unwrap();
        record_launch(&paths, neighbour, "wt-7", "launch-starting");
        // A concurrent launch far past the age threshold and still alive.
        let baking = write_hosted_secret_file(&paths, "launch-baking", &secrets).unwrap();
        record_launch(&paths, neighbour, "wt-7", "launch-baking");
        backdate(&baking, ORPHAN_SECRET_FILE_AGE * 6);
        // Record already deleted on a failure path, guard about to unlink: the
        // age threshold is what keeps this one out of the sweep's hands.
        let unwinding = write_hosted_secret_file(&paths, "launch-unwinding", &secrets).unwrap();
        // A `SIGKILL`ed launch: no record, well past the threshold.
        let orphan = write_hosted_secret_file(&paths, "launch-orphan", &secrets).unwrap();
        backdate(&orphan, ORPHAN_SECRET_FILE_AGE * 6);
        // Not a bundle at all.
        let unrelated = hosted_secret_directory(&paths).join("keep-me.json");
        fs::write(&unrelated, "{}").unwrap();
        backdate(&unrelated, ORPHAN_SECRET_FILE_AGE * 6);

        assert_eq!(sweep_orphaned_hosted_secret_files(&paths), 1);
        assert!(
            starting.is_file(),
            "a recorded launch inside the window must survive"
        );
        assert!(
            baking.is_file(),
            "a recorded launch must survive at any age; ownership outranks the clock"
        );
        assert!(
            unwinding.is_file(),
            "a record-less bundle inside the window must survive"
        );
        assert!(!orphan.exists(), "a record-less orphan must be swept");
        assert!(unrelated.is_file(), "only secrets-*.json is swept");
    }

    /// The record lives under the *launching* workspace, which is not the
    /// sweeping process's own; a per-environment listing would miss it.
    #[test]
    fn ownership_is_read_across_every_workspace_and_environment() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        let secrets = test_secrets();
        let mine = write_hosted_secret_file(&paths, "launch-mine", &secrets).unwrap();
        let theirs = write_hosted_secret_file(&paths, "launch-theirs", &secrets).unwrap();
        for path in [&mine, &theirs] {
            backdate(path, ORPHAN_SECRET_FILE_AGE * 2);
        }
        record_launch(&paths, Uuid::new_v4(), "feature/wt-8", "launch-theirs");

        assert_eq!(sweep_orphaned_hosted_secret_files(&paths), 1);
        assert!(!mine.exists());
        assert!(
            theirs.is_file(),
            "a record in another workspace environment still proves ownership"
        );
    }

    /// An unreadable record tree is not an empty one. If ownership cannot be
    /// established, nothing is deleted.
    #[test]
    fn an_unreadable_record_tree_sweeps_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        let orphan =
            write_hosted_secret_file(&paths, "launch-orphan", &test_secrets()).expect("bundle");
        backdate(&orphan, ORPHAN_SECRET_FILE_AGE * 6);
        // A plain file where the workspace tree belongs: reading it fails with
        // something other than "absent", which must poison the whole pass.
        fs::create_dir_all(&paths.state_dir).unwrap();
        fs::write(paths.state_dir.join("workspaces"), "not a directory").unwrap();

        assert_eq!(sweep_orphaned_hosted_secret_files(&paths), 0);
        assert!(orphan.is_file(), "ownership unknown means keep the bundle");
    }

    #[test]
    fn sweeping_a_missing_directory_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            sweep_orphaned_hosted_secret_files(&test_paths(directory.path())),
            0
        );
    }

    #[test]
    fn a_launch_id_that_is_not_one_path_component_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let paths = test_paths(directory.path());
        for launch_id in ["", "../escape", "with/slash", "with space"] {
            let error = write_hosted_secret_file(&paths, launch_id, &test_secrets())
                .expect_err("the launch id must name exactly one file in the hosted directory");
            assert_eq!(error.code, "hosted_secret_launch_id_invalid");
        }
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
        let path =
            write_hosted_secret_file(&paths, "launch-a", &overlay).expect("write secret file");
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
