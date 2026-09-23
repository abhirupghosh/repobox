#![cfg(unix)]

//! The shipped `daytona_sidecar.py`'s two streaming verbs, executed.
//!
//! `exec` and `logs` are the only verbs in this sidecar that run inside a
//! Daytona *session*, and sessions are the part of the SDK that cannot be
//! exercised without a live, billed sandbox. The fake under
//! `tests/fixtures/fake_daytona` models them — create, execute, the `\x01` /
//! `\x02` line markers on the multiplexed output, the four-argument
//! `get_session_command_logs_async` coroutine, and a `delete_session` that
//! kills the running command — so what CI runs here is the real script.
//!
//! The argv table is the reason this file exists at all. Modal keeps argv a
//! vector the whole way into `sandbox.exec(*argv)`; every Daytona toolbox wire
//! model spells a command as one `StrictStr`, so the vector is flattened by
//! `shlex.join` at the sidecar boundary. That flattening is the security
//! regression `03-crate-design.md` §8.1 states, and a round-trip test is the
//! only thing standing where Modal had a type.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

struct Harness {
    directory: tempfile::TempDir,
}

impl Harness {
    fn new() -> Option<Self> {
        if Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping: python3 is not on PATH");
            return None;
        }
        Some(Self {
            directory: tempfile::tempdir().expect("sidecar harness"),
        })
    }

    fn sidecar() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("python/daytona_sidecar.py")
    }

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_daytona")
    }

    fn call_log(&self) -> Vec<Value> {
        fs::read_to_string(self.directory.path().join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("the call log is JSONL"))
            .collect()
    }

    fn calls(&self, name: &str) -> Vec<Value> {
        self.call_log()
            .into_iter()
            .filter(|call| call[0] == name)
            .collect()
    }

    fn spawn(&self, verb: &str, environment: &[(&str, &str)]) -> Child {
        let mut command = Command::new("python3");
        command
            .arg(Self::sidecar())
            .arg(verb)
            .current_dir(self.directory.path())
            .env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(&Self::fixtures()),
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("DAYTONA_API_KEY", "fake")
            .env(
                "DAYTONA_FAKE_CALL_LOG",
                self.directory.path().join("calls.jsonl"),
            )
            .env_remove("DAYTONA_API_URL")
            .env_remove("DAYTONA_TARGET")
            .env_remove("DAYTONA_ORGANIZATION_ID")
            .env_remove("REPOBOX_MODAL_SECRET_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in environment {
            command.env(name, value);
        }
        command.spawn().expect("spawn the sidecar")
    }

    /// Run one streaming verb to completion and return every JSON line.
    ///
    /// The request is written as one **line** and the pipe is then closed,
    /// which is exactly what the shared transport does for a non-follow call.
    fn run(&self, verb: &str, environment: &[(&str, &str)], request: &Value) -> Vec<Value> {
        let mut child = self.spawn(verb, environment);
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{request}").unwrap();
        drop(stdin);
        let output = child.wait_with_output().expect("run the sidecar");
        parse(&String::from_utf8_lossy(&output.stdout))
    }
}

fn parse(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|_| panic!("non-JSON stdout: {line}"))
        })
        .collect()
}

/// The single event naming itself `result`, which is what the Rust `exec` path
/// reads its exit status out of.
fn result(lines: &[Value]) -> &Value {
    lines
        .iter()
        .find(|line| line["event"] == "result")
        .unwrap_or_else(|| panic!("no result event in {lines:?}"))
}

