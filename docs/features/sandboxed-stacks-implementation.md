# Sandboxed stacks — implementation plan

**Status:** ready for dispatch, pending the decisions in §4
**Date:** 2026-08-09
**Design:** [`sandboxed-stacks.md`](sandboxed-stacks.md) (adversarially verified)
**Binding package definitions:** [`sandboxed-stacks-packages.json`](sandboxed-stacks-packages.json) — 64 work packages; each package's `corrections[]` entries **override** its drafted text.

This plan was produced by 7 planning agents (one per track) and then adversarially reviewed by 3 independent verifiers (codebase grounding, agent-executability, scope/sizing) against the live checkouts. The reviewers' 29 blocker and 46 major findings are folded in: every dependency edge now resolves, every contested file has exactly one owner, sizes are honest, and acceptance commands were repaired where they could never pass (inverted `grep -qv .` idioms, `cargo run` outside a fixture workspace, line-wrapped grep targets).

---

## 1. Built for AI-agent execution

Every package in the ledger is a self-contained brief for a fresh Devin / Claude Code / Codex session:

- **READ FIRST** — exact files with a one-line why. No tribal knowledge.
- **CHANGES** — exact files with `create|edit|delete` and fenced scope.
- **ACCEPTANCE** — shell commands with observable results (exit codes, jq assertions, named tests). "Done" is a command's exit code, not a judgment call.
- **OUT OF SCOPE** — an explicit file fence so parallel agents cannot collide.
- **STOP CONDITIONS** — credential-gated packages say when to stop and report instead of improvising.

The protocol itself is delivered by the first two packages:

- **AX-1** commits `docs/features/sandboxed-stacks-tasks.md` (the human-facing checkbox ledger, seeded from the JSON) and `.github/pull_request_template.md` (acceptance-evidence + contract-impact checklists). Rules: **one package = one branch = one PR**; branch `agent/stack-<package-id>-<slug>`; PR title starts with the package id; the implementing agent flips its own ledger checkbox in the same PR.
- **AX-2** commits `scripts/verify-package.sh` — the eight CI quality gates, character-for-character, as one command — plus a drift test (`verify_package_gates_match_ci`) that fails if the script and `.github/workflows/ci.yml` ever diverge. A reviewing agent runs it plus the package's acceptance commands and pastes exit codes into the PR before any human looks.

Product-side agent-friendliness is enforced per package: `--json/--dry-run/--yes/--no-input` on every new verb, additive `schema_version: 1` envelopes, schemas committed under `docs/schemas/` and CI-diffed, stable error codes with `suggestion` fields, and an `agent-context --json` that always describes the current command surface.

## 2. Track and phase overview

| Track | Packages | Repo(s) | Delivers |
|---|---|---|---|
| **P0** — spike + prerequisites | P0-1…P0-8, incl. P0-7F | platform, frontend | Xata org key + read-only role, ADR, 263-commit-branch reconciliation, stale-doc fixes, verified manifest, provider-portable smoke/spike role provisioning, Phase-1 input contract |
| **P1A** — config + CLI | P1A-1…P1A-7 | repobox | `WorkspaceConfig` (`workspace.rs`), `repobox stack` grammar (incl. `logs`/`restart` and all later flags), `namespace_prefix`, detection fixes |
| **P1B** — resolver + secrets | P1B-1…P1B-12 plus P1B-11M | repobox, platform | Binding resolver + guards, preprod bundle via `SecretRedactor`, HKDF stable secrets, tier rewrites, env merge into exec path, **down/status/url**, provenance-safe shared-write escalation, ordered `/shared` → `/api` backend-secret composition, and explicit state reachability before containers, with a separate five-file Neura manifest/launcher/governance-CI adoption |
| **P2** — branchable data | P2-1…P2-9 | repobox, platform | `DatabaseProvider` widening, `repobox-provider-xata`, provider factory, `_repobox_identity` stamp, preflight hook, prune + nightly reaper, and the workspace branch bridge through the stamped/preflight lifecycle |
| **P3** — containers | P3-1…P3-8, incl. P3-4A/P3-5A | repobox | Transform parity on stop/restart/logs/status, supervision extraction, ownership-bounded destructive Compose cleanup, `repobox-runtime-native`, durable fresh-CLI Native reattachment, N-instance supervisor, multi-member compose, TUI panes |
| **P4** — hosted + images | P4-1…P4-8 | all three | `repobox-runtime-railway` (`--hosted`), WorkOS wildcard, GHCR publishing, `image:` binding mode. **Deferrable**; D10/D11 gated |
| **AX** — agent experience + protocol | AX-1…AX-7 | repobox | Ledger + PR template, `verify-package.sh`, wire types + schemas, error-code catalog, agent-context workspace block, golden files, docs refresh |
| **Gate** | P1-EXIT | platform | Deletes the spike, repoints SETUP.md, and removes only launcher-dependent tests while preserving the collected runtime-role/branch-smoke suite |

