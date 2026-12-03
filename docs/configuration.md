# Configuration reference

Repobox discovers `.repobox.yml` from the requested repository upward. Version 1 is strict: unknown fields, duplicate environment-variable assignments, duplicate Compose service mappings, invalid names, multiple primary databases, empty Compose file lists, and empty native commands fail validation.

Print the exact machine-readable schema with:

```sh
repobox config schema --json
```

## Complete example

```yaml
version: 1

project:
  id: 018f6f4e-7040-7000-8000-000000000001
  name: example
  git:
    base_branch: main

runtime:
  driver: compose
  compose:
    files:
      - compose.yaml
    profiles: []

services:
  db:
    kind: postgres
    primary: true
    local:
      compose_service: db
    remote:
      provider: planetscale
      organization: acme
      database: example
      base_branch: main
      cluster_size: auto-smallest
    bootstrap:
      mode: empty
    env:
      pooled: DATABASE_URL
      direct: DIRECT_DATABASE_URL

data:
  allow_copy: false

agents:
  claude: true
  codex: true
```

## Project

- `project.id` is a non-nil UUID and the stable namespace for provider identities and local state. Do not regenerate it when moving or cloning a configured repository.
- `project.name` is the human label and defaults to the repository directory name during init.
- `project.git.base_branch` defaults to `main` and identifies the backup source and merged-branch comparison target.

## Runtime

Compose runtime:

```yaml
runtime:
  driver: compose
  compose:
    files: [compose.yaml, compose.dev.yaml]
    profiles: [dev]
```

Native runtime:

```yaml
runtime:
  driver: native
  native:
    command: [npm, run, dev]
    interactive: true
    working_directory: .
```

Native execution always receives the configured database variables. A human,
non-JSON run with `interactive: true` inherits stdin and remains in the terminal's
foreground process group, so terminal reads and job control work normally. JSON,
non-interactive, and `interactive: false` runs close stdin and use an isolated
managed process group; JSON mode captures redacted stdout and stderr as events.
Native `--detach` is unsupported in v0.1.

### Application-driver TLS

PlanetScale connection URLs use `sslmode=verify-full&sslrootcert=system`, the
provider's secure libpq form. Repobox preserves those parameters rather than
downgrading verification for a lowest-common-denominator driver.

Some non-libpq clients treat `system` as a literal filename. For example,
[`asyncpg`][2] requires the application adapter to pass `ssl=True` so Python
creates a hostname-verifying context from the trust store configured for that
runtime:

```python
pool = await asyncpg.create_pool(
    dsn=os.environ["DATABASE_URL"],
    ssl=True,
)
```

Keyword arguments override the corresponding DSN TLS settings. A native wrapper
may instead translate the sentinel to a verified CA-bundle path resolved inside
that exact runtime, but a host-specific path is not portable to Compose, macOS,
Windows, or a hosted environment. Do not remove certificate verification merely
to make the URL parse.

See PlanetScale's [connection parameters][1] and the driver's TLS documentation
before adapting an injected URL.

[1]: https://planetscale.com/docs/postgres/connecting/quickstart
[2]: https://magicstack.github.io/asyncpg/current/api/index.html?highlight=ssl

## Services

Every entry under `services` is one PostgreSQL data service.

- `kind` must be `postgres` in v0.1.
- `primary` may be true for at most one service. Init assigns `DATABASE_URL` and `DIRECT_DATABASE_URL` to the primary; additional services receive normalized service prefixes.
- `local.compose_service` names the service removed from transient Compose. It is
  required under the Compose runtime driver and optional under the native runtime driver.
- `remote.provider` is the tagged discriminator and must be `planetscale` or `xata`.
- For `provider: planetscale`, `remote.organization`, `database`, and
  `base_branch` identify the source database. `base_branch` defaults to `main`.
- For `provider: planetscale`, `remote.cluster_size` is a provider SKU or
  `auto-smallest` (the default). Automatic selection considers eligible numeric
  SKUs and chooses the smallest. It minimizes initial cost; it does not estimate
  the memory required to import or query the configured data.
- For `provider: xata`, `remote.organization` is the Xata organization slug and
  `remote.project` is the Xata project identifier. Both are required.
- Xata defaults are `base_branch: preprod`, `region: us-west-2`,
  `instance_type: xata.small`, `postgres_version: "18"`, and `replicas: 0`.
  Set any of these fields explicitly when the project requires a different Xata
  branch configuration.
