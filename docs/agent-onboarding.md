# Agent-assisted workspace init

A reusable program for coding agents bringing a **target repository** onto
repobox's sandboxed-stacks surface. Follow it in order. Stop at a documented
unresolvable rather than inventing a manifest.

This file is a **recipe**, not the artifact a consuming repo ships. The artifact
is `TESTING-WITH-REPOBOX.md`, and the contract it satisfies is
[adoption-standard.md](adoption-standard.md) **1.2.0**. This page carries no
conforms-to stamp and is not one of that standard's eight-section documents.

It is also not a copy of a consuming repo's testing doc. Those are
repo-specific; this program is how you produce one.

**Not listed in `crates/repobox/tests/documented_examples.rs` on purpose.** That
test panics unless the file contains a fenced loadable workspace manifest
(`crates/repobox/tests/documented_examples.rs:81`). This recipe must not become
a second copyable example — the loadable ones stay in
[configuration.md](configuration.md#workspace-manifest) and
[stack-quickstart.md](stack-quickstart.md). Do not add this file to that test.

Citations of what *this* tree does are `path:line` here, because this file lives
in the repobox repo. A claim you write *into* the consuming doc must cite the
pinned permalink form T2 requires — [step 6](#6-verify-against-the-committed-pin)
writes `.repobox-pin` and rewrites those citations. Until that step, do not
stamp `repobox-verified`.

Any evidence block copied from this recipe into `TESTING-WITH-REPOBOX.md` keeps
its `UNTESTED` marker until it is re-executed against that repo's committed pin.

---

## What you are producing

In the target repo, exactly these artifacts (and no secrets):

| Artifact | Required | Notes |
|---|---|---|
| `repobox.workspace.yml` | only if this repo **owns** a workspace | never a fake; relief writes none |
| `TESTING-WITH-REPOBOX.md` | always, including relief | eight H2s in order, stamp 1.2.0 |
| `.repobox-pin` | always | one 40-character SHA, nothing else; **written in [step 6](#6-verify-against-the-committed-pin)** — refuse `repobox-verified` until it exists |
| POSIX smoke (copied) | always | from the standard; wire it in CI if the repo has CI |

A member repo of someone else's workspace does **not** get its own manifest.
Its pin must **equal** the workspace owner's.

---

## Hard rules (do not skip)

1. **Two surfaces, no migration.** `.repobox.yml` is the v0.1 environments
   surface (`init`, `run`, `stop`, …). `repobox.workspace.yml` is the sandboxed
   stacks surface (`stack up`, …). They are not layered
   ([stack-quickstart.md](stack-quickstart.md#two-surfaces-one-binary)). Bare
   `repobox init` writes `.repobox.yml`. `init --workspace` writes
   `repobox.workspace.yml`. **Before any write, require the
   [step-2](#2-inventory-the-target) verdict.** If the verdict is relief
   (library, harness, generated client — worked example
   `abhirupghosh/neura-harness`), do not run `init` in any form. If the
   verdict is member, do not run `init` in any form. `init --workspace` on a
   relief or member repo is the other fake-manifest failure this program
   exists to prevent — same class as `config_not_found` suggesting
   `repobox init`. Do not run bare `init` on a stacks target.
2. **Never mutate on the first pass.** First `stack up` is always
   `--dry-run --json --no-input`. No `--yes` until a dry-run plan has been
   read. `init --workspace` first pass is `--dry-run` too — it writes nothing
   (`crates/repobox/src/initialize.rs:284-287`). That path is still a write
   program: it is legal only after an owns-the-workspace verdict.
3. **Infisical is the only secrets source.** No `.env` with real values, no
   pasted credential, no `gh secret set` from this program. Name **key names
   and Infisical paths** only. Never a secret value, never a `DATABASE_URL`
   value, never a Xata URL, never a login URL.
4. **Never echo a value.** No `echo "$VAR"`, no `cat` of a bundle, no `--json`
   dump of a credential-bearing artifact. Credentials never in argv. Export
   and use happen in **one** tool call:
   `infisical run --env=<env> --path=<path> -- <command>`.
5. **YAML 1.1 traps.** Quote `"off"`, `"18"`, and `"null"` — and the rest of
   the ambiguous set `init --workspace` quotes
   (`crates/repobox/src/initialize.rs:415-419`): `y`, `n`, `yes`, `no`, `true`,
   `false`, `on`, `off`, `null`, `~`, and the literal `18`. A bare `off` is
   boolean `false` under YAML 1.1 and the string `"off"` under YAML 1.2. Quote
   the **key** too: `"off": { … }`. `postgres_version` is a **string** field
   (`crates/repobox-core/src/workspace.rs:305`). The init quoter quotes values
   after `: `, not keys, and it never re-runs on hand edits.
6. **`runtime_role` is not a choice.** On any `state.*.branch` block it must
   be exactly `pepper_app`
   (`crates/repobox-core/src/workspace.rs:338-341`). That is a Neura pin in
   the validator today. `provider` must be exactly `xata`. All nine branch
   fields are required.
7. **Every struct is `deny_unknown_fields`.** A typo is a hard parse error.
8. **T1–T5 apply to this recipe's evidence blocks and to the consuming doc.**
   There is no carve-out. Any block copied into `TESTING-WITH-REPOBOX.md`
   keeps its `UNTESTED` marker until it is re-executed against that repo's
   committed pin.
   - **T1:** any command block that documents output, an exit code, or observed
     behaviour was executed against the named pin, or carries
     `> UNTESTED against <short-ref> — <why>` directly above it. No third
     state. If you cannot execute, mark `UNTESTED`.
   - **T2:** claims about repobox in the consuming doc cite
     `https://github.com/abhirupghosh/repobox/blob/<pin>/<path>#L<line>` once
     the pin exists ([step 6](#6-verify-against-the-committed-pin)). Until
     then, `path:line` is allowed only in *this* recipe. A consuming doc that
     still has bare `path:line` for claims about repobox fails review.
   - **T3:** where the per-repo doc disagrees with pinned schemas or
     `agent-contract.md`, repobox wins. Delete or move the claim in the same
     PR; never "document the discrepancy".
   - **T4:** no futures outside §4. §1–§3 are present tense about the pinned
     ref. Anything unverifiable goes to §4 with an issue link.
   - **T5:** §2 of the consuming doc always has the repo's own test commands
     (verbatim) and at least one `not the tool` row. T5 is never the only
     path, not no test path. If every row says `required`, the table is wrong.

---

## Bindings for every command below

Every agent tool call is a fresh shell. Re-declare these in each block:

```sh
export REPOBOX=/abs/path/to/a/stack-capable/repobox   # never a PATH binary you have not probed
export TARGET=/abs/path/to/the/target/repo            # the repo being onboarded; discovery walks upward only
export OWNER="$TARGET"                                # rebound on member verdict to the workspace root that contains repobox.workspace.yml
export REPOBOX_NO_UPDATE_CHECK=1
```

`--repo` on every `stack` / `agent-context` / `config` command after the
verdict is `"$OWNER"`, never a sibling member clone. `--repo "$(pwd)"` is an
absolute path when the block is run from `$OWNER`. Prefer an explicit
absolute path anyway.

`TARGET` stays the onboarded clone only as the destination for
`TESTING-WITH-REPOBOX.md` and `.repobox-pin`. Do not leave `--repo` pointing
at a member `TARGET`.

---

## 0. A binary that has `stack`

repobox has **zero tagged releases and zero published packages**. Building from
source at a pinned ref is the only path. `--version` cannot tell a stack-capable
build from the stale 0.1.0 on `PATH` — both print `repobox 0.1.0`. Probe
behaviour:

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" stack --help
```

A stack-capable build lists `up/down/status/url/exec/list/prune/logs/restart`.
A pre-subtree build answers `unrecognized subcommand 'stack'` at exit 2.

Acquisition (shape only — [step 6](#6-verify-against-the-committed-pin) creates
`.repobox-pin`; this step never does). Execute the checkout against the pin
you will commit, or mark the consuming doc's copy `UNTESTED`:

```sh
git clone https://github.com/abhirupghosh/repobox.git /tmp/repobox-src
git -C /tmp/repobox-src checkout "$(cat "$TARGET/.repobox-pin" 2>/dev/null || echo PIN_NOT_YET_COMMITTED)"
CARGO_TARGET_DIR=/tmp/repobox-target cargo build --manifest-path /tmp/repobox-src/Cargo.toml --locked --package repobox
export REPOBOX=/tmp/repobox-target/debug/repobox
```

Build to a **distinct** `CARGO_TARGET_DIR`. Do not `cargo install --path`. The
pin you check out is the SHA [step 6](#6-verify-against-the-committed-pin)
writes; until then `PIN_NOT_YET_COMMITTED` is a bootstrap that will fail
checkout. Recipe for a cold machine:
[stack-quickstart.md](stack-quickstart.md#get-a-binary-that-has-stack).

Fail this step unless the probed `$REPOBOX` is the binary you will invoke
everywhere below. A later `repobox` (no dollar, no `REPOBOX_NO_UPDATE_CHECK`)
is a PATH binary you have not probed.

Confirm `agent-context` is present and needs no manifest:

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" agent-context --json --no-input --repo "$TARGET" | jq -r '.data.workspace'
```

---

## 1. Discovery

The first call is discovery, never `--help` scraping
([agent-contract.md](agent-contract.md)). It is the only stack-adjacent command
that **succeeds with or without a manifest** — the payload differs, the exit
code does not. First discovery is against `$TARGET` because `$OWNER` is not
known yet.

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" agent-context --json --no-input --repo "$TARGET"
```

Exit 0. One JSON envelope on stdout:
`{"schema_version":1,"command":"agent-context","data":{…}}`. Read `data`; do
not assume a list in prose is closed. Keys you will reach for include
`commands`, `contract`, `recommended_sequence`, `database_connection`,
`environment_variables` (each tagged `secret: true|false`), `schemas`, and
`workspace`. The envelope carries more than those; read the payload.

**Branch on `data.workspace`.**

| `data.workspace` | Meaning | What you do |
|---|---|---|
| `null` | no `repobox.workspace.yml` at or above `--repo` | continue to [step 2](#2-inventory-the-target). Discovery walks **upward only** (`crates/repobox-core/src/workspace.rs:1053-1061`), so a sibling member never finds a manifest that lives in another member's tree. |
| an object | a workspace is already resolved | **do not re-init.** Read `manifest_path`, `members`, `bindings`, `legal_*`, `mode_precedence`, `guards`. Set `OWNER` to the directory that contains that manifest (the workspace root). `--repo` from here on is `"$OWNER"`. Skip to [step 5](#5-generate-testing-with-repoboxmd) unless you were asked to edit the manifest. A second `init --workspace` without `--force` is `config_already_exists` at exit 5. |

`--repo` after this point must name the workspace root (`$OWNER`), not a nested
package and not a sibling member.

Also probe the **other** surface, because a leftover `.repobox.yml` changes
later refusals:

```sh
test -f "$TARGET/.repobox.yml" && echo "PROJECT_CONFIG_PRESENT"
test -f "$TARGET/repobox.workspace.yml" && echo "WORKSPACE_MANIFEST_PRESENT"
```

`stack list --remote` and `stack prune` (once past their confirmation gate)
resolve a *remote registry* and fall back to `.repobox.yml`
(`crates/repobox/src/app.rs:154-160`). With neither file they report
`config_not_found` (v0.1) suggesting `repobox init` — not
`workspace_manifest_not_found`. That suggestion is a trap on a stacks or
relief target; see [Relief](#relief-the-repo-should-not-be-run). Keep that
prohibition **by name** in the consuming doc's §6.

---

## 2. Inventory the target

Do this **before** writing YAML. The inventory decides owner / member / relief,
and it is what you will cite in the consuming doc's §2. Inventory
Infisical paths, Xata coordinates, secret **key names**, and test commands
from **this** target first — never from the live Neura manifest, and never
from URLs or ids in [configuration.md](configuration.md#workspace-manifest)
(those are non-copyable).

Walk `$TARGET` (and obvious sibling checkouts only if the target already
documents them) and record, as paths that exist:

| Look for | Why |
|---|---|
| `compose.yaml` / `compose.yml` / `docker-compose*.yml` | local-state images, ports, commands |
| `Dockerfile*` | image-mode `registry` / `repository` / `tag`; `build_arg: true` names |
| `pyproject.toml`, `uv.lock`, nested `*/pyproject.toml` | members, `stamp_runner.package` (must be a **locked editable** uv package — `crates/repobox/src/stamp.rs:1215-1257`) |
| `package.json`, lockfile (`bun.lock`, `package-lock.json`, `pnpm-lock.yaml`) | JS/TS bindings, `local.exec` |
| `scripts/` (dev servers, `serve`, `db_preflight.py`) | `bindings.*.local.exec`, `state.postgres.preflight` |
| existing `.repobox.yml` | **wrong surface** for `stack`; `init --workspace` refuses with `wrong_config_surface` (`crates/repobox/src/initialize.rs:329-357`) |
| existing `repobox.workspace.yml` in a sibling | this repo may already be a **member**; that sibling's directory becomes `OWNER` |
| Infisical project / env and path conventions this target already uses | `secrets.paths.{backend,frontend,tooling}`; do not copy `/app`, `/frontend`, `/repobox` unless this inventory has them |
| Xata `organization` / `project` slugs, if this target names them | `state.*.branch`; [unresolvable](#documented-unresolvables) if `--branch` is needed and they are missing |
| secret **key names** (not values) the target already documents | consuming §5; never invent Neura key names |
| docs regime (`.docs-pairs.yaml`, `docs/CLAUDE.md`, path-regex hooks) | where `TESTING-WITH-REPOBOX.md` must live |
| top-level packages the target's **own** manifests declare | §2 rows; do not invent groupings |
| the target's existing test commands | §2 `Primary test path`, T5 — required even under relief |

**Decide the verdict now**, before any write. Exactly one of:

1. **`repobox runs this repo's stack.`** — this repo will own
   `repobox.workspace.yml`. Typical of a backend/API repo that also names
   sibling members. `OWNER="$TARGET"`.
2. **`repobox runs this repo as a member of <other repo>'s workspace.`** —
   another manifest already (or will) declare a member pointing here. Do
   **not** write a second `repobox.workspace.yml`. Set `OWNER` to the
   absolute workspace root that **contains** `repobox.workspace.yml` — not
   this clone. Use `--repo "$OWNER"` for every subsequent `stack` /
   `agent-context` / `config` command. Do not leave `--repo` pointing at
   `$TARGET`. Skip [steps 3–4](#3-draft-repoboxworkspaceyml). Continue at
   [step 5](#5-generate-testing-with-repoboxmd). Write that owner path into
   the consuming doc's §3.
3. **`repobox does not run this repo.`** — library, harness, generated client,
   infra-as-code with no stack. **Stop drafting a manifest. Do not run `init`
   in any form.** Jump to [Relief](#relief-the-repo-should-not-be-run). A fake
   manifest — including an `init --workspace` skeleton — is the failure this
   program exists to prevent.

Member vs owner is a fact about `members[]`, not about whether the repo has
Docker.

---

## 3. Draft `repobox.workspace.yml`

Only if the verdict is **owns the workspace**. Relief and member must not be
here. Do not run `init` or `init --workspace`.

### 3.1 Prefer `init --workspace` when this binary has it

Probe; do not assume. This tree **does** ship the flag
(`crates/repobox/src/cli.rs:188-190`):

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" init --help
```

Look for `--workspace` and the example `repobox init --workspace`. Then:

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
# first pass: write nothing
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" init --workspace --dry-run --json --no-input --repo "$OWNER"
```

Exit 0. Envelope `data` carries `config_path`, `workspace_id`,
`workspace_name`, `dry_run: true`, and one `stack_plan`. A planner failure
is a failed command (non-zero exit, no written manifest), not a success
envelope. Confirm `dry_run` is true and that `$OWNER/repobox.workspace.yml`
still does not exist. That exit 0 is the empty scaffold starting nothing. It
is **not** evidence this repo owns a workspace — you already decided that in
step 2.

Then write:

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" init --workspace --json --no-input --repo "$OWNER"
```

That scaffolds a **loadable** skeleton
(`crates/repobox/src/initialize.rs:360-390`): `version: 1`, a fresh non-nil
UUID, one member at `path: .`, `data.base_environment: preprod`, **empty**
`bindings` and `state`, `secrets.source: infisical` with paths
`backend: /app`, `frontend: /frontend`, `tooling: /repobox`, and
**no** `stamp_runner` block. Those `preprod` / `/app` / `/frontend` /
`/repobox` values are **scaffold defaults**, not this target's facts. Replace
them from the [step-2 inventory](#2-inventory-the-target) before treating them
as real. The writer quotes YAML 1.1-ambiguous **values** after `: `
(`crates/repobox/src/initialize.rs:280,393-420`); it does not quote keys, and
it never re-runs on later edits.

Incompatible with `--runtime`, `--database`, or a trailing native command
(`workspace_init_incompatible_flags`). Do not pass those.

If a `.repobox.yml` is already in the tree, this path is
`wrong_config_surface`. That is a finding: remove or relocate the project
config; do not paper over it.

### 3.2 If `--workspace` is absent, write the skeleton by hand

Older pins (including `d5cad80`) have no such flag — `InitArgs` there only
writes `.repobox.yml`. **Do not** run bare `init`. Write `repobox.workspace.yml`
at the workspace root yourself.

If `"$REPOBOX"` was not probed with `stack --help` in [step 0](#0-a-binary-that-has-stack),
**fail this step**. Do not run PATH `repobox`.

All **seven** top-level keys are required
(`crates/repobox-core/src/workspace.rs:65-72`). There are no defaults for the
block itself. An eighth key, `stamp_runner`, is optional and omitted on
workspaces that never stamp (`crates/repobox-core/src/workspace.rs:73-78`).

| Key | Required | What it is |
|---|---|---|
| `version` | yes | `1` (`WORKSPACE_VERSION`) |
| `workspace` | yes | `{ id: <uuidgen, non-nil>, name: <short> }` |
| `members` | yes | at least one `{ name, repo, path, git.base_branch }` |
| `data` | yes | `{ base_environment: <source from this inventory> }` — the **source**, never the sandbox's own name |
| `bindings` | yes | code services (may be `{}` only as a scaffold) |
| `state` | yes | stateful deps (may be `{}` only as a scaffold) |
| `secrets` | yes | `source: infisical` and `paths.{backend,frontend,tooling}` from this inventory |
| `stamp_runner` | no | `{ member, package }` when this workspace will stamp branches |

Hand skeleton (fill from the inventory; run `uuidgen` for `id`; this is a
starting shape, **not** a copyable Neura manifest; `preprod` / `/app` /
`/frontend` / `/repobox` below are placeholders to replace):

```yaml
version: 1
workspace:
  id: "00000000-0000-4000-8000-000000000001"   # replace with uuidgen; must be non-nil
  name: example
members:
  - { name: app, repo: org/app, path: ., git: { base_branch: main } }
data:
  base_environment: preprod
bindings: {}
state: {}
secrets:
  source: infisical
  paths: { backend: /app, frontend: /frontend, tooling: /repobox }
```

Empty `bindings` and `state` are the only YAML this skeleton ships. The init
quoter never sees `"off"` or `"18"` here. After writing:

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" stack --help >/dev/null \
  || { echo "REPOBOX is not stack-capable; do not run PATH repobox"; exit 1; }
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" config validate --json --no-input --repo "$OWNER"
```

### 3.3 Fill bindings and state from the inventory

The scaffold is not a working stack. Edit it. Field reference:
[configuration.md](configuration.md#workspace-manifest). Copy **shape**, not
coordinates, not URLs, not secret names you did not find in *this* target.
The URLs and Xata ids on that page (`https://api.preprod.abhirupghosh.com`,
organization `4pki1d`, project `prj_oqn12ctbsl58t7ovdg9l5ajomk`) are
**non-copyable**. Never open the live `abhirupghosh/platform`
`repobox.workspace.yml`.

**Code bindings** (`bindings.<name>` from this inventory, not `api` unless
the target uses that name):

- `member` must be a `members[].name` (`unknown_workspace_member` otherwise).
- `role` is `http` or `queue_consumer`.
- `shared.url` / `health` for the deployed preprod endpoint (host only, no
  login URL).
- `local.exec` is the target's own command, as an argv list. Ports in argv
  are strings (`"8000"`).
- `publishes` maps env **names** to templates such as `"{url}"`. Each name is
  published by exactly one binding (`duplicate_workspace_env`).
- `consumes` names other bindings or state services.
- `image:` only if the inventory actually has `registry`, `repository`, and a
  `digest` (preferred) or `tag`. A block with neither tag nor digest is
  `image_reference_incomplete` — a configuration error, filed in the consuming
  doc's §3, not §4.

**State** (`state.<name>` from this inventory):

- `default_mode` is `shared`, `local`, `branch`, or `"off"` — never `hosted`
  (`illegal_binding_mode`).
- Quote `"off"` as the value **and** as the key of the off block.
- `postgres.branch` is all-or-nothing. Nine fields, all required
  (`crates/repobox-core/src/workspace.rs:298-308`):

  `provider`, `organization`, `project`, `base_branch`, `region`,
  `instance_type`, `postgres_version`, `replicas`, `runtime_role`.

  - `provider: xata` exactly.
  - `runtime_role: pepper_app` exactly.
  - `postgres_version: "18"` (quoted string).
  - `replicas: 0` is a healthy single-instance branch (read replicas *beyond*
    the primary; `crates/repobox-core/src/workspace.rs:343-350`).
  - No URL, password, token, or connection string anywhere in the block
    (`validate_xata` refuses `://`, `@`, `?`, `#`;
    `crates/repobox-core/src/workspace.rs:327-336`).
  - **If you do not have Xata `organization` and `project` for this target,
    do not invent them.** That is [unresolvable](#documented-unresolvables).

The empty scaffold above is not enough to copy those landmines correctly. The
loadable nine-field `branch:` one-liner with placeholder org/project is in
[stack-quickstart.md](stack-quickstart.md#a-workspace-to-run-against)
(`postgres_version: "18"`, `runtime_role: pepper_app`). That example uses
`default_mode: shared` and does not show the quoted `"off"` key. This
fragment is the quoting illustration — **not copyable**, not a second
workspace example, coordinates from *this* inventory only:

```yaml
# NOT COPYABLE — YAML 1.1 quoting illustration. Do not lift this into a target.
# init --workspace quotes only the empty scaffold; it never re-quotes hand edits.
state:
  postgres:
    default_mode: "off"
    "off": {}
    branch:
      provider: xata
      organization: <from-inventory-or-unresolvable>
      project: <from-inventory-or-unresolvable>
      base_branch: <from-inventory>
      region: <from-inventory>
      instance_type: <from-inventory>
      postgres_version: "18"
      replicas: 0
      runtime_role: pepper_app
```

`quote_yaml_1_1_ambiguous_scalars` quotes values after `: `, not keys
(`crates/repobox/src/initialize.rs:393-420`). `"off"` as a key is hand-quoted.
The init quoter does not protect hand edits. `config validate` after each
fill is **mandatory**.

- `state.*.local` uses `image`, `host_port`, `container_port`, `command`
  (not the retired `port` / `args`). Optional `environment` (literal
  container boot inputs, not application secrets) and `healthcheck`.
- `state.*.env` maps **names** (`DATABASE_URL: pooled`) — never values.
- `namespace_env` is a variable **name** (`REDIS_KEY_PREFIX`).

**`stamp_runner`** — set it when this workspace will `--branch` a state
service; omit it when it will not. When present, both fields are required,
`member` must be a declared member, and `package` is the argv-safe uv
`--package` name of a **unique locked editable** package at that member's
confined root (`crates/repobox/src/stamp.rs:1143-1257`). Omitted, stamp-time
compatibility reconstructs `member: backend` and `package: neura-api`
(`crates/repobox-core/src/workspace.rs:95-98`) and then still has to prove
that package in `uv.lock`. A non-Neura tree that lacks that package cannot
stamp: that is [unresolvable](#documented-unresolvables), not something to
paper over with a guessed name, and not a reason to add those names so the
tree "matches Neura".

**`secrets`:** `source: infisical`. Paths are Infisical paths from this
inventory, not filesystem paths, and not the scaffold `/app` `/frontend`
`/repobox` unless the inventory has them. Overrides hold non-secret
literals; quote `"null"` if the value is the string null. Never put a
credential in this block.

After each edit:

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" config validate --json --no-input --repo "$OWNER"
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" config schema --workspace --json
```

The schema is the closed contract. Unknown keys fail parse.

---

## 4. Iterate `stack up --dry-run` until the plan resolves

Never mutate on this step. The loop is:

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" stack up --dry-run --json --no-input --repo "$OWNER"
```

**Success:** exit 0. Four JSONL events on stdout, in order: `plan`,
`runtime_groups`, `secret_sources`, `result`
([agent-contract.md](agent-contract.md)). Read `provider_calls` and
`runtime_groups.instances` first.

An all-shared plan with empty `provider_calls` and empty `instances` is the
**normal** output for a scaffold that starts nothing, not a truncated one.
`exit 0` is not evidence that anything is running, and it is **not** evidence
that this repo owns a workspace — that verdict is step 2's. `stack status` is
evidence of a running stack, and with nothing up it is `stack_not_running` at
exit 3.

Fix parse / validation errors (`workspace_manifest_invalid`,
`workspace_parse_failed`, `workspace_branch_xata_invalid`,
`unknown_workspace_member`, `unknown_binding_reference`,
`duplicate_workspace_env`, `invalid_stamp_runner`, …) by editing the
manifest and re-running the **same** dry-run. Branch on exit code **plus**
`error.code`, then do what `error.suggestion` names. Never retry a `2`
unchanged. Never blind-retry a `4` or `6`.

Then dry-run the modes the target will actually use, still without `--yes`.
Substitute **this inventory's** binding and state names; do not copy `api` /
`postgres` from Neura:

> UNTESTED against d5cad80 — recipe illustration; re-execute against the consuming pin before dropping this line.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" stack up --local <binding> --dry-run --json --no-input --repo "$OWNER"
# only if <state>.branch is fully declared with real coords from this inventory:
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" stack up --local <binding> --branch <state> --dry-run --json --no-input --repo "$OWNER"
```

`--branch <state>` without `--yes` on a live (non-dry-run) `stack up` is
`workspace_branch_confirmation_required` at exit 2, refused **before** any
provider call. Do not "just add `--yes`" to keep iterating.

**Stop** when one of these is true:

| Outcome | Meaning |
|---|---|
| dry-run exit 0, plan readable, modes you need listed in `legal_*` | proceed to [step 5](#5-generate-testing-with-repoboxmd) |
| missing Xata coordinates | [unresolvable](#documented-unresolvables) — do not fabricate `organization` / `project` |
| no stamp_runner package (no locked editable uv package, and the implicit `neura-api` is absent) while the target needs `--branch` | [unresolvable](#documented-unresolvables) |
| verdict flipped to relief | delete any scaffold you wrote; take the [relief path](#relief-the-repo-should-not-be-run) |

Do **not** run a live `stack up`, `stack exec`, or anything that materializes
secrets in order to finish this program. `--dry-run` names `secret_sources`
without fetching them; `stack up` / `stack exec` fetch.

---

## 5. Generate `TESTING-WITH-REPOBOX.md`

This is the artifact. It must fully conform to adoption-standard **1.2.0**.
Read [adoption-standard.md](adoption-standard.md) — especially the eight
sections, T1, T2, T3, T4, T5, the relief clause, and the YAML 1.1 traps you
already applied — and write to it. Do not improvise section titles.

- **T3:** delete or move any claim that contradicts pinned schemas or
  `agent-contract.md`. Never document the discrepancy.
- **T4:** §1–§3 are present tense about the pinned ref. Anything unverifiable
  goes to §4 with an issue link.

Do not stamp `repobox-verified` in this step. Citations of repobox may stay
`path:line` only until [step 6](#6-verify-against-the-committed-pin).

### Where it lives

First match wins ([adoption-standard.md](adoption-standard.md#the-artifact)):

| Question about the target | If yes, the doc lives |
|---|---|
| A manifest or docs CLI enumerates tracked docs? | where that regime's filing rule puts a capability guide — never at a path the rule rejects. Register it in the same PR. `abhirupghosh/platform` is the live case: `docs/how-to/testing-with-repobox.md`, after adding a `how-to` section to `.docs-pairs.yaml`. Not as a runbook, not at the root. |
| A doc-touch gate defines a doc surface by path regex? | inside that regex, plus a **root pointer** named `TESTING-WITH-REPOBOX.md` (ten lines: stamp + link). Invoke the smoke with the canonical doc's path, because the default hits the pointer. |
| Neither | the repo root, canonical name `TESTING-WITH-REPOBOX.md` |

A regime can refuse this doc. Fix that in the adoption PR; do not route
around it.

### Stamp

Three HTML comments after the H1 (after frontmatter, if the regime requires
it), in the canonical doc **and** the root pointer — **written in step 6**,
not here:

```
<!-- repobox-adoption-standard: 1.2.0 -->
<!-- repobox-ref: <40-char SHA of the repobox build you verified against> -->
<!-- repobox-verified: YYYY-MM-DD -->
```

`repobox-verified` is UTC today: `date -u +%F`. The smoke rejects future
dates and dates older than 90 days. Refuse both the date stamp and
`repobox-ref` until `$TARGET/.repobox-pin` exists and is 40 hex chars plus a
newline.

### `.repobox-pin`

Step 6 writes this file. Do not invent its contents here. The stamp's
`repobox-ref` **equals** that file. The stamp is not itself the pin. Every
adopting repo commits its own pin, members included — a member's pin must
equal the workspace owner's.

### Eight H2s, in this order, heading text copied literally

Do not renumber. Do not insert between them. Extra H2s may follow §8.

```
## 1. What repobox can do for this repo today
## 2. What you changed and how to test it
## 3. Commands and expected output
## 4. Not yet: gated, stubbed, and broken
## 5. Secrets
## 6. Agent contract
## 7. Ownership and freshness
## 8. Rationalizations
```

**§1** opens with exactly one verdict line:

- `repobox runs this repo's stack.`
- `repobox runs this repo as a member of <other repo>'s workspace.`
- `repobox does not run this repo.`

Then the acquisition recipe (clone URL, `git checkout <40-char sha>`, build
command, binary path). Not "install repobox", not `cargo install`. The SHA
is the pin step 6 writes.

**§2** is a decision table over the target's **real** top-level packages (or
the path groups the target's own gates already use — do not invent
groupings). Columns: `You changed`, `Primary test path` (the repo's existing
command, verbatim), `repobox` (closed vocabulary: `required` /
`optional — <what it adds>` / `not the tool — <what to use>`), `Why`.
**At least one row reads `not the tool`** (T5). If every row says `required`,
the table is wrong — pure-unit changes need no stack. Relief still ships a
**full** table: real packages, verbatim test commands, every `repobox` cell
`not the tool`. T5 is never the only path, not no test path.

**§3** is JSON-first: `--json --no-input` on anything an agent runs;
`--dry-run` before anything that mutates; `--repo <absolute path of $OWNER>`.
On a member verdict that path is the workspace root that contains
`repobox.workspace.yml`, **not** `$TARGET`. Write `$OWNER` into this
section. Follow every evidence block with shape (envelope keys, JSONL event
names, exit code) taken from the pinned `agent-contract.md`, never
hand-copied. First command is `agent-context`. Include the no-manifest table
from the standard if it applies. One dated expectation table: command, exit,
emits, observed values with a date and short ref. Ranges, not point values,
plus one caveat naming the slow or empty result that is normal.

Manifest prerequisites belong in §3, not §4 (`--image` without an `image:`
block is `image_reference_incomplete`, a configuration error).

**§4** is what the **tool** refuses, with an issue link or the literal
`no issue — do not promise this` in every `Tracked as` cell. Start from the
standard's seed table (bare `stack list` in a manifest-present workspace,
`--hosted`, `--share tailscale`, the nightly reaper, `off.tier_override.storage`).
A capability named in §1–§3 must not also appear here. Futures and
unverifiable claims live only here (T4).

**§5** — Infisical only; never echo; never in argv. Copy this canary rule
**verbatim** into the consuming doc (adoption-standard §5):

> **Presence checks are canary checks**, not length checks: exit code *and* non-empty *and* no
> ESC/ANSI bytes *and* shape-valid. An expired Infisical session prints a login TUI and exits 0, so
> a byte count reads chrome as a present secret.

Forbid in the consuming doc: echoing the variable (`echo "$VAR"`), `wc -c`,
and length expansion (`${#VAR}`). Those treat a login TUI as a present
secret.

Name both Xata credential paths and every **key name** each supplies, from
this inventory:

| Path | Variables | Read by | Failure when absent |
|---|---|---|---|
| Credential store (env, else keyring/0600 file) | `REPOBOX_XATA_API_KEY`, fallback `XATA_API_KEY` | `stack list --remote`, `stack prune` | `xata_api_key_missing`, exit 4 |
| Infisical bundle `preprod:/repobox` | `XATA_ORG_API_KEY` **and** `REPOBOX_WORKSPACE_MASTER_KEY` | `stack up --branch postgres` | `secret_bundle_failed`, exit 1 |

Key names only. Substitute this target's Infisical path if the inventory
differs; do not invent the Neura bundle path. A URL, token, connection
string, or login link in the consuming doc is a defect whether or not it
still works.

**§6** is short and mostly links. Discovery:
`repobox agent-context --json --no-input`. Recovery is `error.suggestion`.
Link, do not copy, the pinned permalink
`https://github.com/abhirupghosh/repobox/blob/<repobox-ref>/docs/agent-contract.md`.
A relative link 404s from another repo. Relief-clause docs must say **by
name** not to execute `config_not_found`'s suggestion `repobox init`.

**§7** — named owner, review cadence, link to the governing ADR/spec if the
target has one, staleness tied to `.repobox-pin` (a bump re-runs §3 in the
bump PR; under relief, that means re-running **§1** discovery against the
owner `members[]`, not the collapsed §3 line), and independent 90-day
staleness on `repobox-verified`.

**§8** — table `Rationalization | Why it's wrong | What to do instead`,
minimum four rows. Include the standard's four (PATH binary ≠ `stack`;
exit 0 ≠ stack up; skip `--dry-run`; unlinked limitation).

Worked examples of all three verdicts (read them; do not clone their
repo-specific facts into a new target):

- Owner: `abhirupghosh/platform` → `docs/how-to/testing-with-repobox.md`
- Member: `abhirupghosh/neura-frontend` → `docs/TESTING-WITH-REPOBOX.md`
- Relief: `abhirupghosh/neura-harness` → `TESTING-WITH-REPOBOX.md`

### T1 on evidence

If you executed a block against the pin, say so (date, short ref, host OS).
If you did not, the literal line directly above the block is:

```
> UNTESTED against <short-ref> — <why>
```

A syntax illustration that asserts no output is exempt and must not show
output. The moment it shows output, it is evidence. Blocks copied from this
recipe keep that `UNTESTED` line until they are re-executed against the
committed pin.

---

## 6. Verify against the committed pin

Required before the smoke. This program never stamps `repobox-verified` and
never treats the consuming doc as 1.2.0-complete until this step succeeds.
Step 0 does not create `.repobox-pin`. This step does.

1. **Write the pin** from the clone you built, 40 hex characters plus a
   trailing newline, nothing else:

   ```sh
   PIN=$(git -C /tmp/repobox-src rev-parse HEAD)
   printf '%s\n' "$PIN" > "$TARGET/.repobox-pin"
   grep -Eq '^[0-9a-f]{40}$' <<<"$PIN" || { echo "pin is not 40 hex chars"; exit 1; }
   test -f "$TARGET/.repobox-pin" || { echo "no pin; refuse repobox-verified"; exit 1; }
   ```

   A member's pin must equal the workspace owner's. If `$OWNER` already has
   `.repobox-pin`, copy that file rather than minting a second SHA.

2. **Rewrite every consuming-doc citation** of repobox from `path:line` to
   `https://github.com/abhirupghosh/repobox/blob/<pin>/<path>#L<line>`. Bare
   `path:line` for a claim about repobox fails T2.

3. **Execute every §3 evidence block** against that pin, or put
   `> UNTESTED against <short-ref> — <why>` directly above it. No third
   state. Under relief, §3 is one line: execute (or `UNTESTED`-mark) the §1
   discovery blocks instead.

4. **Only then** write the three stamp comments, with `repobox-ref` equal to
   the pin and `repobox-verified: $(date -u +%F)`. Refuse the stamp if
   `$TARGET/.repobox-pin` is missing, is not 40 hex chars plus a newline, or
   disagrees with `repobox-ref`.

Do not proceed to the smoke without a pin on disk.

---

## 7. Run the POSIX smoke

Copy the smoke from [adoption-standard.md](adoption-standard.md#enforcement)
into the target (or invoke it in-place). POSIX `sh` — do not "fix" it by
adding process substitution. It needs no repobox binary. It checks stamp,
date, and section order only — it does **not** check that `.repobox-pin`
exists, which is why step 6 is mandatory first.

```sh
doc="${1:-TESTING-WITH-REPOBOX.md}"; rc=0
fail() { echo "FAIL: $1"; rc=1; }
grep -Eq '^<!-- repobox-adoption-standard: [0-9]+\.[0-9]+\.[0-9]+ -->$' "$doc" || fail "no conforms-to stamp"
grep -Eq '^<!-- repobox-ref: [0-9a-f]{40} -->$' "$doc" || fail "no 40-char repobox ref"
grep -Eq '^<!-- repobox-verified: [0-9]{4}-[0-9]{2}-[0-9]{2} -->$' "$doc" || fail "no verified date"
verified=$(sed -n 's/^<!-- repobox-verified: \([0-9][0-9-]*\) -->$/\1/p' "$doc" | head -1)
norm=$(date -u -d "$verified" +%F 2>/dev/null || date -u -j -f %Y-%m-%d "$verified" +%F 2>/dev/null)
[ -n "$verified" ] && [ "$norm" != "$verified" ] && fail "verified $verified is not a real calendar date"
[ -n "$verified" ] && [ "$(echo "$verified" | tr -d -)" -gt "$(date -u +%Y%m%d)" ] && fail "verified $verified is in the future"
cutoff=$(date -u -d '90 days ago' +%F 2>/dev/null || date -u -v-90d +%F)
[ -n "$verified" ] && [ "$(echo "$verified" | tr -d -)" -lt "$(echo "$cutoff" | tr -d -)" ] && fail "verified $verified is over 90 days old"
[ "$(grep -Eo '^## [1-8]\.' "$doc" | tr -d '\n')" = "$(printf '## %d.' 1 2 3 4 5 6 7 8)" ] || fail "sections missing or out of order"
[ "$rc" -eq 0 ] && echo "OK: $doc conforms"; exit "$rc"
```

Invoke it with the **canonical doc's path** when a root pointer exists.
Expected: `OK: <doc> conforms`, exit 0.

Refresh this copy at the next standard bump — the `| head -1` on `verified=`
is load-bearing, as is the calendar round-trip and the future-date check.

Wire it in CI **and** the strongest native check the target already has.
Where nothing binds, say so in §7 rather than naming a check that does not
run.

---

## 8. Structural check against the schema

After a generated (or hand-filled) manifest exists, check it against the
**schema**, not against Neura. Never open the live
`abhirupghosh/platform` `repobox.workspace.yml`. Do not treat a diff against
`crates/repobox/tests/fixtures/neura-workspace/repobox.workspace.yml` as a
pass. The URLs and Xata ids in [configuration.md](configuration.md#workspace-manifest)
are non-copyable.

```sh
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" config schema --workspace --json
REPOBOX_NO_UPDATE_CHECK=1 "$REPOBOX" config validate --json --no-input --repo "$OWNER"
```

Closed checklist:

| Check | Pass if |
|---|---|
| seven required top-level keys (`version`, `workspace`, `members`, `data`, `bindings`, `state`, `secrets`); no unknown keys | `deny_unknown_fields` parse succeeds |
| `"off"` quoted as a value and as a key; `"18"` quoted; `"null"` quoted where the string is meant | YAML 1.1 landmines are quoted |
| every present `state.*.branch` has all nine fields, `provider: xata`, `runtime_role: pepper_app` | validator pin, not a copy of Neura values |
| `state.*.local` uses `host_port` / `container_port` / `command` | retired names absent |
| `secrets.source` is `infisical`; paths match **this** inventory | no copied `/app` `/frontend` `/repobox` unless the inventory has them |
| `stamp_runner` present only if this target can prove a locked editable package; omitted if it will not stamp | no guessed `neura-api` |
| `members[]` match real repos and real `path`s (`.` vs `../sibling`) | no invented member |
| bindings names / `role` / `publishes` / `consumes` match the inventory | no copied Neura binding names |

Schema failures are **findings**. Fix them, or document why this target
cannot satisfy a required field in the consuming doc's §4 with an issue
link. Divergences from Neura **values** are expected; do not "fix toward
Neura". Do not copy Neura hosts, Xata project ids, or Infisical path
conventions into a repo that does not have them — that is fabricating
coordinates, which is unresolvable, not a checklist pass.

A member or relief repo has no generated manifest to check; the check there
is "the owner's `members[]` does / does not name this repo", which is
exactly §1's verdict.

---

## Relief: the repo should not be run

If the inventory says this repo has no stack (no service to start, no state
to branch, not named in any workspace `members[]`), the correct output is
the **relief verdict**, not a fake `repobox.workspace.yml`. Do not run
`init` or `init --workspace`.

Write `TESTING-WITH-REPOBOX.md` still — every repo ships the doc, including
repos repobox cannot run. Silence is not a verdict.

Relief-clause shape ([adoption-standard.md](adoption-standard.md#required-sections-in-order)):

- §1 verdict: `repobox does not run this repo.`
- §2: a **full** decision table over the repo's real top-level packages (or
  the path groups the target's own gates already use). `Primary test path`
  is the repo's existing command, **verbatim** — T5 is never the only path,
  not no test path. Every `repobox` cell reads `not the tool — <what to use>`.
- §3: one line, `none — repobox runs no command here`
- §4: why no manifest declares the repo
- §5: `none`, or `none — repobox reads no credential here; the repo's own credential lanes are in §2`
- §6: **by name**, do not execute `config_not_found`'s suggestion
  `repobox init` — that would write `.repobox.yml` into a repo that refused
  one
- §7 / §8: still present. A `.repobox-pin` bump re-runs **§1** discovery
  against the workspace owner's `members[]` list and re-earns the §1 verdict
  against that owner manifest, **not** the collapsed §3 line. Under relief,
  §3 is one line and is not the executable surface.
- All eight headings still exist, in order
- `.repobox-pin` is still committed (written in [step 6](#6-verify-against-the-committed-pin))
- Discovery commands (`agent-context`, the no-manifest `stack` probes) live
  in **§1**, because the standard collapses §3

If you already wrote a scaffold in step 3 and then reached this verdict,
**delete the scaffold**. A relief repo with a skeleton manifest is a
wrong-surface trap (`config_not_found` vs `workspace_manifest_not_found`)
and a lie in §1.

Worked example: `abhirupghosh/neura-harness`.

---

## Documented unresolvables

Stop. Record the finding in the consuming doc (relief, or §4 with an issue
link). Do not invent YAML to make `stack up --dry-run` go green.

| Unresolvable | Why you cannot proceed | What to emit |
|---|---|---|
| Missing Xata `organization` / `project` (and you need `--branch`) | `state.*.branch` is total; empty or guessed coords fail `validate_xata` or stamp a real provider later | leave `branch:` off; dry-run only modes you can actually resolve; §4 names the missing coords **without** writing them; or relief if the repo should not run |
| No stamp_runner package | `--branch` identity stamps require a locked editable uv package at the confined member root (`crates/repobox/src/stamp.rs:1215-1257`). Implicit fallback is `backend` + `neura-api`. A foreign tree without that package cannot stamp. | omit `stamp_runner`; do not `--branch`; §4 records `identity_stamp_backend_runtime_missing` as the wall |
| Relief | no stack belongs here | [relief path](#relief-the-repo-should-not-be-run) — no manifest, no `init` in any form |
| `.repobox.yml` already present and must stay | `init --workspace` is `wrong_config_surface` | do not mix surfaces; report the conflict; do not delete the project config unless the owner asked |

"The dry-run failed" is not by itself unresolvable. Read `error.code` and
fix the manifest, or classify it into the table above.

---

## What you will not do

- Commit (this program does not `git commit` unless a human asked).
- Add this recipe to `documented_examples.rs`.
- Run `repobox init` or `init --workspace` on a relief or member target, or
  before the step-2 verdict. Bare `init` on a stacks target is the same ban.
- `cargo install` repobox, or trust `repobox` on `PATH` without a `stack --help` probe.
- Stamp `repobox-verified` before `$TARGET/.repobox-pin` exists.
- Open the live `abhirupghosh/platform` `repobox.workspace.yml`, or copy
  URLs / Xata ids / Infisical paths from [configuration.md](configuration.md#workspace-manifest).
- Put secret values, `DATABASE_URL`s, Xata URLs, or login URLs in any file
  this program writes.
- Echo a secret variable, `wc -c` it, or expand `${#VAR}` in the consuming
  doc.
- Fabricate Xata coordinates, a `stamp_runner.package`, or a Neura member
  list in a foreign repo.
- Skip `--dry-run` on the first `stack up`.
- Copy a consuming `TESTING-WITH-REPOBOX.md` wholesale and search-replace the
  repo name. The eight headings are shared; the table rows are not.
- Promise `--hosted`, bare `stack list`, or `--share tailscale` in §1–§3.
- Leave `--repo` pointing at a member clone after the member verdict.

---

## Pointers (this repo)

- [adoption-standard.md](adoption-standard.md) — the consuming doc's contract (1.2.0).
- [r2-convention.md](r2-convention.md) — where a consuming repo's dumps live, and the four lines its §5 must carry once it publishes any. Not yet implemented; do not stamp a repo as supporting dumps.
- [stack-quickstart.md](stack-quickstart.md) — binary acquisition, a worked dry-run, and the loadable nine-field `branch:` example.
- [configuration.md](configuration.md#workspace-manifest) — field reference. Shape only; its Neura URLs and Xata ids are non-copyable.
- [agent-contract.md](agent-contract.md) — exit codes, envelopes, streams. Link it from consuming §6; do not copy the tables.
- `crates/repobox-core/src/workspace.rs` — `WorkspaceConfig`, `validate()`, `validate_xata()`, `discover()`, `StampRunnerConfig`.
- `crates/repobox/src/initialize.rs` — `init --workspace` scaffold and YAML 1.1 quoting (values after `: `, not keys; not re-run on hand edits).
- `crates/repobox/src/stamp.rs` — `resolve_stamp_runner`, locked-editable proof.