**Phase gates:**

- **Gate 0 → 1:** P0-1 (credentials exist), P0-3 (ADR merged, D2 settled), P0-8 (spike validated the manifest; Phase-1 input contract written).
- **Gate 1 branch bridge:** P2-9 is the only workspace `--branch postgres` path into the existing Xata EnvironmentManager lifecycle. It requires immutable provider-ID authority plus P2-5 stamp/runtime-role and P2-6 preflight again before each process or exec credential handoff; E2E-CERT consumes this path and P2-7 supplies stamped prune.
- **Gate 1 → certified-for-daily-use:** all three design flows work through mixed exec/container supervision — `up`, `exec`, **`down`/`status`/`url`** (P1B-9 plus P3-5A/P3-6) — with P1B-11's strict `/shared` → `/api` backend composition and P1B-11M's real-manifest adoption, and E2E-CERT passes its real-preprod branch flow through the P2-5 → P2-6 stamp/preflight chain plus P2-7's stamped prune. P1B-12 supplies the parsed topology proof; P3-4A makes destructive Compose cleanup exact-identity, external-resource-safe, and retryable, while P3-5A makes Native status/logs/restart/down durable across fresh CLI invocations before P3-6 consumes both seams. P1-EXIT deletes the spike only after certification proves no owned container/volume/network residue and preserves foreign/external sentinels.
- **Gate 2:** the branch implementation remains the P2 chain: `--branch postgres` forks preprod on Xata, P2-5 stamps it, P2-6 runs preflight, and P2-7 lists/prunes only verified expired sandboxes; P2-8's nightly reaper is the subsequent operational gate. E2E-CERT deliberately pulls P2-6 and P2-7 into the Phase-1 exit dependency set because its binding acceptance already exercises those behaviors.
- **Gates 3/4:** containerized local bindings; hosted/pinned-image modes (explicitly deferrable).

**Critical path to the end of Phase 1:**
External credential-proof gate #127 and P1B-9 must both complete before P1B-10 can dispatch. P1B-11 follows P1B-10, serializes the secret/stack path before P2-7, and P1B-11M adopts the new schema in Neura before E2E-CERT. Its bounded P0-7F follow-up validates and expands those descriptors in the throwaway launcher and collects both focused root governance tests through the existing locked job; it is not a second package or CI matrix. AX-7 follows P2-7 so its final docs/audit pass consumes the shipped list/prune/help surface.
P2-9 joins P0-1, P0-8, P1A-3, P1B-9, P1B-11, P2-5, P2-6, and P2-7 after their existing serialized owners; it is the only path from workspace branch mode to the stamped/preflight EnvironmentManager lifecycle before E2E-CERT.
`AX-1 → AX-3`, then the `AX-4` catalog plus `P1A-3` and `P1A-5` converge at `P1A-6 → P1B-1 → P1B-2 → P1B-3 → P1B-7 → P1B-8 → P1B-9 → AX-6`. External gate #127 plus P1B-9 and AX-6 unblock `P1B-10`; `P1B-10 → P1B-11` converges with `P0-8 + P0-7F` at `P1B-11M`, which serializes real-manifest adoption, strict launcher descriptor expansion, and focused locked-job collection before E2E-CERT. `P1B-11 → P2-7 → P2-9 → P1B-12` serializes the resolver, workspace, prune, branch, and reachability edits. In parallel, the Xata provider path converges at `P2-4`; `P0-7F`, `P1B-9`, and `P2-4` then converge at `P2-5 → P2-6`, while `P2-7` also waits for `P2-4`, `P2-5`, `P1B-9`, the serialized P1B-11 stack.rs edit, and P3-5's prior app.rs runtime edit. The cleanup seam converges at `P3-4A` after P1B-9, P3-2, P3-4, and P3-5. Separately, `P1B-9 → P2-7 → P2-9 → P3-5A` serializes the durable Native reattachment fence after P3-5 and P3-4A: its authenticated private 0600 Unix endpoint beneath the 0700 state directory makes fresh-CLI status, bounded redacted tail/follow, restart, and down refuse stale PID/socket reuse. P3-7 stays an independent pure-generator parent, then `P1B-12 + P2-6 + P2-7 + P2-9 + P3-4A + P3-5A + P3-7 → P3-6` orders runtime groups as one Compose project group plus individual Native workloads; it consumes P3-5A's durable endpoint rather than claiming same-process child transfer. Finally `P0-1`, `P1B-9`, `AX-6`, `P2-6`, `P2-7`, `P1B-11`, `P1B-11M`, `P1B-12`, `P3-4A`, `P3-5A`, and `P3-6` converge at `E2E-CERT`; `AX-7`, `E2E-CERT`, `P1B-9`, and `P1B-11M` converge at `P1-EXIT`, so the spike cannot be deleted before its final descriptor implementation ships. P0 (credentials, manifest, spike), P1A-1/2/4, P1B-4/5/6, and AX-2/5 still run in parallel as their fences allow. The certification path now includes L-sized P2-2/P2-4 as transitive provider prerequisites; every L package carries split instructions in its `corrections[]`.

