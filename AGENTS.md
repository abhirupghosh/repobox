# Instructions for AI coding agents

This file is the canonical, tool-agnostic guide for AI coding agents (Claude
Code, Codex, Cursor, Copilot, Gemini, and others) working **on the Repobox
codebase**. Tool-specific files such as `CLAUDE.md` only point here.

Humans should read [CONTRIBUTING.md](CONTRIBUTING.md); everything there applies
to agents too. This file adds the rules that matter most for agent-written
changes.

> Using Repobox **as a tool** from an agent, rather than changing its code? Read
> [docs/agent-contract.md](docs/agent-contract.md) and start with
> `repobox agent-context --json`. To bring another repository onto Repobox, follow
> [docs/agent-onboarding.md](docs/agent-onboarding.md).

## Repository map

- `crates/repobox`: the CLI binary (`src/cli.rs` argument grammar, `src/app.rs`
  command dispatch, `tests/` integration, golden, and contract tests).
- `crates/repobox-core`: configuration, paths, workspace manifests, shared types.
- `crates/repobox-provider-*`: database providers behind the `DatabaseProvider`
  contract.
- `crates/repobox-runtime-*`: stack runtimes (compose, native, hosted, Daytona,
  Modal).
- `crates/repobox-process`: process supervision helpers.
- `docs/`: user and contract documentation. `docs/schemas/` is generated.
- `scripts/`: gate, schema, and release helpers. `site/`: the project website.

The default branch and pull request target is `main`.

## Rules

1. **Run the gates before proposing a change.** Do not open or update a pull
   request until these pass locally (they mirror CI's `quality` job):

   ```sh
   export REPOBOX_NO_UPDATE_CHECK=1
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
   cargo test --workspace --all-targets --locked
   RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
   shellcheck scripts/*.sh
   scripts/audit-help.sh
   scripts/generate-schemas.sh && git diff --exit-code -- docs/schemas
   cargo package --workspace --locked --no-verify
   ```

   If a gate fails, fix the cause. Never weaken a gate, add `#[allow(...)]` to
   silence clippy without a written reason, mark tests `#[ignore]`, or delete
   assertions to get green. Report honestly which gates you ran and their
   results; do not claim a gate passed if you did not run it.

2. **One logical change per pull request.** Keep the diff to what the task
   needs. No drive-by refactors, reformatting of untouched code, or unrelated
   dependency bumps.

3. **Never commit secrets or real credentials.** That includes fixtures, tests,
   docs, examples, and logs. Use obviously fake placeholders (`pscale_tkn_fake`,
   `postgres://user:password@localhost/db`). Never paste real tokens, database
   URLs, provider responses, or private data from your environment into the
   repository or an issue. CI runs gitleaks over the full history; do not add
   allowlist entries to `.gitleaks.toml` to get past it.

4. **Do not hand-edit generated files.**
   - `docs/schemas/*.json`: regenerate with `scripts/generate-schemas.sh`.
   - `crates/repobox/tests/golden/*`: update only with
     `REPOBOX_UPDATE_GOLDEN=1 cargo test -p repobox --test golden`, review the
     diff line by line, and justify every changed golden in the PR description.
   - `Cargo.lock`: change only through `cargo`, and only when the task requires
     a dependency change.

5. **Respect the CLI contract.** Changes to commands, flags, JSON output, JSONL
   streams, exit codes, or error codes must follow the "CLI changes" section of
   CONTRIBUTING.md: additive schema changes, `--no-input` parity, no secrets in
   argv, a concrete `EXAMPLES:` section on every `--help` page, and an updated
   `agent-context` manifest. Keep [docs/agent-contract.md](docs/agent-contract.md)
   accurate; it is tested.

6. **No network in tests.** Tests must not call real providers, cloud APIs, or
   sandboxes. Use the existing mocked wire tests and fixtures as patterns. Do not
   run live-provider commands (anything that creates billable resources) unless
   a human explicitly asks you to, in their own disposable account.

7. **Follow the commit conventions.** Use Conventional Commits
   (`feat(stack): ...`, `fix: ...`, `docs: ...`) and add a `CHANGELOG.md` entry
   under `## Unreleased` for user-visible changes.

## Human responsibility and attribution

- **The human submitter owns the change.** A person must review, understand,
  and be able to explain every line of an AI-assisted pull request before it is
  opened. Maintainers may close pull requests the submitter cannot explain.
- **DCO sign-off is human-only.** The `Signed-off-by:` line certifies the
  [Developer Certificate of Origin](https://developercertificate.org/) and must
  be added by the human submitter (`git commit -s`). An agent must not add a
  sign-off on someone's behalf without that person's explicit instruction.
- **Attribution trailers are allowed.** Agents may add a trailer such as
  `Co-Authored-By: <tool or model name> <noreply address>` to commits. Disclose
  substantial AI assistance in the pull request template.
- **Do not act outside the task.** Do not push to `main`, create tags or
  releases, change repository settings or workflows' secrets handling, or merge
  pull requests unless a maintainer explicitly asks.
