# Agent and automation contract

Repobox treats LLMs and shell automation as first-class callers. Every human operation has a non-interactive form; no agent should parse styled terminal output or send keystrokes to the TUI.

Start every unfamiliar session with:

```sh
repobox agent-context --json
```

Add `--schemas` when generating or validating a client. The manifest contains the complete recursive command/flag tree, output schema references, environment variables, current project context, and stable exit codes.

## Command grammar

```text
repobox
├── init
├── run
├── stop
├── pull
├── status
├── logs
├── stack
│   ├── up
│   ├── down
│   ├── status
│   ├── url
│   ├── exec
│   ├── list [--remote]
│   ├── prune --older-than DURATION [--yes]
│   ├── logs
│   ├── sync
│   └── restart
├── browser
│   ├── setup
│   ├── skill
│   ├── open
│   ├── list
│   ├── status
│   ├── exec
│   └── close
├── evidence
│   ├── start
│   ├── screenshot
│   ├── annotate
│   ├── stop
│   ├── list
│   ├── view
│   └── publish
├── auth
│   ├── login
│   ├── status
│   └── logout
├── env
│   ├── list
│   ├── create
│   ├── delete
│   └── prune
├── service
│   ├── list
│   ├── status
│   ├── restart
│   └── logs
├── job
│   ├── list
│   ├── view
│   ├── resume
│   └── cancel
├── config
│   ├── detect
│   ├── view
│   ├── schema
│   ├── validate
│   └── update
├── telemetry
│   ├── status
│   ├── enable
│   └── disable
├── update
├── doctor
├── completion
├── agent-context
└── help
```

Stack commands discover the nearest `repobox.workspace.yml` by walking upward from
`--repo PATH` (or the current directory). Use
`repobox config schema --workspace --json` to inspect its strict versioned contract.

All help pages include concrete examples. Long prose is available through `repobox help setup|agents|data|connections|environment|environments|formatting|config|exit-codes|stack`.

## Global controls

- `--json` selects versioned JSON or JSONL.
- `--dry-run` plans mutations without provider calls or local writes.
- `--yes` approves confirmation gates.
- `--no-input` forbids prompts, interactive authentication browser launch, and TUI entry. Explicit sandbox browser commands remain available.
- `--repo PATH` selects the repository.
- `--color auto|always|never` controls human stderr styling; `NO_COLOR` always disables it.
- `--environment NAME` selects a data environment on relevant commands. It
  takes precedence over `REPOBOX_ENV`, which takes precedence over the current
  Git branch.
- `stack up --runtime local|modal|daytona` selects the whole-stack runtime:
  `local` runs the native and compose supervisors on this host, `modal` and
  `daytona` run one cloud sandbox per stack. It is **not** repeatable — one
  stack runs on exactly one runtime — and resolution is argv, then the
  manifest's `runtime.default`, then `local`. A bare `stack up` in a checkout
  that configures no default therefore never reaches for a cloud provider.
  `--runtime daytona` needs `DAYTONA_API_KEY` in the environment that runs
  repobox and is refused with `daytona_api_key_missing` without it, at parse
  time and on `--dry-run` too. In this release it creates or resumes the
  worktree's sandbox, stages the three host worktrees into it, fetches and
  verifies the preprod dump under `--data clone`, starts the platform
  supervisor in a session it owns, and gates on readiness: `/api-health`,
  `/sign-in` and `/minio/health/ready` must each answer 200 before `stack up`
  exits 0, and it closes with a `hosted_stack_ready` event carrying the entry
  URLs, their expiry and the desktop. A supervisor that exits while the gate
  waits is `hosted_supervisor_exited` (exit 1) rather than a spent budget. Its
  `stack down` **stops** the sandbox and keeps the launch record,
  because a stopped Daytona sandbox keeps its filesystem and its preview
  hostname and the next `stack up` resumes it.
- `stack up` takes three host worktrees, not one. `--frontend-root PATH` and
  `--harness-root PATH` name the frontend and harness checkouts this launch
  stages; both are explicit and neither is discovered. A root a flag names must
  be a git worktree on this host — a linked worktree's `.git` is a file, and
  that counts — or the command is refused with `hosted_root_missing` (exit 2)
  naming the flag, at parse time and on `--dry-run` too. Without
  `--frontend-root` the existing cascade stands: `NEURA_MODAL_FRONTEND_ROOT`,
  then the manifest's `frontend` member, then the `neura-frontend` sibling of
  the checkout — and a root that cascade produced is **not** validated, because
  a refusal underneath a fallback would change launches that passed no new flag.
  Without `--harness-root` the sandbox installs `axon-harness` from its pinned
  tag.
- `--harness-root`, `--data seed|clone`, `--scenario PACK`, `--public` and
  `--snapshot NAME` are **Daytona-only**. Under any other runtime each is refused by name with
  `hosted_operation_unsupported` (exit 2) rather than parsed and ignored, so a
  `--public` that changed nothing can never be read back as a public sandbox.
  `--frontend-root` is the exception and is accepted everywhere: it is the flag
  spelling of a cascade every hosted runtime already applies. `--public` is
  **create-time and irreversible** — the Daytona SDK has no `set_public`, so a
  sandbox is made public by deleting and recreating it, never by a later call.
  Each is reported on a `hosted_launch_options` event `{frontend_root,
  harness_root, data, scenario, public, snapshot}` before the sandbox is created. Two of
  the four now **act**. `--harness-root` stages the harness worktree into
  `/workspace/neura-harness`, and its absence means the pinned tag rather
  than a defaulted root, so nothing is uploaded for it. `--public` reaches
  `CreateSandboxFromSnapshotParams.public`, is stamped on the launch record,
  and emits a `hosted_preview_public` event before the create and a
  `hosted_preview_public` plan warning after it, both stating that the posture
  is create-time and that the only way back is `stack down --delete` plus a
  fresh launch — and `--public` over an environment that already holds a
  **private** sandbox is refused with `hosted_operation_unsupported` rather
  than accepted and ignored. `--data seed|clone` acts: `clone` fetches the
  published preprod dump, verifies its sha256 on the host and again in the
  sandbox, and the supervisor restores it behind the RLS parity gate.
  `--scenario PACK` names the scenario pack `seed` loads into the empty
  database (platform spec 045): it reaches the supervisor as
  `NEURA_SANDBOX_SCENARIO_PACK`, a boot name Infisical can never supply,
  and absent means the checkout's default (`e2e-minimal`). A name outside
  lowercase letters, digits and hyphens, and `--scenario` with `--data clone`,
  are refused at parse time with `hosted_operation_unsupported` (exit 2).
  `--snapshot NAME` selects the base snapshot. The desktop is on by default;
  `--no-desktop` opts out.
- `stack sync` re-stages the three host worktrees into a **running** Daytona
  sandbox, and `stack up --runtime daytona` runs the same sync itself once the
  sandbox is running. Each root is committed to a side object store — the
  developer's index, `HEAD`, reflog and object store are never touched — then
  bundled, uploaded and applied in the sandbox: `git clone` on a cold
  destination, `git fetch` plus `reset --hard` on a warm one. There is no
  `git clean` anywhere in it, so `.venv` and `node_modules` inside the sandbox
  survive every sync. The bundle is **incremental** when the launch record's
  `synced_commits` names a commit the sandbox holds (~5 MiB across three
  repositories) and **standalone** otherwise (~46 MiB); a sandbox that refuses
  the incremental one is sent the standalone one and retried exactly once,
  reported as `retried_standalone`. Each root emits `hosted_sync_plan`
  `{repo, shape, bytes, commit, dirty, head, branch, prerequisite, dest, root}`
  before its upload and `hosted_sync_applied`
  `{repo, head, mode, elapsed_ms, shape, bytes, retried_standalone}` after its
  apply. `synced_commits` records the commit the sandbox **reported**, not the
  one the host expected to send, and it is written only after the apply
  succeeded. A frontend `.npmrc` travels on a side channel after the apply,
  because a bundle carries only committed content and `**/.npmrc` is in the
  shared ignore list. `stack sync` refuses a stopped or archived sandbox with
  `hosted_sandbox_stopped` and a non-Daytona launch record with
  `hosted_operation_unsupported`; `--dry-run` reports every plan and makes no
  call into the sandbox at all.
- **A sync makes source visible on disk, not in the served application.** The
  frontend serves a production build through `next start` and the api runs
  `uvicorn` without `--reload`, so neither process picks up new source on its
  own: a sync followed by a probe reads the *old* bytes, and an agent that
  stopped there would conclude its edit did not land. `stack sync --restart`
  restarts the services whose repository this sync actually changed — the
  frontend root restarts the frontend, and the checkout or the harness worktree
  restarts the api and the worker, which share one Python environment — and
  reports them in the summary's `restarted` array. That array is always
  present and empty when nothing was restarted, so "not asked for" and "asked
  for and nothing changed" are not the same shape. A sync in which every root
  was already at the synced commit restarts nothing and says so with
  `hosted_restart_skipped`. `--restart` with `--dry-run` plans and restarts
  nothing.
- The read verbs — `stack status`, `url`, `logs`, `exec`, `down` — take **no**
  `--runtime`. They dispatch on the launch record's own `provider`, because a
  `--runtime` on a read would let an operator assert a provider the record
  contradicts.
- The two **write** verbs against a running sandbox, `stack sync` and
  `stack restart`, accept an *optional* `--runtime`. It is still never used to
  choose a runtime — they dispatch on the record exactly as the read verbs do —
  and it is **validated** against the record, so naming the wrong one is
  `hosted_operation_unsupported` (exit 2) rather than a second sandbox. The
  difference from a read is what the assertion is worth: these change what is
  inside the sandbox, and a caller that believed it was driving Daytona while
  the record names Modal should be stopped rather than quietly obeyed.
- `stack sync` and `stack restart` **serialize against each other** per
  workspace and environment, on a lock held across the whole read-change-write
  path. Two concurrent runs would otherwise apply bundles built from different
  snapshots and leave the loser's `synced_commits` behind, so the next thin
  bundle would name a prerequisite the sandbox does not hold. A second caller
  waits five seconds and is then refused, naming the verb to retry.
- `stack up` accepts repeatable `--local SERVICE`, `--shared SERVICE`,
  `--branch SERVICE`, `--hosted SERVICE`, and `--off SERVICE` mode selections.
  The exact token `--hosted modal` is a **deprecated alias** for
  `--runtime modal`, with byte-identical behaviour; it emits one
  `hosted_runtime_alias_deprecated` diagnostic on stderr per invocation
  (`{deprecated, replacement, runtime}` in JSON mode, before any error
  envelope, so read stderr line by line there), and any other `--hosted` value
  is a binding name. Naming two different runtimes in one argv —
  `--runtime daytona --hosted modal` — is `hosted_runtime_conflict`, never
  resolved by precedence. A workspace binding named after the selected runtime
  is `hosted_runtime_name_collides_with_binding` for the set `{modal, daytona}`.
  `--write` grants the separately confirmed, one-invocation shared-Postgres
  app-role escalation; it is not a persistent setting.
- Stack resolution is `flag > environment > guard > manifest`. `REPOBOX_LOCAL`
  and `REPOBOX_BRANCH` provide the corresponding environment selections. A
  guard override is always represented in structured output; it is never
  applied silently.

For non-interactive approved mutation, use all applicable controls:

```sh
repobox env create feature/demo --dry-run --json --no-input
repobox env create feature/demo --yes --json --no-input
repobox logs app --environment feature/demo --tail 50 --json --no-input
```

Structured input resolves as an explicit flag, then piped stdin, then an interactive prompt. For example:

```sh
printf '%s\n' '{"data":{"allow_copy":true}}' |
  repobox config update --dry-run --json --no-input
```

## Representative command: `run`

The implementation in `crates/repobox/src/app.rs` follows this annotated shape:

```rust
async fn run_project(cli: &Cli, output: &Output, repo: &Path, args: &RunArgs) -> Result<()> {
    // 1. Discover strict config; only an interactive TTY may auto-enter setup.
    let context = ProjectContext::load(repo)?;

    // 2. Resolve flag > REPOBOX_ENV > Git branch and inspect durable state.
    let environment = context.environment(args.environment.as_deref()).await?;

    // 3. Dry-run returns a provider-call plan using no credentials or network.
    if cli.dry_run { return output.data("run", &create_plan(environment)?); }

    // 4. Confirmation precedes any billable first provision; each step checkpoints.
    ensure_environment_if_needed(environment).await?;

    // 5. Resolve role URLs from the credential store and inject them in memory.
    let variables = environment_variables(environment)?;

    // 6. Human TTY: dashboard. JSON stream: JSONL + clean Ctrl-C.
    //    --detach: return immediately with a receipt whose inverse is `repobox stop`.
    run_selected_runtime(variables, output).await
}
```

The excerpt documents the control contract; the source remains authoritative for exact types and error propagation.

## Output

One-shot success is written to stdout:

```json
{"schema_version":1,"command":"status","data":{}}
```

Long-running mutation streams end with `event: result`; its data always contains both undo fields:

