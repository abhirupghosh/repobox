//! The certified supervisor's non-Infisical boot contract.
//!
//! `scripts/modal_neura_start.sh` reads three composition axes and a small
//! set of credentials that no secret store owns.  The certified launcher
//! (`scripts/modal_neura_sandbox.py`) puts every one of them into the same
//! `modal.Secret.from_dict` payload as the Infisical overlay, so the port does
//! the same rather than inventing a second injection channel.
//!
//! Two rules make this safe:
//!
//! 1. Every name here is **launcher-owned**.  A value that arrives from
//!    Infisical under one of these names is discarded before the control map
//!    is applied, so the secret store can never steer `NEURA_MODAL_DB` or
//!    hand the sandbox a `MinIO` root password of its choosing.
//! 2. The `MinIO` credentials are generated **per launch** from the OS CSPRNG.
//!    The certified `start.sh` otherwise falls back to `minioadmin`/`minioadmin`
//!    on a port that is published through a public Modal tunnel.
//!
//! The composition axes deliberately pin values that `start.sh` also defaults
//! to.  Pinning is the point: the sandbox's shape then follows the modes
//! repobox resolved and reported on the plan, and cannot drift when the
//! supervisor changes a default.
//!
//! `DEV_LOGIN_SECRET` is the one credential the caller supplies.  A per-launch
//! random value would be write-only — `start.sh` already mints its own
//! `openssl rand` fallback, and neither the host nor a later `stack url` could
//! reconstruct a dev-login URL from it.  The caller therefore passes the
//! workspace's stable derivation when the manifest declares one, and `None`
//! only when it cannot be derived, in which case this module falls back to a
//! per-launch random value that is exactly as unusable as the supervisor's own.

use std::collections::BTreeMap;

use uuid::Uuid;

/// Composition axis: in-sandbox `PostgreSQL` (`start.sh` boots PG + pgvector).
pub const SUPERVISOR_DB_POSTGRES: &str = "postgres";
/// Composition axis: no in-sandbox database; the launcher supplies `DATABASE_URL`.
pub const SUPERVISOR_DB_XATA: &str = "xata";
/// Composition axis: the whole supervisor (ADR 0001 §6 — v1 is `full` only).
pub const SUPERVISOR_STACK_FULL: &str = "full";
/// Data provenance axis: empty schema plus the in-sandbox E2E seed.
pub const SUPERVISOR_DATA_MODE_SEED: &str = "seed";

/// Names the launcher owns end to end; Infisical may never supply them.
///
/// Sorted, because the injected-name list is reported to agents and a stable
/// order keeps the `hosted_secret_plan` event diffable.
pub const SUPERVISOR_CONTROL_NAMES: [&str; 7] = [
    "DEV_LOGIN_ENABLED",
    "DEV_LOGIN_SECRET",
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
];

/// Control names whose values are credentials rather than composition axes.
pub const SUPERVISOR_GENERATED_NAMES: [&str; 3] =
    ["DEV_LOGIN_SECRET", "MINIO_ROOT_PASSWORD", "MINIO_ROOT_USER"];

pub fn is_supervisor_control(name: &str) -> bool {
    SUPERVISOR_CONTROL_NAMES.contains(&name)
}

pub fn is_supervisor_generated(name: &str) -> bool {
    SUPERVISOR_GENERATED_NAMES.contains(&name)
}

/// The three composition axes `start.sh` branches on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupervisorContract {
    pub db_mode: String,
    pub data_mode: String,
    pub stack: String,
}

impl SupervisorContract {
    /// Derive the supervisor axes from the resolved hosted database mode.
    ///
    /// `stack` is `full` because ADR 0001 §6 keeps the Next-only shape out of
    /// v1, and `data_mode` is `seed` because repobox bakes no preprod dump and
    /// points the sandbox at no live database.
    pub fn from_db_mode(db_mode: &str) -> Self {
        Self {
            db_mode: db_mode.to_owned(),
            data_mode: SUPERVISOR_DATA_MODE_SEED.to_owned(),
            stack: SUPERVISOR_STACK_FULL.to_owned(),
        }
    }

    /// Whether `start.sh` will boot `PostgreSQL` inside the sandbox.
    pub fn uses_in_sandbox_postgres(&self) -> bool {
        self.db_mode != SUPERVISOR_DB_XATA
    }
}

/// How `DEV_LOGIN_SECRET` was obtained, for the plan and the contract event.
///
/// Reported so a later command knows whether the value can be recomputed; the
/// value itself is never emitted under either source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DevLoginSecretSource {
    /// HKDF over the workspace master key — a later command can recompute it.
    WorkspaceMasterKey,
    /// No master key was available; the value dies with this process.
    PerLaunchRandom,
}

impl DevLoginSecretSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceMasterKey => "workspace_master_key",
            Self::PerLaunchRandom => "per_launch_random",
        }
    }
}

/// Build the launcher-owned environment for one launch.
///
/// Called once per `stack up`.  `dev_login_secret` is the workspace's stable
/// derivation when the manifest declares `DEV_LOGIN_SECRET` as a generated
/// stable secret and the master key is reachable; otherwise a per-launch
/// random value stands in.  Nothing returned here is ever written to a record,
/// an event, or a log line.
pub fn supervisor_control_env(
    contract: &SupervisorContract,
    dev_login_secret: Option<&str>,
) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("NEURA_MODAL_DB".to_owned(), contract.db_mode.clone()),
        (
            "NEURA_SANDBOX_DATA_MODE".to_owned(),
            contract.data_mode.clone(),
        ),
        ("NEURA_SANDBOX_STACK".to_owned(), contract.stack.clone()),
        ("DEV_LOGIN_ENABLED".to_owned(), "true".to_owned()),
        (
            "DEV_LOGIN_SECRET".to_owned(),
            dev_login_secret.map_or_else(|| random_token(24), str::to_owned),
        ),
        // `MinIO` refuses access keys shorter than three characters; the prefix
        // also makes a sandbox credential recognizable in a `MinIO` audit log.
        (
            "MINIO_ROOT_USER".to_owned(),
            format!("rbx{}", random_token(8)),
        ),
        ("MINIO_ROOT_PASSWORD".to_owned(), random_token(24)),
    ])
}

