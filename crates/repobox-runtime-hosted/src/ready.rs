//! Host-side readiness observation for a hosted sandbox (ADR 0001 §5).
//!
//! Certified physics: a sandbox cannot reliably reach its own public tunnel
//! (placement-dependent TCP refusal, platform#725), so readiness is only ever
//! observed from the **host**. Tunnel-up is not service-up: `Sandbox.create`
//! returns as soon as ports are allocated, long before nginx binds. Transport
//! failures classify as `000` and a Modal proxy miss as `502`; both mean
//! not-ready. Only an observed `200` is ready.

use std::time::Duration;

use async_trait::async_trait;
use repobox_core::runtime_selector::RuntimeSelector;
use repobox_core::stack::{BindingHealth, HostedReadiness};
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};

/// Health path served by nginx inside the sandbox through the `:8080` tunnel.
pub const GATEWAY_HEALTH_PATH: &str = "/api-health";
/// Browser-leg `MinIO` gate served through the `:9000` tunnel.
pub const MINIO_HEALTH_PATH: &str = "/minio/health/ready";
/// The frontend's own gate, served by `next start` behind the same `:8080`.
///
/// A separate leg from the gateway, because the two fail apart and the way
/// they fail apart is the single most confusing thing a hosted platform
/// sandbox does: release admission short-circuits exactly this path, so a
/// sandbox whose build stamp does not match `SANDBOX_GIT_SHA` answers 200 on
/// `/api-health` and 503 "Maintenance in progress" here, forever. Gating only
/// the gateway would report that sandbox ready.
pub const FRONTEND_HEALTH_PATH: &str = "/sign-in";
/// noVNC's entry document on the desktop's own port.
///
/// Not `/`, which serves websockify's directory listing of the noVNC install
/// tree — useless to a browser and a small information leak.
pub const DESKTOP_HEALTH_PATH: &str = "/vnc.html";

/// Cold-boot budget from ADR 0001 §5: warm 45-60s, first 200 at 2-4 min,
/// cold image bake plus `bun install`/`uv sync` up to 45 minutes.
pub const DEFAULT_READY_BUDGET_SECONDS: u64 = 45 * 60;
const DEFAULT_POLL_INTERVAL_MILLIS: u64 = 5_000;
const DEFAULT_REQUEST_TIMEOUT_SECONDS: u64 = 10;
/// How often the gate may spend a control-plane liveness poll.
///
/// A liveness check is a sidecar round trip (`uv run --with modal`), which is
/// far dearer than an HTTP probe, so it is rate-limited rather than run on
/// every attempt — but the *first* not-ready attempt always checks, which is
/// what turns the audit's four-minute corpse probe into a fail-fast. The one
/// exception is a leg left with less than [`LIVENESS_TIMEOUT_GRACE_MILLIS`],
/// which has no time to hand a probe at all.
const DEFAULT_LIVENESS_INTERVAL_MILLIS: u64 = 30_000;
/// Ceiling on one liveness poll made *inside* the readiness loop.
///
/// A poll is a sidecar round trip, and the sidecar's ordinary control-plane
/// deadline is 300s. Awaiting that from inside the gate is what let a poll
/// begun near the readiness deadline run minutes past the budget `stack up`
/// promised, and it blinds the HTTP leg for the whole time it runs. A minute is
/// far under the control deadline and still long enough for a cold
/// `uv run --with modal` resolve to answer, so the corpse fail-fast keeps its
/// teeth. The budget that is left bounds it again, always.
const DEFAULT_LIVENESS_TIMEOUT_MILLIS: u64 = 60_000;
/// How far ahead of the loop's own backstop a probe is asked to finish, so a
/// probe that honours its deadline reports its own verdict — and emits its own
/// `hosted_liveness` event — instead of racing the backstop that would drop it.
///
/// It doubles as the floor on spending a poll at all: with less than this left,
/// the probe's own deadline would be zero, and asking for an observation while
/// handing over no time to make it is not asking. The gate leaves it unmade and
/// the timeout says so. Deliberately small — the audit's fail-fast has to keep
/// working for the short budgets CI sets, not only for the 45-minute default.
const LIVENESS_TIMEOUT_GRACE_MILLIS: u64 = 250;

