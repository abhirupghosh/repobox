# Runbook: refresh the preprod dump `--data clone` reads

`repobox stack up --runtime daytona --data clone` boots a sandbox against **preprod-derived data**.
The data is not baked into the snapshot ([ADR 0002](../decisions/0002-runtime-daytona.md) §7d); it
is a published object set in R2, restored at boot. This runbook refreshes that object set.

## Producer and consumer

| Half | What |
|---|---|
| Producer | platform `scripts/repobox_dump_refresh.sh` — dumps preprod, computes the RLS fingerprint, uploads the object set, then moves the `latest.json` pointer |
| Consumer | the `dump_fetch` sidecar verb — reads `latest.json`, fetches the three objects **host-side**, verifies sha256 against the manifest, uploads them into the sandbox |
| Layout | `repobox/<workspace_id>/dumps/<source_env>/<UTC yyyymmddTHHMMSSZ>/preprod.dump{,.meta.json,.manifest.json}`, plus `latest.json` beside them — see [the R2 convention](../r2-convention.md) |

`latest.json` is a **pointer, never a copy**: it carries the directory path, the sha256 and the
dump timestamp. R2 credentials stay on the host; nothing credential-shaped is ever placed in the
sandbox.

## When to run it

- Preprod schema changed in a way a sandbox must see (a migration landed).
- The data is stale enough to mislead — it is a snapshot, not a replica.
- `latest.json` points at an object set whose sha256 no longer verifies.

You do **not** need a new base snapshot for any of these. Measured: dump 16.1 MiB, `pg_dump` 6 s,
restore 4 s host-side and 1 s in-sandbox at `-j 4`, RLS gate under 1 s, 188 tables. The restored
database costs about **240 MB** of the sandbox's 10 GiB, WAL included.

## Steps

1. From a platform checkout on `staging`, with the six `REPOBOX_R2_*` keys from Infisical
   `preprod:/repobox` in the environment, run `scripts/repobox_dump_refresh.sh`.
2. Watch for the RLS fingerprint step. The script refuses to publish a dump whose tenancy
   fingerprint it cannot compute — a dump that skipped the gate would ship preprod rows into every
   sandbox with the gate unproven.
3. Confirm the pointer moved last. The object set is uploaded first and `latest.json` is written
   only afterwards, so a failed run leaves consumers on the previous good set rather than pointing
   at a half-uploaded one.

## What it guards

- **The eight-key meta rule.** `preprod.dump.meta.json` must contain **exactly** the eight RLS gate
  keys and nothing else. The in-sandbox gate compares every key byte-for-byte and FATALs on a
  missing key, a diverged value, **or an extra one**. A well-meant `sha256` added to that file is a
  guaranteed `FATAL: RLS fingerprint incomplete`. Integrity metadata belongs in
  `preprod.dump.manifest.json`.
- **Same-source parity.** The dump and its meta file must come from one source snapshot. If they do
  not, the boot gate fails closed rather than restoring data whose tenancy shape is unknown.
- **Fail-closed absence.** With no published dump, `--data clone` refuses host-side with
  `hosted_data_dump_unavailable` (exit 2), and the supervisor FATALs at second zero on
  `preprod-clone` without a dump on disk — instead of booting an empty database and dying two
  minutes later.

## How a launch consumes it

`--data clone` → `dump_fetch` reads `latest.json`, fetches `preprod.dump`,
`preprod.dump.meta.json` and `preprod.dump.manifest.json`, verifies sha256, uploads them to
`/workspace/`, and stages `sandbox_rls_gate.sql` and `sandbox_tenant_probe.sql` from the cloned
platform tree. The supervisor then restores with `pg_restore --exit-on-error`, runs the RLS parity
gate, and re-runs it after migrations. Any non-zero restore is FATAL.

The launcher must also export **`NEURA_PG_MAJOR=18`** for clone mode: the base snapshot ships
PostgreSQL 18 only, while the supervisor defaults `PG_MAJOR` to 16. Without it the restore dies on
`/usr/lib/postgresql/16/bin/initdb: No such file or directory`, after the sandbox and the sync have
already been paid for.

`--data seed` is the default and needs none of this.
