//! Host-side readiness gate against a real local HTTP server.
//!
//! The audit's P0 was a hosted launch that exited 0 for a sandbox whose
//! entrypoint had already died: 11 host probes over 6 minutes returned `000`
//! and nothing in the product noticed. These tests stand a local server in for
//! the Modal gateway and pin the three behaviours that make that impossible:
//! `000` and `502` are not ready, only `200` is ready, and a budget that
//! expires is a named failure rather than success.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_modal::{
    Liveness, LivenessProbe, ReadinessProbe, ReadyBudget, ReadyLeg, wait_until_ready,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// How the stand-in gateway answers one connection.
#[derive(Clone, Copy)]
enum Answer {
    /// Accept and hang up without a response: `curl` reports `000`.
    Hangup,
    /// Answer with a status line, no body.
    Status(u16),
}

/// A local HTTP server that answers a scripted sequence, then repeats its
/// final answer forever. Returns its origin and the path of every request.
struct Gateway {
    origin: String,
    requests: Arc<AtomicUsize>,
    paths: Arc<tokio::sync::Mutex<Vec<String>>>,
    _task: tokio::task::JoinHandle<()>,
}

impl Gateway {
    async fn script(answers: Vec<Answer>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the stand-in gateway");
        let port = listener.local_addr().expect("gateway address").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let served = Arc::clone(&requests);
        let seen = Arc::clone(&paths);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let index = served.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0_u8; 1024];
                let read = stream.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                if let Some(path) = request.split_whitespace().nth(1) {
                    seen.lock().await.push(path.to_owned());
                }
                let answer = answers
                    .get(index)
                    .copied()
                    .unwrap_or_else(|| answers.last().copied().unwrap_or(Answer::Hangup));
                match answer {
                    Answer::Hangup => drop(stream),
                    Answer::Status(code) => {
                        // `Connection: close` keeps reqwest from pooling a
                        // socket across attempts, so attempt N+1 really does
                        // reach the server again.
                        let response = format!(
                            "HTTP/1.1 {code} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.flush().await;
                    }
                }
            }
        });
        Self {
            origin: format!("http://127.0.0.1:{port}"),
            requests,
            paths,
            _task: task,
        }
    }
}

fn fast_budget(budget_millis: u64) -> ReadyBudget {
    let budget = Duration::from_millis(budget_millis);
    ReadyBudget {
        budget,
        total: budget,
        interval: Duration::from_millis(10),
        request_timeout: Duration::from_secs(5),
        liveness_interval: Duration::from_millis(10),
        liveness_timeout: Duration::from_mins(1),
    }
}

/// A scripted control plane: answers a sequence of liveness verdicts, then
/// repeats its last answer, and counts how many times it was asked.
struct ScriptedLiveness {
    answers: Vec<Liveness>,
    asked: AtomicUsize,
}

