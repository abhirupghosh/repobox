//! Stable, machine-readable errors for the `repobox stack` command family.

use crate::error::{ErrorKind, RepoboxError};

/// Every refusal exposed by the stack resolver and runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackErrorCode {
    WorkspaceManifestNotFound,
    WorkspaceManifestInvalid,
    WorkspaceMemberMissing,
    UnknownBinding,
    IllegalModeForKind,
    ConflictingModeFlags,
    SharedTemporalRefused,
    MigrationAgainstSharedDataRefused,
    RedisNeverShared,
    NatsRequiredForOutbox,
    SharedFrontendIsShared,
    WriteEscalationRequiresApproval,
    BuildArgChangeRequiresRebuild,
    LocalPortUnavailable,
    LocalStateNotReady,
    SecretsBundleUnavailable,
    BaseEnvironmentAttachOnly,
    StackNotRunning,
    UnknownTemplateReference,
    BindingCycleDetected,
    StackStateInvalid,
    ProviderBranchListingUnavailable,
    ProviderOperationUnsupported,
    SecretSourceUnavailable,
    SecretBundleFailed,
    SecretSourceUnauthorized,
    SharedDatabaseCredentialUnproven,
    WriteEscalationInvalidMode,
    WorkspaceBranchXataInvalid,
    WorkspaceBranchConfirmationRequired,
    WorkspaceBranchIdentityUnverified,
    WorkspaceBranchPreflightRequired,
    WorkspaceBranchCleanupIncomplete,
    RuntimeSupervisorCleanupIncomplete,
    RuntimeSupervisorStopFailed,
    RuntimeInstanceNotFound,
    ImageReferenceIncomplete,
    ImageModeIllegalForState,
    ImageDigestUnresolved,
    ImageRegistryUnauthenticated,
    ImageBuildArgMismatch,
    DaytonaApiKeyMissing,
    HostedRuntimeRequired,
    HostedRuntimeUnknown,
    HostedRuntimeConflict,
    HostedRuntimeMixedWithBindings,
    HostedRuntimeNameCollidesWithBinding,
    HostedShareUnsupported,
    HostedSharedPostgresRefused,
    HostedSdkUnavailable,
    HostedCheckoutLockHeld,
    HostedRecordPermission,
    HostedSecretNotAllowlisted,
    HostedNpmrcLiteralCredential,
    HostedStartScriptMissing,
    HostedStartScriptIncompatible,
    HostedRootMissing,
    HostedSnapshotMissing,
    HostedSnapshotInactive,
    HostedQuotaExhausted,
    HostedDataDumpUnsupported,
    HostedDataDumpUnavailable,
    HostedDataDumpInvalid,
    HostedNotReadyTimeout,
    HostedPreviewUnavailable,
    HostedDesktopUnavailable,
    HostedDesktopPortUnknown,
    HostedSandboxExited,
    HostedSupervisorExited,
    HostedSandboxAbsent,
    HostedSandboxStopped,
    HostedBundleFailed,
    HostedSyncFailed,
    HostedRestartFailed,
    HostedLogSourceUnknown,
    HostedLogUnavailable,
    HostedOperationUnsupported,
    HostedSecretSourceUnsupported,
    HostedSidecarFailed,
    HostedSidecarTimeout,
    HostedTerminateUnproven,
    HostedRestartUnsupported,
    HostedBranchUnsupported,
    HostedStackActive,
    LocalStackActive,
}

