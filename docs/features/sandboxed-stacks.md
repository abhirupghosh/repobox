# Sandboxed stacks: preprod-anchored sandboxes for Neura

**Status:** design proposal (adversarially verified against the repos — see Appendix A)
**Date:** 2026-08-09
**Scope:** `abhirupghosh/repobox`, `abhirupghosh/platform`, `abhirupghosh/neura-frontend`, `abhirupghosh/neura-harness`

> [!WARNING]
> This document contains Neura-internal details (hostnames, secret-manager project
> slugs, preprod topology). The repo was made **private on 2026-08-09** so it can live
> here for now — but if repobox is ever re-published, split it first: the generic
> `repobox stack` feature spec (§3 minus the manifest values, §5) stays in this repo;
> the Neura-specific manifest, wiring tables, and phase reconciliation (§2, §3.4
> values, §4, §7) move to `abhirupghosh/platform/docs/`. The Vercel deployment only
> serves `site/`, so `docs/` is not web-published either way.

> [!NOTE]
> **2026-11-20 — hosted sandboxes no longer copy real tenant data.** Under `--runtime daytona`,
> `--data seed` (a deterministic scenario pack, `--scenario PACK`, default `e2e-minimal`) is the
> only data mode; `--data clone` (a restored preprod dump) is removed and `--data clone|branch`
> are refused at parse time naming `--data seed --scenario <pack>`. See ADR 0002 addendum A6.
> The workspace-manifest `shared` and `branch` Postgres modes on Xata described below are a
> separate surface and are unchanged by that removal.

> [!NOTE]
> **2026-09-20 — the dev-login path described below is gone.** The frontend's
> `/api/dev/login` route, its `DEV_LOGIN_*` environment names, and the hosted
> supervisor's `DEV_LOGIN_ENABLED` / `DEV_LOGIN_SECRET` injection were removed
> when password sign-in became the only non-SSO path. `DEV_LOGIN_EMAIL` and
> `DEV_LOGIN_PASSWORD` left the certified secret allowlist (24 names to 22),
> and no stable dev-login secret is derived for a hosted launch any more. The
> text below is kept as the record of what was decided at the time; it no
> longer describes the code.

---

## 1. Executive summary

A **sandbox** is your laptop plus the preprod deployment that already exists.

Every service defaults to **`shared`** — preprod's live deployment, nothing built, nothing started. `--local <service>` swaps exactly the services you changed for one run from your working tree. repobox rewrites the handful of env vars that connect them. Stateful dependencies are shared by default with per-sandbox key namespacing, and branched only when you ask.

This is deliberately the opposite of "spin up a full stack." Preprod is a real, working, permanently-running system whose data is explicitly test data. The cheapest correct sandbox is the one that reuses all of it.

### The three commands

```
repobox stack up --local web                                    # frontend-only
repobox stack up --local api --local worker --branch postgres   # backend + branched data
repobox stack up --local web --local api                        # full-stack
```

### Why this shape

Three findings from reading the repos drove it:

1. **The wiring surface is tiny.** The frontend's entire backend selection inside `src/` is one validated, `server-only` accessor (`neura-frontend/src/lib/api/base-url.ts`) read at request time, keyed on **`PEPPER_API_URL`**. (`NEURA_API_URL` is declared in the same accessor but has zero callers — the neura surface is fixture-gated via `NEURA_USE_FIXTURE` today, so setting it changes nothing yet.) The var is not baked into the image: the `Dockerfile` declares no `ARG` for it, and three independent tool paths already redirect it purely via env (`playwright.config.ts`, `scripts/serve.sh`, `pr-preview.yml`). The backend reads every downstream through `${VAR}` interpolation in `neura.config.yaml`. Mix-and-match needs zero code changes in either repo. Caveat: `scripts/serve.sh` and `scripts/e2e-token.mjs` carry their own hardcoded fallbacks for `PEPPER_API_URL`, so the seam is an invariant of `src/`, not the whole repo.

2. **The mechanism already exists in repobox — at the compose layer.** `transform_project` (`crates/repobox-runtime-compose/src/driver.rs:254`) already deletes named services from an in-memory Compose project, strips their `depends_on` edges, and injects env into the survivors, and nothing in it is Postgres-aware. What does *not* exist is a way to feed it: today `remote_services` and `global_environment` are computed by a PlanetScale-credentials-only pipeline (`crates/repobox/src/app.rs:2444`, `environment.rs:3183+`), and `config.services` is `deny_unknown_fields` with a single `Postgres` kind. "Pin a service to preprod" reuses the transform verbatim but requires the new binding-resolver subsystem in §5 to produce its inputs — it is not a pure input change to what ships today.

3. **Most of this is already being done by hand.** `neura-frontend/scripts/serve.sh --backend preprod|local|<url>` is the frontend half, alive and current. The backend half was `docs/runbooks/local-preprod-e2e-testing.md` — **now stale**: it documents a Railway TCP proxy to a Railway-hosted preprod Postgres, and preprod Postgres moved to Xata on 2026-08-05 (`docs/runbooks/db-provider-cutover.md`, written from the executed cutovers). repobox's first job is to turn the runbook-shaped workflow into one command, against the post-cutover reality.

### The strategic correction

**This is not a greenfield effort, and repobox must not be a third parallel attempt.**

`platform/.brainstorm/04-phase-plan.md` **Phase 1 is literally titled "Sandbox CLI v1 (dev-box recipe)"**, with the goal `platform sandbox up` on any Linux box = running stack on a personal branch of preprod data. Its work items — Xata branch via REST, synthesize env, local Redis container, local `temporal server start-dev`, shared demo bucket with sandbox-prefixed writes, minted per-sandbox `BILLING_DEK_MASTER_KEY`, alembic on the branch, `--services api,worker,frontend` with the frontend wired via the existing `serve.sh` path, branch identity stamp, registry, TTL reaper — are the design in this document, written independently, weeks earlier.

The precise state of that effort (verified in the checkout at `origin/main`, `1fa807e1`):

- **The spec exists; the CLI does not.** Nothing named `sandbox` exists in any CLI on `main` — the string `platform sandbox up` occurs exactly once in the repo, in the plan itself. This design is the **first implementation** of Phase 1, not a continuation.
- **A prior build exists on an unmerged branch and is explicitly repudiated.** `codex/agent-verification-infra` carries a 25,724-line `commands/sandbox.py` plus a `docker-compose.full-stack.yml` generator. It is design input, but plan invariant 5 ("registry outside the product DB … never inside the multi-tenant application database, never dual-written to JSONL") directly rejects its registry design. Read it; do not merge it; do not recreate its registry.
- **Phase 0a's build half is committed and reviewed**: `scripts/db_preflight.py`, `scripts/branch_smoke.sh`, `scripts/xata_import_verify.py`, and the rewritten `apps/api/src/app/db/engine.py` (real pool settings, libpq→asyncpg TLS translation). Its execute half is only partly done — `baselines.md` has no real `branch_smoke` timing row yet.
- **The provider cutovers already happened.** On **2026-08-05** preprod moved to **Xata** and production to **PlanetScale** (`docs/runbooks/db-provider-cutover.md`, "every step below was executed, not designed"). Xata branch creation is copy-on-write: a full create → migrate → boot → 274 tests → destroy cycle measured **63.7 s**. Per-branch preprod data sandboxes are not aspirational — `scripts/branch_smoke.sh` does it today.

So the recommendation is: **repobox becomes the implementation of that Phase 1**, in Rust, reusing those artifacts rather than reimplementing them. Three decisions follow immediately:

- **This is a new decision that must be recorded.** Decision D10 (`.brainstorm/00-index.md`, chosen 2026-08-01: Xata hosts preprod and the entire branch fleet; PlanetScale hosts production) never mentions repobox — no Neura repo references repobox anywhere. The phase plan homes the CLI in the existing `platform` user CLI. Making repobox the sandbox tool needs an ADR in `platform/docs/decisions/`, cross-referenced from D10 and Phase 1, answering open question 3 in §7.
- **Xata, not PlanetScale, for the sandbox branch fleet.** repobox v0.1 (authored 22–29 Jul 2026, before D10 existed) ships PlanetScale as its only `DatabaseProvider` — which is now the **production** provider, the one place sandboxes must never touch. The provider seam already exists (`DatabaseProvider` trait, `crates/repobox-core/src/provider.rs:103`; the concrete `PlanetScaleClient` is pinned at ~8 wiring sites in `crates/repobox/src/app.rs`). The work item is a `repobox-provider-xata` crate, not a rearchitecture — but note the trait is currently shaped around PlanetScale concepts (organizations, cluster sizes, backups, inherited roles) and needs auditing against Xata's branch model.
- **repobox must call `scripts/db_preflight.py` and reuse `scripts/branch_smoke.sh`'s reap logic**, not rewrite them. They already encode hard-won knowledge (RLS role checks, transaction-pooler hangs, three secret-redaction bugs found and fixed in review).

### What we give up, stated plainly

| Given up | Bought back by |
|---|---|
| No hosted/shareable sandbox URL in Phase 1–3 | Phase 4 `--hosted`, wrapping `railway environment new --duplicate preprod` (the mechanism `pr-preview.yml` already uses) |
| `shared` = preprod's *live* deployment, so a preprod redeploy changes your sandbox mid-session; no offline mode | Phase 4 image publishing + an `image:` binding mode (no registry push exists today in any repo — Railway builds from committed Dockerfiles into its internal store) |
| Shared preprod Postgres is genuinely shared — a bad write hits everyone | A read-only Xata credential as the default, `--write` behind confirmation, and a hard refusal to inject `ALEMBIC_DATABASE_URL` in shared mode |
| No live cross-developer registry service | The provider's own branch list, plus a nightly GitHub Actions reaper gated by the `_repobox_identity` stamp + TTL (D2, resolved: `rbx-` is shared with pre-existing unstamped branches, so reap eligibility can no longer key off the prefix alone) |

---

## 2. The developer experience

**Prerequisites, once per machine:** `repobox auth login`, plus `infisical login` or a Railway token. Two sibling checkouts (`~/code/platform`, `~/code/neura-frontend`).

