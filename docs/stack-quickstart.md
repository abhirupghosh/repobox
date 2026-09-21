# Sandboxed stacks quickstart

How to obtain a `repobox` binary that has the `stack` subcommand, and how to drive a workspace with
it from a cold start. This is repobox's own usage guide for the sandboxed-stacks surface — the
missing first step in front of [the design doc](features/sandboxed-stacks.md), which describes the
model but assumes you already have a binary that can run it.

If you are writing the doc a *consuming* repo ships, this is not that document. The contract that
one satisfies is the [adoption standard](adoption-standard.md); this page carries no conforms-to
stamp and is deliberately not one of its eight-section artifacts.

**Verification.** Every command block below was executed on 2026-08-27, on Linux, against a
`--release` source build of `d5cad805b8e5e57f742d300f6177e34540e105ca` (`d5cad80`, `main`) — except
the one block that deliberately runs the stale `repobox` already on `PATH`, which is the point of
that block, and the install block in "Get a binary that has `stack`", which was executed on
2026-09-21 against the published `v0.4.0` tag (`9e641ae09ba6209c353574c1215304127d0644fe`) as its
own note states. Anything not executed carries an explicit `UNTESTED` line directly above it, and
there is no third state. JSON on this page is re-indented and line-wrapped for reading; keys and values
are as emitted, elisions are marked `…`, and no value is altered. Source citations are `path:line`
against that same ref; they are relative on purpose, because this file lives in the repobox repo.
**Do not copy that citation style into another repo** — there, a claim needs the pinned permalink
form the adoption standard requires.

---

## Two surfaces, one binary

`repobox` ships two independent surfaces. Almost every "why did it say that?" moment in a first hour
comes from being on the other one.

