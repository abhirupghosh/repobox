//! The host worktrees a hosted launch stages, resolved once.
//!
//! A platform stack is three checkouts, not one: the backend the command runs
//! in, the frontend beside it, and — for a launch that installs the harness SDK
//! from source rather than from its pinned tag — the harness. Each provider
//! used to work this out for itself from a different subset of the inputs, so
//! "which frontend did that sandbox get" had two answers depending on which
//! code path asked.
//!
//! Resolution and validation are deliberately separate calls, and validation
//! covers only the roots an operator *named*. A read verb (`stack status`,
//! `stack url`, `stack down`) has to answer about a sandbox that already
//! exists even if a sibling checkout has since been moved, so it resolves and
//! does not validate. A launch validates, because staging a path that is not a
//! worktree fails much later, inside a provider's upload, with a message about
//! the provider rather than about the flag. A root that no flag named is left
//! alone: the fallback cascade is what Modal has always used, and a refusal
//! added underneath it would change launches that passed no new flag at all.

use std::path::{Path, PathBuf};

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

/// Modal's pre-flag frontend override, kept as a fallback so an operator who
/// exports it keeps the behaviour they have. It is read only for the frontend
/// root: there has never been an environment answer for the harness, and
/// inventing one would make an unset variable and a wrong variable look alike.
pub const HOSTED_FRONTEND_ROOT_ENV: &str = "NEURA_MODAL_FRONTEND_ROOT";

/// The inputs a root resolution reads, in precedence order per root.
#[derive(Clone, Copy, Debug)]
pub struct HostedRootRequest<'a> {
    /// The workspace root: the backend checkout the command was run in.
    pub checkout: &'a Path,
    /// `--frontend-root`, the explicit answer.
    pub frontend_flag: Option<&'a Path>,
    /// `NEURA_MODAL_FRONTEND_ROOT`, kept as Modal's existing fallback.
    pub frontend_env: Option<&'a Path>,
    /// The manifest's `frontend` member path, relative to the checkout.
    pub frontend_member: Option<&'a Path>,
    /// `--harness-root`. There is no discovery and no environment fallback:
    /// absent means the launch installs the harness from its pinned tag, which
    /// is a different stack, not a defaulted one.
    pub harness_flag: Option<&'a Path>,
}

impl<'a> HostedRootRequest<'a> {
    /// A request naming nothing but the checkout: every root takes its
    /// fallback. Read verbs build one of these.
    pub fn for_checkout(checkout: &'a Path) -> Self {
        Self {
            checkout,
            frontend_flag: None,
            frontend_env: None,
            frontend_member: None,
            harness_flag: None,
        }
    }
}

/// Which input answered for the frontend root. Carried because it decides
/// whether `validate` may refuse: only an explicit flag is the operator's
/// statement about this host, and only a statement can be wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontendRootSource {
    Flag,
    /// The launch record's own copy of what a `--frontend-root` resolved to.
    ///
    /// Refusable like `Flag`, and for the same reason: it is still the
    /// operator's statement about this host, only made at `stack up` instead
    /// of at `stack sync`. A worktree that has been removed since should be
    /// named, not silently re-resolved to a sibling that holds other code.
    Record,
    Environment,
    Member,
    Sibling,
}

/// The three roots, resolved. `harness` is `None` when none was named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedRoots {
    pub checkout: PathBuf,
    pub frontend: PathBuf,
    pub frontend_source: FrontendRootSource,
    pub harness: Option<PathBuf>,
}

impl HostedRoots {
    /// Resolve every root without touching the filesystem.
    ///
    /// Frontend precedence is flag, then environment, then the manifest member,
    /// then the `neura-frontend` sibling — the cascade Modal already had,
    /// with the flag added above it so an explicit argument cannot be silenced
    /// by an exported variable.
    pub fn resolve(request: HostedRootRequest<'_>) -> Self {
        let (frontend, frontend_source) = frontend_root(
            request.checkout,
            request.frontend_flag,
            request.frontend_env,
            request.frontend_member,
        );
        Self {
            checkout: request.checkout.to_path_buf(),
            frontend,
            frontend_source,
            harness: request.harness_flag.map(Path::to_path_buf),
        }
    }

