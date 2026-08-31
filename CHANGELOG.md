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
- `--hosted modal` proves readiness from the host before it reports success.
  After the tunnels exist, `stack up` polls `{gateway}/api-health` — and
  `{minio}/minio/health/ready` when a MinIO tunnel exists — classifying a
  transport failure as `000` and otherwise reporting the observed status code.
  `000` and `502` are not ready; only `200` is. Every not-ready attempt emits
  JSONL `hosted_not_ready` `{path, http_class, attempt}` and success emits
  `hosted_ready`. The budget defaults to the ADR's 45-minute cold boot and can
  be shortened with `REPOBOX_HOSTED_READY_TIMEOUT_SECONDS` /
  `REPOBOX_HOSTED_READY_INTERVAL_MILLIS` (no new CLI flag). The probe is always
  host-side: a sandbox cannot reliably reach its own public tunnel. `--detach`
  does not opt out — a Modal sandbox is already detached, so the flag is a
  no-op there; `REPOBOX_HOSTED_SKIP_READY=1` is the one opt-out, and it reports
  `not_checked`.
- `runtime` on `stack_plan`, `stack_status`, and `stack list` carries a new
  schema'd `readiness` field: `not_checked`, `unknown`, `not_ready`, or `ready`.
  A launch that skipped the gate reports `not_checked`; nothing ever implies a
  readiness that was not observed.
- `REPOBOX_HOSTED_STATUS_PROBE=0` skips hosted `stack status`'s single
  host-side probe (a blocking call that costs one 10s request timeout against
  an unreachable gateway) and reports `readiness: not_checked`.
- `stack status`, `stack url`, and bare `stack list` are hosted-record-aware.
  `status` reports the sandbox with a `health_state` derived from one live
  host-side probe, `pid: null`, and `detail: in-sandbox process`; `url` adds
  `gateway`, `tunnels`, `runtime`, and `urls.{web,api,health,minio}`; bare
  `list` reports `running: true` with the hosted `runtime` and never probes.

### Fixed

- `stack up --hosted modal` can no longer exit 0 for a sandbox that never
  served. Tunnel allocation is not readiness: a launch whose gateway never
  answers `200` within the budget now fails with `hosted_not_ready_timeout`
  (exit 1) and deliberately leaves the sandbox and its 0600 record in place so
  `repobox stack down` can still terminate it.
- `HostedRuntimeInfo` is populated from the launch record instead of four
  hard-coded `null`s, so plan, status, list, and result envelopes carry the
  real `sandbox_id`, `sandbox_name`, and https `gateway_url`/`minio_url`.
- Hosted binding URLs advertise the sandbox gateway (`web` -> `{gateway}/`,
  `api` -> `{gateway}/api-backend/`, object store -> the `:9000` tunnel)
  instead of `http://127.0.0.1:...` or live preprod hosts that the hosted path
  never runs against.
- `stack status`, `stack url`, and bare `stack list` no longer deny a live
  hosted sandbox exists. They previously read only the durable local stack
  state, which a hosted launch never writes, and answered `stack_not_running`
  with a suggestion that led straight back into `hosted_checkout_lock_held`.
- `stack logs`, `stack restart`, and `stack exec` answer the new
  `hosted_operation_unsupported` (exit 2) while a hosted sandbox is recorded,
  naming Wave 2, instead of claiming the stack is not running. `stack exec`
  previously ran the command on the *host*, against the workspace's shared
  preprod environment, while the stack the agent meant lived in the sandbox.
- Hosted `stack status` names the database the launch actually baked. The
  launch record now carries `db_mode`, so a workspace whose manifest defaults
  Postgres to shared preprod (which `--hosted modal` refuses outright) is
  reported as in-sandbox `local` (or `branch` for a host Xata fork) rather than
  pointing an agent at preprod. A record with no `db_mode` — every record
  written before 0.2.1 — resolves the same way: a hosted record can never mean
  shared Postgres, so absent evidence never leaves the manifest default in
  place.
- The hosted read surfaces branch on a sandbox that was really created, not on
  a record file. A reservation stranded by a failed `create` no longer reports
  `running: true`, no longer answers `hosted_operation_unsupported`, and no
  longer shadows a live local stack in the same workspace and environment.
  `stack down` still deletes those records.
- `hosted_not_ready_timeout` reports the whole gate's elapsed wait and budget.
  A MinIO leg that inherited the remainder of a 45-minute gate used to describe
  it as a handful of seconds.
- A hosted launch stamps `ready_at` as soon as the gateway leg serves `200`,
  not only after both legs pass, so a stack whose MinIO leg then times out is
  later reported as `unhealthy` rather than still `starting`.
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
