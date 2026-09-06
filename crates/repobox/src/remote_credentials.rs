//! Which remote surface a command can reach, decided per provider.
//!
//! `stack list --remote` and `stack prune` each span two providers: Modal, for
//! the hosted sandboxes recorded on this machine, and Xata, for the sandbox
//! branches on the configured target. Before this module they shared one
//! credential gate, so a posture that carried only one provider's credential
//! refused the whole surface — issue #252: with `MODAL_TOKEN_ID` and
//! `MODAL_TOKEN_SECRET` present and no Xata key, `stack list --remote` exited 4
//! with `xata_api_key_missing` and listed nothing, including the Modal
//! sandboxes it could have listed, which made the runbook's Modal-only teardown
//! proof unexecutable under the posture the same runbook prescribes.
//!
//! A surface is now reported per provider: the one whose credential is present
//! does its work, and the one whose credential is absent is named — by the
//! variables that would have made it reachable — in `skipped_providers`. Only a
//! posture carrying *neither* credential refuses.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// The `modal` token pair, read from the environment the sidecar inherits.
pub(crate) const MODAL_TOKEN_ID: &str = "MODAL_TOKEN_ID";
pub(crate) const MODAL_TOKEN_SECRET: &str = "MODAL_TOKEN_SECRET";
/// Modal's own profile file override, and the path it defaults to.
pub(crate) const MODAL_CONFIG_PATH: &str = "MODAL_CONFIG_PATH";
pub(crate) const MODAL_PROFILE_FILE: &str = "~/.modal.toml";

/// The Xata key, preferred name first, as [`crate::credentials`] reads it.
pub(crate) const REPOBOX_XATA_API_KEY: &str = "REPOBOX_XATA_API_KEY";
pub(crate) const XATA_API_KEY: &str = "XATA_API_KEY";

/// The stable provider tokens reported on `providers` and `skipped_providers`.
pub(crate) const MODAL: &str = "modal";
pub(crate) const XATA: &str = "xata";

/// The refusal code that means *the Xata credential is absent by name*, as
/// opposed to a configured one that would not load.
pub(crate) const XATA_API_KEY_MISSING: &str = "xata_api_key_missing";
const MODAL_CREDENTIALS_MISSING: &str = "modal_credentials_missing";

/// One remote surface this run did not consult, and the names that would have
/// let it.
///
/// Additive to every envelope that carries it: an agent that does not know the
/// key still reads the same `provider`/`branches`/`hosted` values it always
/// did, and one that does can tell "this surface reported nothing" from "this
/// surface was never asked".
#[derive(Clone, Debug, Serialize)]
pub(crate) struct SkippedProvider {
    /// `modal` or `xata`.
    pub provider: &'static str,
    /// A stable error code, so a reader branches on an identity rather than on
    /// prose: `xata_api_key_missing` or `modal_credentials_missing` for an
    /// absent credential, and the refusal's own code when the surface is not
    /// configured here at all.
    pub code: String,
    /// Every name that would have made this surface reachable, in the order the
    /// credential lookup tries them. Names only — never a value. Empty when no
    /// variable would have helped, which is what a surface that is not
    /// configured here needs the reader to understand.
    pub missing: Vec<&'static str>,
}

impl SkippedProvider {
    pub fn xata() -> Self {
        Self {
            provider: XATA,
            code: XATA_API_KEY_MISSING.to_owned(),
            missing: vec![REPOBOX_XATA_API_KEY, XATA_API_KEY],
        }
    }

    /// The Xata surface refused for a reason no credential would fix: no
    /// registry is configured at this checkout. The refusal's own code travels
    /// with it, because "set a variable" would be the wrong instruction.
    pub fn xata_unavailable(code: &str) -> Self {
        Self {
            provider: XATA,
            code: code.to_owned(),
            missing: Vec::new(),
        }
    }

    pub fn modal() -> Self {
        Self {
            provider: MODAL,
            code: MODAL_CREDENTIALS_MISSING.to_owned(),
            missing: vec![MODAL_TOKEN_ID, MODAL_TOKEN_SECRET, MODAL_PROFILE_FILE],
        }
    }
}

