# Runbook: Daytona sandbox lifecycle

A Daytona sandbox is **long-lived per worktree**, not ephemeral per launch
([ADR 0002](../decisions/0002-runtime-daytona.md) §7). Its preview hostname is compiled into the
frontend bundle and registered with WorkOS, so deleting it destroys real work. Treat deletion as
the exceptional operation it is.

## The intervals, and what each one does

| Setting | Value | Effect |
|---|---|---|
| `auto_stop_interval` | 60 min | Stops an idle sandbox. **Fires even with internal processes running.** |
| `auto_archive_interval` | 7 days stopped | Moves it to cold storage. **An archived sandbox is not billed.** |
| `auto_delete_interval` | disabled | Nothing deletes a sandbox on a timer. |
| `ttl_minutes` | disabled | No wall-clock kill mid-life. |

Because auto-delete is off, **`stack prune` is the sole deletion authority**, with a 30-day floor
for Daytona records.

## Keeping one alive

Activity accounting is asymmetric: **preview traffic counts** (a health probe, an open browser
tab) and **toolbox calls count**, but **plain SDK polls do not**. A status-polling loop keeps
nothing alive.

- `stack sync --watch` refreshes activity per applied batch and on a 15-minute idle timer.
- `stack status` refreshes it.
- The readiness gate refreshes it when a probe returns `000`.

If a sandbox stops under a long cold boot, that is the auto-stop window closing against a boot that
includes a frontend build. Resume and let the gate run again.

## Stop, resume, delete

```sh
repobox stack down                 # STOPS the sandbox; keeps the record
repobox stack up --runtime daytona # RESUMES the same sandbox
repobox stack down --delete        # DELETES it; not reversible
```

`down` and `down --delete` are one keystroke apart and are not the same operation. `--delete`
destroys the synced worktree, the built bundle and the registered hostname, and the next launch
needs a fresh [WorkOS registration](daytona-workos-redirect.md).

A Modal sandbox has no stopped state, so `down` always terminates it there and `--delete` changes
nothing.

## What survives a stop/start

| Survives | Does not survive |
|---|---|
| The filesystem, **including `/tmp`**: the three clones, `.venv`, `node_modules`, the Next build, the Postgres cluster, the MinIO data dir | The preview token — it **rotates on every stop/start** |
| The sandbox id and its preview hostnames | Running processes; a resume re-boots the supervisor |
| The launch record, including `synced_commits` | — |

`/`, `/tmp` and `/workspace` are one 10 GiB overlay filesystem: there is no tmpfs and no separate
volume, so nothing in the sandbox is scratch space and every byte anywhere counts against the one
cap. A sandbox stopped overnight comes back with `/tmp/pgdata`, `/tmp/temporal.db` and the URL
files still in place.

Warm resume is measured: backend healthy at +15 s, frontend build at +71 s on a warm tree, against
minutes from cold.

Two consequences. First, never persist or cache a preview token; re-fetch it. Second, every resume
passes `SANDBOX_RESET=1` so the supervisor tears its own state down first — without it a warm
re-boot dies on `initdb`'s completion guard under `set -e`.

## Recover or adopt a sandbox

- **Stopped is not absent.** `hosted_sandbox_stopped` (exit 1) means resume, not `stack down`. It
  is a different code from Modal's `hosted_sandbox_exited` and from `hosted_supervisor_exited`.
- **A healthy sandbox serving 502 forever** is a dead supervisor, not a dead sandbox: nginx binds
  last. The readiness gate fails fast with `hosted_supervisor_exited` rather than burning its
  budget. Resume with `stack up --runtime daytona` and read `stack logs`.
- **An ambiguous create** — a timeout or a dropped response — keeps the record and makes one
  best-effort recovery lookup, adopting the sandbox id only when the listing was read to the end
  and held exactly one match for this launch. Two matches or an unreadable listing adopt nothing;
  find it in the Daytona dashboard by the launch label rather than deleting a guess.
- **Archived is recoverable and unbilled.** Starting an archived sandbox restores it. The reaper
  never restores a sandbox in order to delete it.
