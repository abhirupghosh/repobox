# Changelog

All notable changes to Repobox will be documented here.

## Unreleased

### Removed

- **Breaking:** `stack up --runtime daytona --data clone` is removed. Sandboxes no
  longer copy real tenant data; `--data seed`, which loads a
  deterministic scenario pack (`--scenario PACK`, default `e2e-minimal`), is the
  only data mode. `--data clone` and `--data branch` are refused at parse time
  (`cli_usage_error`, exit 2) with a message naming
  `--data seed --scenario <pack>`. `--data seed` keeps working unchanged.
- Removed with it: the Daytona sidecar's `dump_fetch` verb and its `boto3`
  dependency, the six `REPOBOX_R2_*` keys and their secret-source resolution, the
  clone supervisor data-mode token, the `hosted_data_dump_keys` and
  `hosted_data_dump` stream events, and the error codes
  `hosted_data_dump_unsupported`, `hosted_data_dump_unavailable` and
  `hosted_data_dump_invalid`. The R2 convention doc and the dump-refresh
  runbook are deleted. The boot contract names are otherwise unchanged.

### Added

- `stack up --runtime daytona --data seed --scenario PACK` loads a named
  scenario pack into the sandbox's empty database
  (`NEURA_SANDBOX_SCENARIO_PACK`). Absent means
  the checkout's default, `e2e-minimal`.
- Persistent Daytona `browser` sessions controlled by the calling agent through
  Playwright actions, with responsive phone and laptop presets and a bundled
  `browser skill` workflow.
- `evidence` recording, sharp viewport PNGs, optional captions, verified local
  downloads, and explicit-PR GitHub attachment publishing with one comment per
  run and reconciliation after interrupted or partial publication.
- Additive v1 browser-session and evidence-run JSON schemas. Capture needs the
  updated Daytona image with pinned Playwright Chromium and FFmpeg; publishing
  needs host `gh` 2.99 or newer. Existing command contracts are unchanged.


## [0.4.0] - 2026-09-20

The hosted Daytona release. v0.3.1 could run an application stack on Modal,
where the checkout is an image layer; this cut adds a second hosted runtime
where the checkout is *synced* into a long-lived sandbox, and with it the
`--runtime <local|modal|daytona>` grammar that ADR 0001 §14 named as the
long-term replacement for its own expedient `--hosted modal` token. One command
— `repobox stack up --runtime daytona --data clone --local postgres
--frontend-root PATH --harness-root PATH` — creates or resumes a sandbox,
stages three host worktrees into it as real git clones, restores a published
base-environment dump behind the RLS parity gate, boots the certified supervisor, and
does not exit 0 until a three-leg readiness gate has proved the stack is
serving. `stack sync` re-sends only what changed, `stack restart` and
`stack sync --restart` make an edit live without discarding the warm database,
and `stack exec`, `stack logs`, signed preview URLs and a noVNC desktop sit on
top. The dev-login path is gone from every hosted surface. Ships #271, #272,
#273, #274, #275, #278, #280, #282, #283, #285, #287, #288, #289, #295, #297,
#302 and #303; the numbers cited inside the entries below are the issues those
pull requests closed.

### Added

- **`stack restart [frontend|api|worker|all]` and `stack sync --restart`, on
  Daytona.** A sync delivers bytes into a running sandbox and changes nothing it
  serves: the frontend serves a production Next build through `next start` and
  the api runs uvicorn without `--reload`, so neither picks up new source on its
  own. Until now the only way to see a one-line edit was `stack down` plus
  `stack up` — 85 seconds, and it threw away the warm database, the restored
  clone and every other service. `stack restart` re-runs the supervisor's own
  restart script inside the sandbox for one service and
  streams its output as `hosted_log` with `source: "restart"`, bracketed by
  `hosted_restart_start` and `hosted_restart_done`; `stack sync --restart`
  restarts the services whose repository that sync actually changed (the
  frontend root restarts the frontend; the checkout or the harness worktree
  restarts the api and the worker, which share one Python environment) and
  reports them in the summary's new `restarted` array, which is always present
  and empty when nothing was restarted.

  Afterwards the readiness legs that service invalidated are re-run through the
  same gate `stack up` uses — `/api-health` for the api, `/api-health` and
  `/sign-in` for the frontend, because release admission short-circuits exactly
  that route and a rebuild with a stamp mismatch answers 200 on one and 503 on
  the other forever. The temporal worker binds no port, claims no leg, and signs
  no preview URL; read `stack logs worker` for it.

  A restart is **not** a relaunch: no `uv sync`, no `bun install`, no
  `alembic upgrade head`, no re-seed. It needs a supervisor at
  `# repobox-start-contract: 3`, a floor of its own above the launch's, checked
  host-side **before** the upload — a revision-2 checkout still launches
  perfectly, it simply wrote no relaunch snippets. Modal keeps its
  `hosted_restart_unsupported` refusal: there a sandbox's entrypoint *is* the
  sandbox. New error code `hosted_restart_failed` (exit 1), carrying the
  `reason=` the supervisor's script printed and a suggestion that does not send
  an agent to tear down a sandbox that is still running.

  The restart floor is checked against the contract the **running supervisor**
  booted from, recorded on the launch record as `start_contract`, not against
  the host checkout: a sandbox keeps running the supervisor it started with
  after the checkout advances, and that older supervisor wrote none of the
  relaunch snippets a restart re-executes. A record that cannot prove its boot
  contract is refused too, rather than falling back to the checkout: every such
  record predates this verb, so the fallback would say "go ahead" for exactly
  the sandboxes it is wrong about. The remedy is one `stack up --runtime
  daytona`, which resumes the same sandbox with its filesystem and database
  intact, re-runs the supervisor over it, and records the contract. `stack sync` and `stack restart` also
  now **serialize against each other** per workspace and environment across the
  whole read-change-write path, because two concurrent runs would apply bundles
  built from different snapshots and leave the loser's `synced_commits` behind.
  And a readiness leg whose port published no preview is `hosted_preview_unavailable`
  rather than a silent skip — skipping is right for a launch, where a
  composition may publish no MinIO, and wrong for a restart, where it would
  report success for a frontend nobody probed.

  `all` means every service *this boot started*: a composition that leaves one
  off (for example a worker the composition does not start) is reported as skipped
  rather than aborting the run, while naming that service directly is still a
  refusal. And a restart is not zero-downtime: the frontend's previous build is
  renamed aside so a failed rebuild restores it, but while the build runs the
  served app is inconsistent.

