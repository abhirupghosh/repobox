#!/bin/sh
set -eu

# Downloads a GitHub Release archive for this host, verifies SHA-256 when
# SHA256SUMS is present, and installs `repobox` into a user-writable bindir.
# Archive names are built from uname.
# Without a token (public repos): https://github.com/$repo/releases/download/$tag/$archive
# With GH_TOKEN or GITHUB_TOKEN: GET the release JSON from the GitHub API,
# pick the asset id, then GET /repos/$repo/releases/assets/$id with
# Accept: application/octet-stream. python3 parses that JSON; jq is not used.
# The token is written to a mode-600 curl config and never printed.

repo="${REPOBOX_REPO:-abhirupghosh/repobox}"
bindir="${REPOBOX_BINDIR:-${HOME}/.local/bin}"
tag="${1:-${REPOBOX_RELEASE:-latest}}"
have_token=0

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

When a token is set, python3 is required to parse the GitHub release API
response. The token is sent only as an HTTP Authorization header and is
never printed. jq is not required.
Without a token, archives are fetched from the public releases/download
URL. "latest" uses the GitHub API when a token is set, otherwise GitHub's
release redirect.
EOF
}

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
  usage
  exit 0
fi

if [ "$#" -gt 1 ]; then
  usage >&2
  exit 2
fi

command -v curl >/dev/null 2>&1 || {
  echo "curl is required" >&2
  exit 1
}
command -v tar >/dev/null 2>&1 || {
  echo "tar is required" >&2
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
if [ -n "${GH_TOKEN:-}" ]; then
  token="$GH_TOKEN"
  have_token=1
elif [ -n "${GITHUB_TOKEN:-}" ]; then
  token="$GITHUB_TOKEN"
  have_token=1
fi

if [ "$have_token" -eq 1 ]; then
  command -v python3 >/dev/null 2>&1 || {
    echo "python3 is required when GH_TOKEN or GITHUB_TOKEN is set (used to parse the GitHub release API; jq is not used)." >&2
    exit 1
  }
fi

temporary_directory="$(mktemp -d "${TMPDIR:-/tmp}/repobox-install.XXXXXX")"
trap 'rm -rf -- "$temporary_directory"' EXIT
auth_config="$temporary_directory/curl.cfg"
(umask 077 && touch "$auth_config")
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
  if [ -n "$token" ]; then
    printf 'header = "Authorization: Bearer %s"\n' "$token"
  fi
} >"$auth_config"
token=""
unset GH_TOKEN GITHUB_TOKEN || true

fail_http() {
  _status="$1"
  _what="$2"
  if [ "$_status" = "404" ] && [ "$have_token" -eq 0 ]; then
    echo "$_what not found (HTTP 404). If the repository is private, set GH_TOKEN or GITHUB_TOKEN." >&2
  else
    echo "$_what failed (HTTP $_status)." >&2
  fi
  exit 1
}

curl_fetch() {
  _url="$1"
  _output="$2"
  _accept="${3:-}"
  if [ -n "$_accept" ]; then
    curl --config "$auth_config" \
      --header "Accept: ${_accept}" \
      --header "X-GitHub-Api-Version: 2022-11-28" \
      --output "$_output" \
      --write-out '%{http_code}' \
      "$_url"
  else
    curl --config "$auth_config" --output "$_output" --write-out '%{http_code}' "$_url"
  fi
}

looks_like_tag() {
  case "$1" in
    latest | tag | releases | login | '')
      return 1
      ;;
    v[0-9]* | [0-9]*.[0-9]*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

tag_from_release_url() {
  _url="$1"
  while [ -n "$_url" ] && [ "${_url%/}" != "$_url" ]; do
    _url="${_url%/}"
  done
  _last="${_url##*/}"
  _rest="${_url%/*}"
  _penult="${_rest##*/}"
  if [ "$_penult" = "tag" ] && looks_like_tag "$_last"; then
    printf '%s\n' "$_last"
    return 0
  fi
  return 1
}

tag_from_release_json() {
  python3 -c 'import json,sys; t=json.load(sys.stdin).get("tag_name") or ""; sys.exit(1) if not t else print(t)'
}

asset_id_by_name() {
  _json="$1"
  _name="$2"
  python3 - "$_json" "$_name" <<'PY'
import json, sys

path, name = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    payload = json.load(handle)
assets = payload.get("assets") if isinstance(payload, dict) else None
if not isinstance(assets, list):
    raise SystemExit(1)
for asset in assets:
    if not isinstance(asset, dict) or asset.get("name") != name:
        continue
    asset_id = asset.get("id")
    if isinstance(asset_id, bool) or not isinstance(asset_id, int) or asset_id <= 0:
        raise SystemExit(1)
    print(asset_id)
    raise SystemExit(0)
raise SystemExit(1)
PY
}