const BUDGET_ENV: &str = "REPOBOX_HOSTED_READY_TIMEOUT_SECONDS";
const INTERVAL_ENV: &str = "REPOBOX_HOSTED_READY_INTERVAL_MILLIS";
const LIVENESS_INTERVAL_ENV: &str = "REPOBOX_HOSTED_LIVENESS_INTERVAL_MILLIS";
/// Opt out of the launch-time gate entirely. Deliberately an environment
/// variable and not a flag: `--detach` is the flag every CI invocation already
/// passes by habit, and overloading it into "skip the readiness proof" is how
/// the audit's P0 (`exit 0` for a sandbox that never served) comes back.
const SKIP_GATE_ENV: &str = "REPOBOX_HOSTED_SKIP_READY";
/// Opt out of the single read-surface probe on `stack status`.
const STATUS_PROBE_ENV: &str = "REPOBOX_HOSTED_STATUS_PROBE";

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
    /// `{gateway}/sign-in` — the frontend, and the release-admission gate.
    Frontend,
    /// `{desktop}/vnc.html` — the noVNC document, when a desktop was started.
    Desktop,
}

impl ReadyLeg {
    pub const fn path(self) -> &'static str {
        match self {
            Self::Gateway => GATEWAY_HEALTH_PATH,
            Self::Minio => MINIO_HEALTH_PATH,
            Self::Frontend => FRONTEND_HEALTH_PATH,
            Self::Desktop => DESKTOP_HEALTH_PATH,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Gateway => "gateway",
            Self::Minio => "minio",
            Self::Frontend => "frontend",
            Self::Desktop => "desktop",
        }
    }
}

/// How long the gate may wait and how often it may probe.
#[derive(Clone, Copy, Debug)]
pub struct ReadyBudget {
    /// How long *this leg* may wait. One gate can have two legs, so this is
    /// the whole budget for the first leg and the remainder for the second.
    pub budget: Duration,
    /// The whole gate's budget, kept for honest reporting: a `MinIO` leg that
    /// inherits four seconds of a 2700s gate must not claim the gate was 4s.
    pub total: Duration,
    pub interval: Duration,
    pub request_timeout: Duration,
    /// Minimum spacing between control-plane liveness polls. The first
    /// not-ready attempt always polls regardless of this, provided the leg has
    /// budget left to spend on one.
    pub liveness_interval: Duration,
    /// Ceiling on one liveness poll. The bound a poll actually runs under is
    /// the smaller of this and the budget still left, so no poll can outlive
    /// the gate that started it.
    pub liveness_timeout: Duration,
}

impl Default for ReadyBudget {
    fn default() -> Self {
        let budget = Duration::from_secs(DEFAULT_READY_BUDGET_SECONDS);
        Self {
            budget,
            total: budget,
            interval: Duration::from_millis(DEFAULT_POLL_INTERVAL_MILLIS),
            request_timeout: Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECONDS),
            liveness_interval: Duration::from_millis(DEFAULT_LIVENESS_INTERVAL_MILLIS),
            liveness_timeout: Duration::from_millis(DEFAULT_LIVENESS_TIMEOUT_MILLIS),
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
            budget.total = budget.budget;
        }
        if let Some(millis) = read_u64(INTERVAL_ENV) {
            budget.interval = Duration::from_millis(millis);
        }
        if let Some(millis) = read_u64(LIVENESS_INTERVAL_ENV) {
            budget.liveness_interval = Duration::from_millis(millis);
        }
        // A per-request timeout longer than the whole budget would turn one
        // hung connection into the entire gate.
        if budget.request_timeout > budget.budget {
            budget.request_timeout = budget.budget.max(Duration::from_millis(1));
        }
        budget
    }

    /// This leg's share of the gate: whatever is left of `total`.
    ///
    /// `total` is untouched, so an exhausted second leg still reports the
    /// budget the operator actually configured.
    #[must_use]
    pub fn remaining_after(mut self, elapsed: Duration) -> Self {
        self.budget = self.total.saturating_sub(elapsed);
        self
    }
}

/// Whether the operator opted out of the launch-time readiness gate.
///
/// `--detach` deliberately does **not** do this: ADR 0001 §11 says a hosted
/// sandbox "is already detached", so the flag has nothing to change, and the
/// audit's live P0 repro passed `--detach`. Opting out reports
/// `readiness: not_checked` — never `ready`.
pub fn gate_skipped_by_environment() -> bool {
    read_flag(SKIP_GATE_ENV) == Some(true)
}