The durable Native hot-file order is **`P1B-9 → P2-7 → P2-9 → P3-5A → P3-6`**. P1B-12 remains its parallel post-P2-9 topology predecessor and must also land before P3-5A edits the shared runtime files.

## 3. Single-owner rules for hot files

The reviewers' biggest structural finding: three tracks drafted independently had `stack.rs` created twice, `namespace_prefix` implemented twice, the `agent_context()` workspace block written three times, and the schema-generator loop edited by three packages. Resolved ownership (binding; full table in the JSON `hot_files`):

| Surface | Owner |
|---|---|
| `crates/repobox/src/cli.rs` stack grammar (incl. `--remote/--older-than/--hosted/--image`, `logs`, `restart`) | **P1A-5** — P1B-10 and later packages edit help text only; mode flags are explicit-only Clap inputs, never environment defaults |
| `crates/repobox/src/stack.rs` | Created by **P1A-5**; serialized edit chain includes **P1A-6 → P1B-1 → P1B-2 → P1B-3 → P1B-7 → P1B-8 → P1B-9 → P1B-10 → P1B-11 → P2-7 → P2-9 → P1B-12 → P3-5A → P3-6** and is enforced by `depends_on`. P3-5A adds only secret-free Native endpoint/PID/start/socket identity fields; P3-6 may persist only P3-4A's secret-free normalized cleanup authority, fsynced before Docker start; neither persists resolver internals, values, or log content. |
| `crates/repobox/src/main.rs` module declarations + private pre-Clap entrypoint | Serialized chain **P1A-5 → P1B-4 → P1B-9 → P2-5 → P2-6 → P3-6 → P4-3**. P1A-5 and P1B-4 already landed `mod stack;` and `mod secrets;`; P1B-9 owns the private supervisor route; P2-5, P2-6, P3-6, and deferred P4-3 append only `mod stamp;`, `mod preflight;`, `mod supervisor;`, and `mod hosted;`. The future tail is enforced by `depends_on`, and no package overwrites the private route. |
| Wire types (`BindingMode`, `ModeSource`, `GuardCode`, `StackPlan`, `StackStatus`) in `crates/repobox-core/src/stack.rs` | **AX-3** — everyone else imports |
| `namespace_prefix` in `identity.rs` | **P1A-2** |
| `WorkspaceConfig` home | **P1A-3 → P1B-11 → P2-9 → P1B-12** — `crates/repobox-core/src/workspace.rs` is the ratified home (not `config.rs`); P1B-12 is the registered topology successor and any later editor must depend on it |
| `crates/repobox/src/secrets.rs` | Serialized materialization chain **P1B-4 → P1B-10 → P1B-11**; P1B-11 adds ordered backend composition only and preserves existing source behavior |
| `agent_context()` workspace block | **AX-5** |
| `generate-schemas.sh` loop + `contract_schemas()` | **AX-3** extends once; additions append behind it |
| Golden files | **AX-6** creates the single system; **P2-9** is the registered narrow successor for only `golden.rs` and `stack_plan_branched_backend.json` provider calls; **P1B-12**, serialized after both AX-6 and P2-9, owns only the binding-authorized reachability fallout in `crates/repobox-core/tests/workspace.rs`, `crates/repobox/tests/golden.rs`, `crates/repobox/tests/stack_branch_lifecycle.rs`, `crates/repobox/tests/stack_write.rs`, and exactly `stack_plan_frontend_only.json`, `stack_plan_full_stack.json`, `stack_plan_branched_backend.json`, and `error_migration_refused.json` |
| Committed workspace-manifest fixture | **P1A-3 → P2-9 → P1B-12** (one copy; P2-9 performs the Xata descriptor transition, then P1B-12 performs only the explicit topology/container-field transition; other consumers are read-only) |
| `repobox help stack` | **AX-4** creates the topic and not-found wiring; **P1A-7** only appends workspace/configuration guidance after AX-4 |
| `agent-contract.md` error-code table | Append-only; **AX-4** owns format + drift test |
| `crates/repobox-core/src/stack_errors.rs` | **AX-4** owns the catalog format and baseline; a package adding a committed error appends only its exact enum, `ALL`, code, kind, suggestion, and catalog-test entries. **P3-6** is the sole owner of `runtime_supervisor_cleanup_incomplete`, `runtime_supervisor_stop_failed`, and `runtime_instance_not_found`. |
| `Cargo.toml` members + `release.yml` crate arrays | Serialized **P2-2 → P3-3 → P3-5 → P4-2**; P3-3 adds `repobox-process`, P3-5 adds `repobox-runtime-native` |
| `crates/repobox/src/app.rs` process/runtime extraction + `docs/architecture.md` crate/runtime sections | Serialized **P3-3 → P3-4 → P3-5 → P2-5 → P2-7 → P2-9 → P3-5A → P3-6**; P3-3 extracts only reusable process primitives, P3-4 consumes the process-owned log seam for Compose, P3-5 delegates the native arm, P2-5 follows with only its binding-authorized `environment_variables` awaits/repository arguments, and P2-7 owns only `Command::Stack` remote list/prune routing. P2-9 appends only the workspace branch route and may narrowly refactor the existing Xata factory behind one shared typed constructor; P3-5A adds only durable Native reattachment through P1B-9's private supervisor; P3-6 consumes it for grouped runtime orchestration. Local/non-remote stack dispatch performs zero remote dependency activity; no package may edit unrelated app.rs process/runtime surfaces. |
| `crates/repobox-process/src/lib.rs` runtime extensions | Serialized registered-package chain **P3-3 → P3-4 → P3-5 → P3-4A → P3-5A**. Merged corrective PRs #134 and #136 refined the P3-4 seam but are not package IDs or dependency nodes. P3-4A adds only process-owned `RuntimeCleanupDriver`, cancellation, and secret-free cleanup identity/report types; P3-5A appends only the authenticated durable Native control/log seam; `repobox-core` stays free of live-process APIs. |
| Compose driver destructive-cleanup ownership | Serialized **P3-1 → P3-2 → P3-4 → P3-4A → P3-6**. P3-4A rejects anonymous volumes before creation, prepares a schema-v1 normalized declared-external set plus secret-free canonical ownership-projection hash, injects deterministic labels into non-external resources, and deletes only captured immutable exact-owned container/network IDs; non-external named volumes are preserved and reported because Docker has no immutable-ID compare-and-delete seam. P3-6 fsyncs the identity+authority before start and retries only from that durable authority; mutable manifest/generated input never broadens exclusions. Cleanup-aware start forbids `--remove-orphans` and equivalent pruning, and P3-4A's pre-start inspection permits only exact durable externals or resources carrying the complete current durable identity tuple; foreign same-project resources survive and block start with zero mutation. P3-7's pure generator stays unchanged and P3-6 does not reimplement Docker deletion. |
| `crates/repobox/src/stamp.rs` managed asyncpg `StampRunner` identity surface | **P2-5** owns stamp write/verify/runtime-role behavior and runner hardening. **P2-7**, serialized after it, may append only typed, bounded, non-secret inspection of exactly one enumerated branch identity row; it must preserve P2-5 behavior and never expose URLs, roles, passwords, stderr, raw runner output, or arbitrary JSON. **P2-9** consumes this seam after durably reconciling immutable branch authority; it does not edit `stamp.rs`. |
| `crates/repobox-core/src/provider.rs` + `crates/repobox-provider-xata/src/client.rs` observed branch metadata | Serialized **P2-1 → P2-2 → P2-5 → P2-7 → P2-9**. P2-7 adds default-unsupported observed list/get seams and validated control-plane time. P2-9 appends only a default-unsupported, non-serialized, read-only unresolved-create reconciliation observation preserving immutable ID/name, parent_id, region, postgres image/version, instance_type, and replicas. External implementers remain compatible; PlanetScale and mutation behavior are untouched. |
| `crates/repobox-core/src/jobs.rs` durable append | **P2-7** may add one additive `append_fsynced` seam for EnvironmentPrune checkpoints: complete record write, flush, file `sync_all`, and containing-directory `sync_all` before success. Existing schema, kinds, append behavior, and callers remain unchanged. |
| `crates/repobox/src/environment.rs` + new `stack_branch_lifecycle.rs` | **P2-9** owns the private workspace-to-EnvironmentManager bridge and secret-free immutable-provider-ID lifecycle record. It reuses P2-5/P2-6 gates; no package may create a parallel branch lifecycle. |
| Throwaway launcher backend descriptor parsing, focused governance coverage, and its locked CI collection | Serialized **P0-7F → P1B-11M → P1-EXIT**. P0-7F owns provider-portable runtime-role work plus initial `/shared` and scalar-service behavior; P1B-11M alone upgrades the launcher to strict ordered `/shared` then `/api` maps, proves API/worker argv and mutation refusal hermetically, and collects the two root governance tests through existing `test-governance`; P1-EXIT deletes the spike after certification and prunes only launcher-dependent cases from that test while preserving collected branch-smoke/runtime-role coverage. The workflow remains unchanged at exit. No matrix, full second gate, or secret-bearing CI environment is permitted. |

