# CLI design audit

Repobox declares tier **T3: platform CLI**. It has authentication, remote provider state, multiple resource nouns, durable long operations, a local dev loop, and agents as first-class callers.

- Name: `repobox`
- Audience: developers, shell automation, and LLM agents
- Nouns: auth, environments, services, jobs, stacks, config, telemetry
- Long-running operations: environment create/pull/resume, runtime, and logs
- Auth: OAuth device-code browser login for humans and agents coordinating approval; environment service tokens for unattended CI

The canonical command tree and representative annotated `run` implementation are in [Agent and automation contract](agent-contract.md).

## Executed evidence

```text
$ scripts/audit-help.sh
All command help pages include concrete examples.

$ target/debug/repobox --json --version | jq -r '.command + " " + .data.version'
version 0.2.0 (<12-char git sha>)

$ repobox auth login --json --no-input --no-browser
{"schema_version":1,"event":"auth_pending","data":{"status":"pending","method":"browser_oauth","verification_url":"https://...","user_code":"...","browser_opened":false,"expires_in_seconds":300}}

$ target/debug/repobox agent-context --schemas --json |
    jq '.data | {schema_version, command_groups: (.commands.subcommands | length), exit_codes: .contract.exit_codes}'
{
  "schema_version": 1,
  "command_groups": 18,
  "exit_codes": {
    "1": "runtime",
    "2": "usage",
    "3": "not_found",
    "4": "authentication",
    "5": "conflict",
    "6": "permission"
  }
}

$ cargo test --workspace --all-targets --locked
test result: ok. 266 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
Additional crate and integration suites also passed.
```

The exact test count is expected to grow; CI treats any failure as blocking.

## Pattern audit

| Pattern | Status | Evidence |
|---|---|---|
| Command grammar | yes | `cli.rs` exposes the documented `stack` subtree and its noun/verb groups, with at most one subject positional. |
| Help and disclosure | yes | No args prints full help; every recursive page has examples; help topics and a recursive `agent-context` manifest ship. |
| Output modes | yes | Immediate JSON, device-auth and long-operation JSONL, committed `stack_plan`/`stack_status` schemas, and additive per-instance stack status/log tags with schema-drift tests. |
| Stdout and stderr | yes | Data uses stdout; diagnostics/errors/update notices use stderr; JSON Compose operations suppress child chatter. |
| Exit codes | yes | One `ErrorKind` mapping defines stable exits 1–6 and the help topic documents them. |
| Auth | yes | OAuth device login for humans, JSONL URL/code handoff for agents, environment service tokens for CI, revocation on logout, and unauthenticated status exit 4. |
| TTY and interactivity | yes | Prompt gates use `IsTerminal`; `--no-input`, `--yes`, and `NO_COLOR` are global. |
| Errors as UI | yes | Errors include kind, stable code, summary, suggestion, optional request ID/doc URL; stack guards use the catalogued code and mutations include undo metadata. |
| Config cascade | yes | Project config is flag > env > project > user > default; stack modes are flag > env > guard > manifest, including `--image` / `REPOBOX_IMAGE`; structured input is flag > pipe > prompt. |
| Local dev loop | yes | Run/stop/status/logs, multi-instance stack supervision, reverse exact-identity cleanup, service filters, durable jobs, `latest --exit-status`, and interrupt checkpoints. |
| Extensibility | n/a | v0.1 exposes internal traits but no third-party extension ecosystem. A later ecosystem is constrained to executable-on-PATH. |
| Versioning | yes | Plain and JSON version output; throttled/suppressible stderr update notices; no deprecated flags yet. |

## Tier-3 gate

The machine-auditable answers live in [cli-audit.json](cli-audit.json). They were validated with the `cli-design` rubric helper:

```json
{
  "skill": "cli-design",
  "tier": "T3",
  "violations": [],
  "warnings": [
    "Provider mutations are synchronous rather than background async commands; durable jobs still recover disconnects.",
    "v0.1 has no deprecated flags.",
    "v0.1 has no third-party extension ecosystem."
  ],
  "pass": true
}
```
