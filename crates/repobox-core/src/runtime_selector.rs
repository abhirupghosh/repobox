//! The whole-stack runtime selector (ADR 0002 §4).
//!
//! One stack runs on exactly one runtime. `local` is the native/compose
//! supervisors on this host; `modal` and `daytona` are one cloud sandbox per
//! stack. The selector lives in `repobox-core` because two very different
//! readers need the same three tokens: `cli.rs` parses them out of argv, and
//! `workspace.rs` deserializes one of them out of the manifest's
//! `runtime.default`.
//!
//! It is deliberately *not* `Option<HostedRuntime>`: "no runtime was named"
//! and "the local runtime was named" resolve to the same fate but are not the
//! same statement, and [`RuntimeSelector::hosted`] is the one place that
//! collapses them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Which whole-stack runtime a launch runs on.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeSelector {
    /// Native and compose supervisors on this host.
    Local,
    /// One Modal sandbox per stack.
    Modal,
    /// One Daytona sandbox per stack.
    Daytona,
}

impl RuntimeSelector {
    /// Every token, in the order help and error messages list them.
    pub const TOKENS: [&'static str; 3] = ["local", "modal", "daytona"];

    /// The wire token. This is the string that appears in argv, in the
    /// manifest, in `hosted/<provider>/` record paths and in every refusal.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Modal => "modal",
            Self::Daytona => "daytona",
        }
    }

    /// Human-facing provider name, for prose that already reads "hosted Modal".
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Modal => "Modal",
            Self::Daytona => "Daytona",
        }
    }

    /// Parse a wire token. `None` for anything else — callers decide whether
    /// that is a clap error, a manifest error, or a binding name.
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "local" => Some(Self::Local),
            "modal" => Some(Self::Modal),
            "daytona" => Some(Self::Daytona),
            _ => None,
        }
    }

    /// `Some(self)` for a cloud runtime, `None` for `local`.
    ///
    /// The hosted half of the codebase is written against "which hosted
    /// runtime, if any", and this is the only conversion into that shape.
    pub fn hosted(self) -> Option<Self> {
        match self {
            Self::Local => None,
            other => Some(other),
        }
    }

    /// Whether the name is reserved as a runtime selector, so a workspace
    /// binding of that name collides with it.
    pub fn is_reserved_token(name: &str) -> bool {
        Self::from_token(name).is_some_and(|selector| selector.hosted().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_token_round_trips_through_its_wire_string() {
        for token in RuntimeSelector::TOKENS {
            let selector = RuntimeSelector::from_token(token).expect("a listed token parses");
            assert_eq!(selector.as_str(), token);
        }
        assert_eq!(RuntimeSelector::from_token("bogus"), None);
    }

    #[test]
    fn local_is_the_only_selector_that_is_not_hosted() {
        assert_eq!(RuntimeSelector::Local.hosted(), None);
        assert_eq!(
            RuntimeSelector::Modal.hosted(),
            Some(RuntimeSelector::Modal)
        );
        assert_eq!(
            RuntimeSelector::Daytona.hosted(),
            Some(RuntimeSelector::Daytona)
        );
    }

    /// `local` is a legal binding name; only the cloud runtimes are reserved,
    /// because only they name a `hosted/<provider>/` record directory.
    #[test]
    fn only_the_cloud_runtimes_reserve_a_binding_name() {
        assert!(RuntimeSelector::is_reserved_token("modal"));
        assert!(RuntimeSelector::is_reserved_token("daytona"));
        assert!(!RuntimeSelector::is_reserved_token("local"));
        assert!(!RuntimeSelector::is_reserved_token("postgres"));
    }

    #[test]
    fn the_manifest_spells_a_selector_in_lowercase() {
        let parsed: RuntimeSelector = serde_yaml_ng::from_str("daytona").expect("parse");
        assert_eq!(parsed, RuntimeSelector::Daytona);
        assert_eq!(
            serde_json::to_string(&RuntimeSelector::Modal).expect("serialize"),
            "\"modal\""
        );
    }
}