/// Whether `stack status` may spend one host-side probe (default: yes).
pub fn status_probe_enabled() -> bool {
    read_flag(STATUS_PROBE_ENV) != Some(false)
}

fn read_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn read_flag(name: &str) -> Option<bool> {
    let raw = std::env::var(name).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// A host-side HTTP prober. One client is reused for every attempt so the
/// TLS handshake is not repaid on each poll.
///
/// It also carries the provider whose gate it is driving, because the two
/// refusals this module formats name a sandbox and there is now more than one
/// kind. The label rides on the probe rather than on `wait_until_ready`'s
/// argument list so the gate's call sites — and the readiness tests pinned to
/// their wording — do not change arity for a field only the message reads.
pub struct ReadinessProbe {
    client: reqwest::Client,
    provider: &'static str,
}

impl ReadinessProbe {
    /// A probe for Modal's gate. Modal is the default because it is the only
    /// runtime whose gate exists today; PR5 gives Daytona's gate its own
    /// [`ReadinessProbe::for_provider`] rather than inheriting this one.
    pub fn new(request_timeout: Duration) -> Result<Self> {
        Self::for_provider(request_timeout, RuntimeSelector::Modal)
    }

    /// A probe whose refusals name `provider`, carrying that provider's
    /// standing request headers.
    ///
    /// Daytona's preview proxy shows a browser interstitial on a first load;
    /// `X-Daytona-Skip-Preview-Warning` suppresses it. It is a constant, not a
    /// credential, which is why it lives on the client rather than on a leg.
    ///
    /// There is deliberately **no** `x-daytona-preview-token` here, and no way
    /// to put one here. That token is sandbox-wide — measured live, it
    /// authenticates the web terminal on `22222` and the toolbox API on `2280`
    /// — so a gate that carried it would hold a root shell for its whole
    /// budget and put it one careless event away from a log line. The private
    /// legs probe the **signed, port-scoped** URL instead, which is
    /// bare-fetchable and 401s on every other port.
    pub fn for_provider(request_timeout: Duration, provider: RuntimeSelector) -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        if provider == RuntimeSelector::Daytona {
            headers.insert(
                reqwest::header::HeaderName::from_static("x-daytona-skip-preview-warning"),
                reqwest::header::HeaderValue::from_static("true"),
            );
        }
        let client = reqwest::Client::builder()
            .timeout(request_timeout)
            .default_headers(headers)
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
        Ok(Self {
            client,
            provider: provider.display_name(),
        })
    }

    /// The provider name this probe's refusals use.
    pub fn provider(&self) -> &'static str {
        self.provider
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

/// What one control-plane observation proved about the sandbox itself.
///
/// Deliberately four states, not a `bool`. The audit's readiness gate asserted
/// "the sandbox is still running" in a message that had never asked, so the
/// type makes "nobody looked" and "the look failed" separately expressible from
/// "it is running" — and neither of them may be reported as liveness.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Liveness {
    /// No liveness observation was made. Never means running.
    #[default]
    NotChecked,
    /// The provider reported the sandbox task as still running.
    Running,
    /// The provider reported the sandbox task as finished. `exit_code` is
    /// `None` when the provider reported a death without a code.
    Exited { exit_code: Option<i64> },
    /// The sandbox is alive and the **supervisor inside it** has exited.
    ///
    /// A third state rather than a flavour of `Exited`, because the two send
    /// an agent to opposite places. A Modal sandbox whose entrypoint exited is
    /// gone and its work with it; a Daytona sandbox whose supervisor exited is
    /// a perfectly healthy, resumable machine sitting behind a permanent 502,
    /// with every log the boot wrote still on its disk. Reporting one as the
    /// other is how somebody deletes a sandbox they only needed to re-boot.
    SupervisorExited { exit_code: Option<i64> },
    /// The observation itself failed. Proves neither running nor exited.
    Unknown { reason: String },
}