```json
{
  "schema_version": 1,
  "sequence": 7,
  "timestamp": "2026-07-22T00:00:02Z",
  "event": "result",
  "data": {
    "environment": {},
    "job": {},
    "resumed": false,
    "undo_command": null,
    "undo_reason": "the previous environment branch is deleted during the forward-only swap"
  }
}
```

Streams write one JSON object per line. `sequence` increases within the command invocation:

```json
{"schema_version":1,"sequence":1,"timestamp":"2026-07-22T00:00:00Z","event":"runtime_started","data":{}}
{"schema_version":1,"sequence":2,"timestamp":"2026-07-22T00:00:01Z","event":"log","data":{"service":"web","stream":"stdout","line":"ready"}}
```

`--hosted modal` mutation streams also emit secret-free hosted events. `hosted_secret_plan` data is `{allowlisted_names, count, injected_names, injected_count, control_names, sources, bundle_divergence_frontend_names}` — names only, never values. `injected_names` is the complete environment the sandbox receives: the allowlisted Infisical overlay plus the supervisor control names. `sources` lists the manifest's declared secret paths in declaration order (`secrets.paths.backend` descriptors, then `secrets.paths.frontend`), read at `data.base_environment`. `bundle_divergence_frontend_names` lists names where a declared `secrets.bundle_divergence` entry resolved to the frontend bundle's copy, because one sandbox environment cannot hold both. `hosted_supervisor_contract` data is `{db_mode, data_mode, stack, seed_role, control_names}`, plus the **deprecated** `dev_login_secret_source` on a launch — the composition axes handed to `scripts/modal_neura_start.sh` and the names the launcher owns. `dev_login_secret_source` reported whether `DEV_LOGIN_SECRET` was derived from the workspace master key or randomized per launch; the dev-login route it belonged to was removed on 2026-09-20 and no such credential is minted any more, so it is pinned to the single value `none`. It is kept rather than dropped because this boundary is additive-only and field removal requires a major version; it will be removed at the next one. It stays absent on the `--dry-run` preview, exactly as before. `seed_role` is what that script's text shows about the database role the app will hold after seeding: `minted` when its executable lines provision an RLS-subject role (they name `NOBYPASSRLS`, or stamp the `seed_role_verified` phase), `superuser` when they ask for a role that can bypass RLS, and `unknown` when the checkout says neither or could not be read. It is read, never executed — comment lines are not evidence — so it is a statement about the checkout rather than a proven statement about the role the running application holds, which only the sandbox settles. `unknown` is therefore a report and not a verdict: a supervisor may provision the role without naming either marker. Only `superuser` raises `hosted_seed_mode_superuser_role`; values for the generated credentials (`MINIO_ROOT_USER`, `MINIO_ROOT_PASSWORD`) are never emitted. The axes are pinned rather than left to the supervisor's own defaults, so the sandbox's shape follows the modes reported on the plan even if a default moves. `hosted_image` data is `{cache_hit, db_mode, stack}` — no layer contents. `hosted_tunnel` data is `{port, role, url}` with https URLs and no query strings. Companion events already on this path: `hosted_runtime` `{provider, sandbox_id, sandbox_name, workspace_id, host_id}`, `hosted_record_written` `{path_basename, launch_id, mode}`, `hosted_record_deleted` `{launch_id}`, `hosted_record_stopped` `{launch_id}`, and `hosted_checkout_lock` `{held}`. The two record events are opposites and are never interchangeable: `hosted_record_deleted` means the record is gone from disk and the next launch creates a new sandbox, while `hosted_record_stopped` means the sandbox was stopped and its record **kept**, because that record is the handle the next `stack up` resumes. A runtime whose teardown stops rather than deletes (Daytona) emits only the second; one whose teardown terminates (Modal) emits only the first. `repobox stack down --force` additionally emits `hosted_sandbox_unreaped` `{launch_id, sandbox_id, sandbox_name, reason, forced}` for every record it cleared without proving the sandbox died — `reason` is a bounded failure summary passed through the same redactor as the sidecar's stderr (secret-named lines are dropped whole; credential-bearing URLs, database URLs, `NAME=value` for secret-shaped names, and provider token prefixes are masked), and the named sandbox may keep running until its TTL. `hosted_checkout_lock` `{held, release}` is read back from disk after the operation. `release` is why the lock was or was not removed: `released`, `absent`, `foreign_owner` (another environment owns it), `owner_unknown` (its body could not be read, so only `--force` clears it), or `superseded` (a newer launch re-acquired the checkout while this teardown was in flight, so the lock now present is not the one it set out to remove and was left alone). A launch that ends in `hosted_sandbox_exited` emits the same pair, releasing **by the lock identity its own record published** rather than by environment — this call can arrive after a teardown and a replacement launch, and a lock that newer launch holds is `superseded`, not this one's to remove. Only there `release` may also be `unrecorded` (the record named no resolvable lock, so nothing was touched) or `failed:<error code>` (the removal itself errored), the same two extra tokens `hosted_reaped.lock_release` already uses, because both paths release through one identity-checked function. The exit stays the diagnosis: a lock that could not be released is reported on the event and in the message rather than replacing the error. The recovery the message names follows the token, because `stack down --force` walks *every* record in the environment: it is offered only for `failed:<code>`, where the lock was resolved as this launch's own and only the removal errored. A lock this launch cannot prove is its own (`superseded`, `unrecorded`) is left alone and the message says **not** to force a teardown — that lock may belong to a live replacement launch whose sandbox the teardown would terminate — leaving this launch's own record to `stack prune`. The `{held}`-only form is the acquire, emitted once per launch; every release is a `{held, release}` pair. The checkout lock is per-worktree but records its owning environment *and* a per-acquire nonce: a `stack down` for a different environment never releases it, and a teardown or guard that was superseded never unlinks the replacement, so a live launch cannot be un-locked into a second concurrent sandbox.

`repobox stack prune` reaps expired hosted Modal sandboxes as well as expired Xata sandbox branches. The two halves are independent: the hosted half runs first, emits its own events, and reports under `data.hosted`, while the Xata half's events (`prune_rejected`, `prune_selected`, `prune_deleting`, `prune_deleted`, `prune_reconciled`) and counts are unchanged. `hosted_reap_planned` data is `{sandbox_id, reason, owned_xata, launch_id, sandbox_name, environment, expires_at, proven}` and fires once per record the pass selected. `hosted_reaped` data is `{sandbox_id, already_gone, launch_id, record_deleted, lock_release, unproven}` and fires once per record the pass acted on; it is never emitted under `--dry-run`. `owned_xata` is always `false` because no hosted launch provisions a Xata branch in this release (ADR 0001 A4). `already_gone` distinguishes a terminate that killed a running sandbox from one that proved an id with nothing behind it. `lock_release` is one of the five `hosted_checkout_lock` tokens (`released`, `absent`, `foreign_owner`, `owner_unknown`, `superseded`), or `unrecorded` when the record named no resolvable lock, `not_attempted` when the record was kept so its lock was kept with it, or `failed:<error code>` when the removal itself errored. `unproven` is a bounded, already-redacted reason — the same redactor as `hosted_sandbox_unreaped` — and a non-null value means the named sandbox may keep billing until its own timeout.

**Which hosted records a prune selects.** A record's own expiry governs, alone: `expires_at` — or `launched_at + ttl_seconds` when `expires_at` cannot be read — is the timeout handed to `Sandbox.create`, and `--older-than` is never consulted for a record that names one, so `stack prune --older-than 0h` cannot terminate a sandbox that is inside its TTL. Ending a live launch is `stack down`'s job. `--older-than` is the floor only for a record with no readable expiry at all, which is reported as `reason: expired_by_floor` — the one classification that can end a launch whose remaining TTL nothing on disk can name. A record that can be dated by neither an expiry nor a launch time is reported (`reason: undated`) and left alone, as is one that cannot be read or decoded at all (`reason: unreadable`). `expires_at` on `hosted_reap_planned` is the expiry the classification actually used, recorded or derived. `stack prune` requires `--older-than DURATION` for the Xata half, so the hosted reap is only reachable with one even though the floor governs almost nothing: `--older-than 0h` runs the backstop under each record's own TTL. `data.hosted.planned` is `null` — never an empty list — when the state tree could not be enumerated, and `data.hosted.reaped` is `null` on a dry run, because a pass that performed no reap is not a pass that reaped nothing. `data.hosted.notes` carries the secret-free explanation for each of those.

**Remote surfaces are reported per provider.** `stack list --remote` and `stack prune` each span Modal and Xata, and each provider is gated on its own credential. Modal's is `MODAL_TOKEN_ID` plus `MODAL_TOKEN_SECRET`, or a `~/.modal.toml` profile (`MODAL_CONFIG_PATH` overrides the path); Xata's is `REPOBOX_XATA_API_KEY`, falling back to `XATA_API_KEY` and then to the credential store. A surface whose credential is present does its work; a surface whose credential is absent is reported and the command still exits 0. Only a posture carrying **neither** credential refuses, with `xata_api_key_missing` and exit 4 exactly as before. The same rule reaches the configuration gate, on **both** surfaces: a checkout that configures no Xata registry — no `.repobox.yml` and no `state.postgres.branch`, so `config_not_found`, `workspace_branch_xata_invalid`, or `provider_operation_unsupported` — still lists the hosted surface and still runs the hosted reap, because both read this machine's own records, and the refusal that would have been raised travels on the envelope as `data.xata_unavailable` and in `data.skipped_providers` under its own code. The two surfaces answer that posture identically: same `data.providers`, same `data.skipped_providers`, same exit status. A machine holding **no** hosted record is an empty listing and an empty reap at exit 0, not a refusal — nothing on it is billing, which is a complete answer to what a reap asks. Two asymmetries remain and are deliberate. Without a **Modal** credential the listing has nothing to show and refuses with the configuration refusal, while the prune still runs the machine-wide reap and exits 0: ADR 0001 §9's backstop is why the hosted-only prune exists, and a sandbox billing right now has no other reaper on this machine — withholding a listing costs nothing, skipping the reap costs money. And a state tree that could not be **enumerated** is the one case the prune refuses where the listing proceeds: an un-enumerable tree is not an empty one, and a pass that inspected nothing is no substitute for reporting the Xata refusal itself.

Both commands' one-shot envelopes carry two additive keys (`schema_version` stays `1`). `data.providers` is the list of provider tokens this run consulted, a subset of `["modal", "xata"]` in that order. `data.skipped_providers` is one object per surface that was **not** consulted, each `{provider, code, missing}`: `code` is `modal_credentials_missing`, `xata_api_key_missing`, or — when no Xata registry is configured at this checkout at all — the refusal code that produced it, and `missing` lists every name that would have reached that surface, in the order the lookup tries them, or is empty when no variable would have helped. Values are never emitted, only names. An agent that ignores both keys reads exactly the payload it always did.

On `stack list --remote`, the Modal surface is `data.hosted.sandboxes`: one row per hosted record on **this machine**, `{launch_id, sandbox_id, sandbox_name, workspace_id, environment, expires_at, state, proven}`, sorted by `launch_id`. `state` is `live`, `expired`, `undated` (no expiry could be read or derived), or `unreadable`; a listing applies no `--older-than` floor, so `expired_by_floor` never appears on it. `data.hosted.sandboxes` is `null` — never an empty list — when the state tree could not be enumerated, and `data.hosted` itself is `null` when no Modal credential was resolvable. When the Xata half is skipped, `data.branches`, `data.provider`, and `data.targets` are `null` and `data.xata_unavailable` names the refusal: the key set is the one the unified listing emits, so a reader diffing two receipts finds the Xata half reported as unknown rather than as a different shape. Listing the hosted surface reads records only and makes no Modal control-plane call.

On `stack prune`, a skipped Xata half reports `data.deleted`, `data.reconciled_absent`, `data.branches`, `data.targets`, and `data.provider` as `null` with `data.xata_unavailable`, and emits none of the Xata prune events — never a fake zero. A skipped Modal half reports `data.hosted` as `null` and performs no reap: with no credential the sidecar cannot authenticate a terminate, every record would be kept unproven anyway, and skipping reaps nothing the pass would otherwise have reaped. **A skip on one provider never widens what the other reaps**: the Xata half selects from the same `--older-than` over the same targets under every posture, and each blast-radius guard on it is unchanged.

