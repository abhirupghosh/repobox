# Changelog

All notable changes to Repobox will be documented here.

## Unreleased

### Added

- Optional `stamp_runner: { member, package }` on `repobox.workspace.yml`.
  Identity stamps no longer discover `neura-api` by scraping
  `apps/api/pyproject.toml`. Omitted `stamp_runner` still stamps Neura
  after a fail-closed `uv.lock` editable-package proof. Adding the key to
  Neura is not required (old binaries `deny_unknown_fields`).
- `repobox init --workspace` scaffolds `repobox.workspace.yml`, returns one
  `stack up` dry-run plan, and does not need PlanetScale `--organization`.
  Planner failure fails the command before a write. `config validate` and
  `repobox help config` load the workspace manifest. `EXAMPLES:` includes
  `repobox init --workspace`.
- `docs/agent-onboarding.md`: recipe for agents to draft a workspace
  manifest, iterate dry-run plans, and write a 1.2.0 `TESTING-WITH-REPOBOX.md`.

- `--hosted modal` bakes the certified image (`python/image.py`), boots
  `bash /workspace/start.sh`, publishes encrypted tunnels on 8080 and 9000,
  and writes `/tmp/public-url` plus `/tmp/minio-public-url` immediately after
  create. JSONL `hosted_image` reports `{cache_hit, db_mode, stack}` with no
  layer contents; `hosted_tunnel` reports https URLs without query strings.
  Missing `scripts/modal_neura_start.sh` fails `hosted_start_script_missing`.
  Sandbox size matches the certified harness (`cpu=4`, `memory=8192`).
- `--hosted modal` injects allowlisted Infisical `/api` and `/frontend` names
  into the stub sandbox through a mode-0600 `REPOBOX_MODAL_SECRET_FILE`. Literal
  frontend `.npmrc` `_authToken`/`_auth`/`_password` values are refused.
  JSONL `hosted_secret_plan` lists allowlisted names and a count, never values.
- Bare `repobox stack list` reports this workspace and environment's local
  running inventory (`workspace`, `environment`, `running`) as a one-shot
  SuccessEnvelope. A cold workspace succeeds with `running: false`.
  `stack list --remote` is unchanged.

- `--hosted modal` now injects the certified supervisor's non-Infisical boot
  contract: `NEURA_MODAL_DB`, `NEURA_SANDBOX_DATA_MODE` and
  `NEURA_SANDBOX_STACK` derived from the resolved binding modes, plus
  `DEV_LOGIN_ENABLED` and per-launch `DEV_LOGIN_SECRET`, `MINIO_ROOT_USER`,
  `MINIO_ROOT_PASSWORD` generated from the OS CSPRNG. Those seven names are
  launcher-owned: a copy arriving from Infisical is discarded before they are
  applied, so the vault cannot steer the sandbox's composition or hand it a
  MinIO root password. Generating the MinIO credentials also replaces the
  supervisor's `minioadmin`/`minioadmin` fallback on a publicly tunnelled port.
  New JSONL `hosted_supervisor_contract` reports `{db_mode, data_mode, stack,
  control_names}`; generated values are never emitted.
- `hosted_secret_plan` now also reports `injected_names`, `injected_count`,
  `control_names`, `sources`, and `bundle_divergence_frontend_names` — the
  complete environment NAME list the sandbox receives, still names only.
- Two hosted plan warnings name boot compositions the launcher cannot repair:
  `hosted_seed_mode_superuser_role` (in-sandbox Postgres under the certified
  supervisor's `seed` data mode leaves the app on the `postgres` superuser, and
  the API refuses to start under a role that can bypass RLS) and
  `hosted_xata_database_url_missing` (`--branch postgres` selects
  `NEURA_MODAL_DB=xata` while host-side Xata provisioning is unwired).

### Fixed

- `--hosted modal` composes the sandbox bundle from the **workspace manifest's
  declared secret paths** instead of a hardcoded `preprod:[/api, /frontend]`:
  `secrets.paths.backend` descriptors in declaration order with their
  `required_keys` enforced fail-closed and `allow_overrides` honoured, then
  `secrets.paths.frontend`, all at `data.base_environment`. Neura's declared
  `/shared` path — and therefore `SESSION_COOKIE_PASSWORD`, which the certified
  `start.sh` dereferences — now reaches the sandbox; before, it could not. A
  name declared in `secrets.bundle_divergence` resolves to the frontend bundle's
  copy, because one sandbox environment cannot carry both; an *undeclared*
  disagreement still fails closed. The 23-name injection allowlist remains a
  safety intersection on top, and control-plane credentials
  (`MODAL_TOKEN_ID`/`MODAL_TOKEN_SECRET`, Infisical universal auth, `RAILWAY_*`,
  `XATA_ORG_API_KEY`) remain excluded. A non-Infisical `secrets.source` under
  `--hosted modal` fails closed with `hosted_secret_source_unsupported`.
- The 0600 plaintext secret bundle is written as late as possible and removed on
  every exit. The `.npmrc` tree scan and the checkout lock now run before the
  write (and the caller-side duplicate scan is gone), an RAII guard unlinks the
  file on every failure path, and it is removed as soon as the sidecar
  invocation returns. Each `stack up` also sweeps `secrets-*.json` older than an
  hour from the hosted cache directory, so a bundle stranded by a `SIGKILL` is
  reaped; the directory is now created 0700.
- `off.tier_override.storage` rewrites `infrastructure.storage.tier` (the key
  the Neura app reads) instead of a root-level `storage.tier` the config
  loader discards. Sibling keys under `infrastructure` stay intact.