impl ScriptedLiveness {
    fn new(answers: Vec<Liveness>) -> Self {
        Self {
            answers,
            asked: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl LivenessProbe for ScriptedLiveness {
    async fn observe(&self, _deadline: Duration) -> Liveness {
        let index = self.asked.fetch_add(1, Ordering::SeqCst);
        self.answers
            .get(index)
            .or_else(|| self.answers.last())
            .cloned()
            .unwrap_or(Liveness::NotChecked)
    }
}

/// The same scripted control plane, but one that knows which sandbox it is
/// polling — the shape [`repobox_runtime_modal::RecordedSandboxLiveness`] has
/// in production, where the id comes off the launch record.
struct NamedLiveness {
    inner: ScriptedLiveness,
    sandbox_id: String,
}

#[async_trait]
impl LivenessProbe for NamedLiveness {
    async fn observe(&self, deadline: Duration) -> Liveness {
        self.inner.observe(deadline).await
    }

    fn sandbox_id(&self) -> Option<&str> {
        Some(&self.sandbox_id)
    }
}

/// A control plane that accepts the poll and never answers, ignoring the
/// deadline it was handed.
///
/// Ignoring it is the point: the gate's budget promise must not rest on an
/// implementation honouring what it was told, and the sidecar's real ceiling
/// (300s) is a deadline no readiness budget can absorb.
struct HangingLiveness {
    asked: AtomicUsize,
    /// What the caller asked this poll to finish inside, recorded so a test can
    /// prove the gate hands down a bound rather than a control-plane timeout.
    deadline: tokio::sync::Mutex<Option<Duration>>,
}

impl HangingLiveness {
    fn new() -> Self {
        Self {
            asked: AtomicUsize::new(0),
            deadline: tokio::sync::Mutex::new(None),
        }
    }
}

#[async_trait]
impl LivenessProbe for HangingLiveness {
    async fn observe(&self, deadline: Duration) -> Liveness {
        self.asked.fetch_add(1, Ordering::SeqCst);
        *self.deadline.lock().await = Some(deadline);
        std::future::pending::<Liveness>().await
    }
}

fn probe() -> ReadinessProbe {
    ReadinessProbe::new(Duration::from_secs(5)).expect("build the readiness probe")
}

#[tokio::test]
async fn a_gateway_that_answers_000_then_502_then_200_is_ready_only_on_the_200() {
    let gateway = Gateway::script(vec![
        Answer::Hangup,
        Answer::Status(502),
        Answer::Status(200),
    ])
    .await;
    let mut observed = Vec::new();
    let attempts = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(10_000),
        None,
        |attempt, class: &str| {
            observed.push((attempt, class.to_owned()));
            Ok(())
        },
    )
    .await
    .expect("the third attempt answers 200");

    assert_eq!(attempts, 3, "readiness must not be declared before the 200");
    assert_eq!(
        observed,
        vec![(1, "000".to_owned()), (2, "502".to_owned())],
        "both 000 and 502 must be reported as not-ready attempts"
    );
    assert_eq!(gateway.requests.load(Ordering::SeqCst), 3);
    let paths = gateway.paths.lock().await.clone();
    assert!(
        paths.iter().all(|path| path == "/api-health"),
        "the gateway leg probes /api-health only, got {paths:?}"
    );
}

#[tokio::test]
async fn a_gateway_stuck_at_502_exhausts_the_budget_with_hosted_not_ready_timeout() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let mut observed = Vec::new();
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(150),
        None,
        |_, class: &str| {
            observed.push(class.to_owned());
            Ok(())
        },
    )
    .await
    .expect_err("a stack that never serves must not report success");

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert_eq!(error.kind, StackErrorCode::HostedNotReadyTimeout.kind());
    assert_eq!(error.kind.exit_code(), 1);
    assert!(
        error.message.contains("502"),
        "the timeout must report the last observed class: {}",
        error.message
    );
    assert!(
        error
            .suggestion
            .as_deref()
            .is_some_and(|hint| hint.contains("repobox stack down")),
        "the sandbox is still up, so the suggestion must name teardown"
    );
    assert!(
        !observed.is_empty(),
        "every not-ready attempt must be observable as hosted_not_ready"
    );
    assert!(observed.iter().all(|class| class == "502"));
}

#[tokio::test]
async fn a_dead_gateway_reports_000_and_never_ready() {
    // Bind then immediately drop the listener: the port is closed, so every
    // connection is refused. That is the audit's live observation - 11 probes,
    // all 000 - reproduced deterministically.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let mut observed = Vec::new();
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &format!("http://127.0.0.1:{port}"),
        fast_budget(120),
        None,
        |_, class: &str| {
            observed.push(class.to_owned());
            Ok(())
        },
    )
    .await
    .expect_err("a refused gateway is never ready");

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert!(observed.iter().all(|class| class == "000"), "{observed:?}");
}

/// A second leg inherits whatever is left of the gate, so reporting *its*
/// remainder as the budget describes a 45-minute wait as a few milliseconds.
#[tokio::test]
async fn a_second_leg_reports_the_whole_gate_budget_not_its_remainder() {
    let minio = Gateway::script(vec![Answer::Status(502)]).await;
    let budget = ReadyBudget {
        total: Duration::from_mins(45),
        ..fast_budget(120)
    };
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Minio,
        &minio.origin,
        budget,
        None,
        |_, _| Ok(()),
    )
    .await
    .expect_err("a leg that never serves must not report success");

    assert!(
        error.message.contains("of the 2700s readiness budget"),
        "the whole gate's budget must be reported: {}",
        error.message
    );
    assert!(
        !error.message.contains("over 0s"),
        "the elapsed wait must count the legs that ran before this one: {}",
        error.message
    );
}

#[tokio::test]
async fn the_minio_leg_gates_on_the_certified_browser_health_path() {
    let minio = Gateway::script(vec![Answer::Status(200)]).await;
    let attempts = wait_until_ready(
        &probe(),
        ReadyLeg::Minio,
        &minio.origin,
        fast_budget(10_000),
        None,
        |_, _| Ok(()),
    )
    .await
    .expect("minio answers 200");

    assert_eq!(attempts, 1);
    assert_eq!(
        minio.paths.lock().await.clone(),
        vec!["/minio/health/ready".to_owned()],
        "the browser leg is the certified presign health path"
    );
}

