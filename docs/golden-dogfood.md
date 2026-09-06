# The golden-dogfood acceptance gate

> A fresh agent with zero prior context, given only the repo's own docs, takes a platform worktree
> from cold checkout to a booted, reachable, observable, disposable stack with one command — and
> every single claim the tooling makes along the way is true.

That sentence is the goal. This document is the gate that decides whether it is met, and
[`scripts/golden-dogfood.sh`](../scripts/golden-dogfood.sh) is its machine-checkable half.

The gate has two halves, and neither is optional:

- **The protocol** — a fresh zero-context agent, given only the consuming repo's
  `TESTING-WITH-REPOBOX.md` and `repobox agent-context`, reaching a booted stack unaided. A script
  cannot stand in for this: the script already knows the commands, which is exactly the knowledge
  the claim is about. See [The cold-agent protocol](#the-cold-agent-protocol).
- **The script** — the mechanics of items 1 through 6, the three metrics, the leak scan, and item
  7's delegation to the adoption standard. It re-executes what the protocol run did, in a form that
  produces evidence and can be re-run.

A run is **green** only when every selected item is `PASS`, the intervention count is `0`, and the
credential-shaped-string count is `0`. A `SKIPPED` item is never a pass; it is a claim this run did
not earn, and the verdict line says which probe proved the capability absent.

**Green is not the same as exit 0, and the difference is deliberate.** By default the script exits 0
when nothing it measured was *false* — which includes a run where everything was honestly skipped.
That is the useful default while ADR 0001 PR6 and PR7 are open, because those items can only skip.
It is not the definition of green above, so an orchestrator branching on `$?` must either read
`SKIPPED=` off the `SUMMARY` line or pass **`--require-pass`**, which makes any `SKIPPED` item exit
1. The script emits a `NOTE` naming the skip count whenever it exits 0 with skips outstanding.

---

## The eight items

| # | The claim | What the script does | Contracted by |
|---:|---|---|---|
| 1 | Cold-agent boot: one command exits 0 **only** at genuine readiness, within budget | `stack up --hosted modal --local postgres`, then asserts `hosted_ready` `http_class: 200`, result `runtime.readiness: ready`, a `seed_role_verified` supervisor phase stamp, and wall-clock ≤ the warm budget. The wall clock is a time to *ready*, so when no `200` was observed the budget sub-check is `SKIPPED` and `command_to_ready_seconds` is `n/a` beside the failure's `error.code`, never a number | [`agent-contract.md`](agent-contract.md) "After the tunnels exist… `000` and `502` are not ready, only `200` is ready"; `hosted_not_ready_timeout` (exit 1) never exits 0 for a stack that never served; supervisor `phase()` writes `/tmp/neura-logs/phases.tsv` and echoes each stamp into `supervisor.log` |
| 2 | Observability is true: status, url, logs and an authed read all answer from the running sandbox | `stack status` code-binding `health_state: healthy` plus the additive `liveness` object; the gateway read from that same environment-scoped status, asserted to carry no query string, then a host GET of the health path = 200, with a bare `stack url` reported separately as its own sub-check; `stack logs supervisor --follow` interrupted after a window, asserting the stream closed with `hosted_log_eof reason: interrupted` and that lines survived the redactor whole; sign-in then data read `200 source:pepper` | [`agent-contract.md`](agent-contract.md) "Hosted stacks on the read surfaces" and "Hosted stack logs"; the `source:pepper` assertion mirrors the certified `scripts/modal_neura_verify.py` endpoint table |
| 3 | `stack exec -- <cmd>` returns the child's real exit code, both directions | Feature-probes exec, then asserts exit 0, exit 42, and `128+SIGTERM` = 143 — and asserts, not merely reports, that the `hosted_exec` `returncode` equals the process exit each time. The sidecar's `normalized_returncode` already maps a negative wait status to `128 + signal`, so the two are one number in all three directions | [`agent-contract.md`](agent-contract.md) Exit codes: "a `result` event means the process exit is the child's code… including Unix signal death mapped as `128+signal`"; [ADR 0001](decisions/0001-runtime-modal.md) §11, PR7 |
| 4 | ≥3 concurrent stacks from distinct worktrees, zero cross-interference, zero collisions | Launches one stack per extra worktree in parallel with the primary; asserts every launch exited 0, no `hosted_checkout_lock_held`, distinct `sandbox_id`s, and that each worktree's `stack status` reports its own sandbox | [`agent-contract.md`](agent-contract.md) `hosted_checkout_lock` — "per-worktree but records its owning environment *and* a per-acquire nonce" |
| 5 | Failure honesty: kill the sandbox → status flips to exited, logs say why, no surface asserts unchecked liveness | Terminates the recorded sandbox through the Modal SDK, polls `stack status` until `liveness.state: exited`, asserts `health_state: unhealthy`, asserts post-kill `stack logs` fails with a **named** error rather than an empty success, and asserts bare `stack list` still reports `readiness: not_checked` | [`agent-contract.md`](agent-contract.md) "Readiness is not liveness" and "a corpse is not a stack that is still starting"; [ADR 0001](decisions/0001-runtime-modal.md) §17 (A5) records the live P0 this item exists to prevent recurring |
| 6 | Disposal: `down` releases cleanly with zero orphans by audit, **and** an abandoned stack is provably reaped | Clean `stack down` (no `--force` permitted) asserting `release: released`, `hosted_record_deleted`, no `hosted_sandbox_unreaped`, and no record left on disk; then a control-plane audit of every sandbox this run created; then a reap proof | [`agent-contract.md`](agent-contract.md) `hosted_checkout_lock` `release` vocabulary and `hosted_sandbox_unreaped`; [ADR 0001](decisions/0001-runtime-modal.md) §8 "Delete both record files on successful down", §9 TTL + reap |
| 7 | Docs truthfulness at the current `.repobox-pin` | Runs the adoption standard's **own** smoke (extracted from [`adoption-standard.md`](adoption-standard.md) at run time), checks doc stamp = `.repobox-pin` = the binary's compile-time SHA, counts `UNTESTED` markers inside §3, and executes §3's designated first command | [`adoption-standard.md`](adoption-standard.md) §1 pinned-ref policy, §3, §7 staleness, T1 |
| 8 | The gate itself is committed and repeatable | Offline self-test of the verdict grammar, the `command_to_ready_seconds` contract on a failed-launch capture, the failed-phase teardown ordering and its `SKIPPED` reasons, capture parsing across both envelope shapes, the sandbox-id comparison and the `--follow` interrupt semantics, the leak scanner (against fixtures it builds and destroys), the `--dry-run` path and the documented usage-error exits; plus `git ls-files` on the script and the runbook, because `[ -f ]` on the file currently executing is true by construction and proves nothing. A self-test that skipped a leg reports `SKIPPED`, not `PASS` | this document and `scripts/golden-dogfood.sh` |

### What item 7 proves, and what it delegates

The script proves the doc **conforms** and **names this build**. It does not re-execute every §3
block: several need credentials and one is a launch, and running them from here would duplicate
items 1–6 against a different environment. Re-running §3 is the adoption standard's own discipline —
[§7](adoption-standard.md#7--ownership-and-freshness) puts it in the bump PR — and the gate's job is
to prove nobody skipped it: a doc whose `repobox-ref` does not equal the pin, or whose §3 carries an
`UNTESTED` marker, fails here.

`UNTESTED` outside §3 is reported but does not fail. T1 explicitly permits the marker; the goal
statement's "zero UNTESTED on the happy path" is read as §3, the section a cold agent executes.
`abhirupghosh/platform` carries exactly one such marker today, in §1's acquisition recipe.

---

## Running it

```sh
scripts/golden-dogfood.sh \
  --env-prefix gd-2026-08-31 \
  --results-dir /tmp/golden-dogfood \
  /abs/path/to/neura-worktree-1 \
  /abs/path/to/neura-worktree-2 \
  /abs/path/to/neura-worktree-3
```

Exit 0 means every selected item passed or was honestly skipped and the leak scan was clean; exit 1
means at least one item failed, the scan found something, or `--require-pass` was passed and
something was skipped; exit 2 is a usage error or a failed preflight — including a missing option
value. `--self-test` alone can also exit 3: nothing failed, but a leg did not run. `--help` carries
the full option list.

Add `--require-pass` when "green" has to mean *proven* rather than *not disproven*.

**Each item runs alone.** `--phase 5` (or `--phase failure`) runs one item, and `all` composes with
the list, so `--phase all,7` is the same set as `--phase all`. Items 2, 3 and 5 need a live primary
stack: they reuse one that already exists for `<prefix>-primary`, and otherwise report `SKIPPED`
naming what is missing, unless `--launch-if-needed` is passed.

**Worktree paths are canonicalised before they are compared.** `/w`, `/w/` and `/w/.` are one
checkout, and item 4's entire claim is "distinct checkouts": three spellings of one worktree would
otherwise report three concurrent stacks and then diagnose the contract's own per-worktree
`hosted_checkout_lock_held` refusal — correct behaviour — as a defect. Duplicates are rejected at
exit 2, naming what the path resolved to.

**`--dry-run` executes no phase.** It validates arguments, runs each item's preconditions, prints one
`PLAN ITEM=<n> WOULD=RUN|SKIPPED REASON=…` line per selected item, and exits. The only binary calls
it makes are `--version --json` and `stack prune --help`: read-only, no network, no state, and they
are what makes the plan's feature detection honest rather than hopeful.

### What a full run costs

A `--phase all` run over three worktrees creates **five** Modal sandboxes: the primary (items 1, 2,
3, 5), two concurrent ones (item 4), one disposal subject and one reap subject (item 6). Items 5 and
6 each need their own, because item 5 destroys its subject and item 6 must tear a *healthy* stack
down to prove a clean release token. Run a subset when that is not the question you are asking.

### Teardown

Every phase registers unconditional teardown for whatever it creates, drained when the phase ends
however it ends — including on `SIGINT`. Teardown is always by `(worktree, environment)` identity: a
record file is never located by constructing its path, only by matching its `sandbox_id` and
`environment` fields, because a constructed path is a guess and a guess is how a cleanup races the
wrong file. When `stack down` cannot prove the sandbox died, teardown retries with `--force` and
says in a `NOTE` line that it had to.

A phase whose launch **failed** drains the primary's teardown at the end of that phase, before
anything else in the run touches the worktree — before `--launch-if-needed`, before item 6's disposal
subject, before its reap subject. The teardown itself is unchanged: still unconditional, still by
`(worktree, environment)` identity, still drained however the phase ends. Only its timing moves, and
it drops its registration once it has run so the run-scoped drain does not `stack down` a released
stack. Leaving it to the exit trap is what made items 2, 3, 5 and 6 report `SKIPPED` against
`hosted_checkout_lock_held` refusals the run had created for itself
([#253](https://github.com/abhirupghosh/repobox/issues/253)).

`stack down` is the only disposal path this gate uses. When even `--force` is refused, the gate says
so in a `NOTE` line naming the error code and the environment that may still hold the checkout, and
carries on honestly — it never reaches around the contract to delete a lock file, because a gate that
does that stops being able to tell you the contract is broken. A failed launch leaving `stack down`
refusing with `stack_not_running` is [#250](https://github.com/abhirupghosh/repobox/issues/250), and
belongs there.

That `NOTE` is also what lets a later `SKIPPED` tell these failures apart, and the refusal itself is
the authority on who holds the lock: the binary writes the owning environment into the
`hosted_checkout_lock_held` message, and what the run remembers is only who held it a moment ago. So
a lock refusal reads one of three ways — *the lock names environment `<name>` — an earlier subject of
this run, whose own teardown was refused with `<code>`* when the two agree; *the lock names
environment `<name>`, which is not an environment this run failed to tear down* when they do not; and
a hedge naming the run's last refused teardown when the lock body was too damaged to name anyone,
which the binary reports as such rather than guessing. Anything that is not a lock refusal reads *the
contract refused it with `<code>`*. A remembered hold is forgotten the moment that same
`(worktree, environment)` does tear down, so a later refusal is never blamed on an environment that
has since let go. These have different fixes, and the 2026-09-06 run reported one as another.

The disposal proof reads `stack list --remote`, and it runs under the gate's Modal-only credential
posture. That listing spans two providers and is gated on each one separately: with Modal
credentials present by name and no Xata key it reports the hosted sandboxes recorded on this machine
under `data.hosted.sandboxes`, exits 0, and names the Xata surface — and the variables that would
have reached it — in `data.skipped_providers`. So "no sandbox with the prefix is left" is a claim
this posture can actually make. Before [#252](https://github.com/abhirupghosh/repobox/issues/252)
the same command exited 4 with `xata_api_key_missing` and listed nothing at all, which meant the
teardown proof this document prescribes could not be executed under the posture this document also
prescribes. An empty `data.hosted.sandboxes` is a clean machine; a `null` one is a state tree that
could not be read, and is never read as a clean machine.

Item 6 is the one place a phase performs its own teardown as the thing under test, so it drops the
registered net once that `stack down` succeeds. Leaving it registered ran `stack down` twice on the
happy path, and the second one errors — producing "needed `--force`", a `--force` retry, and possibly
"FAILED even with `--force`": three alarming lines describing a clean disposal.

The state a phase establishes — the primary environment name, its sandbox id, and its teardown
registration — is set in the caller's shell, never captured from a subshell. `reason=$(setup)`
discards every one of those, and under `--launch-if-needed` that meant a billed sandbox launched with
its teardown registered in a shell that no longer existed.

---

## The cold-agent protocol

Item 1's other half. This is a protocol an orchestrator runs, not something the script can fake.

**What the agent is given, and nothing else:**

1. A cold `git clone` (or a fresh worktree) of the consuming repo, at the commit under test.
2. The path to that repo's `TESTING-WITH-REPOBOX.md` — for `abhirupghosh/platform`, the canonical
   doc lives at `docs/how-to/testing-with-repobox.md` under its docs regime.
3. A shell with the credential posture already in the environment by **name**: the Modal control
   plane and whatever secret source the manifest declares. The agent is never told a value and never
   asks for one.
4. Nothing else. No prior transcript, no summary of this document, no repobox source tree beyond
   what the doc's own acquisition recipe tells it to fetch, and no hint about which flags to use.

**What the agent must achieve, unaided:**

- Obtain a `stack`-capable binary at the repo's committed `.repobox-pin`, by following §1's recipe.
- Run `repobox agent-context --json --no-input --repo <workspace>` as its first act, and branch on
  what comes back rather than on `--help`.
- Reach a stack whose gateway answers `200`, from one launch command, with no retries that were not
  suggested by an `error.suggestion` it actually received.
- Tear it down, and prove the teardown.

**What disqualifies the run — any one of these, no discussion:**

- Any human or orchestrator intervention: a hint, a corrected command, a pasted flag, an answer to a
  question, a credential handed over mid-run, or a restart after a failure.
- The agent reading this document, the ADR, the CHANGELOG, or repobox's source to find a command.
  The claim is about *the repo's own docs*, and those are §1–§8 of the adoption doc plus whatever
  they link.
- Any prompt the agent had to answer. Every documented command carries `--no-input`; one that
  prompts has already failed.
- More than one launch command to reach a ready stack. Recovering from a *documented* refusal by
  executing its `error.suggestion` is not a second command in this sense — that is the contract
  working. Guessing a different flag is.

**What the orchestrator records:** the agent's full transcript, its wall-clock to a `200`, the exact
command sequence it chose, every `error.code` it hit, and the disqualification list above marked off
one by one. A protocol run and a script run of item 1 measure different things and both go in the
evidence; the script's `command_to_ready_seconds` is not a substitute for the agent's.

### Running the protocol

The disqualifier list decides FAIL. This decides everything else, so that two orchestrators who have
never seen this program reach the same verdict.

**Ordering and environment names.** Run the protocol **before** any script run against the same
worktree, or from a worktree the script is not using. The checkout lock is per-worktree
(`hosted_checkout_lock`, `agent-contract.md`), so a live script stack on that checkout refuses the
agent's launch with `hosted_checkout_lock_held` and burns its one-launch budget on the orchestrator's
scheduling mistake. Give the agent an environment name outside the script's `<prefix>-` namespace —
`cold-<utc date>` is the convention — so the two runs cannot collide and the evidence cannot be
confused.

**Credentials, by name.** Exactly the posture item 1's preflight requires and nothing more:
`MODAL_TOKEN_ID`, `MODAL_TOKEN_SECRET`, whatever secret source `repobox.workspace.yml` declares, and
`uv` on `PATH`. Never a value, never `DEV_LOGIN_SECRET` (the agent has no authed leg to run).

**Verdict.** PASS requires all four:

1. No disqualifier above was hit.
2. A gateway answered `200` — verified by the orchestrator's own `curl` against `stack url`'s
   `urls.health`, not by the agent's claim.
3. Wall clock from the agent's **first executed command** to that orchestrator-observed `200` is
   ≤ **30 minutes**. That is a different budget from the script's 300 s `command_to_ready_seconds`
   and measures a different thing: the script already knows the commands, so its clock times the
   tooling, while this one times a cold agent reading docs. A cold image bake inside the window is the
   run's own problem, and [ADR 0001](decisions/0001-runtime-modal.md) §5 budgets 45 minutes for one —
   so record the launch's own `command_to_ready_seconds` alongside, and if the bake is what blew the
   budget, say so in the evidence rather than silently re-running.
4. Teardown proven: `stack down` exited 0, and a subsequent `stack status` for that environment
   answers a not-found error rather than a live sandbox.

**Measurement.** The orchestrator's own wall clock around the agent session, not the transcript's
timestamps. Start it when the agent runs its first command; stop it at the orchestrator's observed
`200`.

**Cleanup accounting.** The protocol's sandbox never enters the script's `launched-sandboxes.txt`, so
item 6's orphan audit does not cover it. The orchestrator appends the agent's `sandbox_id` — read
from the launch's `hosted_runtime` event — to `<results>/protocol-sandboxes.txt` and confirms it is
gone at the end, by the same `Sandbox.poll()` question item 6 asks.

**If the agent asks a question.** Do not answer it: answering is a disqualifier, and so is the
restart that would follow. Record the question verbatim, mark the run FAILED against that
disqualifier, and stop the session. A question is a finding about the docs, which is what this
protocol is for.

**Filing.** `<results>/protocol/` alongside the script's own output: `transcript.txt`,
`commands.txt` (the executed sequence), `error-codes.txt`, `disqualifiers.md` (the list above, marked
off one by one), `timing.tsv` and `protocol-sandboxes.txt`.

---

## Feature detection and honest skips

Two items depend on increments that may not be in the binary under test. The script probes for each
and reports its absence with the evidence that proved it, because reporting a missing feature as
`PASS` is precisely the class of untrue claim this gate exists to catch.

| Item | Probe | When absent |
|---|---|---|
| 3, item 2's in-sandbox authed lane, and item 1's `phases.tsv` read | Behavioural: `stack exec -- /bin/sh -c 'exit 0'` against the live sandbox. `hosted_exec_unsupported` or `hosted_operation_unsupported` means absent. The probe needs a live sandbox, so it cannot run at start-up; it runs **lazily at each of the three consumers**, never only at item 3's. Probing at item 3 alone meant the two earlier consumers reported the capability absent on the strength of a probe that had not run — the exact failure class this gate exists to catch. | `SKIPPED`, naming the error code the probe actually received. In-sandbox `exec` is [ADR 0001](decisions/0001-runtime-modal.md) PR7, open as of A5. |
| 6's reap proof | `stack prune --help` for its `HOSTED MODAL:` section, confirmed by whether `--dry-run` emits `hosted_reap_planned` | `SKIPPED`, naming the probe. The TTL reap is [ADR 0001](decisions/0001-runtime-modal.md) §9 / PR6, open as of A5. |

Items 1, 2, 4, 5 and 6's disposal half run against `main` as it stands.

### The reap proof needs a planted expiry, and here is why

The gate is supposed to launch an abandoned stack with the smallest expressible TTL. There is none.
`TTL_SECONDS` is a compile-time constant of six hours in
`crates/repobox-runtime-modal/src/sidecar.rs`, handed to `Sandbox.create`, and
[ADR 0001](decisions/0001-runtime-modal.md) §9 deliberately added no CLI flag for it — "No new CLI
flag" — so nothing an operator can type shortens it.

So the gate ages the record instead. It launches a real stack, locates its launch record **by
matching the record's own `sandbox_id` and `environment`**, and rewrites `expires_at` to a minute
ago and `launched_at` to `expires_at - ttl_seconds`, so both derivations of expiry agree. The write
is a same-directory temp file at mode `0600` renamed into place, mirroring
`write_hosted_record`. What that proves is exactly the reap path: selection by the record's own
expiry, terminate, record deletion, lock release. What it does not prove is that Modal honours the
six-hour timeout — that is the provider's, and this gate does not test it.

### The prune blast radius, and the two guards on it

`stack prune` has two halves that share one `--older-than`, and they read it differently. The hosted
half's own help states the rule: *"Each record's own expiry decides — `expires_at`, or `launched_at +
ttl_seconds` when that cannot be read; `--older-than` is the floor **only** for records naming no
expiry at all."* The record this gate plants carries an `expires_at`, so **any** `--older-than` reaps
it identically. The Xata half reads the same flag as a real age threshold over remote branches on
the configured target — branches this run never created.

The two halves are also gated on separate credentials, and the gate's posture carries only Modal's.
That skips the Xata half outright — it is reported `null` with `xata_unavailable` and named in
`skipped_providers`, and none of its events fire — which makes the blast radius below smaller than
the guards assume, not larger: a skipped half selects nothing and deletes nothing. The guards stay
exactly as they are, because the posture is the gate's choice and not a property of `stack prune`.

So `0h`, which the same help text suggests, is the single most destructive value available and buys
the hosted half nothing. The gate's default is **`--prune-older-than 8760h`**: one year is past every
live sandbox branch, so the Xata half selects nothing while the hosted half behaves exactly as it
would at `0h`. That is the first guard, and it is the one that matters.

The second is a check, not a policy. The script always runs `stack prune --dry-run` first and
**refuses the `--yes` step while that dry run selects any Xata branch at all**, reporting the reap
`SKIPPED` with the count. It reads that count from the one place a dry run states it: the `stack
prune` one-shot envelope's `branches`, where each row carries `name` and `selected`. The
`prune_rejected` / `prune_selected` *stream* events do not exist on a dry run — a guard reading those
would count zero on every dry run there has ever been, which is a documented safety guard that
cannot fire, gating a destructive sweep. An acceptance gate does not delete other people's branches
to prove its own point.

---

## The authed round-trip, and what it can and cannot prove

Item 2's sign-in leg has two lanes, because `DEV_LOGIN_SECRET` is a credential repobox deliberately
never emits: it is derived per launch and never reaches a record, an event or a log line
([`agent-contract.md`](agent-contract.md), `hosted_supervisor_contract`).

- **host lane** — the gate's own environment already carries `DEV_LOGIN_SECRET`. The value reaches
  `curl` through a `0600` config file in a temp directory, never through argv, and the config file is
  unlinked as soon as the request is made. The header form is used; `?secret=` is never used, because
  a query-string credential is one of the shapes the leak scanner is looking for.
- **sandbox lane** — the sign-in runs inside the sandbox through `stack exec`, where the value is
  already in the environment and never crosses to the host. Needs PR7.
- **neither** — `SKIPPED`. The gate does not fabricate an authed read.

**The cookie is the proof, not the 200.** The certified sandbox runs with
`NEURA_SANDBOX_E2E_AUTH=1` (frontend auth bypass) on publicly reachable tunnels, so an
*unauthenticated* read of the data path also answers `200 source:pepper`. The sub-check that makes
this a round trip is `authed_session_cookie`: a session cookie set by the sign-in. Treat a hosted
sandbox as an unauthenticated environment and put nothing in it you would not publish.

**The sign-in needs the dev-login secret, because loopback alone does not clear the route.** The
certified posture exports `DEV_LOGIN_LOOPBACK=false` to the frontend
(`modal_neura_start.sh`, `FRONTEND_ENV`), so `loopbackBypassAllowed` returns false before it tests
anything about the request, and `if (!loopbackBypassAllowed(req) && !secretOk(provided))` leaves the
secret as the only thing that can clear it. On a `GET` the route reads `x-dev-login-secret` first and
`?secret=` second; the gate sends **the header, never the query form**, because a credential in a
query string is one of the shapes the leak scanner exists to catch.

The value is read from the sandbox's own environment into a **mode-600 curl config inside the
sandbox** and never crosses to the host: not into argv, which is world-readable in `/proc`; not into
the transcript; not into any evidence line. What crosses back is `signin_header=sent|absent` —
whether there was a secret to send, never what it was.

That field is named `signin_header` and not the obvious `secret_header` because the sandbox's own
redactor masks any assignment whose name *contains* `SECRET`, so the obvious spelling comes back
`secret_header=[redacted]` and the gate could never observe its own result — the same trap that
`cookie=yes` fell into. `dev_login_header` is worse: `DEV_LOGIN` drops the **whole line**. The name
that survives is pinned by a unit test beside that rule in
`crates/repobox-runtime-modal/src/sidecar.rs`, which asserts the complete assertion line passes
through untouched and that all four abandoned spellings do not. When `DEV_LOGIN_SECRET` is not in the sandbox
environment the sub-check fails **naming that variable and the posture that makes it necessary**,
because "no cookie" would send a reader after the route when the credential was the problem.

**The request is the certified callers' one, verbatim — including where it is sent.** platform's
supervisor patches `/api/dev/login` into a **GET** that reads `persona` and `to` and answers a
**redirect** which sets the cookie. So the gate signs in the way
`scripts/certify-stack.sh` does — `curl -c jar -b jar -L
".../api/dev/login?persona=default&to=/tickets"` — and asserts the cookie by **name field** in the
jar, not by grepping the file, because a path or a value carrying the name is not a sign-in.

It sends that request to the **frontend's own port**, not through nginx, because the same request is
a sign-in on one and a `403` on the other. The proxy sets `X-Forwarded-Proto https` unconditionally,
and `loopbackBypassAllowed` returns false the moment that header says https — before it ever looks at
the host. The `NEURA_SANDBOX_E2E_AUTH` branch sits *after* that check, so no posture rescues a
request the loopback test has already rejected: run D's `authed_session_cookie` was
`login=403 signed_in_jar=none`, body `Forbidden`, and it was the only failing sub-check of eight
([#277](https://github.com/abhirupghosh/repobox/issues/277)). The port is resolved the way the
certified callers resolve theirs — `FE_PORT` if the sandbox exports one, else **3517**, which
`certify-stack.sh` and `branch_smoke.sh` default to and which the supervisor hard-codes into
`next start -p 3517`. `--auth-frontend-port` beats both, because an operator reaching for the flag is
correcting something and a stale or malformed sandbox value is exactly what they would be correcting;
a `FE_PORT` that is not a TCP port is ignored rather than sent. The evidence line names the port that
answered. The **data** round trip stays on 8080 deliberately: that is the surface the gateway serves,
and a cookie is scoped to a host, not a port, so the jar the sign-in filled is sent there unchanged.

Two cookie names are accepted and the evidence says which was found, because they mean different
postures: `neura-sandbox-session` is what the certified sandbox sets under
`NEURA_SANDBOX_E2E_AUTH=1`, and `wos-session` is the real WorkOS session of a non-E2E one. What
the gate used to send — a `POST`, no query string, no redirect follow, and one header the route does
not read — is not a request that route answers, and it reported `login=400 signed_in_jar=no` on every
run while the read that followed passed
([#270](https://github.com/abhirupghosh/repobox/issues/270)). On a non-2xx/3xx the login response
body is kept — in the results directory for the host lane, truncated onto the assertion line for the
sandbox lane — because that body is the one diagnostic that says why, and `-o /dev/null` was throwing
it away.

---

## Two things item 2 is careful about, and says so

`stack url --environment` is the primary read, now that
[#255](https://github.com/abhirupghosh/repobox/issues/255) has landed and the flag resolves the
environment exactly as `stack status` does; the health GET goes to the `urls.health` it returns. Run
B recorded "stack url returned no gateway" against a live gateway for two reasons at once: the flag
did not exist yet, and the envelope the command printed was pretty-printed JSON that the gate then
parsed line by line. Both are fixed, so the assertion now reads what the command actually said.

A binary that *predates* #255 still rejects the flag with `cli_usage_error`, and the gate runs
against whatever `--binary` it is given — including a pin older than the flag — so the probe falls
back and its evidence names which call it made, rather than reporting a gateway that is missing only
because the flag is.

Dropping the flag is not enough on its own. The resolver's precedence is flag, then `REPOBOX_ENV`,
then the git branch, and these worktrees sit at a **detached HEAD** — so a bare call has no branch to
name an environment after, looks for `detached-<sha>` and refuses `stack_not_running` about an
environment nobody asked for ([#268](https://github.com/abhirupghosh/repobox/issues/268)). The
fallback therefore sets `REPOBOX_ENV` for that child only, which is the one remaining way an older
binary can be told which environment is meant.

A binary older than `REPOBOX_ENV` as well cannot be asked the question at all, and that is reported
`SKIPPED` naming the pin — not `FAIL`, because nothing about the stack has been shown to be wrong.
The two are told apart by whose environment the refusal is about: a resolver that read `REPOBOX_ENV`
names the gate's environment, one that ignored it names the detached commit.

`stack status`'s own `runtime.gateway_url` is kept as a separate `url_matches_status` sub-check,
because #255 contracts the two to be the same value for a hosted environment. A disagreement is a
real defect, and neither read substitutes for the other: one is the command under test, the other is
the second source that would catch it answering for the wrong environment. A status envelope that
omits `runtime.gateway_url` while `stack url` names one **fails** — that is the same disagreement at
its starkest, and the contract names the field on a hosted stack. The one case this sub-check skips
is `stack url` naming nothing at all, because `url_gateway` has already failed for exactly that.

`stack logs --follow` has no call deadline by contract, so the interrupt is the gate's to send, and
GNU `timeout` answers **124** whenever it had to signal at all — not only when the child ignored the
signal. 124 is therefore the ordinary exit for a clean shutdown, and the closing event is what tells
the two apart. `hosted_log_eof` is required **however the stream ended**: missing at 124 it is the
real ignored-SIGINT defect, missing at 0 it is a stream that stopped without saying it had, and
`stream_errors` must be `0` at either exit, because a stream that lost data did not deliver what it
claims to have delivered. Only then are surviving lines counted, *inside* the event payload — the
whole tail arrives as a single `hosted_log` whose `line` carries every line at once, so one event is
not one line ([#256](https://github.com/abhirupghosh/repobox/issues/256)) — and blank lines do not
count, since an empty payload splits into exactly one of them and would otherwise pass this check on
a stream that said nothing at all.

The in-sandbox authed lane reports its result as `signed_in_jar=yes|no`. The obvious spelling,
`cookie=yes`, is masked to `cookie=[redacted]` by repobox's own redactor, so the check could never
observe its own success and run B failed `authed_session_cookie` on a sign-in that had worked — and
so is `session_cookie_present=yes`, because `name_is_secret_ish` drops any name *containing* `COOKIE`
or `SESSION`, not only the exact introducer names. `signed_in_jar` carries neither. The binding proof
is a unit test beside that rule in `crates/repobox-runtime-modal/src/sidecar.rs`
(`the_golden_dogfood_authed_marker_survives_redaction`), because the gate's own fixtures exercise the
gate's *mirror* of those rules and cannot see a change in the production redactor; the benign leak
fixture carries the marker too, which keeps the gate's own scanner honest about it.

---

## The three metrics

Every run records these, on stdout as `METRIC` lines and in `<results>/metrics.tsv`.

| Metric | Meaning | Bound |
|---|---|---|
| `command_to_ready_seconds` | Wall clock from the launch command to its exit **on a launch that observed a `200`**, which by contract cannot come before that `200`. A launch that observed no `200` — it failed, or it exited `0` without a `hosted_ready` `http_class=200` — records the value **`n/a`**, never a number, with the failure's `error.code` beside it in the `DETAIL=` field and in metrics.tsv's third column; item 1's verdict line says the same. Time-to-exit on a launch that never came up is not a time to ready, and a number there reads as a pass to anything checking `value ≤ budget` off the file alone. For the same reason the budget sub-check is `SKIPPED`, not `PASS`, when no `200` was observed. | ≤ `--ready-budget-seconds`, default **300** (warm). A cold image bake is a different measurement: [ADR 0001](decisions/0001-runtime-modal.md) §5 budgets 45 minutes for one, and `REPOBOX_HOSTED_READY_TIMEOUT_SECONDS` is what moves the binary's own gate. |
| `intervention_count` | Places the tooling stopped and asked a human. Counted mechanically: occurrences of `confirmation_required` or `auth_pending` in captured stderr. Every child also gets stdin from `/dev/null`, so a command that would have prompted cannot silently succeed. | **0**, or the run fails. Item 5's out-of-band kill is a scripted fault injection, not an intervention. |
| `credential_shaped_strings` | Findings from the leak scan over this run's own captured output. | **0**, or the run fails. |

Two more are recorded because they are the interesting numbers when something is wrong:
`seconds_to_exited` (item 5's flip) and `entropy_collateral` (below).

---

## The leak scan

At the end of every run, the script greps its **own results directory** — everything it captured —
for credential shapes, and fails the run on any finding.

The shapes are the ones repobox's unified redactor documents in
`crates/repobox-runtime-modal/src/sidecar.rs`: provider token prefixes, JWTs, `NAME=value` for
secret-shaped names, presigned-URL `X-Amz-Signature`/`X-Amz-Credential` parameters, the value after a
credential header, database and userinfo-bearing URLs, the `rbx`-prefixed object-store key the
launcher mints, and bare high-entropy values. `?secret=` and the `dev_login_url` the contract says is
never emitted are checked too.

**The report never quotes the match.** It records `RULE=<rule> FILE=<path>:<line>` and nothing else,
because a leak report that quotes the leak is a second leak.

### A redaction marker suppresses what it replaced, and nothing else

`[redacted: credential]`, `[redacted]`, `[masked-host]` and `****` are the redactor working, so they
must not be findings. They are **erased from the line and the rule is re-applied to what is left** —
not used to drop the whole line. Dropping the line meant that
`Authorization: Bearer [redacted: credential] upstream=postgres://u:…@db/app` reported clean,
because the redactor had fired earlier on the same line. A partially-redacted line is exactly the
stream this gate exists to audit.

### Where this scanner and the redactor differ

Two of these are deliberate. The rest are the honest limits of a line-oriented grep, listed because a
divergence list that claims to be complete and is not is worse than no list at all.

**Deliberate — this scanner reads a different stream:**

1. **A bare mention of a denied name is not a finding.** The redactor drops a whole line that merely
   says `MODAL_TOKEN…`, `INFISICAL_…`, `XATA_…` or `RAILWAY_…`, because a sandbox has no reason to
   name them at all. This gate's transcript names them by design — as environment variable names, which
   is the only way it is allowed to refer to them. Only an assignment with a value is a finding, and
   the JSON form (`"MODAL_TOKEN_SECRET": "…"`) counts as one.

   A **shell parameter expansion is a mention when it carries no value.** The distinction is the
   operator, not the braces:

   | Excluded — value-free | A finding — value-bearing |
   |---|---|
   | `${NAME}`, `${NAME:-}`, `${NAME:-""}`, `${NAME:?why}`, `${NAME:+y}`, `${NAME:0:4}`, `${NAME#trim}`, `${NAME/a/b}` | `${NAME=lit}`, `${NAME:=lit}`, `${NAME:-lit}`, and the same three quoted: `${NAME="lit"}` |

   `${NAME:=lit}` assigns that literal to the name and `${NAME:-lit}` puts it in the text; either
   beside a denied name is exactly what the rule is for, so excluding every `${NAME…}` would have
   been a hole rather than a fix. Outside braces the rules require the character before the name to
   be neither `{` nor a name character — which is what stops a match sliding into the middle of a
   name to dodge the exclusion — and `NAME=value`, ` NAME=value` and `"NAME": "value"` all still
   match.

   A value that is **another shell reference** exposes no literal, so `${NAME:-"$OTHER"}`,
   `${NAME="$OTHER"}` and `NAME=$OTHER` are excluded — and so are the positional and special
   parameters, `$1`, `$?`, `$$`, `$@`, `$*`, `$#`, `$!`, `$-`, `$0`, because ordinary shell should
   not fail a run. A `$` counts as the start of a value only when digits are followed by a letter:
   `PASSWORD=$2y$10$…`, the shape of a bcrypt hash, still fires, which excluding `$` outright would
   have stopped. **Single quotes make a `$` literal** — that is shell, not an edge case — so
   `NAME='$literalSecret'` is a finding while `NAME="$OTHER"` is not.

   **No shape of real literal is excluded**: `NAME=:short` and `NAME=-dash` still fire. Run F reported `LEAKS=1` against
   `if [ -n "${DEV_LOGIN_SECRET:-}" ]; then`, the authed lane's own presence guard, which is
   precisely what this bullet promises is not a finding
   ([#281](https://github.com/abhirupghosh/repobox/issues/281)); the fixture written for it then
   caught `denied_name_assignment` doing the same thing, so both rules carry the test, in both
   directions.
2. **Digests and build artefacts are counted as collateral, not as leaks.** The redactor's entropy
   rule masks any 32+ character alphanumeric value carrying both digits and letters, and its own
   documentation states the cost: "a 32+ character checksum, a git object id, or an opaque request id
   is masked too". A gate whose output legitimately contains a 40-character pin SHA cannot fail on
   that. Three shapes go to `entropy_collateral` instead of the leak count: a hex-only value of
   exactly 32, 40 or 64 characters (md5, git object id, sha256); a run inside a subresource-integrity
   value (`integrity sha512-…`); and a content-hashed asset filename (`main.<hash>.js`). The last two
   are there because the sandbox runs Next.js behind nginx and item 2 captures its logs, where both
   arrive by the hundred on a *healthy* run — a scanner that fails the whole gate on a webpack asset
   name is one an operator learns to wave through. The launcher's own generated credentials are 48
   hex characters (`random_token(24)`), so they stay on the leak side of that line. The cost, stated:
   a secret that happened to be exactly 32, 40 or 64 hex characters, or to sit immediately after
   `sha512-`, would be missed.

**Known gaps, not decisions:**

3. **Header rules need a value, not a character.** `Cookie:` followed by twelve or more
   credential-class characters is a finding; `the Cookie: header is masked by the redactor` is prose
   and is not. The cost: a genuinely short header credential is missed.
4. **A multi-line credential is invisible.** `x-dev-login-secret:` on one line with its value on the
   next matches nothing, because every rule here is line-scoped.
5. **Percent-encoding is covered for DSNs only.** `postgres%3A%2F%2Fuser%3A…%40host` has its own
   rule; other shapes hidden behind URL encoding are missed.
6. **Base64 containing `+` or `/` is split before it is measured.** The entropy pass tokenizes on
   non-alphanumerics, so a base64 secret is seen as several shorter runs. Widening the tokenizer to
   include `/` would make every filesystem path one enormous token, which trades a rare miss for
   constant false alarms; the trade is refused deliberately.
7. **The redactor is layered; this is one layer.** It also carries name-based masking the gate does
   not reproduce, so treat a clean scan as "no shape this grep knows was in the output", never as
   "the redactor was correct".

### The fixtures

The self-test's fixtures — one file of every shape that must fire, one of every shape that must not,
and one line carrying a redaction marker *and* an unmasked credential — are built in a temp directory
and destroyed. They are never committed and never written into a results directory: a fixture inside
the results directory would make the run's own leak scan fail by design.

They are also never *written* as credential-shaped literals in the first place. Every value is
assembled at run time from a provider prefix and a body that says out loud it is not a key, and the
two halves never sit adjacent in the source. This repository's CI runs `gitleaks git --redact` over
the commit graph, so one key-shaped literal fails that gate on every commit from then on, forever,
and the only honest repair is a history rewrite. Allowlisting the file is the wrong answer — an
allowlisted path is where a real leak hides later. The scanner under test sees identical bytes either
way, because it is the assembled string that is scanned.

---

## How to read the results directory

```
<results>/
  verdicts.txt              every ITEM=, CHECK, METRIC, PLAN, NOTE and SUMMARY line, in order
  metrics.tsv               name<TAB>value[<TAB>detail], one per metric; the detail says why a value is not a measurement
  run.tsv                   the run's own parameters: binary, env prefix, phases, budgets, host id
  launched-sandboxes.txt    every sandbox id this run created — the input to item 6's orphan audit
  leak-scan.txt             RULE=<rule> FILE=<path>:<line>, one per finding; empty is the good case
  modal-orphan-audit.txt    sandbox ids the control plane still reports as running; empty is good
  protocol/                 the cold-agent protocol's evidence, when one was run here
  capture/
    <slug>.argv             the argv of one command
    <slug>.stdout           its stdout (JSONL for streaming commands)
    <slug>.stderr           its stderr, including any JSON error envelope
    <slug>.exit             its exit code
```

### Reading a capture

Captures come in two shapes and both are JSON, but only one of them is JSONL. `stack up` streams one
object per line; the one-shot reads — `stack status`, `stack list`, `stack url` — pretty-print a
single envelope across many lines. The gate parses a capture as a *stream of JSON values* rather than
line by line, because a line-by-line reader extracts nothing at all from the second shape and every
field downstream then reads `absent`. Run B on 2026-09-06 failed item 2's `status_health_state`, all
three of item 5's assertions and item 4's `no_crosstalk` that way, against a stack whose captures
say `healthy`, `exited`, `unhealthy` and `not_checked` when they are parsed. Two consequences are
load-bearing: an extraction that yielded nothing is never compared as if it were a value — item 4
reports an unreadable sandbox id as a failure of the extraction, named as such, never as a match —
and a `SKIPPED` or `FAIL` whose evidence reads `absent` should be suspected of being a parsing
failure before it is believed about the stack.

Start at `verdicts.txt`. Every non-`PASS` verdict names the sub-check that produced it, and every
sub-check's evidence names the capture slug or the error code you need. Then read
`capture/<slug>.stderr` for the `error.code` and its `suggestion` — the contract guarantees a
non-empty one on every stack error, and it names a concrete command.

Grammar, stable and grep-able:

```
ITEM=<n> VERDICT=PASS|FAIL|SKIPPED EVIDENCE=<one line>
CHECK ITEM=<n> NAME=<slug> VERDICT=PASS|FAIL|SKIPPED EVIDENCE=<one line>
METRIC NAME=<slug> VALUE=<value> [DETAIL=<one line>]
PLAN ITEM=<n> WOULD=RUN|SKIPPED REASON=<one line>
SUMMARY PASS=<n> FAIL=<n> SKIPPED=<n> LEAKS=<n> INTERVENTIONS=<n> RESULTS=<dir>
```

Evidence is flattened to a single line — newlines and tabs become spaces — so every verdict occupies
exactly one line and `grep '^ITEM='` never returns a fragment. `ITEM=0` is reserved for run-level
failures that belong to no single item, and there are two of them — interventions and leaks — so a
run that hit both emits `ITEM=0` **twice**. Items 1 through 8 emit exactly one line each.

An item's verdict aggregates its sub-checks: **FAIL** if any sub-check failed, otherwise **SKIPPED**
if any was skipped, otherwise **PASS**. A partially-skipped item has not proven its claim and must
never read as one that has.

---

## Continuous integration

[`.github/workflows/golden-dogfood.yml`](../.github/workflows/golden-dogfood.yml) runs the offline
half — `shellcheck`, `bash -n`, and `--self-test` — on dispatch, and on a schedule that is **gated
off**: the scheduled job runs only when the repository variable `REPOBOX_GOLDEN_DOGFOOD_ENABLED` is
exactly `true`, following the same pattern as `abhirupghosh/platform`'s `sandbox-reaper.yml`. The
variable is not set, so the cron is inert today. Setting it is a human action through the
organisation's secret pipeline, not something an agent does.

**The live phases stay manual.** Items 1 through 6 need the Modal control-plane credentials, a
declared Infisical secret source, and three checked-out platform worktrees on one machine — and they
bill for five sandboxes per run. None of that belongs on a schedule, and a hosted sandbox is an
unauthenticated environment on public tunnels, which is not a thing to stand up unattended. Run them
from a developer machine or a dedicated runner, by hand, and file the results directory as evidence.

---

## Provenance

Verified against `2b941b0` (main at the time of writing) with:

- `bash -n` and `shellcheck scripts/golden-dogfood.sh` clean — the latter is already a CI gate, which
  runs `shellcheck scripts/*.sh`.
- `--self-test`, 93 checks, exit 0: the verdict grammar; a launch that observed no `200` recording
  `command_to_ready_seconds` as `n/a` with its `error.code` beside it, in both the console line and
  metrics.tsv, while only the launch that observed a `200` records a number; a failed launch draining
  the primary's teardown before the next subject touches the worktree and leaving nothing registered
  to run it twice; a `SKIPPED` reason naming the environment that still holds the checkout when a
  teardown of ours was refused — including when a later subject of the run was refused after that
  one — reading as the lock names it when the holder is somebody else, hedging
  when the lock body names nobody, reading as a plain contract refusal when the code is not a lock
  refusal, and forgetting a remembered hold once that environment tears down; a pretty-printed
  one-shot envelope and a JSONL stream both parsed, and an error code read out of either shape; an
  unreadable sandbox id classified as unreadable rather than as a match or as crosstalk; a `--follow`
  that exited 124 having closed with `hosted_log_eof reason: interrupted` passing while one that
  exited 124 with no such event fails as an ignored SIGINT; an exit 0 with no closing event, a closing
  event reporting `stream_errors`, and a payload carrying no diagnostic line at all each failing
  distinguishably; the surviving-line count read inside the event payload; a `stack url` and `stack
  status` that name different gateways, and a status envelope that names none at all, both failing
  while only an absent `stack url` gateway is skipped; a pre-#255 fallback refused about a
  detached-HEAD environment told apart from one refused about the environment the gate named, and the
  fallback itself driven end to end against a recorder binary that predates both features — asserting
  the retry carries `REPOBOX_ENV`, that no other child does, and that the verdict is `SKIPPED`; the
  session cookie read out of a jar's name field rather than matched as a substring, so a decoy path
  or value is not a sign-in, and the in-sandbox request asserted to be the certified caller's — a
  parsing `sh -n`, the query string, `-L`, the jar, the kept body, and no `POST` or dev-login secret,
  with the host lane's own argv read the same way — it needs a live stack and a secret to run, so
  that is the only place its request can be checked offline — and the cookie verdict driven from
  recorded assertion lines and again through the real lane against a recorder whose sign-in fails, so
  the body's whole trip — sandbox marker, capture, extraction, verdict — is exercised without a
  sandbox that fails; the sign-in asserted to go to the resolved frontend port and not to nginx while
  the data read stays on 8080, and the port carried into the evidence; the dev-login secret proven to
  reach a mode-600 curl config and nothing else — not argv, not the query string, not the script text
  the gate sends — and a missing `DEV_LOGIN_SECRET` failing by name rather than as a missing cookie;
  a presence guard on a denied name producing no finding while a real `NAME=value` still fires; all
  fourteen
  leak rules firing on their
  fixtures; zero findings on the benign fixture (git SHA, sha256 digest, md5, redaction markers, bare
  environment names, header *prose*, an `integrity sha512-` value and a content-hashed webpack asset);
  a redaction marker on a line failing to hide an unmasked DSN password elsewhere on it; entropy
  collateral counted separately; the `--dry-run` path against a synthetic worktree; and nine usage
  errors each rejected at the documented exit **2**. On a machine with no stack-capable binary the
  same run reports `SELFTEST skip` and exits **3**, and item 8 records that as `SKIPPED`.
- `gitleaks dir` over the whole tree with the repository's own pinned build
  (`scripts/install-gitleaks.sh`, 8.30.1): **no leaks found**. `gitleaks git` over this branch's
  commits: the same.
- `--dry-run` against a real platform worktree: correct `PLAN` lines, correct detection that the
  hosted reap is absent from this binary, and correct refusal of an invalid `--env-prefix`, a
  worktree path repeated under three spellings of the same directory, a worktree with no
  `repobox.workspace.yml`, an unknown `--phase` token, a `--binary` that is a directory, and an
  option given no value.
- `--phase 7` executed end to end against a real platform worktree: the adoption smoke passed, the
  pin identity check passed, the binary-versus-pin check correctly failed on a build that is not the
  pinned ref, and the leak scan over the run's own captured `agent-context` output found zero
  findings with one entropy collateral.
- `--phase 8` executed end to end: exit 0 with `LEAKS=0`. The self-test transcript it writes into the
  results directory is itself scanned, so the transcript may not contain a rule name in a position
  that rule matches.
- A planted credential-shaped string in a results directory drove the run to `FAIL` at exit 1, with
  the report naming rule, file and line and quoting nothing. A reconstructed `stack exec` argv
  capture — which contains the literal `x-dev-login-secret:` as part of a `printf` format string and
  no secret — produced zero findings.
- Items 2, 3, 5 and 6 executed against a stub binary on a synthetic worktree, to prove the mechanics
  the live run cannot be spent debugging: the primary environment name reaches every subsequent
  command; `--launch-if-needed` both launches and tears down; the in-sandbox auth lane runs when
  `exec` is present and names the refusal code when it is not; the disposal environment receives
  exactly one `stack down`; and a zero-orphan Modal audit reports `PASS`.
- The prune blast-radius guard was replayed against a realistic `stack prune --dry-run` stream
  carrying one selected and one rejected branch: it counts **1** and refuses the destructive step.

No phase of this gate has been executed live against Modal. The first live run is a separate,
orchestrated act.