**What a reap terminates, and where.** Only launches this machine holds a record for. A record naming a sandbox id is terminated by that id; a record left by a create that never returned one is terminated by name through the sidecar's recovery ladder, and `Sandbox.list()` tag matches are a hint for that lookup, never authority to terminate. A reaped record's checkout lock is released only when the record names that exact lock by fingerprint and per-acquire nonce, so a reap can never free another checkout's lock even when both name the same environment. A record whose sandbox id was proven but whose terminate failed keeps both its record and its lock — the id is the handle the next prune needs. An expired record with no proven id is cleared on exactly one piece of evidence: the recovery ladder ran against a **readable** sandbox inventory and the recorded name was in neither `Sandbox.list()` nor the name index, which the sidecar reports as `hosted_sandbox_absent`. Past its own TTL Modal has already expired that name, and keeping the record would wedge its checkout forever; what could not be proven is still reported rather than reported as a kill. **Every other failure keeps the record and its lock**, whether the id was proven or not — an unreadable listing, a name lookup that errored, a terminate that errored, `hosted_sdk_unavailable`, `hosted_sidecar_timeout`, a missing or unrunnable sidecar. None of those observed absence; they failed to look, and a fate that could not be determined is not a sandbox that is gone. Deleting there would destroy the only handle to a sandbox that may still be running and billing, which is the orphan this reap exists to prevent. The per-record `hosted_reaped` names the code and reason, and the next prune pass retries it — an expired record does not stop being expired, so no operator action is needed once the condition clears. `hosted_reaped` is streamed as each record finishes and before the next one is touched, so a prune that is interrupted — by `Ctrl-C` or by the OS — still names every sandbox it already terminated; a pass that stops early says how many selected records it never examined in `data.hosted.notes`. Orphaned 0600 secret bundles are swept after the records are deleted. The registry is per-machine: a clean prune here says nothing about sandboxes another host launched on the same Modal account. When the Xata registry cannot be resolved from here at all — no workspace manifest, no `.repobox.yml`, or a manifest with no `state.postgres.branch` — but this machine does hold hosted records, the hosted half still runs and the Xata half is reported as `null` with `data.xata_unavailable` naming the refusal that produced it. A machine with no hosted records gets that refusal as the command's error. Every other refusal is raised as itself with its own code and exit status rather than as a partial success — a malformed workspace manifest, a project config that will not parse, and a Xata credential that will not load are failures an operator has to see — but a Xata *credential* that will not load runs the machine-wide hosted reap **before** the refusal is raised, so a Xata problem never leaves a billing sandbox unreaped; the hosted events are on the stream ahead of the error envelope. A Xata credential that is **absent by name** is a posture rather than a failure — see *Remote surfaces are reported per provider* below.

One hosted plan warning reports a supervisor composition the launcher cannot repair. `hosted_seed_mode_superuser_role` fires only when the checkout's `scripts/modal_neura_start.sh` gives **positive evidence** that it asks for a role able to bypass RLS for `seed` data, which the API refuses to start under. It does not fire merely because a plan uses in-sandbox Postgres: every hosted plan the launcher accepts does, so that condition warned on every launch — including the certified consumer whose supervisor mints an RLS-subject role and whose sandbox serves. What the launcher can see is reported instead as the `seed_role` datum on `hosted_supervisor_contract`, and only `superuser` warns. The enforcement is not this warning and never was: it is the application's own fail-closed guard, in the consuming repo. A second warning comes from a different place — the secret bundle rather than the supervisor contract. `hosted_bundle_divergence_collapsed` fires when a declared `secrets.bundle_divergence` name resolved to the frontend copy: one sandbox environment cannot split it, so every member receives the copy the manifest declared for one of them. Both are `warnings[]` entries, not errors, and both appear on **both** the `--dry-run` preview plan and the launch plan (and on the `warnings[]` of the result envelope), so an agent that previews first sees them before any sandbox is billed. `--branch postgres` no longer warns: it is refused outright at plan time with `hosted_branch_unsupported`, because the image skips the PostgreSQL install for `NEURA_MODAL_DB=xata` and nothing injects a `DATABASE_URL`, so the sandbox it would bake has no database at all. That refusal is scaffolding — when ADR 0001 §9 wires host Xata provisioning, it is removed and a `hosted_xata_database_url_missing` warning takes its place again.

**A hosted sandbox serves, and `stack up` says so only when it did.** `--hosted modal` creates, images, tunnels, records, and tears down a sandbox, injects the full environment described above, and then gates on the host-side readiness probe described below: the command exits 0 only after `hosted_ready` reports an observed `200` from the gateway's `/api-health`, and `hosted_not_ready_timeout` (exit 1) is what a sandbox that never served gets. So a hosted launch that reported success is a launch whose API answered from the host. That is also the exact limit of what repobox proves — `hosted_ready` proves the gateway returned `200` to a host-side request, not that any particular data plane, seed, migration, or role inside the sandbox is correct.

Whether a sandbox gets that far depends on the **consuming repo's** supervisor, which repobox neither runs nor repairs. The certified `scripts/modal_neura_start.sh` must hand the application a database role that is subject to RLS, because the API refuses to start under one that can bypass it; platform mints a `NOBYPASSRLS` seed app role for exactly this, pinned by its `tests/governance/test_modal_seed_app_role.py` and stamped at run time as the supervisor's `seed_role_verified` phase. A checkout whose supervisor does not provide such a role will not reach `200`, and the refusal is the application's fail-closed guard, which repobox reports rather than replaces. Repobox reports what it can see of that contract as `seed_role` on `hosted_supervisor_contract` (`minted`, `superuser`, or `unknown` when the checkout does not say) and warns only on `superuser`. `repobox stack logs` reads the sandbox's log surface either way, so what the supervisor got to before it stopped is readable from the host. Two further facts about the sandbox's posture, unchanged from the certified launcher and not repobox's to set: `NEURA_SANDBOX_E2E_AUTH` defaults to `1` (frontend auth bypass) and `NEURA_FGA_STUB_ALLOW_ALL` to `1`, on tunnels that are publicly reachable. Treat a hosted sandbox as an unauthenticated environment and put nothing in it you would not publish.

After the tunnels exist, `stack up --hosted modal` runs a **host-side** readiness
gate before it may report success: tunnel-up is not service-up, and a sandbox
cannot reliably probe its own public tunnel. `hosted_not_ready` data is
`{path, http_class, attempt}` and `hosted_ready` data is
`{path, http_class, attempt}`; `path` is `/api-health` for the gateway and
`/minio/health/ready` for the browser MinIO leg. `http_class` is `000` for a
transport failure or timeout and otherwise the observed status code — **`000`
and `502` are not ready, only `200` is ready**. When the budget expires the
command fails with `hosted_not_ready_timeout` and leaves the sandbox and its
record in place so `repobox stack down` can still clean up; it never exits 0 for
a stack that never served. `--detach` does **not** skip the gate: a Modal
sandbox is detached by construction, so the flag is a no-op there and a
detached launch still fails closed. The only opt-out is
`REPOBOX_HOSTED_SKIP_READY=1`, which reports `runtime.readiness: "not_checked"`
— never `ready`.

**Readiness is not liveness.** The gate also polls the control plane for
whether the sandbox's task is still running, and reports each poll as
`hosted_liveness` `{sandbox_id, state, exit_code}`. `state` is `running`,
`exited`, `unknown` (the poll itself failed — never read as either verdict), or
`not_checked`; `exit_code` is non-null only for `exited`, and a death the
provider reported without a code stays `null` rather than becoming `0`. A
sandbox observed as `exited` ends the gate immediately with
`hosted_sandbox_exited` (exit 1) naming that exit code **and the sandbox id**,
instead of spending the readiness budget probing a gateway that can never
answer. A proven exit also **releases this checkout's lock before the error
returns** and reports it as a second `hosted_checkout_lock` `{held, release}`
event: there is nothing left to protect, and the launch record is kept, so
`stack status`, `stack logs` and `stack down` all still resolve to that sandbox
and a replacement `stack up` on the same worktree is accepted without a
teardown first. A `hosted_not_ready_timeout` does **not** release the lock —
that launch may still own a live, billed sandbox, and freeing the checkout
would let the next `stack up` create a second one. The first not-ready
attempt always polls; later attempts poll no more often than
`REPOBOX_HOSTED_LIVENESS_INTERVAL_MILLIS` (default 30000), because a poll is a
control-plane round trip rather than an HTTP probe. **A poll can never outlive
the readiness budget that started it**: each one runs under the smaller of a
60s ceiling and the budget still left, so a poll begun near the deadline cannot
push `stack up` past the budget it promised, and a remainder too short to hand a
probe at all buys no poll. A poll cut short that way is `unknown`, an unstarted
one is `not_checked`; neither is ever read as a verdict.
`hosted_not_ready_timeout`
now reports the liveness it actually observed — including "the sandbox's
liveness was not checked" — and never asserts that a sandbox is running on the
strength of a gateway probe.

A hosted sandbox and a local stack are **mutually exclusive** for one workspace
and environment, and so are two hosted sandboxes on different runtimes: one
runtime may be **live** per workspace and environment, enforced when either
side is created. A local `stack up` over a recorded sandbox is refused
with `hosted_stack_active`, which names the **recorded** provider; a
`stack up --runtime modal` over a live local stack is refused with
`local_stack_active`, which names the requested runtime. A hosted launch over a
record naming a *different* hosted provider is `hosted_stack_active` too — from
the caller's position it is the same fact, a sandbox already exists for this
environment and the two stacks cannot see each other. Both
refusals name the `repobox stack down` that clears the other side. Neither
fires on `--dry-run`, which creates nothing — previewing the plan you would get
after a teardown is legitimate. A hosted record that no sandbox was ever
created for (a reservation stranded by a failed `create`) does not block a
local launch, for the same reason it does not make the read surfaces claim a
sandbox exists. A state built before this rule landed can still hold both; in
that case `stack status --json` reports the sandbox as usual and adds an
additive `conflict` object — `{code: "hosted_and_local_stack_both_live",
surfaces, message, suggestion}` — so the live local stack is named rather than
silently omitted. The key is absent whenever there is no conflict.

Diagnostics, progress, warnings, update notices, and errors use stderr. JSON errors have this minimum shape:

```json
{"schema_version":1,"error":{"kind":"usage","code":"confirmation_required","message":"...","suggestion":"..."}}
```

No ANSI reaches a non-TTY stream. JSON mode never emits ANSI.

### Stack payloads

`stack up --dry-run --json` emits a `stack_plan` and exits without mutating
providers or local state. `stack status --json` emits a `stack_status`.
`stack list --json` (without `--remote`) emits a one-shot SuccessEnvelope whose
data is `{workspace, environment, running, runtime}` — a cold workspace is success with
`running: false`, not `stack_not_running`. `running` is `LiveExact` native
supervisors or workloads, or live Compose/image inspect (`docker compose ps`), not leftover
cleanup journals or recorded image digests. Their committed schemas are
[stack-plan-v1.json](schemas/stack-plan-v1.json),
[stack-status-v1.json](schemas/stack-status-v1.json), and
[stack-list-v1.json](schemas/stack-list-v1.json). `stack list --remote` is the
remote registry listing — Xata branches plus the hosted Modal surface, reported
per provider — and is not this payload. Every resolved binding
carries `mode` and `mode_source` (`flag`, `env`, `guard`, or `manifest`), and
may carry a `guard` object whose `code` is one of the stable stack error codes.

### Hosted stacks on the read surfaces

A `--hosted modal` launch records its sandbox outside the durable local stack
state, so `stack status`, `stack url`, and bare `stack list` answer from that
record instead of denying the sandbox exists. Only a record that names a
created sandbox counts: a launch that failed before `create` leaves a
reservation record behind, and those surfaces fall through to the local stack
rather than report a sandbox that never existed.

- `runtime` on `stack_plan`, `stack_status`, and `stack list` is
  `{driver, location, sandbox_id, sandbox_name, gateway_url, minio_url, readiness}`.
  Ids and URLs stay JSON `null` until a launch record and tunnels exist; https
  tunnel URLs never carry a query string.
  `readiness` is one of `not_checked`, `unknown`, `not_ready`, or `ready`, and
  only an observed HTTP 200 is `ready`.
- `stack status --json` runs one host-side probe of `{gateway}/api-health` and
  reports its class as `health_state`: `200` is `healthy`, `000`/`502` are
  `starting` (or `unhealthy` once this launch has already served a 200), and an
  unprobeable gateway is `unknown`. In-sandbox rows report `pid: null` and
  `detail: in-sandbox process` — there is no host child. That probe is a
  blocking network call: against an unreachable gateway it costs one request
  timeout (10s) per call, so a polling agent should set
  `REPOBOX_HOSTED_STATUS_PROBE=0`, which skips it and reports
  `readiness: not_checked` with `health_state: unknown`.
- A hosted `stack status --json` carries an additive `liveness` object with the
  same `{sandbox_id, state, exit_code}` shape as the `hosted_liveness` event.
  It is polled only when the HTTP probe did **not** prove the gateway is
  serving: a `200` needs no second opinion, and `REPOBOX_HOSTED_STATUS_PROBE=0`
  skips the liveness poll too, reporting `state: not_checked`. Budget for it —
  a liveness poll is a control-plane round trip through the sidecar, dearer
  than the HTTP probe, so a polling agent should set that variable. `stack
  status` stays a **bounded** read: the poll runs under a 15s ceiling of its
  own, tighter still than the launch gate's, so the worst case for
  a hosted `stack status` is one 10s HTTP request timeout plus one 15s poll. A
  poll that does not answer in time is `state: unknown`, which is what an
  unmade observation means; it is never read as either verdict.
  `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` can lower that ceiling but not raise
  it. A sandbox whose
  `liveness.state` is `exited` reports `health_state: unhealthy` whatever the
  HTTP class said and whether or not it ever served — a corpse is not a stack
  that is still starting.
- A hosted stack never reports `shared` Postgres. `--hosted modal` refuses
  shared Postgres outright, so `stack status` reports the data plane the launch
  baked — `local` for the in-sandbox server, `branch` for a host Xata fork —
  with `mode_source: guard`, even when the manifest default is `shared`.
