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
//! The supervisor mints no sign-in credential.  It once passed the sandbox a
//! `DEV_LOGIN_SECRET` so a shell caller could reconstruct a dev-login URL;
//! that route is gone, and password sign-in through the real form is the only
//! non-SSO path.  The remaining generated names are `MinIO`'s, which the
//! supervisor would otherwise default to `minioadmin`.

use std::collections::BTreeMap;
use std::path::Path;

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;
use uuid::Uuid;

/// Composition axis: in-sandbox `PostgreSQL` (`start.sh` boots PG + pgvector).
pub const SUPERVISOR_DB_POSTGRES: &str = "postgres";
/// Composition axis: no in-sandbox database; the launcher supplies `DATABASE_URL`.
pub const SUPERVISOR_DB_XATA: &str = "xata";
/// Composition axis: the whole supervisor (ADR 0001 §6 — v1 is `full` only).
pub const SUPERVISOR_STACK_FULL: &str = "full";
/// Data provenance axis: empty schema plus the in-sandbox E2E seed.
pub const SUPERVISOR_DATA_MODE_SEED: &str = "seed";
/// Data provenance axis: a restored `pg_dump` of the shared environment.
///
/// The supervisor spells it `preprod-clone`, not `clone`: the mode names the
/// environment the rows came from, and `stack up --data clone` is the CLI's
/// shorter spelling of the same thing. The translation happens once, here.
pub const SUPERVISOR_DATA_MODE_PREPROD_CLONE: &str = "preprod-clone";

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
pub const SUPERVISOR_CONTROL_NAMES: [&str; 5] = [
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
];

/// The hosting-neutral boot contract: the names a launcher that is **not**
/// Modal owes the supervisor, beyond the three composition axes.
///
/// Separate from [`SUPERVISOR_CONTROL_NAMES`] because the two lists answer
/// different questions. That one is the set the certified Modal launcher
/// composes and the `hosted_secret_plan` event reports; this one is the set
/// `scripts/modal_neura_start.sh` grew when it stopped being Modal's alone,
/// and a Modal launch deliberately sets none of it — with every name here
/// unset, every decision the script makes is the one it made before.
///
/// Both lists are launcher-owned in exactly the same sense, so
/// [`is_supervisor_control`] covers both: a value arriving from a secret store
/// under one of these names would let the vault choose the sandbox's public
/// origin, which is the origin its cookies and its presigned URLs are signed
/// for. Sorted, for the same diffability reason.
pub const SUPERVISOR_BOOT_NAMES: [&str; 8] = [
    "DEV_ALLOWED_ORIGINS",
    "NEURA_HARNESS_SDK_PATH",
    "NEURA_PG_MAJOR",
    "SANDBOX_GIT_SHA",
    "SANDBOX_HOSTED_PROVIDER",
    "SANDBOX_MINIO_PUBLIC_URL",
    "SANDBOX_PUBLIC_URL",
    "SANDBOX_RESET",
];

/// The `PostgreSQL` major the repobox base snapshot installs, and the only one
/// it installs.
///
/// The supervisor defaults to 16 because the Modal image bakes 16, and the
/// first clone-mode restore on the Daytona snapshot died on
/// `/usr/lib/postgresql/16/bin/initdb: No such file or directory`
/// (`12-clone-measure.md`). The image sets this as an `ENV`, so it is usually
/// inherited — but a launcher that composes an environment must not rely on
/// inheritance it does not control, and the cost of stating it is one line.
pub const HOSTED_PG_MAJOR: &str = "18";

/// Control names whose values are credentials rather than composition axes.
pub const SUPERVISOR_GENERATED_NAMES: [&str; 2] = ["MINIO_ROOT_PASSWORD", "MINIO_ROOT_USER"];