resolve_latest_tag() {
  if [ "$have_token" -eq 1 ]; then
    _release_json="$temporary_directory/latest.json"
    _status="$(
      curl_fetch "https://api.github.com/repos/${repo}/releases/latest" \
        "$_release_json" "application/vnd.github+json"
    )"
    if [ "$_status" != "200" ]; then
      fail_http "$_status" "Looking up GitHub release latest"
    fi
    tag_from_release_json <"$_release_json"
    return 0
  fi

  _writeout="$temporary_directory/latest.writeout"
  curl --config "$auth_config" --output /dev/null \
    --write-out '%{http_code}\n%{url_effective}\n' \
    "https://github.com/${repo}/releases/latest" >"$_writeout"
  _status="$(awk 'NR==1 { print; exit }' "$_writeout")"
  _effective="$(awk 'NR==2 { print; exit }' "$_writeout")"
  if _resolved="$(tag_from_release_url "$_effective")"; then
    printf '%s\n' "$_resolved"
    return 0
  fi
  if [ "$_status" != "200" ]; then
    fail_http "$_status" "Looking up GitHub release latest"
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    echo "could not resolve latest from GitHub redirect and python3 is not available; pass an explicit tag" >&2
    exit 1
  fi

  _release_json="$temporary_directory/release.json"
  _status="$(
    curl_fetch "https://api.github.com/repos/${repo}/releases/latest" \
      "$_release_json" "application/vnd.github+json"
  )"
  if [ "$_status" != "200" ]; then
    fail_http "$_status" "Looking up GitHub release latest"
  fi
  tag_from_release_json <"$_release_json"
}

download_asset_by_id() {
  _asset_id="$1"
  _output="$2"
  _what="$3"
  case "$_asset_id" in
    *[!0-9]* | '')
      echo "invalid GitHub release asset id for ${_what}" >&2
      exit 1
      ;;
  esac
  _status="$(
    curl_fetch "https://api.github.com/repos/${repo}/releases/assets/${_asset_id}" \
      "$_output" "application/octet-stream"
  )"
  if [ "$_status" != "200" ]; then
    fail_http "$_status" "Downloading ${_what}"
  fi
}

if [ "$tag" = "latest" ]; then
  tag="$(resolve_latest_tag)"
else
  case "$tag" in
    v*) ;;
    *) tag="v${tag}" ;;
  esac
fi

if ! looks_like_tag "$tag"; then
  echo "could not resolve a release tag (got: ${tag})" >&2
  exit 1
fi

archive_name="repobox-${tag}-${target}.tar.gz"
archive_path="$temporary_directory/$archive_name"
sums_path="$temporary_directory/SHA256SUMS"
got_sums=0

if [ "$have_token" -eq 1 ]; then
  release_json="$temporary_directory/release.json"
  status="$(
    curl_fetch "https://api.github.com/repos/${repo}/releases/tags/${tag}" \
      "$release_json" "application/vnd.github+json"
  )"
  if [ "$status" != "200" ]; then
    fail_http "$status" "Looking up GitHub release ${tag}"
  fi

  if ! archive_id="$(asset_id_by_name "$release_json" "$archive_name")"; then
    echo "GitHub release ${tag} has no asset named ${archive_name}" >&2
    exit 1
  fi
  download_asset_by_id "$archive_id" "$archive_path" "$archive_name"

  if sums_id="$(asset_id_by_name "$release_json" "SHA256SUMS")"; then
    download_asset_by_id "$sums_id" "$sums_path" "SHA256SUMS"
    got_sums=1
  else
    echo "SHA256SUMS not present in release ${tag}; skipping checksum verification." >&2
  fi
else
  archive_url="https://github.com/${repo}/releases/download/${tag}/${archive_name}"
  status="$(curl_fetch "$archive_url" "$archive_path")"
  if [ "$status" != "200" ]; then
    fail_http "$status" "Downloading ${archive_name}"
  fi

  sums_url="https://github.com/${repo}/releases/download/${tag}/SHA256SUMS"
  status="$(curl_fetch "$sums_url" "$sums_path")"
  if [ "$status" = "404" ]; then
    echo "SHA256SUMS not present in release ${tag}; skipping checksum verification." >&2
  elif [ "$status" != "200" ]; then
    fail_http "$status" "Downloading SHA256SUMS"
  else
    got_sums=1
  fi
fi

if [ "$got_sums" -eq 1 ]; then
  expected="$(awk -v filename="$archive_name" '$2 == filename { print $1; count++ } END { if (count != 1) exit 1 }' "$sums_path")" || {
    echo "SHA256SUMS has no single checksum for ${archive_name}" >&2
    exit 1
  }
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive_path")"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$archive_path")"
  else
    echo "sha256sum or shasum is required to verify SHA256SUMS" >&2
    exit 1
  fi
  actual="${actual%% *}"
  if [ "$actual" != "$expected" ]; then
    echo "SHA-256 mismatch for ${archive_name}" >&2
    exit 1
  fi
fi

extract_dir="$temporary_directory/extract"
mkdir -p -- "$extract_dir"
tar -xzf "$archive_path" -C "$extract_dir"
binary="$extract_dir/repobox-${tag}-${target}/repobox"
if [ ! -f "$binary" ]; then
  binary="$(find "$extract_dir" -type f -name repobox | awk 'NR==1 { print; exit }')"
fi
if [ ! -f "$binary" ]; then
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