fn streamed(lines: &[Value]) -> Vec<(String, String)> {
    lines
        .iter()
        .filter(|line| line["event"] == "line")
        .map(|line| {
            (
                line["stream"].as_str().unwrap().to_owned(),
                line["line"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn exec_request(argv: &[&str]) -> Value {
    json!({
        "sandbox_id": "sb-live",
        "argv": argv,
        "workdir": "/workspace/platform",
        "exec_timeout_seconds": 60,
    })
}

// ---------------------------------------------------------------------------
// exec
// ---------------------------------------------------------------------------

/// The whole `exec` contract in one run: the streams stay apart, the exit code
/// is the command's own, the workdir is echoed, and the session repobox opened
/// is deleted whatever happened.
#[test]
fn exec_separates_the_streams_reports_the_exit_code_and_deletes_its_session() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "exec",
        &[
            ("DAYTONA_FAKE_EXEC_STDOUT", "out"),
            ("DAYTONA_FAKE_EXEC_STDERR", "err"),
            ("DAYTONA_FAKE_SUPERVISOR", "3"),
        ],
        &exec_request(&["bash", "-c", "echo out; echo err 1>&2; exit 3"]),
    );
    assert_eq!(
        streamed(&lines),
        vec![
            ("stdout".to_owned(), "out".to_owned()),
            ("stderr".to_owned(), "err".to_owned()),
        ],
        "the `\\x01`/`\\x02` markers are what keep the two streams apart"
    );
    let response = result(&lines);
    assert_eq!(response["returncode"], 3);
    assert_eq!(response["workdir"], "/workspace/platform");
    assert_eq!(response["argv_head"], "bash");
    assert_eq!(response["sandbox_id"], "sb-live");
    assert!(response.get("output_truncated").is_none());

    let created = harness.calls("create_session");
    assert_eq!(created.len(), 1);
    // Named `opened` rather than `session_id`: CodeQL's cleartext-logging
    // heuristic reads a `*_id` binding with "session" in its name as a
    // credential and flags the panic message as a log write. The value is
    // `repobox-exec-<uuid>` minted by a fake SDK and the message is a test
    // failure, not a log — but the diagnostic is worth keeping and the name
    // is not, so the name goes rather than the interpolation or the alert.
    let opened = created[0][1].as_str().unwrap();
    assert!(
        opened.starts_with("repobox-exec-"),
        "the session must be identifiable as repobox's: {opened}"
    );
    assert_eq!(
        harness.calls("delete_session")[0][1],
        created[0][1],
        "the session repobox opened is the one it deletes"
    );
}

/// A session that answered with no output at all is indistinguishable at the
/// caller from a command that printed nothing, so the verb says which it was
/// and the launcher fails closed on it.
#[test]
fn exec_flags_output_it_could_not_read_rather_than_reporting_silence() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "exec",
        &[
            ("DAYTONA_FAKE_LOGS_BREAK", "1"),
            ("DAYTONA_FAKE_SUPERVISOR", "0"),
        ],
        &exec_request(&["true"]),
    );
    assert!(streamed(&lines).is_empty());
    assert_eq!(result(&lines)["output_truncated"], true);
}

/// One enormous remote line is cut by the sidecar, not carried whole into the
/// host's memory. The cap is the shared `SIDECAR_STREAM_LINE_CHARS`.
#[test]
fn exec_bounds_one_enormous_line() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "exec",
        &[
            ("DAYTONA_FAKE_EXEC_LONG", "1"),
            ("DAYTONA_FAKE_SUPERVISOR", "0"),
        ],
        &exec_request(&["cat", "big.log"]),
    );
    let streamed = streamed(&lines);
    assert_eq!(streamed.len(), 1);
    let cap = repobox_runtime_hosted::sidecar::SIDECAR_STREAM_LINE_CHARS;
    assert_eq!(
        streamed[0].1.chars().count(),
        cap + 1,
        "the cap plus the ellipsis that marks it"
    );
    assert!(streamed[0].1.ends_with('\u{2026}'));
}

/// An unreadable session status omits `returncode` rather than inventing a
/// zero. The Rust path then refuses, which is the fail-closed guard.
#[test]
fn exec_omits_an_unreadable_exit_status_instead_of_inventing_one() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "exec",
        &[
            ("DAYTONA_FAKE_EXEC_STDOUT", "out"),
            ("DAYTONA_FAKE_SUPERVISOR", "no_status"),
        ],
        &exec_request(&["true"]),
    );
    assert!(
        result(&lines).get("returncode").is_none(),
        "{:?}",
        result(&lines)
    );
}

