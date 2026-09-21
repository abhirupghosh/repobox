# Repobox

Repobox is an agent-native, terminal-only development environment platform. It keeps application processes on your machine while moving stateful dependencies into persistent, branch-scoped remote environments.

The v0.1 implementation covers PostgreSQL on two control planes — PlanetScale and Xata — with
Docker Compose. On the PlanetScale environments surface:

- every Git branch receives isolated remote data, including `main`;
- every detected Compose Postgres service can map to its own PlanetScale database;
- non-database services keep running locally under a fast full-screen TUI;
- provider operations survive disconnects through an append-only job ledger;
- humans and LLMs use the same CLI, with stable JSON and JSONL output;
- credentials are injected into child processes and never written into the repository.

> [!CAUTION]
> PlanetScale branches and backups may cost money. `repobox pull` intentionally replaces environment-local database data and has no rollback after the old branch is deleted. Preview provider calls with `--dry-run --json`.

## Install

Linux and macOS (x86_64 and arm64) GitHub Release archives, with SHA-256 checksums. POSIX `sh`, no `jq`. From a clone:

```sh
./scripts/install.sh          # latest tagged release
./scripts/install.sh v0.4.0   # a specific tag
```

The default bindir is `~/.local/bin` (`REPOBOX_BINDIR` overrides it). The script constructs the host archive name from `uname`, downloads it from the GitHub Release, and verifies `SHA256SUMS` when that asset is present.

Releases are private while this repository is private. Set `GH_TOKEN` or `GITHUB_TOKEN` so the script can authorize the download via the GitHub releases API (`/releases/assets/{id}`); the public `releases/download` URL 404s for private assets. The token is written to a mode-600 curl config and is never printed. `python3` is required when a token is set.

`repobox --version` and `repobox --json --version` report the package version plus the compile-time 12-character git SHA — a binary installed from `v0.4.0` prints `repobox 0.4.0 (9e641ae09ba6)`. Two binaries of the same version are therefore distinguishable.

To build from source instead:

```sh
git clone https://github.com/abhirupghosh/repobox.git
cd repobox
cargo build --release --locked --package repobox   # -> target/release/repobox
```

`cargo install --path crates/repobox --locked` still overwrites `~/.cargo/bin/repobox`; `--version` now tells you which SHA you installed.

crates.io and Homebrew publication is optional and is skipped until those tokens exist. Intended once cut:

```sh
cargo install repobox --locked
brew install abhirupghosh/tap/repobox
```

## Quick start

1. Authenticate with PlanetScale. Repobox opens a browser and shows a confirmation code; no token needs to be copied:

   ```sh
   repobox auth login
   ```

2. Enter a repository and run:

   ```sh
   cd your-repository
   repobox run
   ```

On the first interactive run, the setup TUI resolves Docker Compose, shows every detected PostgreSQL service, asks for the PlanetScale organization, writes `.repobox.yml`, and adds managed instructions to `CLAUDE.md` and `AGENTS.md`. Repobox provisions the current Git branch's data and starts remaining services locally.

To leave services running:

```sh
repobox run --detach
repobox status
repobox stop
```

To replace the current environment from the latest successful base-branch backups:

```sh
repobox pull --dry-run --json
repobox pull --yes
```

## Agent quick start

An LLM caller should discover the contract instead of scraping human help:

```sh
repobox agent-context --schemas --json
repobox config detect --json --no-input
repobox status --json --no-input
repobox run --detach --yes --json --no-input
```

For unattended automation, set `PLANETSCALE_SERVICE_TOKEN_ID` and `PLANETSCALE_SERVICE_TOKEN`; Repobox detects them and skips browser login. An agent coordinating with a human can instead run `repobox auth login --json --no-input`, surface the emitted approval URL and code, and wait for the final `result` event.

Immediate commands emit one JSON envelope. Provider create/pull/resume operations, `run`, and log streams emit JSONL through a final `result` event. Data goes to stdout; diagnostics and structured errors go to stderr. Mutations return `undo_command` or an explicit `undo_reason`.

See the [agent contract](docs/agent-contract.md) and `repobox help agents`.

## Sandboxed stacks

A second surface runs a multi-repo workspace as one stack. It is driven by
`repobox.workspace.yml` — a separate strict document, with no migration from `.repobox.yml` — and
adds `repobox stack up/down/status/url/exec/logs/restart`, plus `stack list --remote` and
`stack prune` over branch-scoped sandboxes. Xata is the provider for preprod and ephemeral
sandbox branches; PlanetScale stays the production control plane and backs `repobox pull`.

`stack` ships in the tagged GitHub Release. Install with `scripts/install.sh` (or a source build) and confirm `repobox --version` includes the git SHA you pinned. A consuming repo must still commit that SHA; see the adoption standard below.

- [Sandboxed stacks quickstart](docs/stack-quickstart.md) — **start here**: getting a binary with `stack`, agent entry, a worked manifest, and executed commands with exit codes
- [Sandboxed stacks](docs/features/sandboxed-stacks.md) — design, scope, and phase gates
- [Agent and automation contract](docs/agent-contract.md) — `stack` grammar, error codes, exits
- [Adoption standard](docs/adoption-standard.md) — what a consuming repo's `TESTING-WITH-REPOBOX.md` must contain

