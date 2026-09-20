# Repobox R2 convention

<!-- repobox-r2-convention: 1.0.0 -->

**Status: a contract, not yet an implementation.** No `REPOBOX_R2_*` name appears anywhere in
repobox's code today, and there is no published dump to read: `--data clone` and the scheduled
refresh job are [ADR 0002](decisions/0002-runtime-daytona.md) PR10, and the dump *producer* is
blocked on a `BYPASSRLS` credential decision outside repobox (platform#714). This file is written
first on purpose — the layout and the four rules are what a producer has to be built against, and
they are cheaper to agree now than to migrate later. Nothing here carries a `repobox-verified`
stamp, because there is no executable surface to verify it against.

Repobox boots a sandbox from a **dump** — a `pg_dump` custom-format artifact plus the RLS
fingerprint the supervisor gates on. Those artifacts have to live somewhere both the producer (a
scheduled refresh job) and the consumer (the sandbox supervisor) can reach without either of them
holding a long-lived copy. This file is that contract: one Infisical path, six keys, one object
layout, four rules.

Everything here is repo-agnostic. A repo "supports repobox dumps" iff `/repobox` in its own
Infisical project carries the six keys below, per environment. Nothing repobox-side is hard-coded
to `platform`.

---

## What a repo must put in `/repobox`

Infisical path **`/repobox`** in the consuming repo's own project, one set per environment. That
path is not new: it is repobox's existing tooling bundle (`TOOLING_BUNDLE_PATH` in
`crates/repobox/src/secrets.rs`), which already carries `XATA_ORG_API_KEY` and
`REPOBOX_WORKSPACE_MASTER_KEY` for `stack up --branch postgres` — see the
[adoption standard](adoption-standard.md#5--secrets) §5 table. The six keys below **join** that
bundle; they do not replace it, and a repo that supports repobox dumps therefore has eight names
in `/repobox`, not six.

| Key | Meaning |
|---|---|
| `REPOBOX_R2_ACCOUNT_ID` | Cloudflare account id — the `<account>` in the endpoint host |
| `REPOBOX_R2_ENDPOINT` | `https://<account>.r2.cloudflarestorage.com` |
| `REPOBOX_R2_BUCKET` | the bucket name; may be shared with other tenants of that bucket |
| `REPOBOX_R2_PREFIX` | `repobox/<workspace_id>/` — trailing slash, always |
| `REPOBOX_R2_ACCESS_KEY_ID` | the bucket-scoped R2 token's access key |
| `REPOBOX_R2_SECRET_ACCESS_KEY` | its secret |

A **seventh, producer-only** key lives in the same path: `SANDBOX_SOURCE_DATABASE_URL`, the narrow
read-only `BYPASSRLS` connection the refresh job dumps from. It is deliberately not one of the six,
because the six are the *artifact-access* contract — a consumer needs all six and must never see
the source database at all.

`workspace_id` is the repobox workspace id for the repo — the `workspace.id` its
`repobox.workspace.yml` declares, or the repo's short name for a member repo. For
`abhirupghosh/platform` it is `platform`, so the prefix is `repobox/platform/`.

**The token is bucket-scoped, never account-wide.** R2 scopes a token to a bucket, not a prefix, so
the token in `/repobox` can read and write every object in `REPOBOX_R2_BUCKET`. Choosing the bucket
is therefore a blast-radius decision, and the rule is: **an artifact or observability bucket over a
live application-data bucket, always.** An application bucket is reachable from the app's own
file-storage surface; one listing or traversal defect there turns a database dump into a full
tenant disclosure. An observability bucket is read only by Loki/Mimir/Tempo over their query APIs,
which never hand back a raw object.

**Do not put these keys in a folder that syncs to a runtime.** `/repobox` is deliberately outside
the Infisical→Railway sync allow-list (`/shared`, `/api`, `/docs`, `/frontend` in platform). A key
written to `/r2` or `/api` lands on `api`, `worker` and `outbox` within about 30 seconds and
redeploys them; a dump credential on an application process is exactly what the bucket rule above
exists to prevent.

**Not every environment gets a set.** If no bucket-scoped token exists in an environment's scope,
that environment does not support repobox dumps — write nothing rather than reusing another
environment's token. A repo with only a preprod set is a normal, complete adoption.

---

## Object layout

Everything lives under `REPOBOX_R2_PREFIX`. The prefix is the tenancy boundary inside a shared
bucket; repobox never writes outside it and never lists above it.

```
repobox/<workspace_id>/
  dumps/<source_env>/<UTC yyyymmddTHHMMSSZ>/preprod.dump
  dumps/<source_env>/<UTC yyyymmddTHHMMSSZ>/preprod.dump.meta.json
  dumps/<source_env>/<UTC yyyymmddTHHMMSSZ>/preprod.dump.manifest.json
  dumps/<source_env>/latest.json
  snapshots/<provider>/<snapshot_name>.json
```

`<source_env>` is the environment the data came **from** (`preprod`), not the environment whose
Infisical scope holds the keys. They usually match; when they do not, the directory name wins.

| Object | Contents |
|---|---|
| `preprod.dump` | `pg_dump --format=custom --no-owner`, byte-compatible with the in-sandbox `pg_restore` |
| `preprod.dump.meta.json` | **exactly** the eight RLS gate keys, nothing else |
| `preprod.dump.manifest.json` | provenance: `source`, `source_secret_ref`, `dumped_at`, `pg_dump_version`, `pg_dump_args`, `size_bytes`, `sha256` |
| `latest.json` | `{"path": "dumps/<source_env>/<ts>", "sha256": ..., "dumped_at": ...}` |
| `snapshots/<provider>/<name>.json` | optional; records which dump a provider-side data snapshot was built from |

**`meta.json` holds the eight gate keys and nothing else.** The supervisor computes
`set(source_keys) - set(restored_keys)` over *every* key in that file and exits non-zero on any key
the restored database does not also produce — that gate lives in `scripts/modal_neura_start.sh`,
which is a **consuming-repo checkout artifact** and not a file in this repository (a checkout
without it is refused `hosted_start_script_missing`). A `sha256` key
there is a guaranteed `FATAL: RLS fingerprint incomplete`. That is why provenance lives in a
sidecar manifest and not in the meta file, and why a refresh job must copy only the meta file into
the image.

The eight keys: `policy_digest`, `rls_flags_digest`, `policy_count`, `unprotected_org_id_tables`,
`unprotected_org_id_table_list`, `rls_without_force_tables`, `rls_without_force_table_list`,
`weak_tenant_policy_list`.

---

## The rules

**1. `latest.json` is a pointer, never a copy.** It names a timestamped directory; it does not
duplicate the dump. Publishing a new dump is: write the timestamped directory in full, verify it,
then overwrite `latest.json` — a single small PUT, which R2 makes atomic. A consumer that reads
`latest.json` either sees the old directory or the new one, never a half-written `latest/`. A
mirrored `latest/` directory of real objects would double storage, double the PII footprint, and
introduce a window where `latest/preprod.dump` and `latest/preprod.dump.meta.json` come from
different runs.

**2. Consumers verify `sha256` from the manifest before restoring.** Read the manifest, hash the
downloaded dump, compare. A truncated or partially uploaded dump restores *cleanly* and passes the
RLS gate perfectly well — the gate checks policy posture, not row counts — so the hash is the only
thing standing between a silent partial dump and a sandbox that looks fine and is missing half its
rows. Fail loudly on mismatch; do not fall back to the previous timestamped directory.

**3. Dump and meta come from the same source read.** They are refreshed together or not at all. A
meta file fingerprinting a database state the dump does not contain makes the supervisor's parity
gate meaningless — it would compare the restored database against a fingerprint of something else
and either pass wrongly or fail for a reason nobody can diagnose. If the gate query fails, discard
the dump too.

**4. Retention is the producer's job.** Keep the last **N = 10** timestamped directories per
`<source_env>`; delete older ones in the same run that publishes a new one, after `latest.json` is
swapped. R2 bucket-level lifecycle rules are not available here because the bucket is shared —
a lifecycle rule would apply to the bucket's other tenants too. An unbounded dump history is an
unbounded, indefinitely retained copy of production-adjacent tenant data; the producer is the only
party that knows which directories are its own.

---

## How repobox reads it

One command, at the boundary. Repobox does not call Infisical per-key and does not cache the
credential to disk:

```bash
infisical export --env <env> --path /repobox --format dotenv
```

That yields the six `REPOBOX_R2_*` keys as environment variables, which the S3 client consumes
directly (`AWS_ACCESS_KEY_ID` ← `REPOBOX_R2_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` ←
`REPOBOX_R2_SECRET_ACCESS_KEY`, `AWS_DEFAULT_REGION=auto`, `--endpoint-url $REPOBOX_R2_ENDPOINT`).
That one export also yields the bundle's other names; take the six and ignore the rest.
Any of the six absent ⇒ this repo does not support repobox dumps in this environment; say so and stop.
Do not fall back to any other bucket or any other credential.

Read path:

1. `GET ${REPOBOX_R2_PREFIX}dumps/<source_env>/latest.json` → `path`, `sha256`.
2. `GET <path>/preprod.dump.manifest.json`; assert its `sha256` equals the pointer's.
3. `GET <path>/preprod.dump`; hash it; assert equality (rule 2).
4. `GET <path>/preprod.dump.meta.json`; copy it — and only it — next to the dump for the gate.

Never log a credentialled URL. Presign if a URL must cross a process boundary, with the shortest
TTL that works, and treat the presigned URL as the secret it is.

## How the scheduled refresh job writes it

The producer runs outside the application's runtime — a GitHub Actions cron in the consuming repo,
not a service in the environment whose data it is dumping. A cron service inside that Railway
project would put the dump credential and the dump bucket back on the application's side of the
boundary the bucket rule draws.

Write path, in order:

1. `pg_dump` from the narrow read-only `BYPASSRLS` role — the producer-only
   `SANDBOX_SOURCE_DATABASE_URL` in `/repobox` — `--format=custom --no-owner`.
2. Run the RLS gate against the **same** connection; write `preprod.dump.meta.json` with the eight
   keys only. Either both artifacts exist or the run fails (rule 3).
3. Write `preprod.dump.manifest.json` — sha256, size, `dumped_at`, `pg_dump_version`, the source
   role, and `source_secret_ref` naming the Infisical URI rather than the credential.
4. `PUT` all three under `${REPOBOX_R2_PREFIX}dumps/<source_env>/<ts>/`, then `HEAD`/`GET` the dump
   back and compare hashes before doing anything else.
5. Overwrite `${REPOBOX_R2_PREFIX}dumps/<source_env>/latest.json` (rule 1).
6. Prune to the last 10 timestamped directories (rule 4).

Fail loudly on a non-zero `pg_dump`, a missing gate key, a hash mismatch, or a dump smaller than
~80 % of the previous run. The silent partial dump is the failure mode that matters and it is
invisible to every other check in the chain.

Credentials for the job come from an Infisical machine identity reading `<env>:/repobox` at run
time — not duplicated into GitHub Actions repo secrets, which is exactly the drift Infisical-as-
sole-source-of-truth exists to prevent.

---

## Consuming repo checklist

A repo's `TESTING-WITH-REPOBOX.md` §5 must carry these four lines, verbatim in substance:

- Repobox dump artifacts for this repo live at `repobox/<workspace_id>/` in
  `REPOBOX_R2_BUCKET`; the six `REPOBOX_R2_*` keys in Infisical `<env>:/repobox` are the only way
  to reach them.
- Read them with `infisical export --env <env> --path /repobox --format dotenv`; never echo a
  value, a presigned URL, or a credentialled endpoint into a transcript, a log, or a PR comment.
- Verify `sha256` from `preprod.dump.manifest.json` before any restore, and resolve the dump
  through `dumps/<source_env>/latest.json` rather than hard-coding a timestamp.
- The bucket is shared and the token is bucket-scoped: the credential grants read and write over
  every object in it, so it belongs to the refresh job and the sandbox supervisor and to nothing
  else — in particular, not to any application service's environment.
