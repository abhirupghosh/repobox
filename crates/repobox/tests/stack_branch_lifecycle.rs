#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use assert_cmd::Command;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/neura-workspace/repobox.workspace.yml")
}

fn repository() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    fs::copy(fixture(), temp.path().join("repobox.workspace.yml")).unwrap();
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
    thread: Option<thread::JoinHandle<()>>,
}

impl XataStub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let target_name = Arc::new(Mutex::new(None::<String>));
        let thread = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => handle_xata(stream, &target_name),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("Xata stub failed: {error}"),
                }
            }
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for XataStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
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

fn handle_xata(mut stream: TcpStream, target_name: &Arc<Mutex<Option<String>>>) {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(0);
        if request.len() >= headers_end + 4 + content_length {
            break;
        }
    }
    let text = String::from_utf8_lossy(&request);
    let request_line = text.lines().next().unwrap_or_default();
    let method = request_line.split_whitespace().next().unwrap_or_default();
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or_default();
    let response = if method == "POST" && path.ends_with("/branches") {
        let name = serde_json::from_str::<serde_json::Value>(body).unwrap()["name"]
            .as_str()
            .unwrap()
            .to_owned();
        *target_name.lock().unwrap() = Some(name.clone());
        branch(&name, "br-target", Some("br-preprod"))
    } else if path.ends_with("/branches") {
        let mut branches = vec![branch("preprod", "br-preprod", None)];
        if let Some(name) = target_name.lock().unwrap().clone() {
            branches.push(branch(&name, "br-target", Some("br-preprod")));
        }
        serde_json::json!({"branches": branches})
    } else if path.ends_with("/branches/br-target") {
        branch(
            target_name.lock().unwrap().as_deref().unwrap(),
            "br-target",
            Some("br-preprod"),
        )
    } else {
        branch("preprod", "br-preprod", None)
    };
    let body = serde_json::to_vec(&response).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(&body).unwrap();
}

fn install_live_shims(repository: &Path, marker: &Path) {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(repository.join(".git")).unwrap();
    let git = bin.join("git");
    fs::write(&git, "#!/bin/sh\nprintf 'rbx-live\\n'\n").unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let infisical = bin.join("infisical");
    fs::write(
        &infisical,
        "#!/bin/sh\nprintf 'XATA_ORG_API_KEY=fixture-key\\000REPOBOX_WORKSPACE_MASTER_KEY=fixture-master-key-with-32-bytes-minimum\\000DUMMY=fixture\\000'\n",
    )
    .unwrap();
    fs::set_permissions(&infisical, fs::Permissions::from_mode(0o700)).unwrap();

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
    fs::create_dir_all(repository.join("apps/api")).unwrap();
    fs::write(
        repository.join("apps/api/pyproject.toml"),
        "[project]\nname = \"neura-api\"\nversion = \"0\"\n",
    )
    .unwrap();
    fs::write(repository.join("uv.lock"), "version = 1\n").unwrap();
    fs::write(repository.join("neura.config.deploy.yaml"), "{}\n").unwrap();
}

#[test]
fn stack_branch_refusal_and_dry_run_have_zero_external_activity() {
    let repository = repository();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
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
fn stack_branch_up_and_exec_rerun_gates_before_each_handoff() {
    let repository = repository();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents
        .replacen(
            "      health: /health\n    publishes:\n",
            "      health: /health\n    consumes: [postgres]\n    publishes:\n",
            1,
        )
        .replacen(
            "    role: queue_consumer                      # drives the temporal guard\n    local:",
            "    role: queue_consumer                      # drives the temporal guard\n    consumes: [temporal]\n    local:",
            1,
        );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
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
}