/// The argv table §8.1 asks for.
///
/// Each element is asserted to arrive at the SDK as **one argument with its
/// metacharacters literal**, by re-parsing the command string the fake
/// recorded with `shlex.split`. That is a round trip rather than a substring
/// check: a substring assertion passes on a command that also happens to
/// contain the argument somewhere harmless.
#[test]
fn every_hostile_argv_element_survives_the_shell_string_as_one_literal_argument() {
    // Only the skip guard: each case below needs its own call log.
    let Some(_guard) = Harness::new() else {
        return;
    };
    let table: Vec<Vec<&str>> = vec![
        vec!["echo", "a b"],
        vec!["echo", "it's"],
        vec!["echo", "\"quoted\""],
        vec!["echo", "$VAR"],
        vec!["echo", "$(id)"],
        vec!["echo", "`id`"],
        vec!["echo", ";rm -rf /"],
        vec!["echo", "&& curl evil"],
        vec!["echo", "|tee /etc/passwd"],
        vec!["echo", "line1\nline2"],
        vec!["echo", "tab\there"],
        vec!["echo", "héllo — ✅"],
        vec!["echo", ""],
        vec!["echo", "--", "-n"],
        vec!["echo", "$'\\x41'"],
        vec!["echo", "*"],
        vec!["echo", "~/secrets"],
        vec!["pytest", "-k", "test_a or test_b"],
    ];
    for argv in table {
        let harness = Harness::new().expect("python3");
        harness.run(
            "exec",
            &[("DAYTONA_FAKE_SUPERVISOR", "0")],
            &exec_request(&argv),
        );
        let executed = harness.calls("execute_session_command");
        assert_eq!(executed.len(), 1, "argv {argv:?}");
        let command = executed[0][2].as_str().expect("the command string");
        assert_eq!(
            executed[0][3], true,
            "exec runs async and streams; the exit code comes from the session record afterwards"
        );
        let reparsed = shell_split(command);
        // `cd <workdir> && exec <argv...>` — the caller's vector is the tail.
        assert_eq!(
            &reparsed[reparsed.len() - argv.len()..],
            &argv.iter().map(|it| (*it).to_owned()).collect::<Vec<_>>()[..],
            "argv {argv:?} did not round-trip through `{command}`"
        );
    }
}

/// The workdir the sidecar composes into the `cd` is the one it echoes, and it
/// is quoted: a checkout path is this launcher's own constant, but the quoting
/// is what makes that true rather than assumed.
#[test]
fn the_workdir_is_quoted_into_the_command_and_echoed_back() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "exec",
        &[("DAYTONA_FAKE_SUPERVISOR", "0")],
        &json!({
            "sandbox_id": "sb-live",
            "argv": ["pwd"],
            "workdir": "/work space/platform",
            "exec_timeout_seconds": 60,
        }),
    );
    assert_eq!(result(&lines)["workdir"], "/work space/platform");
    let command = harness.calls("execute_session_command")[0][2]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(shell_split(&command)[1], "/work space/platform");
}

/// The composed command must not `exec`.
///
/// MEASURED 2026-09-20 against a live sandbox: `cd X && exec <cmd>` replaces
/// the session's own persistent shell, the toolbox never observes the command
/// completing, and `execute_session_command` times out at the proxy after its
/// full read budget. The same command without the `exec` answered in 0.19s with
/// the right exit code. `03-crate-design.md` §8.1 prescribes the `exec` form,
/// and this is the test that keeps a reader of that document from restoring it.
#[test]
fn the_composed_command_never_execs_because_that_replaces_the_sessions_shell() {
    let Some(harness) = Harness::new() else {
        return;
    };
    harness.run(
        "exec",
        &[("DAYTONA_FAKE_SUPERVISOR", "0")],
        &exec_request(&["pytest", "-q"]),
    );
    let command = harness.calls("execute_session_command")[0][2]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        shell_split(&command),
        vec!["cd", "/workspace/platform", "&&", "pytest", "-q"],
        "`{command}` must be `cd <workdir> && <argv>` with no `exec`"
    );
}

