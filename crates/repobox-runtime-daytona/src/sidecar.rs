//! Daytona's sidecar: the [`SidecarSpec`] that aims the shared transport at
//! `python/daytona_sidecar.py`, and thin wrappers so the rest of this crate
//! calls `invoke(verb, …)` rather than threading the spec by hand.
//!
//! The transport itself — process group, deadlines, line caps, JSONL framing —
//! and the redactor live in `repobox-runtime-hosted`.

use std::path::Path;
use std::time::Duration;

use repobox_core::Result;
use repobox_runtime_hosted::sidecar::{self, SidecarSpec};

const SIDECAR_PATH_ENV: &str = "REPOBOX_DAYTONA_SIDECAR";
const EMBEDDED_SIDECAR: &str = include_str!("../python/daytona_sidecar.py");
const EMBEDDED_EXTRAS: &[(&str, &str)] = &[
    (
        "browser_sidecar.py",
        include_str!("../python/browser_sidecar.py"),
    ),
    ("worker.cjs", include_str!("../browser/worker.cjs")),
    ("package.json", include_str!("../browser/package.json")),
    (
        "package-lock.json",
        include_str!("../browser/package-lock.json"),
    ),
    (
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[0].0,
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[0].1,
    ),
    (
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[1].0,
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[1].1,
    ),
];

/// Operator override for the sidecar deadline, in whole seconds.
const SIDECAR_TIMEOUT_ENV: &str = "REPOBOX_DAYTONA_SIDECAR_TIMEOUT_SECONDS";
/// Operator override for the *remote* command's budget, in whole seconds.
/// Its own variable because a shared one would make a launch budget cap a test
/// suite: an operator who raised the create deadline for a cold snapshot pull
/// has said nothing about how long a caller's command may run.
const EXEC_TIMEOUT_ENV: &str = "REPOBOX_DAYTONA_EXEC_TIMEOUT_SECONDS";

/// The credential this runtime refuses to start without.
///
/// Read from the process environment only. The sidecar passes an explicit
/// `DaytonaConfig` precisely so the SDK never reads it from a `.env` in a
/// developer's worktree, and it is on the shared deny list so it never travels
/// into a sandbox.
pub const API_KEY_ENV: &str = "DAYTONA_API_KEY";

/// Everything the shared transport needs in order to be Daytona's.
pub const DAYTONA_SIDECAR: SidecarSpec = SidecarSpec {
    label: "Daytona",
    path_env: SIDECAR_PATH_ENV,
    timeout_env: SIDECAR_TIMEOUT_ENV,
    exec_timeout_env: EXEC_TIMEOUT_ENV,
    // Two distributions, comma-separated in the single `--with` value `uv`
    // accepts: `daytona` drives the control plane and `boto3` is the object
    // client `dump_fetch` reads R2 with. Unpinned, like `daytona` beside it —
    // the pin that matters for a sandbox is the snapshot tag, and pinning one
    // of the two here while the other floats would be a pin nobody maintains.
    package: "daytona,boto3",
    python_version: "3.12",
    script_file_name: "daytona_sidecar.py",
    script_stem: "daytona_sidecar",
    source_python_dir: concat!(env!("CARGO_MANIFEST_DIR"), "/python"),
    cache_dir_name: "daytona-sidecar",
    embedded_script: EMBEDDED_SIDECAR,
    // `allowlist.py` and `ignore.py` are the shared modules the sidecar
    // imports, written beside the materialized script so a packaged install —
    // where `repobox-runtime-hosted/python` does not exist to be put on
    // PYTHONPATH — resolves the same modules rather than an inline copy. There
    // is no inline copy to resolve.
    embedded_extras: EMBEDDED_EXTRAS,
};

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    sidecar::invoke(&DAYTONA_SIDECAR, verb, request).await
}

pub async fn invoke_within(
    verb: &str,
    request: &serde_json::Value,
    deadline: Duration,
) -> Result<serde_json::Value> {
    sidecar::invoke_within(&DAYTONA_SIDECAR, verb, request, deadline).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    sidecar::invoke_with_secret_file(&DAYTONA_SIDECAR, verb, request, secret_file).await
}

