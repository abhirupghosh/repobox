use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use uuid::Uuid;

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

pub fn ensure_from_dict_keys(secrets: &BTreeMap<String, String>) -> Result<()> {
    for name in secrets.keys() {
        if is_denied_secret(name) || (name != "DATABASE_URL" && !is_allowlisted(name)) {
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

pub fn write_hosted_secret_file(
    paths: &RepoboxPaths,
    secrets: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    ensure_from_dict_keys(secrets)?;
    let directory = paths.cache_dir.join("hosted/modal");
    fs::create_dir_all(&directory).map_err(secret_file_io)?;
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
        SECRET_ALLOWLIST, env_ref_name, hosted_frontend_root, insert_database_url,
        is_denied_secret, overlay_secret_allowlist, refuse_frontend_npmrc, refuse_npmrc_tree,
        write_hosted_secret_file,
    };
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::stack_errors::StackErrorCode;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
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

    fn quoted_python_set_names(source: &str) -> Vec<String> {
        let mut names = source
            .lines()
            .filter_map(|line| {
                let line = line.trim().trim_end_matches(',');
                let name = line.strip_prefix('"')?.strip_suffix('"')?;
                name.chars()
                    .all(|character| {
                        character == '_'
                            || character.is_ascii_uppercase()
                            || character.is_ascii_digit()
                    })
                    .then(|| name.to_owned())
            })
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    #[test]
    fn rust_and_python_secret_allowlists_match() {
        let mut names = SECRET_ALLOWLIST.to_vec();
        names.sort_unstable();
        let rust = serde_json::to_string(&names).expect("serialize rust allowlist");
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/allowlist.py");
        let python_source = fs::read_to_string(&script).expect("read python/allowlist.py");
        let python = serde_json::to_string(&quoted_python_set_names(&python_source))
            .expect("serialize python allowlist");
        assert_eq!(python, rust);

        let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
        let sidecar_output = python3()
            .args([
                "-c",
                "import importlib.util, json, sys; spec = importlib.util.spec_from_file_location('modal_sidecar', sys.argv[1]); module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module); print(json.dumps(sorted(module.SECRET_ALLOWLIST), separators=(',', ':')), end='')",
                sidecar.to_str().expect("utf-8 sidecar path"),
            ])
            .output()
            .expect("python3 can dump sidecar SECRET_ALLOWLIST");
        assert!(
            sidecar_output.status.success(),
            "sidecar allowlist dump failed: {}",
            String::from_utf8_lossy(&sidecar_output.stderr)
        );
        let sidecar_json =
            String::from_utf8(sidecar_output.stdout).expect("utf-8 sidecar allowlist json");
        assert_eq!(sidecar_json, rust);
    }

    #[test]
    fn python_sidecar_from_dict_keeps_allowlist_and_database_url_only() {
        let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
        let output = python3()
            .args([
                "-c",
                "import importlib.util, json, sys; spec = importlib.util.spec_from_file_location('modal_sidecar', sys.argv[1]); module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module); names = ['NPM_TOKEN', 'DATABASE_URL', 'MODAL_TOKEN_SECRET', 'RAILWAY_TOKEN', 'UNRELATED']; print(json.dumps({name: module.accepted_from_dict(name) for name in names}, separators=(',', ':'), sort_keys=True), end='')",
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
                "MODAL_TOKEN_SECRET": false,
                "NPM_TOKEN": true,
                "RAILWAY_TOKEN": false,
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