/// The Wave-1 gate's own defect: the audit's sandbox died 80 seconds in and the
/// gate kept probing its gateway for four more minutes, then timed out claiming
/// "the sandbox is still running". A control-plane poll that reports the task
/// finished must end the gate at once with its own code.
#[tokio::test]
async fn an_exited_sandbox_fails_the_gate_before_a_second_poll_interval() {
    let gateway = Gateway::script(vec![Answer::Hangup]).await;
    let liveness = ScriptedLiveness::new(vec![Liveness::Exited { exit_code: Some(1) }]);
    // A budget generous enough that only the liveness check can end this.
    let budget = ReadyBudget {
        interval: Duration::from_millis(50),
        ..fast_budget(60_000)
    };
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        budget,
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a corpse must not be waited on");

    assert_eq!(error.code, StackErrorCode::HostedSandboxExited.code());
    assert_eq!(
        error.kind.exit_code(),
        1,
        "a dead sandbox is a runtime failure"
    );
    assert!(
        error.message.contains("exit code 1"),
        "the exit code must be reported: {}",
        error.message
    );
    // Counted, not timed. "Before a second poll interval" is a statement about
    // how many rounds the gate took, and asserting it with a wall clock made it
    // a statement about how busy the machine was instead — which is what
    // tripped it under load (platform#260). One HTTP probe and one
    // control-plane poll *is* the claim, and no scheduler delay can fake it.
    assert_eq!(
        gateway.requests.load(Ordering::SeqCst),
        1,
        "the gate must stop probing a sandbox it knows has exited"
    );
    assert_eq!(
        liveness.asked.load(Ordering::SeqCst),
        1,
        "one poll answered `exited`, so the gate must not have begun a second round"
    );
    let suggestion = error.suggestion.as_deref().unwrap_or_default();
    assert!(
        suggestion.contains("repobox stack logs"),
        "the fix for a dead sandbox is to read its supervisor log: {suggestion}"
    );
    assert!(
        suggestion.contains("repobox stack down"),
        "the record is still on disk, so teardown must be named: {suggestion}"
    );
}

/// A poll that could not be made is not a death. Failing a launch because the
/// control plane hiccuped would be a worse lie than the one being fixed.
///
/// The budget clears the floor under which a poll is not spent at all: a gate
/// with no time to hand a probe does not ask one.
#[tokio::test]
async fn an_unreadable_liveness_poll_never_ends_the_gate_and_never_claims_liveness() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let liveness = ScriptedLiveness::new(vec![Liveness::Unknown {
        reason: "the Modal sidecar failed `poll`".to_owned(),
    }]);
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(600),
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a gateway stuck at 502 still times out");

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert!(
        error.message.contains("could not be read"),
        "an unreadable poll must be reported as such: {}",
        error.message
    );
    assert!(
        !error.message.contains("still running"),
        "the timeout must not assert liveness it never observed: {}",
        error.message
    );
    assert!(liveness.asked.load(Ordering::SeqCst) >= 1);
}

/// With no probe supplied at all the message says so rather than inventing a
/// verdict — the exact overclaim the Wave-1 wording made.
#[tokio::test]
async fn a_timeout_without_a_liveness_probe_says_liveness_was_not_checked() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(120),
        None,
        |_, _| Ok(()),
    )
    .await
    .expect_err("a gateway stuck at 502 times out");

    assert!(
        error.message.contains("liveness was not checked"),
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("still running"),
        "{}",
        error.message
    );
}

/// A live sandbox that simply has not finished booting must still be waited on,
/// and the timeout may then say so, because that claim was actually observed.
#[tokio::test]
async fn a_running_sandbox_is_waited_on_and_the_timeout_may_say_it_was_running() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let liveness = ScriptedLiveness::new(vec![Liveness::Running]);
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(600),
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a gateway stuck at 502 still times out");

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert!(
        error
            .message
            .contains("still running at the last liveness check"),
        "{}",
        error.message
    );
    assert!(gateway.requests.load(Ordering::SeqCst) > 1);
}

/// Liveness is a control-plane round trip, far dearer than an HTTP probe, so it
/// is rate-limited — but the first not-ready attempt always checks, whenever the
/// leg has the budget to spend on one.
#[tokio::test]
async fn liveness_is_polled_on_the_first_attempt_and_then_rate_limited() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let liveness = ScriptedLiveness::new(vec![Liveness::Running]);
    let budget = ReadyBudget {
        interval: Duration::from_millis(5),
        liveness_interval: Duration::from_mins(10),
        ..fast_budget(600)
    };
    let _ = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        budget,
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await;

    assert!(
        gateway.requests.load(Ordering::SeqCst) > 2,
        "the HTTP probe must keep running"
    );
    assert_eq!(
        liveness.asked.load(Ordering::SeqCst),
        1,
        "the first attempt polls; a 10-minute cadence forbids a second inside 600ms"
    );
}