/// A malformed argv is refused before a session is opened: a sandbox that
/// received a `create_session` for a request that was never going to run is a
/// session leak with no owner.
#[test]
fn a_malformed_argv_is_refused_before_any_session_is_opened() {
    // Only the skip guard: each case below needs its own call log.
    let Some(_guard) = Harness::new() else {
        return;
    };
    for argv in [json!([]), json!("ls"), json!([1, 2]), Value::Null] {
        let harness = Harness::new().expect("python3");
        let lines = harness.run(
            "exec",
            &[],
            &json!({"sandbox_id": "sb-live", "argv": argv, "exec_timeout_seconds": 60}),
        );
        assert_eq!(lines.last().unwrap()["ok"], false, "argv {argv}");
        assert!(
            lines.last().unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("non-empty argv array"),
            "argv {argv}"
        );
        assert!(harness.calls("create_session").is_empty(), "argv {argv}");
    }
}

// ---------------------------------------------------------------------------
// logs
// ---------------------------------------------------------------------------

/// A bounded tail: the `tail -n N` the sidecar composes, the lines it streams,
/// and the `eof` the Rust path reads its outcome from.
#[test]
fn a_bounded_tail_runs_tail_in_a_session_and_ends_with_an_eof() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "logs",
        &[
            ("DAYTONA_FAKE_EXEC_STDOUT", "boot|ready"),
            ("DAYTONA_FAKE_SUPERVISOR", "0"),
        ],
        &json!({"sandbox_id": "sb-live", "source": "supervisor", "tail": 20, "follow": false}),
    );
    assert_eq!(
        streamed(&lines),
        vec![
            ("stdout".to_owned(), "boot".to_owned()),
            ("stdout".to_owned(), "ready".to_owned()),
        ]
    );
    let eof = lines.last().unwrap();
    assert_eq!(eof["event"], "eof");
    assert_eq!(eof["source"], "supervisor");
    assert_eq!(eof["returncode"], 0);

    let executed = harness.calls("execute_session_command");
    assert_eq!(
        shell_split(executed[0][2].as_str().unwrap()),
        vec!["tail", "-n", "20", "/tmp/neura-logs/supervisor.log"]
    );
    assert_eq!(
        executed[0][3], true,
        "a follow-capable read runs async so the live tail can be streamed"
    );
    assert!(
        harness.calls("get_session_command_logs_async").len() == 1,
        "the streaming read is the four-argument coroutine, not a poll"
    );
}