/// `byte_length` bytes of OS entropy, hex encoded.
///
/// `Uuid::new_v4` draws from `getrandom` (the OS CSPRNG) and spends 6 of its
/// 128 bits on the version and variant fields, so a 24-byte token still
/// carries more than 180 bits — well past the 128-bit floor these credentials
/// need. Using `uuid` keeps the crate's dependency set unchanged.
fn random_token(byte_length: usize) -> String {
    let mut bytes = Vec::with_capacity(byte_length + 16);
    while bytes.len() < byte_length {
        bytes.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    bytes.truncate(byte_length);
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        DevLoginSecretSource, SUPERVISOR_CONTROL_NAMES, SUPERVISOR_DB_POSTGRES, SUPERVISOR_DB_XATA,
        SUPERVISOR_GENERATED_NAMES, SupervisorContract, is_supervisor_control,
        is_supervisor_generated, random_token, supervisor_control_env,
    };

    #[test]
    fn control_names_are_sorted_and_unique() {
        let mut sorted = SUPERVISOR_CONTROL_NAMES.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, SUPERVISOR_CONTROL_NAMES.to_vec());
        let unique: std::collections::BTreeSet<_> = SUPERVISOR_CONTROL_NAMES.iter().collect();
        assert_eq!(unique.len(), SUPERVISOR_CONTROL_NAMES.len());
    }

    #[test]
    fn generated_names_are_a_subset_of_control_names() {
        for name in SUPERVISOR_GENERATED_NAMES {
            assert!(is_supervisor_control(name), "{name} must be a control name");
            assert!(is_supervisor_generated(name));
        }
        assert!(!is_supervisor_generated("NEURA_MODAL_DB"));
        assert!(!is_supervisor_control("WORKOS_API_KEY"));
    }

    #[test]
    fn control_env_covers_every_control_name_for_in_sandbox_postgres() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES);
        assert!(contract.uses_in_sandbox_postgres());
        let env = supervisor_control_env(&contract, None);
        let names = env.keys().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(names, SUPERVISOR_CONTROL_NAMES.to_vec());
        assert_eq!(env["NEURA_MODAL_DB"], "postgres");
        assert_eq!(env["NEURA_SANDBOX_DATA_MODE"], "seed");
        assert_eq!(env["NEURA_SANDBOX_STACK"], "full");
        assert_eq!(env["DEV_LOGIN_ENABLED"], "true");
        assert!(env.values().all(|value| !value.is_empty()));
    }

    #[test]
    fn xata_contract_reports_no_in_sandbox_postgres() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_XATA);
        assert!(!contract.uses_in_sandbox_postgres());
        assert_eq!(
            supervisor_control_env(&contract, None)["NEURA_MODAL_DB"],
            "xata"
        );
    }

    #[test]
    fn a_derived_dev_login_secret_is_used_verbatim_and_stays_stable() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES);
        let derived = "cGVwcGVyLWRlcml2ZWQtZml4dHVyZS12YWx1ZS1ub3QtYS1zZWNyZXQ=";
        let first = supervisor_control_env(&contract, Some(derived));
        let second = supervisor_control_env(&contract, Some(derived));
        assert_eq!(first["DEV_LOGIN_SECRET"], derived);
        // Stable across launches: a later command can recompute it, which a
        // per-launch random value would make impossible.
        assert_eq!(first["DEV_LOGIN_SECRET"], second["DEV_LOGIN_SECRET"]);
        // The MinIO credentials stay per launch either way.
        assert_ne!(first["MINIO_ROOT_PASSWORD"], second["MINIO_ROOT_PASSWORD"]);
        assert_eq!(
            DevLoginSecretSource::WorkspaceMasterKey.as_str(),
            "workspace_master_key"
        );
        assert_eq!(
            DevLoginSecretSource::PerLaunchRandom.as_str(),
            "per_launch_random"
        );
    }

    #[test]
    fn generated_credentials_are_fresh_per_launch_and_long_enough() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES);
        let first = supervisor_control_env(&contract, None);
        let second = supervisor_control_env(&contract, None);
        for name in SUPERVISOR_GENERATED_NAMES {
            assert_ne!(
                first[name], second[name],
                "{name} must be regenerated per launch"
            );
        }
        // 24 bytes hex-encoded, plus the `rbx` prefix on the access key.
        assert_eq!(first["DEV_LOGIN_SECRET"].len(), 48);
        assert_eq!(first["MINIO_ROOT_PASSWORD"].len(), 48);
        assert_eq!(first["MINIO_ROOT_USER"].len(), 19);
        // The axes are pure functions of the contract, not random.
        assert_eq!(first["NEURA_MODAL_DB"], second["NEURA_MODAL_DB"]);
    }

    #[test]
    fn random_token_spans_multiple_uuid_draws() {
        let token = random_token(40);
        assert_eq!(token.len(), 80);
        assert!(token.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(token, random_token(40));
    }
}
