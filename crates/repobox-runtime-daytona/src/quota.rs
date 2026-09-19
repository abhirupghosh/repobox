//! The quota preflight, and the rule the live 400 taught us.
//!
//! Daytona quotas are aggregate CPU / memory / disk per region plus per-sandbox
//! maxima — not a count of sandboxes. Aggregate headroom turned out not to be
//! the constraint: 250 vCPU, 500 GiB memory and 2000 GiB disk free is 62
//! concurrent sandboxes at this shape. The constraint is the per-sandbox disk
//! cap, and the API lies about it by omission.
//!
//! **A `null` maximum means "not reported", never "unlimited".**
//! `get_organization_usage_overview` returned `max_disk_per_sandbox: null` for
//! `sandbox_class=container`, and a 20 GiB build was nevertheless refused
//! `400 "Disk request 20GB exceeds maximum allowed per sandbox (10GB)"`. A
//! preflight that read `null` as "no limit" would pass a request the control
//! plane then refuses at create time — which is the opaque failure the
//! preflight exists to prevent.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

/// The sandbox shape this runtime asks for.
///
/// It is the documented ceiling on every standard tier, which is why the
/// request and the cap are the same numbers: asking for more is refused by
/// Daytona, raisable only through support or BYOC.
pub const SANDBOX_CPU: f64 = 4.0;
pub const SANDBOX_MEMORY_GIB: f64 = 8.0;
pub const SANDBOX_DISK_GIB: f64 = 10.0;

/// The per-sandbox ceilings to compare against when the API reports `null`.
///
/// Documented rather than observed, and labelled as such in every refusal:
/// telling an operator a cap was *assumed* is the difference between "ask
/// support to raise it" and "this number is wrong".
const DOCUMENTED_CAPS: [(&str, f64); 3] = [
    ("cpu", SANDBOX_CPU),
    ("memory", SANDBOX_MEMORY_GIB),
    ("disk", SANDBOX_DISK_GIB),
];

/// Where a per-sandbox cap came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapSource {
    /// The usage overview carried the number.
    Reported,
    /// The overview reported `null` and the documented ceiling was used.
    Documented,
}

impl CapSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::Documented => "documented",
        }
    }
}

/// One region's answer to "can this account start another sandbox of this
/// shape?".
#[derive(Clone, Debug)]
pub struct QuotaVerdict {
    pub region_id: String,
    /// How many more sandboxes of this shape the aggregate quota allows.
    pub headroom: u32,
    /// The dimension that binds first — the aggregate one when headroom is the
    /// limit, the exceeded per-sandbox one when a maximum is.
    pub binding_dimension: String,
    pub cap_source: CapSource,
    pub per_sandbox_ok: bool,
}

impl QuotaVerdict {
    /// The additive `quota` object a plan carries.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "region_id": self.region_id,
            "headroom": self.headroom,
            "binding_dimension": self.binding_dimension,
            "cap_source": self.cap_source.as_str(),
            "per_sandbox_ok": self.per_sandbox_ok,
            "cpu": SANDBOX_CPU,
            "memory_gib": SANDBOX_MEMORY_GIB,
            "disk_gib": SANDBOX_DISK_GIB,
        })
    }
}

/// The request whose shape is being checked.
#[derive(Clone, Copy, Debug)]
pub struct SandboxShape {
    pub cpu: f64,
    pub memory_gib: f64,
    pub disk_gib: f64,
}

impl Default for SandboxShape {
    fn default() -> Self {
        Self {
            cpu: SANDBOX_CPU,
            memory_gib: SANDBOX_MEMORY_GIB,
            disk_gib: SANDBOX_DISK_GIB,
        }
    }
}

impl SandboxShape {
    fn requested(&self, dimension: &str) -> f64 {
        match dimension {
            "cpu" => self.cpu,
            "memory" => self.memory_gib,
            _ => self.disk_gib,
        }
    }
}

/// Judge one region of a `quota` response.
///
/// `Ok(None)` when the organization id could not be resolved and no overview
/// was read: an unreadable quota is a **failure to look**, and the same rule
/// that governs absence governs it — a failure to look never refuses and never
/// classifies. `Err` only for a quota that was read and leaves no room.
pub fn judge(response: &serde_json::Value, shape: SandboxShape) -> Result<Option<QuotaVerdict>> {
    let Some(region) = response
        .get("regions")
        .and_then(serde_json::Value::as_array)
        .and_then(|regions| regions.first())
    else {
        return Ok(None);
    };
    let region_id = region
        .get("region_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();

    // The per-sandbox maxima bind before the aggregate does, so they are
    // checked first — and a `null` one is checked against the documented
    // ceiling rather than skipped.
    for (dimension, documented) in DOCUMENTED_CAPS {
        let reported = region
            .get(format!("max_{dimension}_per_sandbox").as_str())
            .and_then(serde_json::Value::as_f64);
        let (cap, source) = match reported {
            Some(cap) => (cap, CapSource::Reported),
            None => (documented, CapSource::Documented),
        };
        let requested = shape.requested(dimension);
        if requested > cap {
            return Err(StackErrorCode::HostedQuotaExhausted.error(format!(
                "Daytona region `{region_id}` allows at most {cap} {dimension} per sandbox and this launch asks for {requested}; that cap was {} by the usage overview{}",
                match source {
                    CapSource::Reported => "reported",
                    CapSource::Documented => "NOT reported and is the documented ceiling",
                },
                match source {
                    CapSource::Reported => "",
                    CapSource::Documented =>
                        ", so the control plane would refuse the create with a 400 rather than this named refusal",
                }
            )));
        }
    }

    let mut headroom = u32::MAX;
    let mut binding_dimension = "cpu".to_owned();
    for (dimension, _) in DOCUMENTED_CAPS {
        let total = region
            .get(format!("total_{dimension}_quota").as_str())
            .and_then(serde_json::Value::as_f64);
        let used = region
            .get(format!("current_{dimension}_usage").as_str())
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        // An unreported aggregate total is a failure to look at that
        // dimension, not an unbounded one — but unlike a per-sandbox cap there
        // is no documented aggregate to fall back on, so it is skipped rather
        // than guessed at.
        let Some(total) = total else { continue };
        let requested = shape.requested(dimension);
        let fits = if requested > 0.0 {
            ((total - used) / requested).floor().max(0.0)
        } else {
            f64::from(u32::MAX)
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=u32::MAX immediately above"
        )]
        let fits = fits.min(f64::from(u32::MAX)) as u32;
        if fits < headroom {
            headroom = fits;
            dimension.clone_into(&mut binding_dimension);
        }
    }
    if headroom == u32::MAX {
        // Nothing was readable. A quota nobody could read is not a quota that
        // refuses.
        return Ok(None);
    }
    if headroom == 0 {
        return Err(StackErrorCode::HostedQuotaExhausted.error(format!(
            "Daytona region `{region_id}` has no `{binding_dimension}` headroom left for another sandbox at {} vCPU / {} GiB memory / {} GiB disk",
            shape.cpu, shape.memory_gib, shape.disk_gib
        )));
    }
    let cap_source = if DOCUMENTED_CAPS.iter().all(|(dimension, _)| {
        region
            .get(format!("max_{dimension}_per_sandbox").as_str())
            .and_then(serde_json::Value::as_f64)
            .is_some()
    }) {
        CapSource::Reported
    } else {
        CapSource::Documented
    };
    Ok(Some(QuotaVerdict {
        region_id,
        headroom,
        binding_dimension,
        cap_source,
        per_sandbox_ok: true,
    }))
}