- **`stack url` on a Daytona record mints signed, port-scoped, expiring URLs
  and persists none of them.** A Daytona sandbox is private by default: its
  stable hostname `{port}-{sandboxId}.<proxy-domain>` answers 401 without a
  credential, and the credential that opens it — the standard preview token —
  is **sandbox-wide**, opening the web terminal on `22222` and the toolbox API
  on `2280` as readily as the port it was asked for. Holding it is holding a
  root shell, so repobox never prints it, never logs it and never writes it to
  a record. What `stack url` hands out instead is a `create_signed_preview_url`
  per port: bound to one port, expiring after `--expires` seconds (default
  `3600`, bounds `60..=86400`, Daytona's ceiling and not repobox's), refused by
  name with `hosted_preview_unavailable` outside those bounds rather than
  clamped. The envelope adds `previews[]` (`{port, host, signed_url,
  expires_at}` — `host` is the stable tokenless hostname beside the expiring
  URL, so a build-time consumer takes the one that does not expire),
  `expires_at`, `expires_in_seconds`, `token_scope`, and `public`. **Every
  `signed_url` is a credential for its lifetime**; treat `stack url --json`
  output as one. `token_scope` is `port` on a private sandbox and `none` on a
  `--public` one, where the bare host is usable and is what `urls` carries. It
  is never `sandbox`: no surface in this release emits the sandbox-wide token.
  `--header` adds `header`, the `X-Daytona-Skip-Preview-Warning: true` pair
  that suppresses the interstitial a browser sees on a first load, with its
  `curl` spelling. A sandbox that is not running signs nothing and is refused
  with `hosted_preview_unavailable`.
- **`stack url --desktop` starts Daytona's own desktop and signs a PROBED
  port.** The desktop does not come from the platform supervisor — there is no
  Xvfb, x11vnc or noVNC anywhere in `modal_neura_start.sh`. It comes from
  the base image, driven through `computer_use`, which manages `xvfb`, `xfce4`,
  `x11vnc` and `novnc` as four auto-restarting processes. `--desktop` starts
  them if they are not up, reads the port websockify is really listening on,
  signs that one port, and prints
  `<signed>/vnc.html?autoconnect=1&resize=remote` under `urls.desktop`. The
  `/vnc.html` path is part of the answer: the preview root serves websockify's
  own directory listing of the noVNC install tree. The envelope adds `desktop`
  = `{status, novnc_port, desktop_port_source, vnc_port, display,
  listening_ports}`. `desktop_port_source` is `logs` (websockify's startup
  line, believed only when that port is also listening), `probe` (a listening
  IPv4 socket whose process is `websockify` or `novnc`), or `default` (`6080`,
  and only because something is listening on it) — **a default is reported as a
  default, never as a probe result**. Nothing listening is
  `hosted_desktop_port_unknown` and nothing is signed, because a signed URL for
  a port nothing answers on fails in a browser with no diagnosis. `vnc_port` is
  read rather than named: the managed `x11vnc` binds `5901` over IPv4 and
  leaves `5900` bound on IPv6 only, so a reader that took the lower port would
  report one nothing can reach. There is no `Desktop` readiness leg in this
  release: the readiness gate has no header support yet and would sit at 401
  against a private sandbox, so noVNC readiness lands with the gate's own
  increment.
- On a Modal record `stack url --json` adds `gateway` (the `:8080` tunnel), `tunnels`
  (`8080`/`9000`), and `runtime` to the existing `{environment, urls}` envelope,
  with `urls.web` = `{gateway}/`, `urls.api` = `{gateway}/api-backend/`,
  `urls.health` = `{gateway}/api-health`, and `urls.minio` = the `:9000` tunnel.
  `dev_login_url` is never emitted. `stack url` takes `--environment NAME` with
  the same meaning and the same default as `stack status`, `stack logs`, and
  `stack down`, so an agent can name the environment it just launched instead of
  relying on the checkout's branch; `gateway` is the same value that
  environment's `stack status` reports as `runtime.gateway_url`. An environment
  with neither a hosted record nor a local stack is `stack_not_running`, exactly
  as it is for `stack status`.
- bare `stack list --json` reports `running: true` and the hosted `runtime`
  while a created sandbox is recorded. It never probes the network, so its
  `runtime.readiness` is always `not_checked`.
- `stack exec -- COMMAND [ARGS...]` runs **inside the sandbox**. The argv is
  handed to `Sandbox.exec` as a vector, never joined into a shell string, so an
  argument containing `;` or `$(...)` is an argument. The working directory is
  `/workspace/platform`, where the image mounts the checkout; the sidecar
  reports the directory it actually used and a command that ran anywhere else
  fails with `hosted_sidecar_failed` rather than reporting success from the
  wrong place. Remote stdout and stderr stream as `log` events
  `{service: "sandbox", stream, line}` while the command runs, and **every line
  goes through the same redactor, with the same per-line bound, as hosted
  `stack logs`** — see *Hosted stack logs* below for exactly what is dropped and
  what is masked. That redactor's stated limit applies here too, and it is
  sharper on this path: the host composes **no** secret bundle for `exec` — the
  sandbox already holds the environment its launch injected — so redaction is by
  shape, not by a list of live values. It is therefore **best-effort**, and a
  bare value with no recognizable shape (an AWS *secret* access key, a
  `SESSION_COOKIE_PASSWORD` with no name beside it, a PEM body) survives it. Do
  not `exec` a command whose job is to print a secret value. A line that exceeds
  the host's raw byte bound is reported as dropped rather than silently
  discarded. Completion emits
  `hosted_exec` `{argv_head, returncode}` in `--json` mode: `argv_head` is
  `argv[0]` alone, never
  the command's arguments, and no environment is reported. The command's own
  exit status is then this process's exit status, exactly as for a local
  `stack exec` (see **Exit codes**); a remote signal death arrives as
  `128+signal`, and a sidecar that finishes without a usable `returncode` — or
  that streams no final result at all — fails with `hosted_sidecar_failed`
  rather than reporting success. So does one that
  lost part of the command's output, because "printed nothing" and "we lost all
  of it" are otherwise the same answer. Stdin is **not**
  forwarded: the remote command reads no input, so use `--` argv rather than a
  pipe. The remote command carries its own deadline (default one hour,
  `REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS`, falling back to
  `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`); a sidecar this host kills — by
  deadline or by interrupt — does not stop the remote command immediately, but
  that deadline bounds how long it can keep running in a billed sandbox. An
  interrupt (Ctrl-C or SIGTERM) fails the command with `operation_interrupted`
  (exit 1) instead of waiting it out; that envelope says the command's exit
  status is **unknown** and that it keeps running in the sandbox until it
  finishes or its own deadline expires — it does not claim a cleanup, because
  there is none to claim. Output is never dropped to keep up: a command that
  prints faster than this host reads is slowed by backpressure rather than
  truncated, so a chatty command can run slower under `exec` than in a terminal
  and still print everything. Every hosted `exec` failure leaves the
  sandbox running and recorded, so their suggestions say to re-run
  `repobox stack exec` and **not** to run `repobox stack down`.
  `stack exec --dry-run` contacts nothing and returns a receipt whose resource is
  `{command, environment, runtime, argv_head, workdir, executed: false}`.
- `stack restart` against a **Modal** record fails with
  `hosted_restart_unsupported` (exit 2), and that is the shipped answer rather
  than a missing increment: Modal exposes create, exec, terminate, and wait, so
  a sandbox's entrypoint *is* the sandbox and "restart" could only mean
  terminating this one and creating a different one with a new id and new
  tunnels. Use `repobox stack down` then `repobox stack up --hosted modal` for
  that, or `repobox stack exec` to run something inside the sandbox you already
  have.
- `stack restart [frontend|api|worker|all]` against a **Daytona** record
  restarts that service in place, because there the supervisor is a session
  command against a filesystem that outlives it. The argument defaults to
  `all`; `web` and `temporal-worker` are accepted as the names `stack status`
  and `stack logs` print, and anything else is `cli_usage_error` (exit 2)
  naming the four it takes. `all` restarts every service *this boot started*: a
  composition that deliberately leaves one off — the temporal worker is off in
  preprod-live — is reported as skipped rather than aborting the run, while
  naming that service directly is still a refusal. It runs
  `/workspace/platform/scripts/modal_neura_restart.sh SERVICE` in a session
  and streams the script's own output as `hosted_log`
  `{binding, source: "restart", stream, line}`, bracketed by
  `hosted_restart_start` `{service, script, sandbox_id}` and
  `hosted_restart_done` `{service, elapsed_ms, legs}`. Afterwards the readiness
  legs that service affects are re-run: `/api-health` for the api, `/api-health`
  and `/sign-in` for the frontend — `/sign-in` because release admission
  short-circuits exactly that path, so a rebuild with a stamp mismatch answers
  200 on one and 503 on the other forever. The worker binds no port, claims no
  leg, and is observed through `repobox stack logs worker`.

  A restart is **not** a relaunch: no `uv sync`, no `bun install`, no
  `alembic upgrade head` and no re-seed. A change that needs a migration or a
  new dependency still needs `stack down` then `stack up`. The floor is checked against the contract
  the **running supervisor** booted from, which repobox records on the launch
  record — not against the host checkout, because a sandbox keeps the supervisor
  it started with after the checkout advances. A sandbox whose supervisor
  predates `# repobox-start-contract: 3`, or one launched before repobox
  recorded that at all, is refused with `hosted_start_script_incompatible`
  (exit 2) **before** anything is sent; the remedy is one
  `stack up --runtime daytona`, which RESUMES the same sandbox — filesystem,
  database and hostnames intact — re-runs the supervisor over it and records the
  contract that boot used. and a service that does not come back is `hosted_restart_failed`
  (exit 1) carrying the `reason=` the script named. `--dry-run` returns the
  plan and changes nothing.
- `stack logs` reads the **sandbox's** log surface (see below).

### Hosted stack logs

`repobox stack logs` against a recorded hosted sandbox reads the certified
supervisor's log surface — `/tmp/neura-logs/` inside the sandbox, where
`scripts/modal_neura_start.sh` tees its own stdout to `supervisor.log` and
redirects every service it starts into its own file. It does **not** read the
sandbox's entrypoint stdout: that stream is only the supervisor's, cannot
answer `stack logs api`, and has no bounded tail or exit code.

- The optional argument is a **log source**, not a process: `alembic`, `api`,
  `branch-baseline`, `frontend`, `frontend-build`, `minio`, `nginx`,
  `nginx-access`, `pg-restore`, `postgres`, `rls-gate-post`, `seed`,
  `supervisor`, `temporal`, `temporal-worker`, `tenant-probe-baseline`,
  `tenant-probe-post` — every file the certified supervisor writes under
  `LOG_DIR`, including the one-shot RLS-gate, tenant-probe and restore
  diagnostics. Manifest binding names
  are translated (`web` -> `frontend`, `blob` -> `minio`, `worker` ->
  `temporal-worker`, `workflows` -> `temporal`, `gateway` -> `nginx`). Omitting
  it reads `supervisor`, the only log that exists before any service starts.
  A name that is neither is refused with `hosted_log_source_unknown` (exit 2)
  and a message listing every source, never an empty successful stream.
- `hosted_log_source` `{binding, source, path, tail, follow, sandbox_id}` is
  emitted once and names the mapping, so `hosted_log` stays `{binding, stream,
  line}` per line. `stream` is `stdout` or `stderr` from the in-sandbox reader.
  The two events' `binding` keys mean different things — `hosted_log_source`
  reports what was *typed* (`blob`, or `null` when the argument was omitted),
  `hosted_log` reports the resolved source (`minio`) — so `hosted_log` also
  carries an additive `source`, which is identical in both and is the key to
  join them on.
- **Every line is redacted**, by name-adjacency and by shape, by the *same*
  redactor `stack exec` output and the sidecar's stderr tail go through. There
  is one implementation on purpose: a second one written for a second surface is
  a weaker one, and the surfaces leak the same shapes. A line that
  *assigns* a credential-bearing name a value, mentions a name the sandbox is
  denied outright (`MODAL_TOKEN…`, `INFISICAL_…`, `XATA_…`, `RAILWAY_…`), or
  carries a database or userinfo-bearing URL is replaced whole with `[redacted:
  line named a secret]`. Every surviving line has credential-shaped *values*
  masked: provider token prefixes and JWTs (`ak-`, `as-`, `ghp_`,
  `github_pat_`, `sk-`, `sk_`, `rk_`, `npm_`, `glpat-`, `AKIA`/`ASIA`, `xoxb-`,
  `dop_v1_`, `eyJ` → `[redacted: token]`), `NAME=value`
  for secret-shaped names (`NAME=[redacted]`), the `X-Amz-Signature` /
  `X-Amz-Credential` parameters of a presigned URL, the value after a
  credential-bearing header or `"name": "value"` JSON key such as
  `Authorization:`, `Cookie:`, `X-Api-Key:`, `RootPass:` or `"password":`
  (`[redacted: credential]`), and any bare 32+ character alphanumeric value
  (`[redacted: high-entropy value]`), which is the shape of every credential
  the launcher generates. Lines are capped at 8000 characters — one bound for
  a log line and for a command's own output line, because one function bounds
  both. Whitespace is preserved, so a traceback keeps its indentation.
