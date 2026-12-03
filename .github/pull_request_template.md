## Summary

<!-- What does this change do, and why? Link the issue it addresses (e.g. "Closes #123"). -->

## How it was tested

<!-- Commands you ran and what they showed. Add new tests for new behavior and bug fixes. -->

## Checklist

- [ ] One logical change; no unrelated edits
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
- [ ] `cargo test --workspace --all-targets --locked` (with `REPOBOX_NO_UPDATE_CHECK=1`)
- [ ] `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked`
- [ ] `shellcheck scripts/*.sh` and `scripts/audit-help.sh`
- [ ] `scripts/generate-schemas.sh` leaves `docs/schemas` unchanged, or the schema change is intentional and explained below
- [ ] No secrets, tokens, real database URLs, or private data in code, fixtures, docs, or logs
- [ ] `CHANGELOG.md` updated under `## Unreleased` (if user-visible)
- [ ] Commits follow Conventional Commits and are signed off (`git commit -s`)

## Contract impact

<!-- Delete this section if the change does not touch commands, flags, output, exit codes, or schemas. -->

- [ ] `--json` / `--dry-run` / `--yes` / `--no-input` semantics preserved
- [ ] Schema changes are additive (or the breaking change is marked and documented)
- [ ] Exit code meanings unchanged; new error codes have `kind`, `code`, `message`, and `suggestion`
- [ ] `repobox agent-context --json` and `docs/agent-contract.md` updated if the command surface changed
- [ ] Every changed golden file under `crates/repobox/tests/golden/` is explained here

## AI assistance

<!-- See AGENTS.md. AI-assisted contributions are welcome; the submitter is responsible for them. -->

- [ ] No AI tools were used
- [ ] AI tools were used (name them): <!-- e.g. Claude Code, Codex, Copilot -->
- [ ] I have reviewed and understand every line of this change and can explain it in review