pub fn is_supervisor_control(name: &str) -> bool {
    SUPERVISOR_CONTROL_NAMES.contains(&name) || SUPERVISOR_BOOT_NAMES.contains(&name)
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

    /// The same axes with the data provenance replaced.
    ///
    /// `from_db_mode` pins `seed` because that is the only mode a Modal launch
    /// can reach — it bakes no dump. A runtime that stages one says so here,
    /// and nowhere else, so there is one translation from the CLI's `clone` to
    /// the supervisor's `preprod-clone`.
    #[must_use]
    pub fn with_data_mode(mut self, data_mode: &str) -> Self {
        data_mode.clone_into(&mut self.data_mode);
        self
    }

    /// Whether `start.sh` will boot `PostgreSQL` inside the sandbox.
    pub fn uses_in_sandbox_postgres(&self) -> bool {
        self.db_mode != SUPERVISOR_DB_XATA
    }

    /// Whether this composition restores a dump the launcher must stage.
    pub fn needs_staged_dump(&self) -> bool {
        self.data_mode == SUPERVISOR_DATA_MODE_PREPROD_CLONE
    }
}

/// The launcher-facing contract revision this build requires of the
/// supervisor script.
///
/// Revision 2 is `NEURA_HARNESS_SDK_PATH` plus the gate-SQL fallback for a
/// host that clones the repository instead of baking an image (platform
/// PR #1516). A checkout stamped `1` boots — it is the hosted-neutral URL
/// contract — but it installs `axon-harness` from the pinned git tag while the
/// launch believes it is running the worktree, and it refuses every
/// data-bearing mode because the gate SQL is not where it looks.
pub const REQUIRED_START_CONTRACT: u32 = 2;

/// The marker line the supervisor stamps its contract revision with.
pub const START_CONTRACT_MARKER: &str = "# repobox-start-contract:";

/// Read the contract revision out of a supervisor script's text.
///
/// The marker is a **comment**, unlike every other thing this module reads out
/// of the script, and deliberately so: it is a statement to the launcher and
/// must not be something the script could accidentally execute. So
/// [`classify_seed_role`]'s comment filter is exactly wrong here, and the two
/// readers do not share one.
///
/// The first marker wins. A second one would be a script mid-edit, and taking
/// the larger of the two would let an aspirational number in a comment block
/// certify a script that does not implement it.
pub fn start_contract_revision(script: &str) -> Option<u32> {
    script.lines().find_map(|line| {
        line.trim_start()
            .strip_prefix(START_CONTRACT_MARKER)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|token| token.parse::<u32>().ok())
    })
}

/// Refuse a checkout whose supervisor is older than this build needs.
///
/// Host-side, on the worktree, before anything is uploaded: the whole value of
/// the marker is that it answers at second zero instead of forty minutes into
/// a boot that was never going to do what the launch said it would.
///
/// A missing script is [`StackErrorCode::HostedStartScriptMissing`] and keeps
/// its own code — "there is no supervisor here" and "the supervisor is too old"
/// send an agent to different places.
pub fn ensure_start_contract(checkout: &Path) -> Result<u32> {
    let path = checkout.join(HOSTED_START_SCRIPT);
    let script = std::fs::read_to_string(&path).map_err(|error| {
        StackErrorCode::HostedStartScriptMissing.error(format!(
            "could not read the supervisor at `{}`: {error}",
            path.display()
        ))
    })?;
    match start_contract_revision(&script) {
        Some(found) if found >= REQUIRED_START_CONTRACT => Ok(found),
        found => Err(StackErrorCode::HostedStartScriptIncompatible.error(format!(
            "the supervisor at `{path}` {observed}, and this runtime needs at least `{START_CONTRACT_MARKER} {REQUIRED_START_CONTRACT}`: revision 2 is what teaches it `NEURA_HARNESS_SDK_PATH` and the gate-SQL fallback for a checkout-shaped layout, both of which this launch depends on",
            path = path.display(),
            observed = found.map_or_else(
                || format!("carries no `{START_CONTRACT_MARKER}` marker at all"),
                |found| format!("stamps `{START_CONTRACT_MARKER} {found}`"),
            ),
        )).with_suggestion(
            "Merge platform PR #1516 (or `origin/staging` at or after it) into the checkout this launch stages, then re-run; `grep -n 'repobox-start-contract' scripts/modal_neura_start.sh` in that worktree shows the revision it is on.",
        )),
    }
}

