#!/usr/bin/env bash
# Build the Neura sandbox base image and smoke-test every pinned toolchain.
#
#   ./build.sh                 build + smoke
#   ./build.sh --smoke-only    smoke an already-built image
#
# Exits non-zero on any version mismatch or missing tool.
set -euo pipefail

IMAGE="${IMAGE:-neura-sandbox-base:dev}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Must equal the ARG defaults in the Dockerfile. PINS.md is the human table.
PG_VERSION_SHORT=18.4
MINIO_RELEASE=RELEASE.2025-09-07T16-13-09Z
MC_RELEASE=RELEASE.2025-08-13T08-35-41Z
TEMPORAL_VERSION=1.9.1
NODE_VERSION=22.23.2
PNPM_VERSION=11.27.0
BUN_VERSION=1.3.14
UV_VERSION=0.12.17
PYTHON_VERSION=3.12.13
PLAYWRIGHT_VERSION=1.60.0

if [[ "${1:-}" != "--smoke-only" ]]; then
  echo "==> docker build ${IMAGE}"
  BUILD_CONTEXT="$(mktemp -d /tmp/repobox-image.XXXXXX)"
  trap 'rm -rf "$BUILD_CONTEXT"' EXIT
  mkdir "$BUILD_CONTEXT/browser"
  cp "$HERE/Dockerfile" "$BUILD_CONTEXT/Dockerfile"
  cp "$HERE/../browser/package.json" "$HERE/../browser/package-lock.json" "$BUILD_CONTEXT/browser/"
  docker build --platform=linux/amd64 -t "${IMAGE}" "$BUILD_CONTEXT"
fi

echo "==> smoke: pinned toolchain versions"
set +e
docker run --rm -i --platform=linux/amd64 --entrypoint /bin/bash "${IMAGE}" -s <<SMOKE
set -uo pipefail
fail=0

# expect <label> <expected-substring> <command...>
expect() {
  local label="\$1" want="\$2"; shift 2
  local got
  if ! got="\$("\$@" 2>&1 | head -n 3 | tr '\n' ' ')"; then
    printf 'FAIL  %-14s could not run: %s\n' "\$label" "\$*"; fail=1; return
  fi
  if [[ "\$got" == *"\$want"* ]]; then
    printf 'ok    %-14s %s\n' "\$label" "\$got"
  else
    printf 'FAIL  %-14s want %q, got: %s\n' "\$label" "\$want" "\$got"; fail=1
  fi
}

# present <label> <command...>  -- version not pinned; assert it answers at all
present() {
  local label="\$1"; shift
  local got
  got="\$("\$@" 2>&1 | head -n 1)"
  if [[ -n "\$got" ]]; then
    printf 'ok    %-14s %s  (version not pinned)\n' "\$label" "\$got"
  else
    printf 'FAIL  %-14s no output from: %s\n' "\$label" "\$*"; fail=1
  fi
}

expect python3   "${PYTHON_VERSION}"   python3 --version
expect postgres  "${PG_VERSION_SHORT}" postgres --version
expect pg_restore "${PG_VERSION_SHORT}" pg_restore --version
expect minio     "${MINIO_RELEASE}"    minio --version
expect mc        "${MC_RELEASE}"       mc --version
expect temporal  "${TEMPORAL_VERSION}" temporal --version
expect node      "v${NODE_VERSION}"    node --version
expect pnpm      "${PNPM_VERSION}"     pnpm --version
expect bun       "${BUN_VERSION}"      bun --version
expect bunx      "${BUN_VERSION}"      bunx --version
expect uv        "${UV_VERSION}"       uv --version

present nginx        nginx -v
present redis-server redis-server --version
present chromium     chromium --version
present ffmpeg       ffmpeg -version
expect playwright "${PLAYWRIGHT_VERSION}" node /opt/repobox-browser/node_modules/playwright/cli.js --version
expect browser "browser-ready" node -e 'const {chromium}=require("/opt/repobox-browser/node_modules/playwright"); (async()=>{const browser=await chromium.launch({headless:true});const page=await browser.newPage();await page.setContent("<h1>Browser ready</h1>");await page.screenshot();await browser.close();console.log("browser-ready")})().catch(()=>process.exit(1));'
present x11vnc       x11vnc -version
present Xvfb         Xvfb -help
present websockify   websockify --help

# Non-version assertions the supervisor depends on.
check_file() {
  if [[ -e "\$2" ]]; then printf 'ok    %-14s %s\n' "\$1" "\$2"
  else printf 'FAIL  %-14s missing %s\n' "\$1" "\$2"; fail=1; fi
}
check_file pgvector /usr/share/postgresql/18/extension/vector.control
check_file novnc    /usr/share/novnc/vnc.html
check_file workspace /workspace
check_file logdir   /tmp/neura-logs

for v in NEURA_PG_MAJOR VNC_RESOLUTION; do
  if [[ -n "\${!v:-}" ]]; then printf 'ok    %-14s %s=%s\n' "env" "\$v" "\${!v}"
  else printf 'FAIL  %-14s %s unset\n' "env" "\$v"; fail=1; fi
done

if id daytona >/dev/null 2>&1; then
  printf 'ok    %-14s %s\n' "user" "\$(id daytona)"
else
  printf 'FAIL  %-14s daytona user missing\n' "user"; fail=1
fi

# No code, no data, no secrets baked in.
if [[ -n "\$(ls -A /workspace 2>/dev/null)" ]]; then
  printf 'FAIL  %-14s /workspace is not empty: %s\n' "clean" "\$(ls -A /workspace)"; fail=1
else
  printf 'ok    %-14s /workspace empty (code is synced at launch)\n' "clean"
fi

echo
if (( fail )); then echo "SMOKE: FAIL"; exit 1; fi
echo "SMOKE: PASS"
SMOKE
smoke_rc=$?
set -e

echo
echo "==> image size"
docker images --format '{{.Repository}}:{{.Tag}}  {{.Size}}' "${IMAGE}"

exit "${smoke_rc}"