| | Environments (v0.1) | Sandboxed stacks |
|---|---|---|
| Manifest | `.repobox.yml` | `repobox.workspace.yml` |
| Scope | one repository | a multi-repo workspace |
| Commands | `init`, `run`, `stop`, `pull`, `status`, `logs`, `env`, `service`, `job` | `stack up`, `down`, `status`, `url`, `exec`, `logs`, `restart`, `list`, plus `stack list --remote` and `stack prune` |
| Data control plane | PlanetScale | Xata (preprod and ephemeral sandbox branches) |
| Unit of isolation | the Git branch's data environment | workspace + environment → a namespace |
| Bridge between them | none — `repobox.workspace.yml` is a separate strict document with **no migration** from `.repobox.yml` ([configuration.md](configuration.md#workspace-manifest)) | |

They are not layered. A `.repobox.yml` does not configure `stack`, and a `repobox.workspace.yml`
does not configure `run`.

The `Commands` row lists only the verbs that belong to a surface. `repobox --help` shows eighteen
top-level subcommands; the eight not in either column — `auth`, `config`, `doctor`, `update`,
`telemetry`, `completion`, `agent-context`, `help` — are surface-neutral and work either way.

The one place the split leaks into error messages is registry resolution. `stack list --remote` and
`stack prune` operate on a *remote registry* and fall back to `.repobox.yml`
(`crates/repobox/src/app.rs:154-160`), so in a tree with neither file they report the v0.1 surface's
`config_not_found` — not `workspace_manifest_not_found`. Both are observed below.

---

## Get a binary that has `stack`

The tagged path is the GitHub Release. `stack` first shipped in v0.2.0; for which tag is current,
see the [Releases page](https://github.com/abhirupghosh/repobox/releases),
[CHANGELOG.md](../CHANGELOG.md) and the [README Install section](../README.md#install). The block
below stays pinned to the tag it was executed against, which is not necessarily the newest one.

Verified 2026-09-21 against the published `v0.4.0` tag (`9e641ae09ba6209c353574c1215304127d0644fe`),
Linux x86_64: from a fresh checkout of the tag, the block below installed a binary that printed
`repobox 0.4.0 (9e641ae09ba6)`. This block is verified against the tag it names, not against the
`d5cad80` build the rest of this page was measured on.

```sh
# POSIX sh; no jq. From a clone. Private repo: export GH_TOKEN or GITHUB_TOKEN first (never printed).
./scripts/install.sh v0.4.0
```

Default bindir is `~/.local/bin`. Confirm the SHA before trusting PATH:

```sh
repobox --version
repobox --json --version
```

The binary the block above installs prints `repobox 0.4.0 (<12-char git sha>)`, and JSON
`data.version` is the same string; a binary from a later tag prints that tag's version in the same
shape. A stale 0.1.0 on PATH still answers `unrecognized subcommand 'stack'` and still prints
`repobox 0.1.0` with no SHA — **`--version` now tells them apart.**

```sh
repobox stack --help
```

```
error: unrecognized subcommand 'stack'

  tip: a similar subcommand exists: 'status'

Usage: repobox [OPTIONS] [COMMAND]
```

Exit 2 — observed from a stale PATH 0.1.0. Do not `cargo install --path` over that binary unless
you intend to replace it; `--version` will then show the new SHA.

### Source-build recipe

Rust 1.97.1, pinned by `rust-toolchain.toml`. The command blocks below this section were executed
on 2026-08-27 against this exact ref.

```sh
git clone https://github.com/abhirupghosh/repobox.git
cd repobox
git checkout d5cad805b8e5e57f742d300f6177e34540e105ca
CARGO_TARGET_DIR=/tmp/repobox-d5cad80 cargo build --release --locked --package repobox
```

The binary lands at `$CARGO_TARGET_DIR/release/repobox`. Building that ref with every release
dependency compiled from scratch took **3m38s** on an idle 2026-era Linux box; the debug profile is
faster to produce and behaves identically (both were exercised for this page, and their
`agent-context --json` payloads were byte-identical). `CARGO_TARGET_DIR` keeps the build out of the
checkout's `target/`, which matters if you are building a pinned ref inside a worktree you also
develop in.

Give it a name and use it everywhere below:

```sh
export REPOBOX=/tmp/repobox-d5cad80/release/repobox
export REPOBOX_NO_UPDATE_CHECK=1
"$REPOBOX" --version
```

```
repobox 0.1.0
```

Exit 0. That d5cad80 source build predates the compile-time SHA embed, so it still prints the
bare package version. A release artifact from v0.3.0 onwards prints `<version> (<sha>)` instead —
the SHA is embedded at compile time from the build's own Git metadata, so a build with none
reachable (a crates.io install, an unpacked tarball) falls back to the bare version whatever its
version number, and no SHA is not by itself evidence of a stale binary.
`REPOBOX_NO_UPDATE_CHECK=1` suppresses the release check.

### Pinning the ref

`--version` now carries the compile-time SHA. Pinning remains the interface for command evidence.

- **Pin a 40-character commit, never a branch.** `main` moves; a build from `main` on Tuesday is
  not the tool you documented on Monday. A tag is a convenient install selector; `.repobox-pin`
  is still the SHA.
- **A consuming repo commits that SHA** as `.repobox-pin`, names who bumps it, and re-runs its
  command evidence in the bump PR — see the adoption standard,
  [§1](adoption-standard.md#1--what-repobox-can-do-for-this-repo-today) and
  [§7](adoption-standard.md#7--ownership-and-freshness).
- **A pin bump is a documentation change.** Exit codes and error codes are stable across the 0–6
  range, but suggestion strings, plan field names, and which verbs are implemented are not
  contract-frozen; re-run the block, do not assume.

---

## Agent entry: ask the binary

An agent's first call is discovery, never `--help` scraping. It is also the only stack-adjacent
command that **succeeds** with or without a manifest — the payload differs, the exit code does not —
which makes it safe to call before you know where you are.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" agent-context --json --no-input --repo /abs/path/to/workspace
```

Exit 0. One JSON envelope on stdout — `{"schema_version":1,"command":"agent-context","data":{…}}` —
about 52 KB for the workspace below, in under 0.02 s. `data` carries `commands` (the full argument
manifest), `contract`, `recommended_sequence`, `database_connection`, `environment_variables` (each
tagged `secret: true|false`), `schemas`, and `workspace`. Those are the seven you will reach for;
the envelope carries **thirteen** in all, the other six being `mutations`, `output_schema_refs`,
`project`, `runtime_guidance`, `schema_version`, and `tool` (observed). Read the payload rather than
assuming a list in prose is closed.

**`data.workspace` is the branch point.** It is `null` when no `repobox.workspace.yml` exists at or
above `--repo` (observed), and otherwise the resolved workspace:

```sh
"$REPOBOX" agent-context --json --no-input --repo /abs/path/to/workspace | jq '.data.workspace'
```

```json
{
  "base_environment": "preprod",
  "bindings": [
    { "default_mode": "shared", "kind": "code", "legal_modes": ["shared", "local", "hosted", "image", "off"],
      "member": "app", "name": "api", "namespace_env": null, "publishes": ["APP_API_URL"], "role": "http" },
    { "default_mode": "shared", "kind": "state", "legal_modes": ["shared", "branch", "local", "off"],
      "member": null, "name": "postgres", "namespace_env": null, "publishes": [], "role": null },
    { "default_mode": "local", "kind": "state", "legal_modes": ["shared", "branch", "local", "off"],
      "member": null, "name": "redis", "namespace_env": "REDIS_KEY_PREFIX", "publishes": [], "role": null }
  ],
  "environment": "sandbox-demo",
  "guards": [
    { "code": "shared_temporal_refused", "rule": "a local queue consumer forces temporal to local" },
    { "code": "migration_against_shared_data_refused", "rule": "migrations are refused while postgres is shared" },
    { "code": "redis_never_shared", "rule": "redis cannot be shared until the shared service requires authentication" },
    { "code": "nats_required_for_outbox", "rule": "a local outbox forces nats to local" },
    { "code": "shared_frontend_is_shared", "rule": "a shared frontend is never repointed to a local api" }
  ],
  "id": "3a1f5f0e-6d2c-4b47-9a3e-8f1c0d7b2e64",
  "legal_branch": ["postgres", "redis"],
  "legal_hosted": ["api"],
  "legal_image": ["api"],
  "legal_local": ["api", "postgres", "redis"],
  "legal_off": ["api", "postgres", "redis"],
  "legal_shared": ["api", "postgres", "redis"],
  "manifest_path": "/abs/path/to/workspace/repobox.workspace.yml",
  "members": [{ "base_branch": "main", "name": "app", "path": ".", "repo": "acme/app" }],
  "mode_precedence": ["flag", "env", "guard", "manifest"],
  "name": "demo"
}
```

Three things to read out of that payload before running anything:

- **`environment`** is what the run will be scoped to. It comes from `--environment`, else
  `REPOBOX_ENV`, else the current Git branch — here the checkout is on `sandbox-demo`.
- **`mode_precedence`** is `flag → env → guard → manifest`. A guard outranks the manifest but not an
  explicit flag plus `--yes`.
- **`legal_modes` is per binding *kind*, not per declared block.** `redis` lists `shared` as legal
  even though this manifest declares no `shared` block for it. What refuses `--shared redis` is the
  `redis_never_shared` guard, not mode legality — see the refusals table.

**Anchor with `--repo <absolute path>`.** Manifest discovery walks *upward* only
(`crates/repobox-core/src/workspace.rs:974-983`), so a sibling member repo never finds a manifest
that lives in another member's tree.

---

## A workspace to run against

Every command in the quickstart was executed against this manifest, in a fresh Git repository whose
current branch is `sandbox-demo`. It is a minimal but complete document: one member, one code
binding, two state services, and a `branch:` descriptor.

```yaml
version: 1
workspace:
  id: 3a1f5f0e-6d2c-4b47-9a3e-8f1c0d7b2e64
  name: demo
members:
  - { name: app, repo: acme/app, path: ., git: { base_branch: main } }
data:
  base_environment: preprod
bindings:
  api:
    member: app
    role: http
    shared: { url: https://api.preprod.example.com, health: /health }
    local: { exec: [python3, -m, http.server, "8000"], url: http://127.0.0.1:8000, health: /health }
    consumes: [postgres, redis]
    publishes: { APP_API_URL: "{url}" }
state:
  postgres:
    default_mode: shared
    shared: { provider: xata, database: demo, branch: preprod, role: readonly }
    branch: { provider: xata, organization: acme, project: prj_example, base_branch: preprod, region: us-west-2, instance_type: xata.small, postgres_version: "18", replicas: 0, runtime_role: pepper_app }
    local: { image: "postgres:18-alpine", host_port: 15432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled }
  redis:
    default_mode: local
    local: { image: "redis:8-alpine", host_port: 16379, container_port: 6379, command: [redis-server] }
    env: { REDIS_URL: url }
    namespace_env: REDIS_KEY_PREFIX
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
```

This block is loaded by `crates/repobox/tests/documented_examples.rs` and parsed with the same
`WorkspaceConfig` the binary uses, so it cannot rot into an example that no longer copies. For the
full field reference — `image:` blocks, `env` generation, backend secret descriptors — read
[configuration.md](configuration.md#workspace-manifest); the shipped Neura-shaped manifest lives
there too.

What bites first-time authors:

- **Every struct is `deny_unknown_fields`.** A typo is a hard parse error, not an ignored key.
- **All seven top-level keys are required**: `version`, `workspace`, `members`, `data`, `bindings`,
  `state`, `secrets`. There are no defaults for the block itself.
- **`data.base_environment` names the *source*.** It is what a sandbox is derived from, never the
  sandbox's own name.
- **The `branch:` descriptor is narrow and total.** All nine fields are required, `provider` must be
  exactly `xata`, and `runtime_role` must be exactly `pepper_app`
  (`crates/repobox-core/src/workspace.rs:312`) — a Neura-specific pin in the validator today, not
  a value you get to choose. `postgres_version` is a **string** field
  (`crates/repobox-core/src/workspace.rs:279`) — quote it, as the schema and every shipped example
  do; a bare `18` happens to load today because the YAML reader coerces the scalar (observed), but
  that is the deserializer being lenient, not the type being numeric. `replicas` counts read
  replicas *beyond* the primary, so a healthy single-instance branch is `0`
  (`crates/repobox-core/src/workspace.rs:317-324`).
- **Quote `off`.** If any non-Rust tool also reads this manifest, a bare `off` is boolean `false`
  under YAML 1.1 and the string `"off"` under YAML 1.2 — the two readers diverge on the same file.
- **No secret values, ever.** The manifest carries hosts, ports, paths, images, commands, and
  variable *names*.

---

## The quickstart

### 1. Ask what exists before assuming it does not

```sh
"$REPOBOX" stack status --json --no-input --repo /abs/path/to/workspace
```

```json
{"schema_version":1,"error":{"kind":"not_found","code":"stack_not_running","message":"no durable stack state exists at <HOME>/.local/state/repobox/workspaces/3a1f5f0e-6d2c-4b47-9a3e-8f1c0d7b2e64/sandbox-demo-cdf08896…/stack/state.json","suggestion":"Run `repobox stack up` for this workspace and environment, then retry the command."}}
```

Exit 3, envelope on **stderr**. This is the normal cold-start answer, not a fault. The path it names
is the durable state directory for this workspace *and this environment*: switch Git branches and
you get a different one. (The real message spells out your home directory and the full environment
hash; both are shortened above.)

### 2. Plan before you touch anything

```sh
"$REPOBOX" stack up --dry-run --json --no-input --repo /abs/path/to/workspace
```

Exit 0. Four JSONL events on stdout, in order — `plan`, `runtime_groups`, `secret_sources`,
`result` — one object per line. Wrapped here, with the RFC 3339 timestamps replaced by `…`:

```json
{"schema_version":1,"sequence":1,"timestamp":"…","event":"plan","data":{
  "bindings":[
    {"guard":null,"health":"/health","image_digest":null,"kind":"code","member":"app","mode":"shared","mode_source":"manifest","name":"api","namespace":null,"publishes":{},"url":"https://api.preprod.example.com"},
    {"guard":null,"health":null,"image_digest":null,"kind":"state","member":null,"mode":"shared","mode_source":"manifest","name":"postgres","namespace":null,"publishes":{},"url":null},
    {"guard":null,"health":null,"image_digest":null,"kind":"state","member":null,"mode":"local","mode_source":"manifest","name":"redis","namespace":"rbx-3a1f5f0e-sandbox-demo-cdf08896","publishes":{},"url":null}],
  "environment":"sandbox-demo",
  "environment_variables":[{"build_arg":false,"layer":"attachment","name":"APP_API_URL","secret":false,"source":"attachment"}],
  "generated_artifacts":[],
  "isolation":{"namespace":"rbx-3a1f5f0e-sandbox-demo-cdf08896","namespace_env":{}},
  "operation":"up","provider_calls":[],"warnings":[],
  "workspace":"demo","workspace_id":"3a1f5f0e-6d2c-4b47-9a3e-8f1c0d7b2e64"}}
{"schema_version":1,"sequence":2,"timestamp":"…","event":"runtime_groups","data":{"instances":[],"schema_version":1}}
{"schema_version":1,"sequence":3,"timestamp":"…","event":"secret_sources","data":[{"allow_overrides":[],"required_keys":[],"source":"infisical:/api"}]}
{"schema_version":1,"sequence":4,"timestamp":"…","event":"result","data":{"…":"every key of `plan`, unchanged","undo_command":"repobox stack down","undo_reason":"stop the planned stack processes"}}
```

The `result` event repeats the `plan` payload verbatim and adds `undo_command` and `undo_reason`;
only that repetition is elided above.

Read `provider_calls` and `runtime_groups.instances` first. Here both are empty: with every code
binding resolved to `shared` and the only local state (`redis`) reachable from nothing that runs,
**this plan starts nothing**. An all-shared `stack up` therefore succeeds, prints a plan, and leaves
you with no stack — which is why `exit 0` is not evidence that anything is running. `stack status`
is.

### 3. Choose modes, and read what that costs

```sh
"$REPOBOX" stack up --local api --branch postgres --dry-run --json --no-input \
  --repo /abs/path/to/workspace
```

Exit 0, same four events. Three things change:

```json
"provider_calls":[
  {"action":"create_branch","provider":"xata","resource":"postgres"},
  {"action":"stamp_identity","provider":"repobox","resource":"postgres"},
  {"action":"ensure_runtime_role","provider":"repobox","resource":"postgres"},
  {"action":"run_preflight","provider":"repobox","resource":"postgres"},
  {"action":"handoff_credentials","provider":"repobox","resource":"postgres"}
]
"environment_variables":[
  {"build_arg":false,"layer":"attachment","name":"APP_API_URL","secret":false,"source":"attachment"},
  {"build_arg":false,"layer":"attachment","name":"DATABASE_URL","secret":true,"source":"state:postgres"},
  {"build_arg":false,"layer":"isolation","name":"REDIS_KEY_PREFIX","secret":false,"source":"namespace_env"},
  {"build_arg":false,"layer":"attachment","name":"REDIS_URL","secret":false,"source":"state:redis"}
]
"isolation":{"namespace":"rbx-3a1f5f0e-sandbox-demo-cdf08896","namespace_env":{"REDIS_KEY_PREFIX":"rbx-3a1f5f0e-sandbox-demo-cdf08896"}}
```

and `runtime_groups` now names two instances: a Compose group `rbx-3a1f5f0e-sandbox-demo-cdf08896`
carrying `redis`, and a native instance `api`. `mode_source` flips from `manifest` to `flag` for the
two bindings you named.

`provider_calls` is the whole point of the dry run. Those five actions are what `--yes` would
execute against a real provider: create the branch, stamp `_repobox_identity` on it, provision the
runtime role, run the manifest's preflight, and hand off credentials. `secret: true` on
`DATABASE_URL` means the *name* is carried and the value is not — the plan never contains a value,
pinned by the test `dry_run_plan_omits_secret_values` (`crates/repobox/src/stack.rs:12031`, a
`#[cfg(test)]` module in that file rather than the implementation).

### 4. Mutations refuse until you approve them

```sh
"$REPOBOX" stack up --local api --branch postgres --json --no-input --repo /abs/path/to/workspace
```

```json
{"schema_version":1,"error":{"kind":"usage","code":"workspace_branch_confirmation_required","message":"workspace branch creation was not approved","suggestion":"Review the dry-run plan, then re-run the same command with `--yes`; do not bypass lifecycle checks."}}
```

Exit 2, and it refuses **before any provider call** — no branch was created running this. Every
mutating stack path is fail-closed this way under `--no-input`.

### 5. The live run

> UNTESTED against `d5cad80` — this creates a real Xata branch, stamps it, and performs a
> credential handoff. It needs credentials this page will not fabricate, and running it against a
> shared provider to produce a doc sample is not a legitimate reason to create one.

```sh
infisical run --env=preprod --path=/repobox -- \
  "$REPOBOX" stack up --local api --branch postgres --yes --json --no-input \
  --repo /abs/path/to/workspace
```

That wrapper form is not decoration. `REPOBOX_WORKSPACE_MASTER_KEY` must reach the process from the
machine identity rather than a shell you exported it in, and it is the exact invocation repobox's
own error suggestions name (`crates/repobox/src/credentials.rs:316-318`). See
[Credentials](#credentials).

### 6. Work in the stack, then tear it down

```sh
"$REPOBOX" stack url api --json --no-input --repo /abs/path/to/workspace
"$REPOBOX" stack logs --json --no-input --repo /abs/path/to/workspace
"$REPOBOX" stack restart api --json --no-input --repo /abs/path/to/workspace
"$REPOBOX" stack down --json --no-input --repo /abs/path/to/workspace
```

All four were executed against a workspace with nothing up; all four answer `stack_not_running` at
exit 3 with the same suggestion, which is the correct "there is no stack here" response rather than
a crash.

`stack exec` is the exception and worth knowing about early:

```sh
"$REPOBOX" stack exec --json --no-input --repo /abs/path/to/workspace -- printenv APP_API_URL
```

It takes **no binding argument** — argv goes after `--`, and passing a binding name first is a
`cli_usage_error` at exit 2 (observed). It resolves a plan and runs your command in the resolved
environment whether or not a stack is up, emitting a `plan` event, a `log` event per line your
command writes, and — once the child has started and completed — a `result` event that carries
`exit_code`.

**`exec` propagates your command's exit status.** After a child that started and completed
(including non-zero, including Unix signal death mapped as `128+signal`), stdout gets a JSONL
`result` with `exit_code` and the process terminates with that same code. There is no error
envelope. Distinguisher: a `result` event means the process exit is the child's code; an error
envelope on stderr means a Repobox kind (still 1–6). Spawn and setup failures still answer
`native_runtime_failed` at exit **1** with no `result`. So `stack exec … -- sh -c 'exit 7'` exits
**7** with a `result` event, while a missing executable exits **1** with `native_runtime_failed`.

Unlike `--dry-run`, `exec` **materializes secrets**. Run against this workspace it exited 0 and its
`plan` carried 75 environment variables, 61 of them with `"source":"infisical:/api"` — where the
same workspace's `stack up --dry-run` named that source in `secret_sources` and fetched nothing,
carrying a single variable. So `exec` needs a working secret store; a dry run does not. (Names are
deliberately not reproduced here; they are whatever your bundle holds.)

---

## Output shapes and exit codes

- **Immediate commands** emit exactly one JSON envelope on stdout:
  `{"schema_version":1,"command":"<name>","data":{…}}`.
- **Streaming commands** — `stack up`, `stack exec`, `stack logs` — emit JSONL on stdout, one object
  per line carrying `schema_version`, `sequence`, `timestamp`, `event`, `data`. A stream that runs
  to completion ends with an `event: "result"` line — that is the pinned contract
  ([agent-contract.md](agent-contract.md)). A Repobox failure (spawn, setup, usage, interrupt
  cleanup) has **no** `result`: the error envelope goes to stderr and the last stdout line is
  whichever event it reached. For `stack up` the completing sequence is `plan`, `runtime_groups`,
  `secret_sources`, `result`; for `stack exec` it is `plan`, a `log` per output line, `result`
  carrying `exit_code`. A completed `stack exec` child is not a Repobox failure: the `result` is
  present even when the child exits non-zero, and that process exit is the child's code. Read the
  stream first; a `result` event means the exit is the child's, not a 1–6 kind.
- **Errors** emit one envelope on **stderr**:
  `{"schema_version":1,"error":{"kind","code","message","suggestion"}}`. Data goes to stdout,
  diagnostics and errors to stderr; a JSON parser pointed at stdout never has to skip a log line.
- **Mutations** carry `undo_command` and `undo_reason` on the `result` event.
- **Exit codes are stable in the 0–6 range** and mirror `error.kind`, with the `stack exec`
  completed-child exception documented in [agent-contract.md](agent-contract.md). The authoritative
  table, the precedence rules, and the full stack error catalog live there — pinned by
  `crates/repobox/tests/contract_docs.rs`. They are deliberately **not** restated here; a second copy
  drifts and the test only holds the first.

### Dated expectations

Observed 2026-08-27 against `d5cad80`, `--release`, Linux, against the manifest above — except `stack list`, observed 2026-08-28 against `16ec1eb` (this branch; `d5cad80` answered `stack_not_implemented` at exit 1).

| Command (all with `--json --no-input --repo <ws>`) | Exit | Emits | Observed |
|---|---:|---|---|
| `agent-context` | 0 | one envelope | 50–55 KB; 0.01–0.02 s |
| `stack status`, nothing up | 3 | error, `stack_not_running` | < 0.02 s |
| `stack up --dry-run` (all-shared) | 0 | 4 JSONL events | `provider_calls: []`, `instances: []`; < 0.02 s |
| `stack up --local api --branch postgres --dry-run` | 0 | 4 JSONL events | 5 `provider_calls`, 4 `environment_variables`, 2 runtime instances; < 0.02 s |
| `stack up --local api --branch postgres` (no `--yes`) | 2 | error, `workspace_branch_confirmation_required` | refuses before any provider call |
| `stack list` | 0 | one envelope, `running: false` when nothing is up | this branch (`16ec1eb`); workspace + environment + running |
| `stack list --remote`, no Xata key and no Modal credential | 4 | error, `xata_api_key_missing` | — |
| `stack list --remote`, no Xata key, Modal credentials present | 0 | the hosted Modal surface under `hosted.sandboxes`; the Xata half `null` and named in `skipped_providers` | — |
| `stack down` / `url` / `logs` / `restart`, nothing up | 3 | error, `stack_not_running` | — |

**The caveat worth internalizing:** an empty `provider_calls` and an empty `instances` list are the
*normal* output for an all-shared plan, not a truncated one, and `stack_not_running` at exit 3 is
the normal output for a workspace you have not started. Neither is variance to hunt. The only slow
step in a cold start is the `cargo build` — every command in the table above is effectively
instantaneous, so a `stack` command that hangs is doing network I/O (secrets, provider, or the
update check you should have disabled), not computing.

---

## When it refuses you

Every refusal below was executed. Branch on the exit code **plus** `error.code`, then run what
`error.suggestion` tells you — every stack error carries a non-empty one naming a concrete command
or flag. Never invent a recovery, and never retry a `2` unchanged.

| `error.code` | Exit | What it actually means | Do this |
|---|---:|---|---|
| `workspace_manifest_not_found` | 3 | No `repobox.workspace.yml` at or above `--repo`. Discovery walks upward only. | Point `--repo` at the workspace root, not at a member. |
| `config_not_found` | 3 | You called `stack list --remote` or `stack prune` — registry verbs — in a tree with neither a manifest nor a `.repobox.yml`. `stack prune` reaches this only once confirmed: a bare `stack prune` answers `confirmation_required` at exit 2 first, because confirmation gating precedes registry resolution (observed both ways). It is an **error** only when the hosted Modal half cannot carry the command either; with Modal credentials resolvable both verbs exit 0 on the hosted surface and report this code under `data.xata_unavailable` instead. | You are being routed to the v0.1 surface. Check you meant a stack verb. |
| `stack_not_running` | 3 | No durable state for this workspace **and this environment**. | `stack up`, or check which branch you are on. |
| `workspace_branch_confirmation_required` | 2 | A branch-creating `stack up` was not approved. | Read the dry-run `provider_calls`, then re-run with `--yes`. |
| `confirmation_required` + `guard redis_never_shared` | 2 | A guard refused a mode you asked for — here, shared preprod Redis is passwordless and off-network. | Take the guard seriously; `--yes` overrides it if you truly mean it. |
| `write_escalation_invalid_mode` | 2 | `--write` is available only when postgres resolves to shared *and reachable*, so it fails on an all-shared default with no local consumer. | Add a local code binding, e.g. `--write --local api`, or drop `--write`. |
| `image_reference_incomplete` | 2 | `--image api` against a binding with no `image:` block. This is a **configuration** error, not a missing feature — the flag ships and works. | Add `registry`, `repository`, and `digest` (preferred) or `tag`. |
| `unknown_template_reference` | 2 | `--hosted api` cannot resolve `{url}`, because there is no hosted runtime to resolve it from. | Do not use `--hosted`; see below. |
| `xata_api_key_missing` | 4 | A remote verb ran with **no** provider credential at all: no Xata credential in the credential store, and no Modal credential to carry the hosted half. With a Modal credential the same posture exits 0 and reports the Xata surface in `skipped_providers`. | See [Credentials](#credentials). Do not blind-retry a `4`. |
| `cli_usage_error` | 2 | Flag or argument shape — observed here for a binding name passed to `stack exec`. `stack prune` also requires `--older-than DURATION`, accepting only non-negative whole-hour `NNNh` values (`crates/repobox/src/stack.rs:6694`); that refusal was *not* reproducible here, because with no Xata key `stack prune` answered `xata_api_key_missing` before it validated the flag. | Fix the invocation. Expect refusals in the order the binary checks them, not the order you typed them. |

---

## Not yet: gated, stubbed, and deferred

This page does not keep its own limitations list. The authoritative one, verified against this same
ref, is the **§4 seed table in the [adoption standard](adoption-standard.md)** — "§4 — Not yet:
gated, stubbed, and broken". It covers `--hosted <binding>`,
`--share tailscale`, and the nightly reaper's variable gate, each with
its issue link or an explicit `no issue — do not promise this`. Read it there; a copy here would be
a second thing to keep true.

One of those rows is a thing you will trip over inside this quickstart, so know its shape:

- **`--hosted <binding>` does not fail cleanly.** Executed here it answered
  `unknown_template_reference` on `{url}` at exit 2 — a confusing message for "hosted execution is
  deferred". Do not read it as a manifest bug in your `publishes` block.

**Bare `stack list` is not the same command as `stack list --remote`.** The first is the local
running inventory for this workspace and environment (exit 0, `running: false` when nothing is
up). The second lists Xata sandbox branches and needs a credential (exit 4 without one).

And one thing that is *not* a gate, despite reading like one: `--image` is fully shipped. It refuses
only because the example manifest declares no `image:` block. Manifest prerequisites are
configuration errors, not missing features.

---

## Credentials

**Key names only, on this page and in any doc that copies it.** No value, no URL, no connection
string, no login link — a live credential in a document is a defect whether or not it still works.

Two different mechanisms, and confusing them is the most common credential failure, because a bundle
listed with one of its two required keys fails at the second:

| Mechanism | Variable names | Read by | If absent |
|---|---|---|---|
| Credential store — environment, else keyring, else a 0600 file | `REPOBOX_XATA_API_KEY`, falling back to `XATA_API_KEY` | `stack list --remote`, `stack prune` | `xata_api_key_missing`, exit 4 (observed) |
| Infisical bundle `preprod:/repobox` | `XATA_ORG_API_KEY` (`crates/repobox/src/stack.rs:263-268`) **and** `REPOBOX_WORKSPACE_MASTER_KEY` (`crates/repobox/src/stack.rs:639`) | `stack up --branch postgres` | `secret_bundle_failed`, exit 1; a missing master key is reported by name |

Application secrets are separate again: they come from the bundles named in the manifest's
`secrets.paths`, surfaced in the plan's `secret_sources` event as a source and a required-key list.
`--dry-run` names those sources without fetching them; `stack up` and `stack exec` fetch (observed).

The handling rules are not style preferences:

- **Infisical is the only source.** No `.env` with real values, no pasted credential, no
  `gh secret set` from a documented procedure.
- **Never echo a value.** No `echo "$VAR"`, no `cat` of a bundle, no `--json` dump of a
  credential-bearing artifact. Repobox holds up its end: `contract.secrets_in_output` is `false`,
  plan output carries `secret: true` names with no values, and injected credentials are never
  written into the repository.
- **Never in argv.** Credentials arrive by environment or credential store. Each agent tool call is
  a fresh shell, so export and use must happen in **one** call — hence
  `infisical run --env=<env> --path=<path> -- <command>` rather than an `export` on a previous line.
- **A presence check is a canary check**, not a length check: exit code, *and* non-empty, *and* no
  ESC/ANSI bytes, *and* shape-valid. An expired Infisical session prints a login TUI and exits 0, so
  a byte count reads terminal chrome as a present secret.

---

## Hosted stacks on Daytona

UNTESTED on this page: the blocks below were not executed against the ref in *Freshness*. The
binding decision is [ADR 0002](decisions/0002-runtime-daytona.md); the operational procedures are
in [docs/runbooks/](runbooks/).

Daytona is the **default hosted runtime**. Modal is retained: `--runtime modal`, with
`--hosted modal` kept as a deprecated alias.

```sh
# UNTESTED. Needs DAYTONA_API_KEY in the environment that runs repobox.
repobox stack up --runtime daytona --frontend-root ../neura-frontend
repobox stack up --runtime daytona --harness-root ../neura-harness --data clone
repobox stack down            # STOPS the sandbox and keeps it resumable
repobox stack down --delete   # removes it; not reversible
```

Four things behave differently from a local stack, and each has a runbook:

- **The sandbox is long-lived per worktree.** `stack up` creates once and resumes thereafter,
  because the preview hostname is compiled into the frontend bundle. See
  [sandbox lifecycle](runbooks/daytona-sandbox-lifecycle.md).
- **It is private by default.** The preview host answers 401 without a token; `stack url` mints a
  per-port signed URL instead. `--public` is create-time and irreversible.
- **Signing in needs a one-time registration** of the sandbox's callback URI with preprod WorkOS.
  See [WorkOS redirect URI](runbooks/daytona-workos-redirect.md).
- **Data comes from a published dump, not the snapshot.** `--data seed` is the default;
  `--data clone` needs a current object set. See [dump refresh](runbooks/daytona-dump-refresh.md).
  The base snapshot itself is toolchain-only and is rebuilt only on a pin change — see
  [snapshot rebuild](runbooks/daytona-snapshot-rebuild.md).

## Where to go next

- [Sandboxed stacks](features/sandboxed-stacks.md) — the model: binding modes, guards, the data
  plane, phase gates.
- [Agent and automation contract](agent-contract.md) — exit codes, error catalog, JSON/JSONL
  envelopes, streams. The pinned source of truth for everything this page summarizes.
- [Configuration](configuration.md#workspace-manifest) — the full `repobox.workspace.yml` field
  reference and the shipped Neura-shaped manifest.
- [Adoption standard](adoption-standard.md) — what a *consuming* repo's `TESTING-WITH-REPOBOX.md`
  must contain, including the §4 limitations table this page defers to.
- [R2 artifact convention](r2-convention.md) — the `/repobox` keys, object layout and rules a
  consuming repo's database dumps follow. A contract ahead of its implementation.
- [Architecture](architecture.md) — crate boundaries, the Compose and secret boundaries, the hosted
  runtime seam.
- [Runbooks](runbooks/) — Daytona operations: snapshot rebuild and re-activation, dump refresh,
  the WorkOS redirect URI, and the sandbox lifecycle.

## Freshness

Verified 2026-08-27 against `d5cad805b8e5e57f742d300f6177e34540e105ca`, by executing every block on
this page that does not carry an `UNTESTED` line. Re-run them on a ref bump: the exit codes and
error codes are stable, but suggestion strings, plan field names, and which verbs are implemented
are not frozen.

The manifest above is held to the parser by `crates/repobox/tests/documented_examples.rs`, so a
schema change breaks the test rather than the reader. Nothing else on this page is machine-checked.
