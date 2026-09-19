//! Resolving one whole-stack runtime out of argv and the manifest (ADR 0002 §4).
//!
//! Three inputs can name a runtime: `--runtime <name>`, the deprecated
//! `--hosted modal` alias, and the manifest's `runtime.default`. Exactly one
//! runtime may win, and the two argv forms disagreeing is a refusal rather
//! than a precedence rule — a silent winner there launches the wrong cloud,
//! and under Daytona that means a billed sandbox on a provider the operator
//! did not name.

use repobox_core::Result;
use repobox_core::runtime_selector::RuntimeSelector;
use repobox_core::stack_errors::StackErrorCode;

/// The exact `--hosted` token retained as a deprecated alias for
/// `--runtime modal`. No other binding name is ever intercepted.
pub const HOSTED_RUNTIME_ALIAS_MODAL: &str = "modal";

/// What [`resolve_runtime`] decided, and what argv is left over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeResolution {
    /// The one runtime this launch runs on.
    pub runtime: RuntimeSelector,
    /// `--hosted` values that were *not* the alias, so still binding names.
    pub remaining_hosted: Vec<String>,
    /// Whether the deprecated `--hosted modal` alias was used at all, so the
    /// caller can emit the deprecation diagnostic exactly once per invocation
    /// however many times the repeatable flag carried the token.
    pub alias_used: bool,
}

/// Merge `--runtime`, the `--hosted modal` alias and the manifest default.
///
/// Precedence is argv then manifest then `local`. Both argv forms are argv, so
/// neither is ever overridden by the manifest; when they name *different*
/// runtimes this refuses with `hosted_runtime_conflict` instead of picking
/// one.
pub fn resolve_runtime(
    flag: Option<RuntimeSelector>,
    hosted: &[String],
    manifest_default: Option<RuntimeSelector>,
) -> Result<RuntimeResolution> {
    let mut alias = None;
    let mut remaining_hosted = Vec::new();
    for value in hosted {
        if value == HOSTED_RUNTIME_ALIAS_MODAL {
            alias = Some(RuntimeSelector::Modal);
        } else {
            remaining_hosted.push(value.clone());
        }
    }

    if let (Some(flag), Some(alias)) = (flag, alias)
        && flag != alias
    {
        return Err(StackErrorCode::HostedRuntimeConflict.error(format!(
            "`--runtime {}` and `--hosted {}` name two different runtimes; one stack runs on exactly one runtime",
            flag.as_str(),
            alias.as_str(),
        )));
    }

    Ok(RuntimeResolution {
        runtime: flag
            .or(alias)
            .or(manifest_default)
            .unwrap_or(RuntimeSelector::Local),
        remaining_hosted,
        alias_used: alias.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosted(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn nothing_named_anywhere_is_local() {
        let resolved = resolve_runtime(None, &[], None).expect("resolve");
        assert_eq!(resolved.runtime, RuntimeSelector::Local);
        assert!(!resolved.alias_used);
    }

    #[test]
    fn the_manifest_default_applies_only_when_argv_names_nothing() {
        let from_manifest =
            resolve_runtime(None, &[], Some(RuntimeSelector::Daytona)).expect("resolve");
        assert_eq!(from_manifest.runtime, RuntimeSelector::Daytona);

        let overridden = resolve_runtime(
            Some(RuntimeSelector::Local),
            &[],
            Some(RuntimeSelector::Daytona),
        )
        .expect("resolve");
        assert_eq!(
            overridden.runtime,
            RuntimeSelector::Local,
            "`--runtime local` must be able to override a cloud manifest default without editing it"
        );
    }

    /// The alias is argv, so it beats the manifest exactly as `--runtime` does.
    #[test]
    fn the_alias_beats_the_manifest_default_and_reports_itself() {
        let resolved = resolve_runtime(None, &hosted(&["modal"]), Some(RuntimeSelector::Daytona))
            .expect("resolve");
        assert_eq!(resolved.runtime, RuntimeSelector::Modal);
        assert!(resolved.alias_used);
        assert!(resolved.remaining_hosted.is_empty());
    }

    #[test]
    fn non_alias_hosted_values_survive_as_binding_names() {
        let resolved =
            resolve_runtime(None, &hosted(&["search", "modal", "api"]), None).expect("resolve");
        assert_eq!(resolved.runtime, RuntimeSelector::Modal);
        assert_eq!(resolved.remaining_hosted, hosted(&["search", "api"]));
    }

    /// Repeating the alias must not repeat the deprecation notice.
    #[test]
    fn the_alias_is_reported_once_however_often_it_is_repeated() {
        let resolved = resolve_runtime(None, &hosted(&["modal", "modal"]), None).expect("resolve");
        assert!(resolved.alias_used);
        assert!(resolved.remaining_hosted.is_empty());
    }

    #[test]
    fn agreement_between_the_flag_and_the_alias_is_accepted() {
        let resolved = resolve_runtime(Some(RuntimeSelector::Modal), &hosted(&["modal"]), None)
            .expect("resolve");
        assert_eq!(resolved.runtime, RuntimeSelector::Modal);
        assert!(resolved.alias_used);
    }

    #[test]
    fn disagreement_is_a_conflict_and_never_a_precedence_rule() {
        for flag in [RuntimeSelector::Daytona, RuntimeSelector::Local] {
            let error = resolve_runtime(Some(flag), &hosted(&["modal"]), None)
                .expect_err("two named runtimes must refuse");
            assert_eq!(error.code, "hosted_runtime_conflict");
            assert!(
                error.message.contains(flag.as_str()) && error.message.contains("--hosted modal"),
                "the refusal must name both selectors: {}",
                error.message
            );
        }
    }
}
