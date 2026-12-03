# Contributing to Repobox

Thanks for your interest in Repobox. Bug reports, documentation fixes, and code
changes are all welcome. This guide covers how to set up a development
environment, the checks every change must pass, and how to submit a pull request.

By participating you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
Report security issues privately as described in [SECURITY.md](SECURITY.md),
never in a public issue.

## Before you start

- **Small fixes** (typos, docs, obvious bugs): open a pull request directly.
- **Larger changes** (new commands, new providers or runtimes, contract or schema
  changes): open an issue first so the design can be agreed before you invest
  time in code.
- Keep each pull request to **one logical change**. Unrelated cleanups belong in
  their own pull request.

## Development setup

Requirements:

- **Rust**: the exact toolchain is pinned in `rust-toolchain.toml` (currently
  `1.97.1` with `clippy` and `rustfmt`). With [rustup](https://rustup.rs)
  installed, running any `cargo` command in the repository installs it
  automatically.
- **Node.js 22** on `PATH`. `cargo test` runs the browser worker contract tests
  with Node's built-in test runner. No npm dependencies or installed browser are
  needed.
- **jq** and **shellcheck**, used by `scripts/audit-help.sh` and the shell gate.
- **gitleaks** (optional locally, enforced in CI). `scripts/install-gitleaks.sh
  DESTINATION` installs the same pinned, checksum-verified version CI uses
  (Linux x86_64).

Then:

```sh
git clone https://github.com/abhirupghosh/repobox.git
cd repobox
cargo build
export REPOBOX_NO_UPDATE_CHECK=1   # keep local runs and tests offline, as CI does
```

Ordinary development and tests never need provider credentials, cloud accounts,
or live sandboxes. Never run live provider tests from ordinary CI or commit their
output.

## Checks (the same gates CI runs)

The `quality` job in [`.github/workflows/ci.yml`](.github/workflows/ci.yml) runs
these steps in order. Run them locally before you open or update a pull request:

```sh
export REPOBOX_NO_UPDATE_CHECK=1
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-targets --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
shellcheck scripts/*.sh
scripts/audit-help.sh
scripts/generate-schemas.sh
git diff --exit-code -- docs/schemas
cargo package --workspace --locked --no-verify
```

`scripts/verify-package.sh` runs all of these except `cargo doc` as one command
(`scripts/verify-package.sh --list` prints them). The test
`verify_package_gates_match_ci` in `crates/repobox/tests/gates.rs` keeps that
list in lockstep with CI, so change both together if you change either.

CI also runs two more jobs:

- **Dependency audit**: `cargo audit` against the RustSec advisory database.
- **Secret scan**: `gitleaks git --redact --no-banner` over the full history,
  using the repository's `.gitleaks.toml`. Run it locally with the binary from
  `scripts/install-gitleaks.sh` if you touched anything resembling a credential.

Documentation is tested too. Workspace manifests in `docs/configuration.md`,
`docs/stack-quickstart.md`, and `docs/features/sandboxed-stacks.md` are parsed by
`crates/repobox/tests/documented_examples.rs`, and `docs/agent-contract.md` is
checked by `crates/repobox/tests/contract_docs.rs`. Run `cargo test` after
editing those pages.

## Generated files and golden snapshots

Some files are generated. Do not edit them by hand.

- **JSON schemas** in `docs/schemas/` are public, versioned contracts. Regenerate
  them with `scripts/generate-schemas.sh` and commit the result. Change them only
  when the compatibility impact is intentional, and document it in the changelog.
- **Golden snapshots** in `crates/repobox/tests/golden/` pin the agent-facing
  output of the stack contract. When a change intentionally alters that output:

  ```sh
  cargo test -p repobox --test golden            # see the mismatch first
  REPOBOX_UPDATE_GOLDEN=1 cargo test -p repobox --test golden
  git diff crates/repobox/tests/golden           # review every changed line
  ```

  Explain each changed golden file in the pull request description. An
  unexplained golden change will not be merged.

## CLI changes

- Keep noun/verb grammar and add a concrete example to every affected `--help`
  page (`scripts/audit-help.sh` enforces this).
- Preserve human/agent symmetry: a prompt or TUI path must have a `--no-input`
  alternative.
- Keep secrets out of argv. Use a hidden prompt, environment variable, or
  credential store.
- Immediate structured output is JSON; long-running output is JSONL ending in a
  final `result` event. See [docs/agent-contract.md](docs/agent-contract.md).
- Additive schema changes are preferred. Removal or semantic reuse requires a
  major version.
- Every mutation returns an undo command or an explicit reason no inverse exists.
- Update `repobox agent-context --json` output when the command surface changes.

Run the tier-3 rubric recorded in `docs/cli-audit.json` after changing the
command surface.

## Provider and runtime changes

Provider code must remain behind the `DatabaseProvider` contract, preserve
request IDs, retry only safe transient failures, handle pagination, and add a
mocked wire test. Tests must not reach the network.

Before a release, a maintainer executes [the live provider smoke](docs/live-smoke.md)
in a disposable organization and proves cleanup. Contributors are not expected
to run it.

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/):