    /// Refuse any root that is not a git worktree, naming the flag that set it.
    ///
    /// "Is a git worktree" rather than "is a directory", because the tree is
    /// staged by committing it: a directory with no `.git` produces an empty
    /// bundle and a sandbox that boots with no source. A linked worktree's
    /// `.git` is a *file* holding a `gitdir:` pointer, and linked worktrees are
    /// the normal case here, so both shapes count.
    pub fn validate(&self) -> Result<()> {
        if matches!(
            self.frontend_source,
            FrontendRootSource::Flag | FrontendRootSource::Record
        ) {
            require_worktree("--frontend-root", &self.frontend)?;
        }
        if let Some(harness) = &self.harness {
            require_worktree("--harness-root", harness)?;
        }
        Ok(())
    }
}

fn frontend_root(
    checkout: &Path,
    flag: Option<&Path>,
    env_override: Option<&Path>,
    member_path: Option<&Path>,
) -> (PathBuf, FrontendRootSource) {
    if let Some(path) = flag {
        return (path.to_path_buf(), FrontendRootSource::Flag);
    }
    if let Some(path) = env_override {
        return (path.to_path_buf(), FrontendRootSource::Environment);
    }
    if let Some(path) = member_path {
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            checkout.join(path)
        };
        return (resolved, FrontendRootSource::Member);
    }
    (
        checkout
            .parent()
            .unwrap_or(checkout)
            .join("neura-frontend"),
        FrontendRootSource::Sibling,
    )
}

