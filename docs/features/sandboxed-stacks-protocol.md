# Sandboxed stacks — execution protocol

**Status:** binding protocol for the sandboxed-stacks work packages
**Date:** 2026-08-09
**Design:** [`sandboxed-stacks.md`](sandboxed-stacks.md) · **Plan:** [`sandboxed-stacks-implementation.md`](sandboxed-stacks-implementation.md) · **Packages:** [`sandboxed-stacks-packages.json`](sandboxed-stacks-packages.json)

This document is the single, diffable place that tells every coding agent (Devin / Claude
Code / Codex) which package it owns, what it must read, what commands prove it done, and
what files it must not touch — so parallel agents never conflict and a reviewing agent can
verify acceptance mechanically before a human looks. It is derived from the plan's tracks
P0–P4 and AX (design §5); the binding per-package spec is
[`sandboxed-stacks-packages.json`](sandboxed-stacks-packages.json), whose `corrections[]`
override the drafted text.

## Package-state store

Package state lives in **GitHub issues on `abhirupghosh/repobox`**, not in this repository.
Each package is one issue; the seven track epics are parent issues; the issue **assignee is
the owner**; a PR moves state by closing its issue with `Closes #<n>`.

| # | Decision | Detail |
|---|---|---|
| D1 | **Package-state store = GitHub issues** (resolved 2026-08-09, user) | One issue per package under a track epic. Assignee = owner. `Closes #<n>` in the PR flips the state. No in-repo checkbox ledger exists. |

**Rationale for the chosen store.** The assignee field is the claim/lock that keeps two
agents off the same package; `Closes #<n>` makes state change atomically with the merge, with
no second file to keep in sync; parent epics group a whole track; and the issue thread is the
natural home for the start comment, the PR link, and the acceptance evidence.

**Rejected alternative — an in-repo markdown checkbox ledger** (`- [ ] AX-1 …` flipped to
`- [x]` in each PR). It is greppable and diffable, but it duplicates state the issues already
hold, forces a manual checkbox flip in every PR, and turns one hot file into a merge-conflict
magnet across parallel agents. The repo also has no work-tracking issue template today (only
`.github/ISSUE_TEMPLATE/bug.yml`), which was the original argument for a ledger; that argument
is void now that the issues themselves are the store.

**Epic and package issues** (state is read from these, never from this file). The authoritative
**package-id → issue-number map** is
[`sandboxed-stacks-issues.json`](sandboxed-stacks-issues.json): its `packages` object maps every
package id (P0-P4 **and** AX) to its `abhirupghosh/repobox` issue number, and its `epics` object
maps each track to its epic. Look a package up rather than hand-copying from the reader's-index
table below (which only spells out the AX row):

```sh
jq -r '.packages["P2-3"]' docs/features/sandboxed-stacks-issues.json   # -> 46
jq -r '.epics["P2"]'      docs/features/sandboxed-stacks-issues.json    # -> 14
```

Every tracking issue lives in `abhirupghosh/repobox`, regardless of which repo the package's
code PR targets (see **Branch and PR rules** for the cross-repo closing rule).

