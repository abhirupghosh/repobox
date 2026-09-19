//! The shipped `logs` verb against a fake Modal SDK, for the one case a live
//! sandbox cannot cover: reading a sandbox whose task has already finished.
//!
//! platform#250 is the reason this file exists. A launch died during the
//! readiness gate, the error told the operator to read `repobox stack logs`
//! for the supervisor output that ended at the exit — and `logs` could not
//! serve it, because `sandbox.exec` needs a live task and `/tmp/neura-logs`
//! went away with the filesystem. The supervisor's exit reason was recoverable
//! only by reading the terminated sandbox's stdout through the SDK by hand,
//! which bypasses the launcher's redactor entirely.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// A `modal` module whose sandbox is alive or finished by environment.
///
/// `FAKE_RETURNCODE` empty means the task is still running (`poll()` answers
/// `None`) and the `exec` path applies; anything else is the exit code a
/// finished task reports. `FAKE_POLL_RAISES` makes the poll itself fail, which
/// is neither life nor death.
const FAKE_MODAL: &str = r#"
import os


class FakeProcess:
    def __init__(self):
        self.stdout = iter(["tailed-line\n"])
        self.stderr = iter([])

    @staticmethod
    def wait():
        return 0


class FakeSandbox:
    def __init__(self):
        lines = os.environ.get("FAKE_SANDBOX_STDOUT", "")
        self.stdout = iter([line + "\n" for line in lines.split("|") if line])
        errors = os.environ.get("FAKE_SANDBOX_STDERR", "")
        self.stderr = iter([line + "\n" for line in errors.split("|") if line])

    @staticmethod
    def poll():
        if os.environ.get("FAKE_POLL_RAISES"):
            raise RuntimeError("control plane unavailable")
        raw = os.environ.get("FAKE_RETURNCODE", "")
        return int(raw) if raw else None

    @staticmethod
    def exec(*argv, workdir=None, timeout=None):
        with open(os.environ["FAKE_CALL_LOG"], "w", encoding="utf-8") as handle:
            handle.write(" ".join(argv))
        return FakeProcess()


class Sandbox:
    @staticmethod
    def from_id(sandbox_id):
        return FakeSandbox()
"#;

struct Harness {
    directory: tempfile::TempDir,
}

impl Harness {
    fn new() -> Option<Self> {
        // The production sidecar runs under `uv run --python 3.12`; CI and
        // every dev box have a python3. Skipping loudly beats a red suite on a
        // machine that cannot run the interpreter at all.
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
        let directory = tempfile::tempdir().expect("sidecar harness");
        fs::write(directory.path().join("modal.py"), FAKE_MODAL).unwrap();
        Some(Self { directory })
    }

    fn sidecar() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py")
    }

    /// Whether the fake sandbox was `exec`'d into, and with what argv.
    fn exec_argv(&self) -> Option<String> {
        fs::read_to_string(self.directory.path().join("call.json")).ok()
    }

    /// Run the shipped `logs` verb and return every JSON line it printed.
    fn logs(&self, environment: &[(&str, &str)], source: &str, tail: u32) -> Vec<Value> {
        let mut command = Command::new("python3");
        command
            .arg(Self::sidecar())
            .arg("logs")
            .env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(self.directory.path()),
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("FAKE_CALL_LOG", self.directory.path().join("call.json"))
            .env_remove("FAKE_RETURNCODE")
            .env_remove("FAKE_POLL_RAISES")
            .env_remove("FAKE_SANDBOX_STDOUT")
            .env_remove("FAKE_SANDBOX_STDERR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("spawn the sidecar");
        let request = json!({
            "sandbox_id": "sb-fake",
            "source": source,
            "tail": tail,
            "follow": false,
        });
        // The verb reads exactly one line and keeps the rest of the pipe as its
        // follow-cancel channel, so the newline is load-bearing.
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(format!("{request}\n").as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().expect("run the sidecar");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|_| panic!("non-JSON stdout: {line}"))
            })
            .collect()
    }
}

fn streamed(lines: &[Value]) -> Vec<(&str, &str)> {
    lines
        .iter()
        .filter(|line| line["event"] == "line" || line["event"] == "stream_error")
        .map(|line| {
            (
                line["stream"].as_str().unwrap_or_default(),
                line["line"].as_str().unwrap_or_default(),
            )
        })
        .collect()
}

