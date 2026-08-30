//! Host-side readiness observation for a hosted Modal sandbox (ADR 0001 §5).
//!
//! Certified physics: a sandbox cannot reliably reach its own public tunnel
//! (placement-dependent TCP refusal, platform#725), so readiness is only ever
//! observed from the **host**. Tunnel-up is not service-up: `Sandbox.create`
//! returns as soon as ports are allocated, long before nginx binds. Transport
//! failures classify as `000` and a Modal proxy miss as `502`; both mean
//! not-ready. Only an observed `200` is ready.

use std::time::Duration;

use repobox_core::stack::{BindingHealth, HostedReadiness};
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};

/// Health path served by nginx inside the sandbox through the `:8080` tunnel.
pub const GATEWAY_HEALTH_PATH: &str = "/api-health";
/// Browser-leg `MinIO` gate served through the `:9000` tunnel.
pub const MINIO_HEALTH_PATH: &str = "/minio/health/ready";

/// Cold-boot budget from ADR 0001 §5: warm 45-60s, first 200 at 2-4 min,
/// cold image bake plus `bun install`/`uv sync` up to 45 minutes.
pub const DEFAULT_READY_BUDGET_SECONDS: u64 = 45 * 60;
const DEFAULT_POLL_INTERVAL_MILLIS: u64 = 5_000;
const DEFAULT_REQUEST_TIMEOUT_SECONDS: u64 = 10;

const BUDGET_ENV: &str = "REPOBOX_HOSTED_READY_TIMEOUT_SECONDS";
const INTERVAL_ENV: &str = "REPOBOX_HOSTED_READY_INTERVAL_MILLIS";

/// Transport failure or timeout, reported the way `curl -w '%{http_code}'`
/// reports it so host probes and product events agree.
pub const TRANSPORT_FAILURE_CLASS: &str = "000";

/// One leg of the readiness gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadyLeg {
    /// `{gateway}/api-health` — the stack itself.
    Gateway,
    /// `{minio}/minio/health/ready` — the browser presign leg.
    Minio,
}

impl ReadyLeg {
    pub const fn path(self) -> &'static str {
        match self {
            Self::Gateway => GATEWAY_HEALTH_PATH,
            Self::Minio => MINIO_HEALTH_PATH,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Minio => "minio",
        }
    }
}

/// How long the gate may wait and how often it may probe.
#[derive(Clone, Copy, Debug)]
pub struct ReadyBudget {
    pub budget: Duration,
    pub interval: Duration,
    pub request_timeout: Duration,
}

impl Default for ReadyBudget {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(DEFAULT_READY_BUDGET_SECONDS),
            interval: Duration::from_millis(DEFAULT_POLL_INTERVAL_MILLIS),
            request_timeout: Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECONDS),
        }
    }
}

impl ReadyBudget {
    /// Read the internal overrides. ADR 0001 §5 keeps the budget off the CLI;
    /// these exist so tests (and a future operator escape hatch) can shorten
    /// a 45-minute wait without a new flag.
    pub fn from_environment() -> Self {
        let mut budget = Self::default();
        if let Some(seconds) = read_u64(BUDGET_ENV) {
            budget.budget = Duration::from_secs(seconds);
        }
        if let Some(millis) = read_u64(INTERVAL_ENV) {
            budget.interval = Duration::from_millis(millis);
        }
        // A per-request timeout longer than the whole budget would turn one
        // hung connection into the entire gate.
        if budget.request_timeout > budget.budget {
            budget.request_timeout = budget.budget.max(Duration::from_millis(1));
        }
        budget
    }
}

fn read_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// A host-side HTTP prober. One client is reused for every attempt so the
/// TLS handshake is not repaid on each poll.
pub struct ReadinessProbe {
    client: reqwest::Client,
}

impl ReadinessProbe {
    pub fn new(request_timeout: Duration) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(request_timeout)
            .build()
            .map_err(|error| {
                // Not a catalog refusal: this is the local TLS/DNS stack
                // failing to initialize, in the same family as the crate's
                // other `hosted_*_failed` runtime errors.
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "hosted_ready_probe_unavailable",
                    format!("could not build the host-side readiness HTTP client: {error}"),
                )
                .with_suggestion(
                    "Retry the command; if it persists, the host's TLS or DNS configuration is broken.",
                )
            })?;
        Ok(Self { client })
    }

    /// Classify one probe the way ADR 0001 §5 requires: `000` for any
    /// transport failure or timeout, otherwise the observed status code.
    /// Only `"200"` is ready.
    pub async fn class(&self, url: &str) -> String {
        match self.client.get(url).send().await {
            Ok(response) => response.status().as_u16().to_string(),
            Err(_) => TRANSPORT_FAILURE_CLASS.to_owned(),
        }
    }
}

/// Whether a probe class means the leg is serving.
pub fn class_is_ready(class: &str) -> bool {
    class == "200"
}

/// Map one observed probe class onto the wire readiness verdict.
pub fn readiness_from_class(class: &str) -> HostedReadiness {
    if class_is_ready(class) {
        HostedReadiness::Ready
    } else {
        HostedReadiness::NotReady
    }
}

/// One host-side probe for a read-only surface (`stack status`).
///
/// Read surfaces never wait: they report what one probe proves right now.
/// No gateway URL, or a probe client that cannot be built, is `unknown` —
/// never `ready`, and never `not_ready` (which would assert a live
/// observation this host did not make).
pub async fn observe_readiness(origin: Option<&str>, leg: ReadyLeg) -> HostedReadiness {
    let Some(origin) = origin.map(str::trim).filter(|value| !value.is_empty()) else {
        return HostedReadiness::Unknown;
    };
    let budget = ReadyBudget::from_environment();
    let Ok(probe) = ReadinessProbe::new(budget.request_timeout) else {
        return HostedReadiness::Unknown;
    };
    readiness_from_class(&probe.class(&health_url(origin, leg.path())).await)
}

