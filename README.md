# Repobox

Repobox is an open-source, terminal-only Rust CLI for persistent, branch-scoped development environments. It runs application processes locally (or in a hosted cloud sandbox) while managing stateful PostgreSQL dependencies per Git branch, exposing the same command surface to humans and coding agents.

## Why Repobox

- **Isolated data per Git branch**: Every branch (including `main`) maps deterministically to its own remote PostgreSQL branch, so switching branches does not collide on a shared local database or wipe local fixtures.
- **Lighter local machines**: Heavy stateful databases move to remote providers while application services stay local with a fast terminal UI.
- **Zero repo drift and no committed secrets**: Docker Compose projects are resolved and rewritten in memory over `stdin` without editing your Compose files. Database credentials are stored in the OS credential store (with an explicit permission-restricted local fallback) and injected only into child processes.
- **Built for both humans and coding agents**: Humans get an interactive setup flow and terminal dashboard. Agents get self-describing `agent-context`, `--dry-run`, `--no-input`, `--yes`, stable exit codes, and versioned JSON/JSONL output.
- **Resumable operations**: Multi-step database provisioning, imports, and refreshes checkpoint to an append-only local job ledger so interrupted work can be inspected and resumed.
- **No daemon, no Repobox cloud**: Repobox runs as a single local binary with no background service or hosted Repobox control plane.

> [!CAUTION]
> Remote database branches, backups, and hosted sandboxes may incur provider charges. `repobox pull` replaces environment-local database data from base-branch backups and has no rollback after the previous branch is deleted. Preview provider mutations first with `--dry-run --json`.

## Install

