#!/usr/bin/env bash
# Publish the Neura sandbox base image as a Daytona snapshot.
#
#   ./publish.sh                    # build+smoke locally, then create neura-base-YYYYMMDD[-n]
#   ./publish.sh --skip-local       # trust the Dockerfile, let Daytona build it
#   ./publish.sh --name NAME        # explicit snapshot name (tags must not be latest/lts/stable)
#
# When to run it: ONLY when the Dockerfile or PINS.md changes. The base
# snapshot is toolchain-only — no code, no data, no secrets (build.sh asserts
# /workspace is empty). Code is cloned into the sandbox at `stack up`, and the
# preprod data is restored at boot from the R2 dump that
# platform/scripts/repobox_dump_refresh.sh publishes. A staging push therefore
# never needs a new snapshot.
#
# Needs: DAYTONA_API_KEY in the environment (source ~/.neura/daytona.env),
# uv, and docker unless --skip-local. Resources go on the snapshot
# (CreateSnapshotParams.resources), which is the only place the 4 vCPU / 8 GiB
# / 10 GiB shape can be set for snapshot-derived sandboxes.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SKIP_LOCAL=0
NAME=""
CPU="${SNAPSHOT_CPU:-4}"
MEMORY_GIB="${SNAPSHOT_MEMORY_GIB:-8}"
DISK_GIB="${SNAPSHOT_DISK_GIB:-10}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-local) SKIP_LOCAL=1; shift ;;
    --name) NAME="$2"; shift 2 ;;
    -h|--help) sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

[[ -n "${DAYTONA_API_KEY:-}" ]] || { echo "FATAL: DAYTONA_API_KEY unset (source ~/.neura/daytona.env)" >&2; exit 1; }
command -v uv >/dev/null || { echo "FATAL: uv not on PATH" >&2; exit 1; }

if (( ! SKIP_LOCAL )); then
  # Local build + the pinned-toolchain smoke; a pin mismatch stops here, before
  # anything reaches Daytona.
  "$HERE/build.sh"
fi

# Run from a scratch dir so nothing on the cwd's sys.path shadows a package.
SCRATCH="$(mktemp -d /tmp/repobox-publish.XXXXXX)"
trap 'rm -rf "$SCRATCH"' EXIT
cp "$HERE/Dockerfile" "$SCRATCH/Dockerfile"
mkdir "$SCRATCH/browser"
cp "$HERE/../browser/package.json" "$HERE/../browser/package-lock.json" "$SCRATCH/browser/"

export SNAPSHOT_NAME="$NAME" SNAPSHOT_CPU="$CPU" SNAPSHOT_MEMORY_GIB="$MEMORY_GIB" SNAPSHOT_DISK_GIB="$DISK_GIB"
cd "$SCRATCH" && uv run --quiet --with daytona python - <<'PY'
import datetime as dt
import os
import sys

from daytona import CreateSnapshotParams, Daytona, Image, Resources

daytona = Daytona()
existing = {s.name: s for s in daytona.snapshot.list().items}

name = os.environ["SNAPSHOT_NAME"]
if not name:
    stem = "neura-base-" + dt.datetime.now(dt.timezone.utc).strftime("%Y%m%d")
    name, n = stem, 1
    while name in existing:
        n += 1
        name = f"{stem}-{n}"
elif name in existing:
    sys.exit(f"FATAL: snapshot {name} already exists (state {existing[name].state})")
if name.rsplit(":", 1)[-1] in {"latest", "lts", "stable"}:
    sys.exit("FATAL: Daytona rejects latest/lts/stable tags")

resources = Resources(
    cpu=int(os.environ["SNAPSHOT_CPU"]),
    memory=int(os.environ["SNAPSHOT_MEMORY_GIB"]),   # GiB here, not MiB
    disk=int(os.environ["SNAPSHOT_DISK_GIB"]),
)
print(f"==> creating snapshot {name} ({resources.cpu} vCPU / {resources.memory} GiB / {resources.disk} GiB disk)")
snap = daytona.snapshot.create(
    CreateSnapshotParams(name=name, image=Image.from_dockerfile("Dockerfile"), resources=resources),
    on_logs=lambda line: print("    " + line.rstrip()),
    timeout=0,  # the default 60 s is far too short for an image build
)
snap = daytona.snapshot.get(name)
print(f"==> {snap.name}: state={snap.state} size={snap.size} id={snap.id}")
if str(snap.state).rsplit(".", 1)[-1].upper() != "ACTIVE":
    sys.exit(f"FATAL: snapshot is {snap.state}, not ACTIVE: {snap.error_reason}")
PY