- `replicas` counts read replicas **beyond** the primary, which is how Xata
  reports it: a healthy single-instance branch has `0`. Repobox asserts this
  value against the branch Xata describes rather than requesting it, so
  declaring `1` for an ordinary branch fails verification with
  `xata_branch_configuration_mismatch`. The same rule governs the workspace
  manifest's `state.<name>.branch.replicas`, which has no default and must be
  declared.
- The v1 schema accepts Xata configuration ahead of runtime client selection.
  Until the provider factory is available, provider operations fail closed with
  `provider_operation_unsupported`; they never fall through to PlanetScale.
- `env.pooled` and `env.direct` are unique, valid process environment names.

An Xata remote block with all defaults applied looks like:

```yaml
remote:
  provider: xata
  organization: repobox-sandbox
  project: prj_example
```

Repobox applies `remote.cluster_size` when it creates a database or environment
branch. Changing the field does not resize an existing PlanetScale database.
Resize an existing target with PlanetScale first, wait for that operation to
finish, and then resume the Repobox job.

## Workspace manifest

`repobox.workspace.yml` is a separate strict, `deny_unknown_fields` workspace
manifest. Repobox discovers it by walking upward from the working directory,
just as it discovers `.repobox.yml`. The project configuration is unchanged:
there is no migration from `.repobox.yml`.

A complete workspace for a two-repository stack (an `api` backend with a queue
worker, and a `web` frontend) looks like this. Secret values are never part of
the manifest:

```yaml
version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e680
  name: example
members:
  - { name: backend, repo: example/api, path: ., git: { base_branch: main } }
  - { name: frontend, repo: example/web, path: ../web, git: { base_branch: main } }
data:
  base_environment: preprod
bindings:
  api:
    member: backend
    role: http
    shared: { url: https://api.staging.example.com, health: /health }
    local: { exec: [uv, run, uvicorn, "app.main:app", --port, "8000"], url: http://127.0.0.1:8000, health: /health }
    publishes: { API_URL: "{url}" }
  worker:
    member: backend
    role: queue_consumer
    local: { exec: [uv, run, example-worker] }
  web:
    member: frontend
    role: http
    shared: { url: https://app.staging.example.com, health: /api/health }
    local: { exec: [bun, run, dev, --port, "3000"], url: http://127.0.0.1:3000, health: /api/health }
    consumes: [api]
    publishes: { APP_BASE_URL: "{url}" }
    env:
      NEXT_PUBLIC_AUTH_REDIRECT_URI: { value: "{url}/auth/callback", build_arg: true }
      NEXT_PUBLIC_FEATURE_FLAG: { build_arg: true }
      NEXT_SERVER_ACTIONS_ENCRYPTION_KEY: { generated: { stable_per_environment: true, bytes: 32 }, build_arg: true }
      NODE_ENV: { value: development }
state:
  postgres:
    default_mode: shared
    shared: { provider: xata, database: example, branch: preprod, role: readonly }
    branch: { provider: xata, organization: example-org, project: prj_example, base_branch: preprod, region: us-west-2, instance_type: xata.small, postgres_version: "18", replicas: 0, runtime_role: pepper_app }
    local: { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled, ALEMBIC_DATABASE_URL: { direct: true, refuse_when_shared: true } }
    preflight: [python, scripts/db_preflight.py, --mode, quick]
  redis:
    default_mode: local
    local: { image: "redis:8-alpine", host_port: 16379, container_port: 6379, command: [redis-server, --maxmemory-policy, allkeys-lru] }
    env: { REDIS_URL: url }
    namespace_env: REDIS_KEY_PREFIX
  blob:
    default_mode: "off"
    "off": { tier_override: { storage: platform } }
    shared: {}
    local: { image: "cgr.dev/chainguard/minio:latest", host_port: 16900, container_port: 9000, command: [server, /data] }
    env: { S3_ENDPOINT_URL: endpoint }
    namespace_env: S3_KEY_PREFIX
  temporal:
    default_mode: shared
    local: { image: "temporalio/temporal:latest", host_port: 17233, container_port: 7233, command: [server, start-dev, --ip, 0.0.0.0, --namespace, default] }
    env: { TEMPORAL_HOST: hostport, TEMPORAL_API_KEY: clear_when_local }
    namespace_env: TEMPORAL_NAMESPACE
  nats:
    default_mode: "off"
    local: { image: "nats:2.12-alpine", host_port: 16222, container_port: 4222, command: [--jetstream] }
    env: { NATS_URL: url }
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable: [SESSION_COOKIE_PASSWORD, NEXT_SERVER_ACTIONS_ENCRYPTION_KEY]
  overrides: { NOTIFICATIONS_PROVIDER: console, TRACING_ENVIRONMENT: "{namespace}" }
```

