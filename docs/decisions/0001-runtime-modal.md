# ADR 0001: `repobox-runtime-modal` — reserved `--hosted modal` selector, one sandbox per stack


> [!NOTE]
> **2026-09-20 — the dev-login path described below is gone.** The frontend's
> `/api/dev/login` route, its `DEV_LOGIN_*` environment names, and the hosted
> supervisor's `DEV_LOGIN_ENABLED` / `DEV_LOGIN_SECRET` injection were removed
> when password sign-in became the only non-SSO path. `DEV_LOGIN_EMAIL` and
> `DEV_LOGIN_PASSWORD` left the certified secret allowlist (24 names to 22),
> and no stable dev-login secret is derived for a hosted launch any more. The
> text below is kept as the record of what was decided at the time; it no
> longer describes the code.

- **Status:** accepted
- **Date:** 2026-08-28
- **Deciders:** Phase C design panel (synthesized + revised against verifier); orchestrator review (A1–A3); user accepted 2026-08-28; Wave-2 fix train (A5–A9, 2026-08-31)
- **Path:** `docs/decisions/0001-runtime-modal.md`
- **Build:** `CARGO_TARGET_DIR=/tmp/repobox-target-phase-c`
- **Stance:** STANCE A retained and tightened. `--hosted modal` is a reserved runtime selector intercepted after clap parse, never a `BindingMode` value and never a workspace binding named `modal`.

This ADR ports the certified external Modal harness into product as `repobox stack up --hosted modal`. It does **not** modify `/home/abhirup/data/e2e-modal-cert` or `agent-skills`. Infisical values, tokens, `DATABASE_URL`s, Xata URLs, and `dev_login_url` are referred to by **field names only**.

## 1. Context

Phase C is repobox↔Modal convergence: one Modal sandbox per stack, mirroring the certified shape in `/home/abhirup/data/e2e-modal-cert/platform/scripts/` (`MODAL_SANDBOX.md`, `modal_neura_sandbox.py`, `modal_neura_start.sh`, `modal_neura_stop.py`, `modal_neura_verify.py`, `modal_neura_xata.py`).

Dogfood (from a platform worktree; never concurrent launches from one checkout): `repobox stack up --hosted modal`.

Today's surfaces that must fit:

- `crates/repobox/src/cli.rs` `StackUpArgs.hosted: Vec<String>` is a repeatable `--hosted BINDING` flag (`cli.rs` ~335–337, help text currently "Run SERVICE as a hosted sandbox"). `docs/adoption-standard.md` already documents `--hosted <binding>` as P4 deferred; today `--hosted api` fails with `unknown_template_reference` on `{url}` (`docs/stack-quickstart.md`, repobox#61).
- `docs/agent-contract.md` command grammar tree is `stack → up|down|status|url|exec|list|prune|logs|restart`. Global controls text lists `--hosted SERVICE` as a binding-mode flag.
- `crates/repobox-core/src/runtime.rs` `RuntimeDriver` is object-safe (`detect`/`status`/`start`/`stop`/`restart`) and is tested as `Box<dyn RuntimeDriver>`. It has no exec, url, or logs.
- `crates/repobox-process/src/lib.rs` `RuntimeLogStream` **owns** a `tokio::process::Child`; `take_stdout`/`take_stderr` return `ChildStdout`/`ChildStderr`. `RuntimeLogDriver::take_log_stream` returns that struct. Native/compose, `app.rs`, and `supervisor.rs` BufRead that Child.
- `crates/repobox/src/app.rs` `run_stack_process` / `StackProcessOptions` spawn a native child for `stack exec`. Hosted cannot do that.
- `crates/repobox-core/src/workspace.rs` ~777–783 and `crates/repobox/src/stack.rs` ~804 / ~2136 / ~2704: state bindings cannot be `BindingMode::Hosted` (`unreachable!` for hosted state).
- `RepoboxPaths::workspace_state` (`crates/repobox-core/src/paths.rs` ~47–52) already uses XDG via `directories::ProjectDirs`. Stack state lives at `{workspace_state}/stack/state.json` (`stack.rs` `stack_state_path`).
- `docs/schemas/stream-v1.json` envelope is `{schema_version, sequence, timestamp, event, data}`; event names are free strings. `stack-status-v1.json` health enum is `unknown|starting|healthy|unhealthy|not_applicable`. `stack-plan-v1.json` `EnvAssignment` never carries values (`secret: boolean` only). Neither plan nor status sets `additionalProperties: false`, so an additive `runtime` object is legal without a schema_version bump.
- `crates/repobox/src/secrets.rs` already materializes Infisical in-memory (`API_BUNDLE_PATH=/api`, `FRONTEND_BUNDLE_PATH=/frontend`, `TOOLING_BUNDLE_PATH=/repobox`).
- Workspace members (`Cargo.toml`) are core, process, two providers, `repobox-runtime-compose`, `repobox-runtime-native`, and the bin. `docs/architecture.md` already names Modal as a future `RuntimeDriver` adapter.
- Atomic state writes already exist (`crates/repobox-core/src/state.rs` ~122–141): same-dir tempfile, `fsync`, unix mode `0600`, rename.

Certified physics that this product must encode, not rewrite:

1. One sandbox per stack. `Sandbox.create(..., encrypted_ports=[8080, 9000], ...)` (`modal_neura_sandbox.py` ~634–644). nginx `:8080` is the public gateway (`/`, `/api-backend/`, `/api-health`); MinIO `:9000` is a second public tunnel because nginx path-rewrite breaks SigV4 (`MODAL_SANDBOX.md` MinIO split).
2. A sandbox cannot reliably reach its own public tunnel (placement-dependent TCP refusal, platform#725). Loopback for in-sandbox clients; public tunnel for host/browser. Never probe `*.modal.host` from inside and trust it.
3. Tunnel-up ≠ service-up. `Sandbox.create` returns once ports are allocated. Host-side HTTP: **000 and 502 are not-ready; only 200 is ready.** Warm 45–60s; first 200 2–4 min; cold budget 45 min.
4. Image snapshot mutation mid-build aborts the build. Checkout `.modal-neura-sandbox.json` during `add_local_dir(ROOT)` killed 8/12 concurrent launches (platform#791). Records must live outside snapshot scope (XDG).
5. Bake vs boot. Bake is the image object, frozen before `Sandbox.create`. Boot is `start.sh` (secret-dependent config, `bun install`/`uv sync`, nginx bind, loopback health). Do not bake secrets. Literal `.npmrc` `_authToken`/`_auth`/`_password` is refused before create (platform#735).
6. `SECRET_ALLOWLIST` (`modal_neura_sandbox.py` ~74–114) filters Infisical `/api`+`/frontend` before `Secret.from_dict`. `MODAL_TOKEN_ID`/`MODAL_TOKEN_SECRET` (`preprod:/modal`) stay on the host (GBrain `learning-modal-token-infisical-not-in-allowlist`). Railway tokens and Infisical universal-auth never enter the sandbox.
7. Terminate via SDK: `modal.Sandbox.from_id(id).terminate()`. The Modal CLI has **no** `sandbox` subcommand (`modal_neura_stop.py`).
8. Logs live under `/tmp/neura-logs/` (`modal_neura_start.sh` `LOG_DIR`). Exec is `sandbox.exec(...)` then `proc.wait()` / returncode.
9. Xata: a branch this launch created is `owned=true` and deleted on down; a caller-supplied branch is `owned=false` and never deleted. Failed provision after create deletes the owned branch before propagating (`modal_neura_xata.py` `provision_xata_branch` / `cleanup_owned_branch`; stop.py `_xata_from_record` requires `owned is True`). Unreachable backends report `null` + note, never a fake zero.
10. Registry is per-machine today (`~/.neura/sandboxes.db`, platform#792). Phase C matches that honesty in XDG; do not invent a central registry. Stamp `host_id` + TTL so a later global reaper can join without a rewrite. TTL reaper exists but is not driven (platform#716) — `stack prune` must drive it.
11. Records carried `dev_login_url` world-readable (platform#793 / #711). From day one: mode `0600`, delete-on-down, never emit `dev_login_url` in agent JSON.
12. `start.sh` blocks on `/tmp/public-url` (~187–191) and `/tmp/minio-public-url` (~483–491) until the host writes both files. A create that boots `start.sh` before those writes hang the supervisor. MinIO binds `--address :9000` (all interfaces); a `127.0.0.1` bind returns 000 through the tunnel.

## 2. Decision

Ship a new workspace crate `repobox-runtime-modal` that implements object-safe `RuntimeDriver` only, invoked by the existing dogfood argv `repobox stack up --hosted modal`: one Modal sandbox per stack (nginx `:8080` + MinIO `:9000` once the certified image lands), Python sidecar `uv run --with modal`, XDG `0600` records, host-side 000/502-not-ready, allowlisted secrets, SDK terminate, and `stack prune` extended to this machine's records.

`--hosted modal` is a reserved runtime selector stripped after clap parse. It is never `BindingMode::Hosted` and never a silent bind of token `modal`. Bare `stack up --hosted modal` **forces** the compute/data plane (A1): certified-supervisor code bindings become `BindingMode::Local` with `mode_source: guard`; postgres cannot be shared. v1 does not add `--runtime`, does not rewrite clap structs, does not generalize `RuntimeLogStream`, and does not implement `RuntimeLogDriver` for Modal.

`runtime` on plan/status is a typed additive `RequiredNull` field (A2), the same pattern as `image_digest`, regenerated into `docs/schemas/` in PR1. Incrementality is a hard constraint (brief: each PR ≤600 non-test lines). Certified image bake is **not** part of the launch/terminate PR. PR2 creates a stub sandbox (`sleep infinity`, no `add_local_dir`, no `start.sh`). PR4 replaces that stub with the certified bake/boot image, writes both public-url files, and starts host-side readiness — split 4a/4b if that increment exceeds 600 non-test lines (A3).

## 3. Crate boundaries

| Crate | Phase C change |
|---|---|
| **`crates/repobox-runtime-modal`** (new workspace member, next to native/compose) | Owns `ModalRuntime` (`RuntimeDriver` only), sidecar spawn, allowlist constant, record IO, checkout lock, Python sidecar. Layout: `src/lib.rs` (`ModalRuntime`, `HostedRuntimeSelector`, error helpers), `src/driver.rs`, `src/sidecar.rs`, `src/record.rs`, `src/lock.rs`, `src/allowlist.rs`, `src/ready.rs`, `python/modal_sidecar.py`, `python/allowlist.py`, `python/image.py` (certified bake, PR4). |
| **`repobox-core`** | Additive `StackErrorCode` rows, additive `GuardCode::HostedModalForcesLocalCode`, and one typed `runtime: Option<HostedRuntimeInfo>` field on **both** `StackPlan` and `StackStatus` using `RequiredNull` (same additive-null pattern as `image_digest`; regenerate `docs/schemas/stack-plan-v1.json` and `stack-status-v1.json` in PR1; `schema_version` stays 1). `HostedRuntimeInfo` is `{driver, location, sandbox_id, sandbox_name, gateway_url, minio_url}` — ids and URLs are `RequiredNull` optionals, never omitted keys. PR1 dry-run fills `driver=modal` and `location=sandbox` with the four optionals JSON `null`. PR4 fills `sandbox_id`/`sandbox_name` plus https `gateway_url` (`:8080`) and `minio_url` (`:9000`), still no query strings. Plan and status share this type; do not grow a second runtime object. Optional `RepoboxPaths` hosted helper is allowed; no Modal SDK, no Python. `RuntimeDriver` method set **unchanged** so `runtime.rs` object-safety test stays valid. |
| **`repobox-process`** | **Untouched in v1.** `RuntimeLogStream` continues to own a `Child`. `RuntimeLogDriver` / `NativeControlDriver` stay native+compose. Do not introduce `Child \| Hosted`, `RuntimeExecDriver`, or `HostedIoDriver` in this phase (the last is the documented follow-up seam, not v1). |
| **`crates/repobox`** | Depends on the new crate. Surgical `stack.rs`: `extract_hosted_runtime` before `validate_explicit_mode_flags` (~763), hosted dispatch for start/stop/url/logs/exec, prune union. `stack_errors.rs` + `docs/agent-contract.md` + `tests/contract_docs.rs` for new codes. `secrets.rs` stays in the bin crate and is reused, not moved. `cli.rs` clap structs stay (`hosted: Vec<String>`, `ArgAction::Append`); help string and `value_name` name the reserved selector; EXAMPLES gain one line. |
| **`repobox-provider-xata`** | Host-side Xata fork/delete stays here. Sidecar never speaks Xata. |
| **platform harness / agent-skills** | Not modified. Sidecar is a **port of physics**, not a call into `/home/abhirup/data/e2e-modal-cert/platform/scripts`. |

Rejected: implementing Modal inside `repobox-runtime-compose` or the bin; putting Modal types in core; adding exec/logs/url onto `RuntimeDriver`; vendoring the platform harness in place.

## 4. CLI mapping: `--hosted modal` vs `--hosted BINDING`

Keep `StackUpArgs.hosted: Vec<String>` and `action = ArgAction::Append` unchanged so `cli.rs` `stack_up_repeatable_mode_flags_accumulate` (`--hosted search`) still passes.

**Help (not just EXAMPLES).** Update the flag so `--help` is honest — this is a docstring/`value_name` edit, not a clap rewrite:

```
/// Repeatable. Exact token `modal` is a reserved whole-stack runtime selector
/// (stripped after clap parse). Any other value is a binding name and, until
/// P4 railway hosted bindings, fails closed with `hosted_runtime_required`.
#[arg(long, value_name = "BINDING|modal", action = ArgAction::Append)]
pub hosted: Vec<String>,
```

`docs/agent-contract.md` global-controls text notes the same reserved token. The command grammar **tree is unchanged** (still `stack up`). Help EXAMPLES gain one line: `repobox stack up --hosted modal --dry-run --json --no-input`.

After clap parse and **before** `validate_explicit_mode_flags` (`stack.rs` ~763), strip every exact token `modal` as `HostedRuntimeSelector::Modal`. Remaining `--hosted` values are binding names and are then validated as today.

| Argv | Fate |
|---|---|
| `repobox stack up --hosted modal` | Supported dogfood. Whole-stack Modal runtime. |
| `… --hosted modal --dry-run --json --no-input` | Supported. Plan names `runtime.driver=modal` and `runtime.location=sandbox`; no provider/SDK calls. |
| `… --hosted api` (no `modal` token) | Fail closed `hosted_runtime_required` (exit 2). Replaces today's `unknown_template_reference` on `{url}`. P4 railway-per-binding stays deferred. |
| `… --hosted modal --hosted api` | Fail closed `hosted_runtime_mixed_with_bindings`. One sandbox per stack; leftover `--hosted BINDING` is **not** mapped onto `NEURA_MODAL_STACK=frontend\|full` (that axis is Next-only vs full supervisor, not "host only binding X"). |
| Workspace binding named `modal` **plus** `--hosted modal` | Fail closed `hosted_runtime_name_collides_with_binding`. Never silent. A binding named `modal` used with `--local`/`--off` without the reserved `--hosted modal` token is unchanged. |
| `… --hosted modal --share tailscale` | Fail closed `hosted_share_unsupported`. Modal already publishes encrypted tunnels. |
| `… --hosted modal --shared postgres` | Fail closed `hosted_shared_postgres_refused` (explicit). |
| `… --hosted modal` with manifest `postgres.default_mode: shared` | Same refusal. Implicit shared is not a back door (A1). |
| `--local` / `--branch` / `--off` / `--image` | Still parse. Under Modal: local/image **source** means in-sandbox source; ~~`--branch postgres` means host Xata~~ (**superseded, see A4**: refused as `hosted_branch_unsupported`); `--off` still excludes. |

**A4 — `--branch postgres` under `--hosted modal` is refused until Xata provisioning exists (amended 2026-08-30).**
The argv table above accepted `--branch postgres` as "host Xata", but §9's provisioning half was never written: `hosted_db_mode`
maps Branch to `db_mode=xata`, the image bake then skips the entire PostgreSQL install for that mode, nothing forks a Xata branch,
and nothing injects `DATABASE_URL`. The accepted argv therefore baked a **database-less sandbox**. Until §9 lands, the resolved
binding table is checked at plan time and `--branch postgres` under `--hosted modal` fails closed with `hosted_branch_unsupported`
(usage, exit 2) from any source — flag, manifest `default_mode: branch`, or `REPOBOX_*` env selection. `--dry-run` is refused on
the same terms rather than printing a preview of a plan the product will not execute; `stack exec --dry-run` is likewise refused
while a hosted record exists (§5's "`--hosted modal --dry-run` is Supported" is narrowed to plans that can actually run). The
refusal is reversible: `insert_database_url` and its tests are retained for the increment that wires host Xata forking.

**A6 — PR7 as built: hosted exec ships, hosted restart is refused permanently (amended 2026-08-31).**
PR7's `stack exec` landed as specified — sidecar verb `exec`, `sandbox.exec(*argv)` then `proc.wait()`, argv passed as a vector,
the remote returncode carried on `hosted_exec` `{argv_head, returncode}` and on the `result` event's `exit_code`, and used as the
process exit. Five deviations from the written increment, all forced by what Modal and the audit actually provide:

1. **Restart is a refusal, not a deferral.** `modal.Sandbox` exposes create, exec, terminate, and wait — there is no in-place
   restart primitive, and the entrypoint *is* the sandbox, so any "restart" is terminate+create of a **different** sandbox with a
   new id and new tunnels. §13 already rejected that shape. `hosted_restart_unsupported` therefore stays, and its message and
   suggestion were re-scoped from "in-sandbox restart ships with ADR 0001 PR7" to the reason plus the replacement (`stack down` +
   `stack up --hosted modal`, or `stack exec` for the case an agent usually means). Per-service restart *inside* the sandbox
   (`supervisorctl`-style) is not attempted: repobox does not own `scripts/modal_neura_start.sh` and cannot certify its
   process-management contract from here. That remains open for a supervisor-side increment.
2. **`hosted_exec_unsupported` is removed from the catalog**, not repurposed. The code can no longer be emitted by any path, and a
   catalog row nothing can raise is the dead-surface class this fix train exists to remove. Its agent-contract row and its
   `contract_docs` pin are removed with it; the pin that guarded it (a bare `` `stack exec` `` substring) was replaced with pins on
   live behaviour, because a substring pin satisfiable by prose announcing a removal proves nothing.
3. **No host secret bundle is composed for hosted exec**, so remote output is redacted **by shape** rather than against live
   values, through the *same* two-layer classifier `stack logs` and the sidecar stderr tail use (A5, A8). §11 says logs go through
   `SecretRedactor`; on the exec path the host holds no values to build one from, and materializing them would re-create the very
   defect the audit found.
4. **Exec carries its own deadline.** Neither the 300s control budget nor the 45-minute cold-bake budget describes a caller's test
   suite. The remote process gets `Sandbox.exec(timeout=…)` (default 3600s, `REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS`, falling back to
   `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`) so a sidecar this host kills cannot leave the command billing, and the host deadline is
   that budget plus a grace window never larger than the budget itself. The dedicated variable exists because one variable for
   three unrelated budgets meant an operator lowering it to fail a hung bake fast silently capped every hosted test suite.
5. **`stack exec --dry-run` previews instead of refusing.** A4 refused it while hosted exec did not exist. It now emits a receipt
   whose resource is `{command, environment, runtime, argv_head, workdir, executed: false}` and contacts nothing — no sidecar, no
   Modal, no secret store. It does **not** emit the local path's `plan` / `secret_sources` pair, because the hosted path composes
   neither.

**A7 — corrections from the PR7 verification pass (amended 2026-08-31).** Executing the path rather than reading it found six
defects, all of them on failure and redaction edges the increment's own tests did not reach. Recorded here because three of them
change what §10 and §11 promise:

- **Failure envelopes are verb-aware.** `exec` shares `hosted_sidecar_timeout`, `hosted_sidecar_failed`, and
  `hosted_sdk_unavailable` with `stack up`, whose §10 suggestions say "clear the record the failed launch left behind, then retry
  the launch". A failed `exec` leaves nothing behind, so that text destroys a live sandbox and then loops into
  `hosted_stack_active` — the audit's headline class, re-opened. `StackErrorCode::exec_suggestion` carries the exec text and one
  choke point per sidecar entry point (`invoke_with_secret_file_within` for the buffered verbs, `invoke_streaming` for the
  streaming ones) applies it. The catalog suggestion and the documented row still describe the launch path.
- **Interrupts are honoured.** `app::run` already cancels the operation token for every stack verb; the hosted exec path never read
  it, so Ctrl-C was swallowed and the caller waited out the whole command (measured: 20.02s of a 20s command, exit 0).
  `hosted_stack_exec` now selects on the token and answers `operation_interrupted`. The remote command still runs to its own
  deadline, which is what §11's "do not killpg the Python sidecar as a follow-cancel" implies and what the contract now says.
- **Redaction covers the shapes this sandbox actually holds**, and says where it stops. `sk_` (WorkOS/Stripe), `npm_`, `rk_`,
  `glpat-`, and AWS `AKIA`/`ASIA` were missing; `"name": "value"` was invisible to a whitespace tokenizer, so any command printing
  JSON leaked; `Authorization: Bearer <jwt>` matched neither layer. All three are fixed, and the classifier now runs on the whole
  line before the display bound truncates it. The residual exposure — a bare value with no shape, an AWS secret access key, a PEM
  body — is stated in the agent contract rather than implied. A8 records how these merged with A5's own extensions.
- **Output is bounded on both sides.** The host read each line into an unbounded `String`, so one minified-bundle line cost ~3.3×
  its size in RSS and a large enough one was OOM-killed. The host now caps the bytes it buffers per line and the sidecar caps the
  characters it emits, with the sidecar's bound wider than the display bound so the secret classifier still sees a whole line.
- **The sidecar stops guessing.** `normalized_returncode` fabricated exit 1 for an unreadable wait status, which made the
  fail-closed guard unreachable and told an agent its suite had failed; it now returns nothing and the launcher's guard runs. A
  drained stream that died reported `ok: true` with no output, indistinguishable from a command that printed nothing; it now sets
  `output_truncated` and the launcher fails closed. The `except TypeError` workdir fallback silently ran the command somewhere
  other than `/workspace/platform` while every receipt still promised it; support is probed with `inspect.signature`, the fallback
  keeps the directory with an `sh -c 'cd … && exec "$@"'` wrapper that still passes argv as a vector, and the verb echoes the
  directory it used so the launcher can refuse a mismatch.
- **The Python verb has a gate.** Every other test drives a stub that imitates the sidecar, so none of the above was executed by
  CI. `crates/repobox-runtime-modal/tests/python_sidecar_exec.rs` runs the shipped script against a fake `modal` module.

PR7's status half was already delivered by the Wave-1 readiness work (`health_state` from the host HTTP class with post-200 502 as
`unhealthy`, `pid: null` and `detail: in-sandbox process` on in-sandbox rows). Hosted exec deliberately does **not** poll liveness of
its own; any richer `health_state` integration belongs to the readiness/liveness lane.

`--hosted modal` short-circuits native/compose supervisors. No host-local child is spawned for code bindings.

**BindingMode vs compute location.** BindingMode values in the plan remain `local`/`branch`/`shared`/`off`/`image`. They describe *workspace binding mode* (source and data plane), not *where the process runs*. Do **not** report in-sandbox code as `BindingMode::Hosted` (collides with illegal-for-state at `workspace.rs` ~777, `stack.rs` ~2136 / ~2704, and with P4 railway meaning).

**A1 — bare `--hosted modal` forces the compute/data plane.** Manifest defaults are mostly `shared`. Without a guard, a plan can say `api: shared` (preprod) while nginx in the sandbox serves the snapshotted checkout. `stack up --hosted modal` therefore fires a named guard `hosted_modal_forces_local_code` (`GuardCode` additive; `mode_source: guard`):

- Every **code** binding the certified supervisor runs (`web`, `api`, and any other in-sandbox process) is forced to `BindingMode::Local` regardless of manifest default or omitted `--local`. Status: `pid` JSON `null`, `detail` = `in-sandbox process`.
- **postgres** cannot be shared, flag or default: in-sandbox Postgres. Both `--shared postgres` and an implicit manifest `default_mode: shared` fail `hosted_shared_postgres_refused`; `--branch postgres` (host Xata) is **superseded by A4** and fails `hosted_branch_unsupported` until §9 provisioning lands.
- Redis/temporal/minio follow existing guards and run in-sandbox (the certified supervisor already boots them).
- Plan `warnings` includes one row: compute is the Modal sandbox, not this laptop and not live preprod processes.

The hosted fact is still the additive stack-level `runtime` object (`RequiredNull` on `StackPlan`/`StackStatus`): the single `HostedRuntimeInfo` type from §3.

`--runtime` is **not** added in v1. When P4 railway hosted bindings ship, a follow-up ADR decides that grammar; the reserved token `modal` stays reserved regardless.

## 5. Gateway / tunnel URL surfacing through `stack url`

`stack url --json` remains the only agent URL surface (`stack.rs` Url arm today emits `{environment, urls}` from persisted `binding.url`; golden `stack_url.json`).

After tunnels exist (PR4), additive keys on the existing envelope (schema_version stays 1):

- `gateway` — `:8080` tunnel URL, **no query string**
- `tunnels` — map `8080` → https gateway, `9000` → https MinIO, no query
- `runtime` — `{driver: "modal", location: "sandbox", sandbox_id, sandbox_name}`
- `urls.web` = `{gateway}/`
- `urls.api` = `{gateway}/api-backend/`
- `urls.health` = `{gateway}/api-health`
- `urls.minio` = `{9000 tunnel}`

Omit `dev_login_url` entirely from url, status, plan, records, and events. Operators who need dev-login use a future named redacting path, not v1. If a `DEV_LOGIN_SECRET` is generated for in-sandbox e2e bypass, it is `EnvAssignment.secret=true` and the URL is never serialized.

Host writes **both** public URLs into the sandbox via sidecar exec (certified `modal_neura_sandbox.py` ~677–681; `start.sh` blocks on both files):

- `/tmp/public-url` ← `:8080` gateway
- `/tmp/minio-public-url` ← `:9000` presign

Those writes land in the same increment that first boots `start.sh` (PR4). PR2 must not boot `start.sh`.

In-sandbox S3 stays `http://127.0.0.1:9000`; browser presign uses the `:9000` https tunnel. MinIO binds `:9000` all-interfaces (a `127.0.0.1` bind returns 000 through the tunnel). No nginx path-rewrite of MinIO.

Host-side observation uses workspace `reqwest` 0.13 (already a workspace dep), not an in-sandbox curl of `*.modal.host`:

- Stack readiness: GET `{gateway}/api-health` only. Transport failure/timeout → class `000`; Modal proxy miss → `502`; success only → `200`. `000`/`502` emit `hosted_not_ready` and `BindingHealth::starting`; only `200` emits `hosted_ready` and `healthy`. After the first `200`, a later `502` is `unhealthy`, not `starting`.
- Browser-leg MinIO gate: host GET `{minio_url}/minio/health/ready` (certified `modal_neura_verify.py` `check_minio_presign_endpoint`). In-sandbox loopback `/minio/health/ready` stays supervisor-side in `start.sh`.

Warm expect 45–60s; cold budget 45 min (internal, no new CLI flag). Timeout → `hosted_not_ready_timeout`. Never treat `Sandbox.create` return or the first tunnel URL as ready.

`stack status --json` uses the same `HostedRuntimeInfo` as the plan (`runtime` on `StackStatus`). After PR4 the optionals are populated; before tunnels they stay JSON `null`. Binding `url` fields get the gateway, not per-process loopback. Do not invent a second status-only runtime shape.

## 6. Image strategy (bake vs boot; snapshot-mutation abort)

Sidecar owns the certified bake/boot split, driven by JSON from Rust (`repo_root`, `frontend_root`, `db_mode`, `stack=full`). The image object is **immutable** once `Sandbox.create` is called. Never mutate layers after create starts the build. Never bake secrets.

**PR2 stub image (lifecycle only, no checkout snapshot):**

- `debian_slim(python 3.12)`
- entrypoint `sleep infinity` (or `bash -c 'exec sleep infinity'`)
- empty `Secret.from_dict`
- no `encrypted_ports` (or unused)
- **no** `add_local_dir`, **no** `start.sh`, **no** `IGNORE_PATTERNS`
- `stack up --hosted modal --detach` returns after reservation + create + 0600 record. It does **not** wait for `hosted_ready` (that event does not exist yet) and cannot hang on `/tmp/public-url`.

**PR4 certified bake** (assembled fully before `Sandbox.create`, ported from `modal_neura_sandbox.py` ~200–279):

- `debian_slim(python 3.12)`
- apt: bash, build-essential, ca-certificates, curl, git, gnupg, lsb-release, nginx, openssl, redis-server, sed, procps, unzip, libmagic1
- optional PGDG `postgresql-18` + pgvector **only when `db_mode != xata`**
- MinIO server + `mc`; Temporal CLI; Node 22, bun, uv
- `add_local_dir(ROOT)` + `add_local_dir(FRONTEND_ROOT)` with `IGNORE_PATTERNS` (harness list plus `**/.modal-neura-sandbox*.json` as defense in depth — product records are XDG, but a stray checkout file must never enter a layer)
- `add_local_file` of `start.sh` and gate SQL
- entrypoint becomes `bash /workspace/start.sh`
- `encrypted_ports=[8080, 9000]`
- immediately after tunnels exist, host exec writes `/tmp/public-url` and `/tmp/minio-public-url` so `start.sh` can proceed

**Boot** (`start.sh`): secrets already in env via `Secret.from_dict`; `bun install` / `uv sync`; nginx `:8080`; MinIO `--address :9000`; loopback health; block on `/tmp/public-url` and `/tmp/minio-public-url`.

Refuse launch if frontend `.npmrc` has literal `_authToken`/`_auth`/`_password` (host-side, before create; platform#735). Env-ref form `${NPM_TOKEN}` is the only accepted credential shape.

Frontend root cascade: `NEURA_MODAL_FRONTEND_ROOT`, else workspace member path, else sibling `neura-frontend`. Dogfood frontend snapshot source is the shared read-only `/home/abhirup/data/e2e-modal-cert/neura-frontend`.

`start.sh` is a neura-checkout artifact. Launching the certified image from a non-neura workspace fails `hosted_start_script_missing`.

v1 stack is **full** (frontend+api+in-sandbox redis/minio/temporal, optional Xata). Do not expose `NEURA_MODAL_STACK=frontend` via leftover `--hosted BINDING`. A pre-built GHCR image is not v1 (would skip certified `add_local_dir` physics).

**Checkout lock (stolen from the high-physics loser, encodes #791 rather than documenting it):** an XDG lock keyed by the realpath fingerprint of the launching checkout forbids concurrent launches from one worktree (`hosted_checkout_lock_held`). Distinct wt-7 / wt-8 are distinct checkouts and may run in parallel. Record location is not the #791 failure mode; dirty writes during `add_local_dir` still are. The lock ships in PR2 even though PR2 does not snapshot the checkout — the lock is cheap and must exist before the first `add_local_dir`.

`hosted_image` reports `{cache_hit: bool, db_mode, stack}` only — no layer contents. Emitted from PR4, when a real image exists.

## 7. Secret materialization

Reuse `crates/repobox/src/secrets.rs` to materialize Infisical `/api` and `/frontend` in-memory (project `neura-k-evu`, env `preprod`). Overlay the certified `SECRET_ALLOWLIST` copied as a **Rust + Python constant pair with an equality test**. The set is the exact 23 names from `modal_neura_sandbox.py` ~74–114, not a shorthand:

```
WORKOS_API_KEY
WORKOS_CLIENT_ID
WORKOS_WEBHOOK_SECRET
WORKOS_SSO_REDIRECT_URI
WORKOS_SSO_PROVIDERS
SESSION_COOKIE_PASSWORD
INVITATION_TOKEN_HMAC_KEY
SEED_TOKEN_HMAC_KEY
BILLING_DEK_MASTER_KEY
SALESFORCE_OAUTH_STATE_HMAC_KEY
WORKOS_COOKIE_NAME
WORKOS_COOKIE_PASSWORD
NEXT_PUBLIC_WORKOS_REDIRECT_URI
PEPPER_API_URL
NEURA_API_BASE_URL
DEV_LOGIN_EMAIL
DEV_LOGIN_PASSWORD
E2E_TEST_EMAIL
E2E_TEST_PASSWORD
E2E_TEST_ORG_ID
HARNESS_REPO_TOKEN
GITHUB_TOKEN
NPM_TOKEN
```

The equality test compares sorted JSON of the Rust set to `python/allowlist.py` `SECRET_ALLOWLIST`. Drift is a test failure, not a review comment.

Pass the post-allowlist map to the sidecar via a `0600` XDG tempfile (path in env `REPOBOX_MODAL_SECRET_FILE`), **never argv**. Sidecar reads, injects `modal.Secret.from_dict`, unlinks.

Host-only (never in `from_dict`, records, events, plan values, or sidecar stdin JSON):

- `MODAL_TOKEN_ID` / `MODAL_TOKEN_SECRET` from `preprod:/modal` (already in env via `infisical run`; inherited by the sidecar process)
- `XATA_ORG_API_KEY` from `/repobox` for host Xata provision only

Defense-in-depth deny-list even if present in a bundle: `MODAL_TOKEN_ID`, `MODAL_TOKEN_SECRET`, `INFISICAL_UNIVERSAL_AUTH_CLIENT_ID`, `INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET`, `INFISICAL_CLIENT_ID`, `INFISICAL_CLIENT_SECRET`, `INFISICAL_TOKEN`, `RAILWAY_*`, `XATA_ORG_API_KEY`.

A provisioned `DATABASE_URL` (pepper_app role after host Xata fork) **may** enter `from_dict` so the sandbox can connect; the org key never does. Values never go to stdout, records, or events.

Plan `EnvAssignment`: names / layer / provenance / `secret: true` only. `hosted_secret_plan` lists allowlisted **names** and a count — never values. Logs run through `SecretRedactor` (`crates/repobox-core/src/redaction.rs`) before `hosted_log`.

Rejected: injecting control-plane tokens into the sandbox; passing secrets on sidecar argv; baking `.npmrc` `_authToken` literals; `gh secret set`; putting Railway or Infisical universal-auth in `from_dict`.

## 8. Per-launch state records

Never write under the git checkout. Never write `ROOT/.modal-neura-sandbox.json`. Never use `~/.neura/sandboxes.db` as the product registry.

Canonical per-launch record:

```
{RepoboxPaths::workspace_state(workspace_id, env)}/hosted/modal/{launch_id}.json
```

Machine index pointer (so prune can scan without enumerating every workspace; lands with prune in PR6):

```
{state_dir}/hosted/modal/index/{launch_id}.json
```

Checkout lock (not a launch record; PR2):

```
{state_dir}/hosted/modal/locks/{checkout_fingerprint}
```

Atomic write matches `crates/repobox-core/src/state.rs` ~122–141: same-dir tempfile, `fsync`, unix mode `0600`, rename. `0600` ships in the launch/record PR (PR2), **not** delayed until the TTL PR (platform#793).

Delete both record files on successful down. Release the checkout lock on down, on failed create, and on a launch whose sandbox the control plane **proved** exited (platform#250: the readiness gate runs after the lock is retained, so an exited sandbox used to deadlock the checkout behind a `hosted_checkout_lock_held` whose own recovery was a teardown of a launch with nothing left to run). A readiness *timeout* keeps the lock: an unobserved sandbox may still be live and billing, and releasing there would permit a second concurrent launch from one checkout, which §8 forbids.

Contents are secret-free: `schema_version`, `sandbox_id`, `sandbox_name`, `workspace_id`, `environment`, `host_id` (hash of `/etc/machine-id` or hostname), `launched_at`, `expires_at`, ttl/idle seconds, `provider=modal`, tunnels (8080/9000 https only, no query; empty until PR4), `xata {branch_id, branch_name, owned}` with **no URLs**, `image {cache_hit, id}` with no layer contents. No `DATABASE_URL`, no Xata URLs, no tokens, no `dev_login_url`.

`host_id` is machine-wide. It is a tag and a later-reaper join key, **not** terminate authority (see §9).

**Pre-create reservation:** write name + `launch_id` (and tags that will be applied) **before** `Sandbox.create`; fill `sandbox_id` after. On failure delete the reservation and owned Xata before propagating. This is stronger than keying records on `sandbox_id` after create returns.

Phase C registry is this machine's XDG set. Audit/status/prune never claim global cleanliness.

## 9. TTL + reap integration with `stack prune`

Stamp `expires_at = launched_at + timeout` (default 6h) and idle timeout (default 2h), matching `Sandbox.create` in `modal_neura_sandbox.py`. Pass those timeouts to `Sandbox.create` from PR2 (they cannot be changed after create). No new CLI flag.

Extend existing `stack prune --older-than DURATION` (`cli.rs` `StackPruneArgs` + global `--yes` / `--dry-run`). Prefer extending prune over a new verb. Confirmation gate is the existing `--yes`.

Union this machine's hosted records with existing Xata `select_prune_candidates` (`stack.rs` ~6793). `identity.rs` `rbx-` namespace remains the prune identity for provider branches.

- `--dry-run` emits `hosted_reap_planned` and **never** calls terminate. Existing Xata `prune_*` events stay stable.
- `--yes`: for each **local reservation** older than TTL (or whose Modal id is gone): sidecar `from_id` / `list`; if live, SDK `Sandbox.from_id(id).terminate()` then delete record and owned Xata; if already gone, `hosted_reaped` + delete record (drives platform#716). Do not mark records down without SDK terminate when `from_id` still exists.
- `Sandbox.list()` filtered by tags `{purpose=repobox-hosted, host_id=this}` is a **recovery hint only**. Terminate iff a matching local reservation/index row exists (including a pre-create reservation whose process died). Never terminate a listed sandbox merely because its tags match this `host_id`. `host_id` is machine-wide: two workspaces on one laptop share it; the reservation `launch_id` is the discriminator. Host B is not host A's orphans (shared org token, platform#792).
- Unreachable Modal or Xata listings report `null` + note, never a fake zero.
- Owned Xata (`owned=true`) deleted on down/reap/failed-provision. Caller-supplied (`owned=false`) never deleted. Failed create after a branch exists deletes the owned branch before propagating. If Infisical `/repobox` is down at teardown, surface `xata_cleanup_failed` without hiding a live Modal id.

**A9 — how PR6 shipped, and where it departs from §9/§15 (amended 2026-08-31).**

- **No machine index.** §8 reserved `{state_dir}/hosted/modal/index/{launch_id}.json` so prune could scan
  without enumerating every workspace. It was not built. An index is a second source of truth for the
  same fact, and a stale or missing entry makes the reap miss a record — fail-*open*, which is precisely
  the failure a billing backstop cannot have. Prune instead walks
  `workspaces/<id>/<environment>/hosted/modal` directly, through the same `walk_hosted_records` the
  Wave-1 orphaned-bundle sweep now reads ownership from: one walker, one fail-closed semantic
  (un-enumerable tree ⇒ classify nothing, reap nothing, report `null`). The index's stated motive was
  scan cost, which does not bind at per-machine scale; revisit it only with a measurement.
- **No standalone `Sandbox.list()` recovery verb.** §9 and §15 describe a list sweep filtered by
  `purpose=repobox-hosted` AND `host_id=this` AND a local reservation row. The third conjunct makes the
  first two redundant: a record is required either way, and the sidecar's existing `recover_sandbox_id`
  ladder (`Sandbox.list()` by name, then `Sandbox.from_name`) already resolves a *recorded* name into an
  id. Terminating on a tag match alone remains forbidden, and is now structurally impossible: the reap
  iterates records, never a listing.
- **`owned_xata` is always `false`, and `xata_cleanup_failed` is not emitted by the reap.** A4 refuses
  `--branch postgres` under `--hosted modal` until host Xata provisioning exists, so no hosted record
  owns a branch to delete. The field is still reported (§10 pins it) so a reader can tell "owns no
  branch" from "not reported". Wiring the code, and the `xata_cleanup_failed` row, belongs to the
  increment that writes provisioning — a catalog entry nothing can emit is dead contract.
- **`--older-than` vs `expires_at`.** §9 says "older than TTL" without saying which wins. Decision: the
  record's own expiry governs alone, because it *is* the timeout handed to `Sandbox.create`;
  `--older-than` is the floor only for a record that names no readable expiry at all. So
  `stack prune --older-than 0h` cannot end a sandbox inside its TTL — that stays `stack down`'s job —
  and a long floor cannot spare a record its own expiry condemns. "Its own expiry" is `expires_at`, or
  `launched_at + ttl_seconds` when `expires_at` cannot be read: §8 writes the two together to describe
  the same timeout, and without the fallback the lenient decode that exists to survive schema drift was
  itself the thing that dropped a seconds-old launch onto the floor, where `--older-than 0h` ended it.
  A record that names neither is still floored, and `expired_by_floor` is reported under its own name
  precisely because it is the one selection whose subject's remaining TTL is unknown.
- **`--older-than` is required to reach the hosted half.** `stack prune` has always required it and the
  Xata half still does, so the backstop is unreachable without a duration even though the floor now
  governs almost nothing. Defaulting it silently would make one flag mean two different things
  depending on which half you were reading; the help, the contract, and the changelog say instead that
  `--older-than 0h` is how you ask for "each record's own TTL, nothing more".
- **Records gained `checkout_lock: {fingerprint, nonce}`** (additive, `serde(default)`, secret-free,
  written at reservation time). Locks are checkout-scoped and records are workspace+environment scoped,
  so without it a machine-wide reap could only have matched locks by *environment* — which two checkouts
  on one laptop share. Release goes through `CheckoutLock::release_recorded`, which delegates to the
  same nonce-checked `remove_if_mine` critical section `release` and `Drop` use: one removal path, and an
  unresolvable reference touches nothing.
- **Asymmetric failure policy.** A record with a proven `sandbox_id` whose terminate failed keeps both
  record and lock (§9: do not mark a record down without an SDK terminate when `from_id` still exists —
  the id is the next prune's handle). An expired record with no proven id is cleared once the recovery
  ladder has actually run against it and found nothing: past its own TTL Modal has already expired it,
  and keeping it would wedge its checkout forever, which is the deadlock the 2026-08-30 audit
  reproduced. What could not be proven is reported, never dressed up as a kill. The exception is a
  terminate that never reached Modal — `hosted_sdk_unavailable`, `hosted_sidecar_timeout`, a missing or
  unrunnable sidecar — which keeps its record and lock whether or not the id was proven: no ladder ran,
  nothing was observed, and clearing every expired reservation on the machine off the back of a broken
  local toolchain would be a mass deletion justified by evidence that was never gathered. That is why
  `terminate_recorded` returns the error **code** alongside the bounded reason; flattening it to a
  string made a missing `uv` indistinguishable from Modal answering "no such sandbox".
- **The reap streams per record, not per pass.** `hosted_reaped` is emitted the moment one record's
  outcome is known and before the next is touched, and the loop checks the operation's cancellation
  between records. Batching the events until the loop finished meant an interrupted prune had already
  terminated sandboxes and deleted their records while reporting none of them — the one class of event
  a billing backstop cannot lose — and each terminate can sit on the sidecar's 300s control deadline,
  so `Ctrl-C` has to be able to land between records. A pass that stops early reports how many selected
  records it never examined.
- **A failure to determine is not an absence.** Review found the reap's own inversion: an expired reservation
  names only a sandbox name, so the sidecar's ladder is the only source of truth about it, and a *lookup*
  failure arrived under the same `hosted_sidecar_failed` code as "the ladder ran and found nothing". The
  record was therefore deleted on both — destroying the only handle to a sandbox that may still be running
  and billing, which is the orphan class this reap exists to back-stop, produced by the reap. The sidecar now
  distinguishes the two: a ladder that ran against a **readable** inventory and found the name in neither
  `Sandbox.list()` nor the name index fails as `sandbox_absent` (new catalog code `hosted_sandbox_absent`),
  and every other shape keeps its code. Only proven absence deletes; everything else keeps the record and its
  lock, reports the code and reason per record, and is retried by the next pass. This is the same rule the
  Wave-1 orphaned-bundle sweep encodes — a directory it cannot enumerate is *nothing to reap*, never *nothing
  there* — and stating it once in `TerminateFailure::proves_absence` let the older
  `proves_nothing_about_modal` classifier go: a local toolchain failure cannot prove absence either, so it
  was a special case of the general rule rather than a rule of its own.

- **Increment size overruns §15's ≤600.** The reap landed at 509 non-comment, non-test code lines and
  then took an adversarial review whose findings — gating the divert on the refusal's meaning, running
  the backstop before a credential refusal, streaming per record, keeping records a broken toolchain
  could say nothing about, and deriving the expiry that makes the TTL promise true — added 151 more, for
  660 (1,103 raw non-test lines including doc comments). Flagged rather than trimmed: every line of the
  overrun is a correctness fix for a billing backstop, and splitting it into a follow-up would ship the
  known-wrong version first. §15's cap is a review-load heuristic, not a safety property.
- **Prune reachability.** `stack prune` resolved Xata coordinates before anything else, so a hosted-only
  workspace (no `state.postgres.branch`) refused outright and could never reach the machine-wide reap.
  A refusal that means *no Xata registry is configured here* — `config_not_found`,
  `workspace_branch_xata_invalid`, `provider_operation_unsupported` — now diverts to a hosted-only
  prune **when this machine holds hosted records**, reporting the Xata half as `null` plus the refusal
  code (§9's "unreachable backends `null` + note, never a fake zero"). The gate is on the refusal's
  code, not on which call raised it: `RemoteRegistryContext::load` also reports a malformed manifest and
  an unparseable project config, and diverting on position turned those into exit 0. A refusal that
  means *a configured registry could not be read* — a broken manifest, a credential that will not load
  — is still raised as itself, but a credential refusal now runs the machine-wide reap first and raises
  the refusal after it, because refusing before the backstop ran is exactly the shape the audit
  reproduced (`--older-than 1s --dry-run` failing at `xata_api_key_missing` without considering a single
  hosted record).
- **Prune reachability, corrected (#276).** The divert above was conditioned on *this machine holding a
  hosted record*, and `stack list --remote` was later given the same configuration divert with no such
  condition. The two surfaces then answered one posture differently: on a checkout with no manifest the
  listing exited 0 and named the Xata surface skipped with `config_not_found`, while the prune exited 3
  and reaped nothing — found by the platform v0.3.1 pin-bump lane. A machine with no hosted record is a
  *complete* answer to the question a reap asks — nothing here is billing — and refusing it made a
  per-provider rule apply per-surface. Both surfaces now answer that posture identically
  whenever a Modal credential is resolvable. Two asymmetries stay, and are the point rather than an
  oversight. Without a Modal credential the listing has nothing to show and refuses, while the prune
  reaps anyway — this section's whole premise is that a hosted-only workspace must reach the
  machine-wide backstop, and the 13 reap proofs run under exactly that posture. And the fail-closed rule
  is unchanged: a state tree that could not be *enumerated* is not an empty one, so the prune still
  raises the Xata refusal there rather than reporting a pass that inspected nothing.

## 10. JSONL event contract additions

Additive events under the existing stream-v1 envelope. `schema_version` stays `1`. Event names are free strings. Documented in `docs/agent-contract.md` and pinned by `crates/repobox/tests/contract_docs.rs`. Data never includes secret values, query strings, `DATABASE_URL`, Xata URLs, layer contents, or `dev_login_url`.

| Event | `data` (secret-free) | First PR |
|---|---|---|
| `hosted_runtime` | `{provider: modal, sandbox_id, sandbox_name, workspace_id, host_id}` | PR2 |
| `hosted_record_written` | `{path_basename, launch_id, mode: 0600}` | PR2 |
| `hosted_record_deleted` | `{launch_id}` | PR2 |
| `hosted_checkout_lock` | `{held: bool}` — no checkout path secrets | PR2 |
| `hosted_secret_plan` | `{allowlisted_names, count}` — no values | PR3 |
| `hosted_image` | `{cache_hit: bool, db_mode, stack}` | PR4 |
| `hosted_tunnel` | `{port: 8080\|9000, role: gateway\|minio_presign, url: https without query}` | PR4 |
| `hosted_not_ready` | `{path: /api-health, http_class: 000\|502, attempt}` | PR4 |
| `hosted_ready` | `{path: /api-health, http_class: 200}` | PR4 |
| `hosted_log` | `{binding, stream, line}` after `SecretRedactor` | PR5 |
| `hosted_exec` | `{argv_head, returncode}` — no env | PR7 |
| `hosted_reap_planned` | `{sandbox_id, reason, owned_xata: bool, launch_id, sandbox_name, environment, expires_at, proven: bool}` | PR6 |
| `hosted_reaped` | `{sandbox_id, already_gone: bool, launch_id, record_deleted: bool, lock_release, unproven}` | PR6 |

Do not overload `prune_deleted` for Modal. Existing Xata prune events remain.

New `StackErrorCode` rows (exit 2 unless noted), each with an agent-contract table row + `contract_docs.rs` pin. Codes used by PR1 parse/plan land in PR1; the rest land with the increment that can emit them:

- `hosted_runtime_required` (PR1)
- `hosted_runtime_mixed_with_bindings` (PR1)
- `hosted_runtime_name_collides_with_binding` (PR1)
- `hosted_share_unsupported` (PR1)
- `hosted_shared_postgres_refused` (PR1; flag **and** implicit manifest shared)
- Guard `hosted_modal_forces_local_code` (PR1; `GuardCode` additive, `mode_source: guard`)
- `hosted_sdk_unavailable` (uv/python/modal missing — named error, not a hang) (PR2)
- `hosted_checkout_lock_held` (PR2)
- `hosted_record_permission` (PR2)
- `hosted_secret_not_allowlisted` (PR3)
- `hosted_npmrc_literal_credential` (PR3)
- `hosted_start_script_missing` (PR4)
- `hosted_not_ready_timeout` (PR4)
- `hosted_restart_unsupported` (PR7; **permanent**, see A6 — not a placeholder)
- `xata_cleanup_failed` (must not hide a live Modal id) (PR6 / Xata teardown)

## 11. Trait extensions (RuntimeDriver / RuntimeLogDriver / exec)

**Decision: keep Modal logs and exec out of `RuntimeLogDriver` / `RuntimeLogStream` in v1.**

- `ModalRuntime` implements core `RuntimeDriver` only: `name() = "modal"`, `instance() = sandbox_name`. `detect`/`status`/`start`/`stop` as below. `restart()` returns `hosted_restart_unsupported` (exit 2) — v1 is **not** terminate+create of the same identity. **A6 makes this permanent rather than deferred:** Modal exposes no in-place restart to implement.
- `status()` is host-side record ⋈ last HTTP class, never a self-tunnel probe. `RuntimeServiceStatus.instance` may carry `sandbox_name` (already additive).
- `start()` always results in a detached Modal sandbox. The CLI may wait for `hosted_ready` then return **from PR4 onward**; `--detach` does not change the sandbox (it is already detached). PR2 `start()` returns after create+record.
- `stop()` sidecar terminate + delete-on-down + owned Xata.
- Object-safety test in `runtime.rs` remains valid because the method set is unchanged. Do **not** add exec/url/logs onto `RuntimeDriver`.
- `RuntimeLogStream` / `RuntimeLogDriver` / `ManagedRuntimeChild` stay Native+Compose only. Do not wrap a dummy Child. Do not killpg the Python sidecar as a follow-cancel (that would not cancel `sandbox.exec` and could kill the wrong process).
- `stack.rs` Logs/Exec arms branch on hosted-record presence and call **inherent** `ModalRuntime` methods (not trait methods). Follow interrupt cancels the remote exec, not the sandbox.
- Hosted `stack exec -- CMD` does **not** call `app.rs` `run_stack_process` / `StackProcessOptions`. Sidecar verb `exec`: `sandbox.exec(*argv)` then `proc.wait()`; propagate that returncode as the process exit (Phase A parity; Phase A merges first). Shared-postgres migration refusal stays in effect, but hosted+shared postgres is already refused at parse.
- `NativeControlDriver` is not implemented for Modal.

Follow-up (consequences, not v1): a later increment may add a parallel `HostedIoDriver` in `repobox-process` without rewriting `RuntimeLogStream` into `Child|Hosted`. That is the allowed parallel-type option; it is deferred so PR5 stays ≤600 lines.

Logs follow: sidecar `logs` runs `sandbox.exec tail -F /tmp/neura-logs/{supervisor\|api\|frontend\|nginx\|frontend-build}.log`. `--follow` is one exact binding, matching current native/compose follow exclusivity. Copy sidecar stdout to `hosted_log` after `SecretRedactor`.

## 12. SDK invocation

Python sidecar only, shipped in the crate, invoked:

```
uv run --with modal --python 3.12 {crate}/python/modal_sidecar.py <verb>
```

JSON request on stdin (or `REPOBOX_MODAL_SECRET_FILE`); JSONL on stdout. Control-plane tokens inherited from host env, never stdin JSON, never argv. Fail `hosted_sdk_unavailable` if `uv` is missing.

Verbs: `reserve`, `create`, `terminate`, `list`, `exec`, `logs`, `poll`, `tunnels`, `status`. (`poll` is A5; see §17.)

PR2 `create` is the stub image in §6. PR4 `create` ports certified `Sandbox.create("bash", "/workspace/start.sh", image, secrets, encrypted_ports=[8080, 9000], timeout/idle, cpu=4, memory=8192, name, tags)`. Tags: `purpose=repobox-hosted`, `workspace_id`, `host_id`, `environment`.

`terminate` is exclusively `modal.Sandbox.from_id(id).terminate()`.

App name is **`repobox-hosted`** (`App.lookup("repobox-hosted", create_if_missing=True)`), distinct from the harness `neura-agent-verification-smoke`. Sharing the harness app would mix `Sandbox.list` / billing with cert launches.

Host-side HTTP (readiness + MinIO presign gate) is Rust `reqwest`, not the sidecar. Rust never speaks Modal HTTP. Xata create/delete uses existing Rust provider, not `modal_neura_xata.py` in-place (physics ported).

Rejected: a Rust Modal HTTP control-plane client (would re-spec bake/boot/tunnels/exec and drift); PyO3 in-process; shelling out to a `modal` CLI `sandbox` subcommand that does not exist.

## 13. Alternatives considered

Each rejected with a reason; union of judge `must_drop` is binding.

| Rejected | Why |
|---|---|
| Canonical new `--runtime modal` (dogfood as alias only) | Extra clap the brief did not require. Prescribed invocation is `stack up --hosted modal`. Revisit only in a P4 follow-up ADR. |
| Clap wholesale rewrite of `--hosted` | Exceeds ~600-line PR budget; breaks existing tests. Help/`value_name` edit is in scope; struct/action rewrite is not. |
| Silently treating token `modal` as `BindingMode::Hosted` | Silent misparse; a workspace binding named `modal` must fail closed. |
| `--hosted api` meaning "host only api in its own sandbox" | Violates one-sandbox-per-stack. |
| Mapping leftover `--hosted BINDING` onto `NEURA_MODAL_STACK=frontend\|full` | Inverts the certified axis (Next-only vs full supervisor, not per-binding api). Whole-stack is the dogfood. |
| Reporting in-sandbox code as `BindingMode::Hosted` | Collides with illegal-for-state (`workspace.rs` ~777, `stack.rs` ~2704) and P4 railway meaning. Location is `runtime.location=sandbox`. |
| One sandbox per hosted binding | Not certified physics. |
| Running compose/native on the host in parallel with Modal | Two supervisors, split brain. |
| Generalizing `RuntimeLogStream` into `Child\|Hosted` (or killpg on the sidecar) | Blows native/compose/`app.rs`/`supervisor.rs` past 600 lines. `take_stdout` is `ChildStdout` today. |
| Adding exec/logs/url onto `RuntimeDriver` | Breaks object-safety surface and FakeDriver tests. |
| Implementing `RuntimeLogDriver` for Modal by wrapping a dummy Child | Pretends a sidecar Child is a Modal follow-stream. |
| v1 restart as terminate+create of the same identity | Extra surface; can strand. Named `hosted_restart_unsupported`. |
| Sharing harness `APP_NAME` `neura-agent-verification-smoke` | Mixes `Sandbox.list` / billing with cert launches. Product app is `repobox-hosted`. |
| Checkout `.modal-neura-sandbox.json` | platform#791. |
| `~/.neura/sandboxes.db` as product registry | Admin CLI; per-machine but wrong product (platform#792). |
| Central multi-host registry as a v1 blocker | Brief forbids inventing one this phase. Stamp `host_id`+TTL instead. |
| Delaying `0600` atomic writes until the TTL PR | platform#793 wants `0600` from day one of records. |
| In-sandbox curl of `*.modal.host` as readiness or MinIO-presign gate | platform#725. |
| Treating `Sandbox.create` / first tunnel URL / HTTP 502 as ready | Tunnel-up ≠ service-up. |
| Control-plane / Infisical UA / Railway tokens in `Secret.from_dict` or argv | Launcher-only. |
| Emitting `dev_login_url`, query secrets, `DATABASE_URL`, or Xata URLs in agent JSON | platform#793/#711; agents log the envelope. |
| Rust Modal HTTP client or `modal` CLI sandbox subcommand | Unofficial / does not exist; would skip certified bake/boot. |
| Reaping live sandboxes this machine did not record; fake-zero when `list()` is unreachable | Shared org token; host B is not host A's orphans. `host_id` tag is not terminate authority. |
| Deleting caller-supplied Xata branches | `owned` must be exactly `True`. |
| Baking secrets or `.npmrc` literals; mutating image after create | Layer leak / snapshot abort. |
| PR2 bundling certified bake + sidecar create/terminate + XDG records + checkout lock + stack.rs start/stop | Exceeds the brief's ≤600 non-test-line cap. Bake/`start.sh`/`encrypted_ports` move to PR4. |
| Booting checkout `start.sh` in PR2 | `start.sh` blocks on `/tmp/public-url` until PR4 writes it. |
| Big-bang PR | Phase fails by big-bang. |
| Modifying the platform harness or agent-skills | Brief: port FROM, do not rewrite. Wrap is docs-only last. |

## 14. Consequences

**Positive**

- One command from a platform worktree yields a reachable gateway, streamed logs, exec-with-exit-codes, and clean teardown with zero Modal/Xata orphans on **this host**, twice, including parallel wt-7+wt-8.
- #791 / #793 / #716 / #792 / #725 / #735 are encoded, not rediscovered.
- Existing `--hosted SERVICE` fails closed with a named code until a runtime is selected (honest P4 placeholder). `--help` names the reserved selector.
- Distinct Modal app `repobox-hosted` isolates product launches from cert harness billing/list.
- `RuntimeDriver` stays object-safe; native/compose log ownership is undisturbed.
- Each product PR has a named non-test cap and a "must not" list, so bake cannot sneak back into the lifecycle PR.

**Negative**

- Host needs `uv` + network; missing → `hosted_sdk_unavailable`, not a hang.
- Per-machine prune will not clean another host's sandboxes sharing the org token. Docs must not claim global cleanliness.
- Cold image + bun/uv boot can take minutes (budget 45 min). Agents that treat tunnel allocation or HTTP 502 as failure will race unless they follow `hosted_not_ready`.
- Two launches from one checkout remain forbidden (checkout lock); record location is not a substitute for that lock.
- `start.sh` remains a neura-checkout artifact; non-neura workspaces get `hosted_start_script_missing`.
- Not generalizing `RuntimeLogStream` now means a later log-follow refactor. The documented follow-up is a parallel `HostedIoDriver`, not a `Child|Hosted` enum.
- Owned Xata delete depends on Infisical `/repobox` still working at down time.
- Future P4 `--hosted SERVICE` railway meaning must keep reserved token `modal`; mixed grammar is the long-term footgun.
- Sidecar stdout may carry secrets from app logs; `SecretRedactor` on `hosted_log` is a shipping gate.
- Reservation-vs-create crash window can still strand a sandbox until prune sweep; tags+index must be written before create returns.
- PR2 dogfood is create+terminate of a stub sandbox, not a reachable gateway. Gateway dogfood starts at PR4.
- BindingMode `local` plus `runtime.location=sandbox` needs the status `detail`/`pid=null` fields or agents will still read it as host-local.

**Neutral**

- `neura-admin sandbox` / modal-sandbox skill wrap is **docs-only** in the last increment (brief already says docs, not code). Harness and agent-skills are not modified.
- Default DB is in-sandbox postgres (harness default). ~~`--branch postgres` selects Xata fork~~ — **superseded by A4** until §9 host Xata provisioning is written.
- Timeouts default to certified 6h max / 2h idle.

## 15. PR increment map

Each PR ≤600 non-test lines. Phase A (exec exit codes) merges first. Phase B may change workspace schema; keep `stack.rs` hunks surgical. Do not touch phase-a/phase-b worktrees. Dogfood trees: wt-7/8/9 under `/home/abhirup/data/e2e-modal-cert/lt-worktrees/` once the increment can. Frontend snapshot source is the shared read-only `/home/abhirup/data/e2e-modal-cert/neura-frontend`.

**PR1 (≤600, no SDK).** Workspace member `crates/repobox-runtime-modal` skeleton; clap `Vec --hosted` unchanged; post-parse extract exact token `modal`; named errors `hosted_runtime_required` / `hosted_runtime_mixed_with_bindings` / `hosted_runtime_name_collides_with_binding` / `hosted_share_unsupported` / `hosted_shared_postgres_refused` (flag and implicit); guard `hosted_modal_forces_local_code` so dry-run plans in-sandbox code as `BindingMode::Local` / `mode_source: guard`; typed `runtime: Option<HostedRuntimeInfo>` on `StackPlan`/`StackStatus` via `RequiredNull`; regenerate `docs/schemas/stack-plan-v1.json` and `stack-status-v1.json`; contract_docs + agent-contract table rows **and** global-controls reserved-token sentence; `--hosted` help/`value_name = BINDING|modal`; EXAMPLES one line. Tests: clap still accumulates `--hosted search`; `modal` is stripped; collision/mix/missing-runtime; implicit shared postgres refused; schema regen clean. Must not: sidecar, records, bake.

**PR2 (≤600, stub lifecycle, no certified bake).** Sidecar verbs `reserve`/`create`/`terminate` only. Image is `debian_slim(python 3.12)` + `sleep infinity`, empty `from_dict`, no `encrypted_ports`. XDG pre-create reservation + 0600 atomic record (`launch_id`, `sandbox_id` after create, `host_id`, timeouts 6h/2h). XDG checkout lock. `stack up --hosted modal --detach` launches the stub and returns after create+record (not after ready). `stack down` SDK-terminates and deletes records. Events: `hosted_runtime` / `hosted_record_written` / `hosted_record_deleted` / `hosted_checkout_lock`. Errors: `hosted_sdk_unavailable` / `hosted_checkout_lock_held` / `hosted_record_permission`. Dogfood wt-7: create+terminate one sandbox. Never write the checkout.

Must not in PR2: `add_local_dir`, `IGNORE_PATTERNS`, `start.sh`, `encrypted_ports=[8080,9000]`, `/tmp/public-url` writes, reqwest readiness, allowlist overlay, prune union, `hosted_image` / `hosted_ready`.

**PR3 (≤600, secrets).** `secrets.rs` allowlist overlay + Rust↔Python equality test over the exact 23-name `SECRET_ALLOWLIST`; 0600 `REPOBOX_MODAL_SECRET_FILE`; deny-list `MODAL_TOKEN_*` / Infisical UA / Railway / `XATA_ORG_API_KEY`; host-side `.npmrc` literal-credential refusal (`_authToken`/`_auth`/`_password`); `hosted_secret_plan` names only; `hosted_secret_not_allowlisted` / `hosted_npmrc_literal_credential`. Control-plane stays host env. Never print values. Stub create now receives the allowlisted `from_dict`. Must not: bake, tunnels, prune.

**PR4 (certified bake + tunnels + readiness).** Port `modal_neura_sandbox.py` ~200–279 into `python/image.py`; `IGNORE_PATTERNS` + `**/.modal-neura-sandbox*.json`; `add_local_dir` ROOT+FRONTEND_ROOT; `add_local_file start.sh`; switch entrypoint to `bash /workspace/start.sh`; `encrypted_ports=[8080,9000]`; host exec writes `/tmp/public-url` and `/tmp/minio-public-url` **before** `start.sh` can proceed past its waits; `stack url` additive `gateway`/`tunnels`/`urls.{web,api,health,minio}`/`runtime`; reqwest host GET `{gateway}/api-health` (000/502=not-ready, only 200=ready) and host GET `{minio}/minio/health/ready`; events `hosted_image` / `hosted_tunnel` / `hosted_not_ready` / `hosted_ready`; errors `hosted_start_script_missing` / `hosted_not_ready_timeout`; 45 min cold budget. No in-sandbox self-tunnel probe. Omit `dev_login_url`. Frontend root cascade. CLI may now wait for `hosted_ready`. Must not: logs follow, prune, exec, `RuntimeLogStream` changes.

**A3 — pre-declared split if PR4 exceeds 600 non-test lines**, without reordering later PRs and without pulling bake back into PR2:

- **PR4a:** certified bake + `start.sh` entrypoint + `encrypted_ports` + both `/tmp/public-url` writes (sandbox can boot).
- **PR4b:** `stack url` additive keys + host 000/502 readiness + MinIO presign gate + `hosted_ready`.

**PR5 (≤600, logs).** `stack logs --follow` via sidecar stdout → `hosted_log` after `SecretRedactor`; binding→`/tmp/neura-logs` map; `--follow` one exact binding; interrupt cancels remote exec not sandbox. No `RuntimeLogStream` / `RuntimeLogDriver` / process-crate change.

**PR6 (≤600, TTL/reap).** Machine index; prune union with `select_prune_candidates`; `hosted_reap_planned` / `hosted_reaped`; `--dry-run` never terminates; `--yes` SDK terminate then delete record + owned Xata; `Sandbox.list()` recovery sweep filtered by `purpose=repobox-hosted` AND `host_id=this` AND a local reservation row — never terminate on tag match alone; unreachable backends `null`+note; `xata_cleanup_failed` without hiding a live Modal id. Delete-on-down complete.

**PR7 (≤600, status/exec).** `stack status` `health_state` `starting|healthy|unhealthy` from host HTTP class (post-200 502 is unhealthy); status `pid=null` and `detail=in-sandbox process` for in-sandbox code rows; `stack exec` via `sandbox.exec`+`wait` with process exit=returncode from day one of this PR (not `run_stack_process`); `hosted_exec`; `hosted_restart_unsupported` (**permanent per A6**). Final dogfood: wt-7 then parallel wt-7+wt-8, two consecutive clean teardowns, zero Modal/Xata orphans on this host.

**Docs-only closer (not product code, not a 600-line PR):** how `neura-admin sandbox` / modal-sandbox skill would wrap `repobox stack up --hosted modal`. Do not modify the platform harness or agent-skills.

## 16. Open questions

None remaining. User accepted 2026-08-28 including orchestrator amendments A1–A3 (`dev_login_url` omitted from agent JSON in v1; two launches from one checkout still forbidden via XDG lock). Closed from the certified harness, the brief, and that accept:

- Modal app name is `repobox-hosted` (not the harness smoke app).
- Timeouts are 6h max / 2h idle.
- Frontend root cascade is env → workspace member → sibling `neura-frontend`.
- Default DB is in-sandbox postgres; ~~`--branch postgres` is host Xata~~ — **superseded by A4** until §9 host Xata provisioning is written.
- `--share` refused; restart unsupported until a later increment.
- Bake/boot, 000/502, allowlist, record location, CLI token meaning, and per-machine registry honesty are hard constraints, not product taste.
- `neura-admin` / modal-sandbox skill wrap is docs-only last (brief forbids modifying harness/agent-skills).
- A later `--runtime` alias is a P4 follow-up ADR, not a Phase C blocker; v1 does not add it.
- Certified image bake is PR4, not PR2, so the lifecycle PR stays under 600 non-test lines and does not hang on `/tmp/public-url`.
- `--help` names the reserved selector; EXAMPLES alone is not enough.
- `Sandbox.list()` is not terminate authority without a local reservation.

## 17. A5 — Wave-2 amendments (2026-08-31)

Accepted as part of the Wave-2 fix train, after the 2026-08-30 main audit. Each
item is either a delivery record for an increment this ADR planned, or a
deviation from what it planned, stated as one.

**PR5 (hosted logs) delivered, as §11 intended.** The sidecar `logs` verb runs
`tail` on `/tmp/neura-logs/<file>` through `sandbox.exec`. Modal's SDK
exposes the sandbox's entrypoint stdout, and it was reconsidered here and
rejected on three grounds that are properties of the certified image rather
than taste: it carries only the supervisor's stream (every service is
redirected into a file before reaching fd 1, so `stack logs api` is
unanswerable from it), it offers no bounded tail (`--tail N` would mean reading
and buffering a whole cold-boot log on the host), and it has no per-stream
separation or exit code (so a log the supervisor never created would be an
empty success rather than `hosted_log_unavailable`). The cost, stated: the
chosen design runs a process inside the sandbox and therefore needs the sandbox
alive.

Deviations from §11's sketch, all additive:

- **Seventeen sources, not five.** §11 listed
  `supervisor|api|frontend|nginx|frontend-build`. The table is now *every* file
  the certified `start.sh` writes under `LOG_DIR`, verified by grep against the
  script rather than by memory: the long-running services (`minio.log`,
  `postgres.log`, `temporal.log`, `temporal-worker.log`, `alembic.log`,
  `seed.log`, `nginx-access.log`) and the one-shot database diagnostics
  (`branch-baseline.log`, `tenant-probe-baseline.log`, `pg-restore.log`,
  `rls-gate-post.log`, `tenant-probe-post.log`). The last five are the RLS-gate
  and restore transcripts — the surface that explains the
  `hosted_seed_mode_superuser_role` failure hosted mode currently dies on — and
  an earlier draft of this entry claimed twelve was the whole set, which the
  script refutes. Manifest binding names are
  translated onto sources (`web` -> `frontend`, `blob` -> `minio`, `worker` ->
  `temporal-worker`, `workflows` -> `temporal`, `gateway` -> `nginx`) because
  the binding name is what an agent reads off `stack status`.
- **`--follow` does not require an exact binding.** §11 required one, matching
  native/compose follow exclusivity. That rule exists because several local
  runtime groups can be live at once; a hosted read resolves exactly one source
  either way, so the restriction would only forbid the useful default of
  following `supervisor`.
- **The follow cancel is stdin EOF, and the process-group kill is a backstop.**
  §11 rules out killpg as the cancel. The sidecar therefore reads its request
  as one *line* and treats the rest of stdin as a cancel channel; closing the
  pipe makes it `terminate()` the remote exec. The group kill fires only after
  a five-second grace, against a sidecar that ignored the EOF, and exists to
  stop a leaked `uv` on this host — not to cancel anything remote.
- **`hosted_log` keeps §10's `{binding, stream, line}`.** The
  binding-to-source-to-path mapping is emitted once as `hosted_log_source`
  rather than repeated per line, and `hosted_log_eof` closes every read with
  the in-sandbox exit code (`null` when none was observed).
- New codes `hosted_log_source_unknown` (exit 2) and `hosted_log_unavailable`
  (exit 1), each with an agent-contract row and a `contract_docs` pin.
- **`SecretRedactor` is not what redacts `hosted_log`.** §7, §10, §11 and §14
  all name `crates/repobox-core/src/redaction.rs`'s `SecretRedactor`, and §14
  calls it a shipping gate. It is a *literal-value* redactor: it works by
  holding the resolved secret values and substituting them. `stack logs` is a
  separate process from `stack up`, and the values that leak loudest here are
  the ones the launcher **generates** per launch — `MINIO_ROOT_USER` is `rbx` +
  `random_token(8)`, `MINIO_ROOT_PASSWORD` and `DEV_LOGIN_SECRET` are
  `random_token(24)`, and `minio.log` is a first-class source on a `MinIO` the
  certified image publishes on its own public tunnel. Seeding a `SecretRedactor`
  in the `logs` process would mean persisting those values next to the 0600
  record, which contradicts `supervisor.rs`'s standing invariant that nothing it
  returns is ever written to a record, an event, or a log line, and would put a
  root password on disk for the life of the record rather than the life of the
  sandbox. What ships instead is a *shape* redactor in
  `crates/repobox-runtime-modal/src/sidecar.rs`, extended for this: bare
  high-entropy values (32+ alphanumeric, the shape of every generated
  credential), the `rbx`-prefixed object-store key repobox mints itself, JWTs,
  presigned-URL `X-Amz-Signature`/`X-Amz-Credential` parameters, and the value
  after a credential header (`Authorization:`, `Cookie:`, `RootPass:`). The
  guarantee is weaker than §14's and the agent contract now says so in the same
  paragraph that makes the claim. Reinstating the literal-value path — by
  filtering inside the sandbox, where the values are already in the environment,
  the way the certified `start.sh` does when it tails `minio.log` — is the
  follow-up, and it needs a live gate this lane is not allowed to run.
- **Naming a secret is not a reason to delete a log line.** The redactor's
  first layer was written for a twelve-line sidecar stderr tail, where dropping
  any line that *mentions* an allowlisted name is cheap. On a log stream it
  deleted the supervisor's own `FATAL:` and `WARNING` diagnostics — twelve
  `echo`s in the certified `start.sh`, including the three-line explanation of
  the `${NPM_TOKEN}`-literal `.npmrc` failure — none of which carries a value.
  Layer one now fires on an *assignment* (`NAME=v`, `NAME: v`, `'NAME': 'v'`),
  and the allowlist's six non-credential entries (`PEPPER_API_URL`,
  `NEURA_API_BASE_URL`, `WORKOS_COOKIE_NAME`, the two redirect URIs, the SSO
  provider list) are no longer drop triggers at all; layer two still masks their
  assigned values. Names the sandbox is denied outright still drop on a bare
  mention.
- **Whitespace is preserved.** The value masker split on whitespace and rejoined
  on single spaces, which destroyed the indentation of every traceback frame and
  the column alignment of `nginx-access.log` — in lines with no secret in them.
- **`hosted_log_eof` gained `stream_errors`, `hosted_log` gained `source`.**
  `lines` counted a broken-stream marker as a log line, reporting `N + 1` for a
  read that lost the tail. And the two events' `binding` keys mean different
  things by design (typed argument versus resolved source), so joining them on
  `binding` yielded nothing; `source` is identical in both.

**Liveness is added to the §5 readiness gate.** §5 specified readiness only,
and the audit's live P0 showed why that is not enough: the gate probed a
sandbox whose entrypoint had died 80 seconds earlier for four more minutes, and
then failed with a message asserting the sandbox was still running. A sidecar
`poll` verb (`Sandbox.poll()`) is interleaved into the gate's loop — the first
not-ready attempt always polls, later attempts at most every
`REPOBOX_HOSTED_LIVENESS_INTERVAL_MILLIS` (default 30s) — and an observed exit
ends the gate with `hosted_sandbox_exited` (exit 1, runtime). A poll that fails
is `unknown` and never a verdict. New event `hosted_liveness`
`{sandbox_id, state, exit_code}`; `hosted_not_ready_timeout` now reports the
liveness it observed instead of asserting one. `stack status` carries the same
object as an additive `liveness` key and reports an exited sandbox as
`health_state: unhealthy` rather than `starting`.

That status poll runs under a **15-second ceiling of its own**, not the 300s
control-plane deadline. `stack status` was a bounded read before liveness
existed — one HTTP probe, one 10s request timeout — and a sidecar spawn under
the launch budget would have let a hung control plane, or a cold `uv` cache
resolving `--with modal`, hold a read surface for five minutes.
`REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` can lower the ceiling but not raise it,
and a poll that expires is `Liveness::Unknown`, which is already the correct
non-verdict.

**The gate's own polls are bounded by the budget too.** The first cut of this
fixed the read surface and left the launch path awaiting a poll under the bare
300s control deadline, so a poll begun near the readiness deadline could hold
`stack up` for up to five minutes past the budget it had promised — measured at
1/100 scale, a 300ms leg overshot by 2763ms and a 1200ms leg by 1841ms. Every
in-loop poll now runs under `min(60s ceiling, remaining budget)`. The bound is
enforced twice: the probe is handed the deadline so the real one can kill its
sidecar and stream its own `hosted_liveness`, and the gate wraps the call anyway,
because `LivenessProbe` is a public trait and a budget promise cannot rest on an
implementation honouring what it was told. The cost is one exception to "the
first not-ready attempt always polls" — a leg left with less than the 250ms
grace the probe needs to answer for itself reports `not_checked`, which is what
happened. The floor is deliberately that small rather than a round second: CI
sets `REPOBOX_HOSTED_READY_TIMEOUT_SECONDS=1`, and a floor above it would have
switched the corpse fail-fast off exactly where it is tested.

**PR size.** This lane is ~1000 non-test source lines, over §15's ≤600 per-PR
cap. It carries PR5, the liveness fix the audit's live P0 requires, and the
streaming transport both depend on; splitting them would have shipped a log
reader that still could not tell an agent its sandbox was dead.

**Still open after A5:** PR6 (TTL/reap via `stack prune`) and PR7 (in-sandbox
`exec`, `restart`, and the `hosted_exec` event). `hosted_exec_unsupported` and
`hosted_restart_unsupported` remain the honest refusals until then.

*(A5 was written before PR7 landed. A6–A8 record PR7 as built: `exec` ships,
`hosted_exec_unsupported` is removed from the catalog, and
`hosted_restart_unsupported` becomes permanent rather than a deferral. A9 then
records PR6, the last of the three, so nothing in this list is still open.)*

## 18. A8 — merging the Wave-2 lanes (amended 2026-08-31)

A5 (logs + liveness) and A6/A7 (exec) were built in parallel against the same
audit and landed on the same three files. Where they overlapped they had each
found something the other had not, so the merge is a union with three
deliberate reconciliations rather than a pick.

**One redactor, carrying both extension sets.** Both lanes extended the shape
redactor in `sidecar.rs` and neither is a superset of the other: A5 added bare
high-entropy values, the minted `rbx` object-store key, presigned-URL
`X-Amz-*` parameters, punctuation-restoring masks, and the assignment-not-
mention rule for layer one; A7 added `sk_`/`rk_`/`npm_`/`glpat-`/`AKIA`/`ASIA`,
the `"name": "value"` JSON shape, classify-before-truncate, and the guard that
stops a header marker eating `test_authorization: PASSED`. There is now one
implementation with all of it, used by `stack logs`, `stack exec`, and the
sidecar stderr tail alike. Writing a second one for a second surface is how the
weaker of the two ends up on the surface that leaks.

Two contract statements had to become one, and each cost one lane something:

- **A credential header masks its value; it does not delete the line.** A7
  dropped any line containing `Authorization:`, `X-Api-Key:` or
  `X-Auth-Token:`. A5 masked the token *after* such a name, from a closed list.
  The masking rule wins: the credential is gone either way, and dropping takes
  the failing request line with it — on `exec`, that is a caller's own `curl -v`
  transcript. A7's real finding is kept as the reason the introducer list stays
  closed rather than fuzzy: a substring rule eats the `PASSED` after
  `test_authorization:`. The list is matched after folding `-` and `_` away, so
  `X-Api-Key:`, `api_key` and `apikey` are one name. The stated cost is that
  `"session_password": "…"` is masked only if the value has a shape of its own.
- **A mention is not an assignment, on a command's output too.** A7's layer one
  dropped a line that merely *named* an allowlisted secret. A5 narrowed that to
  an assignment because it was deleting the supervisor's own `FATAL:`
  diagnostics. The narrower rule now applies to `exec` output as well, which is
  what makes a caller's `grep DATABASE_URL` still tell them which file matched.

**One line bound.** A5 capped a log line at 4096 characters and A7 capped an
exec output line at 8000. One function bounds both now, at 8000: they are the
same kind of thing to everything downstream, and two numbers in two paragraphs
of the same contract are two numbers that drift. The sidecar's own emit bound
(20 000) still exceeds it, so the classifier sees more of a line than the
display shows.

**One streaming engine.** Both lanes wrote an `invoke_streaming`. A5's is the
one that survives — it has the ADR-mandated stdin-EOF cancel, an optional
deadline, and structured-failure handling — and `exec` now speaks its event
protocol (`{ok, verb, event: "line"|"result", …}`) instead of its own
chunk-then-response shape. Two engines would have meant two cancel semantics
and two line bounds. The merge is not symmetric: A7's `read_capped_line` byte
bound replaces A5's unbounded `next_line`, so `logs` inherits the fix that was
written for `exec`, and a line cut by that bound is reported on the stream
rather than silently dropped for either verb.

`exec` deliberately does **not** adopt A5's stdin-EOF cancel. The sidecar's
`exec` verb reads its request to EOF, an interrupt on this path is answered by
`hosted_stack_exec` (A7), and the remote command keeps running to its own
`Sandbox.exec(timeout=…)` budget — which is what the agent contract says, and
changing it here would be a new feature rather than a merge.