fn require_worktree(flag: &str, root: &Path) -> Result<()> {
    if !root.is_dir() {
        return Err(StackErrorCode::HostedRootMissing.error(format!(
            "`{flag}` names `{root}`, which is not a directory",
            root = root.display()
        )));
    }
    if !root.join(".git").exists() {
        return Err(StackErrorCode::HostedRootMissing.error(format!(
            "`{flag}` names `{root}`, which is not a git worktree (no `.git` there)",
            root = root.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FrontendRootSource, HostedRootRequest, HostedRoots};
    use repobox_core::stack_errors::StackErrorCode;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn request(checkout: &Path) -> HostedRootRequest<'_> {
        HostedRootRequest::for_checkout(checkout)
    }

    #[test]
    fn frontend_prefers_flag_then_env_then_member_then_sibling() {
        let checkout = PathBuf::from("/tmp/workspace/backend");
        let sibling = HostedRoots::resolve(request(&checkout));
        assert_eq!(
            sibling.frontend,
            PathBuf::from("/tmp/workspace/neura-frontend")
        );
        assert_eq!(sibling.frontend_source, FrontendRootSource::Sibling);

        let member = HostedRoots::resolve(HostedRootRequest {
            frontend_member: Some(Path::new("../frontend-member")),
            ..request(&checkout)
        });
        assert_eq!(
            member.frontend,
            PathBuf::from("/tmp/workspace/backend/../frontend-member")
        );

        let env = HostedRoots::resolve(HostedRootRequest {
            frontend_env: Some(Path::new("/from/env")),
            frontend_member: Some(Path::new("../ignored")),
            ..request(&checkout)
        });
        assert_eq!(env.frontend, PathBuf::from("/from/env"));
        assert_eq!(env.frontend_source, FrontendRootSource::Environment);

        let flag = HostedRoots::resolve(HostedRootRequest {
            frontend_flag: Some(Path::new("/from/flag")),
            frontend_env: Some(Path::new("/from/env")),
            frontend_member: Some(Path::new("../ignored")),
            ..request(&checkout)
        });
        assert_eq!(flag.frontend, PathBuf::from("/from/flag"));
        assert_eq!(flag.frontend_source, FrontendRootSource::Flag);
    }

    /// The compatibility rule, pinned: a root nobody named is never the reason
    /// a launch is refused. Modal's cascade reaches a sibling that may not
    /// exist on this host, and it did not refuse before this resolver existed.
    #[test]
    fn a_root_no_flag_named_is_not_validated() {
        let checkout = PathBuf::from("/tmp/workspace/backend");
        let derived = HostedRoots::resolve(HostedRootRequest {
            frontend_env: Some(Path::new("/definitely/not/here")),
            ..request(&checkout)
        });
        derived
            .validate()
            .expect("an environment-derived root is not the operator's statement");
    }

    /// No discovery: an absent `--harness-root` is a different stack, not a
    /// guess at one.
    #[test]
    fn the_harness_root_is_none_unless_it_was_named() {
        let checkout = PathBuf::from("/tmp/workspace/backend");
        assert_eq!(HostedRoots::resolve(request(&checkout)).harness, None);
        let named = HostedRoots::resolve(HostedRootRequest {
            harness_flag: Some(Path::new("/tmp/workspace/harness")),
            ..request(&checkout)
        });
        assert_eq!(named.harness, Some(PathBuf::from("/tmp/workspace/harness")));
    }

    fn worktree(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(path.join(".git")).unwrap();
        path
    }

    #[test]
    fn validation_accepts_a_worktree_and_a_linked_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = worktree(temp.path(), "backend");
        let frontend = temp.path().join("frontend");
        fs::create_dir_all(&frontend).unwrap();
        // A linked worktree's `.git` is a file holding a `gitdir:` pointer.
        fs::write(
            frontend.join(".git"),
            "gitdir: /elsewhere/.git/worktrees/x\n",
        )
        .unwrap();
        let harness = worktree(temp.path(), "harness");

        let roots = HostedRoots::resolve(HostedRootRequest {
            checkout: &checkout,
            frontend_flag: Some(&frontend),
            harness_flag: Some(&harness),
            ..HostedRootRequest::for_checkout(&checkout)
        });
        roots.validate().expect("three worktrees validate");
    }

    #[test]
    fn a_missing_root_is_refused_by_the_flag_that_named_it() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = worktree(temp.path(), "backend");
        let absent = temp.path().join("nowhere");

        let roots = HostedRoots::resolve(HostedRootRequest {
            checkout: &checkout,
            frontend_flag: Some(&absent),
            ..HostedRootRequest::for_checkout(&checkout)
        });
        let error = roots.validate().expect_err("an absent frontend is refused");
        assert_eq!(error.code, StackErrorCode::HostedRootMissing.code());
        assert!(error.message.contains("--frontend-root"));
        assert!(error.message.contains("nowhere"));
    }

    /// A directory that exists but holds no `.git` is the failure worth
    /// naming: it stages as an empty tree rather than as an error.
    #[test]
    fn a_directory_that_is_not_a_worktree_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = worktree(temp.path(), "backend");
        let frontend = worktree(temp.path(), "frontend");
        let harness = temp.path().join("harness");
        fs::create_dir_all(&harness).unwrap();

        let roots = HostedRoots::resolve(HostedRootRequest {
            checkout: &checkout,
            frontend_flag: Some(&frontend),
            harness_flag: Some(&harness),
            ..HostedRootRequest::for_checkout(&checkout)
        });
        let error = roots.validate().expect_err("a non-worktree is refused");
        assert_eq!(error.code, StackErrorCode::HostedRootMissing.code());
        assert!(error.message.contains("--harness-root"));
        assert!(error.message.contains("not a git worktree"));
    }

    /// A `stack sync` re-stages the launch's roots, and the harness is the one
    /// that can be recovered from nowhere else: it has no environment
    /// fallback and no sibling search, because absent means "the pinned tag".
    #[test]
    fn a_recorded_root_is_refusable_like_a_flag() {
        let directory = tempfile::tempdir().expect("checkout");
        let missing = directory.path().join("gone");
        let roots = HostedRoots {
            checkout: directory.path().to_path_buf(),
            frontend: missing.clone(),
            frontend_source: FrontendRootSource::Record,
            harness: None,
        };
        let error = roots.validate().expect_err("a removed worktree");
        assert_eq!(error.code, "hosted_root_missing");

        // A resolved-by-cascade root is not a statement, so it is not refused
        // here; the bundle build reports it instead.
        let inferred = HostedRoots {
            frontend_source: FrontendRootSource::Sibling,
            ..roots
        };
        assert!(inferred.validate().is_ok());
    }
}