- Bare `stack list` reports `running: true` when a `LiveExact` native supervisor
  or workload is alive, or a persisted Compose/image runtime reports
  `docker compose ps` state `running`. Incomplete cleanup journals and recorded
  image digests stay leftover metadata.
- Download private GitHub Release archives through the GitHub assets API when
  `GH_TOKEN` or `GITHUB_TOKEN` is set (`GET /repos/.../releases/assets/{id}`
  with `Accept: application/octet-stream`). The public `releases/download` URL
  returns HTTP 404 for private assets even with a token. `python3` parses the
  release JSON on that path; public downloads still use `releases/download`
  and do not require `python3`.
- Grant `contents: read` and `checks: write` to the Release workflow
  `dependency-audit` job so `rustsec/audit-check` can post its check run
  (matching CI). A missing check-run permission skipped GitHub Release
  publication after the four binaries had already built.

## [0.2.0] - 2026-08-28

### Added

- Compile-time git SHA (12-character `rev-parse --short=12 HEAD`) in `repobox --version` and `repobox --json --version`, so otherwise identical package versions are distinguishable.
- `scripts/install.sh` is POSIX `sh` (no `jq`): it constructs the host archive name from `uname`, downloads `https://github.com/$repo/releases/download/$tag/$archive`, verifies SHA-256 when `SHA256SUMS` is present, and installs into a user-writable bindir. `GH_TOKEN` / `GITHUB_TOKEN` are sent via a mode-600 curl config and never printed.
- `stack` workspace surface: `up`/`down`/`status`/`url`/`exec`/`logs`/`restart`, plus `stack list --remote` and `stack prune`, driven by `repobox.workspace.yml`.
- Rust workspace with strict core contracts, a direct PlanetScale PostgreSQL provider, and an in-memory Docker Compose runtime adapter.
- `init`, `run`, `stop`, `pull`, status/logs, auth, environment, service, durable job, config, telemetry, update, doctor, completion, agent-context, and workflow help commands.
- Grok-inspired event-driven setup/dashboard TUIs with dirty/coalesced rendering, synchronized terminal updates, dedicated buffered output, and bounded log state.
- Deterministic branch-scoped environments, multi-database partial-success handling, append-only resumable jobs, staged forward-only refreshes, and explicit merged-branch pruning.
- Native PlanetScale browser login through OAuth device authorization, Bearer-token revocation on logout, service-token automation fallback, and backward-compatible credential migration.
- OS credential storage with an explicit permission-restricted fallback, secret redaction, and transient process-environment injection.
- Optional streaming local Postgres import with extension preflight/replay and no dump file.
- Versioned JSON/JSONL envelopes, schema snapshots, mutation undo metadata, stable exits, recursive agent-context manifest, and concrete help examples for every command.
- Additive `config schema --workspace` output and a committed workspace-manifest
  schema snapshot.
- Linux/macOS x86_64/arm64 CI and release workflows, checksums, attestations, optional crates.io publication, and optional Homebrew tap automation. A GitHub Release of the four archives can be produced with `GITHUB_TOKEN` alone.
- Architecture, configuration, agent-contract, feature-specification, security, and live-provider-smoke documentation.

### Changed

- Made `local.compose_service` optional for native runtimes while retaining its
  requirement for Compose, honored explicitly configured Compose files during
  detection, and detected `docker-compose.services.yml` and `.yaml` by default.
- Widened the public, externally implementable `DatabaseProvider` trait with stable defaults for
  provider-specific operations and a required branch creation timestamp. Under D6, this public and
  wire-contract break ships in this pre-1.0 minor release.
- Moved canonical GitHub source and Homebrew distribution ownership to the
  `abhirupghosh` organization.
- Extended provider readiness budgets to tolerate observed PlanetScale
  transitions and reuse pending databases and branches during exact job resume.
- Hardened the manual release workflow with immutable action references,
  commit-bound manifests, publication preflight checks, crate checksum
  verification, and auditable OAuth-client authorization. crates.io and
  Homebrew stay optional; missing registry or tap tokens skip those
  publishers instead of blocking the GitHub Release.

### Fixed

- Propagate a completed `stack exec` child's exit code (including Unix signal
  death as 128+signal) on a JSONL `result` event instead of mapping it to
  `native_runtime_failed` at exit 1. Spawn and setup failures still use the
  runtime kind with no `result`.
- Keep secret scanning license-independent after the organization transfer by
  installing a checksum-pinned Gitleaks CLI directly.
- Honor the explicit `--environment` selector for top-level `logs` instead of
  silently falling back to `REPOBOX_ENV` or the current Git branch.
- Resume the explicitly requested create or pull job instead of selecting a
  newer operation for the same environment.
- Preserve canonical role identity across pull, avoid rotating roles after
  credential-read failures, and make credential deletion retry-safe across
  keyring and permission-restricted fallback storage.
- Require confirmation before resuming mutating jobs and retain successful
  bindings when another database service fails.
- Preserve bounded, credential-redacted `pg_dump` and `psql` diagnostics during
  streamed imports; terminate descendant process groups and container-side dump
  work on failure or cancellation; and clean up managed Docker `psql` fallback
  containers after abnormal exits.
- Make SIGINT and SIGTERM cleanup cooperative across imports, multi-service
  mutations, Compose, and native runtimes; preserve foreground terminal behavior;
  wait for newly started source databases; require `psql` 16 for system-root
  trust or use the managed PostgreSQL 18 client; and clear stale errors from
  succeeded durable jobs.
- Checkpoint create and pull provider identity before mutation; reject
  configuration drift before create, pull, or runtime access; derive deletion
  only from durable ownership evidence; expose exact delete dry-run targets;
  reconcile canceled create/pull resources; and stop partially started Compose
  source services after startup failure.