- **The limit of that guarantee, stated once for both surfaces.** This is a
  *shape* redactor, not a
  literal-value one: it never sees the launch's resolved secret bundle, so it
  recognizes a credential by the name next to it or by how it looks, not by
  comparing against what was injected. A short or word-shaped secret an
  application echoes in prose can still reach the stream, and conversely a 32+
  character checksum or git object id is masked as if it were one. The list of
  names whose *next* token is masked is closed rather than fuzzy, so
  `test_authorization: PASSED` keeps its result — the cost being that
  `"session_password": "…"` is masked only if the value itself has a shape. A
  hosted sandbox is an unauthenticated environment on public tunnels (see
  above); treat its logs, and anything you `exec`, on the same terms.
- Merely *naming* a secret does not delete a line. The certified supervisor's
  own diagnostics are name-dense — `FATAL: NEURA_MODAL_DB=xata requires
  DATABASE_URL from the launcher` — and those are exactly the lines
  `hosted_sandbox_exited` and `hosted_not_ready_timeout` send you here to read.
- **A sandbox that has already exited is still readable, and read the same
  way.** Its log files went with its filesystem and nothing can `exec` a `tail`
  in it, so `stack logs` serves the sandbox's own stdout and stderr instead —
  the certified supervisor is the entrypoint, so that output *is* the
  supervisor log, and it outlives the task. Only the `supervisor` source can be
  served this way; asking for a per-service log on an exited sandbox is refused
  rather than answered with the entrypoint's output under another name. The
  lines arrive as ordinary `hosted_log` events, so they pass through the
  redactor above exactly as a live read's would, and `hosted_log_eof` reports
  the *reader's* `exit_code` (`0` for a successful read) — the sandbox's own
  exit is reported by `hosted_sandbox_exited` and by `stack status`.
- `hosted_log_eof` `{binding, source, lines, stream_errors, exit_code, reason}`
  ends every
  read. `lines` counts what the log held; a broken remote stream contributes a
  marker line to the output and increments `stream_errors` instead, so a
  non-zero `stream_errors` means the read is incomplete whatever `exit_code`
  says. `exit_code` is the **in-sandbox** reader's, and it is `null` — not
  `0` — when no exit was observed. `reason` is `remote_exit` (the sandbox
  reported one), `stream_ended` (the stream stopped without one), or
  `interrupted` (the operator ended a follow). A non-zero `exit_code` fails
  with `hosted_log_unavailable` (exit 1); the usual cause is a log the
  supervisor has not created yet because it never started that service.
- `--follow` streams until you interrupt it. It has no call deadline, unlike a
  bounded tail. An interrupt closes the sidecar's stdin, which cancels the
  **remote** read — not the sandbox, and not by killing the sidecar — and exits
  0 with `hosted_log_eof` `reason: interrupted`.

## Database connection profile

`agent-context --json` reports a non-secret `database_connection` object. The
selected provider and a libpq 16 profile with `verify-full` TLS and system trust.
PlanetScale uses its returned PostgreSQL endpoint. Xata uses only the direct
`:5432` endpoint: never substitute a Xata pooler endpoint. Agents must preserve
those guarantees when adapting the URL to an application driver.
For `asyncpg`, pass `ssl=True` when constructing the connection or pool; do not
treat `sslrootcert=system` as a literal path and do not downgrade verification.
Run `repobox help connections --json` for the same guidance without loading a
project.

## Exit codes

| Exit | Kind | Agent behavior |
|---:|---|---|
| 0 | success | Continue. |
| 1 | runtime | Inspect error code and job state; retry only if suggested. |
| 2 | usage | Fix arguments or approval/input contract; do not retry unchanged. |
| 3 | not found | Discover resources/config first. |
| 4 | authentication | Run browser login or set both service-token variables. |
| 5 | conflict | Treat existing/in-progress/destructive-state conflict explicitly. |
| 6 | permission | Fix provider token grants; blind retries will not help. |

The 0–6 table is the frozen `ErrorKind` mapping. One exception: after a `stack exec` child that started and completed — including a non-zero wait status, including Unix signal death mapped as `128+signal` — Repobox emits a JSONL `result` event that carries `exit_code` and then terminates with that same code. There is no error envelope in that case. Distinguisher for agents: a `result` event means the process exit is the child's code; an error envelope on stderr means a Repobox kind (still 1–6). Spawn and setup failures still use `native_runtime_failed` at exit 1 with no `result`. Interrupts keep their existing interrupt codes: a hosted `stack exec` interrupted by Ctrl-C or SIGTERM fails with `operation_interrupted` at exit 1 and emits no `result`, and the remote command keeps running until its own deadline. `stack up` local launches still map a non-zero child onto `native_runtime_failed`. A hosted `stack exec` is the same contract with the child in a Modal sandbox: the remote `returncode` (signal deaths normalized to `128+signal`) is carried on `hosted_exec` and on the `result` event's `exit_code`, and becomes the process exit; a response with no usable `returncode` is `hosted_sidecar_failed` at exit 1, never a success.

## Authentication

Never pass the service-token secret in argv. For CI or an agent process:

```sh
export PLANETSCALE_SERVICE_TOKEN_ID='...'
export PLANETSCALE_SERVICE_TOKEN='...'
repobox auth status --json --no-input
```

For a project configured with `provider: xata`, supply the control-plane API
key through `REPOBOX_XATA_API_KEY`, falling back to `XATA_API_KEY`. Both are
secret environment variables and must never appear in argv:

```sh
export REPOBOX_XATA_API_KEY='...'
repobox auth status --json --no-input
```

An interactive human runs `repobox auth login`; Repobox opens PlanetScale's device-approval page, prints the confirmation code, polls for approval, validates the resulting Bearer access token, and stores it in the normal credential layer. `repobox auth logout` revokes a stored browser token before removing it locally.

An agent that needs human approval can use:

```sh
repobox auth login --json --no-input
```

That command emits an `auth_pending` JSONL event containing `verification_url`, `user_code`, `browser_opened`, and `expires_in_seconds`, followed by a terminal `result` event after approval. It never reads stdin. If either service-token variable is present, service-token mode takes precedence and both variables must be non-empty. Database connection URLs and access tokens are never returned by status or agent-context.

## Jobs and recovery

Create and pull operations append checkpoints even though the initiating command normally waits. After disconnection:

```sh
repobox job view latest --json
repobox job view latest --exit-status --json
repobox job resume EXACT_UUID --yes --json --no-input
```

`latest` is accepted only on reads. Resume and cancel require an exact UUID. A failed pull leaves local services stopped until a successful resume.

For streamed PostgreSQL imports, inspect `data.steps[].message` on `job view`
and the final command error instead of inferring the cause from a closed pipe.
Repobox preserves these stable error codes:

| Error code | Meaning | Agent action |
|---|---|---|
| `planetscale_import_failed` | `psql` rejected the restore or lost the target connection. | Retain the redacted diagnostic, check provider state, and resume only after correcting the target failure. |
| `local_postgres_dump_failed` | The source-side `pg_dump` exited unsuccessfully. | Fix the local Compose service or dump compatibility before resuming. |
| `database_stream_interrupted` | The target exited successfully before consuming the complete dump. | Confirm no managed child remains, inspect the target state, then resume the exact UUID. |
| `operation_interrupted` | SIGINT or SIGTERM was observed and bounded cleanup completed at the latest durable checkpoint. | Follow the command-specific suggestion: create and pull resume an exact job UUID; delete and prune are rerun idempotently. |
| `operation_interrupted_cleanup_incomplete` | Cooperative cleanup failed or exceeded 30 seconds. | Inspect the named PlanetScale role, managed child, and Compose service before resuming. |
| `operation_cleanup_failed` | The operation reached a result, but a required role or source-service cleanup failed. | Resolve the named residual resource before retrying or resuming. |
| `native_runtime_cleanup_incomplete` | A native runtime missed its graceful shutdown window, or Repobox could not signal, stop, or reap it reliably. | Retain the cleanup diagnostic and inspect descendants and listening ports before another run. |
| `compose_cleanup_anonymous_volume_unsupported` | A cleanup-aware Compose service declares an anonymous volume that cannot receive durable ownership identity. | Replace it with an explicitly managed or external named volume before start; do not retry unchanged. |
| `compose_cleanup_identity_ambiguous` | Durable Compose authority is missing or a same-project resource does not carry the complete exact invocation identity. | Inspect the durable identity and every reported resource; never retry destructively unchanged. |
| `compose_cleanup_incomplete` | Exact-ID cleanup was interrupted, failed, or preserved a non-external named volume without immutable delete authority. | Retain the typed state/report and retry the same identity after inspection, or perform the reported manual volume cleanup. |
| `environment_recovery_required` | A create or pull lineage still owns the environment, including a terminal job with residual provider checkpoints. | Resume the exact UUID when permitted, or explicitly delete the environment before starting a different mutation or runtime. |
| `environment_mutation_lineage_conflict` | More than one unresolved create/pull lineage targets the environment. | Inspect every named UUID, then explicitly delete the environment to reconcile recorded provider resources. |
| `environment_not_ready_for_pull` | A new pull was requested for an environment whose previous mutation is incomplete. | Resume the exact earlier job or delete and recreate the environment; do not start a fresh pull. |
| `pull_resume_identity_missing` | A resumable pull lacks its durable provider identity checkpoint. | Make no provider mutation. Inspect the job and use explicit environment deletion to reconcile resources. |
| `pull_resume_identity_mismatch` | Current service configuration differs from the provider identity checkpointed by the pull. | Restore the matching configuration to resume, or explicitly delete the environment using its recorded resources. |
| `create_resume_identity_missing` | A legacy resumable create lacks a complete provider identity checkpoint. | Make no provider mutation. Inspect the job and provider manually; Repobox will not infer ownership from current configuration. |
| `create_resume_identity_mismatch` | Current service configuration differs from the provider identity checkpointed by the create. | Restore the matching configuration to resume, or explicitly delete the environment using its recorded resources. |
| `pull_staging_branch_missing` | A staged or credentialed pull checkpoint refers to a staging branch that no longer exists. | Do not recreate it implicitly or delete the canonical branch. Inspect the exact job and provider state, then reconcile by explicit deletion if needed. |
| `environment_binding_config_mismatch` | Stored local state points at a different provider database or branch than current configuration. | Repobox blocks runtime, create, and new pull before mutation. Restore the matching configuration or explicitly delete and recreate the environment. |
| `environment_credential_target_mismatch` | Stored Xata runtime URLs do not match the provider-confirmed branch target or canonical `pepper_app` role. | Do not start the runtime. Resume the exact durable create job to rotate credentials for the confirmed branch. |
| `xata_base_branch_not_found` / `xata_branch_identity_ambiguous` | A configured logical Xata branch name resolves to zero or multiple provider branch IDs. | Correct the logical branch configuration or duplicate provider names before retrying. |
| `xata_branch_identity_mismatch` | Xata returned an empty provider ID or a logical name different from the requested child branch. | Do not stamp, hand off credentials, or delete the returned branch automatically. Inspect and reconcile the provider response manually. |
| `xata_branch_ownership_unproven` | A pre-existing Xata branch has neither an exact create marker nor a completed stored binding and is missing its identity stamp. | Do not write or delete it. Reconcile durable ownership evidence or use a different environment identity. |
| `identity_stamp_missing` | The branch has no single `_repobox_identity` row. | Do not hand off credentials; recreate the sandbox branch through Repobox. |
| `identity_stamp_mismatch` | The branch identity stamp differs from the selected project, environment, provider, or source branch. | Do not hand off credentials; reconcile the durable job or recreate the sandbox. |
| `identity_stamp_refused_base_environment` | The identity stamp names a base branch such as preprod, main, or prod. | Do not hand off credentials or run migrations against that branch. |
| `identity_stamp_runtime_role_writable` | The declared `runtime_role` can write `_repobox_identity`, or could acquire the ability to, so it could forge the branch identity that gates prune and ownership. Repobox grants it `SELECT` and revokes write, but a grant to `PUBLIC`, ownership of the table, membership in a write-capable role, superuser, membership of `pg_write_all_data`, or a column-level grant survives that revoke — including a membership that grants only `SET ROLE`, which confers nothing until the session runs one statement. Reachability is judged with `pg_has_role(..., 'SET')`, so a membership granted `WITH SET FALSE` is correctly not treated as write access; on servers before PostgreSQL 16, which lack that mode, the check falls back to `'MEMBER'` and may refuse a path `SET ROLE` would deny. | Do not hand off credentials. Run the exact statement named in the error's suggestion — a table `REVOKE`, a membership `REVOKE <role> FROM <runtime_role>`, or an owner reassignment — then retry `repobox stack up`. There is no override. |
| `database_preflight_failed` | The workspace-owned database preflight refused the branch, timed out, or exited unsuccessfully. | Run `scripts/db_preflight.py --mode quick --json` through the backend's locked uv project, inspect its redacted stderr log, and retry only after the named checks pass. |
| `database_preflight_unreadable` | The database preflight exited successfully without a readable JSON document. | Run the same locked script with `--json`, repair its output contract, and retry; Repobox will not hand off credentials. |
| `database_preflight_missing` | The explicit workspace backend, canonical preflight script, locked project metadata, or uv runner is unavailable or escapes the workspace. | Restore the active workspace backend's `scripts/db_preflight.py`, `pyproject.toml`, `uv.lock`, and uv runner; do not substitute another checkout. |
| `environment_delete_identity_missing` | Local state has no stored binding or create/pull checkpoint proving an exact delete target. | Inspect durable jobs and provider branches manually. Repobox will not delete a branch inferred only from current configuration. |
| `environment_provision_incomplete` / `environment_pull_incomplete` | All attempted calls returned, but durable steps or configured bindings are still incomplete. | Inspect the exact job and state; resume the lineage rather than treating the environment as ready. |
| `compose_pinned_service_reference_unsupported` | A surviving Compose service reaches a removed service through `links`, `network_mode`, or `volumes_from`. | Edit the Compose file to remove the reference or stop pinning the target service; do not retry unchanged. |
| `mixed_database_providers_unsupported` | One project config selects more than one database provider. | Configure every database service to use PlanetScale or every service to use Xata, then retry. |
| `xata_provider_defaults_mismatch` | Xata services in one project select different sizing or region defaults, which one shared provider client cannot safely apply. | Configure every Xata service with the same region, instance type, PostgreSQL version, and replica count. |
| `xata_replica_count_invalid` | The configured Xata replica count cannot be represented by the provider client. | Set each Xata service replica count between 0 and 255, then retry. |