`data.base_environment`, `shared.branch`, and `branch.base_branch` name the
shared source environment; `preprod` is Repobox's default Xata base branch
name, so use whatever your shared environment is actually called. The
`branch.runtime_role` value must currently be exactly `pepper_app`: Repobox
refuses any other role name for a Xata sandbox branch.

`workspace` supplies the stable UUID and human name. `members` identify each
repository and base branch. `data.base_environment` is the attach-not-branch
source environment: it describes the shared source, never the derived sandbox
target.

`bindings` describe code services. A binding has a `role`, can select shared,
local, hosted, image, or off execution, and uses `publishes`/`consumes` to wire
endpoints. `env` supports literal `value` or deterministic `generated` values;
`build_arg: true` marks values that must be present during a build.

An optional `stamp_runner:` block names which workspace member and locked uv
package run branch identity stamps. Both fields are required when the block is
present. `member` must match a `members[]` name; `package` is the argv-safe uv
`--package` value and must be a locked editable package at that member's
confined root. Workspaces that never stamp omit the block.

```yaml
stamp_runner:
  member: backend
  package: example-api
```

An optional `image:` block lets a code binding that would otherwise be `shared`
run locally from the shared environment's published artifact:

```yaml
image:
  registry: ghcr.io
  repository: example/web
  tag: staging
  digest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
```

`digest` wins over `tag`. When only `tag` is set, `stack up` resolves it to a
digest once via `docker buildx imagetools inspect --format '{{.Manifest.Digest}}'`
and records `image_digest` on the plan and status. A block with neither tag
nor digest is refused as `image_reference_incomplete`. Image mode is illegal
for stateful bindings (`image_mode_illegal_for_state`).

Vars marked `build_arg: true` are compiled into the image. Repobox inspects
the image *config* with
`docker buildx imagetools inspect --format '{{json .Image}}'` — never the
`--raw` OCI manifest — and compares the resolved value, including generated
secrets, against `Config.Env` and `org.repobox.build_arg.*` labels. A
`build_arg: true` entry with no baked config value and no explicit manifest
expectation is refused. A differing baked value is refused with
`image_build_arg_mismatch` (exit 2) naming the variable. Both values are
redacted. This is not a warning: restarting the container cannot change a
build-time constant. Image mode starts the digest-pinned service through
Compose (`image: registry/repository@digest`, no `build` key), and a foreground
`stack up` stops that same project when the run ends.

A detached image binding owns a container that no supervisor represents, and
the stack state is its only record. `stack down` stops it; a second `stack up`
refuses rather than dropping that state, and refuses again if the manifest no
longer describes a recorded image binding, since neither case can be recovered
once the state is gone.

The comparison runs twice. The first pass sees the manifest alone, before
secrets are materialized and before `{binding.url}` templates are expanded, so
it only refuses what it can already prove — a build arg the image does not bake
at all. The second pass runs against the resolved child environment, where
every declared `build_arg` must produce a value: one that resolves to nothing
in this environment cannot be proven equal to the baked value and is refused
rather than started unverified.

`state` describes dependencies. `default_mode` selects its manifest fallback;
the per-mode blocks define shared, branch, local, or off behavior. `env` maps
connection values, `namespace_env` carries an isolated namespace, and
`preflight` runs the declared check before branch credentials are handed off.
`secrets` chooses the source and member `paths`, lists `generated_stable` values,
and supplies non-secret `overrides`.

### Stack resolution

Stack mode precedence is `flag > environment > guard > manifest`. Explicit
repeatable stack flags win over `REPOBOX_LOCAL`, `REPOBOX_BRANCH`, and
`REPOBOX_IMAGE`; a guard can force a safe result and is reported as
`mode_source: guard`, rather than silently changing the requested mode.

### Generated workspace artifacts

Use `repobox config schema --workspace --json` to fetch the versioned workspace
schema. Repobox obtains each environment directory from
`RepoboxPaths::workspace_state(workspace_id, environment)`; consumers must not
reconstruct it from manifest strings. On Linux, runtime artifacts live below
`$XDG_STATE_HOME/repobox/workspaces/<workspace-uuid>/<sanitized-environment>-<32hex-discriminator>/`
(normally `~/.local/state/repobox/workspaces/...` when `XDG_STATE_HOME` is
unset). The directory contains `generated-config/neura.config.yaml`, durable
`stack/state.json` with its adjacent persistent lock files, and the Phase-3
`compose.generated.yml`. The discriminator prevents lossy environment slugs
from colliding. Generated runtime artifacts are never written inside a repository.

