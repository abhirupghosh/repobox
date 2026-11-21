# ADR 0002: `repobox-runtime-daytona` — `--runtime <name>` grammar, synced worktree, long-lived sandbox, shared hosted core


> [!NOTE]
> **2026-11-20, addendum A6: `--data clone` is removed; `--data seed` is the only data mode.**
> Neura is retiring Xata and has ruled that a sandbox never copies real tenant data again
> (platform spec 045). `--data seed` loads a deterministic scenario pack (`--scenario PACK`,
> default `e2e-minimal`). Everything below that exists only for clone mode no longer describes
> the code: the host-side `dump_fetch` sidecar verb and `dump.rs`, the six `REPOBOX_R2_*` keys and
> their resolution from Infisical `<env>:/repobox`, the `preprod-clone` supervisor token, the
> `hosted_data_dump_keys` and `hosted_data_dump` events, the error codes
> `hosted_data_dump_unsupported`, `hosted_data_dump_unavailable` and `hosted_data_dump_invalid`
> (§10), the R2 convention doc and the dump-refresh runbook. `--data clone` and `--data branch`
> are refused at parse time (`cli_usage_error`, exit 2) with a message naming
> `--data seed --scenario <pack>`. The `SANDBOX_RESET` and `NEURA_PG_MAJOR` boot names stay.
> The decisions below are kept as the record of what was decided at the time.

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
- **Date:** 2026-09-19
- **Deciders:** Daytona design panel (boot contract, SDK surface, crate design, supervisor contract, 23 documentation answers); reconciled against two live spike runs on 2026-09-19; **founder accepted 2026-09-19**; amended by the PR 295 review round (A1, 2026-09-20 — §7b) and by the pre-implementation gap map and the live risk probes (A2–A5, 2026-09-20 — §7c–§7f)
- **Path:** `docs/decisions/0002-runtime-daytona.md`
- **Supersedes:** nothing. **Amends:** ADR 0001 §4 (`--runtime` deferral), §3 (crate boundaries), §7 (allowlist size), §11 (`HostedIoDriver` as the named follow-up seam).
- **Sources:** `thoughts/research/2026-09-19-daytona-repobox/` — `01-boot-contract.md` (supervisor requirements, read from `start.sh` and the harness), `02-daytona-sdk-surface.md` (`daytona==0.214.0`, read from installed package source), `03-crate-design.md` (the crate design this authorises), `05-start-sh-neutral.md` (the supervisor contract the launcher must honour), `07-daytona-docs-answers.md` (Daytona's documentation, 23 questions), `10-gap-map.md` (the pre-implementation gap map), `11-risk-probes.md` (the live probes of 2026-09-20) and `12-clone-measure.md` (the live clone-mode disk measurement of 2026-09-20). The spike at `crates/repobox-runtime-daytona/spike/` — a working reference implementation run end to end against a live key on 2026-09-19 — was gitignored, never committed, and **no longer exists on disk**; its measurements survive only as quoted here and in the research documents (superseded by A5, §7f).
- **Stance:** Daytona becomes the default hosted runtime and Modal stays. The reserved-token grammar ADR 0001 shipped as a Phase-C expedient is retired in favour of `--runtime <name>`; `--hosted modal` is kept as a deprecated alias, never removed silently. A Daytona sandbox is **long-lived per worktree**, not ephemeral per launch, and **private by default**.

This ADR authorises a second hosted runtime and the extraction of the provider-neutral half of `repobox-runtime-modal` into a shared crate. It does **not** modify `crates/repobox-process`, `RuntimeLogStream`, or `RuntimeDriver`'s method set.

**Reading this against the tree.** This ADR decides the whole runtime, and the runtime lands in increments (§12). Names it introduces exist on the branch only from the increment that introduces them; §10 says which of the sixteen error codes are landed today and which arrive with their own PR. Where a name below could be mistaken for an existing symbol, the text says which it is.

## 1. Context

ADR 0001 shipped `repobox-runtime-modal` as one Modal sandbox per stack, selected by the reserved `--hosted modal` token. Nine amendments later (A1–A9) it is 11 591 lines across 10 Rust modules, 3 Python files and 4 integration tests, and it works: create, terminate, secrets, tunnels, readiness, liveness, logs, exec, and a TTL reap.

Product has since decided four things Modal's shape cannot express:

1. **Daytona is the default hosted runtime going forward.** Modal stays for the stacks already using it.
2. **The local worktree is the source of truth.** Code is *synced into* the sandbox at `stack up` and re-synced on change. Modal bakes the checkout into the image with `add_local_dir`, so every edit is a new image build.
3. **The sandbox is long-lived per worktree**, resumed rather than recreated, because the public hostname is compiled into the frontend bundle.
4. **A sandbox has a desktop.** `computer_use`/noVNC is a first-class surface, not an afterthought.

And the read of the existing system surfaced four drifts and three unknowns that this ADR has to resolve rather than inherit:

5. **Two divergent ignore lists.** `image.py:9-38` has the credential patterns; `modal_neura_sandbox.py:150-173` has `.pr-lens` and `.artifacts` and **no credential patterns at all**.
6. **Two divergent allowlists.** The repo launcher has 24 names (adding `VERCEL_AI_GATEWAY_API_KEY`) over three Infisical paths (`/shared`, `/api`, `/frontend`); repobox had 23 over two. **A repobox-hosted launch therefore could not run platform chat** — the spike ran the 23-name list and confirmed it.
7. **`DEV_ALLOWED_ORIGINS` defaults to the literal `*.w.modal.host`** (`start.sh:231`).
8. **A sandbox may not be able to reach its own public tunnel** — Modal's answer was placement-dependent, measured 0/24 on one of three sandboxes (platform#725). **Measured on Daytona: it can** (200 with the token, 401 without).

And one drift that was found only by booting: **`scripts/modal_neura_start.sh` is broken against the current neura-frontend checkout in two places that also break Modal** — a moved patch anchor and a closed release-admission gate (§7a).

## 2. Decision

Ship two new workspace crates:

- **`crates/repobox-runtime-hosted`** — the provider-neutral half of `repobox-runtime-modal`, moved rather than copied: records, checkout lock, reap policy, readiness/liveness, secret allowlist + composition, the shape redactor, the sidecar transport, the platform supervisor contract and log-source table. Plus the object-safe `HostedRuntime` trait, the `HostedRuntimeRegistry` that resolves one, a provider-agnostic `record::list_records` walking `{workspace_state}/hosted/<provider>/`, and the runtime-selection resolver `selection::resolve_runtime`.
- **`crates/repobox-runtime-daytona`** — `DaytonaRuntime`: create-or-resume from snapshot, worktree sync, preview URLs and posture, desktop, snapshot lifecycle, quota preflight, and Daytona's state/absence classification.

Adopt **`--runtime <local|modal|daytona>`** as the canonical whole-stack runtime selector, defaulting to the manifest's `runtime.default` and then to `local`. Retain `--hosted modal` as a deprecated alias with byte-identical behaviour.

Generalise the nine `hosted_modal_runtime()` sites: **discovery reads every provider's record directory; action dispatches on `HostedRecord.provider`.** The record, never the argv, decides which driver answers.

**A Daytona sandbox is long-lived per worktree.** `stack up` creates once and **resumes** a stopped sandbox thereafter; `stack down` **stops** by default and only `stack down --delete` deletes. `ttl_minutes = 0` and `auto_delete_interval = -1` are both **disabled**, because the compiled-in hostname makes deletion destructive of real work; `auto_archive_interval` is the non-destructive backstop (and an archived sandbox is **not billed**); `stack prune` becomes the sole deletion authority. `auto_stop_interval` is **60 minutes**, with `refresh_activity()` as the explicit keepalive.

**A Daytona sandbox is private by default.** The standard preview hostname requires an `x-daytona-preview-token` header; `--public` is an opt-in that makes it world-reachable and says so loudly. `stack url` mints **port-scoped signed URLs** per invocation and never persists one.

Code reaches the sandbox by **sync, not bake**: a mtime+size manifest, a delta tarball, one streamed `fs.upload_file`, one in-sandbox `tar --zstd -x` (**superseded by A2, §7c** — the mechanism is now a git bundle cloned in-sandbox; everything else in this paragraph stands) — over **two trees** (`/workspace/platform` and `/workspace/neura-frontend`). `tar`, not `git archive`, because uncommitted edits are the point. The ignore list is the **union** of both existing lists, enforced once at the upload step, with the `.npmrc` exclude-then-re-add two-step preserved.

Secrets reach the sandbox as **allowlisted `env_vars` at create**, narrowed then control-stripped then launcher-applied. Daytona org Secrets are **ruled out** — they are egress header substitution and cannot carry a credential to a process. The allowlist is unified on the **24-name** repo-launcher list over three Infisical paths. The five `DAYTONA_*` names join the DENY list.

Incrementality is a hard constraint: each PR ≤600 non-test lines (ADR 0001 §15), with pre-declared splits. **PR1 is a pure extraction whose `cargo test` output must be identical to `main`'s.** And **PR0 is not in repobox at all**: the hosting-neutral supervisor must land in platform first (§7a).

## 3. Crate boundaries

| Crate | ADR 0002 change |
|---|---|
| **`crates/repobox-runtime-hosted`** (new) | Owns everything provider-neutral, moved from Modal: `record.rs` (provider as a path parameter), `lock.rs` (lock dir becomes `{state_dir}/hosted/locks`, provider-free), `reap.rs` (policy + `TerminateFailure::proves_absence`), `ready.rs` (000/502/200, budgets, `LivenessProbe`), `secrets.rs` (from `allowlist.rs`; the DENY list becomes a parameter and both providers get the union), `redact.rs` (the single A8-merged redactor), `sidecar.rs` and `python.rs` (transport only), `supervisor.rs`, `logs.rs`, `ignore.rs`. New: `runtime.rs` (the `HostedRuntime` trait and `HostedRuntimeRegistry`), `record::list_records`, and `selection.rs` (`resolve_runtime`, `RuntimeResolution`). The shared Python halves live at `python/allowlist.py` and `python/ignore.py`, imported by every sidecar with **no inline fallback**. |
| **`crates/repobox-runtime-daytona`** (new) | `lib.rs`, `lifecycle.rs`, `snapshot.rs`, `quota.rs`, `sidecar.rs`, `python/daytona_sidecar.py` — landed. `sync.rs`, `preview.rs`, `desktop.rs` and `boot.rs` arrive with PR6, PR7 and PR9; the crate imports the ignore list from the shared crate rather than carrying its own. |
| **`crates/repobox-runtime-modal`** | Keeps `ModalRuntime`, `exec.rs`, `python/modal_sidecar.py`, `python/image.py`. Gains `impl HostedRuntime`. `modal_sidecar.py` and `image.py` import the shared `allowlist.py` and `ignore.py`. **Modal's allowlist grows to 24 names and gains `/shared`** — a deliberate Modal behaviour change, isolated in its own PR (§12 PR4). |
| **`repobox-core`** | `HostedRuntimeInfo` reused unchanged — `driver` already carries the provider string. New `runtime_selector.rs` holding `RuntimeSelector`, so the manifest's `runtime.default` and the CLI flag deserialize into one type without core depending on clap. **Sixteen** additive `StackErrorCode` rows (§10). Additive `#[serde(default)]` record fields: `ports`, `preview_hosts`, `public`, `desktop_port`, `desktop_port_source`, `auto_stop_minutes`, `auto_archive_minutes`, `auto_delete_minutes`, `ttl_minutes`, `delete_requested` — and **no `preview_token` field, ever** — all `None`/empty/false on Modal records. `RuntimeDriver`'s method set **unchanged**, so `runtime.rs:104`'s object-safety test and `FakeDriver` are untouched. |
| **`repobox-process`** | **Untouched.** See §11. |
| **`crates/repobox`** | Depends on the three runtime crates. `cli.rs`: `--runtime` plus its three-variant parser, `--data`, `--expires`, `stack down --delete`; `hosted: Vec<String>` and `ArgAction::Append` **unchanged**. `stack.rs`: `hosted_modal_runtime` deleted, replaced by `hosted_records_for` (the provider-agnostic record walk) and `hosted_runtimes` (which builds the `HostedRuntimeRegistry` a record is then resolved against); the nine sites converted; new `stack sync` and `stack snapshot` arms. `secrets.rs` gains `/shared`. |
| **`repobox-provider-xata`** | Unchanged. |
| **platform harness / agent-skills** | **Not modified by repobox** — but this ADR has a **prerequisite** in the platform repo: `feat/hosted-neutral-sandbox-start` (§7a). That change is purely additive (with none of the new variables set, every decision the script makes is the one it made before) and **two of its three fixes repair Modal as well**. Repobox still writes `/tmp/public-url` and `/tmp/minio-public-url` before starting the supervisor, so the file channel keeps working either way; what the branch adds is the env-first path, the MinIO `Host` restore, and the release-gate and reset contracts. |

Rejected: a second copy of record/lock/reap/ready in the Daytona crate; putting Daytona types in `repobox-core`; adding sync/url/desktop onto `RuntimeDriver`; a Rust Daytona HTTP client instead of the Python SDK sidecar; requiring a `start.sh` change.

## 4. CLI mapping: `--runtime <name>`, and what happens to `--hosted modal`

**This ADR decides the question ADR 0001 §4 deferred.** ADR 0001 wrote: *"`--runtime` is **not** added in v1. When P4 railway hosted bindings ship, a follow-up ADR decides that grammar."* §13 rejected it on one ground — *"extra clap the brief did not require"* — a scope argument about Phase C, not a judgement about the grammar.

**Decision: adopt `--runtime <name>`. Do not add `HostedRuntimeSelector::Daytona` behind `--hosted`.**

`--hosted` is a *binding-mode* flag whose siblings are `--local`, `--shared`, `--branch`, `--off`, `--image`, all `--flag BINDING`. Carrying a whole-stack runtime selector inside it was an expedient ADR 0001 §14 itself called *"the long-term footgun"*. With two runtimes the collision surface doubles: a workspace binding named `daytona` joins the one named `modal`, and `--hosted modal --hosted daytona` reads like two bindings while meaning two runtimes.

```
repobox stack up [--runtime <local|modal|daytona>] [--data <seed|clone>] [binding-mode flags …]
repobox stack up --hosted modal            # deprecated alias for --runtime modal
repobox stack up --hosted BINDING          # still hosted_runtime_required until P4
```

- `--runtime` is **not repeatable**. One stack, one runtime.
- Default: manifest `runtime.default` if set, else `local`. `runtime.default: daytona` is how "Daytona is the default hosted runtime" is expressed — a manifest key and not a compiled-in default, because a bare `stack up` in an unconfigured checkout must not reach for a cloud provider.
- Both argv spellings are argv, so neither is ever overridden by the manifest; when they name different runtimes that is a refusal, not a precedence rule.
- `--data` defaults to `seed`; `clone` needs a published dump object (§6).
- Read verbs take **no** `--runtime`: they read the record's `provider`.

| Argv | Fate |
|---|---|
| `--runtime daytona` | Supported. Default hosted runtime. |
| `--runtime modal` / `--hosted modal` | Supported; the latter **deprecated**, emitting `hosted_runtime_alias_deprecated` once per invocation on stderr. Behaviour byte-identical. |
| `--runtime local` | Supported. Native/compose, as today. |
| `--runtime daytona --hosted api` | `hosted_runtime_mixed_with_bindings` (exit 2). |
| `--hosted api` (no runtime) | `hosted_runtime_required` (exit 2), unchanged; message now suggests `--runtime daytona` first. |
| `--runtime daytona --hosted modal` | **`hosted_runtime_conflict`** (exit 2, new). Never resolved by precedence: a silent winner launches the wrong cloud. |
| `--runtime daytona` + a workspace binding named `daytona` | `hosted_runtime_name_collides_with_binding` (exit 2). Reserved set extends to `{modal, daytona}`. |
| `--runtime daytona --share tailscale` | `hosted_share_unsupported` (exit 2). |
| `--runtime daytona --shared postgres` | `hosted_shared_postgres_refused` (exit 2). |
| `--runtime daytona --branch postgres` | `hosted_branch_unsupported` (exit 2) — **for a different reason than A4**. A4 refused it under Modal because the bake skips the Postgres install for `db_mode=xata`, so the argv baked a database-less sandbox. Under Daytona the snapshot is built once and `db_mode` is not a bake-time fork, so that cause is gone; the refusal survives only because `insert_database_url` still has no production call site and nothing forks a Xata branch. The message says so rather than repeating A4's reason. |
| `--data clone` with no published dump | **`hosted_data_dump_unavailable`** (exit 2, new). |
| `--runtime daytona`, no `DAYTONA_API_KEY` | `daytona_api_key_missing` (exit 2, new). Named refusal, never a 401 traceback. |
| `--runtime daytona`, no region headroom | **`hosted_quota_exhausted`** (exit 2, new). |
| `--runtime daytona --public` | Supported; **opt-in posture change**, with a `hosted_sandbox_public` warning event naming every world-reachable port. Private is the default. |

## 5. Sync, preview posture, and the desktop

**Sync is tarball + exec, and it is measured.** (**Superseded by A2, §7c**: the transport is a git bundle and an in-sandbox `git clone`. The measurements below stand as a record of the tarball path.) `fs.upload_files` builds one multipart POST, so the round-trip argument is weaker than it looks; it is rejected anyway because it opens one file handle per entry inside an `ExitStack` and **preserves neither modes, nor symlinks, nor empty directories**. A tarball preserves all three in one streamed upload. Against `02`'s recommendation we use `tar`, not `git archive HEAD`: the **worktree** is the source of truth, and `git archive` silently drops every uncommitted edit — the entire content of a working session. Live: **10,625 paths, 37 MB compressed, 19.9 s cold, ~10 s warm** after a 1.9 s create, with `.venv` and `node_modules` surviving a stop/start (backend healthy +15 s, frontend build +71 s on a warm tree).

**Two trees are synced, not one:** `/workspace/platform` and `/workspace/neura-frontend`, plus `start.sh` itself and the RLS gate SQL, uploaded separately so the snapshot never pins a supervisor version. **The snapshot must contain the `zstd` binary** — GNU `tar --zstd` shells out to it, and the first live extract died `tar (child): zstd: Cannot exec`. Modal never needed it, because there the code was an image layer rather than an upload.

Delta selection is mtime+size, not content hashes; `--force` is the documented escape hatch. (**Superseded by A2, §7c**: a thin bundle's prerequisite replaces delta selection, and git's own reachability replaces the false negative `--force` existed for.) `--watch` calls `refresh_activity()` on each applied batch **and on an idle timer** (§7). **`timeout` is always passed to `exec`**: the server default is 10 seconds.

**The ignore list is the union**, enforced once at the upload step, and the `.npmrc` two-step is preserved: exclude it in the walk, run the literal-credential refusal **first**, and only on a pass re-add the frontend `.npmrc`. Losing either half re-opens platform#735 or ships a literal credential. `.git` is excluded, so the sandbox has no git history — deliberate, recorded as a negative consequence, and the direct cause of the release-gate failure `SANDBOX_GIT_SHA` now fixes (§7).

Sync events carry **counts, never paths**. **Sync does not rebuild the frontend**: the hostname is stable so the bundle stays valid, but a sync touching frontend sources reports `"frontend_touched": true` and names the rebuild (71 s measured) rather than silently serving stale assets.

**Preview posture is decided: private by default, `--public` opt-in.** Measured: a private sandbox answers **401** bare and sets no cookie; the token is a **header**, **sandwide** (the 8080 token opened 9000 and 6080), rotates on **every** stop/start, and authenticates the web terminal and the toolbox API — holding it is holding shell access. `public=True` makes the *stable* hostname answer **200** bare, which is the posture a Modal tunnel URL had, and it is a human's decision because this stack's database holds preprod-derived data.

Three kinds of URL, three jobs:

- **The standard hostname** `{port}-{sandboxId}.daytonaproxy01.net` — stable across stop/start (by construction: the sandbox id is invariant; the docs never promise it). It is what gets compiled into the frontend bundle, registered once with WorkOS, used as MinIO's `presign_endpoint`, and probed by the readiness gate **with the token on every leg**.
- **The same hostname on a `--public` sandbox** — no header, whole sandbox, opt-in.
- **The signed URL** — opaque host, expiring, **port-scoped**, ≤24 h, open bare. For handing a link to a person or an agent. Minted per invocation, never persisted, never a presign endpoint and never a WorkOS callback.

The record stores `ports`, `preview_hosts` and `public`, and **never a token**: it rotates on every resume, and pause (which would have preserved it) is unavailable for container sandboxes. `token_scope` therefore has two values — `"port"` for the signed default, `"sandbox"` for the opt-in `--header` output that a scripted `curl` needs. Default expiry is **3600 s**, not the SDK's 60, clamped to `[60s, 24h]` because 24 h is Daytona's hard ceiling.

**The largest single correction: the proxy rewrites `Host` to `localhost:<port>`** and carries the real hostname in `X-Forwarded-Host`. MinIO validates SigV4 against the `Host` it receives, so every URL presigned for the public hostname returned `403 SignatureDoesNotMatch`. The Modal-derived design assumed a host:port tunnel precisely so the signing host survived. **The fix is inside the sandbox, not in repobox**: under `SANDBOX_HOSTED_PROVIDER=daytona`, MinIO binds `127.0.0.1:9100`, nginx owns public `:9000` and restores `Host` from `$http_x_forwarded_host` — round-trip PUT→GET verified byte-identical. What that buys repobox is that **the presign configuration is unchanged**: `presign_endpoint` and `MINIO_SERVER_URL` are both the public :9000 URL, and repobox's only obligation is to pass the provider variable and preflight that the synced `start.sh` understands it.

**The desktop port is 6080 — probed, then defaulted, never guessed.** The SDK contains no noVNC constant (only `TOOLBOX_PORT = 2280`), so the first draft refused to name one. The live run read **6080** out of websockify's own startup log, and `ss -ltn` additionally showed `2280`, `22220`, `22222`, `33333` listening — independently confirming the reserved-port claim. The ladder is `computer_use.get_status()` → `get_process_logs("novnc")` → `ss -ltn` (preferring 6080) → **6080 as a probed default with a listening check**, reporting `desktop_port_source` so a reader always knows which rung answered. PR9 introduces `hosted_desktop_port_unknown` for the case that ladder was written for — nothing listening anywhere — and it must not fire merely because a log line did not parse.

## 6. Data and the snapshot

**`--data seed` is the default and the only mode exercised end to end**, because no pullable preprod dump exists and the only producer is broken on RLS (platform#714). (**Superseded by A5, §7f**: platform `scripts/repobox_dump_refresh.sh` is the producer, and the dump is measured at 16.1 MiB with a 4 s restore. `--data clone` is still unexercised end to end.) `--data clone` reads a **published** object plus its `preprod.dump.meta.json` fingerprint sidecar; both must come from the same source snapshot or the in-sandbox parity gate fails closed. Missing object ⇒ `hosted_data_dump_unavailable` — and the hosting-neutral `start.sh` now FATALs at second zero on `preprod-clone` without a dump, instead of silently booting an empty database and dying two minutes later, so the refusal exists on both sides of the boundary.

**This ADR does not specify the dump producer.** ~~Blocked on a BYPASSRLS credential decision that is not repobox's to make.~~ **Answered outside this ADR (A5, §7f):** the producer is platform `scripts/repobox_dump_refresh.sh`; see [`docs/runbooks/daytona-dump-refresh.md`](../runbooks/daytona-dump-refresh.md). Where the artifacts live once someone does produce them is settled separately by [`docs/r2-convention.md`](../r2-convention.md), which is a storage and provenance contract, not an implementation.

There are **two snapshot lineages** (**superseded by A3, §7d** — the `neura-data-*` lineage is dropped and data is restored at boot): `neura-base-YYYYMMDD[-n]` (the toolchain, **including `zstd`**) and `neura-data-YYYYMMDD` (a base plus a restored, RLS-gated dump). `neura-base-20260919-2` is the working base: **1.96 GB, ACTIVE, ~150 s to build.** The `-2` is not cosmetic; the first build lacked `zstd`.

`stack snapshot refresh`: create a builder from the base → restore the dump → run `sandbox_rls_gate.sql` against the fingerprint → **stop the builder** → `create_snapshot(tag, timeout=0)` → delete the builder. **The stop is mandatory**: for container sandboxes `create_snapshot` is cold-only and fork is unavailable entirely. `timeout=0` is required, not optional — the 60 s default is far too short for a preprod-sized filesystem.

**Sizing lives on the snapshot, not on the sandbox.** `Resources` applies only on the from-image path; `CreateSandboxFromSnapshotParams` has no `resources` field. The shape is **4 vCPU / 8 GiB / 10 GiB disk**, and the disk number is a ceiling rather than a choice: a 20 GiB build is refused `400 "exceeds maximum allowed per sandbox (10GB)"`. The previous draft's 40 GiB was unachievable, and whether a restored preprod dump fits inside 10 GiB alongside `node_modules`, a Next build and two worktrees is **unmeasured** (§15).

**Snapshots auto-deactivate after two weeks of disuse** and must be re-activated before they can create a sandbox. `hosted_snapshot_inactive` is a separate code from `hosted_snapshot_missing`, because "not found" would send an operator to rebuild a snapshot that is sitting right there. Retention is the previous **3** tags; `stack snapshot pin --tag` is the undo. **A snapshot whose tenancy gate fails is never promoted** — the previous tag stays current. That is the one non-negotiable in the verb: the snapshot carries preprod data into every branch sandbox.

## 7. Lifecycle: long-lived per worktree, private, and explicitly kept alive

**The constraint that decides this is that the public hostname is compiled into the frontend bundle.** A hostname that changes per launch means a full rebuild, an unregisterable WorkOS callback, and dead presigns. Daytona's standard preview hostname is stable across stop/start. Therefore `stack up` creates once and resumes thereafter; `stack down` **stops** by default; and the record keeps `sandbox_id` and `preview_hosts` so a stopped sandbox stays addressable. The warm-resume payoff is measured (§5).

| Setting | Value | Why |
|---|---|---|
| `ttl_minutes` | **0 (disabled)** | A wall-clock TTL kills a long-lived sandbox mid-life. The parameter exists, so this is a choice. |
| `auto_stop_interval` | **60** | Reduced from 120. Auto-stop fires **even with internal processes running**, so a longer window buys billing, not safety; the keepalive that protects a session is explicit. |
| `auto_archive_interval` | **10080** (7 days stopped) | Non-destructive cold storage, and **archived sandboxes are not billed at all** — the first draft's "billed as object storage" was wrong, in our favour. Archived → Deleted is direct, so the reaper never restores in order to delete. |
| `auto_delete_interval` | **-1 (disabled)** | Deletion is a user decision. See the trade. |
| `ephemeral` | **false** | It forces `auto_delete_interval = 0`, destroying the synced worktree on the first idle stop. |
| `auto_pause_interval` | unset | **Pause is not supported for container sandboxes at all** — not merely mutually exclusive. So the "resume from paused keeps the token" hatch does not exist for us: every restart rotates it. |
| `public` | **false** unless `--public` | §5. |
| `os_user` | omitted | The certified supervisor needs root. |

**The keepalive contract.** `refresh_activity()` is the documented answer to "our stack is all background processes", and activity accounting is asymmetric: **preview traffic counts** (a health probe, an open browser tab), **toolbox calls count**, **plain SDK polls do not**. So a status-polling loop keeps nothing alive. `stack sync --watch` bumps activity per applied batch and on a 15-minute idle timer; `stack status` bumps it; the readiness gate bumps it on a 000. It is its own sidecar verb so it cannot become an accidental side effect of a poll.

**Warm pools are forfeited**, deliberately: they are unavailable to any sandbox with custom env vars, custom resources, a volume, a secret, or a non-`daytona` OS user, and this design has three of those. Cold create measured **1.9 s** from an existing snapshot, so the forfeit costs essentially nothing.

**The trade, stated plainly.** Disabling auto-delete makes `stack prune` the **sole** deletion authority. Mitigations: an archived sandbox is not billed, so the gradient past day seven is flat; and `stack prune` gains a 30-day default floor for Daytona records, reported as its own selection reason. A design that kept auto-delete would be cheaper and would occasionally destroy a developer's work; this one is more expensive and never does.

**The 23 Daytona states collapse to six** — `absent`, `creating`, `running`, `stopped`, `archived`, `failed` — with `paused`/`pausing` removed as unreachable. **Plus a supervisor axis**, which is new and which the live run forced: nginx is `exec`'d last, so a supervisor that dies at any earlier step leaves `:8080` answering **502 forever** while the sandbox reports perfectly healthy. Because repobox starts `start.sh` in a **named session it owns**, `get_session_command(sid, cmd_id).exit_code` distinguishes `not_started` / `running` / `exited(code)`, and the readiness gate fails fast with **`hosted_supervisor_exited`** instead of burning a 45-minute budget. An unreadable exit code is `Unknown` and never a clean exit.

**The reset contract.** A warm re-boot is not "run `start.sh` again": `initdb` and `CREATE DATABASE` guard on their own completion markers and, under `set -e`, take the supervisor with them. Every resume therefore passes **`SANDBOX_RESET=1`**, and the supervisor's own `sandbox_teardown()` runs first — clean `pg_ctl` stop, `pkill` against six *full command fragments the script itself launched* (never a bare name), and an `rm -rf` of the scratch state, **keeping the logs** because they are the evidence. The launcher's half is to delete its own stale supervisor sessions and pass the flag; the teardown belongs to the script, which knows its own processes and paths.

**Quota is a computed preflight, and `null` does not mean unlimited.** Measured aggregate headroom is large — 250 vCPU / 500 GiB / 2000 GiB free, **62 concurrent at 4/8/10** — so the aggregate is not the constraint. The constraint is the **per-sandbox 10 GiB disk cap**, which `get_organization_usage_overview` reported as **`max_disk_per_sandbox: null`** while the API nevertheless refused a 20 GiB build with a 400 naming it. The preflight therefore compares against the documented 4/8/10 ceilings whenever a maximum is unreported, refuses with `hosted_quota_exhausted` naming the binding dimension, both numbers **and whether the cap was reported or assumed**. An unreadable quota reports `null` and does **not** refuse: a failure to look is not a verdict.

**The organization id comes from the API key**, not from configuration: under API-key auth `list_organizations`, `get_organization` and `get_authenticated_user` all return **401**, and `get_current_api_key()` carries the id in **`additional_properties["organizationId"]`** because the generated model has no such field. `DAYTONA_ORGANIZATION_ID` remains an override.

**Liveness is `refresh_data()` + the state enum** plus the supervisor axis, because Daytona has no `poll()` and no entrypoint exit code on the sandbox object (the entrypoint is not even PID 1). ADR 0001 A5's gate structure is unchanged, so platform#250 stays prevented. **Absence is typed** — `DaytonaNotFoundError` / 404 — and Modal's `ABSENT_MARKERS` substring table does not port; the invariant it protected is now enforced by a type. Two details with teeth: **`list()` is a generator**, so "a listing that does not contain the id" proves absence only once it is fully drained inside the `try` — a mid-iteration raise is a failure to look; and **`delete()` defaults to `wait=False`**, so an accepted delete records `delete_requested` and lets the next pass observe the 404. Asserting absence from either is the inversion A9 closed.

**Boot ordering owns the URL handoff, and owes the supervisor five variables.** On Modal the supervisor *is* the entrypoint, so `start.sh` blocked on two files. Here sandbox start and supervisor start are separate and the hostname is derivable first, so the order is: preflight → secrets → create-or-start → resolve preview hosts → sync → write both URL files → start the supervisor in a named session → gate. The five variables:

| Name | What breaks without it |
|---|---|
| `SANDBOX_PUBLIC_URL` / `SANDBOX_MINIO_PUBLIC_URL` | nothing, today — the file poll still works; with them the 120 s poll and its boot-time race disappear |
| **`SANDBOX_HOSTED_PROVIDER=daytona`** | the MinIO port map and the nginx `Host` restore never happen, and **every presigned URL 403s** |
| **`SANDBOX_GIT_SHA`** | the release-admission gate stays shut: the stamper falls back to `git rev-parse`, the sandbox has no `.git`, the stamp is empty, and `/sign-in` answers **503 "Maintenance in progress"** while `/api/health` keeps answering 200 because the gate short-circuits that path |
| **`SANDBOX_RESET=1` on resume** | a warm re-boot dies on `initdb`'s own guard under `set -e` |

**A sixth variable joins these under `--data clone`: `NEURA_PG_MAJOR=18`**, because the snapshot ships PostgreSQL 18 only while the script defaults to 16 (A5, §7f).

`DEV_ALLOWED_ORIGINS` is composed from the real proxy domain (a wildcard on the parent domain, which keeps Modal's historical value byte-identical) — with the honest caveat that `allowedDevOrigins` is consumed only by `next dev` and this sandbox always runs `next start`, so it is **currently inert** in a sandbox boot.

**The endpoint split is kept, and self-reachability is now measured.** In-sandbox clients use loopback; host and browser use the preview host. A Daytona sandbox **can** reach its own preview URL (200 with the token, 401 without) — better than Modal's placement-dependent answer — and the split stays anyway because it is the correct production shape and one fewer hop.

## 7a. Prerequisite: the hosting-neutral supervisor must land in platform

**This runtime cannot boot a stack until `feat/hosted-neutral-sandbox-start` lands** (`abhirupghosh/platform#1497`). Run 1 proved it: the supervisor died at `start.sh` step 20 *after* Postgres, MinIO, Temporal, alembic and the backend were healthy (backend loopback `/health` 200 at +21 s) and *before* nginx wrote its config — a sandbox that passes every backend gate and serves 502 on `/api-health` forever.

Three drifts, and **two of them break Modal today as well**:

1. **The step-20 anchor moved.** `getBackendAccessToken` relocated from `src/lib/api/client.ts` to `src/lib/api/access-token.ts` with a byte-identical signature; the patcher `SystemExit`ed on a checkout that had not changed a line of the function. Fixed by resolving anchors **by declaration, not by file name**, plus injecting the `getBackendBaseUrl` import that neither candidate file had. *(Breaks Modal too.)*
2. **The release-admission gate is shut in any sandbox** for the `.git`/stamp reason above. Fixed by the `SANDBOX_GIT_SHA` ladder, satisfying the pin rather than faking a non-production `RAILWAY_ENVIRONMENT_NAME` — which would widen a production latch for a sandbox's convenience. *(Breaks Modal too.)*
3. **`/api/dev/*` 404s under `NODE_ENV=production` with no env escape**, so the `--auth e2e` dev-login bridge is dead; it becomes a sixth step-20 stanza gated on `NEURA_SANDBOX_E2E_AUTH`.

The change is **purely additive** — with none of the new variables set and a `*.w.modal.host` URL, every decision the script makes is the one it made before — so ADR 0001 §3's "repobox does not modify the platform harness" survives intact: repobox does not modify it, and it gains a preflight (**`hosted_start_script_incompatible`**, new in PR7 and distinct from the existing `hosted_start_script_missing`, which answers "the checkout has no `start.sh` at all") so the dependency is a named refusal at second zero rather than a wasted budget.

## 7b. A1 — the checkout lock under a resume model (2026-09-20)

**What this amends.** §7 decides that `stack up` creates once and resumes thereafter. It did not say what happens to the *checkout lock* across that boundary, and the answer inherited from ADR 0001 made the resume unreachable. Found in review on PR 295, before the runtime could boot anything; recorded here so the next runtime inherits the reasoning instead of rediscovering it.

**The rule, stated.** `CheckoutLock::retain()`-on-success is correct for a create-only runtime and wrong for a resume-based one. ADR 0001 hands the lock to the sandbox's lifetime because under Modal a second `stack up` from one checkout is a second billed sandbox, and the retained lock is the thing that refuses it. Under Daytona a second `stack up` from one checkout is the **resume of the same sandbox** — §7's whole point — and the sandbox reaches a resumable state on its own, because `auto_stop_interval` fires after an idle hour without telling anybody. So the lock a completed launch retained was still on disk when the resume arrived, and the resume was refused `hosted_checkout_lock_held` before it could read the record. The documented flow was reachable only by running `stack down` first, purely to unlock — one keystroke from `stack down --delete`, against a sandbox whose deletion destroys the synced worktree, the built bundle and the registered hostname.

**The lock is reclaimed, never bypassed.** `CheckoutLock::acquire_reclaiming` takes the lock back only when the lock on disk is **exactly** the one the record being resumed names, by checkout fingerprint **and** per-acquire nonce, and it does so through `remove_if_mine` — the same nonce-checked critical section every other removal in that module uses, so there is still one removal path. `acquire` is unchanged and still refuses outright, so **nothing about Modal moves**: this is a second entry point, not a weakening of the first.

**Why a live launch is safe.** The predicate is not "a resume may take the lock"; it is "this lock is the one that record published". A launch that is still running holds a nonce that no *resumable* record names. A create stamps its reservation with its own nonce before the control-plane call, but a reservation carries no `sandbox_id` and is therefore not resumable; a resume publishes a fresh nonce and writes it into the record only once the sandbox is back. The launcher reads the record **before** acquiring, which is what keeps the nonce it offers one launch behind a live one. The residual window is a second `stack up` that reads the record between a successful resume's record write and that process exiting: it costs a duplicate *resume*, which is idempotent, and never a duplicate create. That trade is deliberate — the failure it replaces was certain, and the one it admits is rare and harmless.

**Two further consequences of the resume model, found in the same review.**

- **A resume must not require the snapshot.** §6 records that snapshots auto-deactivate after two weeks of disuse; §7 keeps a sandbox for months. A preflight that resolves the configured snapshot unconditionally therefore refuses a perfectly healthy month-old sandbox with `hosted_snapshot_inactive`, naming an image the resume was never going to touch — it launches by recorded id. The snapshot leg runs only when the launch resolved to a *create*, and the create path resolves one itself when the preflight carried none, so a `stack down --delete` racing a launch cannot produce a create with no snapshot.
- **Only `running` is a successful start.** A resume that refuses merely the resumable phases lets `failed`, `absent`, `creating` and an unparsed token through as a successful resume, rewriting the record and reporting a stack that is back when it is dead or gone. A start succeeds on `running` and on nothing else; every other phase is refused by name. The same gate applies to create, and on both paths the record is written **before** the phase is judged, because a sandbox the control plane made must stay reachable by `stack down --delete` even when it came up failed. This is the launch-time half of the same rule §7's supervisor axis states for readiness: a sandbox the control plane calls healthy is not yet a stack that works.

- **A kept record must be able to reach the sandbox.** An ambiguous `create` — a timeout, a dropped response, a sidecar killed between the call and the answer — can report failure over a sandbox the control plane already made, so the launcher keeps its reservation rather than deleting the only local trace. But a reservation carries no `sandbox_id`, and with `auto_delete_interval` disabled a sandbox nothing can name is retained and billing until somebody finds it in a dashboard. The reservation's label set therefore carries **`launch_id`** — the only label that identifies one launch, where `workspace_id`, `environment` and `host_id` are shared by every sandbox this host ever made for this environment — and the create's error path makes one best-effort `recover` call that adopts the id into the kept record. It adopts on exactly one answer: the listing was **drained inside the guard** and held **one** match. An unreadable listing reports `looked: false` and adopts nothing, which is §7's "a failure to look is not an observed absence" read in the other direction — a failure to look is not an observed *presence* either — and two matches adopt nothing, because pointing `stack down --delete` at an arbitrary member of that set would delete a sandbox this launch did not make.

**§13 gains four rejected alternatives**, each of which was the shape this amendment replaces: retaining the lock unconditionally under a resume model; bypassing it on the resume path instead; gating a resume on the snapshot its sandbox was created from; treating any accepted `start` as a successful resume; and keeping a record that cannot name the sandbox it is the handle for.

## 7c. A2 — the sync mechanism: a git bundle, cloned in the sandbox (2026-09-20)

**What this amends.** §2 and §5 decide that code reaches the sandbox as a mtime+size manifest, a delta tarball, one streamed upload and an in-sandbox `tar --zstd -x`. **That mechanism is withdrawn.** Code now reaches the sandbox as a **git bundle** built from a non-invasive snapshot commit of the dirty worktree, uploaded once per repository, and **cloned in-sandbox**; a re-sync is a thin bundle fetched onto that same clone. Evidence: `10-gap-map.md` §B Goal 1 and §C.1–C.2 (the non-invasive recipe and the measured bundle shapes), and `11-risk-probes.md` experiments 1 and 2 (1 GiB uploaded intact at ~40 MiB/s; `git clone --branch snap` from a bundle in **0.18 s**, `HEAD` exactly the snapshot commit).

**Why the mechanism changed.** The tarball path was chosen because the worktree is the source of truth and `git archive HEAD` drops uncommitted edits. A snapshot commit keeps that property — the dirty tree is what gets committed — and buys three things the tarball could not: the sandbox gets a real `.git`, so the frontend's release stamper resolves a sha and `SANDBOX_GIT_SHA` becomes a confirmation rather than a crutch; a re-sync is `git fetch` of a thin bundle with correct deletion semantics for free, retiring the hand-rolled manifest, its `deletions` list and the `--force` escape hatch its own false negative required; and an agent working inside the sandbox can `git diff`, `git commit` and `git log`. Measured cost: **45.9 MiB across three repos on a cold boot** (~3 s of host CPU), **5.0 MiB and under 0.4 s warm**. A bundle carries only committed content, so the one gitignored-but-needed file — the frontend `.npmrc` — stays a single `fs.upload_file` with the exclude-then-re-add two-step unchanged.

**Five probe facts the implementation must honour**, each of them cheap to lose and expensive to rediscover:

- `git add -A` with exclude pathspecs **exits 1** whenever an exclude names a gitignored path, while still writing the correct index. Filter the pathspec list through `git check-ignore`; `--force` is an actively harmful fix, because it stages every unnamed gitignored path.
- `git bundle verify` exits **1** for a missing prerequisite *and* for "need a repository". Match the `Repository lacks these prerequisite commits` text on stderr, never the exit code.
- `git clone --branch snap` leaves `snap` checked out, so the prescribed `fetch refs/heads/snap:refs/heads/snap` is refused with exit 128. The re-sync is `fetch --no-tags <bundle> 'refs/heads/snap'` then `reset --hard FETCH_HEAD`.
- `process.exec` runs as **root** while the sandbox's interactive user is `daytona` (uid 1000) and the image ships no `safe.directory`, so a clone made through `exec` is unusable from the web terminal until it is chowned.
- No `git clean -xfd` on re-sync: `.venv` and `node_modules` surviving a warm reboot is the property that justifies the long-lived design.

**Three roots, explicit, and nothing is pushed.** The three checkouts are named by flag — `--frontend-root` and `--harness-root` beside the current checkout — and **there is no discovery**; `NEURA_MODAL_FRONTEND_ROOT` survives only as Modal's existing fallback. The snapshot commit is written through a scratch git dir with an `alternates` file and a temp index, so the user's index, `HEAD`, reflog, refs and object store are untouched — six invariants captured byte-identically before and after, on a 52-file dirty tree. **Nothing is pushed to GitHub**: the bundle's only destination is an upload into the sandbox. Linked worktrees are the normal case, so the alternates path comes from `git rev-parse --path-format=absolute --git-common-dir`, never from `"$R/.git/objects"`.

**Where the superseded text sits.** §2's "sync, not bake" paragraph, §5's "Sync is tarball + exec" and its delta-selection rule, §12's PR6, and §13's per-file / `git archive` / content-hash rows are each marked in place rather than deleted. Everything else those passages decide — the worktree over `HEAD`, one streamed upload, the ignore union enforced once at the only step that uploads, the `.npmrc` two-step, `timeout` always passed to `exec` — survives unchanged. PR6 is re-planned as E3a + E3b in `10-gap-map.md` §D.

## 7d. A3 — the base snapshot is toolchain-only; data is restored at boot (2026-09-20)

**What this amends.** §6's **two snapshot lineages**. The `neura-data-YYYYMMDD` lineage is **dropped**, and with it the scheduled data refresh, the tag-retention policy for data tags, and the tenancy-gated promotion that guarded it. One lineage remains: `neura-base-YYYYMMDD[-n]`, **toolchain-only — no code, no data, no secrets** — built by `crates/repobox-runtime-daytona/image/publish.sh`, which asserts the shape on the snapshot and refuses a non-`ACTIVE` result. It is rebuilt **only when the Dockerfile or its pins change**; a staging push never needs a new snapshot. Evidence: `10-gap-map.md` §D and §B Goal 3, `11-risk-probes.md` experiment 4, and `publish.sh` itself.

**Why.** The preprod dump is **16 MiB**, fetched host-side and uploaded, restored by `pg_restore` in **4 s** host-side and **1 s** in-sandbox at `-j 4` (`12-clone-measure.md`). That does not justify a second lineage, a refresh job, a retention policy and a promotion gate. Restoring at boot is also *fresher* — the data is as current as `latest.json`, where a snapshot is as current as its last refresh run — and it keeps the binding constraint, the **10 GiB per-sandbox disk cap**, available to `node_modules`, the Next build, Postgres and MinIO. §6's one non-negotiable is not weakened but retired with the lineage it guarded: the RLS parity gate still runs, at boot, inside the sandbox, against `preprod.dump.meta.json`'s **exactly eight** keys, and any extra key in that file is a `FATAL: RLS fingerprint incomplete` — integrity metadata belongs in the manifest sidecar, never the meta file. `stack snapshot refresh` therefore stops being a data-promotion verb.

**A live correction to §6's mechanics.** A **RUNNING** container sandbox can be snapshotted: `create_snapshot` succeeded on a `STARTED` sandbox in **5.2 s**, reached `ACTIVE` on the first poll, and **captured files written into the live filesystem** — markers inside and outside `/workspace` both survived into a child sandbox created from it in 2.1 s. The stop-then-wait-then-snapshot sequence is unnecessary. `fork`, by contrast, is **server-refused** for these sandboxes. Two smaller facts: the reported snapshot `size` is coarse and is not a delta measurement, and creating a sandbox from `neura-base-20260919-2` took **3.4 s** to `STARTED`. Unchanged: snapshots auto-deactivate after two weeks of disuse, and `hosted_snapshot_inactive` stays a distinct code from `hosted_snapshot_missing`.

**Considered and not adopted:** baking three `git clone --mirror` repositories into the base snapshot, which would cut a cold boot from 45.9 MiB to about 5 MiB. It is in tension with the toolchain-only invariant `publish.sh` asserts, and the invariant is worth more than 40 MiB and three seconds on a first boot. The thin-bundle machinery of A2 is what makes the *common* case — a warm re-boot of a long-lived sandbox — cost 5 MiB, and the mirror would only ever help the first one.

## 7e. A4 — preview posture, token scope and the desktop, as measured (2026-09-20)

**What this amends.** Nothing in §5's decision; it confirms it live and sharpens three details. Evidence: `11-risk-probes.md` experiment 3.

**Private by default, per-port signed URLs as the sharing primitive.** A bare request to the standard preview host is refused — **but not always with the 401 recorded here.** With a browser `User-Agent` it is a **307 to `api.auth.daytona.io`**, Daytona's own account login; experiment 3 used curl's default agent and saw only the 401 arm. The correction and what follows from it are §10a, measured on the branch that shipped this. `create_signed_preview_url(port, expires_in_seconds)` is **port-scoped**: its 16-character token rides in the hostname rather than a header, opens bare in a browser address bar, and **401s on every other port of the same sandbox** — verified against the web terminal on 22222 and the toolbox API on 2280 with a URL signed for 6080. `stack url` mints one per invocation, at the 3600 s default of §5, and persists nothing.

**The sandbox-wide standard token is never emitted and never persisted.** Holding it is holding the sandbox: with the token issued for 6080, the **web terminal on 22222** answered 200 with an interactive root shell, the **toolbox API on 2280** answered with its version JSON, and the **recordings UI on 33333** answered 200. It must be a redaction rule, and the record's no-token-field property is reaffirmed. **Correction to the last sentence as originally written:** no shipped surface prints it at all. `stack url --header` prints the `X-Daytona-Skip-Preview-Warning` pair — a constant, not a credential — and `PreviewSet::token_scope` can only answer `port` or `none`, with a test asserting `sandbox` is unreachable. The sandbox-wide token is fetched, used to derive nothing, and dropped.

**`--public` is create-time and irreversible.** `Sandbox` has no `set_public`, so an operator who expects to flip it later must delete and recreate — which under §7 destroys the synced worktree, the built bundle and the registered hostname. The flag's help and the `hosted_preview_public` event say so — named for the preview it changes rather than for the sandbox, because what it warns about is which URLs answer. (`hosted_sandbox_public` is a name nothing emits; the event ledger below is authoritative.)

**The desktop is Daytona-native, and two of its ports were guessed wrong.** `start.sh` contains no X11, VNC or noVNC at all; the capability is `computer_use`, which started in **8.09 s** with four managed auto-restarting processes (`xvfb`, `xfce4`, `x11vnc`, `novnc`). noVNC listens on **6080**, as §5's ladder expected — but the URL handed to a human must be **`<preview>/vnc.html`**: the preview root serves websockify's own directory listing, which is useless and a small information leak. VNC is **5901** over IPv4 (`x11vnc -rfbport 5901`); 5900 exists only as an IPv6 bind, so anything hardcoding 5900 fails to connect. PR9's rule stands: never sign a URL for a port that is not listening, and report `desktop_port_source`.

## 7f. A5 — Sources correction, and the questions this round closed (2026-09-20)

**The spike is gone.** `crates/repobox-runtime-daytona/spike/` was gitignored, never committed, and the worktree holding it has been reaped: **it no longer exists on disk**, and nothing may be re-read from it or cited as re-runnable. The surviving references are the research documents `01`–`11` under `thoughts/research/2026-09-19-daytona-repobox/` and the crate itself. The measurements this ADR quotes from the two live runs stand as recorded; what is lost is the ability to re-run them from that tree. The Sources line above is corrected accordingly.

**Closed since acceptance.**

| Was open | Answer |
|---|---|
| §15 #1 — does `delete_session` kill a running remote child, or does `\x03`? | **`delete_session` kills it.** A `sleep 300` went from 2 processes to 0 across the delete. §8.2's interim policy is now the measured one. The same experiment settled the session path generally: sessions surface a real `exit_code`, separate stdout from stderr, and stream per line live; the raw `output` field is a multiplexed stream (`\x01\x01\x01` / `\x02\x02\x02` prefixes) that must never be parsed by hand, and `process.exec` merges the two streams with no separator. `get_session_command_logs_async` takes **four** arguments — both handlers are required. |
| §15 #3 — who produces the preprod dump? | **platform `scripts/repobox_dump_refresh.sh`** (platform PR #1515) publishes the object set and `latest.json` under the layout `docs/r2-convention.md` fixes; the consumer is the `dump_fetch` sidecar verb, which fetches host-side, verifies sha256 against the manifest and uploads. R2 credentials stay on the host. See `docs/runbooks/daytona-dump-refresh.md`. |
| §15 #5 — does the data fit in 10 GiB? | **Yes, with room** (`12-clone-measure.md`). Clone mode was restored on a live sandbox that had already booted the full stack: the footprint went from **3.2 GiB used / 6.9 GiB free** to **3.5 GiB used / 6.6 GiB free**, so the data costs about **240 MB** over an empty cluster (124 MB restored + 129 MB WAL − 41 MB for the cluster itself). `pg_restore -j 4` took **1 s** with zero errors and the RLS parity gate passed. The squeeze is the toolchain at ~2.8 GiB — `node_modules` 1.3 GiB, `.next` 489 MB, `.venv` 480 MB, the uv cache 456 MB — not the data, which would have to grow about 25× before the cap binds. WAL is the part that moves: `max_wal_size` defaults to 1 GB, so a write-heavy session can add ~900 MB before checkpoints recycle it. |
| §15 #7 — does `/tmp` survive a stop/start? | **Yes — observed** (`12-clone-measure.md`). A sandbox stopped overnight was started and still held `/tmp/pgdata`, `/tmp/temporal.db`, `/tmp/minio-data` and `/tmp/public-url`, all timestamped the previous day, alongside the whole `/workspace` tree with `node_modules`, `.venv` and `.next`. Nothing was reset. The reason is structural: **`/`, `/tmp` and `/workspace` are one 10 GiB overlay filesystem** — no tmpfs and no separate volume — which also means every byte anywhere in the sandbox counts against the single cap. The env-first URL contract stands on its own merits, not as a hedge against this. |
| §15 #11 — the WorkOS redirect-URI runbook does not exist | It does now: `docs/runbooks/daytona-workos-redirect.md`, alongside runbooks for the snapshot rebuild, the dump refresh and the sandbox lifecycle. |

**New, and required by clone mode: `NEURA_PG_MAJOR=18`.** The base snapshot ships PostgreSQL **18 only**, while `scripts/modal_neura_start.sh` defaults `PG_MAJOR` to 16. The first live clone restore died on `/usr/lib/postgresql/16/bin/initdb: No such file or directory`, so the launcher must export `NEURA_PG_MAJOR=18` (`12-clone-measure.md`; documented in platform's `MODAL_SANDBOX.md` by platform PR #1516). This is a sixth boot variable beside §7's five, and it fails loudly rather than silently, but it fails after the sandbox and the sync have already been paid for.

**New, and decided in PR11: a restart is a verb, not a relaunch.** `stack restart [frontend|api|worker|all]` and `stack sync --restart` re-run `scripts/modal_neura_restart.sh` inside the sandbox, at marker `# repobox-start-contract: 3`. The refusal is a *separate* floor from the launch's: a revision-2 checkout boots perfectly and must keep booting, it simply has nothing to restart from, so `REQUIRED_RESTART_CONTRACT` is its own constant and a launch is never refused over a verb it does not use. The sidecar gains no verb — a restart is one argv in one session with one exit code, which is exactly what `exec` already implements, guards included, and a second Python verb would be the same ninety lines diverging from the first fix onwards. What is restart-specific lives in `crates/repobox-runtime-daytona/src/restart.rs`: the argv, the `reason=` parsed off the stream, and the readiness legs each service invalidates.

**New, and decided here: a local harness installs from its worktree.** `--harness-root` makes `/workspace/neura-harness` the source of `axon-harness` instead of the `v1.3.0` git tag pinned in `platform/pyproject.toml`. The mechanism is `uv sync --frozen --all-packages --all-extras --no-install-package axon-harness`, then `VIRTUAL_ENV=/workspace/platform/.venv uv pip install --no-deps -e <sdk>`. It works because the supervisor runs **exactly one** sync and every runtime invocation after it passes `--no-sync`, so the editable install is never displaced; skipping the package at sync time also means the private git tag is never cloned, removing the token rewrite from this dependency's path. The two alternatives were measured and rejected: rewriting `[tool.uv.sources]` before the sync makes uv install the git tag anyway, **silently, with no error and no warning**, and `UV_OVERRIDE`/constraints are resolution-time inputs that `--frozen` reads and ignores. The hook is a platform change (`scripts/modal_neura_start.sh`, variable `NEURA_HARNESS_SDK_PATH`, marker `# repobox-start-contract: 2`, platform PR #1516), additive and inert when the variable is unset, and repobox preflights the marker so a checkout without the hook refuses at second zero instead of booting the pinned tag. **Residual risk:** `--no-deps` leaves the editable SDK's own dependency floors unchecked, so a local harness needing a newer dependency than the lock pins fails at import, not at install.

**Both of the above are now proven live, not merely decided** (`13-e2e-proof.md`). `NEURA_PG_MAJOR=18` is set by the launcher on every boot, so the `initdb` failure this amendment describes can no longer happen and no longer "fails after the sandbox and the sync have already been paid for" — the sentence describes a launcher that does not exist any more. And the harness hook ran end to end on a live sandbox:

```
[supervisor] harness SDK: /workspace/neura-harness/packages/sdk — excluding axon-harness from the sync
 + axon-harness==1.3.0 (from file:///workspace/neura-harness/packages/sdk)
[supervisor] axon resolves to /workspace/neura-harness/packages/sdk/src/axon/__init__.py
[supervisor] [+6s] harness_sdk_editable
```

## 8. Exec, logs, and the argv regression

**`process.exec` is buffered and does not separate stderr**, so a caller's `stack exec` and all of `stack logs` go through the session path: `create_session` → `execute_session_command(run_async=True)` → `asyncio.run(get_session_command_logs_async(...))` → read `exit_code` from `get_session_command`. The streaming call is `async def` even in the sync SDK, so each streaming verb contains exactly one `asyncio.run` phase. `stderr` separation survives on that path, so `hosted_log`'s `{binding, stream, line}` is unchanged. The buffered `exec` is used only for short internal commands (tar extract, `rm`, `ss -ltnp`).

A7's rule is unchanged: **the sidecar does not fabricate an exit code.** An unreadable status returns nothing and the launcher's fail-closed guard runs.

**Backpressure inverts.** Modal needed a bounded queue because two reader threads outran the emitter and an unbounded queue OOM-killed the sidecar on a `cat` of a large log. Here the SDK drains the WebSocket and calls handlers inline, so a slow emit backpressures the socket. The per-line cap (20 000 chars, deliberately wider than the 8000-char display bound so the classifier sees the whole line) is kept regardless: it is a property of the host process, not of the vendor. Whether the SDK buffers unboundedly internally is an open question (§15).

**Cancellation is unverified.** (**Superseded by A5, §7f**: `delete_session` was measured killing a running child.) `delete_session` and `send_session_command_input(…, "\x03")` are the candidates; which actually kills a remote child is **not established from source**. Until it is proven, `stack logs --follow`'s interrupt ends the *local* read and the contract says the remote command may keep running to its own deadline — which is already what `stack exec` promises (A6/A7).

### 8.1 The argv regression

**`ExecuteRequest.command` and `SessionExecuteRequest.command` are both `StrictStr`. There is no argv field anywhere in the toolbox wire models.** Modal passes argv as a vector the whole way down on purpose, and that property **cannot be preserved**. This is a genuine security regression versus Modal and the agent contract must say so rather than imply parity.

Decisions: quoting happens **on the Python side, once, in the sidecar**, via `shlex.join(argv)` — not in Rust. Rust serialises the argv *vector* into the request JSON exactly as it does for Modal, so the Rust↔sidecar boundary is unchanged and the vector is still what travels; the flattening happens at the last possible moment in the one place that must do it. Quoting in Rust would mean two implementations of shell quoting and a JSON payload that is already a shell string — harder to audit and impossible to re-check. Workdir is composed in the same place (`cd {quote(workdir)} && exec {join(argv)}`), and A7's rule that the verb echoes the directory it used still applies.

It is backed by an **adversarial test table**: `;rm -rf /`, `$(id)`, backticks, `&& curl`, `|tee`, a newline, a single quote, a `$'…'` form — each asserted to arrive at the fake SDK as one argument with its metacharacters literal, verified by re-parsing the command string with `shlex.split` rather than by substring. That test is the only thing standing where Modal had a type.

### 8.2 Cancellation: the policy adopted

`delete_session`'s kill semantics remain **undocumented** and neither live run exercised a child that refused to die. The interim policy, taken from the spike rather than invented: `delete_session(sid)` on the session repobox created (idempotent; `DaytonaSessionEndedError` means the command finished first), and **stragglers swept by `start.sh`'s own `sandbox_teardown()`** on the next boot via `SANDBOX_RESET=1` — which is strictly better than a launcher-side kill, because the script knows its own processes and paths and a host-side `pkill minio` would be guessing at both. The launcher also deletes its stale `neura-supervisor-*` sessions on every resume so a leak cannot accumulate. Until step 1 is proven, `stack logs --follow`'s interrupt promises only a local stop, which is already what `stack exec` promises (A6/A7).

## 9. What stays untouched

- **`crates/repobox-process`.** Not a line. `RuntimeLogStream` keeps owning a `Child`.
- **`RuntimeDriver`'s method set.** No sync, url, desktop, exec or logs method added, so the object-safety test and `FakeDriver` are untouched.
- **`scripts/modal_neura_start.sh` is not modified *by repobox*** — the hosting-neutral work lands in platform as its own change (§7a), purely additively, and repobox keeps writing the two URL files so the unmodified script still works.
- **`repobox-provider-xata`**, **`crates/repobox/src/secrets.rs`**'s structure (it gains one path), and the agent-skills.
- **Existing Modal records on disk** stay at `hosted/modal/`. No migration.
- **`--hosted`'s clap shape** — `Vec<String>` with `ArgAction::Append`.

## 10. New error codes

**Twenty**, each with a row in `docs/agent-contract.md` and a pin in `contract_docs.rs`. Full text and agent actions in `03-crate-design.md` §5. A code exists from the increment that introduces it: the fifteen marked **landed** are on this branch today; the three marked **removed** were deleted with `--data clone` (addendum A6) and are not in the catalog; the other two arrive with their own PR, and nothing may cite them as current behaviour before then. Each exit here is the one the catalog assigns, which the contract-docs test pins — three of them are not the exit this table predicted before the code existed.

| Code | Exit | First PR | On the branch |
|---|---:|---|---|
| `hosted_runtime_unknown` | 2 | PR2 | landed |
| `hosted_runtime_conflict` | 2 | PR3 | landed |
| `daytona_api_key_missing` | 2 | PR5 | landed |
| `hosted_snapshot_missing` | 2 | PR5 | landed |
| **`hosted_snapshot_inactive`** | 2 | PR5 | landed |
| `hosted_sandbox_stopped` | 1 | PR5 | landed |
| `hosted_quota_exhausted` | 2 | PR5 | landed |
| `hosted_data_dump_unsupported` | 2 | PR10 | removed |
| `hosted_data_dump_unavailable` | 2 | PR10 | removed |
| `hosted_data_dump_invalid` | 2 | PR10 | removed |
| `hosted_bundle_failed` | 1 | PR6 | landed |
| `hosted_sync_failed` | 1 | PR6 | landed |
| **`hosted_restart_failed`** | 1 | PR11 | landed |
| `hosted_preview_unavailable` | 2 | PR7 | landed |
| `hosted_desktop_unavailable` | 2 | PR9 | landed |
| `hosted_desktop_port_unknown` | 2 | PR9 | landed |
| `hosted_sync_refused` | 2 | PR6 | planned |
| **`hosted_start_script_incompatible`** | 2 | PR7 | landed |
| **`hosted_supervisor_exited`** | 1 | PR7 | landed |
| `hosted_snapshot_refresh_failed` | 1 | PR10 | planned |

`hosted_restart_failed` is the fourth member of that family and the only one raised against a **healthy** sandbox: the control plane is fine, the supervisor is fine, and one service did not come back from
`scripts/modal_neura_restart.sh`. Its suggestion says so out loud — do not `stack down` — because the launch-shaped advice the other three carry would tear down a working stack to fix a failed `bun run build`.

`hosted_sandbox_exited` (Modal's), `hosted_sandbox_stopped` and `hosted_supervisor_exited` are **three distinct things** and stay separate. A Modal sandbox whose entrypoint exited is gone and its work is lost; a Daytona sandbox that auto-stopped is resumable with its filesystem and hostnames intact; a Daytona sandbox whose *supervisor* died is healthy and resumable while the stack inside it is dead behind a permanent 502. One code for any two of them would send an agent to the wrong verb — and the third is the one the live run actually hit.

New events under the existing `stream-v1` envelope (`schema_version` stays 1): `hosted_runtime_alias_deprecated` (landed with PR3), then `hosted_launch_options` and `hosted_quota` (PR5), `hosted_sync_plan` and `hosted_sync_applied` (PR6 — one plan per root *before* its upload rather than a separate `hosted_sync_uploaded` after it, because a progress line that arrives at the end of a 46 MiB upload is not progress), then `hosted_sync_summary` (PR6, whose payload gains `restarted` with PR11), `hosted_preview_public` and `hosted_preview_host` (PR7 — the public posture's event is named for the preview it changes, not for the sandbox, because what it warns about is which URLs answer), `hosted_record_stopped` (PR8), `hosted_restart_start`, `hosted_restart_done` and `hosted_restart_skipped` (PR11 — a restart's progress is the script's own stdout, streamed as `hosted_log` with `source: "restart"`, and the bracketing events are what let a reader tell one service's output from the next), and `hosted_snapshot_plan`, `hosted_snapshot_build`, `hosted_snapshot_gate` and `hosted_snapshot_ready` with their own increments. Data never includes file paths, secret values, signed URLs, preview tokens, or the contents of anything synced.

## 10a. The browser posture, measured (2026-09-20)

**Supersedes the bare-401 sentence in §7e/A4, and is the answer §5 and §13 both deferred.** Full run in `13-e2e-proof.md`.

`SANDBOX_PUBLIC_URL` and `SANDBOX_MINIO_PUBLIC_URL` are the **standard** preview hostnames in both postures, never the signed one. The experiment §5 left open — does loading a signed URL authorize the standard host in the same browser session? — was run against the shared probe sandbox and the answer is **no**: a signed URL sets no cookie at all, so there is nothing to carry.

Two corrections to `11-risk-probes.md` experiment 3 come with it. The standard host's bare refusal is **not** always 401: with a browser `User-Agent` it is a **307 to `api.auth.daytona.io`**, Daytona's own account login, and the earlier probe saw only the 401 arm because it used curl's default agent. And the signed URL's 200 is per-request rather than a session — it is scoped to the one port in its hostname label.

So the decision is forced rather than chosen. A signed label is a fresh random value on every mint with a ceiling of 24 hours; baking one into the sandbox's environment would put an expiring, unregisterable origin into every absolute link the app emits, every `MinIO` signature and every identity-provider redirect, and a redirect URI that changes hourly can never be registered at all. The standard hostname is stable across stop/start because the sandbox id is, which is what an origin has to be.

The consequence is reported on `hosted_boot_plan` as `browser_posture`, `private_signed_entry` or `public_bare`, because it decides what an operator can do:

- **private (default)** — agents and `curl`, through the signed URL or the token header, plus single-page browser loads through the signed URL.
- **`--public`** — everything, including a browser sign-in flow and `MinIO` presigned URLs.

**Private mode cannot do a full browser session, and that is structural.** A WorkOS sign-in needs a registered redirect URI. And `MinIO` presigned URLs are signed for the public `:9000` origin: measured in-sandbox, `mc alias set` against `$SANDBOX_MINIO_PUBLIC_URL` fails because the proxy refuses it without a token, a URL presigned for that host fetches `000` from inside the sandbox and would 401 from anywhere else, and the same object over loopback `:9100` fetches 200. Any flow that moves a file in a browser therefore needs `--public`.

## 11. Trait extensions — and `RuntimeLogStream`

**This ADR does not touch `RuntimeLogStream`, and does not introduce the `HostedIoDriver` that ADR 0001 §11 named as the allowed follow-up seam.**

ADR 0001 §11 said a later increment *may* add a parallel `HostedIoDriver` in `repobox-process`, and deferred it so PR5 stayed under 600 lines. Revisiting it with a second runtime in hand: **the seam is not needed.** What `stack.rs`'s Logs and Exec arms need in order to call a second provider is a *runtime-selection* trait, not a *stream-ownership* trait. `HostedRuntime` in `repobox-runtime-hosted` provides exactly that. Introducing `HostedIoDriver` would add a type to `repobox-process` that neither native, compose, `app.rs` nor `supervisor.rs` uses, to express polymorphism the shared crate already expresses — and would put a hosted concept into the crate ADR 0001 worked hardest to keep native-only.

`HostedRuntime` is object-safe and carries six post-launch verbs on an existing record: `provider`, `records`, `terminate_records`, `observe_sandbox_liveness_for_status`, `stream_hosted_logs`, `exec`. `HostedRuntimeRegistry` holds the boxed drivers and answers `resolve(provider)` and `holding_records(&[HostedRecord])`, so a record naming an undriveable provider is a refusal rather than a panic.

Three things are deliberately **off** the trait. **`launch`**, because Modal bakes an image and Daytona syncs a worktree into a snapshot, so their signatures do not converge and a lowest-common-denominator `launch()` would force one of them to lie about what it did; the launch path holds the one concrete runtime it built. **`checkout_lock_held`**, which stays an inherent method on the concrete runtime for the same reason — only the launch path asks it. And **the URL map**, which is a pure function of the record (`hosted_url_map` in `stack.rs`) and needs no driver at all. `DaytonaRuntime` additionally has inherent `sync`, `preview`, `desktop`, `quota` and `snapshot_*` methods, which Modal has no analogue for.

`DaytonaRuntime` implements `RuntimeDriver` as Modal does, and `restart()` returns `hosted_restart_unsupported` — for A6's reason plus one of Daytona's own: replacing a sandbox discards the synced worktree, the built bundle and the registered hostname, and the resume path exists precisely so you do not have to.

## 12. PR increment map

Each ≤600 non-test lines, with pre-declared splits. Full "must not" lists are in `03-crate-design.md` §10; PR5's builder brief is `09-pr5-spec.md`.

**PR0 — platform, not repobox.** `feat/hosted-neutral-sandbox-start` lands in `platform` (base `staging`): the env-first URL contract, `SANDBOX_HOSTED_PROVIDER` + the MinIO port map and nginx `Host` restore, `SANDBOX_GIT_SHA` + the release-gate ladder, `SANDBOX_RESET` + `sandbox_teardown()`, the step-20 preflight with declaration-resolved anchors, and the `preprod-clone`-without-a-dump refusal. **Two of its three fixes repair Modal as well.** PR7 cannot be verified without it; PR5 and PR6 can, because they do not boot a stack.

**PR1 — `repobox-runtime-hosted`: the extraction.** Pure move, zero behaviour change; Modal re-exports every moved symbol at its old path so `stack.rs` does not change. **A diff whose `cargo test` output differs in any way from `main`'s is a failed PR1.**

**PR2 — the `HostedRuntime` trait and the record-listing seam.** `list_records` over `hosted/<provider>/`, the registry, `impl HostedRuntime for ModalRuntime`, `hosted_modal_runtime` deleted and all nine sites converted, `hosted_runtime_unknown`.

**PR3 — the `--runtime` grammar.** `RuntimeSelector`, `resolve_runtime`, manifest `runtime.default`, §4's matrix and exclusion rules, `hosted_runtime_conflict`, alias deprecation, help, agent contract, `docs/cli-audit.json`. `--runtime daytona` parses and then refuses `hosted_runtime_unknown` — an honest placeholder.

**PR4 — the shared allowlist/ignore correction.** Its own PR **because it changes Modal's behaviour**: allowlist 23 → 24 names (the spike confirmed platform chat is broken without `VERCEL_AI_GATEWAY_API_KEY`), `/shared` added to `secrets.rs`'s paths, the ignore lists unioned, `image.py` and `modal_sidecar.py` re-pointed at the shared Python with no inline fallback, the five `DAYTONA_*` names added to the deny list, equality tests updated.

**PR5 — Daytona skeleton + lifecycle.** Crate, sidecar `reserve`/`create`/`start`/`stop`/`delete`/`poll`/`activity`, create from a named existing snapshot (existence **and** ACTIVE state), §7's intervals, the six-state collapse plus the supervisor axis's data shape, `stack down` stop-by-default + `--delete`, the quota preflight with the `null`-cap rule, five error codes, the fake-`daytona` fixture with its eight baked assertions. *Split:* **5a** lifecycle + state machine + record fields + fixture; **5b** quota preflight + `--delete` + prune floor + `activity`.

**PR6 — sync.** (**Superseded by A2, §7c**; re-planned as E3a + E3b in `10-gap-map.md` §D.) Manifest/delta/pack/upload/extract over **both trees**, `sync_push`, `stack sync` with `--force`/`--dry-run`, initial sync on `stack up`, the `.npmrc` two-step, the `zstd`-missing diagnosis, the frontend-touched notice. *Split:* **6a** manifest/delta/`sync_push` + initial sync; **6b** the verb, `--watch`, the keepalive timer.

**PR7 — boot, preview URLs, readiness. Depends on PR0.** §7's ordering and all five env variables, the `start.sh` marker preflight, `DEV_ALLOWED_ORIGINS` composition, standard hosts vs per-call signed URLs, `--public` and its warning event, record `ports`/`preview_hosts`/`public` (**and no token field**), the ready legs with the token on every leg, the supervisor-axis fast fail, `stack url`'s `--expires` and `--header`. *Split:* **7a** boot + env contract + preflight + readiness/supervisor axis; **7b** `preview.rs`, `--public`, `stack url`.

**PR8 — exec and logs over sessions.** The `asyncio.run` streaming phase, `shlex.join` plus the adversarial argv table, `on_stdout`/`on_stderr` → `hosted_log`, exit code from `get_session_command`, and §8.2's cancellation policy stated honestly rather than promised.

**PR9 — desktop.** `computer_use` start/status, the noVNC ladder (logs → socket → **6080 as the probed default**, with `desktop_port_source` and a listening check), `stack url --desktop`, the `Desktop` ready leg, two error codes. *Must not:* sign a URL for a port that is not listening, or report a default as a probe result.

**PR10 — snapshot lifecycle and prune integration.** `stack snapshot list|show|refresh|pin|activate`, builder restore + RLS gate + **stop before `create_snapshot`** + retention + `Resources` on the snapshot + the `zstd` assertion, `--data clone`, and the reap over §7's classification with `delete(wait=False)`, the drained-generator rule and the 30-day floor. Live smoke.

**Docs closer (not a 600-line PR):** runbooks for the scheduled snapshot refresh, snapshot re-activation, and the one-time per-workspace WorkOS redirect-URI registration, plus the `docs/architecture.md` line naming Daytona as the default hosted runtime.

## 13. Rejected alternatives

| Rejected | Why |
|---|---|
| `HostedRuntimeSelector::Daytona` behind `--hosted` | Doubles down on the grammar ADR 0001 §14 called the long-term footgun; doubles the binding-name collision surface. |
| Removing `--hosted modal` in this ADR | Breaks every existing dogfood invocation and doc for no correctness gain. |
| Precedence between `--runtime` and `--hosted modal` | A silent winner launches the wrong cloud. |
| Copying record/lock/reap/ready into the Daytona crate | ~4 400 duplicated lines carrying nine amendments of incident-paid correctness; the next fix lands on one copy. |
| A second redactor | A8 already merged two into one and stated why. |
| A per-provider checkout lock directory | Would silently permit two runtimes launching concurrently from one worktree. |
| The `HostedIoDriver` ADR 0001 §11 pre-authorised | Not needed; §11. |
| A `launch()` method on `HostedRuntime` | Modal bakes, Daytona syncs; a shared signature forces one to lie. |
| **`ephemeral: true`** | Forces `auto_delete_interval = 0`, destroying the synced worktree on the first idle stop. |
| **`auto_delete_interval` at 24 h** (this ADR's own first draft) | Under a long-lived design it is a data-loss device: it deletes a developer's synced worktree, built bundle and registered hostname after a day away. |
| **A non-zero `ttl_minutes`** | The parameter exists, and using it would kill a long-lived sandbox mid-life. |
| **`stack down` deleting by default** | Destroys the compiled-in hostname and the WorkOS registration for what is normally "I am done for today". |
| Per-file `fs.upload_files` for sync | Thousands of simultaneous file handles, and it preserves neither modes, symlinks, nor empty directories. Still rejected under A2 (§7c), which uploads one bundle per repo. |
| **`git archive HEAD` for sync** | Ships the last commit and silently drops every uncommitted edit — the entire content of a working session. The reason survives A2 (§7c): the bundle carries a snapshot **commit of the dirty worktree**, not `HEAD`. |
| Content-hash delta selection | Costs more than the upload it saves; `--force` covers the false negative. Moot under A2 (§7c): the prerequisite of a thin bundle is a commit, not a heuristic. |
| Syncing `.git` | Large and churny; the worktree is the source of truth. Recorded as a negative consequence. |
| **Persisting a signed preview URL in the record** | Puts an expiring credential on disk for the record's lifetime. |
| **Using a signed URL as the MinIO presign endpoint or the WorkOS callback** | SigV4 signs the host and Next inlines it at build; both would expire with the token. |
| **The SDK's 60 s default preview expiry** | Unusable for a human who has to paste a link. |
| A 0600 bundle file as the v1 secret channel | Its only advantage over `env_vars` is bounded by the same org API key that can `exec` in the sandbox anyway, and it costs a second upload, a permissions call, an unlink on every crash path, and a `start.sh` change ADR 0001 §3 forbids requiring. Kept as a named hardening follow-up. |
| `DAYTONA_API_KEY` inside the sandbox | Control-plane credential; a sandbox holding it can create and delete sandboxes. |
| An implicit `Daytona()` with no config | Its env reader parses `.env`/`.env.local` from **cwd**, so a stray file in a worktree could redirect which account repobox launches into. |
| Porting `ABSENT_MARKERS` substring matching | Daytona types its absence; a string table would be strictly weaker and would drift. |
| **Asserting absence from an accepted `delete(wait=False)`** | The exact "failed to look ≠ observed absence" inversion A9 closed. |
| Reporting `stopped`/`archived` as absent | Deletes the record while storage keeps billing. |
| Reusing `hosted_sandbox_exited` for a stopped sandbox | Sends an agent to `stack down` for a sandbox it should have resumed. |
| **Passing `Resources` to `create()` on the snapshot path** | Silently ignored; every sandbox would come up at the account default. |
| **`create_snapshot`'s 60 s default timeout** | Far too short for a preprod-sized filesystem. |
| **Hardcoding noVNC port 6080** | Not in the SDK at all; a signed URL for a dead port fails in a browser with no diagnosis. |
| Quoting argv on the Rust side | Two shell-quoting implementations and a JSON payload that is already a shell string. |
| Promoting a snapshot whose tenancy gate failed | Ships preprod data into 5–10 concurrent sandboxes with the gate unproven. |
| Replacing the snapshot tag in place | A bad dump would be unrevertible without a rebuild. |
| Designing the preprod dump **producer** here | Blocked on a BYPASSRLS credential decision (platform#714) that is not repobox's to make. Still rejected, and now moot: platform owns the producer (A5, §7f). |
| Requiring a `start.sh` change for the URL handoff | ADR 0001 §3: repobox does not modify the platform harness. Writing the files before the supervisor starts achieves it without one. |
| Leaving `DEV_ALLOWED_ORIGINS` at `*.w.modal.host` | Every browser request from a Daytona host fails CORS, silently, in the browser. |
| Dispatching read verbs on `--runtime` instead of the record | Lets an operator assert a provider the record contradicts. |
| A Rust Daytona HTTP control-plane client | ADR 0001 §12's reason: re-specifies the SDK's semantics and drifts. |
| A big-bang PR | ADR 0001 §13: phases fail by big-bang. |
| **`public=true` as the default posture** | The sandbox's database holds preprod-derived data and the standard hostname is world-reachable the moment it is set. Private is the default; `--public` is a human's explicit decision. |
| **A `preview_token` field in the record** | The token rotates on every stop/start, and pause — which would have preserved it — is unavailable for container sandboxes. A persisted token is a stale credential that reads as current. |
| **Reading `max_disk_per_sandbox: null` as "unlimited"** | It means "not reported". The control plane refuses at create time with a 400 the preflight exists to prevent. |
| **Daytona org `secrets` for credential delivery** | They substitute placeholders in **HTTPS request headers only**; bodies and query strings pass through unchanged. They cannot deliver a database password or an S3 key to a process at all. Ruled out, not deferred. |
| **`auto_stop_interval` at 120 minutes** | Auto-stop fires even with internal processes running, so a longer idle window buys billing rather than safety. 60 plus an explicit `refresh_activity` keepalive is the honest shape. |
| **Snapshotting a running container sandbox** | `create_snapshot` is cold-only for containers; the stop is mandatory, not an optimisation. |
| **Treating a `started` sandbox as a healthy stack** | nginx binds last, so a dead supervisor is a permanent 502 behind a perfectly healthy sandbox. The supervisor axis exists because run 1 ended exactly there. |
| **Booting without preflighting `start.sh`** | The same failure costs a 45-minute readiness budget and ends with no diagnosis. |
| **Retaining the checkout lock unconditionally, as ADR 0001 does** (A1) | Correct for a create-only runtime and wrong for a resume-based one: the sandbox auto-stops on its own, so the retained lock refuses the resume §7 exists to provide, and the only recovery is a `stack down` one keystroke from `--delete`. |
| **Bypassing the checkout lock on the resume path** (A1) | "A resume may take the lock" is not a predicate — two concurrent resumes would each start the sandbox and each rewrite the record. The reclaim is keyed on the lock the resumed record names, fingerprint and nonce both. |
| **Gating a resume on the snapshot its sandbox was created from** (A1) | A resume launches by recorded id and names no snapshot, and snapshots deactivate after two weeks (§6), so a healthy month-old sandbox would be refused over an image it was never going to touch. |
| **Treating any accepted `start` as a successful resume** (A1) | `failed`, `absent`, `creating` and an unparsed token all become "your stack is back" while it is dead or gone. Only `running` is a start. |
| **Keeping a reservation with no `sandbox_id` as the recovery handle for an ambiguous create** (A1) | A handle that names nothing is not a handle. The launch label plus one drained `recover` lookup is what makes the kept record reach the sandbox; adopting from an unreadable listing, or from two matches, would be worse than keeping nothing. |
| **`id in list(daytona.list())` as a proof of absence** | `list()` is a generator; a mid-iteration raise would convert a failure to look into an observed absence. |

## 14. Consequences

**Positive**

- One shared implementation of the checkout lock, the 0600 record, `proves_absence`, the readiness class and the redactor, so A4–A9's incident-paid correctness applies to both runtimes and the next fix lands once.
- `--runtime` retires a grammar ADR 0001 itself flagged as a footgun, before a third runtime makes it worse.
- The worktree becomes the source of truth: an edit reaches the sandbox in one upload instead of an image rebuild — **measured at 37 MB / 20 s cold, ~10 s warm**.
- **A stable hostname per worktree** removes a class of pain: the frontend bundle stays valid across sessions, the WorkOS redirect URI is registered once, and presigned URLs keep working. **Warm resume is measured**: `.venv` and `node_modules` survive, backend healthy +15 s, frontend build +71 s.
- **The posture question is decided with a measurement rather than deferred**, and the answer is the safe one: private by default, with a port-scoped signed URL — a *narrower* sharing primitive than the first draft believed existed.
- **The MinIO presign round-trip is proven end to end** (PUT→GET byte-identical) rather than described as verified by hand, and the fix lives in the sandbox so repobox's presign configuration is unchanged.
- The allowlist drift is closed at 24 names, so a repobox-hosted launch can finally run platform chat — the spike confirmed it could not before.
- The ignore drift is closed at the union, enforced once, at the only place that uploads.
- Quota becomes a computed, reported number with an explicit "reported or assumed" flag, instead of a hoped-for concurrency.
- `RuntimeDriver` stays object-safe; `repobox-process` is untouched — strictly more conservative than the `HostedIoDriver` ADR 0001 pre-authorised.
- Absence is typed, which removes the substring-drift class outright.
- **Two drifts that were silently breaking the certified Modal harness get fixed** as a side effect of PR0.

**Negative**

- **PR1 moves ~4 400 lines**, and a pure move is the least reviewable large diff there is; the only gate against a smuggled behaviour change is a test-output comparison, which is weaker than review.
- **PR4 changes Modal's behaviour** (allowlist and ignore list) in service of a Daytona ADR. Isolated, but a Modal user's launch composition changes.
- **This ADR has a prerequisite in another repository.** PR7 cannot be verified until PR0 lands in platform, and the sequencing is a coordination cost even though two of PR0's three fixes repair Modal.
- **No argv vector.** `shlex.join` in the sidecar is the mitigation and an adversarial table is the gate, but a test is weaker than a type, and this is a real regression against Modal.
- **`stack prune` is now the sole deletion authority.** Auto-delete is off by choice, so an abandoned worktree's sandbox is retained until someone prunes it — though an archived one is not billed.
- **Allowlisted secret values are readable by any holder of the org `DAYTONA_API_KEY`** for the life of the sandbox, which is now weeks. The mitigation is the allowlist's narrowness and the DENY list, not the channel; the bundle file remains available as hardening.
- **The standard preview token is sandbox-wide and is shell access** (it authenticates the web terminal and the toolbox API). Any `stack url --header` output is a shell credential, and the signed-URL default exists precisely to avoid handing one out casually.
- **Every stop rotates the token**, and pause is unavailable, so nothing about the credential is stable — only the hostname is.
- **A 10 GiB per-sandbox disk ceiling** that the quota API does not report, against a snapshot that must hold Postgres, MinIO, Temporal, `node_modules`, a Next build and two worktrees, with a preprod dump still to come. Raising it needs Daytona support.
- **Warm pools are forfeited** by the custom env, resources and root user this design uses.
- **Snapshots auto-deactivate after two weeks**, so an unused workspace's next `stack up` needs a re-activation step.
- **Cancellation of a remote command is unverified**, so `stack logs --follow`'s interrupt promises only a local stop.
- `.git` is not synced, so `git log` in a test or `git describe` will fail; `SANDBOX_GIT_SHA` closes only the instance that was breaking the boot.
- mtime+size delta selection has a real false negative under `touch -r`; `--force` is the only recovery and an agent has to know to reach for it.
- `--data clone` is unreachable until someone produces a published dump, which is blocked on a credential decision outside this ADR — **and it has never been run end to end**.
- **`--branch postgres` stays refused** even though A4's structural cause no longer applies under Daytona, so the refusal's message and its original reason have diverged.
- Two hosted runtimes means two sidecars, two Python dependency surfaces and two live smokes.
- A record naming a provider this build cannot drive is reported rather than acted on — honest, but an old binary can see a sandbox it cannot remove.
- **A new per-workspace human step exists**: registering the WorkOS redirect URI once per sandbox identity, and re-registering if a sandbox is ever deleted and recreated.

**Neutral**

- `scripts/modal_neura_start.sh` keeps its Modal-flavoured name while serving both runtimes.
- `DEV_ALLOWED_ORIGINS` is derived correctly and is **currently inert**, because `allowedDevOrigins` is a `next dev` input and the sandbox runs `next start`.
- Existing Modal records need no migration; `--hosted modal` keeps working indefinitely.
- Sandbox region is left to the account default (`us` on both live runs).
- Aggregate quota is not a constraint: 62 concurrent sandboxes fit at 4/8/10.

## 15. Open questions

**Closed before acceptance** (with what closed them):

| Was open | Answer |
|---|---|
| Is the standard hostname browser-reachable without the token header? | **No** — 401 bare, no cookie. `public=True` gives a bare 200 on the *stable* host. Posture decided: private by default, `--public` opt-in. A **port-scoped signed URL** is the sharing primitive the question did not know existed. |
| Where does `DAYTONA_ORGANIZATION_ID` live? | Nowhere new — it comes from `get_current_api_key().additional_properties["organizationId"]`. The env var stays an override. |
| Are Daytona org `secrets` a stronger primitive? | **Ruled out.** HTTPS request-header substitution only; cannot carry a credential to a process. |
| Can a sandbox reach its own preview URL? | **Yes** (200 with the token, 401 without). The endpoint split stays regardless. |

**Still open:**

1. **Does `delete_session` actually kill a running remote child, or does `\x03`?** ~~Undocumented and unexercised.~~ **Closed by A5 (§7f): `delete_session` kills it, measured.** Interim policy in §8.2 is now the proven one.
2. **Does the SDK buffer WebSocket log output unboundedly?** The docs' only related warning is that blocking callbacks cause **disconnections**, which suggests a dropped socket rather than unbounded growth — an inference, not a measurement.
3. **Who produces the preprod dump, with which BYPASSRLS credential?** ~~Blocked on platform#714.~~ **Closed by A5 (§7f):** platform `scripts/repobox_dump_refresh.sh` produces it. Where it lands once produced is settled by [`docs/r2-convention.md`](../r2-convention.md).
4. **Who runs the scheduled refresh?** Now with a deadline attached: snapshots deactivate after two weeks, so cadence and keepalive are the same question.
5. **Does `neura-data` fit in 10 GiB?** **Closed by A5 (§7f): yes — clone mode measured live at 3.5 GiB used of 10 GiB, 6.6 GiB free.** Reframed by A3: there is no `neura-data` lineage.  ~~Unmeasured, because `--data clone` has never run,~~ If it does not, the options are a support-raised cap, BYOC, or a subset dump — none of them a code change.
6. **Which egress tier is this org on?** Tier 1/2 egress is org-policed and not overridable per sandbox; a sandbox-level allow list is **strict**, so permitting our WorkOS domain would block npm, PyPI and GitHub unless each is enumerated. A boot that `uv sync`s and `bun install`s depends on the answer.
7. **Does `/tmp` survive a stop/start?** **Closed by A5 (§7f): yes, observed.** `/`, `/tmp` and `/workspace` are one overlay filesystem; a sandbox stopped overnight kept every file in `/tmp`.
8. **Region pinning** — account default today; a manifest key if desktop latency proves it matters.
9. **The `.git`-less sandbox** beyond the release stamp — carve-out, injected version stamp, or accepted limitation.
10. **Toolchain pins.** MinIO, mc, Temporal CLI, bun and uv are curl-piped "latest", and bun contradicts the repo's own `bun@1.3.14` pin. The snapshot is the natural place to fix it; this ADR does not.
11. **WorkOS redirect-URI registration** becomes once-per-workspace; ~~the runbook does not exist~~ — **written: `docs/runbooks/daytona-workos-redirect.md`** (A5, §7f).
12. **Snapshot data retention** beyond three tags.

**What live re-run #3 must confirm** (blocked on PR0): a **frontend 200** on the standard preview host with the release gate open and nginx bound; the **dev-login bridge** answering `/api/dev/*` under `NEURA_SANDBOX_E2E_AUTH=1` rather than 404ing; and **`source: "pepper"`** on the records a signed-in session writes — the application layer above the S3 round-trip the spike already proved. Everything else in `03-crate-design.md` §9.3 can follow run 3; none of it can precede it.

## 16. Revision history

**2026-11-20 — A6: clone mode removed.** `--data clone`, its R2 dump fetch, and its three error codes are deleted; `--data seed` with `--scenario PACK` is the only data mode, and `--data clone` / `--data branch` fail at parse time naming the replacement. See the note at the top of this ADR.

**2026-09-20 — A2–A5: the mechanism round (§7c–§7f).** The pre-implementation gap map and a second live probe run, both taken before any of the sync, boot or preview increments were written, moved four things. **A2** replaces §4.1's manifest/delta tarball with a git bundle cloned in the sandbox, names the three roots as explicit flags, and records that nothing is pushed to GitHub. **A3** drops the `neura-data-*` snapshot lineage and its tenancy-gated promotion: the base snapshot is toolchain-only and data is restored at boot from a 16 MiB R2 dump — and a running container sandbox turns out to be snapshottable in about five seconds, while `fork` is server-refused. **A4** confirms the private-by-default posture live and sharpens it: per-port signed URLs are the sharing primitive, the sandbox-wide token is shell access, `--public` is irreversible, and the desktop is `computer_use` with noVNC at `/vnc.html` and VNC on 5901. **A5** corrects the Sources line — the spike no longer exists on disk — and closes five open questions — `/tmp` persistence and the 10 GiB headroom both by live measurement — one of them by deciding how a local harness installs, and records the `NEURA_PG_MAJOR=18` requirement clone mode exposed. The decisions in §2, §6 and §7 are otherwise unchanged; superseded passages are marked in place rather than deleted.

**2026-09-20 — A1: the checkout lock under a resume model (§7b).** Review of the implementing PR found that ADR 0001's retain-on-success handed a Daytona resume a lock it could not take, and two further consequences of the resume model that this ADR had decided in §6 and §7 without following through to the launch path. Recorded as an amendment rather than a rewrite, in ADR 0001's A1–A9 idiom: the decisions in §6 and §7 are unchanged; what A1 adds is what they imply about the lock, the snapshot and what counts as a start. §13 gains four rejected alternatives.

**2026-09-19 — drafted from the SDK source, then reconciled against Daytona's documentation and two live spike runs, then accepted.** The reconciliation changed ten decisions, and where the spike and the draft disagreed the sandbox won. `03-crate-design.md` §0b carries the full 28-item list with evidence pointers; the ten that moved a decision here:

1. **Preview posture is decided, not deferred.** A private sandbox answers **401** to a bare request and sets no cookie; `public=True` makes the *stable* hostname answer **200** bare; a signed URL is **port-scoped, opaque, expiring, ≤24 h** and opens bare. Private by default, `--public` opt-in; the draft's "no narrower posture available" line was retracted (§5, §13).
2. **The proxy rewrites `Host` to `localhost:<port>`**, so SigV4 against the public hostname fails at MinIO. Fixed **inside the sandbox** by nginx under `SANDBOX_HOSTED_PROVIDER=daytona`; repobox's presign configuration is therefore unchanged (§5, §7).
3. **The preview token rotates on every stop/start**, is **sandwide**, and authenticates the web terminal and the toolbox API. The record stores hostnames and never a token (§5).
4. **The per-sandbox disk cap is 10 GiB and the quota API reports `null`** for it. A `null` maximum means "not reported", never "unlimited" (§7).
5. **The secret decision reversed.** Daytona "Secrets" are HTTPS request-header substitution in an egress proxy, so they are **ruled out**; allowlisted secrets travel as `env_vars` at create (§6, §13).
6. **`auto_stop_interval` dropped 120 → 60**, because auto-stop fires even with internal processes running and the keepalive that matters is the explicit `refresh_activity()` (§7).
7. **Container snapshots are cold-only:** `create_snapshot` requires a stopped sandbox, fork is unavailable, and snapshots auto-deactivate after two weeks — hence `hosted_snapshot_inactive` (§6, §10).
8. **The boot contract is five variables, not two**, and each one has a named failure without it (§7).
9. **nginx binds last, so a dead supervisor leaves a permanent 502** while the sandbox reports healthy. The readiness gate gained a supervisor axis, `hosted_supervisor_exited`, and a `start.sh` preflight (§7, §7a).
10. **The runtime gained a prerequisite outside repobox:** `feat/hosted-neutral-sandbox-start` must land in platform, and two of its three fixes repair Modal as well (§7a).

Unchanged by all of it: the argv regression and `shlex.join`'s placement, the buffered-vs-session exec split, typed absence, `delete(wait=False)` never proving absence, the checkout lock, the record layout, the extraction into `repobox-runtime-hosted`, and PR1-is-a-pure-move.