Process stderr is drained concurrently, limited to the last 64 KiB, and
credential-redacted. A `BrokenPipe` caused by a failed `psql` process does not
replace the provider diagnostic. If a pending backup is part of the recovery,
add `--wait`; it is not a generic retry flag.

Cancellation is checked between service operations and at safe pull phases. Once
an irreversible branch swap begins, Repobox finishes the current consistency
phase, checkpoints it, and stops before starting another service. Delete and
prune likewise stop between durable targets rather than continuing through the
remaining list; rerun the same delete or prune command to finish them.

`repobox env delete ENV --dry-run --yes --json --no-input` lists every exact
checkpointed `organization/database/branch` target. If Repobox cannot prove
ownership from stored bindings or create/pull checkpoints, dry-run and execution
both fail before provider access.

A native command that deliberately daemonizes or creates a new session owns that
detached child's cleanup. It must trap Repobox's graceful interrupt and wait for
the child before exiting; agents should verify expected listening ports after
stopping such a runtime.

## Divergent secrets across the backend and frontend bundles

`stack up` materializes a backend bundle and a frontend bundle and folds them
into the single environment every local process receives. A name the two sides
disagree on therefore fails closed with `secret_bundle_failed`: merging it would
hand one side the other's credential.

When the two values are meant to differ — separately issued API keys for the same
provider, say — name the secret in `secrets.bundle_divergence` and map it to the
member entitled to the frontend copy:

```yaml
secrets:
  bundle_divergence:
    WORKOS_API_KEY: frontend    # a member declared in members[]
```

The two copies then stay separate rather than one winning:

- the **shared environment keeps the backend copy**, so every member not named
  here is unaffected;
- the named member's processes receive the **frontend copy**, applied per
  process at launch;
- `stack exec` belongs to no member, so it runs with the backend copy.

Both copies are registered with the log redactor, and every launch path — local
processes and image-mode containers alike — resolves its environment per member,
so a container never falls back to the shared copy.

Divergence chooses between two *bundle* copies, so it sits at the bundle layer
and never outranks a layer above it. If the same name is also resolved by
namespace isolation, a binding attachment, `generated_stable`, or
`secrets.overrides`, that value wins for **every** member, the entitled one
included — declaring a divergence must not quietly demote a higher-precedence
value back to a bundle one. The unused copy is still redacted either way.

Names absent from the map keep the existing fail-closed behaviour exactly, and a
name mapped to a member that `members[]` does not declare is rejected as
`unknown_member_reference` — a typo must not silently leave that member on the
wrong key. A listed name the two bundles happen to agree on, or that one of them
does not define, is simply not a divergence and is left alone; listing a name is
permission for it to differ, never a requirement that it does.

The field is optional and defaults to empty, so manifests that predate it parse
unchanged. Because the manifest schema is `deny_unknown_fields`, a manifest that
*uses* the field requires a Repobox build that understands it.

## Local state container inputs

A `state.*.local` block runs a container, and most images need environment input
to boot at all — a `postgres` image with neither `POSTGRES_PASSWORD` nor
`POSTGRES_HOST_AUTH_METHOD` exits 1 before it ever listens. Declare those inputs
in the local block:

```yaml
state:
  postgres:
    local:
      image: "pgvector/pgvector:pg18"
      host_port: 16432
      container_port: 5432
      command: [postgres]
      environment:
        POSTGRES_HOST_AUTH_METHOD: trust
```

These are **not** application secrets and never come from the secret bundle,
`generated_stable`, or `secrets.overrides`. They configure a throwaway container
published on loopback, and the value is identical for every developer who runs
the manifest, so a literal is the honest representation. The
`state.*.env` block above is unrelated: it names the variables by which *code*
reaches the service, and it keeps resolving exactly as before.

The two halves of the plumbing are deliberate. The generated Compose file
carries only the bare **names**:

```yaml
    environment:
    - POSTGRES_HOST_AUTH_METHOD
```

and the **values** reach Compose through its own process environment. No value is
written to disk, which preserves the secret-free generated-file invariant; and
names alone would resolve to empty, which for most images is as fatal as
declaring nothing.

That process environment is shared by the whole project, so two local states
that declare the same name with different values are refused as
`workspace_manifest_invalid` during resolution — before Docker is contacted, and
without echoing either value. The same refusal covers a name that is not a bare
environment-variable name and a declared name with an empty value.

It also covers any name beginning `DOCKER_` or `COMPOSE_`. The Docker CLI reads
its own configuration from the environment it is handed, so such a name never
reaches a container — it retargets the command Repobox is running. `DOCKER_HOST`
or `DOCKER_CONTEXT` would point `docker compose up` at a different daemon while
the ownership and cleanup commands, which do not receive this map, kept
inspecting the default one; the containers created on the other daemon would
never be cleaned and the cleanup would still report itself complete. The guard
is a prefix rather than a list of today's names, so a control variable Docker
adds later is covered without anyone remembering to extend it.

The field is optional and defaults to empty, so manifests that predate it parse
unchanged and generate byte-identical Compose projects. Because the manifest
schema is `deny_unknown_fields`, a manifest that *uses* the field requires a
Repobox build that understands it.

## When a local state is considered ready

`stack up` starts the generated Compose project with `--wait` and a bounded
`--wait-timeout`, so a container that dies during boot fails the command instead
of being reported as a successful start. Without `--wait`, Compose exits 0 as
soon as it has *created* the containers.

`--wait` on its own only proves a container is **running**. To make it prove
*readiness*, declare a healthcheck on the local state and Compose will wait for
healthy instead:

```yaml
state:
  postgres:
    local:
      # …
      healthcheck:
        test: [CMD-SHELL, "pg_isready -U postgres"]
        interval_seconds: 2
        timeout_seconds: 3
        retries: 15
        start_period_seconds: 5
```

Durations are whole seconds rather than Compose's Go duration strings, so an
unusable value is a manifest error the resolver reports rather than a Compose
parse failure discovered at start. Only `test` is required, and it must begin
with `CMD` or `CMD-SHELL`; every other field falls through to Compose's default
when omitted. Repobox never supplies a healthcheck of its own — a readiness
command is knowledge about the image, and the manifest is where that belongs.

Whether or not a healthcheck is declared, Repobox then waits for each reachable
local state to answer on its published host port before launching any code
binding, and refuses with `local_state_not_ready` if one never does. This is not
redundant with `--wait`: a published Docker port accepts connections as soon as
the container exists, so a freshly initialized Postgres accepts and immediately
resets for a second or more after Compose reports it running. A code binding
launched into that window fails at startup for a reason that has nothing to do
with its own code. A refusal here rolls the Compose project back exactly as a
failed start does.

## Stack error codes

Every stack error carries a non-empty `suggestion` with a concrete recovery command or flag.
A guard-forced mode is reported non-fatally in `stack_plan` as `binding.guard.code` using the same identifier, so an agent sees one string whether the guard was applied or the refusal was fatal.
The `Agent action` column is each code's catalogue suggestion. Two codes specialise it at the point of failure and the emitted `suggestion` is then longer than the row: `workspace_member_missing` substitutes the repository and the absolute path of every member checkout that is missing, and the hosted `stack exec` failures (`hosted_sidecar_timeout`, `hosted_sidecar_failed`, `hosted_sdk_unavailable`) substitute text that says the sandbox survived its command. In both cases the row's action remains true; the emitted one is the same advice with the specifics filled in.