/// The contract revision a **restart** needs, above the one a launch needs.
///
/// Revision 3 is `scripts/modal_neura_restart.sh` plus the per-service
/// relaunch snippets under `/tmp/neura-run` that it re-executes. The split
/// from [`REQUIRED_START_CONTRACT`] is the point: a revision-2 checkout boots
/// perfectly well and must keep booting, it simply has nothing to restart
/// from, and conflating the two would refuse a launch over a verb the launch
/// does not use.
pub const REQUIRED_RESTART_CONTRACT: u32 = 3;

/// The supervisor script a restart re-enters.
pub const HOSTED_RESTART_SCRIPT: &str = "scripts/modal_neura_restart.sh";

/// Refuse a restart against a checkout whose supervisor wrote no relaunch
/// snippets.
///
/// Read from the HOST worktree, which is the same tree the sync staged, rather
/// than from the sandbox: the answer is identical and a host-side read costs no
/// round trip. A sandbox booted before the checkout was updated is the one case
/// the two disagree, and the refusal is right either way — the running
/// supervisor is the old one, and nothing on disk changes what it already
/// wrote.
///
/// The message names the two-command replacement rather than implying the
/// restart could be made to work: on a pre-revision-3 supervisor there is
/// nothing to restart from.
pub fn ensure_restart_contract(checkout: &Path) -> Result<u32> {
    let path = checkout.join(HOSTED_START_SCRIPT);
    let script = std::fs::read_to_string(&path).map_err(|error| {
        StackErrorCode::HostedStartScriptMissing.error(format!(
            "could not read the supervisor at `{}`: {error}",
            path.display()
        ))
    })?;
    match start_contract_revision(&script) {
        Some(found) if found >= REQUIRED_RESTART_CONTRACT => Ok(found),
        found => Err(StackErrorCode::HostedStartScriptIncompatible.error(format!(
            "platform checkout predates the restart contract; `stack down` + `stack up` instead: the supervisor at `{path}` {observed} and a restart needs at least `{START_CONTRACT_MARKER} {REQUIRED_RESTART_CONTRACT}`, which is what writes the per-service relaunch snippets a restart re-executes",
            path = path.display(),
            observed = found.map_or_else(
                || format!("carries no `{START_CONTRACT_MARKER}` marker at all"),
                |found| format!("stamps `{START_CONTRACT_MARKER} {found}`"),
            ),
        )).with_suggestion(
            "Merge `origin/staging` at or after the platform PR that adds `scripts/modal_neura_restart.sh` into the checkout this sandbox was launched from, then `repobox stack down` and `repobox stack up` once to boot a supervisor that writes the relaunch snippets; `grep -n 'repobox-start-contract' scripts/modal_neura_start.sh` shows the revision a worktree is on.",
        )),
    }
}

/// Everything the hosting-neutral supervisor needs that is not a composition
/// axis and not a credential.
///
/// One struct rather than eight arguments because these values are only ever
/// correct together: `public_url` and `minio_public_url` are the origins the
/// app bakes into its absolute links and its presigned URLs, `git_sha` is the
/// stamp the frontend's release-admission gate compares those links' build
/// against, and a launch that got one of the three from a different source
/// than the others produces a sandbox that answers 200 on `/api/health` and
/// 503 on `/sign-in`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostedBootContract {
    /// The name the supervisor reports in its log and error text, and the one
    /// value of it that also moves the `MinIO` port map.
    pub provider: String,
    /// The `:8080` origin a browser uses. **Stable**, because it is registered
    /// with an identity provider and signed into `MinIO` URLs.
    pub public_url: String,
    /// The `:9000` origin presigned URLs are signed for. A missing or
    /// non-`https` value is fatal inside the supervisor, correctly.
    pub minio_public_url: String,
    /// The 40-hex commit the staged frontend worktree is really at.
    pub git_sha: String,
    /// Whether the supervisor tears down a previous boot before starting.
    pub reset: bool,
    /// The staged harness checkout's `packages/sdk`, when one was staged.
    pub harness_sdk_path: Option<String>,
}

