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
- `repobox stack down --force` clears a hosted Modal launch record and its
  checkout lock even when terminate cannot prove the sandbox died. Without
  `--force` that case now fails `hosted_terminate_unproven` (exit 2) with the
  record path, the lock path, and the exact `--force` invocation in the
  message. Every forced deletion emits JSONL `hosted_sandbox_unreaped`
  `{launch_id, sandbox_id, sandbox_name, reason, forced}`; the named sandbox
  may keep running until its TTL.
- `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` overrides the Modal sidecar deadline
  (default 2700s for `create`, 300s for `reserve`/`terminate`). Exceeding it
  kills the sidecar and fails `hosted_sidecar_timeout` (exit 1) instead of
  blocking `stack up` forever.

### Fixed

- A failed hosted Modal create no longer strands the checkout lock. The lock is
  an RAII guard released on every failure path, satisfying ADR 0001 §8
  ("Release the checkout lock on down or failed create"); only a launch that
  produced a sandbox retains it. `stack down` now also clears a checkout lock
  that has no launch record, which is the state a crash between lock acquire
  and record write used to leave permanently unrecoverable.
- `repobox stack exec` and `repobox stack restart` fail closed with
  `hosted_exec_unsupported` / `hosted_restart_unsupported` (exit 2) while a
  hosted Modal record exists for the workspace and environment. They previously
  fell through to the host and ran against the workspace's own shared bindings
  with the full preprod secret bundle — a different universe from the sandbox
  the caller addressed. `exec --dry-run` refuses too, because the plan it
  printed described that same wrong universe. In-sandbox exec/restart ship with
  ADR 0001 PR7.
- `repobox stack up --hosted modal` refuses Postgres in `branch` mode at plan
  time with `hosted_branch_unsupported` (exit 2), with and without `--dry-run`.
  It was accepted and produced a sandbox with no database at all: `db_mode=xata`
  makes the bake skip PostgreSQL, nothing provisions a Xata branch, and nothing
  injects `DATABASE_URL`. `hosted_shared_postgres_refused` no longer suggests
  `--branch postgres` as the alternative. ADR 0001 records this as amendment A4
  and marks its four "`--branch postgres` means host Xata" statements superseded
  until §9 Xata provisioning lands.
- Modal sidecar failures are diagnosable. A bounded, secret-redacted tail of the
  sidecar's stderr is attached to the error message (lines naming an allowlisted
  secret, `DATABASE_URL`, a database/Xata URL, or URL userinfo are dropped
  whole), and the sidecar now reports every in-script failure as structured JSON
  so a real Modal failure raises `hosted_sidecar_failed` (exit 1) rather than
  collapsing into `hosted_sdk_unavailable`'s "install uv" remedy. The tail keeps
  the *newest* lines: the character budget is spent from the end backwards, so a
  Python traceback's exception type and message survive.
- The hosted Modal checkout lock records the environment that took it out, and
  `stack down` releases it only for that environment. The lock is per-checkout
  while hosted records are per-environment, so `stack down` on any other
  environment used to enter the hosted branch on the strength of the lock alone,
  release it, and report `stopped: true` for a teardown it never performed —
  after which a second `stack up` from the same checkout started a second billed
  sandbox. ADR 0001:413 ("Two launches from one checkout remain forbidden") now
  holds again. `hosted_checkout_lock_held` names the owning environment and the
  exact `stack down --environment <env> --force` that clears it, and
  `hosted_checkout_lock` `{held}` is read back from disk instead of asserted.
- The Modal sidecar's structured `error` string is redacted on the same terms as
  its stderr. It carries `str(exc)` for any uncaught exception and reaches both
  the error envelope and the `hosted_sandbox_unreaped` JSONL event, where the
  stderr line filter never ran. Values are now masked by shape as well as by
  name — credential-bearing URLs, database URLs, `NAME=value` for secret-shaped
  names, and provider token prefixes — because a name list cannot see
  `AuthError: token ak-…`.
- A timed-out Modal sidecar is killed as a process group. Production runs
  `uv run --with modal --python 3.12 <script>`, so the Modal client is a
  grandchild that `kill_on_drop` never reached: it could keep baking and finish
  `Sandbox.create`, billing a sandbox whose id repobox never learned and
  `stack down --force` could only forget.
- The hosted record's `expires_at` derives from the same `TTL_SECONDS` constant
  passed to `Sandbox.create` instead of a separately hard-coded 6 hours.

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