| Error code | Exit | Meaning | Agent action |
|---|---:|---|---|
| `workspace_manifest_not_found` | 3 | No `repobox.workspace.yml` could be discovered. | Add `repobox.workspace.yml` at the workspace root, or re-run with `--repo PATH` pointing to a workspace. |
| `workspace_manifest_invalid` | 2 | The workspace manifest does not satisfy the versioned contract. | Read the validation message, run `repobox help stack --json` for manifest rules, fix `repobox.workspace.yml`, and retry. |
| `workspace_member_missing` | 2 | The manifest declares a member whose `path` is not a directory. `stack up` refuses before it resolves the environment, so this fires on `--dry-run` as well as on a real launch, and on the hosted path before any sandbox is created. | Clone the member repository the message names into the absolute path it names, or correct that member's `path` in `repobox.workspace.yml`, then retry. |
| `unknown_binding` | 3 | A mode flag or command named no workspace binding. | Run `repobox agent-context --json` to list workspace bindings, then retry with one of those names. |
| `illegal_mode_for_kind` | 2 | The selected mode is not legal for the binding's code or state kind. | Run `repobox agent-context --json` to inspect the binding's legal modes, then choose a listed mode flag. |
| `conflicting_mode_flags` | 2 | More than one explicit mode was selected for a binding. | Choose only one of `--shared`, `--local`, `--branch`, `--hosted`, or `--off` for the binding and retry. |
| `shared_temporal_refused` | 5 | A local queue consumer would poll shared preprod Temporal. | Re-run with `--shared temporal --yes` to accept preprod task-queue polling, or drop `--local worker`. |
| `migration_against_shared_data_refused` | 5 | A migration was requested while Postgres is shared. | Run `repobox stack up --branch postgres`, then re-run the migration with `repobox stack exec`. |
| `redis_never_shared` | 5 | Shared preprod Redis is not safely reachable from a sandbox. | Re-run with `--local redis`, or use `--off redis` when the selected services do not need Redis. |
| `nats_required_for_outbox` | 5 | A local outbox process requires local NATS. | Re-run with `--local nats`, or drop `--local outbox`. |
| `shared_frontend_is_shared` | 2 | A shared frontend cannot be repointed at one developer's local API. | Add `--local web` to exercise the local API through the UI, or drop `--local api`. |
| `write_escalation_requires_approval` | 2 | Shared-data write access was requested without approval. | Review the stack plan, then re-run with `--write --yes` to approve shared-data writes. |
| `build_arg_change_requires_rebuild` | 5 | A build-time environment value changed after the service was built. | Run `repobox stack down`, then re-run `repobox stack up` so the service is rebuilt with the new build argument. |
| `local_port_unavailable` | 5 | A local binding's configured port is already occupied. | Stop the process using the port, or change the binding's local port in `repobox.workspace.yml`, then re-run `repobox stack up`. |
| `local_state_not_ready` | 1 | A local state container started but never began answering on its published host port. | Run `repobox stack logs SERVICE` to see why the container never began answering, then re-run `repobox stack up`. |
| `secrets_bundle_unavailable` | 1 | The configured preprod secret bundle could not be materialized. | Run `infisical login` or `railway login` for the configured secret source, then retry `repobox stack up`. |
| `base_environment_attach_only` | 5 | The base environment may be attached to but never provider-branched. | Run `unset REPOBOX_BRANCH REPOBOX_ENV`; then attach with `repobox stack up --shared postgres`, or select a non-base environment with `repobox stack up --environment NON_BASE --branch postgres`. |
| `stack_not_running` | 3 | No supervised stack exists for the selected workspace and environment. | Run `repobox stack up` for this workspace and environment, then retry the command. |
| `runtime_supervisor_cleanup_incomplete` | 1 | A failed start or cancellation left exact-owned runtime resources whose absence is not yet proven. | Retry `repobox stack down`; do not remove the durable lifecycle journal manually. |
| `runtime_supervisor_stop_failed` | 1 | Reverse-order cleanup failed for one or more runtime instances. | Retry `repobox stack down`; the durable cleanup identities and reports remain available. |
| `runtime_instance_not_found` | 3 | A stack lifecycle command named no supervised runtime instance. | Run `repobox stack status --json` and retry with a listed runtime instance or service. |
| `unknown_template_reference` | 2 | A workspace binding references a template that does not exist. | Run `repobox help stack --json`, replace the unknown template reference in `repobox.workspace.yml`, and retry. |
| `binding_cycle_detected` | 2 | Workspace publishes and consumes declarations form a dependency cycle. | Inspect `repobox.workspace.yml`, remove the reported publishes/consumes cycle, and retry `repobox stack up`. |
| `stack_state_invalid` | 5 | Persisted stack state is corrupt, has an unsupported version, or has an unavailable or unverifiable process start identity. | Do not signal processes or delete state blindly; inspect `repobox stack status --json` and repair the reported state or process identity before retrying. |
| `provider_branch_listing_unavailable` | 1 | The provider could not return a complete branch listing with trustworthy timestamps. | Retry `repobox stack list --remote --json` and confirm complete provider timestamps before running prune. |
| `provider_operation_unsupported` | 2 | The selected database provider does not implement the requested operation. | Run `repobox agent-context --json` to inspect the configured provider, then choose an operation that provider supports. |
| `secret_source_unavailable` | 3 | The configured Infisical or Railway secret source is not installed or reachable. | Run `infisical login` or configure a Railway token, then retry `repobox stack up`. |
| `secret_bundle_failed` | 1 | The configured secret source could not return or parse the required bundle. | Verify the configured Infisical or Railway bundle path, then retry `repobox stack up --json --no-input`. |
| `secret_source_unauthorized` | 4 | The configured secret source rejected its credential. | Run `infisical login` or refresh the configured Railway token, then retry `repobox stack up`. |
| `shared_database_credential_unproven` | 5 | Shared Postgres did not resolve exclusively from the provisioned read-only tooling secret. | Run `infisical secrets get XATA_PREPROD_RO_URL --env=preprod --path=/repobox --plain >/dev/null`, then retry `repobox stack up --shared postgres`. |
| `write_escalation_invalid_mode` | 2 | Write escalation was requested while Postgres was not shared. | Remove --write, or select shared postgres before requesting one-invocation app-role access. |
| `workspace_branch_xata_invalid` | 2 | The workspace branch descriptor is not the strict secret-free Xata shape or selects a protected target. | Inspect the committed workspace descriptor and choose a derived `rbx-` target; never add a credential or connection URL to the manifest. |
| `workspace_branch_confirmation_required` | 2 | Branch creation was requested without interactive approval or `--yes`. | Review the dry-run plan, then re-run the same command with `--yes`; do not bypass lifecycle checks. |
| `workspace_branch_identity_unverified` | 5 | Durable lifecycle state and immutable provider observations do not prove one exact branch identity. | Inspect the durable lifecycle state and immutable provider ID; never retry or delete by branch name. |
| `workspace_branch_preflight_required` | 5 | The locked workspace preflight did not pass immediately before credential handoff. | Inspect the durable lifecycle state and rerun the locked preflight after correcting its reported check; never bypass it. |
| `workspace_branch_cleanup_incomplete` | 5 | Cleanup lacks compensating-delete authority or could not prove completion for the exact created ID. | Inspect the durable lifecycle state and immutable provider ID; never infer a delete target from the branch name. |
| `image_reference_incomplete` | 2 | An image binding names neither a digest nor a tag, or omits registry/repository. | Set `image.digest` (preferred) or `image.tag` plus `registry` and `repository` in `repobox.workspace.yml`. |
| `image_mode_illegal_for_state` | 2 | Image mode was selected for a stateful binding. | Use `--shared`, `--local`, `--branch`, or `--off` for state; reserve `--image` for code bindings. |
| `image_digest_unresolved` | 3 | The image tag could not be resolved to a digest. | Pin `image.digest` in the manifest, or confirm the tag exists and is reachable. |
| `image_registry_unauthenticated` | 4 | The registry rejected credentials while resolving or inspecting the image. | Re-authenticate with the registry, then retry `repobox stack up`. |
| `image_build_arg_mismatch` | 2 | A `build_arg: true` value differs from the image config, or the image config has no baked value and the manifest declares no expectation. | Rebuild and republish the image with the current build arguments, or select a digest whose baked `Config.Env` / `org.repobox.build_arg.*` values match. |
| `hosted_runtime_required` | 2 | `--hosted BINDING` was given without a hosted runtime selector. | Pass `--runtime modal` to select the whole-stack Modal runtime, or drop `--hosted BINDING` until railway hosted bindings ship. |
| `hosted_runtime_unknown` | 2 | A hosted launch record names a `provider` this repobox build has no driver for, or `--runtime` resolved to a runtime no driver in this build claims. The record case is reported rather than skipped: the sandbox it describes may still be running and billing. `--runtime daytona` parses and lands here in this release, on `--dry-run` as well as on a launch, because no Daytona driver exists yet. | Upgrade repobox to a build that drives the provider named in this message; the sandbox may still exist and bill, so remove it in that provider's dashboard if no upgrade is available. |
| `hosted_runtime_mixed_with_bindings` | 2 | A whole-stack runtime was combined with leftover `--hosted BINDING` values. | Use `--runtime modal` alone; leftover `--hosted BINDING` cannot share one whole-stack sandbox. |
| `hosted_runtime_name_collides_with_binding` | 2 | A workspace binding is named after the selected whole-stack runtime (`modal` or `daytona`). A binding of that name used with no runtime of the same name selected is unaffected: the collision is only where a reader could not tell which one an envelope means. | Rename the workspace binding this message names, or drop the `--runtime` selector of that name. |
| `hosted_runtime_conflict` | 2 | One argv named two different runtimes, for example `--runtime daytona --hosted modal`. Never resolved by precedence: a silent winner launches the wrong cloud. | Name one runtime: use `--runtime daytona` or `--runtime modal`, and drop the other selector. |
| `hosted_share_unsupported` | 2 | `--share` was requested with the Modal hosted runtime. | Drop `--share`; Modal already publishes encrypted tunnels. |
| `hosted_shared_postgres_refused` | 2 | Postgres would be shared under `--hosted modal`, by flag or manifest default. | Re-run with `--local postgres` for in-sandbox Postgres; shared preprod Postgres is refused under `--hosted modal`, and host Xata (`--branch postgres`) is not wired yet. |
| `hosted_sdk_unavailable` | 2 | `--hosted modal` selected the Modal runtime but uv, Python 3.12, or the Modal SDK is missing. | Install uv with Python 3.12 so `uv run --with modal --python 3.12` can start the Modal sidecar, then retry `repobox stack up --hosted modal`. |
| `hosted_checkout_lock_held` | 2 | Another hosted launch already holds the checkout lock for this worktree. The lock is keyed on the worktree and not on a provider, so one checkout holds one lock whichever runtime took it out. | Wait for the in-flight `repobox stack up --hosted modal` from this checkout to finish, or run `repobox stack down` to release the checkout lock, then retry. |
| `hosted_record_permission` | 2 | The hosted Modal record could not be written with mode 0600. | Ensure the XDG hosted record directory is writable by this user, then retry `repobox stack up --hosted modal`. |
| `hosted_secret_not_allowlisted` | 2 | A secret name is not on the hosted Modal allowlist (or a frontend `.npmrc` env-ref names one that cannot be injected). | Remove the non-allowlisted secret or restore an env-ref whose name is in the hosted SECRET_ALLOWLIST, then retry `repobox stack up --hosted modal`. |
| `hosted_npmrc_literal_credential` | 2 | The discoverable frontend `.npmrc` has a literal `_authToken`, `_auth`, or `_password` value. | Replace literal `_authToken`/`_auth`/`_password` values in the frontend `.npmrc` with `${NPM_TOKEN}`, then retry `repobox stack up --hosted modal`. |
| `hosted_start_script_missing` | 2 | The checkout has no `scripts/modal_neura_start.sh`, so the certified hosted image cannot boot. | Add `scripts/modal_neura_start.sh` to the checkout (platform artifact), then retry `repobox stack up --hosted modal`. |
| `hosted_start_script_incompatible` | 2 | The checkout's `scripts/modal_neura_start.sh` stamps a `# repobox-start-contract:` revision older than this runtime needs, or stamps none at all. Distinct from `hosted_start_script_missing`, which is "there is no supervisor here". | Merge platform PR #1516 (or a later `origin/staging`) into the checkout this launch stages so `scripts/modal_neura_start.sh` carries `# repobox-start-contract: 2`, then retry; `repobox stack up --runtime daytona --data seed` is not a way around it, because the marker also gates the harness-from-worktree install. |
| `hosted_root_missing` | 2 | A root named with `--frontend-root` or `--harness-root` is not a directory on this host, or is a directory with no `.git` in it. Only a root a flag named is checked: the frontend fallbacks (`NEURA_MODAL_FRONTEND_ROOT`, the manifest `frontend` member, the `neura-frontend` sibling) are left alone, because a refusal underneath them would change launches that passed no new flag. Refused at parse time, so `--dry-run` never previews one. | Point the flag named in this message at a git worktree that exists on this host. `--frontend-root` and `--harness-root` are explicit and are never discovered, so a moved or not-yet-cloned checkout is refused here rather than staged as an empty tree. |
| `daytona_api_key_missing` | 2 | `--runtime daytona` was selected and no `DAYTONA_API_KEY` is resolvable from the process environment. Refused before any network call, so a `--dry-run` never previews a plan it could not execute, and an SDK 401 traceback never stands in for a named error. | Export `DAYTONA_API_KEY` in the environment that runs repobox (it is never injected into the sandbox and is never read from a `.env` file), then retry `repobox stack up --runtime daytona`. |
| `hosted_snapshot_missing` | 2 | The snapshot this launch resolves to does not exist on the Daytona account. A listing that could not be read reports as a sidecar failure instead, because a failure to look is not a proof of absence. | Run `repobox stack status --json` to see the snapshot this workspace resolves to, build it with the Daytona snapshot tooling, then retry the launch. |
| `hosted_snapshot_inactive` | 2 | The snapshot exists but Daytona deactivated it after two weeks of disuse, so it cannot create a sandbox until it is re-activated. Distinct from missing on purpose: its contents are intact. | Re-activate the snapshot this message names in the Daytona dashboard and retry the launch; the snapshot's contents are intact and do not need rebuilding. |
| `hosted_quota_exhausted` | 2 | The Daytona region has no headroom for another sandbox of this shape, or the shape exceeds a per-sandbox maximum — including one the API reported as `null`, which means "not reported" and never "unlimited". The message names the binding dimension, both numbers, and whether the cap was reported or assumed. | Run `repobox stack down --delete` on a workspace you are finished with to free the CPU, memory, or disk this message names, or ask Daytona support to raise the per-sandbox cap it names, then retry. |
| `hosted_data_dump_unsupported` | 2 | `--data clone` asked for the published preprod dump and this repo/environment does not carry all six `REPOBOX_R2_*` keys in Infisical `<env>:/repobox`. All six or none: a partial set is an adoption in progress, and a missing key never licenses another bucket or another credential. | Add the six `REPOBOX_R2_*` keys to this repo's Infisical `<env>:/repobox` path (see docs/r2-convention.md), or launch with the seeded data mode instead of the published dump. |
| `hosted_data_dump_unavailable` | 2 | The dump `latest.json` points at could not be read or could not be verified: a missing object, a pointer and manifest naming different dumps, a downloaded dump whose sha256 does not match the manifest, or an in-sandbox copy that does not match the host's. A truncated dump restores cleanly and passes the RLS gate, so the hash is the only thing that catches it. | Re-run the dump refresh job for the source environment this message names so `latest.json` and its timestamped directory agree again, then retry; do not fall back to an older dump directory. |
| `hosted_data_dump_invalid` | 2 | `preprod.dump.meta.json` does not hold exactly the eight RLS gate keys. The in-sandbox supervisor diffs every key in that file against the restored database, so one extra key — `sha256` is the one a producer reaches for — is a guaranteed `FATAL: RLS fingerprint incomplete` after the restore has already run. | Fix the refresh job so `preprod.dump.meta.json` carries exactly the eight RLS gate keys and nothing else, re-publish the dump, then retry. |
| `hosted_sandbox_stopped` | 1 | A read surface found the sandbox `stopped` or `archived` rather than running. Its filesystem and its preview hostnames are preserved and the launch record is kept, so this is a resumable state and not a death. | Run `repobox stack up --runtime daytona` to resume the stopped sandbox this workspace recorded, or `repobox stack down --delete` to remove it; a stopped sandbox still costs disk. |
| `hosted_bundle_failed` | 1 | The host could not capture a worktree as a git bundle: git refused, the snapshot object store is gone, or the worktree is not a readable repository. No sandbox state changed — the failure is entirely host-side, before anything was uploaded. | Run `git status` in the worktree the message names to confirm it is a readable git repository, then retry `repobox stack up --runtime daytona`. |
| `hosted_sync_failed` | 1 | A bundle reached the sandbox and the in-sandbox apply refused it. A missing thin-bundle prerequisite is NOT this error — that is recovered automatically by rebuilding the bundle standalone and retrying once, and this code is raised only when the standalone retry fails too. The message carries the repository, the exit code and the apply output. | Read the apply output in the message, then re-run `repobox stack sync --runtime daytona`; add `--dry-run` first to see which repository, bundle shape and size the next attempt would send. |
| `hosted_restart_failed` | 1 | `scripts/modal_neura_restart.sh` ran in the sandbox and a service did not come back. The message carries the exit code and the `reason=` token the script printed — `restart_snippet_missing`, `restart_frontend_build_failed`, `restart_<service>_exited`, `restart_<service>_unhealthy`, `restart_<service>_port_busy`, `restart_<service>_not_stopped`. The sandbox and every service that was not being restarted are still running; a frontend rebuild that fails restores the bundle that was serving, because the build runs before anything is stopped and the previous output is renamed aside first. A restart is not zero-downtime: while the frontend rebuilds, the served app is inconsistent. | Read the restart output in the message for the `reason=` line it names, fix the cause in the worktree, then `repobox stack sync --restart`; the sandbox is still running, so do not run `repobox stack down`. |
| `hosted_sidecar_failed` | 1 | The Modal sidecar ran and the operation failed; the message carries a bounded, secret-redacted tail of its stderr. | Read the redacted sidecar stderr in the message, fix the reported Modal failure, then retry `repobox stack up --hosted modal`; run `repobox stack down --force` first if a hosted record was left behind. |
| `hosted_sidecar_timeout` | 1 | The Modal sidecar exceeded its deadline for this verb and was killed. | Retry `repobox stack up --hosted modal`, or raise `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` when a cold image bake legitimately needs longer; run `repobox stack down --force` to clear the record the timed-out launch left behind. |
| `hosted_terminate_unproven` | 2 | `stack down` could not prove the recorded Modal sandbox is gone, so the record and the checkout lock were kept. | Re-run `repobox stack down --force` to delete the hosted record named in this message and release the checkout lock; the Modal sandbox may still be running until its TTL, so terminate it in the Modal dashboard too. |
| `hosted_restart_unsupported` | 2 | A hosted Modal record exists and Modal has no in-place restart: a sandbox's entrypoint is the sandbox, so replacing it means terminating this one and creating a new one with a new id and new tunnels. | Run `repobox stack down` (add `--force` if the teardown cannot prove the sandbox is gone) and then `repobox stack up --hosted modal` to replace the sandbox; to run a command inside the sandbox you already have, use `repobox stack exec` instead. |
| `hosted_branch_unsupported` | 2 | `--hosted modal` resolved Postgres to `branch` mode, which would bake a sandbox with no database because host Xata provisioning is not wired. | Re-run with `--local postgres` for in-sandbox Postgres; `--branch postgres` under `--hosted modal` needs host Xata provisioning that is not wired yet. |
| `hosted_stack_active` | 2 | A hosted sandbox is recorded for this environment, so starting another stack for the same environment is refused: the two stacks do not see each other and the sandbox keeps billing behind whichever one the read surfaces report. The message names the **recorded** provider, which is the one `stack down` has to reach — one runtime may be live per workspace and environment, so this covers a hosted record under a local launch and a hosted record under a launch naming a different hosted runtime. | Run `repobox stack down` to terminate the hosted sandbox recorded for this environment before starting another stack for it, adding `--force` if the teardown cannot prove the sandbox is gone. |
| `local_stack_active` | 2 | A live local stack owns this environment, so launching a hosted sandbox for the same environment is refused. The message names the requested runtime. | Run `repobox stack down` to stop the local stack for this environment before launching a hosted sandbox for it. |
| `hosted_not_ready_timeout` | 1 | The host-side readiness gate never observed HTTP 200 on the hosted gateway (or the MinIO browser leg) before the budget expired. The message reports the liveness the gate actually observed, and the launch record is kept. | Read `repobox stack logs --json` for the sandbox supervisor log, re-probe with `repobox stack status --json`, whose `liveness` says whether the sandbox is still running, then run `repobox stack down` to terminate the sandbox this launch left recorded. |
| `hosted_preview_unavailable` | 2 | No Daytona preview URL could be signed: either the sandbox is not running — signing a port that is not serving yields a link that fails in a browser with no diagnosis — or `--expires` fell outside Daytona's own bounds of 60..=86400 seconds, which is refused rather than clamped so nobody schedules around a lifetime the URL does not have. | Run `repobox stack status --json` to read the sandbox's state, `repobox stack up --runtime daytona` to resume it if it is stopped, and retry; if the message names the expiry bounds instead, re-run `repobox stack url` with `--expires` between 60 and 86400 seconds. |
| `hosted_desktop_unavailable` | 2 | Daytona's `computer_use` surface could not start, inspect or stop the desktop — most often because the sandbox is not running, occasionally because its image carries no desktop stack. Reported as a posture with the control plane's own reason rather than as a generic sidecar failure. | Run `repobox stack status --json` to confirm the sandbox is running, then retry `repobox stack url --desktop`, which starts the desktop itself; if computer_use keeps refusing, the sandbox's image has no desktop stack and needs rebuilding from the repobox base snapshot. |
| `hosted_desktop_port_unknown` | 2 | The desktop reported a status but no noVNC port was observed **listening**, so nothing was signed. The message names every port that was listening, which is how a reader tells "the desktop never bound" from "the sandbox is empty": Daytona's own reserved ports (`2280`, `22222`, `33333`) are bound either way. `6080` is never assumed — a documented default is not a probe result. | The desktop reported a status but nothing is listening on a noVNC port, so no URL was signed. Retry `repobox stack url --desktop` once -- websockify takes a few seconds to bind -- and if the port list in the message still shows no 6080, read `repobox stack logs --json` and restart the sandbox with `repobox stack down` then `repobox stack up --runtime daytona`. |
| `hosted_sandbox_exited` | 1 | A control-plane liveness poll found the hosted Modal sandbox's task already finished while the readiness gate was waiting; the message names the sandbox and its exit code. The launch record is kept and this checkout's lock is released, so every command below runs and a replacement `stack up` is not refused. | Read `repobox stack logs --json` for the supervisor output that ends at this exit, then run `repobox stack down` to clear the record the exited sandbox left behind, adding `--force` if the teardown cannot prove the sandbox is gone. |
| `hosted_supervisor_exited` | 1 | The Daytona sandbox is running and the platform supervisor inside it exited, so `:8080` answers 502 permanently. Distinct from `hosted_sandbox_exited` (a Modal sandbox whose entrypoint died, taking its work with it) and from `hosted_sandbox_stopped` (a resumable sandbox with its filesystem intact). | The sandbox is healthy and the stack inside it is not. Read `repobox stack logs supervisor` for the phase it died on, fix the cause in the checkout, then `repobox stack up --runtime daytona` again -- a resume re-runs the supervisor over the same filesystem. Do not `stack down --delete` for this: the sandbox is fine. |
| `hosted_sandbox_absent` | 1 | The sidecar's recovery ladder ran against a readable sandbox inventory and the recorded sandbox name was in neither `Sandbox.list()` nor the name index, so there is no sandbox left to terminate. Raised inside the TTL reap, which reports it per record rather than failing the command. | No action is required for the sandbox itself: the Modal control plane reports no sandbox under the recorded name, so there is nothing left to terminate. Re-run `repobox stack prune --older-than 0h` if a launch record naming it is still on this machine. |
| `hosted_log_source_unknown` | 2 | `repobox stack logs NAME` named something that is neither a hosted log source nor a manifest binding that maps to one; the message lists every source. | Re-run `repobox stack logs SOURCE --json` with one of the hosted log sources listed in this message, or omit the argument to read the sandbox supervisor log. |
| `hosted_log_unavailable` | 1 | The in-sandbox reader for this log source exited non-zero, usually because the certified supervisor never started that service and so never created its log. | Read `repobox stack logs --json` for the supervisor log, which exists from the first second of boot, and check `repobox stack status --json` for whether the sandbox is still running before retrying this source. |
| `hosted_operation_unsupported` | 2 | A hosted Modal sandbox is recorded for this workspace and environment, and the requested stack verb has no hosted implementation in this release. Also raised by `stack sync` and `stack restart` when a `--runtime` names a provider the launch record contradicts, and by `stack sync` against a Modal record, whose checkout is baked into an image rather than re-stageable. | Use `repobox stack status --json`, `repobox stack url --json`, or `repobox stack logs --json` to observe the hosted sandbox, and `repobox stack down` to terminate it. |
| `hosted_secret_source_unsupported` | 2 | `--hosted modal` was selected for a workspace whose `secrets.source` the Modal runtime cannot compose. | Set `secrets.source: infisical` in the workspace manifest, or drop `--hosted modal` until the Modal runtime can compose your secret source. |