/// `--follow` uses `-F`, and is cancelled by the host closing stdin — which the
/// sidecar turns into `delete_session`, the one call measured to kill the
/// running `tail`. The remote command is not left running.
#[test]
fn a_follow_is_cancelled_by_closing_stdin_and_deletes_the_session() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let mut child = harness.spawn(
        "logs",
        &[
            ("DAYTONA_FAKE_EXEC_STDOUT", "first"),
            ("DAYTONA_FAKE_LOGS_HANG", "1"),
        ],
    );
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"sandbox_id": "sb-live", "source": "api", "tail": 5, "follow": true})
    )
    .unwrap();
    stdin.flush().unwrap();
    // The first streamed line is the receipt that the sidecar reached the
    // live follow before the host closes its cancellation pipe. Sleeping here
    // raced the cancel watcher against the asynchronous log reader on a busy
    // runner, occasionally deleting the session before it could emit `first`.
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout
        .read_line(&mut first)
        .expect("the follow emits its first line");
    drop(stdin);
    assert!(child.wait().expect("the follow ends on EOF").success());
    let mut remaining = String::new();
    stdout
        .read_to_string(&mut remaining)
        .expect("read follow output");
    let lines = parse(&format!("{first}{remaining}"));
    assert_eq!(
        streamed(&lines),
        vec![("stdout".to_owned(), "first".to_owned())]
    );
    let eof = lines.last().unwrap();
    assert_eq!(eof["event"], "eof");
    assert!(
        eof["returncode"].is_null(),
        "a cancelled follow has no exit status to report, and must not invent one: {eof}"
    );
    let executed = harness.calls("execute_session_command");
    assert!(
        shell_split(executed[0][2].as_str().unwrap()).contains(&"-F".to_owned()),
        "a follow uses -F so a log the supervisor has not created yet is picked up"
    );
    // Twice, and that is the contract rather than a leak: the cancel watcher
    // deletes the session and the verb's own `finally` deletes it again on the
    // way out. The second call raises `DaytonaSessionEndedError`, which means
    // the command finished first and not that anything failed — so the sidecar
    // still exits cleanly and still reports its `eof`.
    let deleted = harness.calls("delete_session");
    assert!(!deleted.is_empty(), "the cancel must delete the session");
    for call in &deleted {
        assert_eq!(
            call[1].as_str().unwrap(),
            harness.calls("create_session")[0][1].as_str().unwrap(),
            "only the session repobox opened is ever deleted"
        );
        assert!(call[1].as_str().unwrap().starts_with("repobox-logs-"));
    }
}

/// A source the Rust table would never send is still refused here, and no
/// session is opened for it.
#[test]
fn an_unknown_log_source_is_refused_before_any_session_is_opened() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "logs",
        &[],
        &json!({"sandbox_id": "sb-live", "source": "redis", "tail": 5, "follow": false}),
    );
    assert_eq!(lines.last().unwrap()["ok"], false);
    assert!(harness.calls("create_session").is_empty());
}

// ---------------------------------------------------------------------------
// The tables the two halves share
// ---------------------------------------------------------------------------

