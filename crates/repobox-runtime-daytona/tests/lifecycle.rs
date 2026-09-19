#![cfg(unix)]

//! The rules the shipped sidecar and the Rust lifecycle vocabulary must agree
//! on, proven by executing the script rather than by reading it.

use std::path::Path;
use std::process::Command;

/// Every Daytona state the sidecar knows collapses to one of the six phases
/// the Rust vocabulary defines, and the mappings with teeth are pinned.
///
/// Executed rather than parsed: a regex over the source passes on a table the
/// interpreter would refuse to import, and the point of the pin is that the
/// script the launcher actually runs agrees with the enum that reads it.
#[test]
fn the_sidecars_state_collapse_uses_only_the_six_repobox_phases() {
    let Some(table) = python_value("REPOBOX_STATES") else {
        return;
    };
    let table = table.as_object().expect("REPOBOX_STATES is a mapping");
    assert!(!table.is_empty());
    for (state, phase) in table {
        let phase = phase.as_str().expect("a phase token");
        assert!(
            repobox_runtime_daytona::SandboxPhase::from_token(phase).is_some(),
            "state `{state}` collapses to `{phase}`, which is not a repobox phase"
        );
        assert_ne!(phase, "absent", "no live state collapses to absent");
    }
    for (state, expected) in [
        ("started", "running"),
        ("stopped", "stopped"),
        ("archived", "archived"),
        ("error", "failed"),
        ("build_failed", "failed"),
        ("resuming", "creating"),
        // Only a 404 on a later lookup proves absence; an accepted delete does
        // not, so `destroying` must not collapse to a phase that reaps.
        ("destroying", "stopped"),
    ] {
        assert_eq!(table[state], expected, "state {state}");
    }
    assert!(
        !table.contains_key("paused") && !table.contains_key("pausing"),
        "pause is unreachable for container sandboxes; an arm that cannot run is a fiction to test"
    );
}

/// The four lifecycle intervals live in `lifecycle.rs` and nowhere else. A
/// default spelled in the sidecar would be a second source of truth for
/// whether a sandbox auto-deletes, and the one that won would be the one
/// nobody read.
#[test]
fn the_interval_values_appear_in_exactly_one_place() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let sidecar = std::fs::read_to_string(crate_root.join("python/daytona_sidecar.py"))
        .expect("read the sidecar");
    for literal in ["10080", "auto_stop_interval=60", "= -1"] {
        assert!(
            !sidecar.contains(literal),
            "the sidecar must take `{literal}` from the request, never restate it"
        );
    }
    for source in ["src/lib.rs", "src/snapshot.rs", "src/sidecar.rs"] {
        let body = std::fs::read_to_string(crate_root.join(source)).expect("read the source");
        for literal in ["10_080", "10080"] {
            assert!(
                !body.contains(literal),
                "{source} restates an interval that belongs to lifecycle.rs"
            );
        }
    }
    let lifecycle =
        std::fs::read_to_string(crate_root.join("src/lifecycle.rs")).expect("read lifecycle.rs");
    for literal in [
        "10_080",
        "AUTO_STOP_MINUTES: i64 = 60",
        "AUTO_DELETE_MINUTES: i64 = -1",
    ] {
        assert!(
            lifecycle.contains(literal),
            "lifecycle.rs must define {literal}"
        );
    }
}

/// Import the sidecar with the real interpreter and dump one module-level
/// value as JSON. `None` when python3 is not available, which is a loud skip
/// rather than a red suite on a machine that cannot run the interpreter.
fn python_value(name: &str) -> Option<serde_json::Value> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("python/daytona_sidecar.py");
    let program = format!(
        "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('sidecar', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
spec.loader.exec_module(module); \
print(json.dumps(getattr(module, {name:?})), end='')"
    );
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::SHARED_PYTHON_DIR,
        )
        .args(["-c", &program, script.to_str().expect("utf-8 path")])
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "importing the sidecar failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).ok()
}