Repobox is currently installed from source. Prebuilt release archives for Linux and macOS (`x86_64` and `arm64`) will be published on [GitHub Releases](https://github.com/abhirupghosh/repobox/releases); once they are, [scripts/install.sh](scripts/install.sh) downloads and checksum-verifies one into `~/.local/bin`.

Building requires Rust `1.97.1` (pinned in [rust-toolchain.toml](rust-toolchain.toml)):

```sh
git clone https://github.com/abhirupghosh/repobox.git
cd repobox
cargo install --path crates/repobox --locked   # installs ~/.cargo/bin/repobox
```

To build without installing, run `cargo build --release --locked --package repobox` (output: `target/release/repobox`).

Verify the binary (builds from Git include a 12-character commit SHA):

```sh
repobox --version
```

## Quick start

### Interactive workflow (single repository)

1. Authenticate with PlanetScale via OAuth device login (opens your browser with a confirmation code):

   ```sh
   repobox auth login
   ```

2. Run Repobox inside a Git repository with a Docker Compose setup:

   ```sh
   cd your-repository
   repobox run
   ```

On the first interactive run, Repobox resolves Docker Compose, shows detected PostgreSQL services, prompts for your PlanetScale organization, writes `.repobox.yml`, and adds managed instructions to `CLAUDE.md` and `AGENTS.md`. It then provisions the current branch's remote database and starts the remaining services locally.

Common lifecycle commands:

```sh
repobox run --detach          # keep Compose services running in the background
repobox status                # inspect local runtime and remote branch state
repobox logs --follow         # stream service logs
repobox stop                  # stop local services
```

To refresh the current environment's databases from the latest successful base-branch backups:

```sh
repobox pull --dry-run --json
repobox pull --yes
```

### Agent and automation quick start

Coding agents and scripts should inspect the structured contract instead of scraping human help:

```sh
repobox agent-context --schemas --json
repobox config detect --json --no-input
repobox status --json --no-input
repobox run --yes --json --no-input --no-tui
```

(`agent-context` reports whether the configured runtime supports `--detach`; Docker Compose supports it, while the native process runtime does not.)

For unattended automation, set `PLANETSCALE_SERVICE_TOKEN_ID` and `PLANETSCALE_SERVICE_TOKEN` in the environment and Repobox skips browser login. An agent coordinating with a human can instead run `repobox auth login --json --no-input`, present the emitted verification URL and code, and wait for the final `result` event.

Immediate commands emit one JSON envelope on `stdout`. Long-running commands (`env create`, `pull`, `job resume`, `run`, `logs`, and hosted stack actions) emit JSONL ending in a `result` event. Diagnostics and structured errors go to `stderr`. See [docs/agent-contract.md](docs/agent-contract.md) and `repobox help agents`.

## Core concepts

Repobox provides two independent surfaces in one binary, backed by separate configuration files with no migration between them:

| | Branch-scoped environments | Sandboxed stacks |
|---|---|---|
| Manifest | `.repobox.yml` | `repobox.workspace.yml` |
| Scope | Single repository | Multi-repo workspace |
| Primary commands | `init`, `run`, `stop`, `pull`, `status`, `logs`, `env`, `service`, `job` | `stack up`, `down`, `status`, `url`, `exec`, `logs`, `sync`, `restart`, `list`, `prune` |
| Data provider | PlanetScale PostgreSQL | Xata PostgreSQL branches, local containers, or seeded sandbox databases |
| Execution runtimes | Local Docker Compose or native command | Local (native/Compose) or hosted cloud sandboxes (`--runtime daytona`, `--runtime modal`) |

### Branch-scoped environments

- **Environment identity**: Resolves from `--environment`, then `REPOBOX_ENV`, then the current Git branch. Remote branch names derive deterministically from the project UUID and environment slug.
- **Bootstrap modes**: Each PostgreSQL service chooses `attach` (use an existing PlanetScale database), `empty` (create if missing and restore from base backups), or `import` (opt-in one-time stream from local Compose Postgres using `data.allow_copy: true`, with no local dump file and no masking).
- **Durable jobs**: Inspect or resume interrupted provisioning, import, or refresh jobs with `repobox job view latest --json` and `repobox job resume <UUID> --yes --json --no-input`.

### Sandboxed stacks

`repobox stack` composes a multi-repo workspace from per-service bindings (`--local`, `--shared`, `--branch`, `--image`, `--off`) and supports local execution as well as hosted sandboxes via `--runtime <local|daytona|modal>`:

- **Local (`--runtime local`, default)**: Runs selected services locally via native commands or Docker Compose while pointing unchanged services at shared endpoints or pinned container images.
- **Daytona (`--runtime daytona`)**: Creates or resumes a long-lived, private-by-default sandbox per worktree, syncs local Git worktrees with `repobox stack sync` (and `stack sync --restart` / `stack restart`), populates Postgres with `--data seed`, and mints short-lived port-scoped preview URLs (`repobox stack url`). `stack down` stops the sandbox while keeping its state; `stack down --delete` removes it.
- **Modal (`--runtime modal`)**: Builds and launches an isolated cloud sandbox with encrypted tunnels, host-side readiness probing, log streaming, `stack exec`, and TTL reaping through `repobox stack prune`.

See [docs/stack-quickstart.md](docs/stack-quickstart.md) for a worked workspace example.

### Browser capture and PR evidence

On `main` (added after `v0.4.0`), Repobox includes `repobox browser` and `repobox evidence` commands for driving a persistent Playwright browser inside a running Daytona stack, recording phone or laptop MP4 walkthroughs and screenshots, and publishing verified artifacts to an explicit GitHub pull request using host `gh` 2.99+. Run `repobox browser skill` or see [docs/browser-evidence.md](docs/browser-evidence.md).

## Configuration

Both configuration formats are strict (`deny_unknown_fields`) and discovered upward from the working directory (or `--repo PATH`):

- **`.repobox.yml`**: Created by `repobox init` (or the first interactive `repobox run`). Configures project identity, Compose or native runtime, PostgreSQL service mappings, bootstrap mode, and managed agent guide files. Resolution order is `flag > environment variable > .repobox.yml > user config > default`. Apply atomic edits with `repobox config update --patch '<JSON>'`.
- **`repobox.workspace.yml`**: Scaffolded with `repobox init --workspace`. Declares workspace members, code bindings (`publishes`, `consumes`, `env`, optional `image`), stateful dependencies (`postgres`, `redis`, `blob`, `temporal`, `nats`), secret paths (Infisical), and optional `runtime.default`. Stack binding precedence is `flag > environment > guard > manifest`.

Validate either manifest or inspect its JSON Schema directly from the CLI:

```sh
repobox config validate
repobox config schema --json
repobox config schema --workspace --json
```

See [docs/configuration.md](docs/configuration.md) for the complete reference and [docs/schemas/](docs/schemas/) for the versioned JSON schemas.

## Documentation

- [Architecture](docs/architecture.md): Crate layout, provider/runtime traits, Compose transformation, secret boundaries, and TUI architecture.
- [Configuration reference](docs/configuration.md): Full `.repobox.yml` and `repobox.workspace.yml` options, TLS notes, and bootstrap behavior.
- [Agent and automation contract](docs/agent-contract.md): Full command tree, JSON/JSONL envelopes, exit codes, and error catalog.
- [Sandboxed stacks quickstart](docs/stack-quickstart.md): Worked multi-repo workspace example and stack command walkthrough.
- [Browser capture and PR evidence](docs/browser-evidence.md): Persistent Playwright sessions, recording, and PR comment publishing.
- [Live provider smoke checklist](docs/live-smoke.md): End-to-end verification procedure against a disposable PlanetScale organization.

Built-in CLI topics are available offline via `repobox help <topic>` (`setup`, `agents`, `data`, `connections`, `environment`, `environments`, `formatting`, `config`, `exit-codes`, `stack`).

## Getting help

- Run `repobox doctor` (or `repobox doctor --online`) to check local dependencies, authentication, configuration, and provider connectivity.
- For bug reports and feature requests, open an issue on [GitHub Issues](https://github.com/abhirupghosh/repobox/issues).
- For security vulnerabilities, follow [SECURITY.md](SECURITY.md) to report privately through GitHub private vulnerability reporting. Do not open a public issue.

## Contributing and development

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for prerequisites (Rust `1.97.1`, Node.js 22 for browser worker tests, `jq`, `shellcheck`), commit conventions, DCO sign-off, and full CI gates. AI coding agents working on this codebase should follow [AGENTS.md](AGENTS.md). All participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md).

Core local checks:

```sh
export REPOBOX_NO_UPDATE_CHECK=1
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-targets --locked
```

## Maintainer, changelog, and license

- **Maintainer**: [Abhirup Ghosh](https://github.com/abhirupghosh)
- **Changelog**: [CHANGELOG.md](CHANGELOG.md)
- **License**: [MIT](LICENSE)
