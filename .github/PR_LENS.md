# PR Lens before opening or updating a PR

Every PR includes a PR Lens diagram of its committed change, including tooling and
workflow changes. Run the existing checks in CONTRIBUTING.md first, then complete
this checklist. The coding agent authors the graph; the CLI validates and renders
locally without a model API key.

1. Set the intended target once, fetch it, commit the change, and read its diff:

   ```sh
   PR_TARGET=main # Replace with the actual PR target, for example release/0.3.
   PR_BASE_REF="origin/$PR_TARGET"
   git fetch origin "refs/heads/$PR_TARGET:refs/remotes/origin/$PR_TARGET"
   git diff --find-renames "$PR_BASE_REF"...HEAD
   ```

   Keep these variables in the same shell for every command below. When updating
   an existing PR, get its actual target with `gh pr view --json baseRefName --jq .baseRefName`.
2. Read the pinned upstream [graph contract](https://github.com/coldteadotai/pr-lens/blob/c49b49e190d055ccd3a62743fccf8d96e2b10ba2/skills/pr-lens/references/graph-document.md)
   and [example](https://github.com/coldteadotai/pr-lens/blob/c49b49e190d055ccd3a62743fccf8d96e2b10ba2/skills/pr-lens/references/example.graph.json).
   Write `.pr-lens/graph.json` using schema `0.1.1`, actual repository identity,
   `provenance.base.sha` from `git merge-base "$PR_BASE_REF" HEAD`, and
   `provenance.head.sha` from `git rev-parse HEAD` (both full SHAs).
   Include changed components, their unchanged direct neighbours, and file refs.
   Draw the review workflow for documentation/tooling changes. Add data flow only
   when an ordered sequence helps explain the change.
3. With Node.js 20.11+ and npm available, run:

   ```sh
   scripts/pr-lens-pre-pr.sh "$PR_BASE_REF"
   ```

   The helper refreshes the selected remote branch before checking provenance;
   unavailable remotes, local refs, and remote HEAD aliases fail closed. If the
   merge base changed, update the graph before retrying.

   This installs CLI `0.4.0` and its complete locked dependency graph with
   `npm ci --prefix scripts/pr-lens --ignore-scripts --no-audit --no-fund`. It rejects
   uncommitted changes and stale commit metadata, validates the graph and repository
   config, and renders both themes under `.pr-lens/rendered/`. Inspect the SVGs
   listed in `manifest.json` against the actual diff. Validation proves structure,
   not that the agent described the code accurately. Correct repeatable naming or
   lane mistakes in `.github/pr-lens.yml`, then commit and regenerate the graph.
4. Put the architecture diagram near the start of the PR description, with a
   useful caption and the base/head SHAs. Include a data-flow view when useful.
   Check `gh pr create --help` for `--attach` support (introduced in gh 2.99):

   ```sh
   gh pr create --base "$PR_TARGET" --title 'Describe the change' \
     --body-file .pr-lens/body.md --attach .pr-lens/rendered/ACTUAL-FILENAME.svg
   ```

   Use the real manifest filename in both the flag and the body's Markdown image
   reference. If attachments are unavailable, upload through GitHub's PR editor
   or an authorized Neura PR evidence store, then place the durable accessible
   URL in the description. A local path is not review evidence. Do not publish
   repository diagrams to a public PR Lens canvas. Check access as a reviewer.
5. After every additional commit or rebase, update the graph, rerun the helper,
   and replace the PR's evidence. Do not check the template box until the current
   HEAD's diagrams are attached and inspected. If uploading is unavailable, leave
   the PR draft and report the evidence blocker.

Generated graph/SVG/manifest files stay in ignored `.pr-lens/`. The helper does
not upload, invoke `analyze`, configure a hosted GitHub App, or replace Rust,
security, and review checks. CLI upgrades require reviewed updates to `scripts/pr-lens/package.json` and
`package-lock.json`, the offline safeguards tests
(`python3 scripts/pr-lens/test_pre_pr.py`), and a validation/render smoke test.
The PR Lens tooling workflow runs the safeguards and verifies the locked install/config.