Mode provenance follows the same ownership boundary: P1A-6 loads `WorkspaceContext` and validates
only explicit CLI mode flags; P1B-1 separately reads `REPOBOX_LOCAL`/`REPOBOX_BRANCH` and is the
sole implementation of `resolve_modes()` precedence (`flag > env > guard > manifest`). This keeps
`ModeSource::Flag` distinguishable from `ModeSource::Env` instead of letting Clap merge both inputs.
P1B-1's `BindingTable` is `pub(crate)` internal resolver state containing `ResolvedBinding` rows.
Each row wraps one AX-3 `StackBinding` plus only the non-secret committed-manifest descriptors needed
by guards and expansion: role, consumes, publish templates, attachment configuration, and build-arg
names. It never contains resolved secret values and is never serialized, schema-registered, or
persisted. P1B-3 returns exactly one private, non-serializable `AttachmentPlan` partitioned into
literal `values`, expanded `templates`, `build_arg_names`, and unresolved generated-secret
descriptors; P1B-7 consumes that shape without inventing another attachment model. P1B-3 and P1B-9
depend directly on AX-4 for `unknown_template_reference`, `binding_cycle_detected`, and
`stack_state_invalid`; P2-7 likewise depends on AX-4 for provider-agnostic
`provider_branch_listing_unavailable`. AX-4 PR #85 must carry these exhaustive-catalog amendments
before those packages dispatch. P1B-1 explicitly maps P1A-3 `workspace::BindingMode` defaults into AX-3
`stack::BindingMode`; P1B-8 maps internal rows into AX-3 `StackStatus`, the sole public
resolver-output schema. P1B-9 durably stores only a secret-free `PersistedStackState` containing
that `StackStatus` snapshot plus PID, process-group, start-identity, and start-time metadata. Process
identity is Linux `/proc/<pid>/stat` starttime or macOS `proc_pidinfo` BSD start time and must match
before signalling; persisted HTTP(S) URLs contain no userinfo, query, or fragment.

