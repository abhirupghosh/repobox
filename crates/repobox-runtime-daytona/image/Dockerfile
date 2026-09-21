# syntax=docker/dockerfile:1
#
# Neura sandbox base snapshot — Daytona.
#
# TOOLCHAIN ONLY. No application code, no data, no secrets, no .npmrc.
# Code is uploaded into the running sandbox at launch (Daytona decouples image
# identity from code identity), which is the structural difference from the
# Modal bake in crates/repobox-runtime-modal/python/image.py.
#
# Every downloaded artifact below is pinned to an exact version and verified
# against a sha256 published by its upstream. See PINS.md for the table and the
# bump procedure. apt packages are authenticated by the Debian/PGDG repository
# signatures rather than a per-file sha256; PINS.md records why.
#
# Layer order is cache-optimised: the layers that change least often are first.

# --- Base -------------------------------------------------------------------
# image.py uses modal.Image.debian_slim(python_version="3.12"), i.e. Debian +
# CPython 3.12. The official python:3.12.13-slim-bookworm is the same shape and
# additionally matches platform/.python-version (3.12.13) exactly.
FROM --platform=linux/amd64 python:3.12.13-slim-bookworm@sha256:4766d8b510c428e595d74b9cc5bbb2fae8e26316fffb4adc89908d79aacd58a2

SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

ENV DEBIAN_FRONTEND=noninteractive \
    LANG=C.UTF-8 \
    PIP_DISABLE_PIP_VERSION_CHECK=1

