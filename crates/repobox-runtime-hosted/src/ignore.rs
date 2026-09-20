//! The host-tree exclusion list, shared by every hosted provider.
//!
//! The Rust half of `python/ignore.py`; this module's `tests` fail on drift
//! between them the same way the secret allowlist's pair does. Modal applies
//! it when it bakes the tree into an image; Daytona will apply it when it uploads the
//! tree into a running sandbox. The rule is about what must never leave this
//! host, not about how a provider stages a checkout, so it is written once.

/// Glob patterns excluded from any host tree staged into a hosted sandbox.
///
/// The union of the two lists that existed before: repobox's bake list and the
/// repo launcher's. Each closed a hole the other left open — the launcher's had
/// no credential patterns at all, and repobox's had none of the generated
/// review-artifact directories — so neither was safe to adopt alone.
///
/// Since then it has also had to cover the scratch directories that coding
/// agents and browser tooling write into a checkout. `.gitignore` does not
/// filter them: the Modal bake hands this list to `add_local_dir` as the whole
/// exclusion rule, so an ignored-but-untracked directory is staged unless a
/// pattern here names it. See `python/ignore.py` for the measured sizes.
pub const IGNORE_PATTERNS: [&str; 44] = [
    ".git",
    ".git/**",
    "**/.git/**",
    ".venv",
    ".venv/**",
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
    ".pr-lens",
    ".pr-lens/**",
    "**/.pr-lens/**",
    ".artifacts",
    ".artifacts/**",
    "**/.artifacts/**",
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
    "**/.env",
    "**/.env.*",
    ".auth/**",
    "**/.netrc",
    "**/.pgpass",
    "**/.git-credentials",
    "**/.aws/credentials",
    "**/.aws/config",
    "**/.ssh/**",
    "**/.docker/config.json",
    "**/credentials.json",
    "**/.npmrc",
];

#[cfg(test)]
mod tests {
    use super::IGNORE_PATTERNS;
    use crate::python::{IGNORE_MODULE, dump_python_value};

    /// The pair must be byte-identical in content and in order.
    ///
    /// Order is not load-bearing for the consumers, but an order-insensitive
    /// comparison would let the two files drift into different *orders* of the
    /// same set, and the next reader diffing them by eye would have to prove
    /// the sets match rather than see it.
    #[test]
    fn rust_and_python_ignore_lists_match() {
        let dumped = dump_python_value(IGNORE_MODULE, "IGNORE_PATTERNS");
        assert_eq!(
            dumped,
            serde_json::to_value(IGNORE_PATTERNS.as_slice()).expect("serialize the Rust list"),
            "python/ignore.py drifted from the Rust IGNORE_PATTERNS"
        );
    }

    /// Agent and browser-tool scratch directories, pinned by what they leaked.
    ///
    /// These are untracked-and-gitignored on a real checkout, which is exactly
    /// why they need naming: `.gitignore` is not consulted when the tree is
    /// staged. `.codex-output` was found carrying a customer telemetry
    /// spreadsheet into a hosted sandbox, and `.auth` holds Playwright
    /// storage state with live session cookies.
    #[test]
    fn the_list_covers_agent_scratch_directories() {
        for scratch in [
            ".brainstorm/**",
            ".codegraph/**",
            ".codex-artifacts/**",
            ".codex-output/**",
            ".gstack/**",
            ".hypothesis/**",
            ".modal-recordings/**",
            ".playwright-cli/**",
            "test-results/**",
            ".auth/**",
        ] {
            assert!(
                IGNORE_PATTERNS.contains(&scratch),
                "agent scratch reaches the sandbox without {scratch}"
            );
        }
    }

    /// The two halves of the union, each pinned by the property it brought.
    #[test]
    fn the_union_keeps_both_lists_contributions() {
        for credential in [
            "**/.env",
            "**/.env.*",
            "**/.netrc",
            "**/.pgpass",
            "**/.git-credentials",
            "**/.aws/credentials",
            "**/.aws/config",
            "**/.ssh/**",
            "**/.docker/config.json",
            "**/credentials.json",
            "**/.npmrc",
        ] {
            assert!(
                IGNORE_PATTERNS.contains(&credential),
                "the launcher's list had no credential patterns; the union must keep {credential}"
            );
        }
        for artifact in [
            ".pr-lens",
            ".pr-lens/**",
            "**/.pr-lens/**",
            ".artifacts",
            ".artifacts/**",
            "**/.artifacts/**",
        ] {
            assert!(
                IGNORE_PATTERNS.contains(&artifact),
                "repobox's list had no review-artifact patterns; the union must keep {artifact}"
            );
        }
    }
}