impl HostedBootContract {
    /// `*.parent` of the preview hostname, which is what `next dev` would take
    /// as an allowed dev origin.
    ///
    /// Honest caveat, stated once so nobody spends time on it: this sandbox
    /// runs `next start`, `allowedDevOrigins` is read only by `next dev`, and
    /// the variable is therefore **inert** in a sandbox boot today. It is
    /// composed from the real proxy domain rather than left at Modal's literal
    /// `*.w.modal.host` because a wrong value that is inert today is a wrong
    /// value the day it stops being inert.
    pub fn dev_allowed_origins(&self) -> String {
        let host = self
            .public_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let host = host.split('/').next().unwrap_or(host);
        host.split_once('.')
            .map_or_else(|| host.to_owned(), |(_, parent)| format!("*.{parent}"))
    }
}

/// The hosting-neutral half of the supervisor environment.
///
/// Every name it returns is in [`SUPERVISOR_BOOT_NAMES`], which is what lets
/// `compose_sandbox_env` accept it as launcher-owned and drop any copy the
/// secret store shipped under the same name.
pub fn boot_control_env(contract: &HostedBootContract) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::from([
        (
            "SANDBOX_HOSTED_PROVIDER".to_owned(),
            contract.provider.clone(),
        ),
        ("SANDBOX_PUBLIC_URL".to_owned(), contract.public_url.clone()),
        (
            "SANDBOX_MINIO_PUBLIC_URL".to_owned(),
            contract.minio_public_url.clone(),
        ),
        ("SANDBOX_GIT_SHA".to_owned(), contract.git_sha.clone()),
        (
            "SANDBOX_RESET".to_owned(),
            if contract.reset { "1" } else { "0" }.to_owned(),
        ),
        ("NEURA_PG_MAJOR".to_owned(), HOSTED_PG_MAJOR.to_owned()),
        (
            "DEV_ALLOWED_ORIGINS".to_owned(),
            contract.dev_allowed_origins(),
        ),
    ]);
    // Absent, not empty: the supervisor treats a set-but-wrong value as FATAL,
    // and an empty string is set.
    if let Some(path) = &contract.harness_sdk_path {
        environment.insert("NEURA_HARNESS_SDK_PATH".to_owned(), path.clone());
    }
    environment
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