/// A verb that needs names in the sidecar's **own process environment**.
///
/// `dump_fetch` only. The six `REPOBOX_R2_*` keys reach the object client
/// through `os.environ` and never through the request, which is what keeps a
/// bucket-scoped credential out of every event, record and log line this
/// runtime writes.
pub async fn invoke_with_environment(
    verb: &str,
    request: &serde_json::Value,
    environment: &std::collections::BTreeMap<String, String>,
    deadline: Duration,
) -> Result<serde_json::Value> {
    sidecar::invoke_with_environment(&DAYTONA_SIDECAR, verb, request, None, environment, deadline)
        .await
}

/// A secret-bearing verb under a deadline of the caller's choosing.
///
/// `supervisor_start` needs both halves: it is the only verb that hands the
/// sandbox a credential bundle, and it must not inherit the control-plane
/// deadline, which is sized for a cold snapshot pull rather than for two
/// toolbox round trips.
pub async fn invoke_with_secret_file_within(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    deadline: Duration,
) -> Result<serde_json::Value> {
    sidecar::invoke_with_secret_file_within(&DAYTONA_SIDECAR, verb, request, secret_file, deadline)
        .await
}

/// Drive a verb that answers with a JSONL **stream** rather than one line.
///
/// `exec` and `logs` are the only two. The transport — process group, line
/// bounds, deadline arithmetic, and the stdin-close cancel channel — is the
/// shared one; nothing about it is Daytona's.
pub async fn invoke_streaming<F, C>(
    verb: &str,
    request: &serde_json::Value,
    keep_stdin_open: bool,
    deadline: Option<Duration>,
    interrupt: C,
    on_event: F,
) -> Result<sidecar::StreamOutcome>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
    C: std::future::Future<Output = ()>,
{
    sidecar::invoke_streaming(
        &DAYTONA_SIDECAR,
        verb,
        request,
        keep_stdin_open,
        deadline,
        interrupt,
        on_event,
    )
    .await
}

/// The budget handed to the *remote* command for `exec`.
pub fn exec_remote_timeout_seconds() -> u64 {
    sidecar::exec_remote_timeout_seconds(&DAYTONA_SIDECAR)
}

/// How long the sidecar may run before the child is killed and the call fails.
pub fn sidecar_deadline(verb: &str) -> Duration {
    sidecar::sidecar_deadline(&DAYTONA_SIDECAR, verb)
}

/// The bound a read surface's liveness poll runs under.
pub fn status_liveness_deadline() -> Duration {
    sidecar::status_liveness_deadline(&DAYTONA_SIDECAR)
}

/// A verb's `data` object, or the whole response for a sidecar that answered
/// in the flat shape.
///
/// One reader, so no call site has to remember which verbs wrap their answer.
pub fn payload(response: &serde_json::Value) -> &serde_json::Value {
    response.get("data").unwrap_or(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Daytona's overrides must not be Modal's: an operator who raised the
    /// Modal launch budget for a cold bake has said nothing about Daytona, and
    /// a shared variable would silently move both.
    #[test]
    fn every_override_variable_is_daytonas_own() {
        for name in [
            SIDECAR_PATH_ENV,
            SIDECAR_TIMEOUT_ENV,
            EXEC_TIMEOUT_ENV,
            API_KEY_ENV,
        ] {
            assert!(
                name.contains("DAYTONA"),
                "{name} must name Daytona, not a shared or Modal variable"
            );
        }
        assert_eq!(
            DAYTONA_SIDECAR.package, "daytona,boto3",
            "`dump_fetch` needs an object client, and `uv run --with` takes the \
             two distributions as one comma-separated value"
        );
        assert_eq!(DAYTONA_SIDECAR.script_file_name, "daytona_sidecar.py");
    }

    #[test]
    fn payload_reads_the_wrapped_and_the_flat_shape() {
        assert_eq!(
            payload(&serde_json::json!({"data": {"sandbox_id": "sb-1"}}))["sandbox_id"],
            "sb-1"
        );
        assert_eq!(
            payload(&serde_json::json!({"sandbox_id": "sb-1"}))["sandbox_id"],
            "sb-1"
        );
    }
}
