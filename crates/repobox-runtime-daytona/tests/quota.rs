#![cfg(unix)]

//! The quota arithmetic, and the `null`-cap rule that would have caught the
//! live 400.

use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_daytona::{CapSource, SandboxShape};

/// A usage overview with every field present unless overridden.
fn region(overrides: serde_json::Value) -> serde_json::Value {
    let mut row = serde_json::json!({
        "region_id": "us",
        "sandbox_class": "container",
        "total_cpu_quota": 250.0,
        "current_cpu_usage": 0.0,
        "total_memory_quota": 500.0,
        "current_memory_usage": 0.0,
        "total_disk_quota": 2000.0,
        "current_disk_usage": 0.0,
        "max_cpu_per_sandbox": 4.0,
        "max_memory_per_sandbox": 8.0,
        "max_disk_per_sandbox": 10.0,
    });
    for (name, value) in overrides.as_object().expect("an object of overrides") {
        row[name.as_str()] = value.clone();
    }
    serde_json::json!({ "regions": [row] })
}

fn judge(
    overrides: serde_json::Value,
    shape: SandboxShape,
) -> repobox_core::Result<Option<repobox_runtime_daytona::QuotaVerdict>> {
    repobox_runtime_daytona::judge_quota(&region(overrides), shape)
}

/// The measured headroom: 250 vCPU / 500 GiB / 2000 GiB free is 62 concurrent
/// sandboxes at 4 / 8 / 10 — not a sandbox count, which Daytona does not quota
/// at all, and nowhere near the 5–10 this design targets, so the aggregate is
/// not the constraint. CPU and memory tie at 62 on this account and disk is
/// far behind at 200; the first of the tied minima is the one reported, which
/// is why the *number* is the answer and the dimension is only its label.
#[test]
fn the_measured_account_reports_sixty_two_concurrent_and_names_the_binding_dimension() {
    let verdict = judge(serde_json::json!({}), SandboxShape::default())
        .expect("a readable quota does not refuse")
        .expect("a readable quota answers");
    assert_eq!(verdict.headroom, 62);
    assert_eq!(
        verdict.binding_dimension, "cpu",
        "cpu and memory both allow 62; the first of the tied minima labels it"
    );
    assert_eq!(verdict.cap_source, CapSource::Reported);
    assert!(verdict.per_sandbox_ok);
    assert_eq!(verdict.to_json()["region_id"], "us");
    assert_eq!(verdict.to_json()["cap_source"], "reported");
}

/// Which dimension binds is read off the numbers, never assumed.
#[test]
fn each_dimension_can_be_the_one_that_binds() {
    for (overrides, dimension, headroom) in [
        (
            serde_json::json!({"current_cpu_usage": 246.0}),
            "cpu",
            1_u32,
        ),
        (
            serde_json::json!({"current_memory_usage": 492.0}),
            "memory",
            1,
        ),
        (serde_json::json!({"current_disk_usage": 1990.0}), "disk", 1),
    ] {
        let verdict = judge(overrides, SandboxShape::default())
            .expect("readable")
            .expect("answers");
        assert_eq!(verdict.binding_dimension, dimension);
        assert_eq!(verdict.headroom, headroom);
    }
}

/// **The one that would have caught the live 400.** The API reported
/// `max_disk_per_sandbox: null` for `sandbox_class=container` and a 20 GiB
/// build was still refused. A `null` cap means "not reported", never
/// "unlimited", and the refusal has to say which.
#[test]
fn a_null_disk_cap_refuses_an_oversized_request_against_the_documented_ceiling() {
    let error = judge(
        serde_json::json!({"max_disk_per_sandbox": null}),
        SandboxShape {
            disk_gib: 11.0,
            ..SandboxShape::default()
        },
    )
    .expect_err("11 GiB exceeds the documented 10 GiB ceiling");
    assert_eq!(error.code, StackErrorCode::HostedQuotaExhausted.code());
    assert!(
        error.message.contains("disk")
            && error.message.contains("11")
            && error.message.contains("10"),
        "the refusal must name the dimension and both numbers: {}",
        error.message
    );
    assert!(
        error.message.contains("NOT reported"),
        "the refusal must say the cap was assumed rather than reported: {}",
        error.message
    );

    // And a request that fits the documented ceiling still passes, reporting
    // that the cap it was judged against was assumed.
    let verdict = judge(
        serde_json::json!({"max_disk_per_sandbox": null}),
        SandboxShape::default(),
    )
    .expect("10 GiB fits the documented ceiling")
    .expect("answers");
    assert_eq!(verdict.cap_source, CapSource::Documented);
    assert_eq!(verdict.to_json()["cap_source"], "documented");
}

/// A reported cap is compared against, and the refusal says it was reported —
/// which is the difference between "ask support to raise it" and "this number
/// is a guess".
#[test]
fn a_reported_cap_is_refused_as_reported() {
    let error = judge(
        serde_json::json!({"max_cpu_per_sandbox": 2.0}),
        SandboxShape::default(),
    )
    .expect_err("4 vCPU exceeds a reported 2");
    assert_eq!(error.code, StackErrorCode::HostedQuotaExhausted.code());
    assert!(error.message.contains("cpu") && error.message.contains("reported"));
}

/// Zero headroom refuses and names the dimension that ran out.
#[test]
fn zero_headroom_refuses_and_names_the_dimension() {
    let error = judge(
        serde_json::json!({"current_memory_usage": 500.0}),
        SandboxShape::default(),
    )
    .expect_err("no memory left");
    assert_eq!(error.code, StackErrorCode::HostedQuotaExhausted.code());
    assert!(
        error.message.contains("memory") && error.message.contains("no `memory` headroom"),
        "{}",
        error.message
    );
}

/// An unresolvable organization id reports nothing and **does not refuse**: an
/// unreadable quota is a failure to look, and the rule that governs absence
/// governs it too.
#[test]
fn an_unreadable_quota_reports_null_and_never_refuses() {
    for response in [
        serde_json::json!({"regions": [], "org_id": null, "org_id_source": "unresolved"}),
        serde_json::json!({}),
    ] {
        assert!(
            repobox_runtime_daytona::judge_quota(&response, SandboxShape::default())
                .expect("a failure to look never refuses")
                .is_none()
        );
    }

    // A region whose aggregate totals are all unreported is the same case: a
    // dimension nobody reported is not a dimension with infinite room, and
    // there is no documented aggregate to fall back on.
    assert!(
        judge(
            serde_json::json!({
                "total_cpu_quota": null,
                "total_memory_quota": null,
                "total_disk_quota": null,
            }),
            SandboxShape::default()
        )
        .expect("no refusal")
        .is_none()
    );
}