impl StackErrorCode {
    /// The complete stable catalog, in documentation order.
    pub const ALL: &'static [Self] = &[
        Self::WorkspaceManifestNotFound,
        Self::WorkspaceManifestInvalid,
        Self::WorkspaceMemberMissing,
        Self::UnknownBinding,
        Self::IllegalModeForKind,
        Self::ConflictingModeFlags,
        Self::SharedTemporalRefused,
        Self::MigrationAgainstSharedDataRefused,
        Self::RedisNeverShared,
        Self::NatsRequiredForOutbox,
        Self::SharedFrontendIsShared,
        Self::WriteEscalationRequiresApproval,
        Self::BuildArgChangeRequiresRebuild,
        Self::LocalPortUnavailable,
        Self::LocalStateNotReady,
        Self::SecretsBundleUnavailable,
        Self::BaseEnvironmentAttachOnly,
        Self::StackNotRunning,
        Self::UnknownTemplateReference,
        Self::BindingCycleDetected,
        Self::StackStateInvalid,
        Self::ProviderBranchListingUnavailable,
        Self::ProviderOperationUnsupported,
        Self::SecretSourceUnavailable,
        Self::SecretBundleFailed,
        Self::SecretSourceUnauthorized,
        Self::SharedDatabaseCredentialUnproven,
        Self::WriteEscalationInvalidMode,
        Self::WorkspaceBranchXataInvalid,
        Self::WorkspaceBranchConfirmationRequired,
        Self::WorkspaceBranchIdentityUnverified,
        Self::WorkspaceBranchPreflightRequired,
        Self::WorkspaceBranchCleanupIncomplete,
        Self::RuntimeSupervisorCleanupIncomplete,
        Self::RuntimeSupervisorStopFailed,
        Self::RuntimeInstanceNotFound,
        Self::ImageReferenceIncomplete,
        Self::ImageModeIllegalForState,
        Self::ImageDigestUnresolved,
        Self::ImageRegistryUnauthenticated,
        Self::ImageBuildArgMismatch,
        Self::DaytonaApiKeyMissing,
        Self::HostedRuntimeRequired,
        Self::HostedRuntimeUnknown,
        Self::HostedRuntimeConflict,
        Self::HostedRuntimeMixedWithBindings,
        Self::HostedRuntimeNameCollidesWithBinding,
        Self::HostedShareUnsupported,
        Self::HostedSharedPostgresRefused,
        Self::HostedSdkUnavailable,
        Self::HostedCheckoutLockHeld,
        Self::HostedRecordPermission,
        Self::HostedSecretNotAllowlisted,
        Self::HostedNpmrcLiteralCredential,
        Self::HostedStartScriptMissing,
        Self::HostedStartScriptIncompatible,
        Self::HostedRootMissing,
        Self::HostedSnapshotMissing,
        Self::HostedSnapshotInactive,
        Self::HostedQuotaExhausted,
        Self::HostedDataDumpUnsupported,
        Self::HostedDataDumpUnavailable,
        Self::HostedDataDumpInvalid,
        Self::HostedNotReadyTimeout,
        Self::HostedPreviewUnavailable,
        Self::HostedDesktopUnavailable,
        Self::HostedDesktopPortUnknown,
        Self::HostedSandboxExited,
        Self::HostedSupervisorExited,
        Self::HostedSandboxAbsent,
        Self::HostedSandboxStopped,
        Self::HostedBundleFailed,
        Self::HostedSyncFailed,
        Self::HostedRestartFailed,
        Self::HostedLogSourceUnknown,
        Self::HostedLogUnavailable,
        Self::HostedOperationUnsupported,
        Self::HostedSecretSourceUnsupported,
        Self::HostedSidecarFailed,
        Self::HostedSidecarTimeout,
        Self::HostedTerminateUnproven,
        Self::HostedRestartUnsupported,
        Self::HostedBranchUnsupported,
        Self::HostedStackActive,
        Self::LocalStackActive,
    ];

    /// The stable `snake_case` value carried in a JSON error envelope.
    pub const fn code(self) -> &'static str {
        match self {
            Self::WorkspaceManifestNotFound => "workspace_manifest_not_found",
            Self::WorkspaceManifestInvalid => "workspace_manifest_invalid",
            Self::WorkspaceMemberMissing => "workspace_member_missing",
            Self::UnknownBinding => "unknown_binding",
            Self::IllegalModeForKind => "illegal_mode_for_kind",
            Self::ConflictingModeFlags => "conflicting_mode_flags",
            Self::SharedTemporalRefused => "shared_temporal_refused",
            Self::MigrationAgainstSharedDataRefused => "migration_against_shared_data_refused",
            Self::RedisNeverShared => "redis_never_shared",
            Self::NatsRequiredForOutbox => "nats_required_for_outbox",
            Self::SharedFrontendIsShared => "shared_frontend_is_shared",
            Self::WriteEscalationRequiresApproval => "write_escalation_requires_approval",
            Self::BuildArgChangeRequiresRebuild => "build_arg_change_requires_rebuild",
            Self::LocalPortUnavailable => "local_port_unavailable",
            Self::LocalStateNotReady => "local_state_not_ready",
            Self::SecretsBundleUnavailable => "secrets_bundle_unavailable",
            Self::BaseEnvironmentAttachOnly => "base_environment_attach_only",
            Self::StackNotRunning => "stack_not_running",
            Self::UnknownTemplateReference => "unknown_template_reference",
            Self::BindingCycleDetected => "binding_cycle_detected",
            Self::StackStateInvalid => "stack_state_invalid",
            Self::ProviderBranchListingUnavailable => "provider_branch_listing_unavailable",
            Self::ProviderOperationUnsupported => "provider_operation_unsupported",
            Self::SecretSourceUnavailable => "secret_source_unavailable",
            Self::SecretBundleFailed => "secret_bundle_failed",
            Self::SecretSourceUnauthorized => "secret_source_unauthorized",
            Self::SharedDatabaseCredentialUnproven => "shared_database_credential_unproven",
            Self::WriteEscalationInvalidMode => "write_escalation_invalid_mode",
            Self::WorkspaceBranchXataInvalid => "workspace_branch_xata_invalid",
            Self::WorkspaceBranchConfirmationRequired => "workspace_branch_confirmation_required",
            Self::WorkspaceBranchIdentityUnverified => "workspace_branch_identity_unverified",
            Self::WorkspaceBranchPreflightRequired => "workspace_branch_preflight_required",
            Self::WorkspaceBranchCleanupIncomplete => "workspace_branch_cleanup_incomplete",
            Self::RuntimeSupervisorCleanupIncomplete => "runtime_supervisor_cleanup_incomplete",
            Self::RuntimeSupervisorStopFailed => "runtime_supervisor_stop_failed",
            Self::RuntimeInstanceNotFound => "runtime_instance_not_found",
            Self::ImageReferenceIncomplete => "image_reference_incomplete",
            Self::ImageModeIllegalForState => "image_mode_illegal_for_state",
            Self::ImageDigestUnresolved => "image_digest_unresolved",
            Self::ImageRegistryUnauthenticated => "image_registry_unauthenticated",
            Self::ImageBuildArgMismatch => "image_build_arg_mismatch",
            Self::DaytonaApiKeyMissing => "daytona_api_key_missing",
            Self::HostedRuntimeRequired => "hosted_runtime_required",
            Self::HostedRuntimeUnknown => "hosted_runtime_unknown",
            Self::HostedRuntimeConflict => "hosted_runtime_conflict",
            Self::HostedRuntimeMixedWithBindings => "hosted_runtime_mixed_with_bindings",
            Self::HostedRuntimeNameCollidesWithBinding => {
                "hosted_runtime_name_collides_with_binding"
            }
            Self::HostedShareUnsupported => "hosted_share_unsupported",
            Self::HostedSharedPostgresRefused => "hosted_shared_postgres_refused",
            Self::HostedSdkUnavailable => "hosted_sdk_unavailable",
            Self::HostedCheckoutLockHeld => "hosted_checkout_lock_held",
            Self::HostedRecordPermission => "hosted_record_permission",
            Self::HostedSecretNotAllowlisted => "hosted_secret_not_allowlisted",
            Self::HostedNpmrcLiteralCredential => "hosted_npmrc_literal_credential",
            Self::HostedStartScriptMissing => "hosted_start_script_missing",
            Self::HostedStartScriptIncompatible => "hosted_start_script_incompatible",
            Self::HostedRootMissing => "hosted_root_missing",
            Self::HostedSnapshotMissing => "hosted_snapshot_missing",
            Self::HostedSnapshotInactive => "hosted_snapshot_inactive",
            Self::HostedQuotaExhausted => "hosted_quota_exhausted",
            Self::HostedDataDumpUnsupported => "hosted_data_dump_unsupported",
            Self::HostedDataDumpUnavailable => "hosted_data_dump_unavailable",
            Self::HostedDataDumpInvalid => "hosted_data_dump_invalid",
            Self::HostedSandboxStopped => "hosted_sandbox_stopped",
            Self::HostedBundleFailed => "hosted_bundle_failed",
            Self::HostedSyncFailed => "hosted_sync_failed",
            Self::HostedRestartFailed => "hosted_restart_failed",
            Self::HostedNotReadyTimeout => "hosted_not_ready_timeout",
            Self::HostedPreviewUnavailable => "hosted_preview_unavailable",
            Self::HostedDesktopUnavailable => "hosted_desktop_unavailable",
            Self::HostedDesktopPortUnknown => "hosted_desktop_port_unknown",
            Self::HostedSandboxExited => "hosted_sandbox_exited",
            Self::HostedSupervisorExited => "hosted_supervisor_exited",
            Self::HostedSandboxAbsent => "hosted_sandbox_absent",
            Self::HostedLogSourceUnknown => "hosted_log_source_unknown",
            Self::HostedLogUnavailable => "hosted_log_unavailable",
            Self::HostedOperationUnsupported => "hosted_operation_unsupported",
            Self::HostedSecretSourceUnsupported => "hosted_secret_source_unsupported",
            Self::HostedSidecarFailed => "hosted_sidecar_failed",
            Self::HostedSidecarTimeout => "hosted_sidecar_timeout",
            Self::HostedTerminateUnproven => "hosted_terminate_unproven",
            Self::HostedRestartUnsupported => "hosted_restart_unsupported",
            Self::HostedBranchUnsupported => "hosted_branch_unsupported",
            Self::HostedStackActive => "hosted_stack_active",
            Self::LocalStackActive => "local_stack_active",
        }
    }

    /// The frozen error kind, and therefore exit code, for this refusal.
    pub const fn kind(self) -> ErrorKind {
        match self {
            Self::WorkspaceManifestNotFound
            | Self::UnknownBinding
            | Self::StackNotRunning
            | Self::SecretSourceUnavailable
            | Self::RuntimeInstanceNotFound
            | Self::ImageDigestUnresolved => ErrorKind::NotFound,
            Self::WorkspaceManifestInvalid
            | Self::WorkspaceMemberMissing
            | Self::IllegalModeForKind
            | Self::ConflictingModeFlags
            | Self::SharedFrontendIsShared
            | Self::WriteEscalationRequiresApproval
            | Self::UnknownTemplateReference
            | Self::BindingCycleDetected
            | Self::ProviderOperationUnsupported
            | Self::WriteEscalationInvalidMode
            | Self::WorkspaceBranchXataInvalid
            | Self::WorkspaceBranchConfirmationRequired
            | Self::ImageReferenceIncomplete
            | Self::ImageModeIllegalForState
            | Self::ImageBuildArgMismatch
            | Self::HostedRuntimeRequired
            | Self::HostedRuntimeUnknown
            | Self::HostedRuntimeConflict
            | Self::HostedRuntimeMixedWithBindings
            | Self::HostedRuntimeNameCollidesWithBinding
            | Self::HostedShareUnsupported
            | Self::HostedSharedPostgresRefused
            | Self::HostedSdkUnavailable
            | Self::HostedCheckoutLockHeld
            | Self::HostedRecordPermission
            | Self::HostedSecretNotAllowlisted
            | Self::HostedNpmrcLiteralCredential
            | Self::HostedStartScriptMissing
            | Self::HostedStartScriptIncompatible
            | Self::HostedRootMissing
            | Self::DaytonaApiKeyMissing
            | Self::HostedSnapshotMissing
            | Self::HostedSnapshotInactive
            | Self::HostedQuotaExhausted
            | Self::HostedDataDumpUnsupported
            | Self::HostedDataDumpUnavailable
            | Self::HostedDataDumpInvalid
            | Self::HostedPreviewUnavailable
            | Self::HostedDesktopUnavailable
            | Self::HostedDesktopPortUnknown
            | Self::HostedTerminateUnproven
            | Self::HostedRestartUnsupported
            | Self::HostedBranchUnsupported
            | Self::HostedStackActive
            | Self::HostedLogSourceUnknown
            | Self::LocalStackActive
            | Self::HostedOperationUnsupported
            | Self::HostedSecretSourceUnsupported => ErrorKind::Usage,
            Self::SharedTemporalRefused
            | Self::MigrationAgainstSharedDataRefused
            | Self::RedisNeverShared
            | Self::NatsRequiredForOutbox
            | Self::BuildArgChangeRequiresRebuild
            | Self::LocalPortUnavailable
            | Self::BaseEnvironmentAttachOnly
            | Self::StackStateInvalid
            | Self::SharedDatabaseCredentialUnproven
            | Self::WorkspaceBranchIdentityUnverified
            | Self::WorkspaceBranchPreflightRequired
            | Self::WorkspaceBranchCleanupIncomplete => ErrorKind::Conflict,
            Self::SecretsBundleUnavailable
            | Self::ProviderBranchListingUnavailable
            | Self::SecretBundleFailed
            | Self::RuntimeSupervisorCleanupIncomplete
            | Self::RuntimeSupervisorStopFailed
            | Self::HostedSidecarFailed
            | Self::HostedSidecarTimeout
            | Self::HostedNotReadyTimeout
            | Self::HostedSandboxExited
            | Self::HostedSupervisorExited
            | Self::HostedSandboxAbsent
            | Self::HostedSandboxStopped
            | Self::HostedBundleFailed
            | Self::HostedSyncFailed
            | Self::HostedRestartFailed
            | Self::HostedLogUnavailable
            | Self::LocalStateNotReady => ErrorKind::Runtime,
            Self::SecretSourceUnauthorized | Self::ImageRegistryUnauthenticated => {
                ErrorKind::Authentication
            }
        }
    }

    /// Concrete recovery guidance included with every catalog error.
    pub const fn suggestion(self) -> &'static str {
        match self {
            Self::WorkspaceManifestNotFound => {
                "Add `repobox.workspace.yml` at the workspace root, or re-run with `--repo PATH` pointing to a workspace."
            }
            Self::WorkspaceManifestInvalid => {
                "Read the validation message, run `repobox help stack --json` for manifest rules, fix `repobox.workspace.yml`, and retry."
            }
            Self::WorkspaceMemberMissing => {
                "Clone the member repository the message names into the absolute path it names, or correct that member's `path` in `repobox.workspace.yml`, then retry."
            }
            Self::UnknownBinding => {
                "Run `repobox agent-context --json` to list workspace bindings, then retry with one of those names."
            }
            Self::IllegalModeForKind => {
                "Run `repobox agent-context --json` to inspect the binding's legal modes, then choose a listed mode flag."
            }
            Self::ConflictingModeFlags => {
                "Choose only one of `--shared`, `--local`, `--branch`, `--hosted`, or `--off` for the binding and retry."
            }
            Self::SharedTemporalRefused => {
                "Re-run with `--shared temporal --yes` to accept preprod task-queue polling, or drop `--local worker`."
            }
            Self::MigrationAgainstSharedDataRefused => {
                "Run `repobox stack up --branch postgres`, then re-run the migration with `repobox stack exec`."
            }
            Self::RedisNeverShared => {
                "Re-run with `--local redis`, or use `--off redis` when the selected services do not need Redis."
            }
            Self::NatsRequiredForOutbox => "Re-run with `--local nats`, or drop `--local outbox`.",
            Self::SharedFrontendIsShared => {
                "Add `--local web` to exercise the local API through the UI, or drop `--local api`."
            }
            Self::WriteEscalationRequiresApproval => {
                "Review the stack plan, then re-run with `--write --yes` to approve shared-data writes."
            }
            Self::BuildArgChangeRequiresRebuild => {
                "Run `repobox stack down`, then re-run `repobox stack up` so the service is rebuilt with the new build argument."
            }
            Self::LocalPortUnavailable => {
                "Stop the process using the port, or change the binding's local port in `repobox.workspace.yml`, then re-run `repobox stack up`."
            }
            Self::LocalStateNotReady => {
                "Run `repobox stack logs SERVICE` to see why the container never began answering, then re-run `repobox stack up`."
            }
            Self::SecretsBundleUnavailable => {
                "Run `infisical login` or `railway login` for the configured secret source, then retry `repobox stack up`."
            }
            Self::BaseEnvironmentAttachOnly => {
                "Run `unset REPOBOX_BRANCH REPOBOX_ENV`; then attach with `repobox stack up --shared postgres`, or select a non-base environment with `repobox stack up --environment NON_BASE --branch postgres`."
            }
            Self::StackNotRunning => {
                "Run `repobox stack up` for this workspace and environment, then retry the command."
            }
            Self::UnknownTemplateReference => {
                "Run `repobox help stack --json`, replace the unknown template reference in `repobox.workspace.yml`, and retry."
            }
            Self::BindingCycleDetected => {
                "Inspect `repobox.workspace.yml`, remove the reported publishes/consumes cycle, and retry `repobox stack up`."
            }
            Self::StackStateInvalid => {
                "Do not signal processes or delete state blindly; inspect `repobox stack status --json` and repair the reported state or process identity before retrying."
            }
            Self::ProviderBranchListingUnavailable => {
                "Retry `repobox stack list --remote --json` and confirm complete provider timestamps before running prune."
            }
            Self::ProviderOperationUnsupported => {
                "Run `repobox agent-context --json` to inspect the configured provider, then choose an operation that provider supports."
            }
            Self::SecretSourceUnavailable => {
                "Run `infisical login` or configure a Railway token, then retry `repobox stack up`."
            }
            Self::SecretBundleFailed => {
                "Verify the configured Infisical or Railway bundle path, then retry `repobox stack up --json --no-input`."
            }
            Self::SecretSourceUnauthorized => {
                "Run `infisical login` or refresh the configured Railway token, then retry `repobox stack up`."
            }
            Self::SharedDatabaseCredentialUnproven => {
                "Run `infisical secrets get XATA_PREPROD_RO_URL --env=preprod --path=/repobox --plain >/dev/null`, then retry `repobox stack up --shared postgres`."
            }
            Self::WriteEscalationInvalidMode => {
                "Remove --write, or select shared postgres before requesting one-invocation app-role access."
            }
            Self::WorkspaceBranchXataInvalid => {
                "Inspect the committed workspace descriptor and choose a derived `rbx-` target; never add a credential or connection URL to the manifest."
            }
            Self::WorkspaceBranchConfirmationRequired => {
                "Review the dry-run plan, then re-run the same command with `--yes`; do not bypass lifecycle checks."
            }
            Self::WorkspaceBranchIdentityUnverified => {
                "Inspect the durable lifecycle state and immutable provider ID; never retry or delete by branch name."
            }
            Self::WorkspaceBranchPreflightRequired => {
                "Inspect the durable lifecycle state and rerun the locked preflight after correcting its reported check; never bypass it."
            }
            Self::WorkspaceBranchCleanupIncomplete => {
                "Inspect the durable lifecycle state and immutable provider ID; never infer a delete target from the branch name."
            }
            Self::RuntimeSupervisorCleanupIncomplete => {
                "Retry `repobox stack down`; do not remove the durable lifecycle journal manually."
            }
            Self::RuntimeSupervisorStopFailed => {
                "Retry `repobox stack down`; the durable cleanup identities and reports remain available."
            }
            Self::RuntimeInstanceNotFound => {
                "Run `repobox stack status --json` and retry with a listed runtime instance or service."
            }
            Self::ImageReferenceIncomplete => {
                "Set `image.digest` (preferred) or `image.tag` plus `registry` and `repository` in `repobox.workspace.yml`."
            }
            Self::ImageModeIllegalForState => {
                "Use `--shared`, `--local`, `--branch`, or `--off` for state; reserve `--image` for code bindings."
            }
            Self::ImageDigestUnresolved => {
                "Pin `image.digest` in the manifest, or confirm the tag exists and is reachable."
            }
            Self::ImageRegistryUnauthenticated => {
                "Re-authenticate with the registry, then retry `repobox stack up`."
            }
            Self::ImageBuildArgMismatch => {
                "Rebuild and republish the image with the current build arguments, or select a digest whose baked `Config.Env` / `org.repobox.build_arg.*` values match."
            }
            Self::DaytonaApiKeyMissing => {
                "Export `DAYTONA_API_KEY` in the environment that runs repobox (it is never injected into the sandbox and is never read from a `.env` file), then retry `repobox stack up --runtime daytona`."
            }
            Self::HostedRuntimeRequired => {
                "Pass `--runtime modal` to select the whole-stack Modal runtime, or drop `--hosted BINDING` until railway hosted bindings ship."
            }
            Self::HostedRuntimeUnknown => {
                "Upgrade repobox to a build that drives the provider named in this message; the sandbox may still exist and bill, so remove it in that provider's dashboard if no upgrade is available."
            }
            Self::HostedRuntimeConflict => {
                "Name one runtime: use `--runtime daytona` or `--runtime modal`, and drop the other selector."
            }
            Self::HostedRuntimeMixedWithBindings => {
                "Use `--runtime modal` alone; leftover `--hosted BINDING` cannot share one whole-stack sandbox."
            }
            Self::HostedRuntimeNameCollidesWithBinding => {
                "Rename the workspace binding this message names, or drop the `--runtime` selector of that name."
            }
            Self::HostedShareUnsupported => {
                "Drop `--share`; Modal already publishes encrypted tunnels."
            }
            Self::HostedSharedPostgresRefused => {
                "Re-run with `--local postgres` for in-sandbox Postgres; shared preprod Postgres is refused under `--hosted modal`, and host Xata (`--branch postgres`) is not wired yet."
            }
            Self::HostedSdkUnavailable => {
                "Install uv with Python 3.12 so `uv run --with modal --python 3.12` can start the Modal sidecar, then retry `repobox stack up --hosted modal`."
            }
            Self::HostedCheckoutLockHeld => {
                "Wait for the in-flight `repobox stack up --hosted modal` from this checkout to finish, or run `repobox stack down` to release the checkout lock, then retry."
            }
            Self::HostedRecordPermission => {
                "Ensure the XDG hosted record directory is writable by this user, then retry `repobox stack up --hosted modal`."
            }
            Self::HostedSecretNotAllowlisted => {
                "Remove the non-allowlisted secret or restore an env-ref whose name is in the hosted SECRET_ALLOWLIST, then retry `repobox stack up --hosted modal`."
            }
            Self::HostedNpmrcLiteralCredential => {
                "Replace literal `_authToken`/`_auth`/`_password` values in the frontend `.npmrc` with `${NPM_TOKEN}`, then retry `repobox stack up --hosted modal`."
            }
            Self::HostedStartScriptMissing => {
                "Add `scripts/modal_neura_start.sh` to the checkout (platform artifact), then retry `repobox stack up --hosted modal`."
            }
            Self::HostedStartScriptIncompatible => {
                "Merge platform PR #1516 (or a later `origin/staging`) into the checkout this launch stages so `scripts/modal_neura_start.sh` carries `# repobox-start-contract: 2`, then retry; `repobox stack up --runtime daytona --data seed` is not a way around it, because the marker also gates the harness-from-worktree install."
            }
            Self::HostedRootMissing => {
                "Point the flag named in this message at a git worktree that exists on this host. `--frontend-root` and `--harness-root` are explicit and are never discovered, so a moved or not-yet-cloned checkout is refused here rather than staged as an empty tree."
            }
            Self::HostedSnapshotMissing => {
                "Run `repobox stack status --json` to see the snapshot this workspace resolves to, build it with the Daytona snapshot tooling, then retry the launch."
            }
            Self::HostedSnapshotInactive => {
                "Re-activate the snapshot this message names in the Daytona dashboard and retry the launch; the snapshot's contents are intact and do not need rebuilding."
            }
            Self::HostedQuotaExhausted => {
                "Run `repobox stack down --delete` on a workspace you are finished with to free the CPU, memory, or disk this message names, or ask Daytona support to raise the per-sandbox cap it names, then retry."
            }
            Self::HostedDataDumpUnsupported => {
                "Add the six `REPOBOX_R2_*` keys to this repo's Infisical `<env>:/repobox` path (see docs/r2-convention.md), or launch with the seeded data mode instead of the published dump."
            }
            Self::HostedDataDumpUnavailable => {
                "Re-run the dump refresh job for the source environment this message names so `latest.json` and its timestamped directory agree again, then retry; do not fall back to an older dump directory."
            }
            Self::HostedDataDumpInvalid => {
                "Fix the refresh job so `preprod.dump.meta.json` carries exactly the eight RLS gate keys and nothing else, re-publish the dump, then retry."
            }
            Self::HostedPreviewUnavailable => {
                "Run `repobox stack status --json` to read the sandbox's state, `repobox stack up --runtime daytona` to resume it if it is stopped, and retry; if the message names the expiry bounds instead, re-run `repobox stack url` with `--expires` between 60 and 86400 seconds."
            }
            Self::HostedDesktopUnavailable => {
                "Run `repobox stack status --json` to confirm the sandbox is running, then retry `repobox stack url --desktop`, which starts the desktop itself; if computer_use keeps refusing, the sandbox's image has no desktop stack and needs rebuilding from the repobox base snapshot."
            }
            Self::HostedDesktopPortUnknown => {
                "The desktop reported a status but nothing is listening on a noVNC port, so no URL was signed. Retry `repobox stack url --desktop` once -- websockify takes a few seconds to bind -- and if the port list in the message still shows no 6080, read `repobox stack logs --json` and restart the sandbox with `repobox stack down` then `repobox stack up --runtime daytona`."
            }
            Self::HostedSupervisorExited => {
                "The sandbox is healthy and the stack inside it is not. Read `repobox stack logs supervisor` for the phase it died on, fix the cause in the checkout, then `repobox stack up --runtime daytona` again -- a resume re-runs the supervisor over the same filesystem. Do not `stack down --delete` for this: the sandbox is fine."
            }
            Self::HostedSandboxStopped => {
                "Run `repobox stack up --runtime daytona` to resume the stopped sandbox this workspace recorded, or `repobox stack down --delete` to remove it; a stopped sandbox still costs disk."
            }
            Self::HostedBundleFailed => {
                "Run `git status` in the worktree the message names to confirm it is a readable git repository, then retry `repobox stack up --runtime daytona`."
            }
            Self::HostedSyncFailed => {
                "Read the apply output in the message, then re-run `repobox stack sync --runtime daytona`; add `--dry-run` first to see which repository, bundle shape and size the next attempt would send."
            }
            Self::HostedRestartFailed => {
                "Read the restart output in the message for the `reason=` line it names, fix the cause in the worktree, then `repobox stack sync --restart`; the sandbox is still running, so do not run `repobox stack down`."
            }
            Self::HostedSidecarFailed => {
                "Read the redacted sidecar stderr in the message, fix the reported Modal failure, then retry `repobox stack up --hosted modal`; run `repobox stack down --force` first if a hosted record was left behind."
            }
            Self::HostedSidecarTimeout => {
                "Retry `repobox stack up --hosted modal`, or raise `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` when a cold image bake legitimately needs longer; run `repobox stack down --force` to clear the record the timed-out launch left behind."
            }
            Self::HostedTerminateUnproven => {
                "Re-run `repobox stack down --force` to delete the hosted record named in this message and release the checkout lock; the Modal sandbox may still be running until its TTL, so terminate it in the Modal dashboard too."
            }
            Self::HostedRestartUnsupported => {
                "Run `repobox stack down` (add `--force` if the teardown cannot prove the sandbox is gone) and then `repobox stack up --hosted modal` to replace the sandbox; to run a command inside the sandbox you already have, use `repobox stack exec` instead."
            }
            Self::HostedBranchUnsupported => {
                "Re-run with `--local postgres` for in-sandbox Postgres; `--branch postgres` under `--hosted modal` needs host Xata provisioning that is not wired yet."
            }
            Self::HostedStackActive => {
                "Run `repobox stack down` to terminate the hosted sandbox recorded for this environment before starting another stack for it, adding `--force` if the teardown cannot prove the sandbox is gone."
            }
            Self::LocalStackActive => {
                "Run `repobox stack down` to stop the local stack for this environment before launching a hosted sandbox for it."
            }
            Self::HostedNotReadyTimeout => {
                "Read `repobox stack logs --json` for the sandbox supervisor log, re-probe with `repobox stack status --json`, whose `liveness` says whether the sandbox is still running, then run `repobox stack down` to terminate the sandbox this launch left recorded."
            }
            Self::HostedSandboxAbsent => {
                "No action is required for the sandbox itself: the Modal control plane reports no sandbox under the recorded name, so there is nothing left to terminate. Re-run `repobox stack prune --older-than 0h` if a launch record naming it is still on this machine."
            }
            Self::HostedSandboxExited => {
                "Read `repobox stack logs --json` for the supervisor output that ends at this exit, then run `repobox stack down` to clear the record the exited sandbox left behind, adding `--force` if the teardown cannot prove the sandbox is gone."
            }
            Self::HostedLogSourceUnknown => {
                "Re-run `repobox stack logs SOURCE --json` with one of the hosted log sources listed in this message, or omit the argument to read the sandbox supervisor log."
            }
            Self::HostedLogUnavailable => {
                "Read `repobox stack logs --json` for the supervisor log, which exists from the first second of boot, and check `repobox stack status --json` for whether the sandbox is still running before retrying this source."
            }
            Self::HostedOperationUnsupported => {
                "Use `repobox stack status --json`, `repobox stack url --json`, or `repobox stack logs --json` to observe the hosted sandbox, and `repobox stack down` to terminate it."
            }
            Self::HostedSecretSourceUnsupported => {
                "Set `secrets.source: infisical` in the workspace manifest, or drop `--hosted modal` until the Modal runtime can compose your secret source."
            }
        }
    }

    /// The catalog entry carrying this stable code, when there is one.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|entry| entry.code() == code)
    }

    /// Recovery guidance for a failure raised while running a caller's own
    /// command inside a sandbox that is already up.
    ///
    /// The catalog suggestions for the sidecar codes were written for
    /// `stack up`: they tell an agent to clear the record a failed launch left
    /// behind and then retry the launch. On the `exec` path both halves are
    /// wrong. Nothing was left behind — the sandbox is live, healthy, and still
    /// recorded — so `stack down --force` destroys a working stack, and
    /// `stack up --hosted modal` then answers `hosted_stack_active` or
    /// `hosted_checkout_lock_held`. That guaranteed-failure loop is exactly the
    /// class the hosted audit raised, so `exec` answers with its own text and
    /// says out loud that the sandbox survives its command's failure.
    pub const fn exec_suggestion(self) -> Option<&'static str> {
        match self {
            Self::HostedSidecarTimeout => Some(
                "The sandbox is still running and still recorded, so do not run `repobox stack down`: raise `REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS` for a command that legitimately needs longer, then re-run `repobox stack exec`.",
            ),
            Self::HostedSidecarFailed => Some(
                "Read the redacted sidecar stderr in the message and fix the reported Modal failure, then re-run `repobox stack exec`; the sandbox is still running and still recorded, so do not run `repobox stack down` to clear it.",
            ),
            Self::HostedSdkUnavailable => Some(
                "Install uv with Python 3.12 so `uv run --with modal --python 3.12` can start the Modal sidecar, then re-run `repobox stack exec`; the sandbox is still running and still recorded, so do not run `repobox stack down` to clear it.",
            ),
            _ => None,
        }
    }

    /// Build the standard Repobox error envelope payload for this code.
    pub fn error(self, message: impl Into<String>) -> RepoboxError {
        RepoboxError::new(self.kind(), self.code(), message).with_suggestion(self.suggestion())
    }

    /// [`Self::error`] for a failure raised on the hosted `exec` path, carrying
    /// [`Self::exec_suggestion`] when this code has one.
    pub fn exec_error(self, message: impl Into<String>) -> RepoboxError {
        let error = self.error(message);
        match self.exec_suggestion() {
            Some(suggestion) => error.with_suggestion(suggestion),
            None => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use regex::Regex;

    use super::{ErrorKind, StackErrorCode};
    use crate::stack::GuardCode;

    #[test]
    fn catalog_contract_is_stable_and_actionable() {
        let snake_case = Regex::new(r"^[a-z][a-z0-9_]*$").unwrap();
        let codes = StackErrorCode::ALL
            .iter()
            .map(|code| code.code())
            .collect::<Vec<_>>();
        let unique = codes.iter().copied().collect::<BTreeSet<_>>();

        assert_eq!(
            unique.len(),
            codes.len(),
            "stack error codes must be unique"
        );
        for code in StackErrorCode::ALL {
            assert!(
                snake_case.is_match(code.code()),
                "{} is not snake_case",
                code.code()
            );
            assert!(
                !code.suggestion().trim().is_empty(),
                "{} has no suggestion",
                code.code()
            );
            assert!(
                (1..=6).contains(&code.kind().exit_code()),
                "{} has an invalid exit code",
                code.code()
            );
        }
    }

    #[test]
    fn guard_error_codes_match_stack_plan_guard_codes() {
        let pairs = [
            (
                StackErrorCode::SharedTemporalRefused,
                GuardCode::SharedTemporalRefused,
            ),
            (
                StackErrorCode::MigrationAgainstSharedDataRefused,
                GuardCode::MigrationAgainstSharedDataRefused,
            ),
            (
                StackErrorCode::RedisNeverShared,
                GuardCode::RedisNeverShared,
            ),
            (
                StackErrorCode::NatsRequiredForOutbox,
                GuardCode::NatsRequiredForOutbox,
            ),
            (
                StackErrorCode::SharedFrontendIsShared,
                GuardCode::SharedFrontendIsShared,
            ),
        ];

        for (error, guard) in pairs {
            assert_eq!(error.code(), guard.as_str());
        }
    }

    #[test]
    fn error_uses_catalog_kind_code_and_suggestion() {
        let code = StackErrorCode::StackNotRunning;
        let error = code.error("no supervised process was found");

        assert_eq!(error.kind, code.kind());
        assert_eq!(error.code, code.code());
        assert_eq!(error.suggestion.as_deref(), Some(code.suggestion()));
    }

    #[test]
    fn workspace_manifest_recovery_uses_help_available_on_this_stack() {
        let suggestion = StackErrorCode::WorkspaceManifestInvalid.suggestion();

        assert!(suggestion.contains("`repobox help stack --json`"));
        assert!(!suggestion.contains("config schema --workspace"));
    }

    #[test]
    fn base_environment_recovery_changes_env_selection_or_mode() {
        let suggestion = StackErrorCode::BaseEnvironmentAttachOnly.suggestion();

        assert!(suggestion.contains("`unset REPOBOX_BRANCH REPOBOX_ENV`"));
        assert!(suggestion.contains("`repobox stack up --shared postgres`"));
        assert!(suggestion.contains("--environment NON_BASE --branch postgres"));
    }

    #[test]
    fn downstream_contract_codes_have_frozen_kinds_and_actionable_suggestions() {
        let cases = [
            (StackErrorCode::UnknownTemplateReference, ErrorKind::Usage),
            (StackErrorCode::BindingCycleDetected, ErrorKind::Usage),
            (StackErrorCode::StackStateInvalid, ErrorKind::Conflict),
            (
                StackErrorCode::ProviderBranchListingUnavailable,
                ErrorKind::Runtime,
            ),
            (
                StackErrorCode::ProviderOperationUnsupported,
                ErrorKind::Usage,
            ),
            (StackErrorCode::SecretSourceUnavailable, ErrorKind::NotFound),
            (StackErrorCode::SecretBundleFailed, ErrorKind::Runtime),
            (
                StackErrorCode::SecretSourceUnauthorized,
                ErrorKind::Authentication,
            ),
            (
                StackErrorCode::SharedDatabaseCredentialUnproven,
                ErrorKind::Conflict,
            ),
        ];

        for (code, kind) in cases {
            assert_eq!(code.kind(), kind, "{} changed kind", code.code());
            assert!(!code.suggestion().trim().is_empty());
        }
        assert!(
            StackErrorCode::StackStateInvalid
                .suggestion()
                .contains("Do not signal processes or delete state blindly")
        );
        assert!(
            StackErrorCode::StackStateInvalid
                .suggestion()
                .contains("`repobox stack status --json`")
        );
        assert!(
            StackErrorCode::ProviderBranchListingUnavailable
                .suggestion()
                .contains("`repobox stack list --remote --json`")
        );
    }

    #[test]
    fn workspace_branch_catalog_entries_are_stable() {
        let cases = [
            (
                StackErrorCode::WorkspaceBranchXataInvalid,
                ErrorKind::Usage,
                "workspace_branch_xata_invalid",
                "Inspect the committed workspace descriptor and choose a derived `rbx-` target; never add a credential or connection URL to the manifest.",
            ),
            (
                StackErrorCode::WorkspaceBranchConfirmationRequired,
                ErrorKind::Usage,
                "workspace_branch_confirmation_required",
                "Review the dry-run plan, then re-run the same command with `--yes`; do not bypass lifecycle checks.",
            ),
            (
                StackErrorCode::WorkspaceBranchIdentityUnverified,
                ErrorKind::Conflict,
                "workspace_branch_identity_unverified",
                "Inspect the durable lifecycle state and immutable provider ID; never retry or delete by branch name.",
            ),
            (
                StackErrorCode::WorkspaceBranchPreflightRequired,
                ErrorKind::Conflict,
                "workspace_branch_preflight_required",
                "Inspect the durable lifecycle state and rerun the locked preflight after correcting its reported check; never bypass it.",
            ),
            (
                StackErrorCode::WorkspaceBranchCleanupIncomplete,
                ErrorKind::Conflict,
                "workspace_branch_cleanup_incomplete",
                "Inspect the durable lifecycle state and immutable provider ID; never infer a delete target from the branch name.",
            ),
        ];

        for (entry, kind, code, suggestion) in cases {
            assert_eq!(entry.kind(), kind);
            assert_eq!(entry.code(), code);
            assert_eq!(entry.suggestion(), suggestion);
        }
    }

    #[test]
    fn hosted_observability_codes_are_not_usage_errors_when_the_argv_was_right() {
        // A gateway that never answered is a runtime failure, not a malformed
        // command: exit 1 is retryable, exit 2 (per the adoption standard) is
        // not. An operation the product has not shipped yet stays exit 2,
        // because retrying the same argv can never succeed.
        assert_eq!(
            StackErrorCode::HostedNotReadyTimeout.kind(),
            ErrorKind::Runtime
        );
        assert_eq!(StackErrorCode::HostedNotReadyTimeout.kind().exit_code(), 1);
        assert_eq!(
            StackErrorCode::HostedOperationUnsupported.kind(),
            ErrorKind::Usage
        );
        assert!(
            StackErrorCode::HostedNotReadyTimeout
                .suggestion()
                .contains("`repobox stack down`"),
            "the timeout leaves the sandbox up, so down must be named"
        );
        // ADR 0001 PR5 shipped hosted logs, so the remedy these suggestions
        // name is a command that now exists. Pin the live command rather than
        // the absence of the old "lands in Wave 2" prose: a pin satisfiable by
        // deleting a sentence proves nothing.
        for code in [
            StackErrorCode::HostedNotReadyTimeout,
            StackErrorCode::HostedSandboxExited,
            StackErrorCode::HostedOperationUnsupported,
            StackErrorCode::HostedLogUnavailable,
        ] {
            assert!(
                code.suggestion().contains("`repobox stack logs"),
                "{} must name the hosted log surface that diagnoses it",
                code.code()
            );
            assert!(
                !code.suggestion().contains("Wave 2"),
                "{} still defers a shipped feature to a future wave",
                code.code()
            );
        }
        // A dead sandbox is a failed operation, not a malformed command.
        assert_eq!(
            StackErrorCode::HostedSandboxExited.kind().exit_code(),
            1,
            "an exited sandbox is retryable-by-relaunch, not a usage error"
        );
        // A source that does not exist *is* a malformed command: the same argv
        // can never succeed.
        assert_eq!(StackErrorCode::HostedLogSourceUnknown.kind().exit_code(), 2);
        assert_eq!(StackErrorCode::HostedLogUnavailable.kind().exit_code(), 1);
        for code in [
            StackErrorCode::HostedNotReadyTimeout,
            StackErrorCode::HostedSandboxExited,
            StackErrorCode::HostedOperationUnsupported,
        ] {
            assert!(
                !code.suggestion().contains("repobox stack up"),
                "{} must not loop an agent back into a duplicate launch",
                code.code()
            );
        }
    }

    /// The three sidecar codes `exec` shares with `stack up` must not send an
    /// agent to tear down the sandbox its command just failed in. The launch
    /// suggestions say "clear the record and retry the launch", which on this
    /// path destroys a live stack and then loops into `hosted_stack_active`.
    #[test]
    fn exec_failures_never_suggest_tearing_down_the_sandbox_they_ran_in() {
        for code in [
            StackErrorCode::HostedSidecarTimeout,
            StackErrorCode::HostedSidecarFailed,
            StackErrorCode::HostedSdkUnavailable,
        ] {
            let suggestion = code
                .exec_suggestion()
                .unwrap_or_else(|| panic!("{} needs an exec suggestion", code.code()));
            assert_eq!(
                code.exec_error("boom").suggestion.as_deref(),
                Some(suggestion),
                "{} must carry its exec suggestion",
                code.code()
            );
            assert!(
                suggestion.contains("do not run `repobox stack down`"),
                "{} must tell an agent not to destroy the live sandbox: {suggestion}",
                code.code()
            );
            assert!(
                !suggestion.contains("stack down --force"),
                "{} sends an agent to destroy a live sandbox: {suggestion}",
                code.code()
            );
            assert!(
                !suggestion.contains("repobox stack up"),
                "{} loops an agent into hosted_stack_active: {suggestion}",
                code.code()
            );
            assert!(
                suggestion.contains("repobox stack exec"),
                "{} must name the command to re-run: {suggestion}",
                code.code()
            );
            assert!(
                suggestion.contains("still running and still recorded"),
                "{} must say the sandbox survived: {suggestion}",
                code.code()
            );
            // The launch text is the thing being replaced, so they must differ.
            assert_ne!(
                suggestion,
                code.suggestion(),
                "{} exec suggestion is the launch suggestion",
                code.code()
            );
        }
        // Codes that cannot be raised by `exec` keep exactly one suggestion.
        assert!(
            StackErrorCode::HostedRestartUnsupported
                .exec_suggestion()
                .is_none()
        );
        assert!(StackErrorCode::StackNotRunning.exec_suggestion().is_none());
        assert_eq!(
            StackErrorCode::StackNotRunning
                .exec_error("nothing")
                .suggestion
                .as_deref(),
            Some(StackErrorCode::StackNotRunning.suggestion())
        );
    }

    #[test]
    fn every_stable_code_round_trips_through_from_code() {
        for code in StackErrorCode::ALL {
            assert_eq!(StackErrorCode::from_code(code.code()), Some(*code));
        }
        assert_eq!(StackErrorCode::from_code("hosted_exec_unsupported"), None);
    }

    #[test]
    fn supervisor_catalog_entries_are_stable() {
        let cases = [
            (
                StackErrorCode::RuntimeSupervisorCleanupIncomplete,
                ErrorKind::Runtime,
                "runtime_supervisor_cleanup_incomplete",
                "Retry `repobox stack down`; do not remove the durable lifecycle journal manually.",
            ),
            (
                StackErrorCode::RuntimeSupervisorStopFailed,
                ErrorKind::Runtime,
                "runtime_supervisor_stop_failed",
                "Retry `repobox stack down`; the durable cleanup identities and reports remain available.",
            ),
            (
                StackErrorCode::RuntimeInstanceNotFound,
                ErrorKind::NotFound,
                "runtime_instance_not_found",
                "Run `repobox stack status --json` and retry with a listed runtime instance or service.",
            ),
        ];

        for (entry, kind, code, suggestion) in cases {
            assert_eq!(entry.kind(), kind);
            assert_eq!(entry.code(), code);
            assert_eq!(entry.suggestion(), suggestion);
        }
    }
}
