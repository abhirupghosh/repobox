#!/usr/bin/env bash
# Validate and render agent-authored PR evidence without a model API key.
set -euo pipefail

if [[ $# -gt 1 || ${1:-} == --help || ${1:-} == -h ]]; then
  echo "Usage: scripts/pr-lens-pre-pr.sh [base-ref] (default: origin/main)"
  [[ $# -le 1 ]] && exit 0
  exit 2
fi
cd "$(git rev-parse --show-toplevel)"
base_ref=${1:-origin/main}
# PR evidence must use a fetched remote branch, not a stale tracking ref or
# an unrelated local branch/tag. Resolve the remote from Git's configured names.
base_symbolic="refs/remotes/${base_ref#refs/remotes/}"
base_full=$(git rev-parse --symbolic-full-name --verify "$base_ref")
remote_name=""
while IFS= read -r candidate; do
  if [[ $base_full == "refs/remotes/$candidate/"* && ${#candidate} -gt ${#remote_name} ]]; then
    remote_name=$candidate
  fi
done < <(git remote)
if [[ -z $remote_name ]] || git symbolic-ref --quiet "$base_symbolic" >/dev/null; then
  echo "PR Lens base must name a remote branch such as origin/main, not a local ref or remote HEAD alias." >&2
  exit 1
fi
branch_name=${base_full#"refs/remotes/$remote_name/"}
git check-ref-format "refs/heads/$branch_name"
git fetch --no-tags -- "$remote_name" "+refs/heads/$branch_name:$base_full"
base_sha=$(git merge-base "$base_full" HEAD)
head_sha=$(git rev-parse HEAD)
graph=.pr-lens/graph.json
config=.github/pr-lens.yml
for command in node npm; do
  command -v "$command" >/dev/null || { echo "PR Lens requires Node.js 20.11+ and npm (missing $command)." >&2; exit 1; }
done
node -e 'const [major, minor] = process.versions.node.split(".").map(Number); if (major < 20 || (major === 20 && minor < 11)) { console.error("PR Lens requires Node.js 20.11+."); process.exit(1); }'
if [[ ! -f $graph ]]; then
  echo "Missing $graph. Read .github/PR_LENS.md, review git diff $base_ref...HEAD, and author the graph first." >&2
  exit 1
fi
# A committed diff is reproducible; do not claim evidence covers pending edits.
if ! git diff --quiet || ! git diff --cached --quiet || [[ -n $(git ls-files --others --exclude-standard) ]]; then
  echo "Commit source changes before rendering PR evidence; the working tree must be clean." >&2
  exit 1
fi
node - "$graph" "$base_sha" "$head_sha" <<'NODE'
const fs = require('node:fs');
const [file, base, head] = process.argv.slice(2);
const graph = JSON.parse(fs.readFileSync(file, 'utf8'));
if (graph.provenance?.base?.sha !== base || graph.provenance?.head?.sha !== head) {
  console.error('Stale graph provenance: author the graph for merge-base ' + base + ' and HEAD ' + head + '.');
  process.exit(1);
}
NODE
# Install the full reviewed dependency graph; never resolve runtime ranges via npx.
npm ci --prefix scripts/pr-lens --ignore-scripts --no-audit --no-fund
cli=(scripts/pr-lens/node_modules/.bin/pr-lens)
"${cli[@]}" validate "$graph" "$config"
"${cli[@]}" render "$graph" --config "$config" --out .pr-lens/rendered
printf 'PR Lens validated and rendered for %s...%s.\nInspect .pr-lens/rendered/manifest.json and SVGs, then attach durable evidence to the PR.\n' "$base_sha" "$head_sha"
