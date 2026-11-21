# Pinned artifacts — Neura sandbox base image

Every artifact the [`Dockerfile`](./Dockerfile) downloads, the exact version it is pinned to,
the sha256 it is verified against, and where that sha256 came from. Verified 2026-09-19.

This file is the human-readable table; the machine-readable pins are the `ARG` defaults in the
Dockerfile, and `build.sh` re-asserts them against the running container. **When you bump a pin,
change all three.**

## Base image

| Artifact | Pin | Digest | Source |
|---|---|---|---|
| `python:3.12.13-slim-bookworm` | 3.12.13 | `sha256:4766d8b510c428e595d74b9cc5bbb2fae8e26316fffb4adc89908d79aacd58a2` | Docker Hub manifest-list digest (`registry.hub.docker.com/v2/repositories/library/python/tags/3.12.13-slim-bookworm`) |

Chosen over bare `debian:bookworm-slim` because the Modal bake is
`modal.Image.debian_slim(python_version="3.12")` — Debian **plus** CPython 3.12 — and bookworm's
own `python3` is 3.11. 3.12.13 is exactly `platform/.python-version`.

## Downloaded binaries — all sha256-verified

| Artifact | Version | sha256 | Checksum source |
|---|---|---|---|
| MinIO server | `RELEASE.2025-09-07T16-13-09Z` | `7c5bd8512c6e966455b1d198209358b2d191c77a83ab377c4073281065fb855f` | `https://github.com/minio/minio/releases/download/RELEASE.2025-09-07T16-13-09Z/minio.linux-amd64.RELEASE.2025-09-07T16-13-09Z.sha256sum` |
| MinIO `mc` | `RELEASE.2025-08-13T08-35-41Z` | `01f866e9c5f9b87c2b09116fa5d7c06695b106242d829a8bb32990c00312e891` | `https://github.com/minio/mc/releases/download/RELEASE.2025-08-13T08-35-41Z/mc.linux-amd64.RELEASE.2025-08-13T08-35-41Z.sha256sum` |
| Temporal CLI | `1.9.1` | `09a0326a51db84d02735e53542b9ebd8c4758daf47482a9ab0abce15844e60d5` | `https://github.com/temporalio/cli/releases/download/v1.9.1/checksums.txt` |
| Node.js | `22.23.2` (LTS "Jod") | `d60acfe00a2932254bb0ad20e01b0d74397a0875595de719654b214f4b03f307` | `https://nodejs.org/dist/v22.23.2/SHASUMS256.txt` (`node-v22.23.2-linux-x64.tar.xz`) |
| pnpm | `11.27.0` | `40a32515a25507f8f226dfbbe25380e2f053944c2ecc64c0c1cb98b41cbb91ef` | computed from `https://registry.npmjs.org/pnpm/-/pnpm-11.27.0.tgz`; npm's own `dist.integrity` for the same tarball is `sha512-rRKCFGO7FDKV8fo+zed6a5uXp5kDhtqAD/V7/8OWTcZLexx1WdXb5cM3rqZZ7ZyJN9Q3C9GYyiAJvG+gJJgI5w==` |
| bun | `1.3.14` | `951ee2aee855f08595aeec6225226a298d3fea83a3dcd6465c09cbccdf7e848f` | `https://github.com/oven-sh/bun/releases/download/bun-v1.3.14/SHASUMS256.txt` (`bun-linux-x64.zip`) |
| uv | `0.12.17` | `fa82fd8dde8e8eefdecada6aa0889666556cfceb690d06e0c3bca49eb3070a63` | `https://github.com/astral-sh/uv/releases/download/0.12.17/uv-x86_64-unknown-linux-gnu.tar.gz.sha256` |
| PGDG signing key | `ACCC4CF8.asc` | `0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76` | computed from `https://www.postgresql.org/media/keys/ACCC4CF8.asc` — PostgreSQL does not publish a checksum for it, so this is a trust-on-first-use pin that at least detects later substitution. `image.py` trusts the URL alone. |

### bun deserves a callout

`neura-frontend/package.json` declares `"packageManager": "bun@1.3.14"` and
`"engines": {"bun": "1.3.x"}`. The Modal bake runs `curl -fsSL https://bun.sh/install | bash`,
which installs whatever is current and would today violate that pin silently. This image installs
1.3.14. (Related: memory `frontend-gate-wrong-bun-on-path` — the frontend gate really does fail on
the wrong bun.)

### MinIO's download host is gone