/// A liveness poll may not outlive the gate that started it.
///
/// The gate used to await a poll under the sidecar's own control-plane deadline
/// (300s), so a poll begun near the readiness deadline could hold `stack up`
/// for five minutes after the budget it promised had run out. Here the ceiling
/// is set to that same five minutes on purpose: the only thing that can end
/// this gate on time is the *remaining budget* bounding the poll.
#[tokio::test]
async fn a_liveness_poll_begun_near_the_deadline_cannot_outlive_the_readiness_budget() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let liveness = HangingLiveness::new();
    let budget = ReadyBudget {
        // Clear of the floor, so the poll really is started and really is
        // bounded — by the budget, since the ceiling here cannot bind.
        liveness_timeout: Duration::from_mins(5),
        ..fast_budget(600)
    };
    let started = std::time::Instant::now();
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        budget,
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a gateway stuck at 502 times out");
    let waited = started.elapsed();

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert!(
        waited < Duration::from_millis(1_100),
        "the gate must return inside its 600ms budget, took {waited:?}"
    );
    assert_eq!(
        liveness.asked.load(Ordering::SeqCst),
        1,
        "the poll must actually have been started"
    );
    let handed = liveness
        .deadline
        .lock()
        .await
        .expect("the poll must be handed a deadline");
    assert!(
        handed <= Duration::from_millis(600),
        "the poll must be handed the budget's remainder, not a control-plane timeout: {handed:?}"
    );
    assert!(
        error.message.contains("could not be read"),
        "a poll the gate had to cut short is unknown, not a verdict: {}",
        error.message
    );
    assert!(
        !error.message.contains("still running"),
        "an unanswered poll must never read as liveness: {}",
        error.message
    );
}

/// With too little left to hand a probe, the gate does not start one. It
/// reports the honest non-observation instead: an `unknown` squeezed out of a
/// poll that was given no time to answer would blame the control plane for the
/// gate's own clock.
#[tokio::test]
async fn a_leg_with_no_budget_for_a_poll_says_liveness_was_not_checked() {
    let gateway = Gateway::script(vec![Answer::Status(502)]).await;
    let liveness = HangingLiveness::new();
    let budget = ReadyBudget {
        liveness_timeout: Duration::from_mins(5),
        ..fast_budget(150)
    };
    let started = std::time::Instant::now();
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        budget,
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a gateway stuck at 502 times out");
    let waited = started.elapsed();

    assert_eq!(error.code, StackErrorCode::HostedNotReadyTimeout.code());
    assert!(
        waited < Duration::from_millis(650),
        "a 150ms leg must not wait on a poll it cannot afford, took {waited:?}"
    );
    assert_eq!(
        liveness.asked.load(Ordering::SeqCst),
        0,
        "a poll with no budget behind it must not be started"
    );
    assert!(
        error.message.contains("liveness was not checked"),
        "the unmade observation must be reported as unmade: {}",
        error.message
    );
}

#[tokio::test]
async fn a_trailing_slash_on_the_tunnel_does_not_double_the_health_path() {
    let gateway = Gateway::script(vec![Answer::Status(200)]).await;
    wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &format!("{}/", gateway.origin),
        fast_budget(10_000),
        None,
        |_, _| Ok(()),
    )
    .await
    .expect("ready");

    assert_eq!(
        gateway.paths.lock().await.clone(),
        vec!["/api-health".to_owned()]
    );
}

/// platform#250: the sandbox id is the only handle an operator has left once
/// the gate fails, and reading it out of a separate `hosted_runtime` event is
/// not the same as the error naming it.
#[tokio::test]
async fn the_exited_error_names_the_sandbox_when_the_probe_knows_it() {
    let gateway = Gateway::script(vec![Answer::Hangup]).await;
    let liveness = NamedLiveness {
        inner: ScriptedLiveness::new(vec![Liveness::Exited { exit_code: Some(1) }]),
        sandbox_id: "sb-NbH1UABhsHMUQlEN6AWTI8".to_owned(),
    };
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(60_000),
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a corpse must not be waited on");

    assert!(
        error
            .message
            .contains("sandbox `sb-NbH1UABhsHMUQlEN6AWTI8`"),
        "the error must name the sandbox: {}",
        error.message
    );
}

/// A probe that cannot name its sandbox still produces a readable sentence,
/// rather than an empty pair of backticks where a name should be.
#[tokio::test]
async fn an_unnamed_probe_still_reports_a_readable_exit() {
    let gateway = Gateway::script(vec![Answer::Hangup]).await;
    let liveness = ScriptedLiveness::new(vec![Liveness::Exited { exit_code: Some(1) }]);
    let error = wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &gateway.origin,
        fast_budget(60_000),
        Some(&liveness),
        |_, _| Ok(()),
    )
    .await
    .expect_err("a corpse must not be waited on");

    assert!(
        error.message.starts_with("the hosted Modal sandbox exited"),
        "no empty name may be spliced in: {}",
        error.message
    );
    assert!(!error.message.contains("``"), "{}", error.message);
}
