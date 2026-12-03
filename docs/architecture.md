# Repobox architecture

Repobox v0.1 is a local control plane. Application processes stay on the developer's machine; durable PostgreSQL data lives in PlanetScale. There is no daemon and no hosted Repobox service.

## Workspace

| Crate | Responsibility |
|---|---|
| `repobox` | CLI grammar, orchestration, credential resolution, managed agent guides, TUI, and user output. |
| `repobox-core` | Strict config, deterministic identity, provider/runtime traits, structured envelopes/errors, atomic state, durable jobs, paths, and redaction. |
| `repobox-process` | Reusable process-group supervision, cooperative cancellation, graceful interruption, reaping, and cleanup diagnostics; depends inward on `repobox-core`. |
| `repobox-provider-planetscale` | Direct PlanetScale HTTPS adapter with OAuth device authorization, Bearer or service-token API auth, revocation, retries, pagination, and typed database/backup/branch/role operations. |
| `repobox-provider-xata` | Xata HTTPS control-plane adapter for copy-on-write branch lifecycle operations and direct PostgreSQL connection URLs. |
| `repobox-runtime-hosted` | Provider-neutral half of the hosted sandbox runtimes: the checkout lock, the 0600 launch record, the TTL reap's proof policy, host-side readiness classification, the secret allowlist and bundle, the host-tree ignore list, the shared redactor, the sidecar transport, and the `python/` modules every provider's sidecar imports. |
| `repobox-runtime-modal` | Modal hosted runtime: image bake, sandbox lifecycle, tunnels, and the Modal sidecar. Consumes the provider-neutral half from `repobox-runtime-hosted`. |
| `repobox-runtime-daytona` | Daytona hosted runtime — the default hosted runtime (ADR 0002): create-or-resume from a snapshot, sandbox lifecycle and state classification, quota preflight, worktree sync, preview URLs, the noVNC desktop, and the Daytona sidecar. |
| `repobox-runtime-compose` | Canonical Compose detection, PostgreSQL classification, transient project transformation, runtime control, status, and logs. |
| `repobox-runtime-native` | Native argv runtime adapter using core runtime contracts and `repobox-process` supervision, process-group control, graceful interruption, and log streaming. |

Dependency direction is inward: `repobox-process` and adapters depend on `repobox-core`; core has no dependency on process supervision, a concrete provider, runtime, TUI, or CLI.

## Database providers

`DatabaseProvider` remains a public, externally implementable trait. Its branch-oriented core is
required, while provider-specific control-plane operations have stable defaults so an adapter does
not need to emulate PlanetScale concepts that its service does not expose.

| Method | PlanetScale | Branch-capable provider baseline |
|---|---:|---:|
| `validate_auth` | Supported | Required |
| `list_databases` | Supported | Required |
| `list_branches`, `get_branch` | Supported | Required |
| `create_branch`, `rename_branch`, `delete_branch` | Supported | Required |
| `connection_urls` | Explicit override | Default URL construction |
| `list_organizations` | Supported | Optional |
| `list_cluster_sizes` | Supported | Optional |
| `create_database`, `delete_database` | Supported | Optional |
| `list_backups`, `create_backup` | Supported | Optional |
| `list_roles`, `create_role`, `delete_role` | Supported | Optional |

An optional operation that is not overridden fails with the stable
`provider_operation_unsupported` code, Usage exit 2, and an actionable suggestion. It never returns
an empty result that could be mistaken for provider state.

## Environment identity

The local environment name resolves from `--environment`, `REPOBOX_ENV`, then the current Git branch. Provider branch names derive from:

```text
project UUID + normalized environment slug + collision-resistant hash
```

This identity is stable across repository moves and clones that retain `.repobox.yml`. It is bounded for provider naming rules and avoids collisions between slugs such as `feature/a` and `feature-a`.

Sandbox namespaces (`namespace_prefix`) reuse this identical digest and the same `rbx-` prefix as provider branch names (D2, P0-3 ADR) rather than minting a separate one — a keyspace prefix, an S3 prefix, and a data branch name are provably the same identity for the same `(project_id, environment)` pair.