/// Whether a Modal credential is resolvable from this process at all.
///
/// Repobox never reads the token values — the sidecar's Modal SDK does, from
/// the environment it inherits or from the profile file — so this asks the same
/// question the SDK will: is the token pair exported, or is there a profile
/// file to fall back to? Both are checked because gating on the environment
/// alone would report the surface unreachable for every operator whose
/// credentials live in `~/.modal.toml`, and skipping the hosted half for them
/// would quietly retire a billing backstop.
///
/// Presence is not validity. A stale token still counts as present here and
/// fails later as a terminate that could not be proven, which is reported per
/// record; the question this gate answers is only whether there is anything to
/// try.
pub(crate) fn modal_credentials_present() -> bool {
    modal_credentials_present_in(
        |name| std::env::var(name).ok().filter(|value| !value.is_empty()),
        Path::exists,
    )
}

/// [`modal_credentials_present`] over an injected environment, so a test can
/// pin a posture without mutating the process environment other tests share.
fn modal_credentials_present_in(
    variable: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
) -> bool {
    if variable(MODAL_TOKEN_ID).is_some() && variable(MODAL_TOKEN_SECRET).is_some() {
        return true;
    }
    modal_profile_path(&variable).is_some_and(|path| exists(&path))
}

/// The profile file the Modal SDK would read: its explicit override, else
/// `~/.modal.toml`.
fn modal_profile_path(variable: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(configured) = variable(MODAL_CONFIG_PATH) {
        return Some(PathBuf::from(configured));
    }
    variable("HOME").map(|home| Path::new(&home).join(".modal.toml"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn environment<const N: usize>(pairs: [(&str, &str); N]) -> impl Fn(&str) -> Option<String> {
        let map = pairs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect::<BTreeMap<_, _>>();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn an_exported_token_pair_is_present_without_any_profile_file() {
        assert!(modal_credentials_present_in(
            environment([
                (MODAL_TOKEN_ID, "as-token-id-fixture"),
                (MODAL_TOKEN_SECRET, "as-token-secret-fixture"),
                ("HOME", "/nonexistent-home-fixture"),
            ]),
            |_| false,
        ));
    }

    /// Half a pair authenticates nothing, so it must not report the surface
    /// reachable: the sidecar would fail on the missing half.
    #[test]
    fn half_an_exported_token_pair_is_absent() {
        assert!(!modal_credentials_present_in(
            environment([
                (MODAL_TOKEN_ID, "as-token-id-fixture"),
                ("HOME", "/nonexistent-home-fixture"),
            ]),
            |_| false,
        ));
    }

    #[test]
    fn a_profile_file_is_present_without_any_exported_token() {
        let seen = std::cell::RefCell::new(Vec::new());
        assert!(modal_credentials_present_in(
            environment([("HOME", "/home-fixture")]),
            |path| {
                seen.borrow_mut().push(path.to_path_buf());
                true
            },
        ));
        assert_eq!(
            seen.into_inner(),
            vec![PathBuf::from("/home-fixture/.modal.toml")],
            "the fallback must be the file Modal's own SDK reads"
        );
    }

    #[test]
    fn an_explicit_profile_override_wins_over_the_home_default() {
        let seen = std::cell::RefCell::new(Vec::new());
        assert!(!modal_credentials_present_in(
            environment([
                (MODAL_CONFIG_PATH, "/override-fixture/modal.toml"),
                ("HOME", "/home-fixture"),
            ]),
            |path| {
                seen.borrow_mut().push(path.to_path_buf());
                false
            },
        ));
        assert_eq!(
            seen.into_inner(),
            vec![PathBuf::from("/override-fixture/modal.toml")],
            "an operator who names a profile file must not be answered from another one"
        );
    }

    #[test]
    fn no_token_and_no_profile_file_is_absent() {
        assert!(!modal_credentials_present_in(
            environment([("HOME", "/home-fixture")]),
            |_| false,
        ));
    }

    /// The names are the whole point of the report: an operator has to be able
    /// to read which variable to set from the envelope alone.
    #[test]
    fn each_skipped_provider_names_every_variable_that_would_reach_it() {
        let xata = SkippedProvider::xata();
        assert_eq!(xata.provider, XATA);
        assert_eq!(xata.code, XATA_API_KEY_MISSING);
        assert_eq!(xata.missing, vec![REPOBOX_XATA_API_KEY, XATA_API_KEY]);

        let modal = SkippedProvider::modal();
        assert_eq!(modal.provider, MODAL);
        assert_eq!(modal.code, MODAL_CREDENTIALS_MISSING);
        assert_eq!(
            modal.missing,
            vec![MODAL_TOKEN_ID, MODAL_TOKEN_SECRET, MODAL_PROFILE_FILE]
        );
    }
}