# --- 1. apt base packages ---------------------------------------------------
# Exactly image.py:42-57, plus `locales` (postgresql-18 depends on it),
# `xz-utils` (the Node tarball), `sudo` (the non-root daytona user) and
# `zstd` — the worktree sync lands as a tar+zstd archive and GNU tar shells
# out to the `zstd` binary for `--zstd`. Without it the extract dies with
# `tar (child): zstd: Cannot exec`. Modal never needed it: the code was an
# image layer, not an upload. Measured 2026-09-19.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bash \
      build-essential \
      ca-certificates \
      curl \
      git \
      gnupg \
      libmagic1 \
      locales \
      lsb-release \
      nginx \
      openssl \
      procps \
      redis-server \
      sed \
      sudo \
      unzip \
      xz-utils \
      zstd \
 && rm -rf /var/lib/apt/lists/*

# --- 2. PostgreSQL 18 + pgvector (PGDG) -------------------------------------
# Pinned to 18.4, matching Xata preprod 18.4 — the reason PG_MAJOR is 18 at all
# (modal_neura_sandbox.py:226). The PGDG signing key is sha256-verified
# before it is trusted; image.py trusts it on URL alone.
ARG PG_MAJOR=18
ARG PG_VERSION=18.4-1.pgdg12+1
ARG PGVECTOR_VERSION=0.8.6-1.pgdg12+1
ARG PGDG_SUITE=bookworm
ARG PGDG_KEY_SHA256=0144068502a1eddd2a0280ede10ef607d1ec592ce819940991203941564e8e76

RUN install -d /usr/share/postgresql-common/pgdg \
 && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc \
      -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc \
 && echo "${PGDG_KEY_SHA256}  /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc" | sha256sum -c - \
 && echo "deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] https://apt.postgresql.org/pub/repos/apt ${PGDG_SUITE}-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      "postgresql-${PG_MAJOR}=${PG_VERSION}" \
      "postgresql-client-${PG_MAJOR}=${PG_VERSION}" \
      "postgresql-${PG_MAJOR}-pgvector=${PGVECTOR_VERSION}" \
 && rm -rf /var/lib/apt/lists/* \
 && test -f "/usr/share/postgresql/${PG_MAJOR}/extension/vector.control"
# NOTE: image.py also installs `postgresql-contrib-18`. On PGDG bookworm that
# is a *virtual* package Provided by postgresql-18 itself, so it cannot carry a
# version pin and installing postgresql-18 already satisfies it.

ENV NEURA_PG_MAJOR=18
ENV PATH=/usr/lib/postgresql/18/bin:$PATH

# --- 3. MinIO server + mc ---------------------------------------------------
# dl.min.io, which image.py uses, now answers HTTP 410 for both binaries — the
# certified bake's download URLs are dead. These come from the GitHub release
# assets, with the upstream-published .sha256sum values.
ARG MINIO_RELEASE=RELEASE.2025-09-07T16-13-09Z
ARG MINIO_SHA256=7c5bd8512c6e966455b1d198209358b2d191c77a83ab377c4073281065fb855f
ARG MC_RELEASE=RELEASE.2025-08-13T08-35-41Z
ARG MC_SHA256=01f866e9c5f9b87c2b09116fa5d7c06695b106242d829a8bb32990c00312e891

RUN curl -fsSL "https://github.com/minio/minio/releases/download/${MINIO_RELEASE}/minio.linux-amd64.${MINIO_RELEASE}" \
      -o /tmp/minio \
 && echo "${MINIO_SHA256}  /tmp/minio" | sha256sum -c - \
 && install -m 0755 /tmp/minio /usr/local/bin/minio \
 && curl -fsSL "https://github.com/minio/mc/releases/download/${MC_RELEASE}/mc.linux-amd64.${MC_RELEASE}" \
      -o /tmp/mc \
 && echo "${MC_SHA256}  /tmp/mc" | sha256sum -c - \
 && install -m 0755 /tmp/mc /usr/local/bin/mc \
 && rm -f /tmp/minio /tmp/mc \
 && minio --version \
 && mc --version

# --- 4. Temporal CLI --------------------------------------------------------
# Replaces `curl -fsSL https://temporal.download/cli.sh | sh`.
ARG TEMPORAL_VERSION=1.9.1
ARG TEMPORAL_SHA256=09a0326a51db84d02735e53542b9ebd8c4758daf47482a9ab0abce15844e60d5

RUN curl -fsSL "https://github.com/temporalio/cli/releases/download/v${TEMPORAL_VERSION}/temporal_cli_${TEMPORAL_VERSION}_linux_amd64.tar.gz" \
      -o /tmp/temporal.tgz \
 && echo "${TEMPORAL_SHA256}  /tmp/temporal.tgz" | sha256sum -c - \
 && tar -xzf /tmp/temporal.tgz -C /tmp temporal \
 && install -m 0755 /tmp/temporal /usr/local/bin/temporal \
 && rm -f /tmp/temporal.tgz /tmp/temporal \
 && temporal --version

# --- 5. Node 22 + pnpm 11 + bun 1.3.14 --------------------------------------
# Node comes from the nodejs.org tarball + SHASUMS256.txt, not the NodeSource
# `setup_22.x | bash` pipe. bun is pinned to 1.3.14 to honour the frontend's
# own "packageManager": "bun@1.3.14" / "engines": {"bun": "1.3.x"} — the Modal
# bake installs whatever bun.sh serves and silently violates that pin.
ARG NODE_VERSION=22.23.2
ARG NODE_SHA256=d60acfe00a2932254bb0ad20e01b0d74397a0875595de719654b214f4b03f307
ARG PNPM_VERSION=11.27.0
ARG PNPM_SHA256=40a32515a25507f8f226dfbbe25380e2f053944c2ecc64c0c1cb98b41cbb91ef
ARG BUN_VERSION=1.3.14
ARG BUN_SHA256=951ee2aee855f08595aeec6225226a298d3fea83a3dcd6465c09cbccdf7e848f

RUN curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
      -o /tmp/node.tar.xz \
 && echo "${NODE_SHA256}  /tmp/node.tar.xz" | sha256sum -c - \
 && tar -xJf /tmp/node.tar.xz -C /usr/local --strip-components=1 \
      --exclude CHANGELOG.md --exclude LICENSE --exclude README.md \
 && rm -f /tmp/node.tar.xz \
 && curl -fsSL "https://registry.npmjs.org/pnpm/-/pnpm-${PNPM_VERSION}.tgz" -o /tmp/pnpm.tgz \
 && echo "${PNPM_SHA256}  /tmp/pnpm.tgz" | sha256sum -c - \
 && npm install -g --no-audit --no-fund /tmp/pnpm.tgz \
 && rm -f /tmp/pnpm.tgz \
 && curl -fsSL "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-linux-x64.zip" \
      -o /tmp/bun.zip \
 && echo "${BUN_SHA256}  /tmp/bun.zip" | sha256sum -c - \
 && unzip -q /tmp/bun.zip -d /tmp/bun \
 && install -m 0755 /tmp/bun/bun-linux-x64/bun /usr/local/bin/bun \
 && ln -sf /usr/local/bin/bun /usr/local/bin/bunx \
 && rm -rf /tmp/bun.zip /tmp/bun \
 && node --version && npm --version && pnpm --version && bun --version

# --- 6. uv ------------------------------------------------------------------
# Replaces `curl -LsSf https://astral.sh/uv/install.sh | sh`. Installed to
# /usr/local/bin rather than /root/.local/bin so a non-root sandbox user sees
# it without a symlink into root's home.
ARG UV_VERSION=0.12.17
ARG UV_SHA256=fa82fd8dde8e8eefdecada6aa0889666556cfceb690d06e0c3bca49eb3070a63

RUN curl -fsSL "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-x86_64-unknown-linux-gnu.tar.gz" \
      -o /tmp/uv.tgz \
 && echo "${UV_SHA256}  /tmp/uv.tgz" | sha256sum -c - \
 && tar -xzf /tmp/uv.tgz -C /tmp \
 && install -m 0755 /tmp/uv-x86_64-unknown-linux-gnu/uv /usr/local/bin/uv \
 && install -m 0755 /tmp/uv-x86_64-unknown-linux-gnu/uvx /usr/local/bin/uvx \
 && rm -rf /tmp/uv.tgz /tmp/uv-x86_64-unknown-linux-gnu \
 && uv --version

# --- 7. VNC / desktop stack -------------------------------------------------
# Daytona's VNC-capable custom images need xvfb + a desktop + x11vnc + noVNC +
# dbus. chromium is the desktop browser. Deliberately last among the install
# layers: it is the largest and the most likely to be dropped if the snapshot
# has to fit a smaller disk class.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      chromium \
      ffmpeg \
      xauth \
      dbus-x11 \
      novnc \
      websockify \
      x11vnc \
      xfce4 \
      xfce4-terminal \
      xvfb \
 && rm -rf /var/lib/apt/lists/*

# The worker itself is uploaded per session; only its pinned dependencies and
# matching Chromium build belong in the shared toolchain image.
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/repobox-browser/browsers
COPY browser/package.json browser/package-lock.json /opt/repobox-browser/
RUN cd /opt/repobox-browser \
 && npm ci --ignore-scripts --omit=dev --no-audit --no-fund \
 && node node_modules/playwright/cli.js install --with-deps chromium \
 && chmod -R a+rX /opt/repobox-browser

ENV VNC_RESOLUTION=1440x900 \
    DISPLAY=:0

# --- 8. Users and directories ----------------------------------------------
# Daytona's own images use a non-root `daytona` user with home /home/daytona,
# selected per-sandbox via CreateSandboxFromImageParams.os_user. It is optional:
# omitting os_user runs as the image's USER. We create the user so os_user works,
# but leave the image USER as root, because the certified supervisor needs root
# (it runs initdb via `su postgres`, writes /usr/local, and chowns /tmp/pgdata).
RUN groupadd -g 1000 daytona \
 && useradd -m -u 1000 -g 1000 -s /bin/bash -d /home/daytona daytona \
 && echo 'daytona ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/daytona \
 && chmod 0440 /etc/sudoers.d/daytona \
 && install -d -m 0777 /workspace /tmp/neura-logs \
 && chown daytona:daytona /workspace \
 && install -d -m 0755 /home/daytona \
 && chown -R daytona:daytona /home/daytona

# Record what apt actually resolved, so a built snapshot can be audited later.
RUN { echo "# resolved at build time"; \
      dpkg-query -W -f='${Package}=${Version}\n' \
        chromium ffmpeg xauth nginx redis-server novnc x11vnc xvfb xfce4 dbus-x11 \
        postgresql-18 postgresql-client-18 postgresql-18-pgvector 2>/dev/null; \
    } > /etc/neura-image-pins.txt

WORKDIR /workspace
USER root
CMD ["/bin/bash"]