## Bootstrap modes

- `attach` — require an existing PlanetScale database; create only the environment branch and role.
- `empty` — create the database if missing, then restore environments from its base-branch backup.
- `import` — create the database if missing, inspect the local Compose Postgres service, replay supported extensions, and stream a logical dump into the base branch once.

Import also requires:

```yaml
data:
  allow_copy: true
```

Repobox never creates a local dump file. It streams one `pg_dump` process into
one `psql` process, does not mask or anonymize data, and keeps the source service
running if it was already running.

The source Compose service image must provide `sh`, `kill`, `pg_dump`, and
`pg_isready`. When Repobox starts a stopped source, it polls `pg_isready` with a
bounded, cancellation-aware timeout before inspecting extensions or launching
the dump. The shell then holds a control channel around `pg_dump`; closing that
channel on failure or cancellation terminates the container-side dump instead
of leaving it attached to the Docker daemon.

PlanetScale URLs use the libpq 16 `sslrootcert=system` profile. Repobox selects a
local `psql` only when its parsed major version is 16 or newer; an older,
unparseable, or missing client uses the labelled, auto-removed PostgreSQL 18
Docker fallback instead.

Import diagnostics retain the last 64 KiB of each process's stderr, drain both
streams concurrently, and redact the target password. A failed restore reports
the `psql` diagnostic even when the corresponding stream write ends with
`BrokenPipe`. Inspect and resume a failed job with:

```sh
repobox job view latest --json
repobox job resume EXACT_UUID --yes --json --no-input
```

`auto-smallest` can be too small for a logical restore containing wide JSON or
JSONB values. A target out-of-memory restart commonly appears to `psql` as an
unexpected EOF, invalid socket, or lost connection. Confirm the restart in
PlanetScale, resize the existing database, pin the larger SKU in
`remote.cluster_size`, wait for the resize to complete, and resume the exact
job. Do not loop retries at the same size; if the next controlled size also
restarts, stop and inspect the widest rows or contact the provider.

On SIGINT or SIGTERM, Repobox requests cooperative cancellation and gives the
active operation 30 seconds to finish its bounded cleanup. It terminates and
awaits managed dump/restore process groups, removes the temporary database role,
and stops a source Compose service only when Repobox started that service.
Successful cleanup returns `operation_interrupted` at the latest durable
checkpoint. `operation_interrupted_cleanup_incomplete` or
`operation_cleanup_failed` names resources that may remain and must be inspected
before resume.

Native runtimes receive a graceful interrupt and ten seconds to clean up their
own children. For an isolated JSON or non-interactive runtime, Repobox then
force-kills the managed process group. For a foreground interactive runtime,
the terminal delivers SIGINT to the shared foreground group; on timeout Repobox
can kill only the configured child without also killing itself. Either forced
path returns `native_runtime_cleanup_incomplete`, because descendants outside the
managed boundary cannot be proven absent. A clean `repobox run` interrupt emits
`runtime_stopped` in JSON mode and exits zero only after runtime cleanup completes.

The configured native command owns any child that deliberately creates a new
session or daemonizes. It must trap the graceful interrupt, stop those detached
children, and wait for them before exiting. Repobox can prove cleanup only for
the managed process group; arbitrary daemon ownership requires an operating-system
supervisor such as a cgroup or job object and is outside v0.1.

Host power loss, process `SIGKILL`, or an unavailable Docker daemon can still
interrupt outer cleanup. Resume the exact durable job after recovery and inspect
the named provider resources before removing anything manually.

Extensions that require a PlanetScale dashboard/restart action stop the job
with a specific error so the user can enable them and resume.

## Agent guides

`agents.claude` and `agents.codex` default to true. Init and config updates maintain a marker-delimited block in `CLAUDE.md` and `AGENTS.md`. Existing content outside the block is preserved, and rerunning the update is idempotent.

## Resolution and updates

Configuration resolution is:

```text
command flag > environment variable > .repobox.yml > user config > built-in default
```

Apply an RFC 7396 JSON Merge Patch atomically:

```sh
repobox config update \
  --patch '{"data":{"allow_copy":true}}' \
  --dry-run --json
```

After review, repeat without `--dry-run`. Use version control to restore a prior project configuration; Repobox does not retain an inverse patch.

For structured input, precedence is `--patch` > piped stdin > an interactive one-line prompt. `--no-input` disables only the prompt; an intentional pipe is still accepted.
