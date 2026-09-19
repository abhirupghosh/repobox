//! Modal's half of the secret allowlist: the drift tests that pin
//! `python/allowlist.py` and `python/modal_sidecar.py` to the Rust constants.
//!
//! The allowlist itself, the deny list, the `.npmrc` refusals, the 0600 bundle
//! and the orphan sweep are platform's rather than Modal's and live in
//! [`repobox_runtime_hosted::secrets`]. The two Python files stay here in PR1:
//! `modal_sidecar.py` imports `allowlist` as a sibling module, so moving the
//! script out of this crate's `python/` directory would silently drop it onto
//! its inline fallback copy. PR4 moves both and re-points the import.

#[cfg(test)]
mod tests {
    use repobox_runtime_hosted::secrets::SECRET_ALLOWLIST;
    use repobox_runtime_hosted::supervisor::SUPERVISOR_CONTROL_NAMES;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn sorted_json(names: &[&str]) -> serde_json::Value {
        let mut names = names.to_vec();
        names.sort_unstable();
        serde_json::to_value(names).expect("serialize rust names")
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
}
