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
use std::path::Path;

use uuid::Uuid;

/// Composition axis: in-sandbox `PostgreSQL` (`start.sh` boots PG + pgvector).
pub const SUPERVISOR_DB_POSTGRES: &str = "postgres";
/// Composition axis: no in-sandbox database; the launcher supplies `DATABASE_URL`.
pub const SUPERVISOR_DB_XATA: &str = "xata";
/// Composition axis: the whole supervisor (ADR 0001 §6 — v1 is `full` only).
pub const SUPERVISOR_STACK_FULL: &str = "full";
/// Data provenance axis: empty schema plus the in-sandbox E2E seed.
pub const SUPERVISOR_DATA_MODE_SEED: &str = "seed";

/// Certified supervisor entrypoint, relative to the platform checkout.
///
/// Modal-named because it names a file in a repository we do not own; renaming
/// `modal_neura_start.sh` is a platform change, not a repobox one. Daytona
/// runs the same script.
pub const HOSTED_START_SCRIPT: &str = "scripts/modal_neura_start.sh";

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

/// What the checkout's supervisor script shows about the database role the
/// application will hold once the sandbox has seeded.
///
/// The API refuses to start under a role that can bypass RLS, so this is the
/// single supervisor-side property that decides whether a hosted sandbox can
/// ever answer `200`. It is the **consuming repo's** property, not repobox's:
/// the host cannot run the supervisor to find out, and cannot repair it.
///
/// Only positive evidence is reported. [`SeedRole::Unknown`] is the honest
/// answer whenever the checkout does not say, and it is deliberately *not*
/// read as a problem: a script may provision an RLS-subject role without
/// naming either marker, and the previous unconditional
/// `hosted_seed_mode_superuser_role` warning — which fired for every hosted
/// plan, including the one consumer whose supervisor demonstrably mints the
/// role — is the false claim this classification exists to remove.
/// Every variant is a statement about the **script**, not a proven statement
/// about the role the running application ends up holding — which only the
/// sandbox can settle, and which the app's own fail-closed guard enforces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeedRole {
    /// The script's executable text provisions a role subject to RLS.
    Minted,
    /// The script's executable text asks for a role that can bypass RLS. The
    /// app's fail-closed guard will refuse it, and this is the only case worth
    /// warning about.
    Superuser,
    /// The checkout says neither, or could not be read. Not a verdict.
    Unknown,
}

impl SeedRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minted => "minted",
            Self::Superuser => "superuser",
            Self::Unknown => "unknown",
        }
    }
}

/// Evidence that the script provisions an RLS-subject role.
///
/// `NOBYPASSRLS` is the SQL attribute the role must carry; `seed_role_verified`
/// is the supervisor phase stamped once it has been asserted, which the
/// golden-dogfood gate reads back out of `phases.tsv`. Neura mints exactly
/// this role and pins it with `tests/governance/test_modal_seed_app_role.py`.
const SEED_ROLE_MINTED_MARKERS: [&str; 2] = ["NOBYPASSRLS", "seed_role_verified"];

/// Evidence that the script asks for a role that can bypass RLS.
///
/// Checked only after the minted markers, because `NOBYPASSRLS` contains this
/// string: a script carrying both provisions an RLS-subject role somewhere and
/// is never reported as `superuser`. Failing towards `Minted` is deliberate —
/// a warning that is wrong is worse than a warning that is missing, and the
/// enforcement is the app's own guard either way.
const SEED_ROLE_SUPERUSER_MARKER: &str = "BYPASSRLS";

/// Read the seed-role evidence out of a supervisor script's text.
///
/// This is a **read of the script's text**, not an execution of it: the host
/// cannot run the supervisor, so a marker in a line the script would really
/// execute is the strongest evidence available. Two deliberate narrowings keep
/// that from becoming a guess:
///
/// * **Comment lines are not evidence.** `# never grant BYPASSRLS` is a note to
///   a human, and reading it as the composition the API refuses would invent
///   exactly the false warning this module exists to remove. Whole-line
///   comments are dropped; a trailing `#` is left alone, because in shell it
///   may sit inside a quoted string and stripping it would corrupt the line.
/// * **Case-sensitive.** Both markers are SQL keywords or a phase name the
///   certified script writes in exactly this case, and a case-insensitive scan
///   would match English prose.
pub fn classify_seed_role(script: &str) -> SeedRole {
    let executable = script
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    if SEED_ROLE_MINTED_MARKERS
        .iter()
        .any(|marker| executable.contains(marker))
    {
        SeedRole::Minted
    } else if executable.contains(SEED_ROLE_SUPERUSER_MARKER) {
        SeedRole::Superuser
    } else {
        SeedRole::Unknown
    }
}