impl Liveness {
    /// The wire word for this observation: `not_checked`, `running`,
    /// `exited`, or `unknown`.
    pub const fn state(&self) -> &'static str {
        match self {
            Self::NotChecked => "not_checked",
            Self::Running => "running",
            Self::Exited { .. } => "exited",
            Self::SupervisorExited { .. } => "supervisor_exited",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub const fn exit_code(&self) -> Option<i64> {
        match self {
            Self::Exited { exit_code } | Self::SupervisorExited { exit_code } => *exit_code,
            _ => None,
        }
    }

    /// A clause an error message can assert without overclaiming.
    fn clause(&self) -> String {
        match self {
            Self::NotChecked => "the sandbox's liveness was not checked".to_owned(),
            Self::Running => "the sandbox was still running at the last liveness check".to_owned(),
            Self::Exited { exit_code } => format!(
                "the sandbox had already exited ({})",
                describe_exit_code(*exit_code)
            ),
            Self::SupervisorExited { exit_code } => format!(
                "the sandbox was running and its supervisor had already exited ({})",
                describe_exit_code(*exit_code)
            ),
            Self::Unknown { reason } => {
                format!("the sandbox's liveness could not be read ({reason})")
            }
        }
    }
}

fn describe_exit_code(exit_code: Option<i64>) -> String {
    exit_code.map_or_else(
        || "the provider reported no exit code".to_owned(),
        |code| format!("exit code {code}"),
    )
}

/// A control-plane liveness observer for the sandbox behind a readiness gate.
///
/// Implementations never fail: an observation that cannot be made is
/// [`Liveness::Unknown`], because a failed poll is not evidence of death and
/// tearing a launch down on one would be worse than the bug this fixes.
///
/// `deadline` is how long the caller can afford to wait — never the
/// implementation's own idea of a control-plane timeout. An implementation that
/// overruns it is bounded by the caller anyway (`observe_within`); honouring
/// it is what lets the implementation report — and stream — its own verdict
/// instead of being dropped mid-flight.
#[async_trait]
pub trait LivenessProbe: Sync {
    async fn observe(&self, deadline: Duration) -> Liveness;