- **`stack up --runtime daytona` brings the whole stack up in one command.**
  `--runtime daytona` used to create a sandbox and stop there, warning
  `hosted_stack_not_booted`. It now stages three host worktrees into the
  sandbox as real git clones, installs the harness package from the staged harness
  worktree instead of its pinned tag, optionally restores a published
  base-environment dump behind the RLS parity gate, boots the certified supervisor in a session
  repobox owns, and does not exit 0 until a three-leg readiness gate has proved
  the stack is serving. Measured live: 120 s cold seed, 80 s warm resume, 142 s
  cold clone, the last restoring 69 organizations and 4 588 work items.

  The three-root grammar is explicit and nothing is discovered for the harness:
  `--frontend-root`, `--harness-root`, `--data seed|clone`, `--snapshot NAME`,
  and the create-time, irreversible `--public`. All of them are Daytona-only,
  and any other runtime refuses them with `hosted_operation_unsupported`
  (exit 2) rather than accepting and ignoring them. Without `--harness-root`
  the sandbox installs the pinned tag, which is a different stack rather than a
  defaulted one.

  The sync runs on every launch and has its own `stack sync` verb. It snapshots
  a dirty worktree without disturbing it — temp index, temp object directory,
  scratch git dir, with six invariants proven byte-identical afterwards — and
  sends a standalone bundle the first time and a thin one after that, resolved
  against `synced_commits`, which records what the sandbox reported rather than
  what the host expected to send. A cold sync sent 25.1 + 22.0 + 1.5 MB; the
  warm resync sent 403 + 363 bytes.

  `--data clone` resolves the published dump, verifies its sha256 against the
  manifest on the host, uploads it, and re-verifies it inside the sandbox; the
  bucket-scoped R2 credential never enters the sandbox. Preview URLs are
  private by default and signed one port at a time — the preview token is
  sandbox-wide and authenticates the web terminal and the toolbox API, so it is
  never emitted and the record has no field for it — with `--public` the only
  way to a bare host, chosen at create time. `stack exec` and `stack logs` run
  over sessions, and a noVNC desktop comes up over `computer_use` after the
  gate is satisfied, with its port probed rather than assumed and never signed
  when nothing is listening. The boot refuses a supervisor that does not carry
  `# repobox-start-contract: 2` with `hosted_start_script_incompatible`, and
  the supervisor's environment reaches it as a mode-0600 file that is sourced
  and deleted in the same command rather than as a command string the toolbox
  stores. (#297)

- **A second hosted runtime, and the `--runtime` grammar that makes room for
  it.** `repobox stack up --runtime <local|modal|daytona>` replaces the
  expedient `--hosted modal` token that ADR 0001 §14 named as temporary.
  `--hosted modal` remains a deprecated alias of byte-identical behaviour and
  emits one `hosted_runtime_alias_deprecated` diagnostic on stderr per
  invocation; `workspace-config-v1` gains an additive `runtime.default`; and
  resolution is argv, then the manifest, then `local`, so a bare `stack up` in
  a checkout that configures nothing never reaches for a cloud. Two argv
  spellings naming different runtimes is `hosted_runtime_conflict` (exit 2),
  never resolved by precedence. The read verbs — `status`, `url`, `logs`,
  `down` — take no `--runtime` at all: they dispatch on the provider their
  launch record names.

  Underneath, the provider-neutral half of `repobox-runtime-modal` moves into a
  new `repobox-runtime-hosted` crate — records, the checkout lock, the TTL reap
  policy, readiness and liveness, the secret allowlist and bundle, the
  two-layer redactor, the sidecar transport, the supervisor contract, the
  log-source table — and the new `repobox-runtime-daytona` is built on it
  behind an object-safe `HostedRuntime` trait. Record discovery walks
  `hosted/<provider>/` for every directory present rather than a fixed list.

  Daytona's own rules ship with it. `stack down` **stops** the sandbox and
  keeps the record, the inversion of Modal's behaviour, because the preview
  hostname is compiled into the frontend bundle; `stack down --delete` routes
  on the provider the record named. Twenty-three sandbox states collapse to six
  phases with no `Paused` arm, because pause is unreachable for container
  sandboxes. A `null` per-sandbox quota maximum means "not reported", never
  "unlimited", and a refusal names the dimension, both numbers, and whether the
  cap was reported or assumed. `PRUNE_FLOOR_DAYS` is 30 days, because
  auto-delete is disabled and prune is the sole deletion authority. The base
  snapshot is built from a pinned, toolchain-only Dockerfile now tracked in the
  repository, every artifact verified against a published sha256. Decision
  record: [ADR 0002](docs/decisions/0002-runtime-daytona.md). (#295)

### Removed

- **The dev-login path is gone from every hosted surface.** Password sign-in
  through the real form is now the only non-SSO path, so the frontend's
  `/api/dev/login` route is being removed and nothing here may depend on it.
  The certified secret allowlist drops `DEV_LOGIN_EMAIL` and
  `DEV_LOGIN_PASSWORD`, going from 24 names to 22; `SUPERVISOR_CONTROL_NAMES`
  drops `DEV_LOGIN_ENABLED` and `DEV_LOGIN_SECRET`, 7 to 5; and
  `SUPERVISOR_GENERATED_NAMES` drops `DEV_LOGIN_SECRET`, 3 to 2. A hosted
  launch therefore injects two fewer names into the sandbox and mints one fewer
  credential. `E2E_TEST_EMAIL`, `E2E_TEST_PASSWORD` and `E2E_TEST_ORG_ID` were
  already on the allowlist and stay: they are what a browser-driven password
  sign-in uses.

  `hosted_supervisor_contract` still carries `dev_login_secret_source`, now
  **deprecated and pinned to the single value `none`**. It reported whether
  `DEV_LOGIN_SECRET` had been derived from the workspace master key or
  randomized per launch; with no such credential there is nothing left to
  distinguish. The key is kept rather than dropped because `schema_version: 1`
  is an additive-only boundary and `docs/agent-contract.md` says field removal
  requires a major version — widening a value set is additive, removing a
  documented key is not. It is emitted on a launch exactly as before and stays
  absent on the `--dry-run` preview. Remove it at the next major version.
  `schema_version` stays 1 and no consumer breaks.

  A hosted launch no longer derives any stable secret. The `generated_stable`
  manifest key and the HKDF derivation behind it remain, and remain used by the
  **local** stack; `DEV_LOGIN_SECRET` was their only hosted consumer, so the
  hosted path now has none. `EnvAssignment.source` consequently never reports
  `generated_stable` on a hosted plan.

- **Item 2 of the live acceptance gate no longer signs in.** Its authed leg minted a
  session through `/api/dev/login`; that route is gone, and the password form
  that replaces it is a Next.js Server Action whose action id changes per build
  and whose payload is encrypted, so no `curl`-driven lane can drive it. The
  sub-checks that proved a sign-in happened — `authed_signin` and
  `authed_session_cookie` — are removed, and `authed_round_trip` is renamed
  `data_round_trip`.

  The substantive half survives. The certified sandbox runs with
  `NEURA_SANDBOX_E2E_AUTH=1`, so the data path answers 200 unauthenticated —
  which is precisely why the cookie, not the 200, used to be the sign-in proof.
  Item 2 still proves the sandbox serves live backend data rather than a
  fixture. The check is renamed rather than left alone because
  calling an unauthenticated read "authed" would put a false claim in the
  evidence. Browser-driven sign-in proof moves to the frontend repository's own
  Playwright suites.

  Removed flags: `--auth-login-path` and `--auth-frontend-port`, both of which
  only described the sign-in request. The in-sandbox assertion marker changes
  from `AUTHED …` to `DATA data=<status> source=<name>`; the unit test pinning
  it against the redactor is renamed to match.

  The leak scanner keeps its `dev_login_url` rule and the redactor keeps
  `DEV_LOGIN` in its name list, deliberately: a scanner that stops recognising
  a retired credential shape stops catching it in an old artifact — a kept log,
  a replayed capture, a stale evidence bundle — and the rule costs one regex.

### Changed

- **Modal behaviour change.** The hosted secret allowlist, the deny list and
  the host-tree ignore list are now one set each, shared by every hosted
  runtime, and a Modal launch's behaviour changes with them. The allowlist
  grows from 23 names to 24: `VERCEL_AI_GATEWAY_API_KEY`, which the consuming
  repo's own launcher already carried and repobox never had, so a
  repobox-hosted sandbox could not run the application's chat feature at all.
  It resolves from the secret source's shared path, which the workspace
  manifest already declares ahead of the api path. The ignore list becomes the **union** of the two that existed:
  repobox's bake list carried every credential pattern and none of the
  generated review-artifact directories, the repo launcher's carried the
  reverse, and each shipped a hole the other had already closed — so
  `.pr-lens` and `.artifacts` now stay on the host as well. `DENY_EXACT` gains
  `DAYTONA_API_KEY`, `DAYTONA_API_URL`, `DAYTONA_TARGET`,
  `DAYTONA_ORGANIZATION_ID` and `DAYTONA_JWT_TOKEN`, before any Daytona driver
  exists: a control-plane credential that can never be injected is better than
  one that is merely unlikely to be.
- The Python halves of those lists (`allowlist.py`, and a new `ignore.py`) move
  to `repobox-runtime-hosted/python`, and `modal_sidecar.py` and `image.py`
  import them with **no inline fallback**. Previously a sidecar that could not
  import `allowlist` silently ran on an inline copy of the list — the exact
  copy that had already lost `VERCEL_AI_GATEWAY_API_KEY`. A sidecar that
  cannot import the shared module now refuses, naming what was missing, rather
  than injecting an environment nobody has audited.

### Fixed

- `stack prune` and `stack list --remote` now answer a checkout with no Xata
  registry the same way. #259 made both surfaces per-provider, but the prune's
  configuration divert was conditioned on this machine already holding a hosted
  record, so on a checkout with no workspace manifest the listing exited 0 and
  named the Xata surface skipped with `config_not_found` while the prune exited
  3 and reaped nothing, found by a downstream v0.3.1 pin-bump run exercising both
  at repobox `9386d157`. A machine holding no hosted record is a complete answer
  to what the reap asks (nothing here is billing) and is the same answer the
  listing gives at exit 0, so the prune now plans and performs the hosted reap,
  reports the Xata surface skipped by name under `config_not_found`, and exits
  0. Two asymmetries remain deliberately: without a Modal credential the
  listing refuses while the prune still reaps, because ADR 0001 §9's backstop
  is never withheld for want of the other surface, and a state tree that could
  not be enumerated still refuses. Every existing guard stands: the
  both-credentials-absent posture still exits 4, an un-enumerable state tree
  still refuses rather than reporting a pass that inspected nothing, and the
  Xata half selects and deletes exactly what it did before. (#276)

- The native supervisor's own reads of durable state no longer refuse a
  workload it still holds. `stack restart` could fail with `stack_state_invalid`
  / "Native workload identity is stale or has been reused" on macOS: the
  supervisor commits the restart, then immediately reads the state back to build
  its response, and the replacement it just adopted is allowed to have exited by
  then. That read asked as though it owned nothing, so on macOS — where a zombie
  is invisible to `pidinfo` and its start identity cannot be compared — it
  rejected the workload it was itself holding. Supervisor-side reads now say so,
  and a zombie the platform cannot identify is accepted only on that claim; every
  CLI read still decides from the pid alone, and a zombie the platform *can*
  identify is still decided on its identity whoever asks. (#260)
- The live acceptance gate script's leak scanner no longer reads a shell parameter
  expansion as an assignment. `secret_assignment` and `denied_name_assignment`
  now exclude a `${NAME…}` expansion only when it carries no value — `${NAME}`,
  `${NAME:-}`, `${NAME:?why}`, `${NAME:+y}`, `${NAME:0:4}`, `${NAME#trim}`,
  `${NAME/a/b}` — while `${NAME=lit}`, `${NAME:=lit}` and `${NAME:-lit}` remain
  findings, quoted or not, because each puts a literal beside a denied name. A
  value that is another variable reference (`${NAME:-"$OTHER"}`, `NAME=$OTHER`)
  exposes no literal and is excluded, while a `$` that introduces no reference
  is a value — `PASSWORD=$2y$10$…`, a bcrypt hash, still fires. No shape of real
  value is excluded: `NAME=:short` and `NAME=-dash` still fire. Run F was
  otherwise 8/8 but reported `LEAKS=1` against the authed lane's own presence
  guard, `if [ -n "${DEV_LOGIN_SECRET:-}" ]; then`. A real `NAME=value` on the
  same line as a denied name still fires, and the fixtures pin both directions.
  (#281)

- The live acceptance gate script sends `x-dev-login-secret` with item 2's
  in-sandbox sign-in. The certified posture exports `DEV_LOGIN_LOOPBACK=false`
  to the frontend, so `loopbackBypassAllowed` is false before it tests anything
  about the request and the secret is the only thing that clears
  `if (!loopbackBypassAllowed(req) && !secretOk(provided))` — run E was 7/8 with
  a 403 on the frontend port, which #278 had already ruled out as an nginx
  problem. The value is read from the sandbox's own environment into a mode-600
  curl config inside the sandbox: never argv, never the `?secret=` query form
  the route would also accept, never the transcript. The evidence carries
  `signin_header=sent|absent` only, and a missing `DEV_LOGIN_SECRET` fails the
  sub-check by name rather than as a missing cookie. The field is
  `signin_header` because the redactor masks any assignment whose name contains
  `SECRET` — `secret_header` would have come back `[redacted]` and the gate
  could never have observed its own result — and a unit test beside that rule
  pins the surviving name. (#279)

- The live acceptance gate script sends item 2's in-sandbox sign-in to the
  frontend's own port rather than through nginx on 8080. The proxy sets
  `X-Forwarded-Proto https` unconditionally and the route's
  `loopbackBypassAllowed` returns false on that header alone, before it looks at
  the host, so the `NEURA_SANDBOX_E2E_AUTH` branch — which sits after that
  check — never ran: run D recorded `login=403 signed_in_jar=none`, body
  `Forbidden`, as the only failing sub-check of eight. The port is resolved the
  way the certified callers resolve theirs (`FE_PORT` if the sandbox exports
  one, else 3517, which the consuming repo's own smoke scripts default to and
  the supervisor hard-codes into `next start -p 3517`), `--auth-frontend-port`
  overrides it, and the evidence names the port that answered. The data round
  trip stays on 8080, which is the surface the gateway serves.
  `--auth-frontend-port` takes precedence over both, and a `FE_PORT` that is not
  a TCP port is ignored rather than sent. (#277)
- The live acceptance gate script signs in the way the consuming repo's certified callers do:
  a GET of `/api/dev/login?persona=default&to=/tickets`, following the redirect
  that sets the cookie, with the jar read and written. The supervisor patches
  that route into a GET that answers a redirect, and from loopback it needs no
  secret — `x-dev-login-secret` appears nowhere in that repo — so the previous
  request (a POST, no query string, no redirect follow, one header the route
  does not read) reported `login=400 signed_in_jar=no` on every run while the
  read that followed passed. The cookie is now asserted by name field in the
  jar rather than by grepping it, accepting `neura-sandbox-session` (the
  certified `NEURA_SANDBOX_E2E_AUTH=1` posture) or `wos-session` and naming
  which was found; a non-2xx/3xx login keeps its response body instead of
  sending it to `/dev/null`. (#270)
- The live acceptance gate script runs its pre-#255 `stack url` fallback with
  `REPOBOX_ENV=<environment>` set for that child. Dropping `--environment` was
  not enough: the resolver's precedence is flag, then `REPOBOX_ENV`, then the
  git branch, and the gate's worktrees sit at a detached HEAD — so the bare call
  looked for `detached-<sha>` and refused `stack_not_running` about an
  environment nobody asked for. A binary older than `REPOBOX_ENV` too reports
  `SKIPPED` naming the pin rather than `FAIL`, since nothing about the stack has
  been shown to be wrong; the two are told apart by whose environment the
  refusal names. (#268)
- The native gated-restart commit no longer treats a replacement that has
  exited but not been reaped as a stolen pid. It required the replacement to
  still be *running*, but a replacement is allowed to exit the moment its gate
  opens, so the commit was racing it and lost often enough on the slow macOS
  runner to fail a release run with `stack_state_invalid` / "Native gated
  replacement identity changed". It now asks whether the pid still names the
  recorded process rather than whether that process is still running, which is
  sound there because the supervisor holds the replacement's handle: an unreaped
  process keeps its pid, so an owner that has not waited on it cannot be looking
  at anyone else. A pid that has actually been released is still refused, and
  the read surfaces (`stack status`, `stack logs`), whose callers own nothing,
  decide on the recorded identity instead: on Linux a zombie keeps its
  `starttime`, so a workload read in the ordinary window between exiting and
  being reaped is served rather than refused, while a recycled pid is still
  rejected on its identity. macOS cannot see a zombie through `pidinfo`, so
  those reads keep failing closed there as before. (#260)

## [0.3.1] - 2026-09-06

The live-acceptance-gate fix train. v0.3.0 shipped a hosted Modal launcher that the
2026-09-06 dogfood runs then exercised end to end for the first time, and this
release is what those runs found: a gate that could not read its own captures
or address a named environment, a launcher that stranded a worktree when a
sandbox died during boot, read surfaces that refused a Modal-only credential
posture, a plan that spent a sandbox before noticing an uncloned member, and a
contract that described hosted Modal as unable to serve when it had been
serving for six days. No schema or CLI envelope changed shape; every addition
is additive at `schema_version` 1. Ships #247, #249, #254, #257, #258, #259,
#263, #264, #265, #266, and #267.

### Added

- `repobox stack url` accepts `--environment NAME` (`-e`), matching `stack
  status`, `stack logs`, and `stack down`: same precedence over `REPOBOX_ENV`
  and the current Git branch, same `stack_not_running` refusal for an
  environment nothing has launched. A hosted environment's `gateway` is the
  same value its `stack status` reports as `runtime.gateway_url`. The `[BINDING]`
  positional still filters, with or without the flag, and the JSON envelope is
  unchanged (schema_version 1). Without the flag an agent could not ask for the
  URLs of the sandbox it had just launched (#255).

### Changed

- **Correction to the 0.3.0 notes below.** That section says hosted Modal is
  control-plane-only and that a hosted sandbox's API "does not reach a ready
  state". It was already wrong when it was written: the consuming repo's certified
  supervisor had begun minting a `NOBYPASSRLS` seed app role on 2026-08-31,
  and on 2026-09-06 two independent cold `stack up --hosted modal` launches
  against that repo reached a host-observed
  `/api-health` 200 in 94 s and 97 s with `runtime.readiness: ready`. The
  0.3.0 entries are left as they were shipped; `docs/agent-contract.md` now
  describes what the code does — `stack up --hosted modal` exits 0 only behind
  the host-side readiness gate, and reaching it depends on the consuming repo's
  supervisor providing an RLS-subject role. (#261)
- `hosted_seed_mode_superuser_role` no longer fires on every hosted plan. It
  fired whenever the plan used in-sandbox Postgres under the supervisor's
  `seed` data mode, which is every hosted plan the launcher accepts — so it
  warned even for the one certified consumer whose supervisor mints the role
  and whose sandbox serves, and consuming docs had to explain it away as a
  false warning. It now fires only on positive evidence that the checkout's
  `scripts/modal_neura_start.sh` asks for a role that can bypass RLS.
  Enforcement was never this warning; it is the application's own fail-closed
  guard, in the consuming repo. (#261)
- `hosted_supervisor_contract` reports an additive `seed_role`: `minted` when
  the checkout's supervisor script provisions an RLS-subject role (it names
  `NOBYPASSRLS`, or stamps the `seed_role_verified` phase), `superuser` when it
  asks for a bypass-capable one, and `unknown` when the checkout does not say.
  `unknown` is a report, not a verdict. The event's other keys are unchanged.
  (#261)

### Fixed

- `stack up` refuses with `workspace_member_missing` (exit 2) when the manifest
  declares a member whose `path` is not a directory, naming the member, the
  absolute path it resolved to, and the repository to clone there. The check
  runs before the environment is resolved, so it fires on `--dry-run` as well
  as on a real launch, on the hosted path before any sandbox is created, and on
  the local path before any Docker work. Previously `--hosted modal --dry-run`
  exited 0 with no warning while the real launch died at
  `hosted_sidecar_failed` (`FileNotFoundError: local dir ... does not exist`)
  after the sandbox had been created and billed, so the dry run could not serve
  as the preflight the adoption doc points agents at. A `..` member path such
  as `../web` is a sibling checkout and stays supported; only a
  path that does not exist is refused. (#262)
- The live acceptance gate script records `command_to_ready_seconds` as `n/a`, with
  the failure's `error.code` beside it in the console `DETAIL=` field, in
  metrics.tsv's third column and in item 1's verdict line, whenever the launch
  observed no `200` — it failed, or it exited `0` with no `hosted_ready`
  `http_class=200`. It previously wrote the launch's time to exit, so a run that
  died with `hosted_sandbox_exited` after 76 s recorded `76`, which reads as a
  pass to anything checking `value <= budget` off metrics.tsv alone. The budget
  sub-check is `SKIPPED` rather than `PASS` in the same case. (#251)
- The live acceptance gate script drains a failed launch's registered teardown for
  the primary at the end of that phase, before `--launch-if-needed`, item 6's
  disposal subject or its reap subject touch the same worktree, and drops the
  registration so the run-scoped drain does not `stack down` a released stack.
  The teardown stays unconditional and by `(worktree, environment)` identity;
  only its timing moves. A `SKIPPED` caused by a checkout an earlier subject of
  the same run still holds now names that environment and the error code its
  teardown was refused with, instead of reading as a contract refusal — taking
  the owning environment from the refusal itself, which the binary writes into
  the `hosted_checkout_lock_held` message, so a lock held by somebody else is
  never blamed on one of ours, and forgetting a remembered hold once that
  `(worktree, environment)` tears down. `stack down` remains the only disposal
  path the gate uses; when it refuses, the gate says so in a `NOTE` and
  continues. (#253)
- `--hosted modal`: a sandbox that exits during the readiness gate no longer
  strands the worktree. `hosted_sandbox_exited` now releases the checkout lock
  before it returns and reports it as a `hosted_checkout_lock`
  `{held, release}` pair, so a replacement `stack up` is accepted instead of
  being refused with `hosted_checkout_lock_held` — whose own suggested recovery
  was a teardown that had nothing left to reach. The release is keyed on the
  lock identity the launch's own record published, so a lock a replacement
  launch already holds is reported `superseded`, left alone, and named in a
  message that says not to force a teardown that would terminate it. The launch
  record is still kept, so `stack status`, `stack logs` and `stack down` all
  resolve to the exited sandbox, and the error now names the sandbox id. A
  readiness *timeout* still keeps the lock: that launch may own a live, billed
  sandbox. (#250)
- `stack logs` can read a hosted sandbox that has already exited. Its log files
  died with its filesystem and nothing can `exec` a `tail` in it, so the
  `supervisor` source is served from the sandbox's own stdout and stderr —
  through the same redactor as a live read, instead of only being recoverable
  by going around repobox to the Modal SDK. Per-service sources on an exited
  sandbox are refused rather than answered with the entrypoint's output. (#250)

- `stack list --remote` and `stack prune` are gated per provider. With Modal
  credentials present by name and no Xata key, the listing reports the hosted
  Modal sandboxes recorded on this machine and `stack prune` performs the
  hosted TTL reap; each names the absent surface — and the variables that
  would have reached it — in the additive `providers` / `skipped_providers`
  keys, and exits 0. The reverse posture runs the Xata half alone. Only a
  posture carrying **neither** credential refuses, with `xata_api_key_missing`
  and exit 4 as before. Previously either command refused outright on a
  Modal-only posture and reported nothing at all, which made the
  live acceptance gate's teardown proof unexecutable under the posture the same
  runbook prescribes ([#252]). The same rule reaches `stack list --remote`'s
  configuration gate: a checkout that configures no Xata registry now lists
  the hosted surface too, with the refusal it would have raised reported
  under `xata_unavailable`.

  A per-provider skip never widens what the other provider reaps: `stack
  prune`'s Xata half selects from the same `--older-than` over the same
  targets under every posture, and every blast-radius guard on it is
  unchanged. A skipped half is reported `null` with `xata_unavailable`, never
  as a zero.

[#252]: https://github.com/abhirupghosh/repobox/issues/252

- The live acceptance gate script parses a capture as a stream of JSON values
  rather than line by line. `stack up` streams JSONL, but the one-shot reads
  (`stack status`, `stack list`, `stack url`) pretty-print a single envelope
  across many lines, from which a line-by-line reader extracted nothing at all
  — so every field downstream read `absent`. That manufactured item 2's
  `status_health_state`, all three of item 5's assertions and item 4's
  `no_crosstalk` in the 2026-09-06 run B, whose captures in fact say `healthy`,
  `exited`, `unhealthy` and `not_checked`. Item 4 now reports an unreadable
  sandbox id as a failure of the extraction rather than comparing two empty
  strings as agreement.
- The live acceptance gate script reads item 2's gateway from `stack url
  --environment`, the flag #255 added, and GETs the `urls.health` it returns.
  Run B recorded "stack url returned no gateway" for a live gateway because the
  flag did not exist yet *and* the envelope was pretty-printed JSON parsed line
  by line; both are fixed. A binary predating #255 still rejects the flag, so
  the probe falls back to the bare call and names which call it made.
  `stack status`'s `runtime.gateway_url` is kept as a separate
  `url_matches_status` sub-check, since #255 contracts the two to agree; a
  status envelope that omits the field while `stack url` names a gateway fails
  rather than being skipped past. (Refs #255)
- The live acceptance gate script passes item 2's `logs_follow` on exit 124 when the
  stream closed with `hosted_log_eof reason: interrupted` and no stream errors —
  GNU `timeout` answers 124 whenever it had to signal, and `--follow` has no call
  deadline by contract. `hosted_log_eof` is required however the stream ended and
  `stream_errors` must be 0 at either exit; a 124 without the event fails as an
  ignored SIGINT and an exit 0 without it fails as a stream that never closed.
  Surviving lines are counted inside the event payload, because the whole tail
  arrives as one `hosted_log` event, and blank lines do not count, because an
  empty payload splits into exactly one of them (Refs #256).
- The live acceptance gate script reports the in-sandbox authed lane's cookie result
  as `signed_in_jar=yes|no`. The previous `cookie=yes` was masked to
  `cookie=[redacted]` by repobox's redactor, so the check could never observe
  its own success; `name_is_secret_ish` drops any name *containing* `COOKIE` or
  `SESSION`, so the obvious rename would have been masked too. A unit test in
  `repobox-runtime-modal` pins the marker against the production redactor, since
  the gate's own fixtures exercise only its mirror of those rules.

## [0.3.0] - 2026-08-31

### Added

- Optional `stamp_runner: { member, package }` on `repobox.workspace.yml`.
  Identity stamps no longer discover the uv package by scraping
  `apps/api/pyproject.toml`. Omitted `stamp_runner` still stamps the implicit
  `neura-api` package after a fail-closed `uv.lock` editable-package proof.
  Adding the key to an existing workspace is not required (old binaries
  `deny_unknown_fields`).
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
- `--hosted modal` injects the **workspace manifest's declared** secret paths
  into the sandbox through a mode-0600 `REPOBOX_MODAL_SECRET_FILE`:
  `secrets.paths.backend` descriptors in declaration order with their
  `required_keys` enforced fail-closed and `allow_overrides` honoured, then
  `secrets.paths.frontend`, all at `data.base_environment`. A declared shared
  path (and therefore a value such as `SESSION_COOKIE_PASSWORD` that the
  certified `start.sh` dereferences) is included. A name declared in
  `secrets.bundle_divergence` resolves to the frontend copy for the whole
  sandbox (one environment cannot split it) and is reported as the
  `hosted_bundle_divergence_collapsed` plan warning; an *undeclared*
  disagreement fails closed. The 23-name injection allowlist is a safety
  intersection on top, so control-plane credentials
  (`MODAL_TOKEN_ID`/`MODAL_TOKEN_SECRET`, Infisical universal auth, `RAILWAY_*`,
  `XATA_ORG_API_KEY`) are never injected. A non-Infisical `secrets.source`
  fails closed with `hosted_secret_source_unsupported`. Literal frontend
  `.npmrc` `_authToken`/`_auth`/`_password` values are refused — before any
  secret path is read. JSONL `hosted_secret_plan` lists names and counts,
  never values.
- Bare `repobox stack list` reports this workspace and environment's local
  running inventory (`workspace`, `environment`, `running`) as a one-shot
  SuccessEnvelope. A cold workspace succeeds with `running: false`.
  `stack list --remote` is unchanged.
- `--hosted modal` proves readiness from the host before it reports success.
  After the tunnels exist, `stack up` polls `{gateway}/api-health` — and
  `{minio}/minio/health/ready` when a MinIO tunnel exists — classifying a
  transport failure as `000` and otherwise reporting the observed status code.
  `000` and `502` are not ready; only `200` is. Every not-ready attempt emits
  JSONL `hosted_not_ready` `{path, http_class, attempt}` and success emits
  `hosted_ready`. The budget defaults to the ADR's 45-minute cold boot and can
  be shortened with `REPOBOX_HOSTED_READY_TIMEOUT_SECONDS` /
  `REPOBOX_HOSTED_READY_INTERVAL_MILLIS` (no new CLI flag). The probe is always
  host-side: a sandbox cannot reliably reach its own public tunnel. `--detach`
  does not opt out — a Modal sandbox is already detached, so the flag is a
  no-op there; `REPOBOX_HOSTED_SKIP_READY=1` is the one opt-out, and it reports
  `not_checked`.
- `runtime` on `stack_plan`, `stack_status`, and `stack list` carries a new
  schema'd `readiness` field: `not_checked`, `unknown`, `not_ready`, or `ready`.
  A launch that skipped the gate reports `not_checked`; nothing ever implies a
  readiness that was not observed.
- `REPOBOX_HOSTED_STATUS_PROBE=0` skips hosted `stack status`'s single
  host-side probe (a blocking call that costs one 10s request timeout against
  an unreachable gateway) and reports `readiness: not_checked`.
- `repobox stack logs` reads a hosted Modal sandbox's log surface (ADR 0001
  PR5), replacing the `hosted_operation_unsupported` refusal. A new sidecar
  `logs` verb runs `tail` on `/tmp/neura-logs/<source>.log` inside the
  sandbox — the certified supervisor's own `LOG_DIR` — rather than reading the
  entrypoint stdout, which is only the supervisor's stream, has no bounded tail
  and no exit code. The optional argument names a source (`supervisor` by
  default, plus every other file the certified `start.sh` writes under
  `LOG_DIR`: `api`, `frontend`, `frontend-build`, `nginx`, `nginx-access`,
  `minio`, `postgres`, `temporal`, `temporal-worker`, `alembic`, `seed`, and
  the one-shot database diagnostics `branch-baseline`, `pg-restore`,
  `rls-gate-post`, `tenant-probe-baseline`, `tenant-probe-post`), and
  manifest binding names map onto it (`web` -> `frontend`, `blob` -> `minio`,
  `worker` -> `temporal-worker`, `workflows` -> `temporal`, `gateway` ->
  `nginx`). Anything else fails `hosted_log_source_unknown` (exit 2) with the
  full list. **Every line goes through the same two-layer redactor as the
  sidecar's stderr tail** — whole-line drop for a line that assigns a
  credential-bearing name a value, mentions a denied name, or carries a
  database/credential URL, and shape masking on every surviving line for
  provider token prefixes, JWTs, `NAME=value`, presigned-URL signatures,
  the value after a credential header, and bare 32+ character alphanumeric
  values (the shape of every credential the launcher generates). It is a
  *shape* redactor, not a literal-value one, and the agent contract states
  that limit next to the guarantee. Lines are capped at 8000 characters — the
  same bound a hosted `stack exec` output line gets, because one function
  bounds both — and their whitespace is preserved. JSONL: `hosted_log_source`
  `{binding, source, path, tail, follow, sandbox_id}` once, `hosted_log`
  `{binding, source, stream, line}` per line, and `hosted_log_eof`
  `{binding, source, lines, stream_errors, exit_code, reason}` to close.
  `exit_code` is the
  in-sandbox reader's and stays `null` when none was observed; a non-zero one
  fails `hosted_log_unavailable` (exit 1) instead of returning an empty
  success. `--follow` has no call deadline and ends on an interrupt, which
  closes the sidecar's stdin and cancels the **remote** read rather than
  killing the sidecar's process group (ADR 0001 §11); it exits 0 with
  `reason: interrupted`.
- The hosted readiness gate now checks **liveness** as well as readiness. A new
  sidecar `poll` verb (`Sandbox.poll()`) is interleaved into the gate's poll
  loop: the first not-ready attempt always polls and later attempts poll no
  more often than `REPOBOX_HOSTED_LIVENESS_INTERVAL_MILLIS` (default 30000).
  A sandbox the control plane reports as finished ends the gate immediately
  with `hosted_sandbox_exited` (exit 1) naming its exit code, instead of
  probing a dead gateway for the rest of the 45-minute budget. Every poll emits
  JSONL `hosted_liveness` `{sandbox_id, state, exit_code}`, where `state` is
  `running`, `exited`, `unknown` (the poll itself failed — never read as a
  verdict either way), or `not_checked`. Hosted `stack status --json` carries
  the same object as an additive `liveness` key, polled only when its HTTP
  probe did not prove the gateway is serving, and reports
  `health_state: unhealthy` for an exited sandbox rather than `starting`. The
  status poll runs under a 15s ceiling of its own rather than the 300s
  control-plane deadline, so a hosted `stack status` stays a bounded read.
- `stack status`, `stack url`, and bare `stack list` are hosted-record-aware.
  `status` reports the sandbox with a `health_state` derived from one live
  host-side probe, `pid: null`, and `detail: in-sandbox process`; `url` adds
  `gateway`, `tunnels`, `runtime`, and `urls.{web,api,health,minio}`; bare
  `list` reports `running: true` with the hosted `runtime` and never probes.

- `--hosted modal` injects the certified supervisor's non-Infisical boot
  contract: `NEURA_MODAL_DB`, `NEURA_SANDBOX_DATA_MODE` and
  `NEURA_SANDBOX_STACK` pinned from the resolved binding modes, plus
  `DEV_LOGIN_ENABLED`, `DEV_LOGIN_SECRET`, and per-launch `MINIO_ROOT_USER` /
  `MINIO_ROOT_PASSWORD` from the OS CSPRNG. Those seven names are
  launcher-owned: a copy arriving from Infisical is discarded before they are
  applied, so the vault cannot steer the sandbox's composition or hand it a
  MinIO root password. Two honest notes on what this buys. For `--local
  postgres` the three axes equal the supervisor's own defaults today — pinning
  them means the sandbox follows the plan, not a default that can move.
  Generating the MinIO credentials is the material change: it replaces the
  supervisor's `minioadmin`/`minioadmin` fallback on a publicly tunnelled port.
  `DEV_LOGIN_SECRET` is derived with HKDF over the workspace master key when
  the manifest declares it under `secrets.generated_stable` (the same
  derivation the local stack uses), so it never touches a record or an event
  and a later command can still recompute it; without a reachable master key
  it falls back to a per-launch random value. New JSONL
  `hosted_supervisor_contract` reports `{db_mode, data_mode, stack,
  control_names, dev_login_secret_source}`; no generated value is emitted.
- `hosted_secret_plan` now also reports `injected_names`, `injected_count`,
  `control_names`, `sources`, and `bundle_divergence_frontend_names` — the
  complete environment NAME list the sandbox receives, still names only.
- Hosted plan warnings name boot compositions the launcher cannot repair:
  `hosted_seed_mode_superuser_role` (in-sandbox Postgres under the certified
  supervisor's `seed` data mode leaves the app on the `postgres` superuser, and
  the API refuses to start under a role that can bypass RLS),
  `hosted_xata_database_url_missing` (`--branch postgres` selects
  `NEURA_MODAL_DB=xata` while host-side Xata provisioning is unwired), and
  `hosted_bundle_divergence_collapsed`. They ride the `--dry-run` preview plan
  as well as the launch plan, so an agent that previews first reads them before
  a sandbox is billed.
- **Hosted Modal is control-plane-only in this release.** `--hosted modal`
  creates, images, tunnels, records and tears down a sandbox and injects the
  full environment above, but the sandbox's API does not reach a ready state:
  the certified supervisor's `seed` data mode leaves it on the in-sandbox
  `postgres` superuser, which the app refuses. Fixing that is a supervisor-side
  change (mint a `NOBYPASSRLS` app role for `seed`, or run the app at a local
  database tier); repobox has no lever and says so on every plan.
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
- A hosted sandbox and a local stack are mutually exclusive for one workspace
  and environment, enforced when either is created. A local `stack up` over a
  recorded sandbox fails `hosted_stack_active` (exit 2); `stack up --hosted
  modal` over a live local stack fails `local_stack_active` (exit 2). Both name
  the `stack down` that clears the other side. Neither fires on `--dry-run`,
  which creates nothing, and a reservation stranded by a failed `create` does
  not block a local launch — it proves no sandbox, the same test the read
  surfaces use. A state that predates the rule can still hold both, so hosted
  `stack status --json` gained an additive `conflict`
  `{code, surfaces, message, suggestion}` that names the local stack instead of
  silently reporting only the sandbox.
- `repobox stack exec` runs **in the hosted Modal sandbox** (ADR 0001 PR7).
  A new sidecar `exec` verb calls `Sandbox.exec(*argv)` and `proc.wait()`; the
  argv is passed as a vector and never joined into a shell string. Remote stdout
  and stderr stream as `log` events `{service: "sandbox", stream, line}` while
  the command runs, each line redacted first by the same two-layer redactor the
  sidecar's stderr tail uses — a line naming an allowlisted secret,
  `DATABASE_URL`, a database/Xata URL, or URL userinfo is dropped whole, and
  credential-shaped values are masked on the rest, with the line's own
  whitespace preserved. Completion emits `hosted_exec` `{argv_head, returncode}`
  (`argv[0]` only, no environment) and the remote exit status becomes this
  process's exit status, matching the local `stack exec` contract; a signal
  death arrives as `128+signal`, and a response without a usable `returncode`
  fails `hosted_sidecar_failed` rather than reporting success. The remote
  command carries its own deadline (1 hour default,
  `REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS`, falling back to
  `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`), which bounds how long it can keep
  billing after a killed or interrupted sidecar; stdin is not forwarded, and
  Ctrl-C or SIGTERM fails the command with `operation_interrupted` (exit 1)
  rather than waiting it out. `exec --dry-run` now previews — `{command, environment, runtime,
  argv_head, workdir, executed: false}` — instead of refusing, and contacts no
  sidecar, no Modal, and no secret store. The host composes **no** secret bundle
  for this path: the sandbox already holds the environment its launch injected.
  This replaces the Wave-1 refusal, which fixed the audit's finding — `exec`
  silently running on the host against shared preprod with the full preprod
  bundle — by failing closed.

  Failure envelopes on this path are verb-aware: `exec` shares
  `hosted_sidecar_timeout`, `hosted_sidecar_failed`, and
  `hosted_sdk_unavailable` with `stack up`, whose suggestions tell an agent to
  clear the record a failed launch left behind and retry the launch. A failed
  `exec` leaves nothing behind, so those suggestions would have destroyed a live
  sandbox and then looped into `hosted_stack_active`. The exec envelopes say the
  sandbox is still running, name `repobox stack exec`, and say not to run
  `repobox stack down`.

  Redaction of streamed output is the **same** redactor, with the same bound,
  that hosted `stack logs` uses — there is one shape redactor in this crate, not
  one per surface — and it gained the shapes a hosted sandbox actually holds:
  `sk_` (WorkOS, Stripe), `npm_`, `rk_`, `glpat-`, and AWS `AKIA`/`ASIA`
  prefixes, and `"name": "value"` as well as `NAME=value`, so a command printing
  JSON does not leak. A credential-bearing header or JSON key
  (`Authorization:`, `Cookie:`, `X-Api-Key:`, `X-Auth-Token:`, `"password":`)
  masks the value after it as `[redacted: credential]` and keeps the line, so a
  `curl -v` transcript still shows the request that failed. The name list is
  matched exactly, after folding `-` and `_` away, so `test_authorization:
  PASSED` keeps its result. Classification runs on the whole line before the
  8000-character display bound truncates it. It remains best-effort by shape,
  which the agent contract now states outright: a bare value with no
  recognizable shape survives it, so do not `exec` a command whose job is to
  print a secret value.

  Output is bounded at both ends, and in the middle. The host caps the bytes it
  buffers for one line, so `stack exec -- cat dist/bundle.js` on a minified
  artifact costs the cap rather than the line, and a line past the cap is
  reported as dropped instead of being silently discarded or mistaken for the
  sidecar's structured response. The sidecar caps the characters it emits, so
  the sandbox does not materialize it either. Between the sidecar's two reader
  threads and its emitter sits a **bounded, blocking** queue: a command that
  prints faster than the host reads is slowed rather than truncated, because
  `output_truncated` exists so a caller never reads a clean exit over output
  that went missing, and a drop policy would have had to either raise that flag
  on every chatty command or quietly stop meaning it.

  An interrupted `exec` says what is actually known. The shared
  `operation_interrupted` message ends "cleanup completed"; on this path nothing
  was cleaned up and nothing could be, because the command is still running
  inside a sandbox this process stopped waiting on. The envelope now reports the
  exit status as unknown and says the remote command keeps running until it
  finishes or its own deadline expires, so its message and its suggestion give
  one account rather than two.

  The sidecar no longer guesses: an unreadable remote wait status omits
  `returncode` (which is what makes the launcher's fail-closed guard reachable)
  instead of fabricating exit 1, a remote output stream that dies mid-command
  sets `output_truncated` and fails closed instead of reporting an empty
  success, and `workdir` support is probed rather than discovered by catching
  `TypeError` — an SDK without it gets an `sh -c 'cd … && exec "$@"'` wrapper
  that still passes argv as a vector, and the verb echoes the directory it used
  so a command that ran anywhere else is a failure rather than a silent
  relocation under a receipt that still claims `/workspace/platform`.
- `repobox stack prune` now reaps expired hosted Modal sandboxes recorded on
  this machine, alongside the Xata sandbox branches it already pruned (ADR 0001
  §9). It terminates each expired launch through the sidecar, deletes its
  record, releases the checkout lock that record named, and sweeps the secret
  bundles the deletions orphaned. Selection is by the record's own expiry —
  `expires_at`, or `launched_at + ttl_seconds` when that cannot be read, the
  timeout its sandbox was created with — so prune never ends a launch inside a
  TTL it can read; `--older-than` is the floor only for records naming no
  readable expiry at all. `--older-than DURATION` is still required by
  `stack prune` as a whole, so `--older-than 0h` is how you ask for "each hosted
  record's own TTL and nothing more". `hosted_reaped` is streamed as each record
  finishes and before the next is touched, and the loop honours cancellation
  between records, so an interrupted prune still names every sandbox it
  terminated. A record is cleared only on evidence of *absence*: for a proven
  id, a terminate the sidecar confirmed; for a name-only reservation, a recovery
  ladder that ran against a readable inventory and found the name in neither
  `Sandbox.list()` nor the name index (new code `hosted_sandbox_absent`).
  **Every other failure keeps the record and its lock** — an unreadable listing,
  a lookup or terminate that errored, `hosted_sdk_unavailable`,
  `hosted_sidecar_timeout`, a missing or unrunnable sidecar. None of them
  observed absence; they failed to look, and treating "could not determine" as
  "not there" would delete the only handle to a sandbox that may still be
  running and billing — the orphan this reap is the backstop against. The
  failure is reported per record, and the next pass retries it.
  `--dry-run` lists and writes nothing. New JSONL events
  `hosted_reap_planned` `{sandbox_id, reason, owned_xata, launch_id,
  sandbox_name, environment, expires_at, proven}` and `hosted_reaped`
  `{sandbox_id, already_gone, launch_id, record_deleted, lock_release,
  unproven}`; the prune receipt gains `data.hosted`. Existing `prune_*` events
  and Xata counts are unchanged. The registry is per-machine and the docs say
  so: a clean prune here claims nothing about another host's sandboxes.
- Hosted launch records carry `checkout_lock: {fingerprint, nonce}`, written
  with the pre-create reservation. It is what lets the machine-wide reap release
  the *exact* lock a launch published, through the same identity-checked removal
  path `stack down` uses — two checkouts on one machine share an environment, so
  matching a lock by environment would free a live launch's checkout. Additive
  and optional: a record written before this field simply has no lock reaped.
  The sidecar's `terminate` response gained `already_gone`, so a reap can report
  proving an id with nothing behind it instead of claiming a kill.

### Changed

- `repobox stack prune` no longer refuses outright in a workspace with no
  `state.postgres.branch` **when this machine holds hosted Modal records**: the
  hosted reap is machine-wide, and refusing there left a billed sandbox with no
  reaper anywhere. Such a run reports the Xata half as `null` with
  `data.xata_unavailable` naming the refusal. Only refusals that mean *no Xata
  registry is configured here* divert (`config_not_found`,
  `workspace_branch_xata_invalid`, `provider_operation_unsupported`) — a
  malformed workspace manifest or an unparseable project config still fails with
  its own code and exit status. Unchanged otherwise — a machine with no hosted
  records still gets the refusal as the command's error, and `stack list
  --remote` still refuses. The prune confirmation prompt now names both halves.
- A `stack prune` whose Xata credential will not load still fails as itself,
  but now runs the machine-wide hosted reap first and raises the refusal after
  it. Refusing at the credential gate left an hourly-billed sandbox with no
  reaper anywhere and made `--dry-run` unable even to list one.
- `scripts/golden-dogfood.sh` and `docs/golden-dogfood.md`: the committed,
  repeatable acceptance gate for "cold checkout to a booted, reachable,
  observable, disposable stack with one command — and every claim the tooling
  makes along the way is true". Eight items, each runnable alone via `--phase`,
  each emitting one grep-able `ITEM=<n> VERDICT=PASS|FAIL|SKIPPED EVIDENCE=…`
  line over sub-checks that aggregate FAIL > SKIPPED > PASS, so a
  partially-skipped item never reads as a proven one. Three metrics per run:
  `command_to_ready_seconds` against a configurable warm budget (300s default),
  `intervention_count` (counted mechanically from `confirmation_required` /
  `auth_pending`, with every child's stdin on `/dev/null`), and
  `credential_shaped_strings` from a leak scan over the run's own captured
  output — a non-zero count of either fails the run. The scan reuses the shapes
  the unified redactor documents and reports `RULE FILE:LINE` only, never the
  match. A redaction marker erases the substring it replaced and the rule is
  re-applied to the rest of the line, so a partially-redacted line still reports
  what survived; header rules require a credential-shaped value rather than any
  non-space character, so log prose about a `Cookie:` header is not a finding;
  and integrity digests and content-hashed asset names join hex digests in
  `entropy_collateral`, because a Next.js sandbox emits both by the hundred on a
  healthy run. Every divergence from the redactor — the two deliberate ones and
  the five known gaps — is enumerated in the runbook. Increments not yet in the
  binary are feature-detected and reported `SKIPPED` with the probe that proved
  them absent — in-sandbox `exec` (ADR 0001 PR7) behaviourally at each of its
  three consumers, the TTL reap (§9, PR6) from `stack prune --help` — because a
  skip is never a pass, and reporting a capability absent on the strength of a
  probe that never ran is the failure class this gate exists to catch. Exit 0
  therefore means "nothing measured was false", not "everything was proven":
  `--require-pass` makes any `SKIPPED` item exit 1, and the run says so in a
  `NOTE` when it does not. `--dry-run` validates arguments, preflights and
  per-item preconditions and executes no phase; `--self-test` runs the whole
  thing offline against fixtures it builds and destroys, exits 3 rather than 0
  when a leg is skipped, and assembles every credential-shaped fixture value at
  run time so no scanner-shaped literal enters the tree or its history. Item 6's
  reap proof ages a launch record rather than asking for a tiny TTL, because
  `TTL_SECONDS` is a compile-time six hours with no flag; it defaults to
  `--older-than 8760h`, since the hosted half honours each record's own expiry
  while the Xata half reads the same flag as a real age threshold over branches
  this run never created; and it still refuses `stack prune --yes` while the dry
  run selects any Xata branch, so an acceptance gate cannot delete branches it
  did not create.
- `.github/workflows/golden-dogfood.yml` runs the gate's offline half —
  `shellcheck`, `bash -n`, `--self-test` — on dispatch, and on a weekly cron
  that is gated off behind the `REPOBOX_GOLDEN_DOGFOOD_ENABLED` repository
  variable. The live items stay manual: they need the Modal credential posture,
  three platform worktrees on one machine, and five billed sandboxes per run.

### Fixed


- The 0600 plaintext hosted secret bundle is written as late as possible and
  removed on every exit. The `.npmrc` tree scan and the checkout lock run
  before the write (the scan is walked exactly once, and a preflight token the
  launch consumes keeps it ahead of every secret-store read), an RAII guard
  unlinks the file on every failure path, and it is removed as soon as the
  sidecar invocation returns. `stack up` **and** `stack down` back that up with
  an orphan sweep of the hosted cache directory, so a bundle stranded by a
  `SIGKILL` is reaped rather than left behind. The sweep classifies by
  **ownership, not age**: the bundle is named `secrets-<launch id>.json` after
  the launch whose hosted record is already on disk, and it is deleted only
  when no record anywhere on the machine claims that launch id — a concurrent
  checkout's live bundle survives however long its bake or `uv` resolve takes,
  and an unreadable record tree sweeps nothing rather than guessing. A
  five-minute age threshold is the secondary guard, covering only debris no
  record can speak for. The directory is now created 0700.
- `stack up --hosted modal` can no longer exit 0 for a sandbox that never
  served. Tunnel allocation is not readiness: a launch whose gateway never
  answers `200` within the budget now fails with `hosted_not_ready_timeout`
  (exit 1) and deliberately leaves the sandbox and its 0600 record in place so
  `repobox stack down` can still terminate it.
- The readiness gate no longer waits on a sandbox that has already died, and
  its timeout no longer claims otherwise. The gate that replaced the exit-0 bug
  still probed the audit's dead sandbox's gateway for four minutes and then
  failed with a message ending "the sandbox is still running and still
  recorded" — an assertion nothing had checked, and one the live run disproved:
  the entrypoint had exited 80 seconds in. The gate now interleaves control-
  plane liveness polls and fails fast with `hosted_sandbox_exited`, and
  `hosted_not_ready_timeout` reports the liveness it actually observed,
  including "the sandbox's liveness was not checked".
- `HostedRuntimeInfo` is populated from the launch record instead of four
  hard-coded `null`s, so plan, status, list, and result envelopes carry the
  real `sandbox_id`, `sandbox_name`, and https `gateway_url`/`minio_url`.
- Hosted binding URLs advertise the sandbox gateway (`web` -> `{gateway}/`,
  `api` -> `{gateway}/api-backend/`, object store -> the `:9000` tunnel)
  instead of `http://127.0.0.1:...` or live preprod hosts that the hosted path
  never runs against.
- `stack status`, `stack url`, and bare `stack list` no longer deny a live
  hosted sandbox exists. They previously read only the durable local stack
  state, which a hosted launch never writes, and answered `stack_not_running`
  with a suggestion that led straight back into `hosted_checkout_lock_held`.
- `stack restart` and `stack exec` answer `hosted_restart_unsupported` /
  `hosted_exec_unsupported` (exit 2) while a hosted sandbox is recorded,
  instead of claiming the stack is not running. `stack exec` previously ran the
  command on the *host*, against the workspace's shared preprod environment,
  while the stack the agent meant lived in the sandbox. `stack logs` briefly
  answered `hosted_operation_unsupported` here too. All three have since moved
  on: `logs` and `exec` are implemented and `hosted_exec_unsupported` is gone
  from the catalog (see **Added** and **Removed**).
- An interrupted hosted `stack logs --follow` exits instead of hanging until
  `SIGKILL`. `stack logs` is not on `main.rs`'s graceful-interruption list, and
  something in the process already catches `SIGINT`, so nothing turned a
  Ctrl-C into an exit; the follow now listens for the interrupt itself and
  ends by closing the sidecar's stdin.
- Hosted `stack status` names the database the launch actually baked. The
  launch record now carries `db_mode`, so a workspace whose manifest defaults
  Postgres to shared preprod (which `--hosted modal` refuses outright) is
  reported as in-sandbox `local` (or `branch` for a host Xata fork) rather than
  pointing an agent at preprod. A record with no `db_mode` — every record
  written before 0.2.1 — resolves the same way: a hosted record can never mean
  shared Postgres, so absent evidence never leaves the manifest default in
  place.
- The hosted read surfaces branch on a sandbox that was really created, not on
  a record file. A reservation stranded by a failed `create` no longer reports
  `running: true`, no longer answers `hosted_operation_unsupported`, and no
  longer shadows a live local stack in the same workspace and environment.
  `stack down` still deletes those records.
- `hosted_not_ready_timeout` reports the whole gate's elapsed wait and budget.
  A MinIO leg that inherited the remainder of a 45-minute gate used to describe
  it as a handful of seconds.
- A hosted launch stamps `ready_at` as soon as the gateway leg serves `200`,
  not only after both legs pass, so a stack whose MinIO leg then times out is
  later reported as `unhealthy` rather than still `starting`.

- A failed hosted Modal create no longer strands the checkout lock. The lock is
  an RAII guard released on every failure path, satisfying ADR 0001 §8
  ("Release the checkout lock on down or failed create"); only a launch that
  produced a sandbox retains it. `stack down` now also clears a checkout lock
  that has no launch record, which is the state a crash between lock acquire
  and record write used to leave permanently unrecoverable.
- `repobox stack restart` fails closed with `hosted_restart_unsupported`
  (exit 2) while a hosted Modal record exists for the workspace and
  environment. It previously fell through to the host and acted on the
  workspace's own processes — a different universe from the sandbox the caller
  addressed. `repobox stack exec` was refused on the same terms in Wave 1 and
  is now implemented against the sandbox instead (see **Added**).
- `repobox stack up --hosted modal` refuses Postgres in `branch` mode at plan
  time with `hosted_branch_unsupported` (exit 2), with and without `--dry-run`.
  It was accepted and produced a sandbox with no database at all: `db_mode=xata`
  makes the bake skip PostgreSQL, nothing provisions a Xata branch, and nothing
  injects `DATABASE_URL`. `hosted_shared_postgres_refused` no longer suggests
  `--branch postgres` as the alternative. ADR 0001 records this as amendment A4
  and marks its four "`--branch postgres` means host Xata" statements superseded
  until §9 Xata provisioning lands. This replaces the `hosted_xata_database_url_missing`
  plan *warning*, which let an agent launch and pay for a provably
  database-less sandbox; that warning is removed rather than left unreachable,
  and returns together with the refusal's removal when §9 lands.
- `hosted_operation_unsupported` is no longer raised by any stack verb, and
  its suggestion and documented row say so instead of naming one. `logs` is
  implemented (PR5), `exec` runs in the sandbox (PR7), and `restart` carries
  `hosted_restart_unsupported`, whose suggestion names the concrete recovery.
  The code itself stays in the catalog: removing a stable code is a contract
  break, and it remains the shape a future unshipped hosted verb refuses in.
- Modal sidecar failures are diagnosable. A bounded, secret-redacted tail of the
  sidecar's stderr is attached to the error message (lines naming an allowlisted
  secret, `DATABASE_URL`, a database/Xata URL, or URL userinfo are dropped
  whole), and the sidecar now reports every in-script failure as structured JSON
  so a real Modal failure raises `hosted_sidecar_failed` (exit 1) rather than
  collapsing into `hosted_sdk_unavailable`'s "install uv" remedy. The tail keeps
  the *newest* lines: the character budget is spent from the end backwards, so a
  Python traceback's exception type and message survive.
- The hosted Modal checkout lock is published atomically and removed by
  identity, closing a family of races that all ended in two concurrent billed
  sandboxes. The owner JSON is staged and linked into place, so the lock path is
  never observable without an owner (a body-less lock used to read as
  *ownerless*, and therefore clearable by any environment). A lock whose body
  cannot be read is now `held-by-unknown`, cleared only by
  `stack down --force`. Removal happens inside an advisory guard on a
  never-unlinked `<lock>.guard` sibling and unlinks only a lock still carrying
  the remover's per-acquire nonce, so a teardown or an RAII drop that stalled
  while a newer launch re-acquired the checkout leaves the replacement alone —
  ownership alone could not tell the two apart when both name the same
  environment. `hosted_checkout_lock` gained `release`
  (`released` / `absent` / `foreign_owner` / `owner_unknown` / `superseded`) so
  a teardown that was superseded says so instead of reporting a termination.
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

### Removed

- `hosted_exec_unsupported`. Hosted `stack exec` is implemented, so no path can
  raise the code any more; it is deleted from the catalog, the agent-contract
  error table, and its `contract_docs` pin rather than left as a row nothing can
  emit.

### Changed

- Hosted `stack logs` and hosted `stack exec` share one shape redactor, one
  per-line bound, and one streaming transport. The two Wave-2 lanes built these
  in parallel and each found shapes the other had not, so the merged redactor
  carries both sets: bare 32+ character high-entropy values, the minted `rbx`
  object-store key, presigned-URL `X-Amz-Signature`/`X-Amz-Credential`, and
  punctuation-restoring masks from the logs lane; `sk_`, `rk_`, `npm_`,
  `glpat-`, `AKIA`/`ASIA`, the `"name": "value"` JSON shape, and
  classify-before-truncate from the exec lane. Two consequences are visible:
  a streamed log line is now capped at 8000 rather than 4096 characters, and a
  line whose only secret is a credential header has that header's *value*
  masked rather than the whole line deleted. One transport means the exec
  lane's host-side per-line byte cap now bounds `stack logs` too, and a line cut
  by it is reported on the stream instead of being silently dropped. ADR 0001
  records this as amendment A8.
- `hosted_restart_unsupported` is re-scoped from "in-sandbox restart ships with
  ADR 0001 PR7" to a permanent refusal that says **why**: Modal exposes create,
  exec, terminate, and wait but no in-place restart, so a sandbox's entrypoint
  *is* the sandbox and "restart" could only mean terminating this one and
  creating a different one with a new id and new tunnels — the shape ADR 0001
  §13 already rejected. The message and suggestion now name the replacement
  (`stack down` then `stack up --hosted modal`) and point at `repobox stack
  exec` for running something inside the sandbox you already have. Recorded as
  ADR 0001 amendment A9.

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