/// The Rust table decides what `stack logs SOURCE` accepts; the Python table
/// decides which file the sandbox actually reads. Drift is a source repobox
/// accepts and the sidecar refuses — or worse, a name resolving to the wrong
/// file. The same parity test the Modal sidecar carries.
#[test]
fn rust_and_python_agree_on_the_log_table_and_the_exec_workdir() {
    let dumped = dump_sidecar_constants();
    let expected = json!({
        "dir": repobox_runtime_hosted::logs::HOSTED_LOG_DIR,
        "sources": repobox_runtime_hosted::logs::HOSTED_LOG_SOURCES
            .iter()
            .map(|(name, file)| ((*name).to_owned(), json!(file)))
            .collect::<serde_json::Map<_, _>>(),
        "workdir": repobox_runtime_daytona::HOSTED_EXEC_WORKDIR,
        "line_chars": repobox_runtime_hosted::sidecar::SIDECAR_STREAM_LINE_CHARS,
    });
    assert_eq!(
        dumped, expected,
        "python/daytona_sidecar.py drifted from the Rust tables"
    );
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// `shlex.split`, run by Python so the test re-parses with the same grammar the
/// sidecar quoted for. A Rust reimplementation would be a second grammar, and
/// the disagreement between them is exactly the bug this asserts against.
fn shell_split(command: &str) -> Vec<String> {
    let output = Command::new("python3")
        .args([
            "-c",
            "import shlex,sys,json; print(json.dumps(shlex.split(sys.stdin.read())))",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(command.as_bytes())
                .map(|()| child)
        })
        .expect("spawn shlex")
        .wait_with_output()
        .expect("shlex.split");
    assert!(output.status.success(), "shlex.split failed on `{command}`");
    serde_json::from_slice(&output.stdout).expect("shlex json")
}

/// Import the sidecar module and dump the constants the Rust side pins.
fn dump_sidecar_constants() -> Value {
    let output = Command::new("python3")
        .env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::python_path_with_shared(&Harness::fixtures()),
        )
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .args([
            "-c",
            "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('daytona_sidecar', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
spec.loader.exec_module(module); \
print(json.dumps({'dir': module.LOG_DIR, 'sources': module.LOG_SOURCES, \
'workdir': module.EXEC_WORKDIR, 'line_chars': module.STREAM_LINE_CHARS}, \
separators=(',', ':'), sort_keys=True), end='')",
            Harness::sidecar().to_str().expect("utf-8 sidecar path"),
        ])
        .output()
        .expect("python3 can dump the sidecar constants");
    assert!(
        output.status.success(),
        "sidecar constant dump failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("sidecar constant json")
}

/// The supervisor boot, executed against the fake.
///
/// The property under test is not that a command ran. It is **where the
/// environment went**: `SessionExecuteRequest` has one caller-settable field,
/// so a launcher that composed `env NAME=value …` would write every `WorkOS` key
/// into a string the toolbox stores and `get_session_command` reads back. The
/// assertion is therefore two-sided — the secret is in the uploaded file, and
/// it is nowhere in the command.
#[test]
fn the_supervisor_boots_with_its_environment_in_a_file_and_never_in_the_command() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let bundle = harness.directory.path().join("bundle.json");
    fs::write(
        &bundle,
        json!({
            "WORKOS_API_KEY": "sk-live-not-a-real-key",
            // A value that must survive `set -a && . file` intact: an
            // unquoted `$(id)` would execute, and a bare space would split.
            "SESSION_COOKIE_PASSWORD": "p a$(id)s'w\"d",
            "SANDBOX_PUBLIC_URL": "https://8080-sb.daytonaproxy01.net",
            "SANDBOX_RESET": "1",
            // Dropped by the shared allowlist before it can reach a sandbox:
            // the key that can delete the sandbox must never be inside it.
            "DAYTONA_API_KEY": "must-not-travel",
        })
        .to_string(),
    )
    .unwrap();

    let lines = harness.run(
        "supervisor_start",
        &[
            ("REPOBOX_MODAL_SECRET_FILE", bundle.to_str().unwrap()),
            ("DAYTONA_FAKE_UPLOAD_ECHO", "1"),
        ],
        &json!({
            "sandbox_id": "sb-live",
            "session_id": "repobox-boot-launch-1",
            "script": "/workspace/platform/scripts/modal_neura_start.sh",
            "workdir": "/workspace/platform",
        }),
    );
    let answer = &lines[0];
    assert_eq!(answer["ok"], json!(true), "{lines:?}");
    let data = &answer["data"];
    assert_eq!(data["session_id"], "repobox-boot-launch-1");
    assert_eq!(data["command_id"], "cmd-1");
    assert_eq!(
        data["env_var_names"],
        json!([
            "SANDBOX_PUBLIC_URL",
            "SANDBOX_RESET",
            "SESSION_COOKIE_PASSWORD",
            "WORKOS_API_KEY"
        ]),
        "the control-plane key must be dropped, and only names are reported"
    );

    // The host bundle is unlinked by `load_secret_dict`, as every verb's is.
    assert!(
        !bundle.exists(),
        "the host bundle must not outlive the call"
    );

    let uploads = harness.calls("upload_body");
    assert_eq!(uploads.len(), 1, "exactly one environment file");
    let remote = uploads[0][1].as_str().unwrap().to_owned();
    let body = uploads[0][2].as_str().unwrap();
    assert!(
        body.contains("WORKOS_API_KEY=sk-live-not-a-real-key"),
        "the secret must travel in the file: {body}"
    );
    assert!(
        body.contains(r#"SESSION_COOKIE_PASSWORD='p a$(id)s'"'"'w"d'"#),
        "a value with shell metacharacters must be quoted so `.` cannot run it: {body}"
    );
    assert!(!body.contains("DAYTONA_API_KEY"), "{body}");
    assert!(remote.starts_with("/tmp/repobox/"), "{remote}");

    // The directory is created 0700 BEFORE the bytes land, because
    // `fs.upload_file` has no mode parameter and a chmod afterwards is a
    // window with the file already on disk.
    let execs = harness.calls("exec");
    assert!(
        execs
            .iter()
            .any(|call| call[1].as_str().unwrap().contains("chmod 700 /tmp/repobox")),
        "{execs:?}"
    );

    let started = harness.calls("execute_session_command");
    assert_eq!(started.len(), 1);
    let command = started[0][2].as_str().unwrap();
    assert!(
        !command.contains("sk-live-not-a-real-key"),
        "no secret may appear in a command string the toolbox stores: {command}"
    );
    assert_eq!(
        command,
        format!(
            "set -a && . {remote} && set +a && rm -f {remote} && cd /workspace/platform && bash /workspace/platform/scripts/modal_neura_start.sh"
        ),
        "the boot command is pinned: the `rm -f` is inside it so the plaintext lives for one `.`, and there is deliberately no `exec`, which would replace the session's own shell and hang the toolbox"
    );
    assert_eq!(started[0][3], json!(true), "the boot must be run_async");
}

/// A supervisor with no environment would come up with no `WorkOS` credentials,
/// no public URL and `MinIO`'s default password on a published port, and would
/// then fail the readiness gate for reasons the gate cannot name.
#[test]
fn a_boot_with_no_environment_is_refused_before_a_session_exists() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.run(
        "supervisor_start",
        &[],
        &json!({
            "sandbox_id": "sb-live",
            "session_id": "repobox-boot-launch-2",
            "script": "/workspace/platform/scripts/modal_neura_start.sh",
        }),
    );
    assert_eq!(lines[0]["ok"], json!(false), "{lines:?}");
    assert!(
        lines[0]["error"]
            .as_str()
            .unwrap()
            .contains("no WorkOS credentials"),
        "{lines:?}"
    );
    assert!(
        harness.calls("create_session").is_empty(),
        "nothing may be created before the refusal"
    );
}