/// Build the launcher-owned environment for one launch.
///
/// Called once per `stack up`.  Nothing returned here is ever written to a
/// record, an event, or a log line.
pub fn supervisor_control_env(contract: &SupervisorContract) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("NEURA_MODAL_DB".to_owned(), contract.db_mode.clone()),
        (
            "NEURA_SANDBOX_DATA_MODE".to_owned(),
            contract.data_mode.clone(),
        ),
        ("NEURA_SANDBOX_STACK".to_owned(), contract.stack.clone()),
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
        HostedBootContract, SUPERVISOR_BOOT_NAMES, SUPERVISOR_CONTROL_NAMES,
        SUPERVISOR_DB_POSTGRES, SUPERVISOR_DB_XATA, SUPERVISOR_GENERATED_NAMES, SeedRole,
        SupervisorContract, boot_control_env, classify_seed_role, ensure_start_contract,
        is_supervisor_control, is_supervisor_generated, random_token, seed_role_for_checkout,
        start_contract_revision, supervisor_control_env,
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
        let env = supervisor_control_env(&contract);
        let names = env.keys().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(names, SUPERVISOR_CONTROL_NAMES.to_vec());
        assert_eq!(env["NEURA_MODAL_DB"], "postgres");
        assert_eq!(env["NEURA_SANDBOX_DATA_MODE"], "seed");
        assert_eq!(env["NEURA_SANDBOX_STACK"], "full");
        assert!(env.values().all(|value| !value.is_empty()));
    }

    #[test]
    fn xata_contract_reports_no_in_sandbox_postgres() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_XATA);
        assert!(!contract.uses_in_sandbox_postgres());
        assert_eq!(
            supervisor_control_env(&contract)["NEURA_MODAL_DB"],
            "xata"
        );
    }

    #[test]
    fn generated_credentials_are_fresh_per_launch_and_long_enough() {
        let contract = SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES);
        let first = supervisor_control_env(&contract);
        let second = supervisor_control_env(&contract);
        for name in SUPERVISOR_GENERATED_NAMES {
            assert_ne!(
                first[name], second[name],
                "{name} must be regenerated per launch"
            );
        }
        // 24 bytes hex-encoded, plus the `rbx` prefix on the access key.
        assert_eq!(first["MINIO_ROOT_PASSWORD"].len(), 48);
        assert_eq!(first["MINIO_ROOT_USER"].len(), 19);
        // The axes are pure functions of the contract, not random.
        assert_eq!(first["NEURA_MODAL_DB"], second["NEURA_MODAL_DB"]);
    }

    #[test]
    fn the_contract_marker_is_read_from_a_comment_and_the_first_one_wins() {
        assert_eq!(
            start_contract_revision("#!/bin/bash\n# repobox-start-contract: 2\n"),
            Some(2)
        );
        // Indented, and with trailing prose after the number.
        assert_eq!(
            start_contract_revision("  # repobox-start-contract: 3  # bumped\n"),
            Some(3)
        );
        // A second marker further down is an edit in flight, never a promotion.
        assert_eq!(
            start_contract_revision("# repobox-start-contract: 1\n# repobox-start-contract: 9\n"),
            Some(1)
        );
        assert_eq!(start_contract_revision("#!/bin/bash\nexec start\n"), None);
        assert_eq!(
            start_contract_revision("# repobox-start-contract: two\n"),
            None
        );
    }

    /// The marker is the one thing in this module that IS a comment, so the
    /// seed-role reader's comment filter must not be shared with it.
    #[test]
    fn an_old_or_unmarked_supervisor_is_refused_by_name() {
        let directory = tempfile::tempdir().expect("checkout");
        let scripts = directory.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("modal_neura_start.sh");

        // No script at all keeps its own code.
        let error = ensure_start_contract(directory.path()).unwrap_err();
        assert_eq!(error.code, "hosted_start_script_missing");

        std::fs::write(&script, "#!/bin/bash\n# repobox-start-contract: 1\n").unwrap();
        let error = ensure_start_contract(directory.path()).unwrap_err();
        assert_eq!(error.code, "hosted_start_script_incompatible");
        assert!(error.message.contains("repobox-start-contract"));
        assert!(error.message.contains("contract: 1"));
        assert!(
            error
                .suggestion
                .as_deref()
                .is_some_and(|text| text.contains("#1516")),
            "the refusal must name the platform PR that ships the marker"
        );

        std::fs::write(&script, "#!/bin/bash\nexec start\n").unwrap();
        let error = ensure_start_contract(directory.path()).unwrap_err();
        assert!(
            error
                .message
                .contains("no `# repobox-start-contract:` marker")
        );

        std::fs::write(&script, "#!/bin/bash\n# repobox-start-contract: 2\n").unwrap();
        assert_eq!(ensure_start_contract(directory.path()).unwrap(), 2);
        // A newer supervisor is accepted: the marker is a floor, not a pin.
        std::fs::write(&script, "# repobox-start-contract: 7\n").unwrap();
        assert_eq!(ensure_start_contract(directory.path()).unwrap(), 7);
    }

    #[test]
    fn the_boot_contract_names_are_launcher_owned_and_never_the_vault_s() {
        let mut sorted = SUPERVISOR_BOOT_NAMES.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, SUPERVISOR_BOOT_NAMES.to_vec());
        for name in SUPERVISOR_BOOT_NAMES {
            assert!(is_supervisor_control(name), "{name} must be launcher-owned");
            // None of them is a credential, so none is regenerated per launch.
            assert!(!is_supervisor_generated(name));
        }
        // The two lists stay disjoint: one is Modal's composition, the other
        // is the hosting-neutral contract, and a name in both would be set
        // twice from two different places.
        for name in SUPERVISOR_CONTROL_NAMES {
            assert!(!SUPERVISOR_BOOT_NAMES.contains(&name), "{name} is in both");
        }
    }

    fn boot_contract() -> HostedBootContract {
        HostedBootContract {
            provider: "daytona".to_owned(),
            public_url: "https://8080-sb.daytonaproxy01.net".to_owned(),
            minio_public_url: "https://9000-sb.daytonaproxy01.net".to_owned(),
            git_sha: "a".repeat(40),
            reset: false,
            harness_sdk_path: None,
        }
    }

    #[test]
    fn the_boot_environment_is_exactly_the_boot_names_minus_the_optional_one() {
        let environment = boot_control_env(&boot_contract());
        assert_eq!(environment["SANDBOX_HOSTED_PROVIDER"], "daytona");
        assert_eq!(environment["SANDBOX_RESET"], "0");
        assert_eq!(environment["NEURA_PG_MAJOR"], "18");
        // Absent rather than empty: the supervisor treats a set-but-wrong
        // harness path as FATAL, and an empty string is set.
        assert!(!environment.contains_key("NEURA_HARNESS_SDK_PATH"));
        for name in environment.keys() {
            assert!(SUPERVISOR_BOOT_NAMES.contains(&name.as_str()), "{name}");
        }

        let warm = boot_control_env(&HostedBootContract {
            reset: true,
            harness_sdk_path: Some("/workspace/neura-harness/packages/sdk".to_owned()),
            ..boot_contract()
        });
        assert_eq!(warm["SANDBOX_RESET"], "1");
        assert_eq!(
            warm["NEURA_HARNESS_SDK_PATH"],
            "/workspace/neura-harness/packages/sdk"
        );
        assert_eq!(warm.len(), SUPERVISOR_BOOT_NAMES.len());
    }

    /// The wildcard goes on the hostname's PARENT, so it survives the sandbox
    /// id changing and keeps Modal's historical `*.w.modal.host` shape.
    #[test]
    fn dev_allowed_origins_wildcards_the_parent_domain() {
        assert_eq!(
            boot_contract().dev_allowed_origins(),
            "*.daytonaproxy01.net"
        );
        let single = HostedBootContract {
            public_url: "https://localhost".to_owned(),
            ..boot_contract()
        };
        assert_eq!(single.dev_allowed_origins(), "localhost");
    }

    #[test]
    fn the_data_mode_axis_translates_the_cli_spelling_exactly_once() {
        let seeded = SupervisorContract::from_db_mode(SUPERVISOR_DB_POSTGRES);
        assert!(!seeded.needs_staged_dump());
        let cloned = seeded.with_data_mode(super::SUPERVISOR_DATA_MODE_PREPROD_CLONE);
        assert_eq!(cloned.data_mode, "preprod-clone");
        assert!(cloned.needs_staged_dump());
        assert_eq!(
            supervisor_control_env(&cloned)["NEURA_SANDBOX_DATA_MODE"],
            "preprod-clone"
        );
    }

    #[test]
    fn random_token_spans_multiple_uuid_draws() {
        let token = random_token(40);
        assert_eq!(token.len(), 80);
        assert!(token.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(token, random_token(40));
    }
}
