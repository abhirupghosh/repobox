//! Fetching the published preprod dump and placing it in a sandbox.
//!
//! The one decision that colours it: **the credential never enters the
//! sandbox.** The six `REPOBOX_R2_*` keys name a *bucket*-scoped R2 token — R2
//! has no prefix scoping — so a sandbox holding one could read and write every
//! object belonging to every other tenant of a shared bucket. The host fetches,
//! the host verifies, and only the dump and its eight-key meta file travel.
//! `docs/r2-convention.md` is the contract; this module is its read path.
//!
//! The sidecar reads the keys from **its own process environment**, inherited
//! from the repobox process: never argv, never the request, never the sandbox's
//! `env_vars`, never the record. They cannot travel by accident either — none
//! of the six is on the hosted `SECRET_ALLOWLIST`, so `load_secret_dict` drops
//! them even from a bundle that carried them.
//!
//! Refusals arrive as an `outcome` rather than as a sidecar failure because the
//! shared transport maps every `kind` but `sdk_unavailable` and
//! `sandbox_absent` onto `hosted_sidecar_failed`, discarding a discriminator
//! raised in Python. [`snapshot::resolved_name`] owns its codes for the same
//! reason; the three below have one home here.
//!
//! [`snapshot::resolved_name`]: crate::snapshot::resolved_name

use std::collections::BTreeMap;
use std::time::Duration;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};

use crate::sidecar;

/// The six keys a repo must carry in Infisical `<env>:/repobox` for this
/// environment to support repobox dumps.
///
/// All six or none: a partial set is an adoption in progress, not a fallback,
/// and `docs/r2-convention.md` is explicit that a missing one never licenses
/// another bucket or another credential.
pub const R2_ENV_NAMES: [&str; 6] = [
    "REPOBOX_R2_ACCOUNT_ID",
    "REPOBOX_R2_ENDPOINT",
    "REPOBOX_R2_BUCKET",
    "REPOBOX_R2_PREFIX",
    "REPOBOX_R2_ACCESS_KEY_ID",
    "REPOBOX_R2_SECRET_ACCESS_KEY",
];

/// The eight RLS gate keys `preprod.dump.meta.json` holds — and nothing else.
///
/// Spelled here as well as in the sidecar because this list is the *refusal's*
/// subject: the in-sandbox supervisor diffs every key in that file against the
/// restored database, so a ninth key is a `FATAL: RLS fingerprint incomplete`
/// after the restore has already run.
pub const DUMP_GATE_KEYS: [&str; 8] = [
    "policy_count",
    "policy_digest",
    "rls_flags_digest",
    "rls_without_force_table_list",
    "rls_without_force_tables",
    "unprotected_org_id_table_list",
    "unprotected_org_id_tables",
    "weak_tenant_policy_list",
];

/// Where the dump and its meta file land inside the sandbox.
pub const DEFAULT_REMOTE_DIR: &str = "/workspace";

/// The budget the *remote* upload carries, in seconds.
///
/// Passed in the request rather than defaulted in Python: a second copy there
/// would be a second source of truth for how long a billed sandbox may sit in
/// an upload, and the one that won would be the one nobody read — the same rule
/// [`crate::lifecycle::create_intervals`] exists for.
pub const UPLOAD_TIMEOUT_SECONDS: u64 = 1_800;
/// The budget for the in-sandbox `sha256sum`, in seconds.
pub const VERIFY_TIMEOUT_SECONDS: u64 = 600;
/// The host's own deadline.
///
/// Strictly greater than the remote upload budget so the remote side times out
/// first and the sidecar still reports a structured answer, instead of dying to
/// a `SIGKILL` that says nothing — the same ordering `exec` keeps.
pub const FETCH_TIMEOUT_SECONDS: u64 = UPLOAD_TIMEOUT_SECONDS + 300;
const _: () = assert!(FETCH_TIMEOUT_SECONDS > UPLOAD_TIMEOUT_SECONDS);

/// A dump that was resolved, hash-verified on the host, and proven byte-for-byte
/// present in the sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DumpFetched {
    /// The timestamped directory `latest.json` pointed at, bucket-relative.
    pub path: String,
    /// The verified sha256 — the manifest's, the host's and the sandbox's, all
    /// three equal, or this value would not exist.
    pub sha256: String,
    /// When the producer took the dump, from the manifest.
    pub dumped_at: String,
    pub size_bytes: u64,
    pub source_env: String,
    /// The absolute in-sandbox paths that now hold the dump and its meta file.
    pub remote: Vec<String>,
}