**Manifest:** `repobox.workspace.yml`, committed to `abhirupghosh/platform` (the backend repo is already the hub — `neura-frontend`'s `pr-preview.yml` and `agent-full-stack-preview.yml` both delegate to workflows in the backend repo).

**Environment name** = current git branch, unchanged from repobox v0.1: `--environment` > `REPOBOX_ENV` > branch (`crates/repobox/src/context.rs`).

Every `repobox stack up` prints a **plan** before it mutates anything. `--dry-run --json` emits the plan and exits.

### (a) Frontend-only change

```bash
cd ~/code/neura-frontend && git switch -c feat/ticket-table
repobox stack up --local web
```

```
plan  environment=feat/ticket-table  workspace=platform

  web        local    http://127.0.0.1:3517            (source: --local)
  api        shared   https://api.preprod.abhirupghosh.com  (source: default)
  postgres   n/a      no local service requires it
  redis      n/a
  temporal   n/a

  isolation  none required (no stateful service in scope)
```

repobox materializes the preprod frontend env bundle (`infisical run --env=preprod --path=/frontend`, project slug `neura-k-evu`), then overlays:

| Var | Value | Why |
|---|---|---|
| `PEPPER_API_URL` | `https://api.preprod.abhirupghosh.com` | the one live seam; `getBackendBaseUrl("pepper")`. Hostname verified against DNS 2026-08-09 — the `preprod.api.…` form in `SETUP.md:457` / `docs/architecture/environments.md:112` does not resolve and is stale |
| `NEURA_API_URL` | preprod value, inert | declared in `base-url.ts` but has zero callers today; set for forward-compat only |
| `NEXT_PUBLIC_WORKOS_REDIRECT_URI` | `http://localhost:3517/auth/workos/callback` | path is fixed by `src/app/(auth)/auth/workos/callback/route.ts`; `NEXT_PUBLIC_*` is build-inlined, so this is a build-time input, not a restart-time one |
| `NODE_ENV` | `development` | Infisical's preprod payload sets `production`, which kills the dev-login shim — the exact override `scripts/serve.sh` already forces |
| `TICKETS_USE_FIXTURE`, `VIEWS_USE_FIXTURE`, `CONNECTORS_USE_FIXTURE` | `false` | show real preprod data on the pepper surface |
| `NEURA_USE_FIXTURE` | preprod's value (fixtures on) | the neura surface has no live backend routing yet; flipping this off breaks it rather than connecting it |
| `NEXT_SERVER_ACTIONS_ENCRYPTION_KEY` | HKDF-derived, **stable per environment** | a rotating key breaks every open tab with "Failed to find Server Action" |
| `DEV_LOGIN_SECRET` | HKDF-derived, stable | one-shot login link without a real WorkOS SSO round trip |

Then it runs the binding's local recipe, which in Phase 1 is literally the script the repo already ships:

```
bun run serve --backend https://api.preprod.abhirupghosh.com --dev-login
```

Zero database work. Zero provider calls. Zero Docker. The TUI shows one service row.

```bash
repobox stack url --json      # -> { "web": "http://127.0.0.1:3517", "dev_login_url": "..." }
repobox stack up --local web --share tailscale   # HTTPS via `tailscale serve`, for a PM
repobox stack down
```

**Honest note:** this flow is already possible today with `bun run serve`. repobox's added value here is uniformity (same command as the other two flows), the stable-key handling, and the machine-readable plan. Do not oversell it.

### (b) Backend change needing branched data

```bash
cd ~/code/platform && git switch -c fix/outbox-dedup
repobox stack up --local api --local worker --branch postgres
```

```
plan  environment=fix/outbox-dedup  workspace=platform

  api        local    http://127.0.0.1:8000            (source: --local)
  worker     local    task queues                      (source: --local)
  outbox     shared   preprod Railway service          (source: default)
  web        shared   https://app.preprod.abhirupghosh.com  (source: default)
             ^ WARNING: preprod's web talks to preprod's api, not yours.
               The deployed frontend is one shared process with one global
               PEPPER_API_URL — repointing it repoints it for every user and
               requires a Railway variable write plus restart.
               Add --local web to exercise your api through a UI.

  postgres   branch   xata  rbx-3f9a1c22-fix-outbox-dedup-9b41   (source: --branch)
  redis      local    redis://127.0.0.1:16379/0        (source: guard: never shared)
  temporal   local    127.0.0.1:17233                  (source: guard: local worker in scope)
  nats       off      NEURA_NATS_URL=""             (source: default)
  blob       skipped  infrastructure.storage.tier=platform  (source: default)

  isolation  namespace=rbx-3f9a1c22-fix-outbox-dedup-9b41
```

What happens, each step recorded in the append-only job ledger (`crates/repobox-core/src/jobs.rs`) so a failure is resumable with `repobox job resume`:

1. **Branch.** Create a Xata copy-on-write branch of preprod named deterministically from `(project_id, environment)` — the operation `scripts/branch_smoke.sh` already performs, measured at 63.7 s for a full create→migrate→boot→test→destroy cycle. Mint a role; store the credential in the OS keyring under `database.{project_id}.{provider_branch}.{service}`. Write the **branch identity stamp** (`_repobox_identity` row) — invariant 4 in the phase plan.
2. **Preflight.** Shell out to the repo's own `scripts/db_preflight.py --mode quick` against the branch. It already checks the three session-state proofs and the FORCE-RLS role. repobox does not reimplement this.
3. **Temporal guard.** `worker` is in scope, so temporal is forced to `local`. A local worker pointed at preprod's Temporal namespace would poll preprod's task queues and steal preprod's work — the sharpest correctness trap in this whole problem. repobox starts `temporalio/temporal:latest` on `:17233` and repoints `NEURA_TEMPORAL_HOST` for both api and worker, clearing `NEURA_TEMPORAL_API_KEY`. Override is `--shared temporal --yes`, and the reason is printed.
4. **Redis.** Never shared — preprod Redis is passwordless and lives on Railway's internal network, unreachable from a laptop, and must stay that way. A per-sandbox `redis:8-alpine redis-server --maxmemory-policy allkeys-lru` container; the eviction policy matters because the app rejects `noeviction` at boot (`apps/api/src/app/core/rate_limit.py`).
5. **Env.** `DATABASE_URL` and `ALEMBIC_DATABASE_URL` both point at the branch — migrations are legal **here and only here**. `BILLING_DEK_MASTER_KEY` is minted (stable per environment) because `APISettings` validates it at import time regardless of `BILLING_PROVIDER`, exactly the trap `pr-preview.yml` works around with `openssl rand -base64 32`.
6. **Run.** `uv run uvicorn app.main:app --port 8000 --app-dir apps/api/src` and `uv run neura-temporal-worker`, under the TUI.

```bash
repobox stack exec -- uv run alembic upgrade head
repobox stack exec -- uv run pytest apps/api/tests/integration
repobox stack logs worker --follow
repobox stack down
```

`repobox stack exec` is the highest-leverage command for agents: it runs any command with exactly the sandbox's resolved env. It **refuses** to run a migration when postgres is in `shared` mode.

**Shared-data variant — the common case, and much faster:**

```bash
repobox stack up --local api                 # DATABASE_URL = Xata preprod branch, read-only credential
repobox stack up --local api --write         # escalate to the app role; confirmation required
```

Preprod Postgres is on Xata (since the 2026-08-05 cutover), directly reachable over TLS — no proxy, no tunnel, no public endpoint to create or tear down. The default credential is read-only; `ALEMBIC_DATABASE_URL` is never injected in shared mode, at any privilege level (`migration_against_shared_data_refused`). One budget to respect: preprod's app pools already plan for ~85 of Xata's `max_connections=100` (`neura.config.deploy.yaml:33`), so sandbox connections must run through a small pool and `stack down` must close it.

### (c) Full-stack change

```bash
repobox stack up --local web --local api
```

```
  web        local    http://127.0.0.1:3517
  api        local    http://127.0.0.1:8000
  worker     shared   preprod
  outbox     shared   preprod
  postgres   shared   xata preprod (read-only)
```

`PEPPER_API_URL=http://127.0.0.1:8000`, `NEURA_API_BASE_URL=http://127.0.0.1:8000`, `NEURA_APP_BASE_URL=http://127.0.0.1:3517`, `NEXT_PUBLIC_WORKOS_REDIRECT_URI=http://localhost:3517/auth/workos/callback`. The developer never types a URL and never edits `serve.sh`.

### Agents

Every flow above works headless with `--json --no-input --yes`, and `REPOBOX_LOCAL=web,api` / `REPOBOX_BRANCH=postgres` replace the flags. `repobox agent-context --json` gains the workspace, the binding table, and the legal `--local` values, so an agent picks a composition without parsing YAML.

`repobox stack status --json` returns per binding: `{name, member, mode, mode_source, url, health, namespace}` where `mode_source ∈ {flag, env, guard, manifest}` — so when repobox overrides what an agent asked for (forced-local temporal), the agent gets a machine-readable reason.

### Fleet visibility and cleanup

```bash
repobox stack list --remote --json    # every live sandbox org-wide, from the provider's branch list
repobox stack prune --older-than 72h --yes --json
```

No registry service, no daemon. The provider's branch list *is* the registry: every branch repobox creates carries the deterministic `rbx-<project8>-` prefix (D2, resolved: reuse the existing `rbx-` prefix rather than a new `sbx-` one) and a creation timestamp — enough to enumerate candidates, though reap *eligibility* is gated by the `_repobox_identity` stamp + TTL, not the prefix (see Phase 2 below). A nightly GitHub Action runs `repobox stack prune`. This satisfies the phase plan's D16 "reaper, phase-1-mandatory" and its "registry lives outside the product DB" constraint (invariant 5 — the constraint the unmerged branch's implementation violated) without introducing new infrastructure. **Prerequisite satisfied by P0-1:** the non-interactive CLI and reaper org-level Xata API key is provisioned for the `repobox-agents` machine identity; `.brainstorm/phase0a/coordination-notes.md:92` records the original Phase-1 blocker.

---

## 3. Architecture

Three parts. No daemon, no server, no standing infrastructure. This preserves repobox v0.1's explicit invariant (`docs/architecture.md:3`: "There is no daemon and no hosted Repobox service") and the alternative rejected in `docs/features/branch-scoped-data.md`.

### 3.1 The preprod anchor

Preprod is **not a new repobox object**. It is what already exists: the Railway project's `preprod` environment for compute — `api`, `worker`, `outbox`, `minio` services (each with its own `railway.toml`, three of them pointing `dockerfilePath` at the shared `apps/api/Dockerfile`) — plus managed Redis and Temporal on Railway, the deployed frontend, and **Postgres on Xata** since the 2026-08-05 cutover.

repobox **never deploys to preprod, never mutates a Railway service definition, and creates no cloud objects against preprod compute.** The only remote objects it ever creates are Xata branches (and their credentials), in `branch` mode.

One rule makes the obvious case correct with no flags:

```yaml
data:
  base_environment: preprod
```

When the resolved environment name equals the base branch, repobox **attaches** and never invokes provider branching. `repobox stack up` while checked out on `pre-prod` is a preprod session, not a new branch.

### 3.2 How a sandbox attaches — the three-layer env merge

Every environment variable a sandbox process sees comes from exactly one of three layers, computed in that order. This is the whole model, and `repobox stack status --json` reports which layer set each value.

**L1 — BASE: the preprod env bundle.**
Fetched wholesale via `infisical run --env=preprod --path=/api -- env -0` or `railway variables -s api -e preprod --json`. All ~100 vars: `WORKOS_*`, `STRIPE_*`, `RESEND_*`, `OPENROUTER_API_KEY`, `LANGFUSE_*`, `S3_*`, `NEURA_TEMPORAL_*`. Sharing is the default because L1 is preprod, for free, with no per-dependency modelling. Every value passes through `crates/repobox-core/src/redaction.rs` before any log, TUI, or JSONL emission, and is never written inside a repo.

**L2 — ISOLATION: applied unconditionally, regardless of mode.**
For every stateful service declaring a `namespace_env`, repobox sets it from one derivation:

```
namespace = namespace_prefix(project_id, environment)
          = "rbx-" + project_id[..8] + "-" + slug(environment) + "-" + sha256(project_id:environment)[..4]
```

This is a thin wrapper over the identical SHA-256 that `provider_branch_name` (`crates/repobox-core/src/identity.rs:39`) already computes, so a keyspace prefix, an S3 prefix, a Temporal namespace, a trace environment tag and a data branch name are provably the same identity. Unconditional application is the property that makes `shared` mode safe by construction rather than by convention.

**L3 — ATTACHMENT: per service, by mode.**
`shared` → preprod's URL passes through. `branch` → provider-branch credentials from the OS keyring. `local` → `http://127.0.0.1:<port>` written into every consumer that declares that service in its `publishes` map. `hosted` → the Railway preview URL. `off` → the vars are unset.

### 3.3 Service mixing — one axis, five values

```
mode: shared | local | branch | hosted | off
```

Legality depends on kind. Code services (`api`, `worker`, `outbox`, `web`) take `shared | local | hosted | off`. Stateful services (`postgres`, `redis`, `blob`, `temporal`, `nats`) take `shared | branch | local | off`.

**Precedence**, matching the documented chain in `docs/configuration.md`:

1. Flags: `--local`, `--branch`, `--shared`, `--hosted`, `--off`, all repeatable.
2. Env: `REPOBOX_LOCAL=web,api`, `REPOBOX_BRANCH=postgres`.
3. **Guards** — rules that can force a mode, always with a printed reason and a `mode_source: guard` in JSON.
4. The manifest's `default_mode`.

There is deliberately **no auto-detection from git state**. Guessing wrong silently is worse than typing one flag, and an agent editing a file must not change the sandbox's topology. repobox *does* print a suggestion — "you are on a non-base branch in neura-frontend; did you mean `--local web`?" — but never applies it.

**Guards, derived from service role rather than a hand-maintained field** (so a new queue-consuming service added next quarter is covered automatically):

| Guard | Rule |
|---|---|
| `shared_temporal_refused` | Any service whose role is a queue consumer (`worker`, `outbox`) running `local` forces temporal to `local`. |
| `migration_against_shared_data_refused` | `ALEMBIC_DATABASE_URL` is never injected while postgres is `shared`; `stack exec` refuses migration-shaped commands. |
| `redis_never_shared` | Preprod Redis is passwordless on Railway's internal network; `shared` is only legal once a password-gated shared Valkey exists. |
| `nats_required_for_outbox` | `--local outbox` forces a local NATS; the standalone poller requires it at boot. |
| `shared_frontend_is_shared` | `--local api` with `web` in `shared` is a **warning naming the fix** (`--local web`). Not because repointing the deployed frontend is impossible — `pr-preview.yml` flips its `PEPPER_API_URL` via `railway variables --set` routinely — but because it is one shared process with one global env: any repoint has blast radius across every user of preprod and requires a variable write plus restart. Sandboxes must never mutate shared deployments. |

### 3.4 The manifest

```yaml
# repobox.workspace.yml — committed to abhirupghosh/platform
version: 1
workspace:
  id: 018f2c9a-....             # namespaces all durable local state
  name: platform

members:
  - { name: backend,  repo: abhirupghosh/platform,          path: .,                    git: { base_branch: pre-prod } }
  - { name: frontend, repo: abhirupghosh/neura-frontend, path: ../neura-frontend, git: { base_branch: preprod  } }

data:
  base_environment: preprod

bindings:
  api:
    member: backend
    role: http
    shared: { url: https://api.preprod.abhirupghosh.com, health: /health }
    local:
      exec: [uv, run, uvicorn, "app.main:app", --port, "8000", --app-dir, apps/api/src]
      url: http://127.0.0.1:8000
      health: /health
    publishes:
      PEPPER_API_URL:        "{url}"
      NEURA_API_BASE_URL: "{url}"

  worker:
    member: backend
    role: queue_consumer                      # drives the temporal guard
    local: { exec: [uv, run, neura-temporal-worker] }

  web:
    member: frontend
    role: http
    shared: { url: https://app.preprod.abhirupghosh.com, health: /api/health }
    local:
      exec: [bun, run, serve, --backend, "{api.url}", --dev-login]
      url: http://127.0.0.1:3517
      health: /api/health
    consumes: [api]
    publishes:
      NEURA_APP_BASE_URL: "{url}"
    env:
      NEXT_PUBLIC_WORKOS_REDIRECT_URI: { value: "{url}/auth/workos/callback", build_arg: true }
      NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED: { build_arg: true }
      NEXT_SERVER_ACTIONS_ENCRYPTION_KEY:  { generated: { stable_per_environment: true, bytes: 32 }, build_arg: true }
      NODE_ENV: { value: development }

state:
  postgres:
    default_mode: shared
    shared: { provider: xata, database: platform, branch: preprod, role: readonly }
    branch: { provider: xata, database: platform, base_branch: preprod }
    local:  { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env:
      DATABASE_URL:         pooled
      ALEMBIC_DATABASE_URL: { direct: true, refuse_when_shared: true }
      NEURA_DB_URL:      direct
    preflight: [python, scripts/db_preflight.py, --mode, quick]

  redis:
    default_mode: local
    local: { image: "redis:8-alpine", host_port: 16379, container_port: 6379, command: [redis-server, --maxmemory-policy, allkeys-lru] }
    env: { REDIS_URL: url }
    namespace_env: REDIS_KEY_PREFIX

  blob:
    default_mode: off
    off:    { tier_override: { storage: platform } }      # skips S3 validation at boot
    shared: { }                                            # preprod bucket, prefixed writes
    local:  { image: "cgr.dev/chainguard/minio:latest", host_port: 16900, container_port: 9000, command: [server, /data] }
    env: { S3_ENDPOINT_URL: endpoint, KB_STORAGE_PRESIGN_ENDPOINT: endpoint }
    namespace_env: S3_KEY_PREFIX

  temporal:
    default_mode: shared
    local: { image: "temporalio/temporal:latest", host_port: 17233, container_port: 7233, command: [server, start-dev, --ip, 0.0.0.0, --namespace, default] }
    env: { NEURA_TEMPORAL_HOST: hostport, NEURA_TEMPORAL_API_KEY: clear_when_local }
    namespace_env: NEURA_TEMPORAL_NAMESPACE

  nats:
    default_mode: off
    local: { image: "nats:2.12-alpine", host_port: 16222, container_port: 4222, command: [--jetstream] }
    env: { NEURA_NATS_URL: url }

secrets:
  source: infisical                # or railway
  paths:  { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable:                # HKDF(workspace_master_key, environment_name)
    - BILLING_DEK_MASTER_KEY
    - SESSION_COOKIE_PASSWORD
    - NEXT_SERVER_ACTIONS_ENCRYPTION_KEY
    - DEV_LOGIN_SECRET
  overrides:
    BILLING_PROVIDER:       "null"      # NullBillingAdapter: no SDK, no network, no card
    NOTIFICATIONS_PROVIDER: console     # no sandbox ever emails a customer
    LANGFUSE_TRACING_ENVIRONMENT: "{namespace}"
```

Two things worth calling out:

- **`publishes` inverts the wiring.** A service declares the env vars by which *others* reach it. Adding a sixth service is a two-line change, and nobody hand-maintains an edge list.
- **`build_arg: true`** marks vars baked at build time. `NEXT_PUBLIC_*` are compiled into the client bundle by `next build`; `HARNESS_REPO_TOKEN` is a Docker `ARG`. Restarting a container with a new value for these silently has no effect. repobox forces a rebuild or refuses — a whole class of "configured but not really" bugs that would otherwise be blamed on repobox.

### 3.5 Generated artifacts

Generated runtime artifacts obtain their environment directory from
`RepoboxPaths::workspace_state(workspace_id, environment)`; consumers must not reconstruct it
from manifest strings. On Linux the resulting layout is
`$XDG_STATE_HOME/repobox/workspaces/<workspace-uuid>/<sanitized-environment>-<32hex-discriminator>/`
(normally `~/.local/state/repobox/workspaces/...` when `XDG_STATE_HOME` is unset). The
environment discriminator prevents distinct names that sanitize to the same slug from sharing
durable state. Other platforms use the platform state directory selected by `RepoboxPaths`.

- **`generated-config/neura.config.yaml`** — a copy of the committed `neura.config.deploy.yaml` with per-dependency tier rewrites applied (e.g. `infrastructure.storage.tier: platform` when blob is `off`), exported as `NEURA_CONFIG_PATH`. repobox drives the tier system the repo already has (`Tier = customer | docker | platform`) rather than inventing a parallel abstraction.
- **`stack/state.json`** and its adjacent persistent lock files — durable supervised-process lifecycle state.
- **`compose.generated.yml`** (Phase 3) — only the containerized local services.

Generated runtime artifacts are never written inside either repository.

### 3.6 Reusing the existing runtime — what carries over and what does not

For containerized bindings, the compose *transform* carries over verbatim: `transform_project` (`crates/repobox-runtime-compose/src/driver.rs:254`) is service-name-generic — it deletes an arbitrary set of services, strips their `depends_on` edges, and injects env into survivors. Service mixing at the compose layer is: put every `shared` binding's compose service name into `remote_services`, and its resolved `publishes` output into `global_environment`.

What does **not** carry over is everything that computes those two inputs today, and this is where the honest engineering cost lives:

- `remote_services` is currently derived from `config.services` — which is `deny_unknown_fields`, single-kind (`Postgres`), with a mandatory `remote: Planetscale` block (`crates/repobox-core/src/config.rs:79`). Pinned app services need the **new** `WorkspaceConfig` surface in §5, not a widening of `config.services` (adding a non-database service there would route it into the PlanetScale provisioner and fail `up` with `database_binding_not_found`).
- `global_environment` values currently come only from provisioned branch credentials (`environment.rs:3183+`). Preprod endpoints are not credentials; the binding resolver is the new value source, merged alongside `stored_environment_variables`.
- Only the `up` path uses the transformed project. `stop`, `restart`, `logs`, and `status` (`driver.rs:86–285`) still address the untransformed compose files — they must learn the same removal, or `restart <pinned-svc>` targets a service that should not exist locally.
- `remove_dependencies` rewrites only `depends_on`; `links`, `network_mode: "service:x"`, `volumes_from` pass through untouched in `ComposeService.extra`. References to a pinned service through those must be a hard error in v1, not silently broken networking.
- Zero-config detection misses Neura's own compose file: `COMPOSE_NAMES` (`crates/repobox-runtime-compose/src/detect.rs:10`) lists only the four standard names, and the generated `docker-compose.services.yml` matches none of them. Extend the list, and make explicit `runtime.compose.files` configuration bypass detection entirely.
- `LocalServiceConfig.compose_service` is non-optional even under the `Native` driver (`config.rs:100`) — the documented native escape hatch is not currently expressible; make it driver-scoped.

For exec bindings (Phase 1), the same env map is passed as process env — the existing native path already does `.envs(&variables)`.

---

## 4. The data plane

The rule in one sentence: **sharing is the default because L1 is preprod's bundle; branching is a per-service opt-in that only changes L3.** Only one of the five stateful dependencies needs a provider.

### 4.1 Postgres — the only one that needs a provider
> [!IMPORTANT]
> **Xata pgwire is asyncpg-only from a laptop (verified 2026-08-10).** `psql`/libpq completes TCP + the Postgres SSLRequest but then hangs in the TLS handshake against Xata's gateway; `asyncpg` with `ssl=True` (the app's own driver, per `engine.py`) connects instantly, and the Xata control plane over HTTPS (the `xata` CLI + org key) is fine. Any repobox tooling or acceptance check that reaches shared/branch Postgres must use the asyncpg path, never a raw `psql` call. This is the concrete face of the repo's "libpq→asyncpg TLS translation" note.


Preprod Postgres is on **Xata** (cutover executed 2026-08-05, `docs/runbooks/db-provider-cutover.md`); production is on **PlanetScale**. Sandboxes only ever touch the Xata side.

| Mode | Mechanism |
|---|---|
| **`shared`** (default) | Connect directly to the Xata preprod branch over TLS with a **read-only credential**. No proxy, no tunnel, nothing created or torn down — the Railway TCP-proxy ceremony in `docs/runbooks/local-preprod-e2e-testing.md` described the pre-cutover world and that runbook should be marked stale (its frontend peer `docs/testing-e2e.md:619` too). `--write` escalates to the app role behind a confirmation. `ALEMBIC_DATABASE_URL` is refused at both privilege levels. Connection budget: preprod's own pools plan ~85 of `max_connections=100` (`neura.config.deploy.yaml:33`), so the sandbox pool is small and `stack down` closes it. |
| **`branch`** | Fork preprod on Xata — copy-on-write, proven at 63.7 s for a full create→migrate→boot→274-tests→destroy cycle (`branch_smoke.sh`). Name is `provider_branch_name(project_id, environment)` — a pure function, no network, no local state — so a developer and their agent on the same git branch converge on the same data branch automatically. Role minted, credential in the OS keyring, `_repobox_identity` stamp written, then `scripts/db_preflight.py --mode quick` gates the connection. `repobox stack data reset` re-forks using the existing forward-only `planned → staged → credentialed → old_deleted → swapped → complete` state machine. |
| **`local`** | `pgvector/pgvector:pg18` on `:16432`, seeded via the existing `bootstrap.mode: import`. |

**The branch identity stamp is what makes this safe.** repobox writes `_repobox_identity` on every branch it creates and verifies it *before* injecting any `DATABASE_URL` under `branch` mode and *before* running any migration. A stamp reading `preprod` or `prod` is a hard refusal. This matters because refusing at repobox's own boundary is not enough — a developer who exports `ALEMBIC_DATABASE_URL` by hand, or runs the api container's entrypoint (`app/db/migrate.py` under `pg_advisory_lock(839271)`) instead of bare uvicorn, bypasses a boundary check but not a stamp check.

**Provider note.** repobox v0.1 ships one `DatabaseProvider` implementation — PlanetScale, pinned at ~8 wiring sites (`crates/repobox/src/app.rs:235,2516,2521`…) over an existing trait seam (`crates/repobox-core/src/provider.rs:103`, already exercised by a `FakeProvider` in tests). That provider is now **production's** engine per D10, and D10's research note records PlanetScale branches as restore-based, not copy-on-write — minutes at preprod's data size, versus Xata's seconds. Phase 2 adds `repobox-provider-xata` and makes selection config-driven through the `RemoteServiceConfig` tagged enum. PlanetScale support stays for production-adjacent use. The trait needs a light audit first: it currently speaks PlanetScale's nouns (organizations, cluster sizes, backups, inherited roles). **Prerequisite satisfied by P0-1:** the org-level Xata API key for non-interactive use is provisioned for the `repobox-agents` machine identity; `coordination-notes.md:92` records why the interactive `xata` CLI alone could not serve a reaper.

### 4.2 Redis — never shared today

Preprod Redis is passwordless on Railway's internal network — unreachable from a laptop, and it must stay unexposed. Every sandbox gets its own `redis:8-alpine redis-server --maxmemory-policy allkeys-lru`; the eviction policy is load-bearing because the app rejects `noeviction` at boot (`apps/api/src/app/core/rate_limit.py`), and on managed providers that deny `CONFIG` the app can only observe, not self-heal.

The manifest already carries `namespace_env: REDIS_KEY_PREFIX`, so the day a password-gated shared Valkey exists (SETUP.md's "Shared cache" section, `apps/api/src/app/core/redis_prefix.py`), flipping `default_mode: shared` gives per-sandbox isolation of the jti denylist, session-version counters, rate-limit buckets, webhook idempotency, five debounce namespaces and CloudEvent dedup, with no code change.

### 4.3 Blob storage — skipped by default, prefixed when shared

Default is `off`: the generated config sets `infrastructure.storage.tier: platform`, which skips S3 validation entirely at boot. Login and reads do not touch S3.

`--shared blob` points at the preprod bucket with `S3_KEY_PREFIX=sandboxes/<namespace>/`. `neura.config.deploy.yaml:87` already reads `${S3_KEY_PREFIX:-pepper-kb}`, so this is zero provisioning and zero app change. `--local blob` runs the MinIO wrapper on `:16900` and rewrites `S3_ENDPOINT_URL` / `KB_STORAGE_PRESIGN_ENDPOINT`.

The frontend needs nothing here — uploads go browser-direct to a pepper-issued presigned URL.

**Honest gap:** blob "branching" is prefix-only, not copy-on-write. A branched Postgres contains rows referencing knowledge files that do not exist under the sandbox prefix, so any flow that reads an uploaded document sees dangling references. The phase plan makes the same trade explicitly ("shared demo bucket — branch rows reference its keys"). A read-through fallback (`S3_KEY_PREFIX_FALLBACK` in `providers/s3.py`) is deferred and listed as an open question.

### 4.4 Temporal — the sharpest trap

`shared` is safe for a local `api` (it only starts workflows) and **unsafe for a local `worker`**, which would poll preprod's task queues, steal preprod's work, and double-fire eight boot-started crons including the GDPR purge. repobox's guard forces temporal to `local` (`temporalio/temporal:latest` on `:17233`, or the committed `neura-harness/docker-compose.temporal.yml`) whenever a queue-consumer role is local.

`namespace_env: NEURA_TEMPORAL_NAMESPACE` is in the manifest so that per-sandbox namespaces on a shared Temporal become a config change if and when someone provisions them. Task-queue-level prefixing inside one namespace would need a small backend change that this design does not own.

### 4.5 NATS

`NEURA_NATS_URL` is `${?VAR}` optional, so `off` is legal and cheap — the streaming seam becomes a no-op. `--local outbox` forces a local `nats:2.12-alpine` on `:16222`, because the standalone poller requires NATS at boot.

### 4.6 Everything with no local equivalent

WorkOS, Stripe, Resend, OpenRouter, Langfuse, and the integration providers (Freshdesk / Salesforce / Google Drive / Gmail / ServiceNow / ManageEngine) stay live on preprod's shared credentials — matching phase-plan decisions D12 (fully-live providers, writeback collisions accepted) and D15 (shared LLM key). Two safety overrides are forced by default and are not optional: `BILLING_PROVIDER=null` (the `NullBillingAdapter` has no SDK and no network) and `NOTIFICATIONS_PROVIDER=console` (no sandbox ever emails a customer).

---

## 5. What changes in repobox

### Phase 0 — the spike (days, no Rust)

Commit `repobox.workspace.yml` plus a ~200-line `scripts/repobox-stack.sh` to `abhirupghosh/platform` that implements the three flows by shelling to `railway variables` / `infisical run`, `bun run serve --backend <url>`, `uvicorn`, and — for shared data — a read-only Xata credential. **Throwaway** — its only purpose is to validate the manifest shape before any Rust is written, and to force the three non-code prerequisites: verify the provisioned org-level Xata API key, verify the read-only role on the Xata preprod branch, and record the "repobox implements Phase 1" ADR. (The preprod hostname question is already closed: `api.preprod.abhirupghosh.com` resolves; `preprod.api.abhirupghosh.com` does not — fix `SETUP.md:457` and `docs/architecture/environments.md:112`.)

### Phase 1 — `repobox stack`, usable end-to-end (~1–2 weeks)

Scoped deliberately to **exec recipes only** — no container builds, no new provider — because that is what makes 1–2 weeks honest. The env-injection machinery exists; the resolver that feeds it is the new code.

| Change | Location |
|---|---|
| `WorkspaceConfig` type + `repobox.workspace.yml` discovery, walking up from cwd exactly like `RepoboxConfig::discover()` (`config.rs:354`), `deny_unknown_fields` throughout, schemars-generated JSON Schema exposed via `repobox config schema --workspace --json`. `.repobox.yml` is untouched — **no breaking migration**, and pinned services deliberately do NOT enter `config.services` (see §3.6). | `crates/repobox-core/src/config.rs` |
| `Command::Stack(StackCommand)` with `Up { --local, --shared, --branch, --hosted, --off (all repeatable), --write, --share, --detach }`, `Down`, `Status`, `Url`, `Exec`, `List`, `Prune`. Reuses the existing `--json / --dry-run / --yes / --no-input` globals and the exit-code table. | `crates/repobox/src/cli.rs` |
| **New:** the binding resolver. Computes modes, applies guards, expands `{url}` / `{namespace}` templates into a `BTreeMap<String,String>`, validates illegal combinations, returns a `BindingTable` that `status --json` serializes verbatim, with `mode_source` per binding. | `crates/repobox/src/stack.rs` |
| **New:** `namespace_prefix(project_id, environment)` as a thin wrapper over the same SHA-256 as `provider_branch_name`. | `crates/repobox-core/src/identity.rs` |
| **New:** preprod bundle materialization via `infisical run` / `railway variables --json` into memory, every value through the existing `SecretRedactor`. Never written inside a repo. | `crates/repobox/src/secrets.rs` |
| `workspace_secret_key(workspace_id, name)` plus HKDF derivation from a workspace master key in the OS keyring, so `BILLING_DEK_MASTER_KEY` / `NEXT_SERVER_ACTIONS_ENCRYPTION_KEY` / `DEV_LOGIN_SECRET` / `SESSION_COOKIE_PASSWORD` are **stable per environment and identical across machines** — a developer and their agent on the same branch derive the same values with no coordination. | `crates/repobox/src/credentials.rs` |
| Generate `neura.config.yaml` with tier rewrites into the XDG state dir; export `NEURA_CONFIG_PATH`. | `crates/repobox/src/app.rs` |
| Extend `agent-context --json` with the workspace, binding table, and legal `--local` values. | `crates/repobox/src/app.rs` |
| Small unblocking fixes: extend `COMPOSE_NAMES` with `docker-compose.services.yml` (and make explicit `runtime.compose.files` bypass detection); make `LocalServiceConfig.compose_service` optional under the `Native` driver. | `crates/repobox-runtime-compose/src/detect.rs`, `crates/repobox-core/src/config.rs` |

**After Phase 1:** all three developer flows work, against shared preprod data, with exec-based local services. This is the point at which the stale runbooks can be deleted.

### Phase 2 — real branchable data (+2–3 weeks; unblocked — the Xata cutover already happened)

- **New crate `crates/repobox-provider-xata`** implementing `DatabaseProvider` (`crates/repobox-core/src/provider.rs`), after a light audit of the trait's PlanetScale-shaped nouns. Xata has no Terraform provider; the phase plan already specifies wrapping the REST API directly, with "reset = delete + recreate" and exponential backoff for control-plane blips. The P0-1-provisioned org-level Xata API key supplies non-interactive authentication (interactive `xata auth login` cannot serve a reaper).
- Provider selection driven by the `RemoteServiceConfig` tagged enum, replacing the hardcoded `PlanetScaleClient` at the ~8 wiring sites in `crates/repobox/src/app.rs`.
- `_repobox_identity` stamp write + verify; migration refusal keyed off the stamp.
- `preflight:` hook shelling to `scripts/db_preflight.py` before a branch is handed to any process.
- `repobox stack list --remote` and `prune --older-than`; reap eligibility is the `_repobox_identity` stamp (marks a stack sandbox) plus TTL, not the `rbx-` prefix — unstamped `rbx-` branches are listed read-only and never reaped. Nightly GitHub Action calling the same binary with a service token.

### Phase 3 — containerized local bindings (+2–3 weeks)

- Route the native path through `RuntimeDriver` and support **N simultaneous runtime instances**, one per local binding. Today `RuntimeConfig::Native` bypasses the trait entirely (`app.rs:401+`) and supports exactly one argv. This is the largest genuine re-architecture in the plan and should not be started earlier than it needs to be.
- Apply the service-removal transform on `stop` / `restart` / `logs` / `status` (today only `up` uses it — §3.6), and hard-error on `links` / `network_mode: "service:x"` references to a pinned service.
- Multi-member Compose generation with absolute `build.context` per member and per-binding `build.args` (notably `HARNESS_REPO_TOKEN`).
- TUI dashboard fanned into per-member panes.

### Phase 4 — hosted sandboxes and pinned images (+2 weeks each)

- **New crate `crates/repobox-runtime-railway`** implementing `RuntimeDriver` over `railway environment new <name> --duplicate preprod` → `railway variables --set` → `railway up --service <s> --ci` → healthcheck poll → `railway environment delete`. This is exactly what `.github/workflows/pr-preview.yml` already does; moving it behind the trait gives `--hosted` and shareable URLs for ~2 weeks of shelling out plus ledger integration. Requires `*.preview.abhirupghosh.com` registered as a WorkOS wildcard redirect first.
- Add an image build-and-push step to `deploy-preprod.yml` and the frontend equivalent (today **no workflow in any repo pushes to a registry** — Railway builds each committed Dockerfile into its internal, non-pullable store; the frontend has no prod deploy workflow at all, deploying via Railway's GitHub integration), then an `image:` binding mode so a `shared` service can optionally run as a **local container from preprod's exact image**. This is what buys back reproducibility, offline work, and pinned-code-plus-branched-data.

### Hard gate before Phase 1 starts

`.brainstorm/03-infra-machinery-audit.md` records that the verification/sandbox stack lives on the unmerged 263-commit `codex/agent-verification-infra` branch, and `neura-frontend`'s workflows delegate to backend workflows (`agent-full-stack-preview.yml`, `docker-full-stack-smoke.yml`) not present in the backend checkout's `.github/workflows/`. Someone must read that branch and write a one-page reconciliation before any Rust is written — in particular confirming that its `sandbox.py` registry design (inside the multi-tenant app DB, dual-written to JSONL) stays rejected per invariant 5, while salvaging its compose generator and env-synthesis knowledge. Two independent design passes flagged this; the risk of repobox being a third parallel attempt is real and cheap to eliminate.

---

## 6. What we take from alien

### Verbatim: nothing

Two independent reasons, in order of weight.

**1. Licensing.** `alien/LICENSE.md` is **FSL-1.1-Apache-2.0** (Functional Source License, Apache 2.0 Future License), **not plain Apache-2.0** as assumed. It converts to Apache-2.0 only on the second anniversary of each version's release (copyright 2026, so current main converts ~2028), and until then prohibits "Competing Use." Internal-only use is very likely the Permitted Purpose, but linking `alien-core` into repobox — a public repo — and shipping it needs a real legal read, not an engineer's. Alien's crates are also not published to crates.io, so any dependency is a git pin on a repo we do not control.

**2. Fit.** Alien is ~520k LOC of Rust plus ~20k of TypeScript solving *managed self-hosting into untrusted third-party cloud accounts*: cross-account IAM assume-role, least-privilege permission derivation, preflight compatibility checks, an outbound-only operator agent. Neura has one trusted org, one Railway project, one preprod. And decisively: **Alien has no Railway platform.** `crates/alien-core/src/platform.rs` is `Aws | Gcp | Azure | Kubernetes | Machines | Local | Test`. Adopting Alien is inseparable from migrating preprod to Kubernetes plus building a container registry Neura does not have (no `.tf` anywhere; every deploy workflow calls `railway up`). That is a Railway-to-Kubernetes migration wearing a sandbox-tooling costume.

There is also a pointed irony: `ls crates/alien-infra/src/postgres/` returns only `local.rs` and `mod.rs`. **Alien has no cloud Postgres controller and no branch, fork, snapshot, or clone primitive anywhere.** Adopting it would be a regression on the one capability repobox already has.

### Principles, adopted

| Principle | Where in alien | How it shows up here |
|---|---|---|
| A single per-resource lifecycle tag expresses "point at the shared instance" vs "I own this one" | `stack.add(resource, 'frozen' \| 'live')`, `packages/core/src/stack.ts` | the `mode` axis. We need five values rather than two because branching data is a first-class requirement Alien does not have. |
| An external process resolves scoped connection params for a resource running in a *different* deployment | Remote Bindings / BYOB, `crates/alien-bindings`, `examples/byob-storage-ts` | the binding table — resolved statically from a manifest instead of dynamically over an API, because our "other deployment" is one known preprod. |
| One resumable Create/Ready/Update/Delete state machine per (resource kind × target), with explicit terminal states | `#[controller]` macro; `crates/alien-infra/src/postgres/local.rs` is the clearest small example | the Xata branch lifecycle, expressed in repobox's existing append-only job ledger and forward-only checkpoints rather than by importing `alien-macros`. |
| Local-first parity: every cloud resource has a documented local equivalent | `crates/alien-local` | **deliberately inverted.** Our default is remote-first (shared preprod), local-on-demand, because preprod already exists and local parity for WorkOS / Temporal Cloud / OpenRouter does not. |

### Explicitly not adopted

`alien-manager`, `alien-operator`, `alien-worker-runtime` + `alien-worker-protocol`, `alien-permissions`, `alien-preflights`, `alien-terraform`, `alien-cloudformation`, `alien-ai-gateway`, `infra/{aws,gcp,azure}/*.tf`, and `alien dev` / `crates/alien-local`.

The last one deserves a sentence: `alien dev` is `Platform::Local`-only, deliberately weakened (`PermissiveAuthValidator`, `InMemoryTelemetryBackend`), and per-machine under `~/.alien-cli/<agent_id>/` with no shared or branchable state. That is the exact opposite of "data shared by default, branchable on demand."

**Action item:** record this as an ADR in `platform/docs/decisions/` so "should we just use Alien?" is answered once with evidence rather than relitigated each quarter. The answer changes only if the BYOC ambition in `.brainstorm/00-index.md` ("installable into a customer's AWS/Azure/GCP VPC") becomes a committed near-term bet — in which case `alien-infra`'s per-(resource × platform) controller matrix is precisely what `packages/neura-config`'s `tier: platform` has been a stub for, and building it in-house is a multi-year project.

---

## 7. Risks and open questions

### Risks

**Shared preprod Postgres reachable from every laptop.** Post-cutover this is a direct TLS connection to Xata, not a public proxy — better than the pre-cutover world, but the exposure is now credential hygiene plus connection budget. The seatbelts: the default credential is **read-only** (must be created before rollout, or this ships with no seatbelt at all — hard prerequisite), sandbox pools are small against Xata's `max_connections=100` of which preprod's own services plan ~85, and `stack down` closes the pool.

**Sandbox data-sharing semantics conflict with the phase plan's naming.** repobox derives branch names deterministically from `(project_id, environment)`, so two developers — or a developer and their agent — on the same git branch converge on the *same* branch. `.brainstorm/04-phase-plan.md` specifies `sbx-{owner}-{slug}`, which gives every owner a *different* branch. (The letters themselves are settled — D2 resolved to reuse the existing `rbx-` prefix, and that's what shipped in P1A-2; the conflict below is about the *shape* of the name, owner-scoped vs. deterministic, not the prefix string.) The task brief says data should be shared across sandboxes by default, which favours the deterministic form; the phase plan favours owner isolation. **This needs an explicit decision before Phase 2**, and the derivation should be made configurable either way.

**`shared` means preprod's live deployment, not a pinned artifact.** A preprod redeploy mid-session changes your sandbox's behaviour under you; offline work is impossible; you cannot combine pinned code with branched data. Image publishing plus the `image:` binding mode (Phase 4) is the fix, and it is deliberately deferred — no repo pushes images anywhere today.

**Migration refusal can be bypassed.** repobox refuses to inject `ALEMBIC_DATABASE_URL` in shared mode and refuses migration-shaped `stack exec` commands, but a developer who exports it themselves, or runs the api entrypoint's `app/db/migrate.py` instead of bare uvicorn, gets past the boundary. The `_repobox_identity` stamp (Phase 2) is the durable answer; between Phase 1 and Phase 2 there is a real gap.

**WorkOS is host-bound and hard-required at boot.** Missing `WORKOS_CLIENT_ID` aborts with `StartupError`; the callback path is fixed to `/auth/workos/callback` and the origin must be pre-registered; wildcard redirects cannot live on public-suffix domains like `*.up.railway.app`. Local sandboxes work only because they fall back to `DEV_LOGIN_*`, which is a triple-gated but genuine unauthenticated-login path. Making it the default daily login makes an auth bypass part of the workflow — every gate must be preserved exactly, and Phase 4 needs `*.preview.abhirupghosh.com` provisioned first.

**Stale documentation is actively misleading.** `docs/runbooks/local-preprod-e2e-testing.md` (Railway TCP proxy, pre-cutover), `neura-frontend/docs/testing-e2e.md:619` (same assumption), and the `preprod.api.abhirupghosh.com` hostname in `SETUP.md:457` / `docs/architecture/environments.md:112` (does not resolve; verified 2026-08-09) all describe a world that ended on 2026-08-05. Fixing these is cheap and should land with Phase 0, or the first onboarded developer follows a runbook into a wall.

**Secret materialization widens blast radius.** `railway variables -s <svc> -e preprod --json` needs a Railway token with preprod read across services, which is broader than Infisical's per-path scoping. Prefer the Infisical path (machine identity, as the phase plan specifies) and treat Railway as the fallback.

**Neura has no committed Compose file for its own services — but the gap is narrower than it looks.** `docker-compose.services.yml` is generated by `uv run platform setup` and gitignored (`.gitignore:21`); the only committed backend compose is `tests/docker-compose.tbls.yml`. However: repobox reads compose from disk, not git, so any provisioned dev machine has the generated file (once `COMPOSE_NAMES` learns its name); `neura-harness` ships two *committed* compose files (`docker-compose.temporal.yml`, `docker-compose.otel.yml`) that serve as Phase-1 local recipes for temporal and otel; and a full-stack compose generator exists on the unmerged 263-commit branch. Phase 1 sidesteps all of this with exec recipes; Phase 3 generates Compose from Dockerfiles, and `apps/api/Dockerfile` needs a plain (non-BuildKit-secret) `HARNESS_REPO_TOKEN` ARG, putting a private-repo credential in every developer's local build history.

**Phase 3 quietly requires re-architecting runtime dispatch.** `RuntimeDriver` is not used polymorphically anywhere today — the native path bypasses the trait entirely and only one `ComposeRuntime` is ever constructed. If that is underestimated, the phased plan stalls exactly where local containers start being useful.

### Open questions

1. **Finish Phase 0a's execute half.** The cutover itself happened (2026-08-05), and P0-1 provisioned the org-level Xata API key. `baselines.md` still needs the real `branch_smoke` timing row before the Phase-0 exit gate.
2. **Deterministic-shared or owner-scoped branch names?** See above. Affects the registry, the reaper, and whether an agent shares its human's data.
3. **Does repobox replace `platform sandbox up`, or become its engine?** The phase plan puts the CLI home in the existing `platform` user CLI (ADR-0017 posture). Two plausible answers: repobox is the tool and `platform sandbox` is never built, or `platform sandbox` shells out to repobox. Pick one in the ADR before Phase 1 ships, or both exist forever. D10 and the phase plan must be cross-referenced either way — today they do not mention repobox at all.
4. **Blob read-through.** Does `providers/s3.py` grow an `S3_KEY_PREFIX_FALLBACK` so a branched sandbox can read preprod's existing objects while writing to its own prefix? Without it, every knowledge-file flow in a branched sandbox sees dangling references.
5. **Per-sandbox Temporal namespaces.** Who provisions them, and is the namespace-create call cheap enough to do on every `stack up`? Until answered, local-worker sandboxes cannot exercise the real Temporal Cloud path.
6. **Shared Valkey.** Is non-prod converging on one hosted Valkey (Aiven `valkey-nonprod`)? If yes, `redis.default_mode` flips to `shared` and `REDIS_KEY_PREFIX` does the isolation — but the eviction-policy boot gate must be satisfied out of band, since managed providers that deny `CONFIG` cannot be self-healed.
7. **What is on the 263-commit branch?** See the hard gate in §5. This is the cheapest open question to close and the most expensive to ignore.

---

## Appendix A — adversarial verification record

Six load-bearing claims from the first draft were independently fact-checked against the checkouts (latest `origin/main` of each repo, 2026-08-09). All six came back *partially true*; the corrections are folded into the text above. The substantive ones:

1. **`transform_project` reuse** — the compose transform is service-generic and reusable verbatim, but its input pipeline is PlanetScale-only; a new declaration/resolution layer is required, plus `stop`/`restart`/`logs`/`status` parity and `links`/`network_mode` handling (§3.6, §5).
2. **The frontend seam** — `PEPPER_API_URL` only; `NEURA_API_URL` has zero callers; the seam is a `src/`-scoped invariant (scripts carry their own fallbacks); "deployed frontend cannot be repointed" was false — the guard is justified by blast radius, not impossibility (§1, §3.3).
3. **Phase-plan alignment** — the spec match is verbatim, and the package DAG is now landing on `main`; the prior build lives on an unmerged branch whose registry design invariant 5 explicitly repudiates. P0-1 removed the former Xata REST credential blocker (§1, §5).
4. **D10 and repobox** — D10 never mentions repobox (no Neura repo does); repobox v0.1 predates D10 and its PlanetScale provider is now *production's* engine; "repobox targets the wrong provider" was a category error — the real work item is `repobox-provider-xata` over the existing trait seam, plus an ADR recording the new decision (§1, §4.1).
5. **Where preprod's data lives** — the Railway-TCP-proxy runbook is stale; preprod cut over to Xata and production to PlanetScale on 2026-08-05; Xata CoW branching is proven at 63.7 s. The entire shared-mode proxy machinery in the first draft was deleted in favour of direct TLS + read-only credential (§2, §4.1, §5, §7).
6. **Registries and compose** — confirmed: no repo pushes images to any registry (Railway builds committed Dockerfiles into its internal store; the frontend has no prod deploy workflow). But "repobox cannot attach to a compose file here" was overstated — the real defects are `COMPOSE_NAMES` detection and the non-optional `compose_service`, both small fixes (§3.6, §5, §7).
