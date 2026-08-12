#!/usr/bin/env bash
set -euo pipefail

repository_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repository_root"

# Kept in lockstep with the `quality` job's eight steps in
# .github/workflows/ci.yml (see crates/repobox/tests/gates.rs
# verify_package_gates_match_ci, which fails the build on drift).
gates=(
  "cargo fmt --all -- --check"
  "cargo clippy --workspace --all-targets --all-features --locked -- -D warnings"
  "cargo test --workspace --all-targets --locked"
  "shellcheck scripts/*.sh"
  "scripts/audit-help.sh"
  "scripts/generate-schemas.sh"
  "git diff --exit-code -- docs/schemas"
  "cargo package --workspace --locked --no-verify"
)

if [[ "${1:-}" == "--list" ]]; then
  printf '%s\n' "${gates[@]}"
  exit 0
fi

if [[ $# -gt 0 ]]; then
  echo "usage: $0 [--list]" >&2
  exit 2
fi

for gate in "${gates[@]}"; do
  echo "==> $gate" >&2
  # Capture $? inside the `else` branch: there it is the exit status of the
  # failed `eval`. After a completed `if ... fi` whose condition is false and
  # which has no `else`, $? is 0, which would silently swallow the failure.
  if eval "$gate"; then
    continue
  else
    status=$?
    echo "FAILED: $gate" >&2
    exit "$status"
  fi
done

echo "All package gates passed."