/// Classify the supervisor script in a checkout.
///
/// A missing or unreadable script is [`SeedRole::Unknown`], never an error:
/// this runs on the `--dry-run` preview too, where nothing has been staged,
/// and a launch that truly needs the script is already refused by the
/// provider's own preflight with `hosted_start_script_missing`.
pub fn seed_role_for_checkout(checkout: &Path) -> SeedRole {
    std::fs::read_to_string(checkout.join(HOSTED_START_SCRIPT))
        .map_or(SeedRole::Unknown, |script| classify_seed_role(&script))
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
        SUPERVISOR_GENERATED_NAMES, SeedRole, SupervisorContract, classify_seed_role,
        is_supervisor_control, is_supervisor_generated, random_token, seed_role_for_checkout,
        supervisor_control_env,
    };

    #[test]
    fn a_script_that_provisions_an_rls_subject_role_is_minted() {
        assert_eq!(
            classify_seed_role("psql -c \"CREATE ROLE app LOGIN NOBYPASSRLS\"\n"),
            SeedRole::Minted
        );
        // The phase stamp is equally good evidence, and is what a script that
        // mints the role inside a sourced helper still writes itself.
        assert_eq!(
            classify_seed_role("phase seed_role_verified\n"),
            SeedRole::Minted
        );
    }

    #[test]
    fn a_script_that_asks_for_the_bypass_role_is_superuser() {
        assert_eq!(
            classify_seed_role("psql -c \"ALTER ROLE app BYPASSRLS\"\n"),
            SeedRole::Superuser
        );
    }

    /// `NOBYPASSRLS` contains `BYPASSRLS`, so a naive substring order would
    /// report every minting script as the thing it exists to prevent — the
    /// exact false warning #261 is about.
    #[test]
    fn nobypassrls_is_never_read_as_a_bypass_grant() {
        assert_eq!(classify_seed_role("NOBYPASSRLS"), SeedRole::Minted);
        // A script doing both provisions an RLS-subject role somewhere, so it
        // is not warned about: a wrong warning is worse than a missing one,
        // and the app's own guard is the enforcement either way.
        assert_eq!(
            classify_seed_role("CREATE ROLE app NOBYPASSRLS; ALTER ROLE other BYPASSRLS;"),
            SeedRole::Minted
        );
    }

    /// A comment is a note to a human, not the composition the script runs.
    /// Reading `# never grant BYPASSRLS` as evidence of a bypass role would
    /// invent the same false warning this module exists to remove.
    #[test]
    fn a_comment_is_not_evidence_about_the_role() {
        assert_eq!(
            classify_seed_role("#!/bin/bash\n# never grant BYPASSRLS to the app\nexec start\n"),
            SeedRole::Unknown
        );
        assert_eq!(
            classify_seed_role("  # NOBYPASSRLS is what we should mint one day\nexec start\n"),
            SeedRole::Unknown
        );
        // A commented-out marker does not cancel a real statement elsewhere.
        assert_eq!(
            classify_seed_role(
                "# seed_role_verified is not stamped yet\nALTER ROLE app BYPASSRLS\n"
            ),
            SeedRole::Superuser
        );
    }

    #[test]
    fn a_script_that_says_neither_is_unknown_rather_than_a_verdict() {
        assert_eq!(
            classify_seed_role("#!/bin/bash\nexec start\n"),
            SeedRole::Unknown
        );
        assert_eq!(SeedRole::Unknown.as_str(), "unknown");
        assert_eq!(SeedRole::Minted.as_str(), "minted");
        assert_eq!(SeedRole::Superuser.as_str(), "superuser");
    }

    /// The classification runs on the `--dry-run` preview, where the checkout
    /// may not be staged at all. A missing script is unknown, never an error:
    /// a launch that truly needs it is refused by `ensure_hosted_start_script`.
    #[test]
    fn a_checkout_without_a_supervisor_script_is_unknown_not_an_error() {
        let directory = tempfile::tempdir().expect("checkout");
        assert_eq!(seed_role_for_checkout(directory.path()), SeedRole::Unknown);
    }

    #[test]
    fn a_checkout_is_classified_from_the_script_on_disk() {
        let directory = tempfile::tempdir().expect("checkout");
        let scripts = directory.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join("modal_neura_start.sh"),
            "#!/bin/bash\npsql -c \"CREATE ROLE app NOBYPASSRLS\"\n",
        )
        .unwrap();
        assert_eq!(seed_role_for_checkout(directory.path()), SeedRole::Minted);
    }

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