## Create flow

```mermaid
sequenceDiagram
    participant Caller
    participant CLI
    participant Jobs as Job ledger
    participant PS as PlanetScale
    participant Secrets as Credential store
    participant State as Project state
    Caller->>CLI: repobox env create NAME
    CLI->>Jobs: append running job
    loop every configured database
        CLI->>PS: ensure database and latest backup
        CLI->>PS: restore deterministic branch
        CLI->>PS: create deterministic role
        PS-->>CLI: one-time password and hosts
        CLI->>Secrets: store pooled/direct URLs
        CLI->>State: atomically persist binding
        CLI->>Jobs: append step snapshot
    end
    CLI-->>Caller: ready or degraded + exact job ID
```

Successful services are retained when another database fails. The environment becomes `degraded`, and rerunning create or `job resume UUID` skips already-complete provider work where possible.

## Pull flow

Each database refresh checkpoints these forward-only phases:

```text
planned -> staged -> credentialed -> old_deleted -> swapped -> complete
```

A staging branch is restored and validated before the canonical environment branch is deleted. Once `old_deleted` is reached, recovery proceeds forward; Repobox does not claim that the old data can be restored. Compose services are stopped before the operation and restarted only after every configured target completes.

## Compose boundary

Repobox asks Docker Compose to resolve the repository's files, profiles, interpolation, and merge behavior first. It then modifies the resolved model in memory:

1. remove configured remote PostgreSQL services;
2. remove dependencies on those services;
3. inject configured pooled/direct URLs into remaining services;
4. serialize the transient model and pass it as `docker compose -f -` stdin for every lifecycle
   verb: up, stop, restart, status, and logs.

The transient model is never written to disk. Source Compose and env files stay untouched.
Credentials do not appear in a temporary file or command-line argument.
Only `depends_on` references are rewritten. A surviving service that reaches a removed service
through `links`, `network_mode: "service:x"`, or `volumes_from` is a hard error.

### Ownership-bounded Compose cleanup

Compose `stop` remains reversible process control. Destructive cleanup is a separate,
process-owned extension authorized only by one durable stack invocation UUID, runtime instance,
driver, exact Compose project, and a schema-version-1 authority prepared from the transient
resolved project before start. The authority contains only a normalized declared-external
volume/network set and the hash of a secret-free ownership projection. Mutable Compose input may
diagnose drift after start, but it cannot add or remove an exclusion.

Cleanup-aware start rejects anonymous volumes, injects the complete reserved ownership-label
tuple into surviving services and non-external named resources in memory, and never uses
`--remove-orphans`. After the lifecycle owner has durably synced identity and authority, start
inspects every pre-existing same-project container, volume, network, and attached Docker resource.
Only exact declared externals or a complete current ownership tuple may proceed; foreign,
unlabelled, mismatched, duplicate, or uninspectable resources survive and block all mutation.

Destructive cleanup repeats that inspect-before-mutate gate, snapshots immutable IDs, and invokes
only `docker container rm --force <id>` followed by `docker network rm <id>`. It never calls
project-scoped Compose down and never deletes by name or prefix. External and foreign resources
are preserved. Named non-external volumes are also preserved and reported as remaining because
Docker has no immutable-ID compare-and-delete authority for volumes. Success, failure,
cancellation, and lost responses are followed by reinspection; partial state remains typed,
recoverable, and safe to retry with the same durable identity. Native cleanup stays bounded
stop-and-reap only and does not gain Docker deletion behavior.

## Secret boundary

Provider credentials resolve in this order:

1. `PLANETSCALE_SERVICE_TOKEN_ID` and `PLANETSCALE_SERVICE_TOKEN` together;
2. a browser OAuth access token or service token in the persistent OS credential service;
3. an explicit permission-restricted file fallback under the user config directory.

Interactive login uses PlanetScale's OAuth device flow and sends the resulting access token as a Bearer credential. Existing stored v0.1 service-token records remain readable and are replaced with the tagged credential format on the next login, while unattended callers retain environment-first service-token authentication. Database URLs use the same credential layer under project/environment/service-specific keys. Config, state, jobs, agent guides, dry-run plans, and normal logs contain identifiers but not passwords.

