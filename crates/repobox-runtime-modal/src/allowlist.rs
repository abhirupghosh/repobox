//! Modal's half of the secret allowlist: the drift tests that pin
//! `python/modal_sidecar.py` and `python/image.py` to the shared constants.
//!
//! The allowlist itself, the deny list, the ignore list, the `.npmrc`
//! refusals, the 0600 bundle and the orphan sweep are platform's rather than
//! Modal's and live in [`repobox_runtime_hosted`]. `allowlist.py` and
//! `ignore.py` moved there too, and neither Python script here carries a
//! fallback copy of their contents any more: the sidecar imports the shared
//! module or refuses, which is what makes silent drift impossible rather than
//! merely unlikely.

#[cfg(test)]
mod tests {
    use repobox_runtime_hosted::secrets::{DENY_EXACT, SECRET_ALLOWLIST};
    use repobox_runtime_hosted::supervisor::{SUPERVISOR_BOOT_NAMES, SUPERVISOR_CONTROL_NAMES};
    use std::fs;
    use std::io::BufRead;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn sorted_json(names: &[&str]) -> serde_json::Value {
        let mut names = names.to_vec();
        names.sort_unstable();
        serde_json::to_value(names).expect("serialize rust names")
    }

    /// The interpreter with the shared modules importable, exactly as the
    /// production sidecar gets them: `allowlist.py` and `ignore.py` live in
    /// `repobox-runtime-hosted/python` and neither script carries a fallback
    /// copy, so a test that did not set this would be testing a file that
    /// cannot be imported.
    fn python3() -> Command {
        let mut command = Command::new("python3");
        command.env("PYTHONDONTWRITEBYTECODE", "1").env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::SHARED_PYTHON_DIR,
        );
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

    /// One set of names, reached through the module every sidecar imports.
    ///
    /// The shared `allowlist.py` and the sidecar are checked with the same
    /// expectation, so a sidecar that somehow resolved a different module
    /// would disagree here rather than at a launch.
    #[test]
    fn rust_and_python_secret_allowlists_match() {
        let expected = serde_json::json!({
            "DENY_EXACT": sorted_json(&DENY_EXACT),
            "SECRET_ALLOWLIST": sorted_json(&SECRET_ALLOWLIST),
            "SUPERVISOR_CONTROL": sorted_json(&SUPERVISOR_CONTROL_NAMES),
            "SUPERVISOR_BOOT": sorted_json(&SUPERVISOR_BOOT_NAMES),
        });
        let scripts = [
            PathBuf::from(repobox_runtime_hosted::python::SHARED_PYTHON_DIR).join("allowlist.py"),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py"),
        ];
        for script in scripts {
            let dumped = python_name_sets(
                &script,
                &[
                    "DENY_EXACT",
                    "SECRET_ALLOWLIST",
                    "SUPERVISOR_CONTROL",
                    "SUPERVISOR_BOOT",
                ],
            );
            assert_eq!(
                dumped,
                expected,
                "{} drifted from the Rust constants",
                script.display()
            );
        }
    }

    /// The sidecar must load the **shared** module, and must refuse when it
    /// cannot — the deferral PR1 left open. Before this, a sidecar that could
    /// not import `allowlist` fell back to an inline copy and launched with
    /// whatever allowlist that copy happened to hold; the copy it replaced had
    /// already lost `VERCEL_AI_GATEWAY_API_KEY`.
    #[test]
    fn the_sidecar_refuses_rather_than_running_without_the_shared_allowlist() {
        let sidecar = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
        let source = fs::read_to_string(&sidecar).expect("read modal_sidecar.py");
        assert!(
            !source.contains("WORKOS_API_KEY"),
            "modal_sidecar.py must carry no inline copy of the allowlist"
        );

        let empty = tempfile::tempdir().expect("an import path with no allowlist module");
        let output = Command::new("python3")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONPATH", empty.path())
            .args([sidecar.to_str().expect("utf-8 sidecar path"), "terminate"])
            .output()
            .expect("python3 can run the sidecar");
        assert!(
            !output.status.success(),
            "a sidecar with no shared allowlist must refuse, not proceed"
        );
        let reported: serde_json::Value = serde_json::from_slice(
            output
                .stdout
                .lines()
                .next()
                .expect("a JSONL line")
                .expect("utf-8")
                .as_bytes(),
        )
        .expect("the refusal is structured");
        assert_eq!(reported["ok"], false);
        assert!(
            reported["error"]
                .as_str()
                .unwrap_or_default()
                .contains("shared hosted allowlist module"),
            "the refusal must name what was missing: {reported}"
        );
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