impl DumpFetched {
    /// The additive `hosted_data_dump` event a launch carries.
    ///
    /// Every field is provenance. There is deliberately no endpoint, bucket,
    /// account id or key name here: the record and the event are written to
    /// disk and printed, and the bucket a dump came from is one half of the
    /// credential pair that reaches it.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "event": "hosted_data_dump",
            "path": self.path,
            "sha256": self.sha256,
            "dumped_at": self.dumped_at,
            "size_bytes": self.size_bytes,
            "source_env": self.source_env,
            "remote": self.remote,
        })
    }
}

/// Turn a `dump_fetch` response into the dump, or into the refusal it names.
///
/// Pure, so every branch is tested without a sandbox. An unrecognised
/// `outcome` is a refusal rather than a success: a sidecar this build does not
/// understand has not proven a dump is in place, and treating silence as
/// success is how a supervisor boots against no data at all.
pub fn interpret(response: &serde_json::Value) -> Result<DumpFetched> {
    let data = sidecar::payload(response);
    let detail = data
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("the Daytona sidecar reported no detail");
    match data
        .get("outcome")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
    {
        "fetched" => {}
        "unsupported" => {
            return Err(StackErrorCode::HostedDataDumpUnsupported.error(format!(
                "this repo/env does not carry the six REPOBOX_R2_* keys: {detail}"
            )));
        }
        "unavailable" => {
            return Err(StackErrorCode::HostedDataDumpUnavailable.error(format!(
                "the published dump could not be read or verified: {detail}"
            )));
        }
        "invalid" => {
            return Err(StackErrorCode::HostedDataDumpInvalid.error(format!(
                "the dump's RLS fingerprint file is not the eight gate keys: {detail}"
            )));
        }
        other => {
            return Err(StackErrorCode::HostedDataDumpUnavailable.error(format!(
                "the Daytona sidecar answered `dump_fetch` with the unrecognised outcome `{other}`; this build cannot prove a dump was placed"
            )));
        }
    }

    let text = |field: &str| -> Result<String> {
        data.get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                StackErrorCode::HostedDataDumpUnavailable.error(format!(
                    "the Daytona sidecar reported a fetched dump with no `{field}`"
                ))
            })
    };
    let remote = data
        .get("remote")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if remote.len() != 2 {
        return Err(StackErrorCode::HostedDataDumpUnavailable.error(
            "a fetched dump must report both the dump and its meta file in the sandbox; \
             the gate reads them together and a dump without its fingerprint cannot be restored"
                .to_owned(),
        ));
    }
    Ok(DumpFetched {
        path: text("path")?,
        sha256: text("sha256")?,
        dumped_at: data
            .get("dumped_at")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        size_bytes: data
            .get("size_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        source_env: text("source_env")?,
        remote,
    })
}

/// Resolve `latest.json`, verify the dump against its manifest, and place it
/// and its meta file in the sandbox.
///
/// The verification is not optional garnish and not deferrable to the restore:
/// a truncated dump restores *cleanly*, and the in-sandbox RLS gate checks
/// policy posture rather than row counts, so nothing downstream would ever
/// notice a sandbox that is missing half its rows.
pub async fn fetch_dump(
    sandbox_id: &str,
    source_env: &str,
    remote_dir: &str,
    keys: &BTreeMap<String, String>,
) -> Result<DumpFetched> {
    let response = sidecar::invoke_with_environment(
        "dump_fetch",
        &serde_json::json!({
            "sandbox_id": sandbox_id,
            "source_env": source_env,
            "remote_dir": remote_dir,
            "upload_timeout_s": UPLOAD_TIMEOUT_SECONDS,
            "verify_timeout_s": VERIFY_TIMEOUT_SECONDS,
        }),
        keys,
        Duration::from_secs(FETCH_TIMEOUT_SECONDS),
    )
    .await?;
    interpret(&response)
}