## TUI kernel

The terminal kernel follows a Grok-inspired event pipeline:

```mermaid
flowchart LR
    Input[blocking input thread] --> Events[event channel]
    Logs[async log readers] --> Events
    Events --> Reducer[state reducer]
    Reducer --> Presenter[dirty/coalescing presenter]
    Presenter --> Writer[dedicated 64 KiB buffered writer]
    Writer --> Ack[frame acknowledgement]
    Ack --> Presenter
```

The presenter allows at most one frame in flight and caps repaint frequency at roughly 60 Hz. Input remains prioritized, log events are batched, and the reducer bounds retained lines. Raw mode, alternate screen, synchronized updates, cursor visibility, and terminal restoration are owned by RAII guards.

## Hosted compute seam

Modal hosted stacks (`repobox stack up --hosted modal`) are specified by
[ADR 0001](decisions/0001-runtime-modal.md): one sandbox per stack, reserved
`--hosted modal` selector, XDG records, host-side 000/502-not-ready. That ADR
is the binding decision for crate `repobox-runtime-modal`; this section remains
the trait-level seam.

**Daytona is the default hosted runtime** ([ADR 0002](decisions/0002-runtime-daytona.md)),
selected by `repobox stack up --runtime daytona`, and **Modal is retained** behind
`--runtime modal` with `--hosted modal` kept as a deprecated alias. A Daytona sandbox is
long-lived per worktree and private by default; operational procedures are in
[docs/runbooks/](runbooks/).

A hosted stack stages up to three host worktrees, and the sandbox layout mirrors them one
for one. The checkout `stack up` runs from lands at `/workspace/platform`. The frontend
worktree (`--frontend-root`, else `NEURA_MODAL_FRONTEND_ROOT`, else the manifest's `frontend`
member, else a `neura-frontend` sibling of the checkout) lands at `/workspace/neura-frontend`.
An optional harness worktree (`--harness-root`) lands at `/workspace/neura-harness`. These
sandbox paths and the sibling fallback are fixed by the current hosted runtimes. Each is a real
git clone, restored in-sandbox from a bundle of the local worktree, so the host's roots and the
sandbox's trees stay the same things.

Core's object-safe `RuntimeDriver` is the extension point for later E2B, Modal, or similar
execution. Every driver exposes a stable instance identity, and orchestration may address runtime
adapters as `Box<dyn RuntimeDriver>` without importing their concrete types. The core boundary stays
process-agnostic: its status wire type carries instance identity only as an additive optional field.
Because `repobox-core` is still pre-1.0, adding that public field is an intentional Rust
struct-literal source change; schema-version-1 readers remain compatible because absent instances
deserialize as `None` and `None` is omitted when serialized.

Live log processes belong to `repobox-process`. Its object-safe `RuntimeLogDriver` extension returns
a `RuntimeLogStream` that owns the supervised child plus rendering and diagnostic metadata, so log
consumers may use `Box<dyn RuntimeLogDriver>` without knowing whether an adapter is Compose, native,
or hosted. Compose keeps its workload lifecycle separate and spawns at most one active follower for
an identical `(service, follow, tail)` request; the reservation is released when that stream is
reaped or dropped. A hosted adapter will still need code synchronization, process lifecycle, logs,
status, secret injection, and terminal passthrough, but should not change environment identity,
provider jobs, configuration discovery, or JSON contracts.

## Durable files

Platform directories are discovered with XDG-compatible APIs:

```text
config/repobox/config.yml              user preferences
config/repobox/credentials.json        explicit file fallback only
state/repobox/projects/<uuid>/state.json
state/repobox/projects/<uuid>/jobs.jsonl
state/repobox/workspaces/<uuid>/<environment>/compose.generated.yml
cache/repobox/update-check.json
```

State writes use a same-directory temporary file, sync, and rename. Jobs are append-only snapshots; readers select the highest/latest snapshot for each UUID.
The generated Compose file contains service topology and environment/build-argument names only,
never their values. Its command arrays preserve argv order; only set-like service metadata is
sorted for deterministic output.
