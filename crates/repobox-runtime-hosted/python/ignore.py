"""Canonical host-tree exclusion list. Keep equal to the Rust constant.

The **union** of the two lists that existed: repobox's image bake
(`repobox-runtime-modal/python/image.py`) and the repo launcher's
(`platform/scripts/modal_neura_sandbox.py`). Neither was a superset. The
repobox list carries every credential pattern and the launcher's carries the
generated-review-artifact directories, so each one shipped a hole the other had
already closed; a union enforced in one place is the only version that cannot
regress on the next edit.

It is shared rather than Modal's because Daytona uploads a worktree into a
running sandbox instead of baking it into an image, and the same filtering has
to apply at the upload step. One list, whatever puts the tree in the sandbox.

Order is meaningful only to a human reader: the consumers treat it as a set of
glob patterns.
"""

IGNORE_PATTERNS = [
    # Version control and virtualenvs.
    ".git",
    ".git/**",
    "**/.git/**",
    ".venv",
    ".venv/**",
    # Build output and language caches — large, and rebuilt in the sandbox.
    "**/node_modules/**",
    "**/.next/**",
    "**/dist/**",
    "**/.turbo/**",
    "**/.pytest_cache/**",
    "**/.mypy_cache/**",
    "**/.ruff_cache/**",
    "**/__pycache__/**",
    ".hypothesis/**",
    "test-results/**",
    # Generated review artifacts. From the repo launcher, which excluded these
    # after they started reaching sandboxes; repobox's list never had them.
    ".pr-lens",
    ".pr-lens/**",
    "**/.pr-lens/**",
    ".artifacts",
    ".artifacts/**",
    "**/.artifacts/**",
    # Agent and working material that is not the application. Every entry here
    # is scratch written by a tool a developer ran on the host, and the reason
    # the list keeps growing is that none of it is filtered by .gitignore: the
    # Modal bake passes these patterns straight to `add_local_dir`, so a
    # gitignored directory is staged unless it is named here. Measured on one
    # developer's checkouts: `.codegraph` 178 MiB (a SQLite index of the whole
    # repo), `.modal-recordings` 9.3 MiB of prior-session screenshots,
    # `.codex-artifacts` 7.7 MiB and `.codex-output` 2.4 MiB — the latter
    # holding a customer telemetry spreadsheet.
    ".claude/**",
    ".brainstorm/**",
    ".codegraph/**",
    ".codex-artifacts/**",
    ".codex-output/**",
    ".gstack/**",
    ".modal-recordings/**",
    ".playwright-cli/**",
    "docs/prototypes/**",
    "thoughts/**",
    "**/.modal-neura-sandbox*.json",
    # Credential shapes. From repobox's list, which is the security-relevant
    # half; the launcher's had none of these at all. A sandbox is an
    # unauthenticated environment, so a host credential that reaches it is
    # published.
    "**/.env",
    "**/.env.*",
    # Playwright/dev-login state. `.auth/dev-login-secret` is a literal
    # credential file, and the storage-state JSON beside it carries live
    # session cookies for a real environment.
    ".auth/**",
    "**/.netrc",
    "**/.pgpass",
    "**/.git-credentials",
    "**/.aws/credentials",
    "**/.aws/config",
    "**/.ssh/**",
    "**/.docker/config.json",
    "**/credentials.json",
    # Excluded here and re-added as a single explicit file by whatever stages
    # the tree, after the literal-credential refusal has passed over it. Do not
    # drop one half without the other: the exclusion alone loses a registry
    # token the install needs, and the re-add alone ships every `.npmrc` in the
    # tree.
    "**/.npmrc",
]