/// The six names this environment could not produce, in declaration order.
pub fn missing_r2_names(resolved: &BTreeMap<String, String>) -> Vec<&'static str> {
    R2_ENV_NAMES
        .into_iter()
        .filter(|name| {
            resolved
                .get(*name)
                .map(|value| value.trim())
                .is_none_or(str::is_empty)
        })
        .collect()
}

/// Refuse `--data clone` for an environment that cannot produce the six keys.
///
/// Raised **before** anything is created, which is the whole point of it
/// existing on the host at all. The sidecar raises the same code, and until
/// this landed that was the only place it was raised — so the refusal arrived
/// after a sandbox had been created, three worktrees staged into it and about
/// forty seconds billed, with the sandbox left running and the checkout lock
/// held. A precondition that is checkable before the spend must be checked
/// before the spend.
///
/// The message names which names are missing and where they are read from, in
/// that order, because the previous wording ("absent from the environment
/// repobox runs in") described the *mechanism* and sent a reader to look at
/// their shell rather than at their vault — and it did so on a host where the
/// vault was correctly populated the whole time.
pub fn r2_keys_unavailable(missing: &[&str], source_env: &str, vault_read: &str) -> RepoboxError {
    StackErrorCode::HostedDataDumpUnsupported
        .error(format!(
            "`--data clone` needs the six `REPOBOX_R2_*` keys and {count} of them could not be resolved ({names}); repobox reads them from Infisical `{source_env}:/repobox` and lets any value already in its own environment win, and {vault_read}",
            count = missing.len(),
            names = missing.join(", "),
        ))
        .with_suggestion(
            "Add the missing `REPOBOX_R2_*` keys to this repo's Infisical `<env>:/repobox` path (see `docs/r2-convention.md`), or run `repobox stack up --runtime daytona --data seed` to boot the same stack against the checkout's own seeders instead.",
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetched() -> serde_json::Value {
        serde_json::json!({"data": {
            "outcome": "fetched",
            "path": "repobox/platform/dumps/preprod/20260920T093515Z",
            "sha256": "a".repeat(64),
            "dumped_at": "2026-09-20T09:35:15Z",
            "size_bytes": 16_925_241u64,
            "source_env": "preprod",
            "remote": ["/workspace/preprod.dump", "/workspace/preprod.dump.meta.json"],
        }})
    }

    /// The six names, and the refusal that names the ones that are missing.
    ///
    /// The live defect this guards was not that a key was absent — all six
    /// were correctly published at `preprod:/repobox` — but that nothing read
    /// them, and the refusal blamed the environment. So the two things worth
    /// pinning are that a complete set is accepted and that an incomplete one
    /// is refused by NAME, with the vault reading reported rather than
    /// implied.
    #[test]
    fn the_refusal_names_the_missing_keys_and_where_they_are_read_from() {
        let full = R2_ENV_NAMES
            .into_iter()
            .map(|name| (name.to_owned(), format!("value-for-{name}")))
            .collect::<BTreeMap<_, _>>();
        assert!(missing_r2_names(&full).is_empty());

        // Present-but-blank is missing: an exported empty string is the shape
        // a half-configured shell produces, and treating it as set would send
        // a request with no credential.
        let mut blank = full.clone();
        blank.insert("REPOBOX_R2_BUCKET".to_owned(), "   ".to_owned());
        assert_eq!(missing_r2_names(&blank), vec!["REPOBOX_R2_BUCKET"]);

        let missing = missing_r2_names(&BTreeMap::new());
        assert_eq!(missing.len(), 6);
        let error = r2_keys_unavailable(
            &missing,
            "preprod",
            "the Infisical `/repobox` bundle was read and did not carry them",
        );
        assert_eq!(error.code, "hosted_data_dump_unsupported");
        assert_eq!(error.kind.exit_code(), 2);
        for name in R2_ENV_NAMES {
            assert!(error.message.contains(name), "{}", error.message);
        }
        // It must say where they are read FROM, because the wording it
        // replaces described the mechanism and sent a reader to their shell
        // while their vault was correctly populated the whole time.
        assert!(
            error.message.contains("preprod:/repobox"),
            "{}",
            error.message
        );
        assert!(error.message.contains("was read"), "{}", error.message);
        assert!(
            error
                .suggestion
                .as_deref()
                .is_some_and(|text| text.contains("--data seed")),
            "the refusal must offer the mode that needs no credential"
        );
    }

    /// No value, ever, in the thing that is printed and written to disk.
    #[test]
    fn neither_the_refusal_nor_the_event_can_carry_a_key_value() {
        let secret = "zzz-bucket-scoped-secret-zzz";
        let resolved = R2_ENV_NAMES
            .into_iter()
            .map(|name| (name.to_owned(), secret.to_owned()))
            .collect::<BTreeMap<_, _>>();
        assert!(missing_r2_names(&resolved).is_empty());
        let error = r2_keys_unavailable(&["REPOBOX_R2_BUCKET"], "preprod", "read");
        assert!(!error.message.contains(secret));
        assert!(!format!("{:?}", error.suggestion).contains(secret));
    }

    #[test]
    fn a_fetched_dump_carries_its_provenance_and_both_remote_paths() {
        let dump = interpret(&fetched()).unwrap();
        assert_eq!(dump.size_bytes, 16_925_241);
        assert_eq!(dump.remote.len(), 2);
        assert_eq!(dump.to_json()["event"], "hosted_data_dump");
    }

    /// The event is provenance, not configuration. The bucket and the endpoint
    /// are half of the pair that reaches a shared bucket's other tenants, and
    /// this object is written to disk and printed.
    #[test]
    fn the_event_names_no_bucket_no_endpoint_and_no_key() {
        let event = interpret(&fetched()).unwrap().to_json().to_string();
        for forbidden in ["bucket", "endpoint", "REPOBOX_R2", "access_key"] {
            assert!(
                !event
                    .to_ascii_lowercase()
                    .contains(&forbidden.to_ascii_lowercase()),
                "the hosted_data_dump event must not carry `{forbidden}`: {event}"
            );
        }
    }

    #[test]
    fn each_refusal_keeps_its_own_code() {
        for (outcome, code) in [
            ("unsupported", StackErrorCode::HostedDataDumpUnsupported),
            ("unavailable", StackErrorCode::HostedDataDumpUnavailable),
            ("invalid", StackErrorCode::HostedDataDumpInvalid),
        ] {
            let error = interpret(&serde_json::json!({
                "data": {"outcome": outcome, "detail": "because of a thing"}
            }))
            .unwrap_err();
            assert_eq!(error.code, code.code(), "outcome {outcome}");
            assert!(error.message.contains("because of a thing"));
        }
    }

    /// An outcome this build does not know has proven nothing, and a dump that
    /// was never placed must never read as one that was.
    #[test]
    fn an_unrecognised_outcome_refuses_rather_than_succeeding() {
        let error =
            interpret(&serde_json::json!({"data": {"outcome": "probably_fine"}})).unwrap_err();
        assert_eq!(error.code, StackErrorCode::HostedDataDumpUnavailable.code());
        assert!(error.message.contains("probably_fine"));
    }

    /// The dump and its fingerprint are restored together or not at all, so a
    /// success that placed only one of them is not a success.
    #[test]
    fn a_fetch_that_placed_only_the_dump_is_refused() {
        let mut response = fetched();
        response["data"]["remote"] = serde_json::json!(["/workspace/preprod.dump"]);
        let error = interpret(&response).unwrap_err();
        assert_eq!(error.code, StackErrorCode::HostedDataDumpUnavailable.code());
    }

    #[test]
    fn a_fetched_dump_without_a_hash_is_not_a_verified_dump() {
        let mut response = fetched();
        response["data"]["sha256"] = serde_json::json!("");
        let error = interpret(&response).unwrap_err();
        assert!(error.message.contains("sha256"));
    }

    /// Both lists are the contract other repos are audited against, so their
    /// contents are pinned rather than merely used.
    #[test]
    fn the_six_keys_and_the_eight_gate_keys_are_the_documented_ones() {
        assert_eq!(R2_ENV_NAMES.len(), 6);
        assert!(
            R2_ENV_NAMES
                .iter()
                .all(|name| name.starts_with("REPOBOX_R2_"))
        );
        assert_eq!(DUMP_GATE_KEYS.len(), 8);
        assert!(
            !DUMP_GATE_KEYS.contains(&"sha256"),
            "a sha256 key in meta.json is a guaranteed `FATAL: RLS fingerprint incomplete`"
        );
    }
}