| Track | Epic | Package issues |
|---|---|---|
| P0 — spike + prerequisites | [#11](https://github.com/abhirupghosh/repobox/issues/11) | P0-1 … P0-8, incl. P0-7F |
| P1A — config + CLI | [#12](https://github.com/abhirupghosh/repobox/issues/12) | P1A-1 … P1A-7 |
| P1B — resolver + secrets | [#13](https://github.com/abhirupghosh/repobox/issues/13) | P1B-1 … P1B-12, incl. cross-repo P1B-11M [#146](https://github.com/abhirupghosh/repobox/issues/146), whose five-file manifest/launcher/locked-governance scope remains one M-sized package and one Neura PR; P1-EXIT later removes only launcher-dependent test coverage |
| P2 — branchable data | [#14](https://github.com/abhirupghosh/repobox/issues/14) | P2-1 … P2-9 |
| P3 — containers | [#15](https://github.com/abhirupghosh/repobox/issues/15) | P3-1 … P3-8, incl. P3-4A [#157](https://github.com/abhirupghosh/repobox/issues/157) |
| P4 — hosted + images | [#16](https://github.com/abhirupghosh/repobox/issues/16) | P4-1 … P4-8 |
| AX — agent experience + protocol | [#17](https://github.com/abhirupghosh/repobox/issues/17) | AX-1 [#18](https://github.com/abhirupghosh/repobox/issues/18) · AX-2 [#27](https://github.com/abhirupghosh/repobox/issues/27) · AX-3 [#28](https://github.com/abhirupghosh/repobox/issues/28) · AX-4 [#38](https://github.com/abhirupghosh/repobox/issues/38) · AX-5 [#55](https://github.com/abhirupghosh/repobox/issues/55) · AX-6 [#66](https://github.com/abhirupghosh/repobox/issues/66) · AX-7 [#68](https://github.com/abhirupghosh/repobox/issues/68) |

## Handoff template

This fenced block is the literal prompt handed to a Devin / Claude Code / Codex session. Fill
every field from the package's row in
[`sandboxed-stacks-packages.json`](sandboxed-stacks-packages.json); its `corrections[]`
override anything drafted below.

```text
PACKAGE ID
  <e.g. AX-3> — <one-line title>.
  Tracking issue: abhirupghosh/repobox#<n>  — look <n> up, do not guess:
    jq -r '.packages["<ID>"]' docs/features/sandboxed-stacks-issues.json
  ALL tracking issues live in abhirupghosh/repobox, even when the code PR targets another repo.

GOAL
  <the one paragraph from the package's goal — what "done" buys the plan>.

REPO + BRANCH
  Code repo: abhirupghosh/<repo from the package row's "repo" field —
    one of repobox | platform | neura-frontend>, base main.
  Branch: agent/stack-<lowercased-package-id>-<short-slug>
  (e.g. agent/stack-ax-3-stack-wire-types). One package = one branch = one PR.
  Closing the tracking issue (which is always in repobox) depends on the code repo:
    - code repo == repobox     -> PR body: Closes #<n>            (auto-closes on merge)
    - code repo != repobox     -> PR body: Closes abhirupghosh/repobox#<n>
                                  AND a human closes the issue MANUALLY on merge
                                  (cross-repo keywords do NOT auto-close). See Branch and PR rules.

READ FIRST   (repo-relative path — why, one per line)
  docs/features/sandboxed-stacks.md            — the verified design being executed.
  docs/features/sandboxed-stacks-protocol.md   — this protocol: rules, CI gates, fences.
  <path from the package's context[]>          — <the package's one-line why>.

CHANGES   (file — create|edit|delete — scope fence)
  <path>  create|edit|delete  <the section/function region you may touch>

ACCEPTANCE   (one shell command per line — expected observable result)
  <command>                                    # <expected: exit 0 / jq assertion / named test passes>

OUT OF SCOPE   (hard file/dir fence — belongs to another package)
  <path or glob>                               — owned by <package id>.

STOP CONDITIONS
  - If a listed file does not exist, stop and report on the issue — do not invent identifiers.
  - If acceptance cannot pass without editing an out-of-scope file, stop and report the
    conflict; do not resolve a fence collision unilaterally.
  - If you need a credential, permission, or resource you do not have, stop and report.
```

## Branch and PR rules

- **One package = one branch = one PR.** No package is split across PRs, and no PR carries two
  package ids.
- **Branch prefix `agent/`,** matching existing history on this repo
  (`agent/fix-import-pipeline-errors`, `agent/website-one-pager`). Stack packages use
  `agent/stack-<lowercased-package-id>-<short-slug>` (e.g.
  `agent/stack-ax-1-execution-protocol`).
- **PRs target `main`.** Never merge, never enable auto-merge, never force-push, never push to
  `main`. Human review is required.
- **The PR title starts with the package id** — `AX-1: <title>` — so a reviewer can map a PR to
  a package at a glance.
- **The PR body closes the package's tracking issue.** Every tracking issue lives in
  `abhirupghosh/repobox`, but code PRs may target `abhirupghosh/repobox`, `abhirupghosh/platform`,
  or `abhirupghosh/neura-frontend` — whichever the package row's `repo` field names. Because
  GitHub closing keywords do **not** work across repositories, the syntax depends on where the PR
  lives:
  - **Same-repo (repobox) packages:** put a bare **`Closes #<n>`** in the PR body. Merging the PR
    auto-closes the issue.
  - **Cross-repo packages (platform / neura-frontend):** put the fully-qualified
    **`Closes abhirupghosh/repobox#<n>`** in the PR body **and** close the issue **manually on
    merge**. The cross-repo reference only back-links the PR from the issue; it will **not**
    auto-close it, so a bare `Closes #<n>` here would either do nothing or close an unrelated
    issue `#<n>` in the code repo. Never rely on auto-close for a cross-repo package.

  Look `<n>` up in [`sandboxed-stacks-issues.json`](sandboxed-stacks-issues.json)
  (`jq -r '.packages["<ID>"]' docs/features/sandboxed-stacks-issues.json`) — never guess it. The
  body is written against
  [`.github/pull_request_template.md`](../../.github/pull_request_template.md): package id +
  issue link, acceptance evidence, out-of-scope fence checkbox, and the contract-impact checklist.

## CI gates

Job and step names below are copied verbatim from
[`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) and, for `macOS tests`,
[`.github/workflows/macos.yml`](../../.github/workflows/macos.yml). A reviewing agent greps for
these exact strings — do not paraphrase or invent gate names. Every gate must be green before human
review. `macOS tests` runs on a pull request only when the PR carries the `macos` label (it always
runs on pushes to `main`, weekly, and on manual dispatch); add the label when a change touches
platform-specific code.

**Jobs**

| Job (`name:`) | Recovery when red |
|---|---|
| Format, lint, test, and contracts | The `quality` job — fix whichever step below failed. |
| macOS tests | Reproduce the failing `cargo test --workspace --all-targets --locked` on macOS; platform-specific code needs a `cfg` guard or a portable fix. |
| Dependency audit | `rustsec/audit-check` flagged an advisory — update or patch the affected dependency in the Cargo lockfile. |
| Secret scan | Gitleaks matched a secret in history — rotate it, then redact/rewrite; never commit a live token. |

**Steps of the `quality` job**

| Step (`name:`) | Command it runs | Recovery when red |
|---|---|---|
| Check formatting | `cargo fmt --all -- --check` | Run `cargo fmt --all` and commit. |
| Lint | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | Fix every clippy warning; the gate treats warnings as errors. |
| Test | `cargo test --workspace --all-targets --locked` | Fix the failing test or the code under it; do not `#[ignore]` to pass. |
| Audit shell scripts | `shellcheck scripts/*.sh` | Resolve each shellcheck finding in the named script. |
| Audit help surface | `scripts/audit-help.sh` | Add the missing `--help` example or long-form help page for the changed command. |
| Regenerate public schemas | `scripts/generate-schemas.sh` | Run the generator so `docs/schemas` reflects the current wire types. |
| Reject schema drift | `git diff --exit-code -- docs/schemas` | Run `scripts/generate-schemas.sh` and commit the regenerated `docs/schemas`. |
| Check package manifests | `cargo package --workspace --locked --no-verify` | Fix crate metadata / add a new crate to the workspace members so every manifest packages cleanly. |

## Parallelism and file fences

**The rule:** two in-flight packages must have **disjoint primary-file sets**. Where a file is
unavoidably shared, a package may touch only the function-level or section-level sub-fence named
for it below; everything else in that file belongs to another owner. A fence conflict is
**reported on the issue, not resolved unilaterally** — the single-owner table in the plan (§3)
is binding, and `depends_on` serializes edits to a shared file so they never race.

| Hot file | Sub-fence | Owner(s) |
|---|---|---|
| `crates/repobox/src/app.rs` | schema registration | AX-3 |
| `crates/repobox/src/app.rs` | stack error → exit-code mapping | AX-4 |
| `crates/repobox/src/app.rs` | `agent_context()` workspace block | AX-5 |
| `crates/repobox/src/app.rs` | generated `neura.config.yaml` + `NEURA_CONFIG_PATH` | P1A-6 |
| `crates/repobox/src/app.rs` | reusable process extraction, Compose log-seam consumption, native-arm delegation, durable Native endpoint wiring, grouped supervisor integration | serialized P3-3 → P3-4 → P3-5 → P3-5A → P3-6; P3-3 must not move P1B-9's private stack supervisor, P3-5A adds only fresh-CLI Native reattachment, and P3-6 consumes it for one Compose group plus individual Native workloads |
| `crates/repobox-process/src/lib.rs` | object-safe destructive-cleanup extension plus secret-free identity/report types and durable Native control/log protocol | serialized registered packages P3-3 → P3-4 → P3-5 → P3-4A → P3-5A → P3-6; merged corrective PRs #134/#136 refine P3-4 but are not package IDs; P3-4A keeps cancellation/live cleanup out of core, P3-5A owns authenticated Native reconnection, and P3-6 consumes rather than extends that API |
| `crates/repobox-runtime-compose/src/driver.rs` | pre-start anonymous-volume rejection, secret-free normalized external-authority preparation, transient exact-invocation ownership labels, immutable-ID-bounded cleanup, preserved-volume residual report | serialized P3-1 → P3-2 → P3-4 → P3-4A → P3-6; P3-4A prepares schema-v1 exact external kind/name pairs plus canonical ownership-projection hash, P3-6 fsyncs it before start and retries only from it, P3-7's pure generator is unchanged, and mutable input or project/name/prefix-scoped authority is forbidden |
| `crates/repobox-runtime-compose/src/driver.rs` | cleanup-aware Compose start authorization | P3-4A removes/forbids `--remove-orphans` and equivalent broad pruning; after P3-6 fsyncs identity+authority, pre-start inspection allows only exact durable externals or complete current durable-identity tuples, while foreign/unlabeled same-project resources survive and block start with zero mutation |
| `crates/repobox/src/app.rs` + `stack.rs` | durable Compose cleanup authority in the P1B-9 lifecycle journal | P3-6 only after P3-4A; atomically fsync identity+secret-free authority before Docker start, preserve missing-authority legacy records fail-closed, and never persist resolver values or reconstruct exclusions from mutable manifest/generated input |
| `crates/repobox/src/app.rs` | `Command::Stack` remote list/prune route only; Xata-only + approval gates before credentials/provider activity | P2-7 after P3-3 → P3-4 → P3-5 → P2-5; every other stack/app surface excluded |
| `crates/repobox/src/app.rs` | workspace `--branch postgres` route only; resolve approval before all credential/provider/tooling/network/job activity, then use a narrow descriptor-plus-fresh-credential adapter behind the one shared typed Xata constructor | P2-9 after P2-7; a duplicate factory and all other app/process/runtime surfaces are excluded |
| `crates/repobox/src/cli.rs` | `stack` grammar (verbs + `--remote/--older-than/--hosted/--image`, `logs`, `restart`) | P1A-5 — later packages edit help text only |
| `crates/repobox/src/stamp.rs` | typed non-secret inspection of exactly one enumerated identity row | P2-7 after P2-5; P2-5 retains write/verify/runtime-role + runner-hardening ownership |
| `crates/repobox-core/src/provider.rs` | additive default-unsupported observed branch list/get, then one non-serialized read-only unresolved-create reconciliation observation carrying exact parent/config facts | P2-7 after P2-1 → P2-2 → P2-5; P2-9 after P2-7; existing methods/external implementers unchanged |
| `crates/repobox-provider-xata/src/client.rs` | Xata observed list/get using validated response time, then exact-name unresolved-create reconciliation mapping that preserves every candidate's immutable ID/name and parent/config facts | P2-7 after P2-2 → P2-5; P2-9 after P2-7; no mutation or unrelated client behavior change |
| `crates/repobox-core/src/jobs.rs` | additive `append_fsynced` for EnvironmentPrune file+directory durable checkpoints | P2-7; existing schema/kinds/append/callers unchanged |
| `crates/repobox-core/src/config.rs` | detection fix: optional `compose_service` under `Native` | P1A-1 (`WorkspaceConfig` lives in `workspace.rs`, **not** here) |
| `crates/repobox-core/src/workspace.rs` | strict backend-secret and explicit state-reachability schema extensions | P1A-3 creates; P1B-11 extends backend paths; P2-9 owns the Xata descriptor; P1B-12 owns topology and local-container fields; P4-4/P4-8 append after P1B-12 |
| `crates/repobox-core/src/workspace.rs` + committed workspace fixture | strict secret-free Xata branch descriptor then explicit state topology | serialized P1A-3 → P1B-11 → P2-9 → P1B-12; P2-9 is the Xata transition and P1B-12 is the topology transition |
| `crates/repobox-core/src/stack.rs` | wire types (`BindingMode`, `ModeSource`, `GuardCode`, `StackPlan`, `StackStatus`) | AX-3 — everyone else imports |
| `crates/repobox/src/secrets.rs` | secret materialization | serialized P1B-4 → P1B-10 → P1B-11; preserve unrelated source behavior |
| `crates/repobox/src/stack.rs` | resolver and runtime composition | serialized P1A-5 → P1A-6 → P1B-1 → P1B-2 → P1B-3 → P1B-7 → P1B-8 → P1B-9 → P1B-10 → P1B-11 → P2-7 |
| `crates/repobox/src/stack.rs` | workspace branch-lifecycle bridge | serialized after P2-7 by P2-9; route only through EnvironmentManager/P2-5/P2-6, no direct provider create/delete |
| `crates/repobox/src/stack.rs` | private explicit state-reachability closure | P1B-12 after P2-9 and before P3-6; preserve AX-3 wire types, traverse declared `consumes` edges only, validate reachable local recipes before secrets or runtime |
| `crates/repobox/src/environment.rs` + new `stack_branch_lifecycle.rs` | fsynced deterministic create intent before the provider call; narrowly bounded exact reconciliation of a lost response; immutable provider-ID/provenance create/resume/cleanup; mandatory fresh stamp/preflight before each handoff | P2-9 only; ambiguous/unjournaled targets fail closed and are never deleted; P2-5/P2-6 retain their gate implementations |
| `crates/repobox/tests/cli.rs` | stack CLI assertions | AX-3 — other test packages add their own `*.rs` (`contract_docs.rs`, `agent_context.rs`, `golden.rs`) |
| `docs/agent-contract.md` | error-code table format + drift test | AX-4 (append-only); P2-7 appends only its `stack list`/`stack prune` grammar rows, then AX-7 performs the final command-grammar/connection refresh after P2-7 |
| `scripts/generate-schemas.sh` loop + `contract_schemas()` | extend once; additions append behind it | AX-3 |
| Golden files (`crates/repobox/tests/golden/`) | single system | AX-6 creates; P2-9 is the narrow registered successor for only `golden.rs` and `stack_plan_branched_backend.json` provider calls |
| Committed workspace-manifest fixture | one copy; consumers reference it | serialized P1A-3 → P2-9 → P1B-12; P1B-12 owns only the explicit topology/container-field transition |
| `Cargo.toml` members + `release.yml` crate arrays | serialized | P2-2 → P3-3 → P3-5 → P4-2 |
| `docs/architecture.md` process/runtime crate rows and seams | serialized | P3-3 → P3-4 → P3-5 → P3-4A |

## Acceptance verification

"Done" is a command's exit code, not a judgment call. Before any package reaches human review, a
reviewing agent runs this protocol and records the result on the PR:

1. Check out the PR branch.
2. Run `scripts/verify-package.sh` (added by AX-2) — the eight `quality`-job gates as one
   command, kept in lockstep with `.github/workflows/ci.yml` by a drift test.
3. Run **each** `ACCEPTANCE` command from the package verbatim and capture its real exit code.
4. Paste every command and its exit code into the PR's **Acceptance evidence** block.
5. Confirm the out-of-scope fence held: `git diff --name-only origin/main...HEAD` lists only the
   package's declared files.

No package reaches human review until every acceptance command has been executed and its exit
code recorded. A command that does not exit `0` is a blocker, not a footnote.

## State and status updates

State lives in the GitHub issues (see **Package-state store**), and the workflow around a single
package is:

1. **Claim** — the package's issue is assigned to the owning agent (assignee = owner).
2. **Start** — the agent posts a start comment on the issue naming its branch.
3. **Ship** — the agent opens exactly one PR whose title starts with the package id and whose
   body closes the tracking issue per **Branch and PR rules**: a bare `Closes #<n>` for a repobox
   PR (auto-closes on merge), or `Closes abhirupghosh/repobox#<n>` **plus a manual issue close**
   for a cross-repo (platform / neura-frontend) PR, since cross-repo keywords do not auto-close.
4. **Report** — the agent posts a final comment linking the PR and its acceptance exit codes.

Remaining work is read from the issues, not from this repo:

```sh
gh issue list -R abhirupghosh/repobox --state open        # open packages + epics
gh issue list -R abhirupghosh/repobox --state open --assignee "" | wc -l   # unclaimed
```

This replaces the old in-repo idiom (`grep -c '^- \[ \]' <ledger>`): there is no ledger, so
there is nothing to grep and nothing to keep in sync — the issues are authoritative.