fn eof(lines: &[Value]) -> &Value {
    lines
        .iter()
        .find(|line| line["event"] == "eof")
        .expect("the logs verb ends with an eof")
}

/// The fix for platform#250's unreadable corpse: a finished sandbox is served
/// from its own output, which outlives the task, instead of from a `tail` that
/// cannot run in it.
#[test]
fn a_finished_sandbox_serves_the_supervisor_output_it_died_with() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.logs(
        &[
            ("FAKE_RETURNCODE", "1"),
            (
                "FAKE_SANDBOX_STDOUT",
                "[supervisor] booting|[supervisor] FATAL: postgres never came up",
            ),
            ("FAKE_SANDBOX_STDERR", "initdb: permission denied"),
        ],
        "supervisor",
        200,
    );

    assert_eq!(
        streamed(&lines),
        vec![
            ("stdout", "[supervisor] booting"),
            ("stdout", "[supervisor] FATAL: postgres never came up"),
            ("stderr", "initdb: permission denied"),
        ],
        "both of the sandbox's own streams are the supervisor's log once it has exited"
    );
    assert!(
        harness.exec_argv().is_none(),
        "a finished sandbox must not be exec'd into: that is the call that fails"
    );
    // The reader's exit, not the sandbox's. The launcher fails `stack logs` on a
    // non-zero one, so reporting the sandbox's own exit here would turn a
    // successful diagnosis into `hosted_log_unavailable`.
    assert_eq!(eof(&lines)["returncode"], 0);
    assert_eq!(eof(&lines)["source"], "supervisor");
}

/// `tail -n N` keeps the *last* N lines, and the reason a supervisor exited is
/// at the end. The fallback has to buffer to honour that.
#[test]
fn the_terminated_read_keeps_the_last_lines_not_the_first() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let produced = (1..=10)
        .map(|index| format!("line-{index}"))
        .collect::<Vec<_>>()
        .join("|");
    let lines = harness.logs(
        &[("FAKE_RETURNCODE", "1"), ("FAKE_SANDBOX_STDOUT", &produced)],
        "supervisor",
        3,
    );

    assert_eq!(
        streamed(&lines),
        vec![
            ("stdout", "line-8"),
            ("stdout", "line-9"),
            ("stdout", "line-10"),
        ]
    );
}

/// Only the supervisor survives its sandbox. Every other source is a file in a
/// filesystem that went away, and answering one with the entrypoint's output
/// would label supervisor lines as Postgres's.
#[test]
fn a_finished_sandbox_refuses_the_per_service_logs_that_died_with_it() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.logs(
        &[
            ("FAKE_RETURNCODE", "1"),
            ("FAKE_SANDBOX_STDOUT", "[supervisor] booting"),
        ],
        "postgres",
        200,
    );

    let failure = lines
        .iter()
        .find(|line| line["ok"] != Value::Bool(true))
        .expect("a structured refusal");
    let message = failure["error"].as_str().unwrap();
    assert!(
        message.contains("postgres") && message.contains("exited"),
        "the refusal must name the source and why it is gone: {message}"
    );
    assert!(
        message.contains("supervisor"),
        "and point at the one source that is still readable: {message}"
    );
    assert!(
        streamed(&lines).is_empty(),
        "no supervisor output may be served under another source's name"
    );
}

/// A running sandbox is untouched by the fallback: it still gets the remote
/// `tail`, which is the only thing that can read a per-service log file.
#[test]
fn a_running_sandbox_still_reads_its_log_files_with_the_remote_tail() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.logs(&[("FAKE_SANDBOX_STDOUT", "never-read")], "postgres", 25);

    assert_eq!(streamed(&lines), vec![("stdout", "tailed-line")]);
    let argv = harness.exec_argv().expect("the live path execs a tail");
    assert_eq!(argv, "tail -n 25 /tmp/neura-logs/postgres.log");
}

/// An unreadable poll proves neither life nor death. It must fall through to
/// the live path, which reports its own failure honestly, rather than serve a
/// terminated read that would present a partial log as the whole story.
#[test]
fn an_unreadable_poll_does_not_count_as_a_finished_sandbox() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.logs(&[("FAKE_POLL_RAISES", "1")], "supervisor", 25);

    assert_eq!(streamed(&lines), vec![("stdout", "tailed-line")]);
    assert!(
        harness.exec_argv().is_some(),
        "an unproven death takes the live path"
    );
}
