//! Snapshot **resolution** by name. PR5 never builds one (PR10 does).
//!
//! Two refusals, deliberately distinct. A snapshot that is absent has to be
//! built; a snapshot Daytona deactivated after two weeks of disuse has to be
//! re-activated, and its contents are intact. One code for both would send an
//! agent to rebuild 2 GB it already has.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

/// The snapshot `stack up --runtime daytona` creates from unless overridden.
///
/// Named and pinned rather than resolved by prefix: the image this tag was
/// built from is in `crates/repobox-runtime-daytona/image/`, and a launch that
/// silently followed a newer tag would boot a supervisor contract nobody in
/// this build has read. `--snapshot` and PR10's tag ladder are how a newer one
/// gets selected.
pub const DEFAULT_SNAPSHOT: &str = "neura-base-20260919-2";

/// Operator override for [`DEFAULT_SNAPSHOT`].
pub const SNAPSHOT_ENV: &str = "REPOBOX_DAYTONA_SNAPSHOT";

/// The snapshot name this launch resolves against.
pub fn configured_snapshot() -> String {
    std::env::var(SNAPSHOT_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SNAPSHOT.to_owned())
}

/// Turn a `snapshot_resolve` response into the name `create` may use.
///
/// `Ok` only for a snapshot that exists **and** is `active`: Daytona refuses to
/// create from an inactive snapshot, and discovering that inside `create` costs
/// a 45-minute budget and reports the control plane's own wording instead of a
/// named action.
pub fn resolved_name(requested: &str, response: &serde_json::Value) -> Result<String> {
    let data = response.get("data").unwrap_or(response);
    let found = data
        .get("found")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let name = data
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(requested);
    if !found {
        return Err(StackErrorCode::HostedSnapshotMissing.error(format!(
            "no Daytona snapshot named `{requested}` exists on this account"
        )));
    }
    let state = data
        .get("state")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if state != "active" {
        return Err(StackErrorCode::HostedSnapshotInactive.error(format!(
            "Daytona snapshot `{name}` is `{state}`, not `active`; Daytona deactivates a snapshot after two weeks of disuse and its contents are intact"
        )));
    }
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(found: bool, state: &str) -> serde_json::Value {
        serde_json::json!({
            "data": { "found": found, "name": "neura-base-20260919-2", "state": state }
        })
    }

    #[test]
    fn an_active_snapshot_resolves_to_the_name_the_listing_reported() {
        assert_eq!(
            resolved_name("neura-base", &response(true, "active")).unwrap(),
            "neura-base-20260919-2"
        );
    }

    /// The whole reason the two codes are separate: the recovery differs.
    #[test]
    fn inactive_is_its_own_refusal_and_never_reported_as_missing() {
        let inactive = resolved_name("neura-base", &response(true, "inactive")).unwrap_err();
        assert_eq!(inactive.code, StackErrorCode::HostedSnapshotInactive.code());
        assert!(
            inactive.message.contains("intact"),
            "the refusal must say the snapshot does not need rebuilding: {}",
            inactive.message
        );

        let missing = resolved_name("neura-base", &response(false, "")).unwrap_err();
        assert_eq!(missing.code, StackErrorCode::HostedSnapshotMissing.code());
        assert!(missing.message.contains("neura-base"));
    }

    /// A response with no `state` at all is not proof of an active snapshot.
    #[test]
    fn a_response_without_a_state_does_not_pass_the_active_check() {
        let error = resolved_name(
            "neura-base",
            &serde_json::json!({"data": {"found": true, "name": "x"}}),
        )
        .unwrap_err();
        assert_eq!(error.code, StackErrorCode::HostedSnapshotInactive.code());
    }
}