## Compatibility

- `schema_version: 1` is the compatibility boundary for output and config.
- Making a previously required config field optional is widening writer acceptance and is
  backward-compatible within schema version 1; this ruling applies to `local.compose_service`.
- Additive fields and commands are allowed in v0.x; consumers must ignore unknown response fields.
- Field removal, semantic reuse, or exit-code reassignment requires a major version.
- Committed schemas under `docs/schemas/` are regenerated and diffed in CI.
- Stack payloads use the same additive-only `schema_version: 1` boundary and
  the same committed-schema CI diff.
- Update checks are at most daily, go to stderr, skip JSON/CI, and can be disabled with `REPOBOX_NO_UPDATE_CHECK=1`.

## Browser sessions and PR evidence (Daytona)

`browser` controls an application browser in an existing running Daytona stack.
It never provisions a sandbox or data branch. The calling Claude/Codex session
chooses Playwright actions. Read the bundled skill with `repobox browser skill`
(no workspace needed); its JSON form exposes the same Markdown.

For an older snapshot, `browser setup -e ENV` installs the pinned Playwright
1.60.0 Chromium build, Xvfb and FFmpeg inside that sandbox. New browser-enabled
images already contain these tools. `browser open -e ENV --preset phone|laptop`
returns a durable `bs_UUID`. Phone is 390×844 CSS pixels at DPR3 (1170×2532
capture); laptop is 1440×900 at DPR2 (2880×1800 capture). These are responsive
Chromium layouts. The capture is the application viewport without browser chrome;
scroll to demonstrate offscreen content.

`browser exec SESSION -- ACTION ...` drives the persistent page. `snapshot`
returns an ARIA tree; native semantic/CSS selectors address elements, without an
additional model or generated automation script. `--stdin -- fill SELECTOR` and
`--stdin -- type SELECTOR` read a value from stdin, stripping one final newline;
this is the required input path for credentials. Values are not echoed in action
receipts. The recorder captures the actual rendered page: authenticate before
recording when credentials must not appear in media.

`evidence start --session SESSION` acknowledges after a first frame and returns an
`ev_UUID`. Use `browser exec SESSION --recording RUN -- ACTION ...` to refuse an
action unless that exact run is capturing. An interruption during an action may
leave its application outcome unknown; observe before retrying. The recorder
uses H.264 MP4 at 30fps, a visible cursor, a fixed raster, optional caption overlays,
and no time compression. `evidence screenshot RUN` adds a viewport PNG;
`evidence annotate RUN --text TEXT` adds a temporary caption. Runs are bounded by
`--max-seconds` (default 180, maximum 600), approximately 512 MiB total output, and 49
screenshots plus one video. Reaching a limit seals the run with an explicit
`stop_reason`; it never resumes invisibly.

`evidence stop RUN` seals and validates the video, downloads artifacts to private
host state, verifies SHA256 and byte counts, and returns absolute paths. Retry it
to recover interrupted downloads. A dead worker's unsealed manifest becomes
incomplete only after transport proves that its exact process exited. It cannot
be published as successful evidence. `browser close SESSION` refuses an active
run; stop and retrieve it first. Closing leaves the application sandbox running.

Setup, open, capture start/stop and publication emit JSONL through a final
`result` event. Short actions, screenshot, annotation, reads, and dry runs emit
one JSON envelope. Mutations carry `undo_command` or `undo_reason`. Session/run
metadata lives in the workspace's private `browser-evidence/` host-state directory,
separate from hosted launch records. Cookies and profiles remain in the sandbox.
`browser list` and `evidence list/view` report locally recorded state; browser
status probes the live worker. Only status/view accept `latest`; mutations
require canonical exact IDs. `evidence view RUN --exit-status` fails unless the
run is complete and downloaded. Global `--dry-run` performs no mutations.
`--no-input` permits an explicitly requested sandbox browser; it suppresses
interactive authentication browsers, prompts and TUIs.

`evidence publish RUN --pr https://github.com/OWNER/REPO/pull/NUMBER` uses the host's
`gh` 2.99+ authentication and attachment upload. `--body-file` adds a narrative.
It checks local hashes and sizes, creates a durable publication intent, and
reconciles a run marker before posting. Each run gets one comment. Repeating the
same run and PR returns that comment; a different PR is a conflict. Partial
attachment success returns the existing URL and a nonzero result, without posting
a duplicate. An uncertain POST is never automatically replayed. GitHub.com and
GitHub cloud residency hosts support attachments; GitHub Enterprise Server does
not currently support this gh attachment route. Image uploads are limited to
10MB and videos to 100 MB (free repositories may impose 10 MB for video).

Capture provenance reports sandbox synced snapshot commits from the launch
record. Syncing source without restarting production services does not prove
that source was serving. The PR head observed at publication is recorded
separately and is never substituted for the captured source revision.