## Existing and local data

Each service chooses one bootstrap mode:

- `attach`: use an existing PlanetScale database;
- `empty`: create it if missing and rely on base-branch backups for environments;
- `import`: opt in to streaming a local Compose Postgres database into the base branch once.

Import requires `data.allow_copy: true`, creates no dump file, and does no masking. Read the [configuration reference](docs/configuration.md) before using production-derived data.

The source PostgreSQL service image must provide `sh`, `kill`, `pg_dump`, and
`pg_isready`. Repobox waits for a source it started, then uses a control-channel
watchdog so an interrupted import also stops the dump inside the Compose
container. Standard PostgreSQL images satisfy these requirements.

For PlanetScale's `sslrootcert=system` profile, Repobox uses a local `psql` only
when its major version is 16 or newer. An older or missing client falls back to
the managed PostgreSQL 18 Docker image.

`auto-smallest` is a cost default, not an import-capacity estimate. Databases
with wide JSON or JSONB rows can require a larger PlanetScale cluster while
`psql` parses the logical dump. If an import fails, inspect the durable job:

```sh
repobox job view latest --json
```

Repobox retains a bounded, credential-redacted `pg_dump` or `psql` diagnostic
instead of replacing it with a generic broken-pipe error. For a confirmed
provider out-of-memory restart, resize the existing PlanetScale database, pin
the new `remote.cluster_size` in `.repobox.yml`, wait for the resize to finish,
and resume the exact job:

```sh
repobox job resume EXACT_UUID --yes --json --no-input
```

## Project status

The offline v0.1 implementation and test suite are complete. v0.2.0 was the
first tagged GitHub Release (private while this repository is private), with
linux/mac x86_64 and arm64 archives; **v0.4.0 is the current cut**, tagged
2026-09-20, then published and installed from its own tag on 2026-09-21. The
[Releases page](https://github.com/abhirupghosh/repobox/releases) stays the
source of truth for which tag is current. crates.io
and Homebrew stay optional until publication credentials exist. A public
crates.io cut remains gated on rerunning the complete
[live PlanetScale smoke](docs/live-smoke.md), resolving the OAuth-client
authorization decision, and configuring those credentials.

Hosted application execution on Modal ships in v0.3.0: `stack up --hosted modal`
bakes the certified image, publishes encrypted tunnels, and proves readiness
from the host before reporting success, with `stack status`, `url`, `logs`,
`exec` and a TTL reap through `stack prune` on top. It is a runtime adapter
behind the same seam the initial architecture reserved — no daemon, no hosted
control plane. E2B and similar providers remain planned rather than shipped.
See [ADR 0001](docs/decisions/0001-runtime-modal.md) and the
[golden-dogfood gate](docs/golden-dogfood.md).

A second hosted runtime, Daytona, ships in v0.4.0. Where the Modal path bakes
the checkout into an image, `stack up --runtime daytona` syncs three host
worktrees into one long-lived sandbox, boots the certified supervisor and waits
for a three-leg readiness gate before it exits 0, with `stack sync`,
`stack restart`, `stack exec`, `stack logs`, signed preview URLs and a noVNC
desktop on top. `--runtime <local|modal|daytona>` is the grammar that selects
between them; `--hosted modal` stays as a deprecated alias. See
[ADR 0002](docs/decisions/0002-runtime-daytona.md).

## Documentation

- [Feature specification](docs/features/branch-scoped-data.md)
- [Architecture](docs/architecture.md)
- [Configuration](docs/configuration.md)
- [Agent and automation contract](docs/agent-contract.md)
- [Live provider smoke](docs/live-smoke.md)
- [CLI design audit](docs/cli-audit.md)

## Development

Rust 1.97.1 is pinned by `rust-toolchain.toml`.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-targets --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for schema and release checks.

## License

MIT

### Browser capture and PR evidence

Claude/Codex can drive a persistent Playwright browser inside an existing Daytona
stack, record phone or laptop walkthroughs, and attach verified media to a PR.
Run `repobox browser skill` for the bundled agent workflow or read
[the browser guide](docs/browser-evidence.md).

```sh
repobox browser setup -e demo --json
repobox browser open -e demo --preset laptop --json
repobox browser exec bs_UUID -- goto http://localhost:3517
repobox evidence start --session bs_UUID --json
repobox browser exec bs_UUID --recording ev_UUID -- click 'role=button[name=Save]'
repobox evidence screenshot ev_UUID --json
repobox evidence stop ev_UUID --json
repobox evidence publish ev_UUID --pr https://github.com/OWNER/REPO/pull/NUMBER --json
repobox browser close bs_UUID --json
```

Replace the IDs with those returned by open/start. Setup installs pinned browser
tools once in older snapshots. Videos capture the application viewport with a
visible cursor; phone and laptop presets render at 3× and 2× density respectively.
Publishing uses host `gh` 2.99+ and creates one evidence comment per run.