    /// The sandbox this probe answers about, when it knows one.
    ///
    /// [`Liveness`] carries a verdict, not an identity, so without this the
    /// gate could report *that* a sandbox died but never *which* — and the
    /// name is the whole handle an operator has left for `stack logs`,
    /// `stack down`, or a control-plane look-up outside repobox.
    fn sandbox_id(&self) -> Option<&str> {
        None
    }
}

/// One liveness observation under a hard bound.
///
/// Two layers, deliberately. The probe is *handed* the bound so the real one
/// can kill its sidecar and report its own `unknown`, and the call is *also*
/// wrapped, because the trait is public and the gate's promise about its budget
/// cannot rest on an implementation honouring what it was told. The probe's
/// share is a quarter-second shorter than the backstop so the two do not race
/// for the same instant. An observation that did not finish is
/// [`Liveness::Unknown`]: it proves neither life nor death, which is exactly
/// what not finishing means.
async fn observe_within(probe: &dyn LivenessProbe, bound: Duration) -> Liveness {
    let deadline = bound.saturating_sub(Duration::from_millis(LIVENESS_TIMEOUT_GRACE_MILLIS));
    (tokio::time::timeout(bound, probe.observe(deadline)).await).unwrap_or_else(|_| {
        Liveness::Unknown {
            reason: format!(
                "the control-plane poll did not answer within the {}ms the readiness budget allowed",
                bound.as_millis()
            ),
        }
    })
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
///
/// This is a blocking network call bounded by the per-request timeout (10s by
/// default), so an unreachable gateway costs one timeout per `stack status`.
/// `REPOBOX_HOSTED_STATUS_PROBE=0` skips it and reports `not_checked`.
pub async fn observe_readiness(origin: Option<&str>, leg: ReadyLeg) -> HostedReadiness {
    if !status_probe_enabled() {
        return HostedReadiness::NotChecked;
    }
    let Some(origin) = origin.map(str::trim).filter(|value| !value.is_empty()) else {
        return HostedReadiness::Unknown;
    };
    let budget = ReadyBudget::from_environment();
    let Ok(probe) = ReadinessProbe::new(budget.request_timeout) else {
        return HostedReadiness::Unknown;
    };
    readiness_from_class(&probe.class(&health_url(origin, leg.path())).await)
}

/// Map a readiness verdict, a prior `200`, and a liveness observation onto
/// binding health.
///
/// ADR 0001 §5: `000`/`502` are `starting` while the stack has never served,
/// but once a `200` has been observed for this launch a later non-200 is
/// `unhealthy` — a stack that regressed is not a stack that is still booting.
///
/// A sandbox the control plane says has **exited** — or whose supervisor has —
/// is `unhealthy` whatever the HTTP class said, including on its first probe: `starting` for a corpse is
/// exactly the claim the audit caught the gate making, and an agent that reads
/// `starting` will keep waiting for a process that can never serve.
pub fn binding_health(
    readiness: HostedReadiness,
    has_served_before: bool,
    liveness: &Liveness,
) -> BindingHealth {
    // A dead supervisor counts too. The sandbox is alive, so nothing else
    // here would notice, and `starting` for a stack sitting behind a permanent
    // 502 is the same claim the audit caught the gate making about a corpse.
    if matches!(
        liveness,
        Liveness::Exited { .. } | Liveness::SupervisorExited { .. }
    ) {
        return BindingHealth::Unhealthy;
    }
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
///
/// `liveness`, when supplied, is interleaved into the same loop: the first
/// not-ready attempt polls the control plane, and later attempts poll no more
/// often than `budget.liveness_interval`. A sandbox the control plane reports
/// as **exited** ends the gate immediately with `hosted_sandbox_exited` — the
/// audit's live P0 kept probing a corpse's gateway for four minutes after its
/// entrypoint had died. A liveness observation that fails is never treated as
/// death; it is remembered so the timeout message can say so.
///
/// Each poll runs under `min(budget.liveness_timeout, remaining budget)`, so
/// the leg returns inside `budget.budget` whatever the control plane does. A
/// remainder too short to ask in ends the gate on the timeout path with the
/// liveness it had actually observed — never with a guess.
pub async fn wait_until_ready<F>(
    probe: &ReadinessProbe,
    leg: ReadyLeg,
    origin: &str,
    budget: ReadyBudget,
    liveness: Option<&dyn LivenessProbe>,
    mut on_attempt: F,
) -> Result<u32>
where
    F: FnMut(u32, &str) -> Result<()>,
{
    let url = health_url(origin, leg.path());
    let started = tokio::time::Instant::now();
    let deadline = started + budget.budget;
    let mut attempt = 0_u32;
    let mut observed = Liveness::NotChecked;
    let mut observed_at: Option<tokio::time::Instant> = None;
    let last_class = loop {
        attempt = attempt.saturating_add(1);
        let class = probe.class(&url).await;
        if class_is_ready(&class) {
            return Ok(attempt);
        }
        on_attempt(attempt, &class)?;
        if let Some(liveness) = liveness
            && observed_at.is_none_or(|last| last.elapsed() >= budget.liveness_interval)
        {
            // Every in-loop poll is bounded by what is left of this leg's
            // budget, never by the sidecar's own control-plane deadline: a poll
            // begun near the deadline under that deadline could hold the gate
            // for minutes after the budget it promised had run out. Too little
            // left to ask is not a licence to guess — the observation is left
            // unmade and the timeout below says so.
            let bound = budget
                .liveness_timeout
                .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
            if bound > Duration::from_millis(LIVENESS_TIMEOUT_GRACE_MILLIS) {
                observed = observe_within(liveness, bound).await;
                observed_at = Some(tokio::time::Instant::now());
                match observed {
                    Liveness::Exited { exit_code } => {
                        return Err(sandbox_exited(
                            probe.provider(),
                            leg,
                            attempt,
                            &class,
                            exit_code,
                            liveness.sandbox_id(),
                        ));
                    }
                    // The rule that turns a 45-minute wait into a 30-second
                    // answer. nginx binds last, so a supervisor that died at
                    // any earlier step leaves this leg at 502 for the entire
                    // budget while the control plane reports a healthy
                    // sandbox — which is exactly what the first live run did.
                    Liveness::SupervisorExited { exit_code } => {
                        return Err(supervisor_exited(
                            probe.provider(),
                            leg,
                            attempt,
                            &class,
                            exit_code,
                            liveness.sandbox_id(),
                        ));
                    }
                    _ => {}
                }
            }
        }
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
    // The whole gate's elapsed time, not just this leg's: `budget.budget` is
    // the remainder handed to a second leg, and reporting that would describe
    // a 45-minute gate as a few seconds.
    let waited = budget.total.saturating_sub(budget.budget) + started.elapsed();
    Err(not_ready_timeout(
        probe.provider(),
        leg,
        budget,
        attempt,
        &last_class,
        waited,
        &observed,
    ))
}

/// The gate's answer to a sandbox whose task is already finished.
///
/// Runtime class (exit 1), the same family as `hosted_not_ready_timeout`: the
/// launch really did create a billed sandbox and really did leave a record, so
/// this is a failed operation, not a misuse of the CLI.
fn sandbox_exited(
    provider: &str,
    leg: ReadyLeg,
    attempts: u32,
    last_class: &str,
    exit_code: Option<i64>,
    sandbox_id: Option<&str>,
) -> repobox_core::RepoboxError {
    let named = sandbox_id.map(|id| format!(" `{id}`")).unwrap_or_default();
    StackErrorCode::HostedSandboxExited.error(format!(
        "the hosted {provider} sandbox{named} exited ({}) while the host-side readiness gate was waiting for HTTP 200 on {} ({} probe(s), last class {last_class}); its launch record was kept so `repobox stack logs`, `repobox stack status` and `repobox stack down` can still reach it",
        describe_exit_code(exit_code),
        leg.path(),
        attempts,
    ))
}

/// The gate's answer to a live sandbox whose supervisor is already finished.
///
/// Runtime class (exit 1), like its two neighbours, and deliberately its own
/// code. `hosted_sandbox_exited` means the machine is gone; this means the
/// machine is fine and the stack on it is dead, with every log the boot wrote
/// still readable. The remedy differs accordingly, and the message names it.
fn supervisor_exited(
    provider: &str,
    leg: ReadyLeg,
    attempts: u32,
    last_class: &str,
    exit_code: Option<i64>,
    sandbox_id: Option<&str>,
) -> repobox_core::RepoboxError {
    let named = sandbox_id.map(|id| format!(" `{id}`")).unwrap_or_default();
    StackErrorCode::HostedSupervisorExited.error(format!(
        "the platform supervisor inside the hosted {provider} sandbox{named} exited ({}) while the host-side readiness gate was waiting for HTTP 200 on {} ({} probe(s), last class {last_class}); the sandbox itself is still running, so its logs and its filesystem are intact",
        describe_exit_code(exit_code),
        leg.path(),
        attempts,
    ))
}

/// The exhausted-budget message.
///
/// It reports only what was observed. The pre-Wave-2 wording ended "the sandbox
/// is still running and still recorded" on a gate that had never asked whether
/// the sandbox was running — and the audit's live repro proved it wrong, since
/// the entrypoint had died 80 seconds in. The liveness clause now comes from an
/// actual observation, or says plainly that none was made.
fn not_ready_timeout(
    provider: &str,
    leg: ReadyLeg,
    budget: ReadyBudget,
    attempts: u32,
    last_class: &str,
    waited: Duration,
    liveness: &Liveness,
) -> repobox_core::RepoboxError {
    StackErrorCode::HostedNotReadyTimeout.error(format!(
        "hosted {provider} {} never answered HTTP 200 on {} after {attempts} host-side probe(s) over {}s of the {}s readiness budget (last class {last_class}); {}, and its launch record was kept",
        leg.label(),
        leg.path(),
        waited.as_secs(),
        budget.total.as_secs(),
        liveness.clause(),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        DEFAULT_READY_BUDGET_SECONDS, DESKTOP_HEALTH_PATH, FRONTEND_HEALTH_PATH,
        GATEWAY_HEALTH_PATH, Liveness, MINIO_HEALTH_PATH, ReadyBudget, ReadyLeg, binding_health,
        class_is_ready, health_url, readiness_from_class,
    };
    use repobox_core::stack::{BindingHealth, HostedReadiness};

    /// The four legs are four different failures, and the one that matters is
    /// the pair on the same port: release admission short-circuits `/sign-in`,
    /// so a sandbox with a mismatched build stamp is 200 on the gateway and
    /// 503 on the frontend forever.
    #[test]
    fn every_leg_has_its_own_path_and_its_own_label() {
        let legs = [
            (ReadyLeg::Gateway, GATEWAY_HEALTH_PATH, "gateway"),
            (ReadyLeg::Minio, MINIO_HEALTH_PATH, "minio"),
            (ReadyLeg::Frontend, FRONTEND_HEALTH_PATH, "frontend"),
            (ReadyLeg::Desktop, DESKTOP_HEALTH_PATH, "desktop"),
        ];
        for (leg, path, label) in legs {
            assert_eq!(leg.path(), path);
            assert_eq!(leg.label(), label);
        }
        let paths = legs.map(|(leg, _, _)| leg.path());
        for (index, path) in paths.iter().enumerate() {
            assert!(
                !paths[index + 1..].contains(path),
                "two legs share the path {path}"
            );
        }
        // noVNC's entry document, never the preview root: that serves
        // websockify's directory listing of the install tree.
        assert_eq!(DESKTOP_HEALTH_PATH, "/vnc.html");
    }

    /// A dead supervisor and a dead sandbox are opposite situations and must
    /// never collapse onto one word: one machine is gone, the other is fine
    /// and holds every log the boot wrote.
    #[test]
    fn a_dead_supervisor_is_never_reported_as_a_dead_sandbox() {
        let supervisor = Liveness::SupervisorExited { exit_code: Some(1) };
        let sandbox = Liveness::Exited { exit_code: Some(1) };
        assert_eq!(supervisor.state(), "supervisor_exited");
        assert_eq!(sandbox.state(), "exited");
        assert_ne!(supervisor.state(), sandbox.state());
        assert_eq!(supervisor.exit_code(), Some(1));
        // Both are unhealthy: a stack behind a permanent 502 is not starting.
        for liveness in [&supervisor, &sandbox] {
            assert_eq!(
                binding_health(HostedReadiness::NotReady, false, liveness),
                BindingHealth::Unhealthy
            );
        }
    }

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
        let unchecked = Liveness::NotChecked;
        assert_eq!(
            binding_health(HostedReadiness::NotReady, false, &unchecked),
            BindingHealth::Starting
        );
        assert_eq!(
            binding_health(HostedReadiness::NotReady, true, &unchecked),
            BindingHealth::Unhealthy
        );
        assert_eq!(
            binding_health(HostedReadiness::Ready, false, &unchecked),
            BindingHealth::Healthy
        );
        assert_eq!(
            binding_health(HostedReadiness::Unknown, true, &unchecked),
            BindingHealth::Unknown
        );
        assert_eq!(
            binding_health(HostedReadiness::NotChecked, true, &unchecked),
            BindingHealth::Unknown
        );
    }

    /// A corpse is never "still booting", however its gateway answered and
    /// whether or not it ever served. Reporting `starting` for an exited
    /// sandbox is the read-surface twin of the audit's launch-time P0.
    #[test]
    fn an_exited_sandbox_is_unhealthy_whatever_the_http_class_said() {
        let exited = Liveness::Exited { exit_code: Some(1) };
        for readiness in [
            HostedReadiness::NotReady,
            HostedReadiness::Unknown,
            HostedReadiness::NotChecked,
            HostedReadiness::Ready,
        ] {
            assert_eq!(
                binding_health(readiness, false, &exited),
                BindingHealth::Unhealthy,
                "{readiness:?} on an exited sandbox must be unhealthy"
            );
        }
    }

    /// Neither "nobody looked" nor "the look failed" may read as liveness.
    #[test]
    fn only_an_observation_can_claim_the_sandbox_is_running() {
        assert_eq!(Liveness::NotChecked.state(), "not_checked");
        assert_eq!(Liveness::Running.state(), "running");
        assert_eq!(Liveness::Exited { exit_code: Some(7) }.state(), "exited");
        assert_eq!(
            Liveness::Unknown {
                reason: "sidecar".to_owned()
            }
            .state(),
            "unknown"
        );
        assert_eq!(Liveness::Exited { exit_code: Some(7) }.exit_code(), Some(7));
        assert_eq!(Liveness::Running.exit_code(), None);
        for liveness in [
            Liveness::NotChecked,
            Liveness::Unknown {
                reason: "sidecar".to_owned(),
            },
            Liveness::Exited { exit_code: None },
        ] {
            let clause = liveness.clause();
            assert!(
                !clause.contains("still running"),
                "{liveness:?} must not claim liveness: {clause}"
            );
        }
        assert!(Liveness::Running.clause().contains("still running"));
        assert!(
            Liveness::Exited { exit_code: None }
                .clause()
                .contains("no exit code")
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
    fn a_second_leg_inherits_the_remainder_but_keeps_the_total() {
        let budget = ReadyBudget::default().remaining_after(Duration::from_mins(10));
        assert_eq!(budget.budget.as_secs(), 2_100, "the leg gets what is left");
        assert_eq!(
            budget.total.as_secs(),
            2_700,
            "the gate's own budget is what a timeout must report"
        );

        let spent = ReadyBudget::default().remaining_after(Duration::from_secs(9_999));
        assert_eq!(
            spent.budget,
            Duration::ZERO,
            "an exhausted gate must not hand a second leg a fresh budget"
        );
        assert_eq!(spent.total.as_secs(), 2_700);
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
