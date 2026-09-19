//! The Python modules every hosted sidecar imports, and how they are found.
//!
//! `allowlist.py` and `ignore.py` are the Python halves of
//! [`crate::secrets`]'s and [`crate::ignore`]'s constants. They live here, not
//! beside one provider's sidecar, because a second provider importing a copy
//! is how the next correction lands on one of them.
//!
//! A sidecar reaches them two ways, and both are needed. In a source checkout
//! [`SHARED_PYTHON_DIR`] exists and is put on the sidecar's `PYTHONPATH`. In a
//! packaged install it does not, so [`SHARED_PYTHON_FILES`] is written beside
//! the materialized sidecar script, where Python's own `sys.path[0]` finds it.
//! Neither path is a fallback *copy*: a sidecar that cannot import the shared
//! module fails rather than substituting its own idea of the allowlist.

/// `python/allowlist.py`, embedded for a packaged install.
pub const ALLOWLIST_PY: &str = include_str!("../python/allowlist.py");
/// `python/ignore.py`, embedded for a packaged install.
pub const IGNORE_PY: &str = include_str!("../python/ignore.py");

/// This crate's `python/` directory, preferred when it exists.
pub const SHARED_PYTHON_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/python");

/// Every shared module, as `(file name, source)`, for a sidecar spec's
/// `embedded_extras`.
pub const SHARED_PYTHON_FILES: [(&str, &str); 2] =
    [("allowlist.py", ALLOWLIST_PY), ("ignore.py", IGNORE_PY)];

/// A `PYTHONPATH` carrying a fake-SDK stub directory **and** the shared
/// modules. Replacing the variable with the stub alone would hide the sidecar
/// behind its own missing-allowlist refusal, which is a real failure the test
/// is not trying to provoke.
pub fn python_path_with_shared(stub: &std::path::Path) -> std::ffi::OsString {
    std::env::join_paths([
        stub.to_path_buf(),
        std::path::PathBuf::from(crate::python::SHARED_PYTHON_DIR),
    ])
    .expect("join a python path")
}

#[cfg(test)]
pub(crate) const ALLOWLIST_MODULE: &str = "allowlist.py";
#[cfg(test)]
pub(crate) const IGNORE_MODULE: &str = "ignore.py";

/// Import one shared module with the real interpreter and return a name's
/// value as JSON.
///
/// The drift tests execute the Python rather than parsing it: a test that
/// reads the source with a regex passes on a file the interpreter would refuse
/// to import, which is the failure mode these pairs exist to prevent.
#[cfg(test)]
pub(crate) fn dump_python_value(module_file: &str, name: &str) -> serde_json::Value {
    use std::path::PathBuf;
    use std::process::Command;

    let script = PathBuf::from(SHARED_PYTHON_DIR).join(module_file);
    let program = format!(
        "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('dumped', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
spec.loader.exec_module(module); \
value = getattr(module, {name:?}); \
print(json.dumps(sorted(value) if isinstance(value, (set, frozenset)) else value, \
separators=(',', ':')), end='')"
    );
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .args(["-c", &program, script.to_str().expect("utf-8 script path")])
        .output()
        .expect("python3 can import the shared module");
    assert!(
        output.status.success(),
        "importing {} failed: {}",
        script.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("shared module json")
}
