# Repobox adoption standard

<!-- repobox-adoption-standard: 1.2.0 -->
<!-- repobox-ref: d5cad805b8e5e57f742d300f6177e34540e105ca -->
<!-- repobox-verified: 2026-08-27 -->

Every repo repobox touches ships **one doc** telling contributors and coding agents how to test a
change with it. This file is the contract that doc satisfies. Everything repo-specific belongs in
the per-repo doc, not here.

About 3,000 words — roughly a 12-minute read, of which the eight section rules are the half you
need before writing. Conformance is checkable by `grep` (see [Enforcement](#enforcement)).

---

## The artifact

One file per repo, canonically **`TESTING-WITH-REPOBOX.md`**. Where it goes — first match wins:

| Question about the repo | If yes, the doc lives | Registered by |
|---|---|---|
| A manifest or docs CLI enumerates tracked docs? | where that regime's filing rule puts a capability guide — never at a path the rule rejects | that regime's registry plus its index row, same PR |
| A doc-touch gate defines a doc surface by path regex? | inside that regex, plus a root pointer | the path itself |
| Neither | the repo root, canonical name | nothing further |

**A regime can refuse this doc. Fix that in the adoption PR; do not route around it.**
`abhirupghosh/platform` is the live case: `docs/CLAUDE.md:108` calls loose files under `docs/`
misfilings, its Filing Rules table has no how-to row, and `docs/runbooks/CLAUDE.md:125` makes a
runbook symptom-first — which a capability guide is not. Adoption there adds a `how-to` section to
`.docs-pairs.yaml` plus a filing-table row, then files under it. Not as a runbook, not at the root.

**Root pointer — only for the path-regex case.** Ten lines at the root: the stamp and a link, so an
agent finds it from `ls`. The pointer file is `TESTING-WITH-REPOBOX.md` at the repo root — the
canonical name, which the canonical doc has surrendered to it. So in this case the smoke must be
invoked with the canonical doc's path as its argument: the bare default (`${1:-TESTING-WITH-REPOBOX.md}`,
see [Enforcement](#enforcement)) hits the pointer, which carries the stamp but no numbered sections.
A repo whose regime owns a docs tree gets **none**; its index row is the
discovery surface, and a pointer there would need a registered pair
(`apps/cli-admin/src/cli_admin/commands/docs.py:579` fails a pair unless both files exist) with an
HTML twin and full metadata. Not a ten-line file.

**Every repo ships the doc, including repos repobox cannot run.** "repobox does not test this repo;
here is what does" is a valid §1 verdict. Silence is not.

### The conforms-to stamp

Three lines after the H1 (after frontmatter, if the regime requires it), in the canonical doc and
the root pointer:

```
<!-- repobox-adoption-standard: 1.2.0 -->
<!-- repobox-ref: <40-char repobox commit the doc was verified against> -->
<!-- repobox-verified: YYYY-MM-DD -->
```

`repobox-ref` must equal the repo's committed pin (§1). Drift across the org is one
`grep -rn 'repobox-adoption-standard:'`.

---

## Required sections, in order

Eight H2 headings, numbered, heading text copied literally, so order is machine-checkable. Do not
renumber or insert between them; extra H2s may follow §8.

| # | Heading | Answers |
|---:|---|---|
| 1 | `## 1. What repobox can do for this repo today` | Can I use it, and how do I get a binary? |
| 2 | `## 2. What you changed and how to test it` | Which path applies to my diff? |
| 3 | `## 3. Commands and expected output` | What do I run, and what comes back? |
| 4 | `## 4. Not yet: gated, stubbed, and broken` | What refuses me, and where is it tracked? |
| 5 | `## 5. Secrets` | Which credentials, from where, and what must never be echoed? |
| 6 | `## 6. Agent contract` | How does an agent discover and recover? |
| 7 | `## 7. Ownership and freshness` | Who owns this, and when is it stale? |
| 8 | `## 8. Rationalizations` | Which excuse is about to talk me past the check? |

**Relief when §1's verdict is `repobox does not run this repo.`** §3 and §5 collapse to one line
each (`none — repobox runs no command here`; `none`, or the fuller
`none — repobox reads no credential here; the repo's own credential lanes are in §2`), §4 to why no
manifest declares the repo, and every §2 `repobox` cell reads `not the tool`. All eight headings
still exist, in order. This is the `abhirupghosh/neura-harness` case: `grep -rn repobox` there
returns nothing.

**One hazard is specific to relief-clause repos.** `config_not_found`'s suggestion is `repobox init`,
which would write a `.repobox.yml` into a repo that has deliberately refused one. §6 tells agents to
execute `error.suggestion`; here they must not, and the per-repo doc's §6 has to say so by name.

### §1 — What repobox can do for this repo today

Opens with a **verdict line**, exactly one of:

- `repobox runs this repo's stack.` — the repo owns `repobox.workspace.yml`.
- `repobox runs this repo as a member of <other repo>'s workspace.` — another manifest declares a
  member pointing here.
- `repobox does not run this repo.` — no manifest declares it.

Then acquisition. **The tagged path is the GitHub Release** via
[`scripts/install.sh`](../scripts/install.sh) (private repo: `GH_TOKEN` / `GITHUB_TOKEN`, never
printed). crates.io and Homebrew are optional and may still be absent. Carry the recipe — clone
URL or install command, tag or SHA, binary path. `repobox --version` embeds the compile-time git
SHA, so a PATH binary can be checked against `.repobox-pin`. Not `cargo install` from crates.io
unless that crate actually exists (§8, row 1).

The **pinned-ref policy**: the adoption PR commits `.repobox-pin`, one 40-character SHA, never a
branch or tag; name who bumps it; state that a bump re-opens §3 in the bump PR. The stamp's
`repobox-ref` equals that file. The doc's own stamp may **not** serve as the pin — that makes §7's
staleness rule circular. **Every adopting repo commits its own `.repobox-pin`, members included** — a
member repo's pin must *equal* the workspace owner's, and the member's bump PR follows the owner's.
Two repos in one workspace on two repobox builds is the drift the pin exists to prevent.

Fails review if: no recipe; a version number presented as installable; no committed `.repobox-pin`;
a capability §4 also lists.

### §2 — What you changed and how to test it

A decision table keyed on the repo's **real** layout — every top-level package its own manifest
declares, no invented groupings. Columns: `You changed` (one row per package), `Primary test path`
(the repo's existing command, verbatim and runnable), `repobox` (closed vocabulary: `required` /
`optional — <what it adds>` / `not the tool — <what to use>`), and `Why` (one clause). At least one
row reads `not the tool`; if every row says `required` the table is wrong, since pure-unit changes
need no stack (T5).

Fails review if: a top-level package is missing; a `repobox` cell says "yes" without a command; the
repo's own test commands are absent.

### §3 — Commands and expected output

repobox is JSON-first, so every block is written for a machine reader:

- `--json --no-input` on anything an agent runs; `--dry-run` before anything that mutates.
- Anchor with `--repo <absolute path>`. Manifest discovery walks *upward* only, so a sibling member
  repo never finds it. `--repo "$(pwd)"` satisfies this — it expands to an absolute path — when the
  block is run from the workspace root.
- Follow every block with the **shape** — envelope keys, JSONL event names, exit code — taken from
  the pinned `agent-contract.md` (§6), never hand-copied.
- **Manifest prerequisites belong here, not §4.** A flag that ships but stays inert until the
  manifest declares something is a configuration error, not a gate: `--image api` against a binding
  with no `image:` block answers `image_reference_incomplete` at exit 2, the class of
  `unknown_binding`.

**The first command is discovery** — the only one that behaves identically with and without a
manifest:

```sh
REPOBOX_NO_UPDATE_CHECK=1 /abs/path/to/repobox agent-context --json --no-input --repo /abs/path/to/workspace
```

Exit 0, one envelope, payload as in §6. Document the no-manifest case too, because the answers
differ and §6 tells agents to branch on `error.code`:

| Command | With no manifest | Exit |
|---|---|---:|
| `stack up/down/status/url/logs/restart/exec`, bare `stack list` | `workspace_manifest_not_found` | 3 |
| `stack list --remote`, `stack prune` *once past the gate* (`--yes` or `--dry-run`) | resolve a *remote registry*, falling back to `.repobox.yml` (`crates/repobox/src/app.rs:154-157`): with neither file, `config_not_found` suggesting `repobox init`, routing the agent onto the v0.1 environments surface. With a `.repobox.yml` present they operate on the project registry and never mention the manifest. | 3 |
| bare `stack prune` (no `--yes`, no `--dry-run`) | `confirmation_required` — the confirmation gate fires **before** any config resolution, so this answer is identical with and without a manifest. The split is three-way, not two-way: a bare prune never reaches the row above. | 2 |

One mandatory **dated expectation table** — command, exit, emits, observed values with a date and
short ref. Ranges, not point values, plus one caveat naming the slow or empty result that is
normal, so a reader does not hunt variance.

Fails review if: a block omits its exit code; an unexecuted command carries no
[T1](#truthfulness-rules) marker.

### §4 — Not yet: gated, stubbed, and broken

What the tool refuses, so the doc never promises what the binary declines. Every row carries an
issue link or the literal `no issue — do not promise this`; an empty `Tracked as` fails review.
Seed rows, verified against `d5cad80` on 2026-08-27:

| What people ask for | What actually happens | Tracked as |
|---|---|---|
| bare `repobox stack list` **in a manifest-present workspace** | `stack_not_implemented`, exit 1, suggestion "lifecycle verbs land in P1B-9" (`crates/repobox/src/stack.rs:8545`). With **no** manifest the load runs first, so the answer is `workspace_manifest_not_found` at exit 3 instead — §3's no-manifest table, not this row. `stack list --remote` is a different, implemented command. | `no issue — do not promise this` |
| `--hosted <binding>` | P4, deferred; no hosted runtime adapter, and today it fails with a confusing `unknown_template_reference` on `{url}` rather than a clean refusal | repobox#25, #61, #65 |
| `--share tailscale` | parses, appears in `stack up --help` EXAMPLES, then is ignored: `ShareMode` is declared at `crates/repobox/src/cli.rs:365` and read nowhere else | `no issue — do not promise this` |
| a nightly reaper for expired sandbox branches | variable-gated off in `abhirupghosh/platform`; scheduled runs are skipped and would still be dry-run | repobox#58 |
| `off.tier_override.storage` suppressing storage validation (Neura fullstack) | writes root-level `storage.tier` while the app reads `infrastructure.storage.tier`, so it is silently inert — dropped, not misapplied. An off blob boots anyway: platform#704 made `S3_ENDPOINT_URL` optional. | repobox#222 |

Fails review if: a capability named in §1–§3 also appears here; a shipped-but-unconfigured flag is
filed here instead of §3.

### §5 — Secrets

- **Infisical is the only source.** No `.env` with real values, no pasted credential, no
  `gh secret set` from a doc procedure.
- **Never echo a value.** No `echo "$VAR"`, no `cat` of a bundle, no `--json` dump of a
  credential-bearing artifact. Presence checks discard the value.
- **Never in argv.** Credentials arrive by environment or credential store. Every agent tool call is
  a fresh shell, so export and use go in **one** call — canonically
  `infisical run --env=<env> --path=<path> -- <command>`.
- **Presence checks are canary checks**, not length checks: exit code *and* non-empty *and* no
  ESC/ANSI bytes *and* shape-valid. An expired Infisical session prints a login TUI and exits 0, so
  a byte count reads chrome as a present secret.
- **Name both Xata credential paths and every key each supplies.** They are different mechanisms,
  and a bundle listed with one of its two required keys fails at the second:

| Path | Variables | Read by | Failure when absent |
|---|---|---|---|
| Credential store (env, else keyring/0600 file) | `REPOBOX_XATA_API_KEY`, fallback `XATA_API_KEY` | `stack list --remote`, `stack prune` | `xata_api_key_missing`, exit 4 |
| Infisical bundle `preprod:/repobox` | `XATA_ORG_API_KEY` **and** `REPOBOX_WORKSPACE_MASTER_KEY` (`crates/repobox/src/stack.rs:639`) | `stack up --branch postgres` | `secret_bundle_failed`, exit 1; a missing master key reports "REPOBOX_WORKSPACE_MASTER_KEY is absent from preprod:/repobox and the local cache" |

Name paths and **key names only**. A URL, token, connection string, or login link in a per-repo doc
is a defect regardless of whether it still works.

### §6 — Agent contract

Short, and mostly links — repobox's tables are test-pinned and a copy drifts.

- **Discovery**: `repobox agent-context --json --no-input`. Never scrape `--help`. The payload
  carries the command manifest, `contract`, `recommended_sequence`, `database_connection`,
  `environment_variables` (each tagged `secret: true|false`), and `workspace`.
- **Recovery is the `suggestion` field.** Branch on exit code plus `error.code`, then execute
  `error.suggestion` — every stack error carries a non-empty one naming a concrete command or flag.
  Do not invent a recovery. Never retry a `2` unchanged; never blind-retry a `4` or `6`.
- **Link, do not copy.** Exit codes (stable, 0–6), precedence, and stream semantics live in
  `agent-contract.md`. Link the **pinned permalink**
  `https://github.com/abhirupghosh/repobox/blob/<repobox-ref>/docs/agent-contract.md`, same SHA as
  the stamp. A relative link resolves only inside the repobox repo; copied elsewhere it 404s, on
  exactly the question this section answers.

Fails review if: the doc restates repobox's error-code or exit-code table, or links it relatively.

### §7 — Ownership and freshness

- A named owner (person or team handle) and a review cadence.
- **Link the governing authority** — the ADR or project spec deciding the behavior described
  (`abhirupghosh/platform`: `docs/decisions/0055-repobox-implements-sandbox-phase-1.md`). Where the
  two disagree, the decision wins and the doc is wrong.
- **Staleness is tied to `.repobox-pin`**: the doc is stale the moment that SHA changes. The bump PR
  re-runs §3, updates both stamp dates, and re-earns §1's verdict — in that PR, not a follow-up.
  Under the relief clause §3 is one line, so "the bump PR re-runs §3" reads: **re-runs §1's
  executable blocks and re-earns §1's verdict against the workspace owner's manifest.**
- Independent of pins, a `repobox-verified` older than 90 days is stale. The smoke asserts this, so
  it fails a check rather than a convention.
- **A claim you cannot re-verify moves to §4 with an issue link.** Do not hedge it in §1–§3, and do
  not delete it silently.

### §8 — Rationalizations

A table — `Rationalization | Why it's wrong | What to do instead` — minimum four rows. A required
section, not a style note, because it is the part that survives contact with a hurried agent.

| Rationalization | Why it's wrong | What to do instead |
|---|---|---|
| "`repobox` is on my PATH, so I have `stack`." | A stale 0.1.0 on PATH predates `stack` and answers `unrecognized subcommand 'stack'`. Current binaries report `0.2.0 (<git sha>)`; if `--version` does not match `.repobox-pin`, it is the wrong binary. | Install or build the pinned ref; invoke that path. |
| "It exited 0, so the stack is up." | A bare `stack up` on an all-shared manifest resolves, prints a plan, starts nothing, exits 0. | Confirm with `stack status --json`; `stack_not_running` means nothing runs. |
| "I'll skip `--dry-run`, it's just a read." | `--branch` creates a real provider branch and credential handoff. | Dry-run first; read `provider_calls` before adding `--yes`. |
| "No issue link handy; I'll just describe it." | An unlinked limitation cannot be closed and reappears as a promise. | Link the issue, or write `no issue — do not promise this`. |

---

## Truthfulness rules

A per-repo doc that breaks one is wrong even if it reads well.

- **T1 — Executed or marked.** Every command block was executed against the stamped ref, or carries
  the literal line `> UNTESTED against <short-ref> — <why>` directly above it. No third state. T1
  scopes to **evidence blocks** — any block documenting output, exit codes, or observed behavior. A
  pure syntax illustration that asserts no output is exempt, and must not show output; the moment it
  does, it is evidence and T1 applies.
- **T2 — Claims cite a resolvable source.** A claim about what repobox does cites the pinned
  permalink `https://github.com/abhirupghosh/repobox/blob/<repobox-ref>/<path>#L<line>`, same SHA as
  the stamp, or a committed schema under `docs/schemas/`. Line numbers are stable under a 40-char
  pin, so this resolves from any repo at no cost. A bare `path:line`, a README, or another repo's
  doc is not a citation *for a claim about repobox*. A claim about the **consuming** repo's own
  files is the other case: cite the bare `path:line` within that repo, where it resolves.
- **T3 — repobox wins.** Where a per-repo doc and repobox's committed schemas or pinned
  `agent-contract.md` disagree, repobox is right by definition. Fix the doc in the same PR or delete
  the claim; never "document the discrepancy".
- **T4 — No futures outside §4.** §1–§3 are present tense about the pinned ref.
- **T5 — repobox is never the only path.** §2 always shows the repo's existing test paths beside it.

---

## Enforcement

Wire the smoke below in CI, **and** the strongest native check the repo already has. Where nothing
binds, the row says so rather than naming a check that does not run.

| Repo | What binds | What to wire |
|---|---|---|
| `abhirupghosh/platform` | `neura-admin docs check` over `.docs-pairs.yaml` | the `how-to` section, MD/HTML pair, and index row — same PR; run `neura-admin docs check --format json` before opening it |
| `abhirupghosh/neura-frontend` | nothing yet | the smoke, in CI |
| `abhirupghosh/neura-harness` | `.github/workflows/tests.yml` | an `Adoption-standard smoke` step there, mirrored into the `AGENTS.md` "Validation" block for readers |
| `abhirupghosh/repobox` | the smoke, plus hand verification each ref bump | nothing further |
| Any other repo | the smoke | in CI or the repo's pre-PR script |

Three rows are negative results, each load-bearing:

- **frontend**: `.claude/hooks/doc-drift-check.sh` cannot enforce this doc. `DOC_RE` (line 111) is
  the *satisfying* side, so filing under `docs/` only makes a touch count; the triggering `ARCH_RE`
  (line 108) names no repobox path; `PRE_PR_ALLOW_DOC_DRIFT` overrides the gate; and it runs only in
  a Claude Code session, while `ci.yml` sets `paths-ignore: ["docs/**", "**/*.md"]`. Adding repobox
  surfaces to `ARCH_RE` is a separate change.
- **harness**: the `AGENTS.md` "Validation" block is prose that `tests.yml` re-lists independently.
  Nothing parses it, so a line added there runs only if a human reads it.
- **repobox**: `documented_examples.rs` reads `docs/configuration.md`, `docs/stack-quickstart.md`,
  and `docs/features/sandboxed-stacks.md`; `contract_docs.rs` reads only `docs/agent-contract.md`.
  Neither opens this standard, and a doc with no fenced manifest panics the first
  (`crates/repobox/tests/documented_examples.rs:81`), so it cannot simply be listed there.

The smoke checks the stamp, its age, and section order; it needs no repobox binary. POSIX shell — do
not "fix" it by adding process substitution:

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

Expected `OK: <doc> conforms`, exit 0. Executed 2026-08-27 under `sh`, `bash`, `dash`, and `zsh`
against a conforming fixture (0), one with §5 removed (1), one stamped 2026-01-01 (1, "over 90 days
old"), one with the ref line removed (1), one with no verified date (1), one quoting a second
literal stamp line (0 — the `head -1` is what keeps that a pass rather than a numeric test error),
one stamped 2026-02-30 (1, "not a real calendar date"), one stamped today (0), one stamped tomorrow
(1, "is in the future"), and one stamped a year ahead (1, same). A leap-day fixture, 2024-02-29,
fails only as "over 90 days old" — never "not a real calendar date" — which is the point: the
calendar check accepts it. No leap day falls inside the 90-day window today, so that message is the
strongest available proof the check does not reject one.

The `| head -1` on `verified=` is load-bearing: a doc that *quotes* a literal stamp line — as this
one does — makes the `sed` match twice, and a two-line `verified` turns the age comparison into a
numeric test error rather than a check. A consuming repo that copied this smoke verbatim must
refresh its copy at its next standard bump.

**The `norm=` round-trip is a calendar check, not another format check.** The three `grep`s prove
shape only, so `2026-02-30` satisfied all of them and then sailed through the age comparison as the
number 20260230. The two `date` implementations reject it differently and the equality catches both:
GNU `date -u -d` errors, leaving `norm` empty; BSD `date -u -j -f` instead *rolls it over* to
`2026-03-02`. The `[ -n "$verified" ]` guard is not decoration — GNU `date -d ''` returns **today**
at exit 0, so without it a doc with no verified date would fail a second time, naming an empty date.
The GNU branch was executed here on coreutils 9.4; the BSD branch was exercised against a stub
reproducing its documented `-j -f` rollover, not on a real BSD host.

**The future check rejects what the age check structurally cannot.** `2027-08-27` is a real calendar
date and is not over 90 days old, so every other assertion passed it — a typo'd year or a skewed
clock bought a year of apparent freshness, silently. It needs no GNU/BSD split: `date -u +%Y%m%d` is
the same on both, so this is one line, not two.

**The bound is UTC today, with no slack, so stamp with `date -u +%F`.** `repobox-verified` carries no
timezone, so a doc stamped from *local* today somewhere east of UTC can be one day ahead of the
runner and will fail here for part of every day. That is the intended trade: a day of slack would
have to be argued as "nobody is off by only one day", which is the same shape of reasoning that got
the future-date gap declined once already. A loud, one-line fix on a correct doc beats a silent hole.

---

## Versioning

This standard carries its own semver, stamped by every per-repo doc.

| Bump | When | Consumer obligation |
|---|---|---|
| MAJOR | a required section added, removed, or reordered; stamp format changes | revise every per-repo doc before its next merge |
| MINOR | a new requirement inside an existing section | satisfy it at the next `repobox-ref` bump |
| PATCH | wording, examples, links | none |

**1.2.0** — MINOR, same reason as 1.1.0: the smoke now rejects a `repobox-verified` date in the
future, closing the other half of the freshness gap. A future date is a real calendar date and is
not over 90 days old, so nothing caught it and a typo'd year read as fresh for a year. Raised as a
P1 against `abhirupghosh/neura-harness#45`, after being declined once on cost — the deciding
argument was that a future stamp is reachable by typo or clock skew and was mechanically
unprevented, which "an author would not do that" does not answer.

**1.1.0** — MINOR, because a doc that used to pass now fails: the smoke validates `repobox-verified`
as a real calendar date, not just as `YYYY-MM-DD`, so an impossible date like `2026-02-30` is
rejected instead of silently satisfying the freshness rule (Greptile P2 on repobox#223). The
consumer obligation — "satisfy it at the next `repobox-ref` bump" — was discharged immediately
instead: every consuming repo refreshed its copied smoke and its stamp in the same train as this
change, so no doc is left stamped at a version whose smoke it does not run.

**1.0.1** — corrections and sharpenings, no new requirement: §4's bare `stack list` seed row now
names its manifest-present context (§3 owns the no-manifest answer), §3's no-manifest split is
three-way with `stack prune`'s confirmation gate, the smoke's `verified=` takes only the first match,
the root pointer is named and its smoke invocation stated, member pins must equal the owner's,
`$(pwd)` is blessed as an anchor, the relief clause gains a §5 wording, a §7 reading and the
`repobox init` hazard, and T1/T2 are scoped to evidence blocks and to claims about repobox.

Current version: **1.2.0**. Bump it in this file's stamp in the same PR as the change, so
`grep -rn 'repobox-adoption-standard:'` shows which docs predate it.