/// Map a readiness verdict and a prior `200` onto binding health.
///
/// ADR 0001 §5: `000`/`502` are `starting` while the stack has never served,
/// but once a `200` has been observed for this launch a later non-200 is
/// `unhealthy` — a stack that regressed is not a stack that is still booting.
pub fn binding_health(readiness: HostedReadiness, has_served_before: bool) -> BindingHealth {
    match readiness {
        HostedReadiness::Ready => BindingHealth::Healthy,
        HostedReadiness::NotReady if has_served_before => BindingHealth::Unhealthy,
        HostedReadiness::NotReady => BindingHealth::Starting,
        HostedReadiness::NotChecked | HostedReadiness::Unknown => BindingHealth::Unknown,
    }
}

/// Join a tunnel origin and a health path without doubling or dropping `/`.
pub fn health_url(origin: &str, path: &str) -> String {
    format!("{}{path}", origin.trim_end_matches('/'))
}

/// Poll one leg from the host until it answers `200` or the budget is spent.
///
/// `on_attempt` observes every not-ready attempt (1-based) with its class so
/// the caller can emit `hosted_not_ready`; a ready attempt does not call it.
/// The first probe happens immediately — a warm sandbox should not pay a full
/// poll interval before its first `200`.
pub async fn wait_until_ready<F>(
    probe: &ReadinessProbe,
    leg: ReadyLeg,
    origin: &str,
    budget: ReadyBudget,
    mut on_attempt: F,
) -> Result<u32>
where
    F: FnMut(u32, &str) -> Result<()>,
{
    let url = health_url(origin, leg.path());
    let deadline = tokio::time::Instant::now() + budget.budget;
    let mut attempt = 0_u32;
    let last_class = loop {
        attempt = attempt.saturating_add(1);
        let class = probe.class(&url).await;
        if class_is_ready(&class) {
            return Ok(attempt);
        }
        on_attempt(attempt, &class)?;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break class;
        }
        let remaining = deadline - now;
        tokio::time::sleep(budget.interval.min(remaining)).await;
        if tokio::time::Instant::now() >= deadline {
            break class;
        }
    };
    Err(not_ready_timeout(leg, budget, attempt, &last_class))
}

fn not_ready_timeout(
    leg: ReadyLeg,
    budget: ReadyBudget,
    attempts: u32,
    last_class: &str,
) -> repobox_core::RepoboxError {
    StackErrorCode::HostedNotReadyTimeout.error(format!(
        "hosted Modal {} never answered HTTP 200 on {} after {attempts} host-side probe(s) over {}s (last class {last_class}); the sandbox is still running and still recorded",
        leg.label(),
        leg.path(),
        budget.budget.as_secs(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_READY_BUDGET_SECONDS, GATEWAY_HEALTH_PATH, MINIO_HEALTH_PATH, ReadyBudget,
        ReadyLeg, binding_health, class_is_ready, health_url, readiness_from_class,
    };
    use repobox_core::stack::{BindingHealth, HostedReadiness};

    #[test]
    fn only_200_is_ready() {
        assert!(class_is_ready("200"));
        for class in ["000", "502", "404", "503", "301", "204"] {
            assert!(!class_is_ready(class), "{class} must not be ready");
        }
    }

    #[test]
    fn health_urls_never_double_a_slash() {
        assert_eq!(
            health_url("https://gateway.example.modal.host", GATEWAY_HEALTH_PATH),
            "https://gateway.example.modal.host/api-health"
        );
        assert_eq!(
            health_url("https://gateway.example.modal.host/", GATEWAY_HEALTH_PATH),
            "https://gateway.example.modal.host/api-health"
        );
        assert_eq!(
            health_url("https://minio.example.modal.host/", MINIO_HEALTH_PATH),
            "https://minio.example.modal.host/minio/health/ready"
        );
    }

    #[test]
    fn legs_carry_the_certified_paths() {
        assert_eq!(ReadyLeg::Gateway.path(), "/api-health");
        assert_eq!(ReadyLeg::Minio.path(), "/minio/health/ready");
    }

    #[test]
    fn a_regressed_stack_is_unhealthy_not_starting() {
        assert_eq!(
            binding_health(HostedReadiness::NotReady, false),
            BindingHealth::Starting
        );
        assert_eq!(
            binding_health(HostedReadiness::NotReady, true),
            BindingHealth::Unhealthy
        );
        assert_eq!(
            binding_health(HostedReadiness::Ready, false),
            BindingHealth::Healthy
        );
        assert_eq!(
            binding_health(HostedReadiness::Unknown, true),
            BindingHealth::Unknown
        );
        assert_eq!(
            binding_health(HostedReadiness::NotChecked, true),
            BindingHealth::Unknown
        );
    }

    #[test]
    fn readiness_never_reports_ready_without_a_200() {
        assert_eq!(readiness_from_class("200"), HostedReadiness::Ready);
        for class in ["000", "502", "503", "404"] {
            assert_eq!(readiness_from_class(class), HostedReadiness::NotReady);
        }
    }

    #[test]
    fn the_default_budget_is_the_adr_cold_boot_budget() {
        assert_eq!(DEFAULT_READY_BUDGET_SECONDS, 2_700);
        assert_eq!(
            ReadyBudget::default().budget.as_secs(),
            DEFAULT_READY_BUDGET_SECONDS
        );
    }
}