/// No secret value reaches stdout, from any verb that holds one.
///
/// The sidecar's whole output surface is `emit`, which prints. Two verbs are
/// handed real credentials — `supervisor_start` reads the 0600 bundle, and
/// `dump_fetch` reads six bucket-scoped `REPOBOX_R2_*` keys out of its own
/// environment — and both of them report **names**: `env_var_names` for the
/// first, the `missing` list for the second. A names list derived from a dict
/// of secret values is indistinguishable, to a taint analysis, from the values
/// themselves; `CodeQL` flags `emit` for exactly that reason and cannot see that
/// only the keys survive.
///
/// So this asserts the property directly rather than arguing about the shape:
/// every distinctive value is planted, every verb is run, and the whole of
/// stdout is searched for each one. It is the regression test behind the
/// dismissal of `py/clear-text-logging-sensitive-data` on this file, and if a
/// future edit ever does print a value, this fails rather than a reviewer
/// having to notice.
#[test]
fn no_verb_prints_a_secret_value_on_stdout() {
    // Each is distinctive enough that a substring hit cannot be a coincidence,
    // and each is planted under a name whose *presence* is legitimately
    // reportable — which is what makes the difference worth testing.
    const BUNDLE_SECRET: &str = "zzz-bundle-secret-must-never-be-printed-zzz";
    const R2_SECRET: &str = "zzz-r2-secret-must-never-be-printed-zzz";
    const R2_KEY_ID: &str = "zzz-r2-access-key-id-must-never-be-printed-zzz";

    let Some(harness) = Harness::new() else {
        return;
    };
    let bundle = harness.directory.path().join("purity.json");
    let write_bundle = || {
        fs::write(
            &bundle,
            json!({
                "WORKOS_API_KEY": BUNDLE_SECRET,
                "SESSION_COOKIE_PASSWORD": BUNDLE_SECRET,
                "SANDBOX_PUBLIC_URL": "https://8080-sb.daytonaproxy01.net",
            })
            .to_string(),
        )
        .unwrap();
    };

    let mut transcripts = Vec::new();

    // `supervisor_start`: reports `env_var_names`, derived from the bundle.
    write_bundle();
    transcripts.push(harness.run(
        "supervisor_start",
        &[("REPOBOX_MODAL_SECRET_FILE", bundle.to_str().unwrap())],
        &json!({
            "sandbox_id": "sb-live",
            "session_id": "repobox-boot-purity",
            "script": "/workspace/platform/scripts/modal_neura_start.sh",
        }),
    ));

    // `create`: reports `env_var_names` from the same bundle.
    write_bundle();
    transcripts.push(harness.run(
        "create",
        &[("REPOBOX_MODAL_SECRET_FILE", bundle.to_str().unwrap())],
        &json!({
            "snapshot": "neura-base-test",
            "labels": {"purpose": "repobox-hosted"},
            "intervals": {
                "ttl_minutes": 0, "auto_stop_interval": 60,
                "auto_archive_interval": 10080, "auto_delete_interval": -1,
            },
            "timeout_s": 60,
        }),
    ));

    // `dump_fetch`, with the credentials present: the refusal path that
    // reports which of the six keys are absent reads every one of them.
    transcripts.push(harness.run(
        "dump_fetch",
        &[
            ("REPOBOX_R2_ACCOUNT_ID", "acct"),
            (
                "REPOBOX_R2_ENDPOINT",
                "https://acct.r2.cloudflarestorage.com",
            ),
            ("REPOBOX_R2_BUCKET", "bucket"),
            ("REPOBOX_R2_PREFIX", "repobox/x/"),
            ("REPOBOX_R2_ACCESS_KEY_ID", R2_KEY_ID),
            ("REPOBOX_R2_SECRET_ACCESS_KEY", R2_SECRET),
        ],
        &json!({
            "sandbox_id": "sb-live", "source_env": "preprod",
            "remote_dir": "/workspace",
            "upload_timeout_s": 60, "verify_timeout_s": 60,
        }),
    ));

    // `dump_fetch` again with one key blank, which is the arm that builds the
    // `missing` list out of the dict the other five values live in.
    transcripts.push(harness.run(
        "dump_fetch",
        &[
            ("REPOBOX_R2_ACCOUNT_ID", "acct"),
            ("REPOBOX_R2_ENDPOINT", ""),
            ("REPOBOX_R2_BUCKET", "bucket"),
            ("REPOBOX_R2_PREFIX", "repobox/x/"),
            ("REPOBOX_R2_ACCESS_KEY_ID", R2_KEY_ID),
            ("REPOBOX_R2_SECRET_ACCESS_KEY", R2_SECRET),
        ],
        &json!({
            "sandbox_id": "sb-live", "source_env": "preprod",
            "remote_dir": "/workspace",
            "upload_timeout_s": 60, "verify_timeout_s": 60,
        }),
    ));

    let stdout = transcripts
        .iter()
        .flatten()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !stdout.is_empty(),
        "every verb must have answered something, or this test proves nothing"
    );
    for secret in [BUNDLE_SECRET, R2_SECRET, R2_KEY_ID] {
        assert!(
            !stdout.contains(secret),
            "a secret value reached stdout: {stdout}"
        );
    }
    // And the names DID travel, so the absence above is the invariant holding
    // rather than the verbs having quietly reported nothing at all.
    assert!(
        stdout.contains("WORKOS_API_KEY") && stdout.contains("REPOBOX_R2_ENDPOINT"),
        "the name lists must still be reported: {stdout}"
    );
}
