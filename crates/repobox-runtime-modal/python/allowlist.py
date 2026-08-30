"""Canonical hosted Modal name sets. Keep equal to the Rust constants."""

# Names the launcher owns: composition axes the certified
# `scripts/modal_neura_start.sh` branches on, plus the credentials it would
# otherwise default (`minioadmin`) or generate where the host cannot see them.
# Never sourced from Infisical — the host writes every one of these.
SUPERVISOR_CONTROL = {
    "DEV_LOGIN_ENABLED",
    "DEV_LOGIN_SECRET",
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
}

SECRET_ALLOWLIST = {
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
    "DEV_LOGIN_EMAIL",
    "DEV_LOGIN_PASSWORD",
    "E2E_TEST_EMAIL",
    "E2E_TEST_PASSWORD",
    "E2E_TEST_ORG_ID",
    "HARNESS_REPO_TOKEN",
    "GITHUB_TOKEN",
    "NPM_TOKEN",
}
