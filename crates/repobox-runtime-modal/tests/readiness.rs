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

use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_modal::{ReadinessProbe, ReadyBudget, ReadyLeg, wait_until_ready};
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
        |attempt, class| {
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
        |_, class| {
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
        |_, class| {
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
        total: Duration::from_secs(2_700),
        ..fast_budget(120)
    };
    let error = wait_until_ready(&probe(), ReadyLeg::Minio, &minio.origin, budget, |_, _| {
        Ok(())
    })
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

#[tokio::test]
async fn a_trailing_slash_on_the_tunnel_does_not_double_the_health_path() {
    let gateway = Gateway::script(vec![Answer::Status(200)]).await;
    wait_until_ready(
        &probe(),
        ReadyLeg::Gateway,
        &format!("{}/", gateway.origin),
        fast_budget(10_000),
        |_, _| Ok(()),
    )
    .await
    .expect("ready");

    assert_eq!(
        gateway.paths.lock().await.clone(),
        vec!["/api-health".to_owned()]
    );
}
