#!/usr/bin/env bash
set -euo pipefail

repository_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# Honour CARGO_TARGET_DIR: with a redirected target directory the `cargo build`
# below writes there while this path stays empty, so the script would exit 127
# on a missing binary — a gate that looks like it ran and proved nothing.
target_dir=${CARGO_TARGET_DIR:-"$repository_root/target"}
binary=${1:-"$target_dir/debug/repobox"}

if [[ ! -x "$binary" ]]; then
  cargo build --manifest-path "$repository_root/Cargo.toml" --package repobox
fi
command -v jq >/dev/null || {
  echo "jq is required to generate Repobox schema snapshots" >&2
  exit 1
}

schema_tmp=$(mktemp -d)
trap 'rm -rf "$schema_tmp"' EXIT

"$binary" agent-context --schemas --json --no-input > "$schema_tmp/context.json"

for name in config workspace_config success error stream mutation dry_run stack_plan stack_status stack_list browser_session evidence_run; do
  output_name=${name//_/-}-v1.json
  jq --sort-keys ".data.schemas.$name" "$schema_tmp/context.json" > "$schema_tmp/$output_name"
  install -m 0644 "$schema_tmp/$output_name" "$repository_root/docs/schemas/$output_name"
done
