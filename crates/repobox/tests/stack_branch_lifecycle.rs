#![cfg(unix)]

use std::fs;
use std::io::{ErrorKind as IoErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/neura-workspace/repobox.workspace.yml")
}

fn repository() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    // The committed manifest is the real Neura one and declares `frontend`
    // at `../neura-frontend`, a sibling of the workspace. With the workspace
    // at the tempdir root that sibling would be `/tmp/neura-frontend`, a
    // path shared by every test on the machine, so the member is re-pointed
    // inside the tempdir and given a checkout — `stack up` refuses a member
    // whose `path` is not a directory. The `..` form is covered by
    // `tests/workspace_member_paths.rs`.
    let manifest = fs::read_to_string(fixture()).unwrap();
    fs::create_dir_all(temp.path().join("neura-frontend")).unwrap();
    fs::write(
        temp.path().join("repobox.workspace.yml"),
        manifest.replace("path: ../neura-frontend", "path: neura-frontend"),
    )
    .unwrap();
    temp
}

fn command(repository: &Path, marker: &Path) -> Command {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for executable in ["git", "infisical", "xata", "curl", "uv", "psql"] {
        let shim = bin.join(executable);
        if shim.exists() {
            continue;
        }
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' {executable} >> '{}'\nexit 91\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = Command::cargo_bin("repobox").unwrap();
    command
        .current_dir(repository)
        .env("HOME", repository.join("home"))
        .env("XDG_CONFIG_HOME", repository.join("xdg/config"))
        .env("XDG_STATE_HOME", repository.join("xdg/state"))
        .env("XDG_CACHE_HOME", repository.join("xdg/cache"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env_remove("REPOBOX_ENV")
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("XATA_API_KEY")
        .env_remove("REPOBOX_XATA_API_KEY");
    command
}

fn json_lines(output: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

struct XataStub {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<XataStubState>>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct XataRequestRecord {
    method: String,
    path: String,
}

#[derive(Default)]
struct XataStubState {
    target_name: Option<String>,
    completed_requests: Vec<XataRequestRecord>,
    failures: Vec<String>,
}

impl XataStub {
    fn start() -> Self {
        Self::start_with_read_timeout(Duration::from_secs(2))
    }

    fn start_with_read_timeout(read_timeout: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let state = Arc::new(Mutex::new(XataStubState::default()));
        let state_thread = state.clone();
        let thread = thread::spawn(move || {
            let mut workers = Vec::new();
            loop {
                match listener.accept() {
                    Ok((_stream, _)) if stop_thread.load(Ordering::SeqCst) => break,
                    Ok((stream, _)) => {
                        let state = state_thread.clone();
                        workers.push(thread::spawn(move || {
                            if let Err(error) = handle_xata(stream, &state, read_timeout) {
                                state.lock().unwrap().failures.push(error);
                            }
                        }));
                    }
                    Err(error) => {
                        state_thread
                            .lock()
                            .unwrap()
                            .failures
                            .push(format!("Xata stub failed to accept a connection: {error}"));
                        break;
                    }
                }
            }
            for worker in workers {
                if worker.join().is_err() {
                    state_thread
                        .lock()
                        .unwrap()
                        .failures
                        .push("Xata stub worker panicked".to_owned());
                }
            }
        });
        Self {
            address,
            stop,
            state,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn finish(mut self) -> Vec<XataRequestRecord> {
        self.stop_and_join();
        let state = self.state.lock().unwrap();
        assert!(
            state.failures.is_empty(),
            "Xata stub normal-response failure: {}",
            state.failures.join("; ")
        );
        state.completed_requests.clone()
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for XataStub {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

const BRANCHES_PATH: &str =
    "/organizations/4pki1d/projects/prj_oqn12ctbsl58t7ovdg9l5ajomk/branches";
const TARGET_BRANCH_PATH: &str =
    "/organizations/4pki1d/projects/prj_oqn12ctbsl58t7ovdg9l5ajomk/branches/br-target";

struct XataRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

#[derive(Debug)]
enum XataRequestError {
    Eof,
    TimedOut,
    WouldBlock,
    Io(std::io::Error),
    Malformed(&'static str),
}

fn parse_content_length(headers: &str, method: &str) -> Result<usize, XataRequestError> {
    let mut content_length = None;
    for line in headers.lines().skip(1) {
        let (name, value) = line
            .split_once(':')
            .ok_or(XataRequestError::Malformed("header line is invalid"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        {
            return Err(XataRequestError::Malformed("header name is invalid"));
        }
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if content_length.is_some() {
            return Err(XataRequestError::Malformed(
                "Content-Length appears more than once",
            ));
        }
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(XataRequestError::Malformed("Content-Length is invalid"));
        }
        content_length = Some(
            value
                .parse::<usize>()
                .map_err(|_| XataRequestError::Malformed("Content-Length overflows"))?,
        );
    }
    match content_length {
        Some(content_length) => Ok(content_length),
        None if method == "GET" => Ok(0),
        None => Err(XataRequestError::Malformed("Content-Length is missing")),
    }
}

fn read_xata_request(stream: &mut TcpStream) -> Result<XataRequest, XataRequestError> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Err(XataRequestError::Eof),
            Ok(read) => request.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == IoErrorKind::TimedOut => {
                return Err(XataRequestError::TimedOut);
            }
            Err(error) if error.kind() == IoErrorKind::WouldBlock => {
                return Err(XataRequestError::WouldBlock);
            }
            Err(error) => return Err(XataRequestError::Io(error)),
        }

        let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&request[..headers_end])
            .map_err(|_| XataRequestError::Malformed("headers are not UTF-8"))?;
        let request_line = headers.lines().next().unwrap_or_default();
        let mut request_line = request_line.split_whitespace();
        let (Some(method), Some(path), Some(version), None) = (
            request_line.next(),
            request_line.next(),
            request_line.next(),
            request_line.next(),
        ) else {
            return Err(XataRequestError::Malformed("request line is invalid"));
        };
        if version != "HTTP/1.1" {
            return Err(XataRequestError::Malformed("HTTP version is unsupported"));
        }
        let content_length = parse_content_length(headers, method)?;
        let body_start = headers_end + 4;
        let request_end = body_start
            .checked_add(content_length)
            .ok_or(XataRequestError::Malformed("Content-Length overflows"))?;
        if request.len() < request_end {
            continue;
        }
        if request.len() > request_end {
            return Err(XataRequestError::Malformed("request has trailing bytes"));
        }
        return Ok(XataRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            body: request[body_start..].to_vec(),
        });
    }
}

fn write_xata_response(
    stream: &mut impl Write,
    status: &str,
    body: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(body).unwrap();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

fn is_peer_close(error_kind: IoErrorKind) -> bool {
    matches!(
        error_kind,
        IoErrorKind::ConnectionReset | IoErrorKind::ConnectionAborted | IoErrorKind::BrokenPipe
    )
}

fn reject_xata_request(stream: &mut impl Write, status: &str, message: impl Into<String>) {
    let result = write_xata_response(
        stream,
        status,
        &serde_json::json!({"error": message.into()}),
    );
    if let Err(error) = result {
        assert!(
            is_peer_close(error.kind()),
            "Xata stub rejection write failed: {error}"
        );
    }
}

fn read_xata_response_allowing_peer_close(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    match stream.read_to_end(&mut response) {
        Ok(_) => {}
        Err(error) if is_peer_close(error.kind()) => {}
        Err(error) => panic!("Xata stub response read failed: {error}"),
    }
    String::from_utf8(response).unwrap()
}

fn successful_xata_request(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> serde_json::Value {
    let mut stream = TcpStream::connect(address).expect("connect to Xata stub");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set Xata stub response timeout");
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .expect("write complete normal Xata request headers");
    stream
        .write_all(body)
        .expect("write complete normal Xata request body");
    stream
        .shutdown(Shutdown::Write)
        .expect("finish normal Xata request");

    let response = read_xata_response_allowing_peer_close(&mut stream);
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .expect("normal Xata response must include complete headers");
    assert!(
        headers.starts_with("HTTP/1.1 200 OK\r\n"),
        "normal Xata request must receive exactly a successful response: {response}"
    );
    serde_json::from_str(body).expect("normal Xata response must contain JSON")
}

fn count_requests(requests: &[XataRequestRecord], method: &str, path: &str) -> usize {
    requests
        .iter()
        .filter(|request| request.method == method && request.path == path)
        .count()
}

struct FailingWriter(IoErrorKind);

impl Write for FailingWriter {
    fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(self.0))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn branch(name: &str, id: &str, parent: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": name,
        "createdAt": "2026-08-14T00:00:00Z",
        "parentID": parent,
        "region": "us-west-2",
        "status": {"statusType": "STATUS_TYPE_HEALTHY"},
        "configuration": {"image": "postgres:18.4", "instanceType": "xata.small", "replicas": 1},
        "connectionString": "postgresql://xata:fixture@127.0.0.1:5432/xata"
    })
}

fn handle_xata(
    mut stream: TcpStream,
    state: &Arc<Mutex<XataStubState>>,
    read_timeout: Duration,
) -> Result<(), String> {
    stream.set_read_timeout(Some(read_timeout)).unwrap();
    let request = match read_xata_request(&mut stream) {
        Ok(request) => request,
        Err(XataRequestError::Eof) => {
            reject_xata_request(
                &mut stream,
                "400 Bad Request",
                "request ended before completion",
            );
            return Ok(());
        }
        Err(XataRequestError::TimedOut) => {
            reject_xata_request(
                &mut stream,
                "408 Request Timeout",
                "request timed out before completion",
            );
            return Ok(());
        }
        Err(XataRequestError::WouldBlock) => {
            reject_xata_request(
                &mut stream,
                "408 Request Timeout",
                "request would block before completion",
            );
            return Ok(());
        }
        Err(XataRequestError::Io(error)) => {
            reject_xata_request(
                &mut stream,
                "500 Internal Server Error",
                format!("request read failed: {error}"),
            );
            return Ok(());
        }
        Err(XataRequestError::Malformed(message)) => {
            reject_xata_request(&mut stream, "400 Bad Request", message);
            return Ok(());
        }
    };
    let record = XataRequestRecord {
        method: request.method.clone(),
        path: request.path.clone(),
    };
    let response = match (request.method.as_str(), request.path.as_str()) {
        ("POST", BRANCHES_PATH) => {
            let Some(name) = serde_json::from_slice::<serde_json::Value>(&request.body)
                .ok()
                .and_then(|body| body["name"].as_str().map(str::to_owned))
            else {
                reject_xata_request(
                    &mut stream,
                    "400 Bad Request",
                    "branch create body is invalid",
                );
                return Ok(());
            };
            state.lock().unwrap().target_name = Some(name.clone());
            branch(&name, "br-target", Some("br-preprod"))
        }
        ("GET", BRANCHES_PATH) => {
            let mut branches = vec![branch("preprod", "br-preprod", None)];
            if let Some(name) = state.lock().unwrap().target_name.clone() {
                branches.push(branch(&name, "br-target", Some("br-preprod")));
            }
            serde_json::json!({"branches": branches})
        }
        ("GET", TARGET_BRANCH_PATH) => {
            let Some(name) = state.lock().unwrap().target_name.clone() else {
                reject_xata_request(&mut stream, "404 Not Found", "target branch is not created");
                return Ok(());
            };
            branch(&name, "br-target", Some("br-preprod"))
        }
        _ => {
            reject_xata_request(&mut stream, "404 Not Found", "unknown Xata stub route");
            return Ok(());
        }
    };
    write_xata_response(&mut stream, "200 OK", &response)
        .map_err(|error| format!("valid Xata response write failed: {error}"))?;
    stream
        .shutdown(Shutdown::Write)
        .map_err(|error| format!("valid Xata response shutdown failed: {error}"))?;
    state.lock().unwrap().completed_requests.push(record);
    Ok(())
}

fn install_live_shims(repository: &Path, marker: &Path) {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(repository.join(".git")).unwrap();
    let git = bin.join("git");
    fs::write(&git, "#!/bin/sh\nprintf 'rbx-live\\n'\n").unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let infisical = bin.join("infisical");
    // The workspace fixture declares ordered backend descriptors, so `/shared`
    // is fetched before `/api` and must satisfy its own required-key set. Every
    // other path keeps the tooling payload; the two layers never overlap, which
    // is what `allow_overrides: []` demands.
    fs::write(
        &infisical,
        r#"#!/bin/sh
path=''
for argument in "$@"; do
  case "$argument" in --path=*) path=${argument#--path=} ;; esac
done
case "$path" in
  /shared)
    printf 'SESSION_COOKIE_PASSWORD=fixture-session-cookie-password\000WORKOS_API_KEY=fixture-workos-api-key\000WORKOS_CLIENT_ID=fixture-workos-client-id\000'
    ;;
  *)
    printf 'XATA_ORG_API_KEY=fixture-key\000REPOBOX_WORKSPACE_MASTER_KEY=fixture-master-key-with-32-bytes-minimum\000DUMMY=fixture\000'
    ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&infisical, fs::Permissions::from_mode(0o700)).unwrap();
    // P3-6 supervises a Compose group for every reachable local state, so the
    // live path reaches `docker compose`. Shim it: hosted macOS runners have no
    // Docker, and a hermetic suite must not start a real container anywhere.
    let docker = bin.join("docker");
    fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
if [ "$1" = compose ]; then
  case " $* " in
    *" config "*)
      printf '%s\n' '{{"name":"rbx-fixture","services":{{"temporal":{{"image":"temporalio/temporal:latest"}}}}}}'
      exit 0
      ;;
  esac
  previous=""
  for argument in "$@"; do
    if [ "$previous" = -f ] && [ "$argument" = - ]; then
      cat >/dev/null
      break
    fi
    previous="$argument"
  done
fi
exit 0
"#,
            repository.join("docker-argv.log").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();

    let checks = [
        "server_version",
        "extensions",
        "pgvector",
        "pgcrypto",
        "connection_headroom",
        "advisory_lock_session",
        "session_gucs",
        "prepared_statements",
        "role_rls",
        "role_grants",
    ]
    .into_iter()
    .map(|name| format!(r#"{{"name":"{name}","ok":true}}"#))
    .collect::<Vec<_>>()
    .join(",");
    let uv = bin.join("uv");
    fs::write(
        &uv,
        format!(
            "#!/bin/sh\nif [ -n \"${{REPOBOX_STAMP_OPERATION:-}}\" ]; then\n  cat >/dev/null\n  printf 'stamp:%s\\n' \"$REPOBOX_STAMP_OPERATION\" >> '{}'\n  if [ \"$REPOBOX_STAMP_OPERATION\" = runtime_role ]; then\n    if [ -f '{}' ] && [ \"$(sed -n '1p' '{}')\" != \"$REPOBOX_STAMP_PASSWORD\" ]; then\n      exit 92\n    fi\n    umask 077\n    printf '%s\\n' \"$REPOBOX_STAMP_PASSWORD\" > '{}'\n  fi\n  printf '{{\"status\":\"matching\"}}\\n'\nelse\n  case \"$*\" in\n    *db_preflight.py*)\n      printf 'preflight\\n' >> '{}'\n      printf '{{\"ok\":true,\"checks\":[{}]}}\\n'\n      ;;\n    *)\n      printf 'process\\n' >> '{}'\n      trap 'exit 0' TERM INT\n      sleep 30 &\n      wait\n      ;;\n  esac\nfi\n",
            marker.display(),
            repository.join("runtime-password").display(),
            repository.join("runtime-password").display(),
            repository.join("runtime-password").display(),
            marker.display(),
            checks,
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&uv, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(repository.join("scripts")).unwrap();
    fs::write(repository.join("scripts/db_preflight.py"), "# fixture\n").unwrap();
    fs::write(
        repository.join("pyproject.toml"),
        "[project]\nname='fixture'\nversion='0'\n",
    )
    .unwrap();
    fs::write(
        repository.join("uv.lock"),
        "version = 1\n\n[[package]]\nname = \"neura-api\"\nsource = { editable = \".\" }\n",
    )
    .unwrap();
    assert!(
        !repository.join("apps/api/pyproject.toml").is_file(),
        "omitted-key discovery must succeed without apps/api/pyproject.toml"
    );
    fs::write(repository.join("neura.config.deploy.yaml"), "{}\n").unwrap();
}

#[test]
fn stack_branch_refusal_and_dry_run_have_zero_external_activity() {
    let repository = repository();
    let marker = repository.path().join("external-activity");
    let refused = command(repository.path(), &marker)
        .args([
            "stack",
            "up",
            "--environment",
            "rbx-test",
            "--local",
            "api",
            "--branch",
            "postgres",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let errors = json_lines(&refused.stderr);
    assert!(
        errors
            .iter()
            .any(|value| value["error"]["code"] == "workspace_branch_confirmation_required")
    );
    assert!(!marker.exists(), "refusal crossed an external boundary");

    let protected = command(repository.path(), &marker)
        .args([
            "stack",
            "up",
            "--environment",
            "preprod",
            "--local",
            "api",
            "--branch",
            "postgres",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(!protected.status.success());
    assert!(
        json_lines(&protected.stderr)
            .iter()
            .any(|value| value["error"]["code"] == "workspace_branch_xata_invalid")
    );
    assert!(
        !marker.exists(),
        "protected target read credentials or provider state"
    );

    let dry_run = command(repository.path(), &marker)
        .args([
            "stack",
            "up",
            "--environment",
            "rbx-test",
            "--local",
            "api",
            "--branch",
            "postgres",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        dry_run.status.success(),
        "{}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let calls = json_lines(&dry_run.stdout)
        .into_iter()
        .find_map(|value| value.get("data")?.get("provider_calls").cloned())
        .expect("stack plan provider calls");
    assert_eq!(calls.as_array().unwrap().len(), 5);
    assert!(!marker.exists(), "dry-run crossed an external boundary");
}

#[test]
fn xata_stub_rejects_stalled_partial_request_without_branch_json() {
    let xata = XataStub::start_with_read_timeout(Duration::from_millis(25));
    let mut stream = TcpStream::connect(xata.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    stream
        .write_all(
            format!(
                "POST {BRANCHES_PATH} HTTP/1.1\r\nHost: {}\r\nContent-Length: 24\r\n\r\n{{\"name\":\"truncated",
                xata.address
            )
            .as_bytes(),
        )
        .unwrap();

    let response = read_xata_response_allowing_peer_close(&mut stream);

    let expected_status = "HTTP/1.1 408 Request Timeout";
    assert!(
        response.is_empty()
            || response.starts_with(expected_status)
            || expected_status.starts_with(&response),
        "partial request received an unexpected response: {response}"
    );
    assert!(
        !response.starts_with("HTTP/1.1 2"),
        "partial request must never receive a successful response: {response}"
    );
    assert!(
        !response.contains("\"id\":"),
        "partial request must never receive branch JSON: {response}"
    );
}

#[test]
fn xata_stub_rejection_writes_tolerate_only_peer_close_errors() {
    for error_kind in [
        IoErrorKind::ConnectionReset,
        IoErrorKind::ConnectionAborted,
        IoErrorKind::BrokenPipe,
    ] {
        assert!(is_peer_close(error_kind));
        reject_xata_request(
            &mut FailingWriter(error_kind),
            "400 Bad Request",
            "malformed request",
        );
    }

    for error_kind in [
        IoErrorKind::TimedOut,
        IoErrorKind::WouldBlock,
        IoErrorKind::Other,
    ] {
        assert!(
            !is_peer_close(error_kind),
            "unexpected peer-close classification for {error_kind:?}"
        );
    }

    let valid_route_error = write_xata_response(
        &mut FailingWriter(IoErrorKind::BrokenPipe),
        "200 OK",
        &branch("preprod", "br-preprod", None),
    )
    .unwrap_err();
    assert_eq!(valid_route_error.kind(), IoErrorKind::BrokenPipe);
}

#[test]
fn xata_stub_rejects_conflicting_content_lengths_without_branch_success() {
    let duplicate_error = parse_content_length(
        "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2",
        "POST",
    )
    .unwrap_err();
    assert!(matches!(
        duplicate_error,
        XataRequestError::Malformed("Content-Length appears more than once")
    ));

    let xata = XataStub::start();
    let mut stream = TcpStream::connect(xata.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let body = br#"{"name":"rbx-conflicting-length"}"#;
    stream
        .write_all(
            format!(
                "POST {BRANCHES_PATH} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nContent-Length: {}\r\n\r\n",
                xata.address,
                body.len(),
                body.len() + 1
            )
            .as_bytes(),
        )
        .unwrap();
    let body_write = stream.write_all(body);
    if let Err(error) = &body_write {
        assert!(
            is_peer_close(error.kind()),
            "conflicting Content-Length body write failed unexpectedly: {error}"
        );
    }
    if body_write.is_ok()
        && let Err(error) = stream.shutdown(Shutdown::Write)
    {
        assert!(
            is_peer_close(error.kind()) || error.kind() == IoErrorKind::NotConnected,
            "conflicting Content-Length write shutdown failed unexpectedly: {error}"
        );
    }

    let response = read_xata_response_allowing_peer_close(&mut stream);

    let expected_statuses = ["HTTP/1.1 400 Bad Request", "HTTP/1.1 408 Request Timeout"];
    assert!(
        expected_statuses
            .iter()
            .any(|status| response.starts_with(status) || status.starts_with(&response)),
        "conflicting Content-Length request received an unexpected response: {response}"
    );
    assert!(
        !response.starts_with("HTTP/1.1 2"),
        "conflicting Content-Length request must never succeed: {response}"
    );
    assert!(
        !response.contains("\"id\":"),
        "conflicting Content-Length request must never receive branch JSON: {response}"
    );
}

#[test]
fn xata_stub_completes_concurrent_normal_branch_requests() {
    const REQUEST_SETS: usize = 100;

    let xata = XataStub::start();
    let mut clients = Vec::with_capacity(REQUEST_SETS);
    for index in 0..REQUEST_SETS {
        let address = xata.address;
        clients.push(thread::spawn(move || {
            let create = successful_xata_request(
                address,
                "POST",
                BRANCHES_PATH,
                format!(r#"{{"name":"rbx-stress-{index}"}}"#).as_bytes(),
            );
            assert_eq!(create["id"], "br-target");

            let list = successful_xata_request(address, "GET", BRANCHES_PATH, b"");
            assert!(
                list["branches"].as_array().is_some_and(|branches| branches
                    .iter()
                    .any(|branch| branch["id"] == "br-target")),
                "normal list response must include the created branch: {list}"
            );

            let get = successful_xata_request(address, "GET", TARGET_BRANCH_PATH, b"");
            assert_eq!(get["id"], "br-target");
        }));
    }
    for client in clients {
        client.join().expect("normal Xata client panicked");
    }

    let requests = xata.finish();
    assert_eq!(
        count_requests(&requests, "POST", BRANCHES_PATH),
        REQUEST_SETS,
        "every normal branch-create request must complete"
    );
    assert_eq!(
        count_requests(&requests, "GET", BRANCHES_PATH),
        REQUEST_SETS,
        "every normal branch-list request must complete"
    );
    assert_eq!(
        count_requests(&requests, "GET", TARGET_BRANCH_PATH),
        REQUEST_SETS,
        "every normal branch-get request must complete"
    );
}

#[test]
fn stack_branch_up_and_exec_rerun_gates_before_each_handoff() {
    let repository = repository();
    let isolated = tempfile::tempdir().unwrap();
    let isolated_root = isolated.path().canonicalize().unwrap();
    let marker = repository.path().join("lifecycle-order");
    install_live_shims(repository.path(), &marker);
    let shim_smoke = std::process::Command::new(repository.path().join("bin/uv"))
        .env("REPOBOX_STAMP_OPERATION", "verify")
        .output()
        .unwrap();
    assert!(
        shim_smoke.status.success(),
        "{}",
        String::from_utf8_lossy(&shim_smoke.stderr)
    );
    fs::remove_file(&marker).unwrap();
    let xata = XataStub::start();
    let up = command(repository.path(), &repository.path().join("unexpected"))
        .env("REPOBOX_XATA_API_URL", xata.url())
        // This test is about the branch handoff, and its Docker is a shim, so
        // no local state ever answers on its published port. Waive the
        // readiness wait; `state_local_environment.rs` covers it directly.
        .env("REPOBOX_TEST_LOCAL_STATE_READY_SECONDS", "0")
        .env("HOME", isolated_root.join("home"))
        .env("XDG_CONFIG_HOME", isolated_root.join("config"))
        .env("XDG_STATE_HOME", isolated_root.join("state"))
        .env("XDG_CACHE_HOME", isolated_root.join("cache"))
        .args([
            "stack",
            "up",
            "--environment",
            "rbx-live",
            "--local",
            "api",
            "--local",
            "worker",
            "--branch",
            "postgres",
            "--yes",
            "--detach",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}\nevents: {}",
        String::from_utf8_lossy(&up.stderr),
        fs::read_to_string(&marker).unwrap_or_default()
    );
    let compose_argv = fs::read_to_string(repository.path().join("docker-argv.log"))
        .expect("the live path must supervise a Compose group");
    assert!(
        compose_argv
            .lines()
            .any(|line| line.starts_with("compose") && line.contains(" up ")),
        "the reachable local state must be started through Compose: {compose_argv}"
    );

    let exec = command(repository.path(), &repository.path().join("unexpected"))
        .env("REPOBOX_XATA_API_URL", xata.url())
        .env("REPOBOX_BRANCH", "postgres")
        .env("REPOBOX_LOCAL", "api,worker")
        .env("HOME", isolated_root.join("home"))
        .env("XDG_CONFIG_HOME", isolated_root.join("config"))
        .env("XDG_STATE_HOME", isolated_root.join("state"))
        .env("XDG_CACHE_HOME", isolated_root.join("cache"))
        .args([
            "stack",
            "exec",
            "--environment",
            "rbx-live",
            "--yes",
            "--json",
            "--no-input",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert!(
        exec.status.success(),
        "{}",
        String::from_utf8_lossy(&exec.stderr)
    );

    let events = fs::read_to_string(&marker).unwrap();
    let events = events.lines().collect::<Vec<_>>();
    let process = events.iter().position(|event| *event == "process").unwrap();
    assert_eq!(
        events[..process]
            .iter()
            .filter(|event| **event == "preflight")
            .count(),
        3,
        "every member must be authorized before any process starts"
    );
    assert_eq!(
        events.iter().filter(|event| **event == "process").count(),
        2
    );
    assert_eq!(
        events[process - 4..process],
        [
            "stamp:verify",
            "stamp:runtime_role",
            "stamp:verify",
            "preflight"
        ]
    );
    assert!(
        events
            .windows(4)
            .filter(|window| window.last() == Some(&"preflight"))
            .count()
            >= 4
    );

    let down = command(repository.path(), &repository.path().join("unexpected"))
        .env("HOME", isolated_root.join("home"))
        .env("XDG_CONFIG_HOME", isolated_root.join("config"))
        .env("XDG_STATE_HOME", isolated_root.join("state"))
        .env("XDG_CACHE_HOME", isolated_root.join("cache"))
        .args([
            "stack",
            "down",
            "--environment",
            "rbx-live",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );

    let requests = xata.finish();
    for (method, path) in [
        ("POST", BRANCHES_PATH),
        ("GET", BRANCHES_PATH),
        ("GET", TARGET_BRANCH_PATH),
    ] {
        assert!(
            count_requests(&requests, method, path) > 0,
            "normal lifecycle did not complete expected {method} {path} request: {requests:?}"
        );
    }
}

fn stack_exec_fixture() -> (tempfile::TempDir, tempfile::TempDir, PathBuf) {
    let repository = repository();
    let isolated = tempfile::tempdir().unwrap();
    let isolated_root = isolated.path().canonicalize().unwrap();
    let marker = repository.path().join("lifecycle-order");
    install_live_shims(repository.path(), &marker);
    (repository, isolated, isolated_root)
}

fn stack_exec_output(
    repository: &Path,
    isolated_root: &Path,
    argv: &[&str],
) -> std::process::Output {
    stack_exec_std_command(repository, isolated_root, argv)
        .output()
        .unwrap()
}

fn stack_exec_std_command(
    repository: &Path,
    isolated_root: &Path,
    argv: &[&str],
) -> std::process::Command {
    let _ = command(repository, &repository.join("unexpected"));
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin!("repobox"));
    command
        .current_dir(repository)
        .env("HOME", isolated_root.join("home"))
        .env("XDG_CONFIG_HOME", isolated_root.join("config"))
        .env("XDG_STATE_HOME", isolated_root.join("state"))
        .env("XDG_CACHE_HOME", isolated_root.join("cache"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                repository.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env_remove("REPOBOX_ENV")
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("XATA_API_KEY")
        .env_remove("REPOBOX_XATA_API_KEY")
        .args([
            "stack",
            "exec",
            "--environment",
            "rbx-live",
            "--json",
            "--no-input",
            "--",
        ])
        .args(argv);
    command
}

fn json_error_envelopes(stderr: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|value| value.get("error").is_some())
        .collect()
}

fn result_event(stdout: &[u8]) -> Option<serde_json::Value> {
    json_lines(stdout)
        .into_iter()
        .find(|event| event["event"] == "result")
}

#[test]
fn stack_exec_propagates_a_completed_child_exit_code() {
    let (repository, isolated, isolated_root) = stack_exec_fixture();
    let _isolated = isolated;
    let output = stack_exec_output(repository.path(), &isolated_root, &["sh", "-c", "exit 7"]);
    assert_eq!(
        output.status.code(),
        Some(7),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result = result_event(&output.stdout).expect("completed child must emit a result event");
    assert_eq!(result["data"]["exit_code"], 7);
    assert!(
        json_error_envelopes(&output.stderr).is_empty(),
        "completed child must not print an error envelope: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stack_exec_zero_exit_still_emits_result() {
    let (repository, isolated, isolated_root) = stack_exec_fixture();
    let _isolated = isolated;
    let output = stack_exec_output(repository.path(), &isolated_root, &["sh", "-c", "exit 0"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result = result_event(&output.stdout).expect("successful child must emit a result event");
    assert_eq!(result["data"]["exit_code"], 0);
    assert!(
        json_error_envelopes(&output.stderr).is_empty(),
        "successful child must not print an error envelope: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stack_exec_spawn_failure_stays_native_runtime_failed() {
    let (repository, isolated, isolated_root) = stack_exec_fixture();
    let _isolated = isolated;
    let output = stack_exec_output(
        repository.path(),
        &isolated_root,
        &["/no-such-repobox-stack-exec-binary"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        result_event(&output.stdout).is_none(),
        "spawn failure must not emit a result event: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let errors = json_error_envelopes(&output.stderr);
    assert_eq!(
        errors.len(),
        1,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(errors[0]["error"]["code"], "native_runtime_failed");
}

#[test]
fn stack_exec_interrupt_does_not_emit_result() {
    let (repository, isolated, isolated_root) = stack_exec_fixture();
    let _isolated = isolated;
    let ready = repository.path().join("exec-interrupt-ready");
    let ready_script = format!(": > '{}'; exec sleep 60", ready.display());
    let mut child = stack_exec_std_command(
        repository.path(),
        &isolated_root,
        &["sh", "-c", &ready_script],
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .expect("spawn long-running stack exec");
    let ready_deadline = Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        if let Some(status) = child.try_wait().expect("poll stack exec before interrupt") {
            panic!("stack exec exited before the child reached its interrupt barrier: {status}");
        }
        assert!(
            Instant::now() < ready_deadline,
            "stack exec child never reached its interrupt barrier"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    kill(
        Pid::from_raw(child.id().try_into().expect("repobox pid fits i32")),
        Signal::SIGINT,
    )
    .expect("interrupt exact repobox child");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .expect("poll exact repobox child after interrupt")
        {
            break status;
        }
        if Instant::now() >= deadline {
            let kill_result = child.kill();
            let reap_result = child.wait();
            panic!(
                "repobox did not interrupt and reap stack exec before the deadline; exact-child kill={kill_result:?}, reap={reap_result:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = child
        .wait_with_output()
        .expect("collect exact repobox child interrupt output");
    assert_eq!(output.status, status);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        result_event(&output.stdout).is_none(),
        "interrupt must not emit a result event: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let errors = json_error_envelopes(&output.stderr);
    assert_eq!(
        errors.len(),
        1,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(errors[0]["error"]["code"], "operation_interrupted");
    let suggestion = errors[0]["error"]["suggestion"].as_str().unwrap_or("");
    assert!(
        !suggestion.to_ascii_lowercase().contains("job uuid"),
        "interrupt suggestion must not tell agents to resume a job UUID: {suggestion}"
    );
}
