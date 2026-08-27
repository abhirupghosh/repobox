# Repobox adoption standard

<!-- repobox-adoption-standard: 1.0.0 -->
<!-- repobox-ref: d5cad805b8e5e57f742d300f6177e34540e105ca -->
<!-- repobox-verified: 2026-08-27 -->

Every repo that repobox touches ships **one doc** telling contributors and coding agents how to
test a change with it. This file is the contract that doc must satisfy. It is deliberately short:
everything repo-specific belongs in the per-repo doc, not here.

Read time: under 10 minutes. Conformance is checkable by `grep` (see [Enforcement](#enforcement)).

---

## The artifact

One file per repo. Canonical name: **`TESTING-WITH-REPOBOX.md`**.

**Where it goes** — answer in order, first match wins:

| Question about the repo | If yes, the doc lives | Example |
|---|---|---|
| Does a committed manifest or docs CLI enumerate tracked docs? | in that regime's docs tree, registered in the same PR | `abhirupghosh/platform`: `docs/runbooks/testing-with-repobox.md`, registered in `.docs-pairs.yaml`, with an index row |
| Does a doc-touch gate define a doc surface by path regex? | inside that regex | `abhirupghosh/neura-frontend`: `docs/testing-with-repobox.md` — the repo root does **not** match `doc-drift-check.sh`'s `DOC_RE`, so a root-only doc is invisible to the pre-PR gate |
| Neither | at the repo root, canonical name | `abhirupghosh/neura-harness`: `TESTING-WITH-REPOBOX.md` |

**When the doc lives deeper than the root, the root gets a pointer file** named
`TESTING-WITH-REPOBOX.md` whose entire body is the stamp plus a link to the canonical path. Ten
lines maximum, no duplicated content. An agent that lands in an unfamiliar repo must find this
from `ls` alone.

**Every repo ships the doc, including repos repobox cannot run.** "repobox does not test this
repo; here is what does" is a valid and useful §1 verdict. Silence is not.

### The conforms-to stamp

Three lines, immediately after the H1 (after frontmatter, if the repo's regime requires it), in
both the canonical doc and the root pointer:

```
<!-- repobox-adoption-standard: 1.0.0 -->
<!-- repobox-ref: <40-char repobox commit the doc was verified against> -->
<!-- repobox-verified: YYYY-MM-DD -->
```

`repobox-ref` must equal the repo's committed repobox pin (§1). If the repo commits no pin, this
stamp *is* the pin and §1 must say so. Drift across the org is one command:

```sh
grep -rn 'repobox-adoption-standard:' --include='*TESTING-WITH-REPOBOX.md' --include='testing-with-repobox.md' .
```

---

## Required sections, in order

Seven H2 headings, numbered, verbatim. The numbers exist so that order is machine-checkable; do
not renumber, do not insert a section between them. Extra H2s may follow §7.

| # | Heading | Answers |
|---:|---|---|
| 1 | `## 1. What repobox can do for this repo today` | Can I use it at all, and how do I get a binary? |
| 2 | `## 2. You touched X → how you test it` | Which path applies to my diff? |
| 3 | `## 3. Commands and expected output` | What exactly do I run, and what should come back? |
| 4 | `## 4. Not yet: gated, stubbed, and broken` | What will refuse me, and where is that tracked? |
| 5 | `## 5. Secrets` | What credentials, from where, and what must never reach a transcript? |
| 6 | `## 6. Agent contract` | How does an agent discover and recover? |
| 7 | `## 7. Ownership and freshness` | Who owns this, and when does it go stale? |

### §1 — What repobox can do for this repo today

Opens with a **verdict line**, exactly one of:

- `repobox runs this repo's stack.` — the repo owns `repobox.workspace.yml`.
- `repobox runs this repo as a member of <other repo>'s workspace.` — another repo's manifest
  declares a member pointing here.
- `repobox does not run this repo.` — no manifest declares it.

Then the acquisition paragraph. Say the true thing: **repobox has zero tagged releases and zero
published packages; build-from-source at a pinned ref is the only path.** The doc must carry the
exact recipe — clone URL, `git checkout <40-char sha>`, the build command, and the resulting
binary path — not "install repobox". If the doc names a version string, it must also say that
version is not downloadable.

The **pinned-ref policy** is mandatory and has four parts: (a) pin a full 40-character SHA, never
a branch, never a tag; (b) name the single committed file that holds the pin, or declare the
doc's own stamp as the pin; (c) name who bumps it; (d) state that a bump re-opens §3 (every
command re-run, `repobox-verified` re-dated, in the bump PR).

Fails review if: it says "install repobox" without a recipe; it presents a version number as
installable; it claims a capability that §4 also lists.

### §2 — You touched X → how you test it

A decision table keyed on the repo's **real** directory layout — every top-level package, app, or
crate the repo's own manifest declares, no invented groupings:

| Column | Rule |
|---|---|
| `You changed` | one row per package/dir; enumerate from `pyproject.toml` workspace members, `package.json` workspaces, `Cargo.toml` members, etc. |
| `Primary test path` | the repo's existing command, verbatim and runnable |
| `repobox` | closed vocabulary: `required`, `optional — <what it adds>`, `not the tool — <what to use>` |
| `Why` | one clause, no hedging |

repobox is **one column among the repo's existing paths, never the only one**. At least one row
must read `not the tool`. If every row says `required`, the table is wrong — pure-unit changes do
not need a stack.

Fails review if: a top-level package is missing; a `repobox` cell says "yes" without naming a
command; the repo's own test commands are absent.

### §3 — Commands and expected output

repobox is JSON-first and agents consume envelopes, so every block is written for a machine
reader:

- `--json --no-input` on anything an agent runs; add `--dry-run` before anything that mutates.
- Anchor to the workspace with `--repo <absolute path>` rather than relying on the current
  directory. Manifest discovery walks *upward* only, so a sibling member repo never finds it.
- Follow every block with the **shape**, not a payload dump: the envelope keys, the JSONL event
  names for streams, and the exit code.
- Immediate commands emit one envelope: `{"schema_version", "command", "data"}`. Errors emit
  `{"schema_version", "error": {"kind", "code", "message", "suggestion"}}`. Streams emit JSONL
  whose events carry `{schema_version, event, sequence, timestamp, data}` and terminate on
  `event: "result"`.

**The first command in every repo doc is discovery**, because it is the only one that works
identically in a repo with a manifest and one without:

```sh
REPOBOX_NO_UPDATE_CHECK=1 /abs/path/to/repobox agent-context --json --no-input --repo /abs/path/to/workspace
```

Exit 0, one envelope, `data` carrying `commands`, `contract`, `recommended_sequence`,
`environment_variables`, and `workspace`. In a repo with no discoverable manifest every other
`stack` verb answers `workspace_manifest_not_found` at exit 3 instead — which is itself worth
documenting, because manifest discovery only walks upward.

One mandatory **dated expectation table**. Observed values, ranges not point values, and at least
one narrow-reading caveat so a reader does not hunt normal variance. Format:

| Command | Exit | Emits | Observed (YYYY-MM-DD, ref `abc1234`) |
|---|---:|---|---|

Fails review if: any block omits its exit code; a command that was not executed carries no marker
(see [T1](#truthfulness-rules)).

### §4 — Not yet: gated, stubbed, and broken

A table of what the tool will refuse, so the doc never promises what the binary declines:

| What people ask for | What actually happens | Tracked as |
|---|---|---|

Every row carries an issue link, or the literal string `no issue — do not promise this`. Seed
rows, all verified against `d5cad80` on 2026-08-27 — include the ones that apply:

- bare `repobox stack list` → `{"code":"stack_not_implemented", ...}`, exit 1, suggestion
  "lifecycle verbs land in P1B-9" (`crates/repobox/src/stack.rs:8529`). `stack list --remote` is
  implemented and is a different command.
- `--hosted <binding>` → P4, deferred; there is no hosted runtime adapter, and today it fails
  with a confusing `unknown_template_reference` on `{url}` rather than a clean refusal
  (repobox#25/#61/#65).
- `--share tailscale` → parses, appears in `stack up --help` EXAMPLES, and is then ignored:
  `ShareMode` is declared at `crates/repobox/src/cli.rs:361` and read nowhere else.
- `--image <binding>` → `image_reference_incomplete` unless the binding declares an image block.
- Neura fullstack: `off.tier_override.storage` is written to a key the app does not read, so
  the api cannot boot without a bucket (repobox#222).
- The nightly sandbox reaper is variable-gated off in `abhirupghosh/platform`; scheduled runs are
  skipped and would still be dry-run.

Fails review if: any capability named in §1–§3 also appears here.

### §5 — Secrets

Rules, all mandatory:

- **Infisical is the only source.** No `.env` with real values, no pasted credential, no
  `gh secret set` from a doc procedure.
- **Never echo a value.** No `echo "$VAR"`, no `cat` of a bundle or launch record, no `--json`
  dump of a credential-bearing artifact into a transcript. Presence checks use command
  substitution and discard the value.
- **Never in argv.** Credentials reach repobox through the environment or the credential store.
- **Presence checks are canary checks**, not length checks: exit code *and* non-empty *and* no
  ESC/ANSI bytes *and* shape-valid. An expired Infisical session prints a login TUI and still
  exits 0, so a byte count reads chrome as a present secret.
- **Name the two Xata credential paths and which commands need which.** They are different
  mechanisms and confusing them produces an unhelpful error:

| Path | Variable | Read by | Failure when absent |
|---|---|---|---|
| Credential store (env, else keyring/0600 file) | `REPOBOX_XATA_API_KEY`, fallback `XATA_API_KEY` | `stack list --remote`, `stack prune` | `xata_api_key_missing`, exit 4 |
| Infisical tooling bundle `preprod:/repobox` | `XATA_ORG_API_KEY` | `stack up --branch postgres` | `secret_bundle_failed`, exit 1 |

The doc names paths and **key names only**. A URL, token, connection string, or login link in a
per-repo doc is a defect regardless of whether it still works.

### §6 — Agent contract

Short, and mostly links — repobox's own tables are test-pinned and a copy drifts.

- **Discovery**: `repobox agent-context --json --no-input`. Never scrape `--help`. The payload
  carries the command manifest, `contract`, `recommended_sequence`, `database_connection`,
  `environment_variables` (each tagged `secret: true|false`), and `workspace`.
- **Recovery is the `suggestion` field.** Branch on exit code plus `error.code`, then execute
  `error.suggestion` — every stack error carries a non-empty one with a concrete command or flag.
  Do not invent a recovery.
- **Exit codes** are repobox's, stable, and 0–6. Link
  [`docs/agent-contract.md`](agent-contract.md); do not restate the table. Never retry a `2`
  unchanged; never blind-retry a `4` or `6`.
- **Precedence**: environment is flag > `REPOBOX_ENV` > current git branch; stack modes are
  flag > env > guard > manifest. A guard override always surfaces as `mode_source: "guard"` and is
  never applied silently.
- **Streams**: stdout is data, stderr is diagnostics; a long-running command is not finished until
  `event: "result"`.

Fails review if: the doc restates repobox's error-code or exit-code table instead of linking it.

### §7 — Ownership and freshness

- A named owner (person or team handle) and a review cadence.
- **The staleness rule is tied to the repobox pin**: the doc is stale the moment the repo's
  committed repobox ref changes. The bump PR re-runs §3, updates `repobox-ref` and
  `repobox-verified`, and re-earns §1's verdict line — in that PR, not a follow-up.
- Independent of pins, a `repobox-verified` date older than 90 days makes the doc stale.
- **When you cannot re-verify a claim, move it to §4 with an issue link.** Do not leave it in
  §1–§3 with a hedge, and do not delete it silently.

---

## Truthfulness rules

These are the rules with teeth. A per-repo doc that breaks one is wrong even if it reads well.

- **T1 — Executed or marked.** Every command block was executed against the ref in the stamp, or
  it carries the literal line `> UNTESTED against <short-ref> — <why>` directly above it. There is
  no third state. "It should work" is T1's failure mode.
- **T2 — Capability claims cite source.** A claim about what repobox does cites
  `repobox@<40-sha>:<path>:<line>` or a committed schema under `docs/schemas/`. A claim sourced
  only from a README, a CHANGELOG, or another repo's doc is not cited.
- **T3 — repobox wins.** When a per-repo doc and repobox's committed schemas or
  [`agent-contract.md`](agent-contract.md) disagree, repobox is right by definition. Fix the doc
  in the same PR or delete the claim; never "document the discrepancy".
- **T4 — No futures outside §4.** §1–§3 are present tense about the pinned ref. Anything planned,
  deferred, or half-landed lives in §4 with a link.
- **T5 — repobox is never the only path.** §2 always shows the repo's existing test paths beside
  it. A doc that reads as though repobox replaced the test suite is a false claim about the repo.

---

## Enforcement

Wire the strongest native check the repo already has, **and** the plain-bash smoke below. The
smoke is the floor, not the ceiling.

| Repo | Strongest available check | What to wire |
|---|---|---|
| `abhirupghosh/platform` | `neura-admin docs check` over `.docs-pairs.yaml` | Register the MD/HTML pair and add the runbook index row in the same PR; run `uv run --no-sync --package neura-cli-admin neura-admin docs check --format json` before opening the PR |
| `abhirupghosh/neura-frontend` | the pre-PR doc-touch gate (`.claude/hooks/doc-drift-check.sh`) | Put the doc under `docs/` so it matches `DOC_RE`; a repobox-surface change then cannot ship without a doc touch |
| `abhirupghosh/neura-harness` | `AGENTS.md` "Validation" block | Add the doc's smoke line to that block so it runs with the repo's canonical validation |
| `abhirupghosh/repobox` | cargo tests (`documented_examples.rs`, `contract_docs.rs`) | Any manifest or contract table documented here must parse/diff against the code, not a copy of it |
| Any other repo | — | the smoke below, in CI or in the repo's pre-PR script |

The smoke — checks the stamp and the section order, and nothing that needs a repobox binary:

```sh
doc="${1:-TESTING-WITH-REPOBOX.md}"; status=0
grep -Eq '^<!-- repobox-adoption-standard: [0-9]+\.[0-9]+\.[0-9]+ -->$' "$doc" || { echo "FAIL: no conforms-to stamp"; status=1; }
grep -Eq '^<!-- repobox-ref: [0-9a-f]{40} -->$'                          "$doc" || { echo "FAIL: no 40-char repobox ref"; status=1; }
grep -Eq '^<!-- repobox-verified: [0-9]{4}-[0-9]{2}-[0-9]{2} -->$'       "$doc" || { echo "FAIL: no verified date"; status=1; }
diff <(grep -Eo '^## [1-7]\.' "$doc") <(printf '## %d.\n' 1 2 3 4 5 6 7) >/dev/null || { echo "FAIL: sections missing or out of order"; status=1; }
[ "$status" -eq 0 ] && echo "OK: $doc conforms"; exit "$status"
```

Expected: `OK: <doc> conforms`, exit 0. Executed 2026-08-27 against a conforming fixture and
against a doc with §5 removed (exit 1, "sections missing or out of order").

---

## Style

Borrowed from the modal-sandbox skill, which earned these the hard way.

- **Fresh-shell discipline.** Every agent tool call is a fresh shell; nothing `export`ed survives
  it. Credential export and the command that needs it go in **one** call — canonically
  `infisical run --env=<env> --path=<path> -- <command>`. Never `export` in one block and consume
  it in the next. Persist handles (binary path, workspace path) to a file and re-read them.
- **Expectation tables carry observed numbers**, a date, the ref, and ranges — plus a caveat row
  telling the reader which slow or empty result is normal. Point values invite false hunts.
- **A rationalization table is mandatory** in every per-repo doc: `Rationalization | Why it's
  wrong | What to do instead`, minimum four rows. Without it, the next agent talks itself past the
  check. Seed rows every repo doc should carry:

| Rationalization | Why it's wrong | What to do instead |
|---|---|---|
| "`repobox` is on my PATH, so I have `stack`." | The installed 0.1.0 binary predates the whole subtree and answers `unrecognized subcommand 'stack'`. | Build from the pinned ref and invoke that path explicitly. |
| "The command exited 0, so the stack is up." | A bare `stack up` on an all-shared manifest resolves, prints a plan, starts nothing, and exits 0. | Confirm with `stack status --json`; `stack_not_running` means nothing is running. |
| "I'll skip `--dry-run`, it's just a read." | `--branch` creates a real provider branch and a real credential handoff. | Dry-run first; read `provider_calls` before adding `--yes`. |
| "The docs are stale, I'll trust the README." | repobox's README lagged the stacks surface by an entire wave. | Trust the committed schemas and `agent-contract.md` (T3). |
| "No issue link handy; I'll just describe the limitation." | An unlinked limitation cannot be closed and reappears as a promise. | Link the issue, or write `no issue — do not promise this`. |

- Second person, ≤4 sentences per paragraph, no future tense outside §4.

---

## Versioning

This standard carries its own semver, embedded by every per-repo doc as the
`repobox-adoption-standard` stamp.

| Bump | When | Consumer obligation |
|---|---|---|
| MAJOR | a required section is added, removed, or reordered; the stamp format changes | every per-repo doc must be revised before its next merge |
| MINOR | a new requirement lands inside an existing section | satisfy it at the next `repobox-ref` bump |
| PATCH | wording, examples, links | none |

Current version: **1.0.0**. Bump it in this file's stamp in the same PR as the change, so
`grep -rn 'repobox-adoption-standard:'` across the org shows exactly which docs predate it.