```text
feat(stack): add --timeout to stack up
fix(daytona): retry sandbox start on a transient 503
docs: clarify the workspace manifest example
```

Common types are `feat`, `fix`, `docs`, `test`, `refactor`, `perf`, `ci`, and
`chore`. Mark breaking changes with `!` (for example `feat(cli)!: ...`) and a
`BREAKING CHANGE:` footer. Commit subjects feed the changelog, so write them for
users.

## Developer Certificate of Origin (DCO)

Every commit must be signed off to certify that you wrote it or otherwise have
the right to submit it under the project's MIT license, as described by the
[Developer Certificate of Origin](https://developercertificate.org/). Add the
sign-off with `-s`:

```sh
git commit -s -m "fix(stack): report the failing service name"
```

This appends `Signed-off-by: Your Name <you@example.com>` using your Git
identity. To sign off commits you already made on your branch, run
`git rebase --signoff main`. A GitHub noreply address is fine.

## Changelog and releases

Add a short entry under `## Unreleased` in [CHANGELOG.md](CHANGELOG.md) for any
user-visible change (new behavior, changed output, removed flags, fixes users
would notice). Use the existing `### Added`, `### Changed`, `### Fixed`, and
`### Removed` subsections, and prefix breaking changes with `**Breaking:**`.
Internal refactors and test-only changes do not need an entry.

Versioning and changelog generation are configured for
[release-plz](https://release-plz.dev) in `release-plz.toml`, with semver checks
enabled. Maintainers cut releases; contributors never bump versions or create
tags. The maintainer process lives in
[docs/runbooks/release.md](docs/runbooks/release.md).

## Pull requests

1. Fork the repository and create a branch from `main`.
2. Make one logical change, with tests for new behavior and bug fixes.
3. Run the checks above.
4. Open a pull request against `main` and fill in the template.
5. Respond to review. Push follow-up commits; maintainers may ask you to squash
   or reword before merging.

Pull requests are merged by a maintainer once CI is green and the change has
been reviewed.

## Contributing with AI coding agents

AI-assisted contributions are welcome under the same bar as any other change.
The rules for agents (Claude Code, Codex, Cursor, Copilot, and others) live in
[AGENTS.md](AGENTS.md); `CLAUDE.md` points there too. In short:

- You, the human submitter, are responsible for the change. Read it, understand
  it, and be able to explain it in review.
- Run the same gates. Agent output gets no exemption.
- Disclose substantial AI assistance in the pull request template.
  `Co-Authored-By:` trailers naming the tool are welcome alongside your own
  `Signed-off-by:` line. An AI tool cannot sign off the DCO for you.

## License

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE).
