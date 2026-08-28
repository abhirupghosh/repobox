#!/usr/bin/env bash
set -euo pipefail

# Downloads a GitHub Release archive for this host, verifies SHA-256 when
# SHA256SUMS is present, and installs `repobox` into a user-writable bindir.
# Private releases: set GH_TOKEN or GITHUB_TOKEN. The token is written to a
# mode-600 curl config and never printed.

repo="${REPOBOX_REPO:-abhirupghosh/repobox}"
bindir="${REPOBOX_BINDIR:-${HOME}/.local/bin}"
tag="${1:-${REPOBOX_RELEASE:-latest}}"

usage() {
  cat <<'EOF'
usage: install.sh [TAG]

Install the Repobox binary from a GitHub Release.

Environment:
  REPOBOX_REPO     owner/name (default: abhirupghosh/repobox)
  REPOBOX_BINDIR   install directory (default: ~/.local/bin)
  REPOBOX_RELEASE  tag or "latest" when TAG is omitted
  GH_TOKEN         optional GitHub token for a private release
  GITHUB_TOKEN     fallback token (same as GH_TOKEN)

The token is sent only as an HTTP Authorization header and is never printed.
EOF
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

if [[ "$#" -gt 1 ]]; then
  usage >&2
  exit 2
fi

command -v curl >/dev/null || {
  echo "curl is required" >&2
  exit 1
}
command -v tar >/dev/null || {
  echo "tar is required" >&2
  exit 1
}
command -v jq >/dev/null || {
  echo "jq is required" >&2
  exit 1
}

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux) rust_os="unknown-linux-gnu" ;;
  Darwin) rust_os="apple-darwin" ;;
  *)
    echo "unsupported OS: $os (Linux and macOS only)" >&2
    exit 1
    ;;
esac
case "$arch" in
  x86_64 | amd64) rust_arch="x86_64" ;;
  arm64 | aarch64) rust_arch="aarch64" ;;
  *)
    echo "unsupported architecture: $arch (x86_64 and arm64 only)" >&2
    exit 1
    ;;
esac
target="${rust_arch}-${rust_os}"

token=""
if [[ -n "${GH_TOKEN:-}" ]]; then
  token="$GH_TOKEN"
elif [[ -n "${GITHUB_TOKEN:-}" ]]; then
  token="$GITHUB_TOKEN"
fi

temporary_directory="$(mktemp -d)"
trap 'rm -rf -- "$temporary_directory"' EXIT
auth_config="$temporary_directory/curl.cfg"
touch "$auth_config"
chmod 600 "$auth_config"
{
  printf 'silent\n'
  printf 'show-error\n'
  printf 'location\n'
  printf 'proto = "=https"\n'
  printf 'tlsv1.2\n'
  printf 'retry = "3"\n'
  printf 'retry-all-errors\n'
  printf 'user-agent = "repobox-install"\n'
  if [[ -n "$token" ]]; then
    printf 'header = "Authorization: Bearer %s"\n' "$token"
  fi
} >"$auth_config"

api() {
  local extra_header="$1"
  local url="$2"
  local output_file="$3"
  local args=(
    --config "$auth_config"
    --header "X-GitHub-Api-Version: 2022-11-28"
  )
  if [[ -n "$extra_header" ]]; then
    args+=(--header "$extra_header")
  fi
  curl "${args[@]}" --output "$output_file" --write-out '%{http_code}' "$url"
}

fail_http() {
  local status="$1"
  local what="$2"
  if [[ "$status" == "404" && -z "$token" ]]; then
    echo "$what not found (HTTP 404). If the repository is private, set GH_TOKEN or GITHUB_TOKEN." >&2
  else
    echo "$what failed (HTTP $status)." >&2
  fi
  exit 1
}

if [[ "$tag" == "latest" ]]; then
  release_url="https://api.github.com/repos/${repo}/releases/latest"
else
  if [[ "$tag" != v* ]]; then
    tag="v${tag}"
  fi
  release_url="https://api.github.com/repos/${repo}/releases/tags/${tag}"
fi

release_json="$temporary_directory/release.json"
status="$(api "Accept: application/vnd.github+json" "$release_url" "$release_json")"
if [[ "$status" != "200" ]]; then
  fail_http "$status" "Looking up GitHub release ${tag}"
fi

tag="$(jq -er '.tag_name' "$release_json")"
archive_name="repobox-${tag}-${target}.tar.gz"
asset_id="$(jq -er --arg name "$archive_name" '
  .assets[] | select(.name == $name) | .id | tostring
' "$release_json")" || {
  echo "release ${tag} has no archive ${archive_name}" >&2
  exit 1
}

sums_id="$(jq -r '[.assets[] | select(.name == "SHA256SUMS") | .id | tostring] | first // empty' "$release_json")"

archive_path="$temporary_directory/$archive_name"
status="$(api "Accept: application/octet-stream" \
  "https://api.github.com/repos/${repo}/releases/assets/${asset_id}" \
  "$archive_path")"
if [[ "$status" != "200" ]]; then
  fail_http "$status" "Downloading ${archive_name}"
fi

if [[ -n "$sums_id" ]]; then
  sums_path="$temporary_directory/SHA256SUMS"
  status="$(api "Accept: application/octet-stream" \
    "https://api.github.com/repos/${repo}/releases/assets/${sums_id}" \
    "$sums_path")"
  if [[ "$status" != "200" ]]; then
    fail_http "$status" "Downloading SHA256SUMS"
  fi
  expected="$(awk -v filename="$archive_name" '$2 == filename { print $1; count++ } END { if (count != 1) exit 1 }' "$sums_path")" || {
    echo "SHA256SUMS has no single checksum for ${archive_name}" >&2
    exit 1
  }
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive_path" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$archive_path" | awk '{print $1}')"
  fi
  if [[ "$actual" != "$expected" ]]; then
    echo "SHA-256 mismatch for ${archive_name}" >&2
    exit 1
  fi
else
  echo "SHA256SUMS not present in release ${tag}; skipping checksum verification." >&2
fi

extract_dir="$temporary_directory/extract"
mkdir -p -- "$extract_dir"
tar -xzf "$archive_path" -C "$extract_dir"
binary="$(find "$extract_dir" -type f -name repobox | awk 'NR==1 { print; exit }')"
if [[ -z "$binary" || ! -f "$binary" ]]; then
  echo "archive ${archive_name} did not contain a repobox binary" >&2
  exit 1
fi

mkdir -p -- "$bindir"
install -m 0755 "$binary" "$bindir/repobox"

echo "Installed $bindir/repobox from ${tag} (${target})"
if ! "$bindir/repobox" --version; then
  echo "installed binary could not print --version" >&2
  exit 1
fi
case ":$PATH:" in
  *":$bindir:"*) ;;
  *)
    echo "warning: $bindir is not on PATH" >&2
    ;;
esac
