# Runbook: rebuild the Daytona base snapshot

The base snapshot is **toolchain-only — no code, no data, no secrets** ([ADR 0002](../decisions/0002-runtime-daytona.md) §7d).
Code is cloned into the sandbox at `stack up`; preprod data is restored at boot from the R2 dump.
A staging push therefore never needs a new snapshot.

## When to run it

Rebuild **only** when `crates/repobox-runtime-daytona/image/Dockerfile` or its pinned versions
(`PINS.md`, mirrored as `ARG` defaults and asserted by `build.sh`) change.

Do **not** rebuild for: a code change in any repo, a new preprod dump, a stale sandbox, or a
snapshot that has merely deactivated — see *Re-activation* below.

## Steps

1. Export the key. `source ~/.neura/daytona.env` so `DAYTONA_API_KEY` is set. `uv` must be on
   `PATH`, and `docker` unless you pass `--skip-local`.
2. Build and smoke locally first. This is the only step that catches a pin mismatch before
   anything reaches Daytona:

   ```sh
   crates/repobox-runtime-daytona/image/build.sh
   ```

   It builds `neura-sandbox-base:dev` and asserts every pinned toolchain version. Any mismatch
   exits non-zero. Fix the pin, do not proceed.
3. Publish:

   ```sh
   crates/repobox-runtime-daytona/image/publish.sh
   ```

   It re-runs `build.sh` (skip with `--skip-local`), then creates the snapshot with
   `CreateSnapshotParams.resources` at **4 vCPU / 8 GiB / 10 GiB disk** — the only place that
   shape can be set for snapshot-derived sandboxes — with `timeout=0`, because the SDK's 60 s
   default is far too short for an image build.
4. Read the last line. It prints `state=` and `size=`. The script exits non-zero unless the
   snapshot is `ACTIVE`.

## Name convention

`neura-base-YYYYMMDD`, then `-2`, `-3` … for repeats on the same day; `publish.sh` picks the
next free suffix itself. `--name NAME` overrides it and refuses a name that already exists.
Daytona rejects the tags `latest`, `lts` and `stable`; the script refuses them first.

The suffix is not cosmetic: `neura-base-20260919-2` exists because the first build of that day
lacked `zstd`.

## Verify

Create one sandbox from the new snapshot and delete it. Cold create from an existing snapshot is
about 2–3 s, so a hang is a failure, not slowness. Roll back by pointing the launch at the
previous tag (`--snapshot NAME`); the old snapshot is untouched by a new build.

## Deactivation after two weeks

**A snapshot auto-deactivates after two weeks of disuse** and cannot create a sandbox until it is
re-activated. That surfaces as `hosted_snapshot_inactive` (exit 2) — a different code from
`hosted_snapshot_missing`, precisely so nobody rebuilds a snapshot that is sitting right there.

Re-activate rather than rebuild:

```sh
uv run --with daytona python - <<'PY'
from daytona import Daytona
d = Daytona()
snap = d.snapshot.get("neura-base-20260919-2")
d.snapshot.activate(snap)
print(d.snapshot.get(snap.name).state)
PY
```

Wait for `ACTIVE`, then retry the launch.

A **resume** never needs this: it launches by recorded sandbox id and touches no snapshot at all
(ADR 0002 §7b). If a resume reports `hosted_snapshot_inactive`, that is a bug, not an operations
task.