## 4. Decisions required before dispatch

| # | Decision | Blocks | Recommendation |
|---|---|---|---|
| D1 | Package-state store | AX-1 | **Resolved 2026-08-09 (user): GitHub issues** on `abhirupghosh/repobox` — one issue per package, track epics as parents, assignee = owner, PRs close via `Closes #N`. AX-1 re-scoped: protocol doc + PR template, no checkbox ledger |
| D2 | Branch/namespace prefix `sbx-` vs existing `rbx-` | P1A-2, P1B-1, P2-7 | **Resolved 2026-08-10 (user): reuse the existing `rbx-` prefix** for stack-created branches — shipped in P1A-2 (`crates/repobox-core/src/identity.rs`); the P0-3 ADR still needs to ratify/record it. Reap eligibility is the `_repobox_identity` stamp + TTL, not the prefix: unstamped `rbx-` branches are listed read-only and never reaped |
| D3 | Schema-compat ruling: relaxing required `compose_service` in committed `config-v1.json` | P1A-1 | Allow, with an explicit Compatibility-section entry (widens writer acceptance) |
| D4 | Master-key distribution (design requires cross-machine-identical derived secrets) | P1B-5, P1B-7 | Master key in Infisical (machine identity); OS keyring as cache |
| D5 | Home for ops runbooks | — | **Applied**: `platform/docs/runbooks/` with `.html` pairs |
| D6 | SemVer/CHANGELOG for the `DatabaseProvider` trait break (published crate) | P2-1 | Pre-1.0 minor with documented break + CHANGELOG entry |
| D7 | Reusable process supervision without coupling published `repobox-core` to tokio/nix process APIs | P3-3, P3-4, P3-4A, P3-5 | **Resolved 2026-08-13 (user): new published `repobox-process` crate, no feature flag.** Dependency direction is `repobox-core ← repobox-process ← runtime adapters`; core keeps only runtime identity/status contracts, while live-child/log-stream/destructive-cleanup APIs stay in `repobox-process`. |
| D8 | `stack_status` schema: separate file vs `stack_plan` variant | AX-3 | Separate `stack-status-v1.json` |
| D9 | Hosted runtime `stop()` semantics | P4-2 | **Applied**: no-op success; deletion is explicit |
| D10 | Registry for image publishing | P4-6, P4-7 | GHCR, org-scoped |
| D11 | Repo visibility before AX-7 indexes the internal design doc in `llms.txt` | AX-7 | Stays private (since 2026-08-09); split the doc if ever re-published |