`image.py:88-94` fetches `https://dl.min.io/server/minio/release/linux-amd64/{minio,mc}`.
As of 2026-09-19 **both return HTTP 410 Gone**, as does `minio.sha256sum` on the same host. The
certified Modal bake can no longer be reproduced from a cold cache. This image sources both
binaries from the GitHub release assets instead. Note also that `minio/minio`'s newest tag
(`RELEASE.2025-10-15T17-29-55Z`) ships **no** binary assets at all — `RELEASE.2025-09-07T16-13-09Z`
is the newest release with a linux-amd64 binary, and `mc`'s is `RELEASE.2025-08-13T08-35-41Z`.
**Treat MinIO as an upstream at risk and plan a vendored mirror** (R2 is the org's artifact store).

## apt packages — authenticated, version-pinned only for PostgreSQL

| Package set | Pin | Verification |
|---|---|---|
| `postgresql-18`, `postgresql-client-18` | `18.4-1.pgdg12+1` | PGDG repo signature (key sha256-pinned above) |
| `postgresql-18-pgvector` | `0.8.6-1.pgdg12+1` | same |
| Debian base set (`bash build-essential ca-certificates curl git gnupg libmagic1 locales lsb-release nginx openssl procps redis-server sed sudo unzip xz-utils`) | suite `bookworm` | Debian repo signature |
| VNC/desktop and capture set (`chromium ffmpeg xauth dbus-x11 novnc websockify x11vnc xfce4 xfce4-terminal xvfb`) | suite `bookworm` | Debian repo signature |

**PostgreSQL is pinned to 18.4 on purpose**: `PG_MAJOR = 18` was chosen to match Xata preprod
18.4 (`modal_neura_sandbox.py:226`); the dump restore that needed it was removed, and the
pin stays so the seeded schema runs on the same major as the shared environment. PGDG bookworm currently also offers 18.3 and 18.6.

`postgresql-contrib-18` (which `image.py` installs by name) is a **virtual** package Provided by
`postgresql-18` itself on PGDG bookworm. It cannot take a version pin, and installing
`postgresql-18` already satisfies it, so it is not listed explicitly.

### What is *not* version-pinned, and why

The Debian base and VNC package sets are pinned to the **suite** (`bookworm`), not to exact
versions. This is deliberate:

- Debian and PGDG apt metadata is GPG-signed end to end, so the integrity property a sha256 would
  give is already present — a per-file sha256 would add nothing.
- Debian's stable and security pockets **delete superseded versions**. Pinning `chromium=` or
  `nginx=` to an exact version makes the build fail, not reproduce, the first time a security
  update lands. `chromium` in particular is rebuilt every few weeks.

Instead the build records what apt actually resolved into **`/etc/neura-image-pins.txt`** inside
the image, so a snapshot can be audited after the fact. If byte-reproducibility ever becomes a
requirement, the route is `snapshot.debian.org` with a frozen timestamp, not per-package pins.

## Browser automation toolchain

The browser worker uses Playwright **1.60.0**, pinned with its transitive package
integrity hashes in `../browser/package-lock.json`. Both image scripts stage only
that lockfile, its package manifest and the Dockerfile into a temporary build
context. They do not send browser profiles, node_modules or application files.

`npm ci --ignore-scripts` verifies the locked npm tarballs. Playwright's explicit
Chromium install downloads the browser revision named by that exact package;
this revision is pinned by Playwright, not by a separately maintained sha256 in
this Dockerfile. The browser files live at
`/opt/repobox-browser/browsers`, and the Node packages at
`/opt/repobox-browser/node_modules`. `ffmpeg` and `xauth` use the signed Debian
bookworm package policy described above. `build.sh` verifies the Playwright
version and launches its Chromium for a real screenshot smoke check.

When changing Playwright, update `../browser/package.json`, regenerate its
lockfile, update `PLAYWRIGHT_VERSION` in `build.sh` and
`../python/browser_sidecar.py`, and repeat the worker's recording tests. Existing
sandboxes without these dependencies receive `browser_dependencies_missing`.
Use `repobox browser setup -e ENV` to explicitly install the same committed pins
into an existing sandbox. Setup preserves browser profiles and evidence, requires
the base snapshot's Node/npm tools and root privileges for Debian dependencies,
and refuses dependency changes while an owned browser is running. Browser open
does not install dependencies implicitly.

## How to bump a pin

1. Look up the new version and its upstream checksum:
   - MinIO / mc: `curl -fsSL https://github.com/minio/minio/releases/download/<REL>/minio.linux-amd64.<REL>.sha256sum`
   - Temporal: `curl -fsSL https://github.com/temporalio/cli/releases/download/v<X>/checksums.txt | grep linux_amd64`
   - Node: `curl -fsSL https://nodejs.org/dist/v<X>/SHASUMS256.txt | grep linux-x64.tar.xz`
   - bun: `curl -fsSL https://github.com/oven-sh/bun/releases/download/bun-v<X>/SHASUMS256.txt | grep '^.*bun-linux-x64.zip'`
   - uv: `curl -fsSL https://github.com/astral-sh/uv/releases/download/<X>/uv-x86_64-unknown-linux-gnu.tar.gz.sha256`
   - pnpm: `curl -fsSL https://registry.npmjs.org/pnpm/-/pnpm-<X>.tgz | sha256sum`
   - PostgreSQL: `curl -fsSL https://apt.postgresql.org/pub/repos/apt/dists/bookworm-pgdg/main/binary-amd64/Packages.gz | zcat | grep -A2 '^Package: postgresql-18$'`
2. Edit the matching `ARG` default in the `Dockerfile`.
3. Edit the matching variable at the top of `build.sh` (it re-asserts every pin at smoke time).
4. Edit the table above.
5. `./build.sh` — a stale checksum fails the layer, a stale version fails the smoke.

A bun bump must additionally agree with `neura-frontend/package.json` `packageManager`, and a
PostgreSQL major bump must agree with `NEURA_PG_MAJOR` (the supervisor defaults to **16** if that
env var is missing — `modal_neura_start.sh:295`).

## Sandbox user

Daytona's own images use a non-root `daytona` user at `/home/daytona`, selected per sandbox via
`CreateSandboxFromImageParams.os_user` (`daytona/common/daytona.py:189-209`). `os_user` is optional;
omitting it runs as the image's `USER`. Daytona's docs prescribe "install as root, then create the
user, chown the workdir, then `USER`".

This image **creates `daytona` (uid/gid 1000, passwordless sudo, owns `/workspace`) but leaves
`USER root`**, because the certified supervisor needs root: it runs `initdb` via `su postgres`,
chowns `/tmp/pgdata` and `/tmp/pg-logs`, and writes outside any user home. The launcher can select
either by setting or omitting `os_user`. Revisit if and when `start.sh` is de-rooted.
