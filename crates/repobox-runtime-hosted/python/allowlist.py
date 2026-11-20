"""Canonical hosted-sandbox name sets. Keep equal to the Rust constants.

Shared by every hosted provider, which is why it lives in
`repobox-runtime-hosted` rather than beside one provider's sidecar. Each
sidecar imports it; none carries an inline copy, because an inline copy is a
second source of truth that only diverges when it matters.
"""

# Names the launcher owns: composition axes the certified
# `scripts/modal_neura_start.sh` branches on, plus the credentials it would
# otherwise default (`minioadmin`) or generate where the host cannot see them.
# Never sourced from Infisical — the host writes every one of these.
SUPERVISOR_CONTROL = {
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
}

# The hosting-neutral boot contract: the names a launcher that is not Modal
# owes the supervisor. Launcher-owned in exactly the same sense as
# SUPERVISOR_CONTROL and never sourced from Infisical -- SANDBOX_PUBLIC_URL is
# the origin the sandbox's cookies and its presigned URLs are signed for.
# Kept equal to the Rust `SUPERVISOR_BOOT_NAMES`; drift fails a parity test.
SUPERVISOR_BOOT = {
    "DEV_ALLOWED_ORIGINS",
    "NEURA_HARNESS_SDK_PATH",
    "NEURA_PG_MAJOR",
    "NEURA_SANDBOX_SCENARIO_PACK",
    "SANDBOX_GIT_SHA",
    "SANDBOX_HOSTED_PROVIDER",
    "SANDBOX_MINIO_PUBLIC_URL",
    "SANDBOX_PUBLIC_URL",
    "SANDBOX_RESET",
}

SECRET_ALLOWLIST = {
    # Platform chat's Vercel AI Gateway credential, resolved from Infisical
    # `/shared` so every runtime lane consumes the same canonical secret. The
    # repo launcher has carried it since platform chat shipped; repobox did
    # not, so a repobox-hosted sandbox could not run platform chat at all.
    "VERCEL_AI_GATEWAY_API_KEY",
    "NEURA_MESSAGING_SLACK_CLIENT_ID",
    "NEURA_MESSAGING_SLACK_CLIENT_SECRET",
    "NEURA_MESSAGING_SLACK_SIGNING_SECRET",
    "WORKOS_API_KEY",
    "WORKOS_CLIENT_ID",
    "WORKOS_WEBHOOK_SECRET",
    "WORKOS_SSO_REDIRECT_URI",
    "WORKOS_SSO_PROVIDERS",
    "SESSION_COOKIE_PASSWORD",
    "INVITATION_TOKEN_HMAC_KEY",
    "SEED_TOKEN_HMAC_KEY",
    "BILLING_DEK_MASTER_KEY",
    "SALESFORCE_OAUTH_STATE_HMAC_KEY",
    "WORKOS_COOKIE_NAME",
    "WORKOS_COOKIE_PASSWORD",
    "NEXT_PUBLIC_WORKOS_REDIRECT_URI",
    "PEPPER_API_URL",
    "NEURA_API_BASE_URL",
    "E2E_TEST_EMAIL",
    "E2E_TEST_PASSWORD",
    "E2E_TEST_ORG_ID",
    "HARNESS_REPO_TOKEN",
    "GITHUB_TOKEN",
    "NPM_TOKEN",
}

# Control-plane credentials, refused even when a name is otherwise allowlisted.
# The rationale is uniform: none of these is needed by anything running *inside*
# a sandbox, and every one of them can act on the control plane that owns it.
# The Modal token launches and stops sandboxes, the Daytona key does the same
# for Daytona, the Infisical credentials read every secret, and the Xata org key
# can delete branches. `RAILWAY_`-prefixed names are denied by prefix in the
# consuming code rather than listed here.
DENY_EXACT = {
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "DAYTONA_API_KEY",
    "DAYTONA_API_URL",
    "DAYTONA_TARGET",
    "DAYTONA_ORGANIZATION_ID",
    "DAYTONA_JWT_TOKEN",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET",
    "INFISICAL_CLIENT_ID",
    "INFISICAL_CLIENT_SECRET",
    "INFISICAL_TOKEN",
    "XATA_ORG_API_KEY",
}