**Deferred by design, recorded here so nothing silently owns them:** blob read-through (`S3_KEY_PREFIX_FALLBACK`, design §7 Q4) and per-sandbox Temporal namespaces (§7 Q5).

## 5. What adversarial review changed

For the record (details in each package's `corrections[]`):

1. **15 dangling dependency IDs** (`P1A-workspace-config`, `P1-resolver`, `P3-runtime-dispatch`, …) rewritten to real ids; the DAG now machine-validates (Kahn's algorithm, no cycles).
2. **Seven multi-owner collisions** resolved to the single-owner table in §3.
3. **Missing Phase-1 work added**: P1B-9 (`down`/`status`/`url` — the drafts could start a stack but never stop it) and P1-EXIT (nobody owned deleting the spike).
4. **Acceptance repairs**: inverted `grep -qv .` (fails exactly when correct) → `! … | grep -q .`; `cargo run` assertions moved into fixture workspaces (the repo root has no `.repobox.yml`, so they exited 3 before emitting the asserted JSON); pinned commit-count and line-wrapped grep targets fixed.
5. **Grounding fixes**: `Branch.created_at` is already required (P2-1's `Option` change dropped — it would have been a non-additive break); `mod stamp;`/`mod preflight;` registrations added; new crates added to the two hardcoded `release.yml` arrays; the design doc's `--quick` corrected to `--mode quick` everywhere.
6. **Honest sizing**: five packages re-marked L with split instructions; three bumped S→M.
7. **Safety edges**: P1B-4/P1B-7 now depend on P0-1. P1B-4 only materializes the provisioned tooling bundle; P1B-7, where resolved mode and environment layers meet, refuses shared mode unless `DATABASE_URL` comes exclusively from P0-1's proven `XATA_PREPROD_RO_URL` at `preprod:/repobox`. Credential-gated packages carry STOP CONDITIONS.

## 6. How to start

1. Ratify D1–D4 (five minutes each; recommendations above). D2 lands inside the P0-3 ADR.
2. Dispatch **AX-1, AX-2** (repobox) and **P0-2, P0-4, P0-5, P0-6** (platform/frontend, all independent) — six agents in parallel, none blocked on anything.
3. A human (or an agent with org-owner rights) executes **P0-1**. It is the only package no automation can start without help, and two Phase-1 packages wait on it.
4. From there, scheduling is mechanical: dispatch any package whose `depends_on` are all checked off in the ledger and whose `primary files` don't overlap an in-flight package. The handoff prompt is generated from the package's JSON entry (AX-1's template) — including its `corrections[]`, which override the drafted brief wherever they conflict.
