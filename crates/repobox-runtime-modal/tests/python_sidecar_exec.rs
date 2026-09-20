#![cfg(unix)]

//! The Python sidecar's `exec` verb, executed.
//!
//! Every other test in this workspace drives a shell or Python stub that
//! *imitates* the sidecar's output, so `stream_exec_output`,
//! `normalized_returncode`, `exec_supports_workdir`, and the argv validator
//! were never run by CI at all — and three defects lived in exactly there.
//! This runs the shipped script against a fake `modal` module, which is the
//! only part that cannot be exercised without a live, billed sandbox.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// A `modal` module that records how `Sandbox.exec` was called and replays a
/// scripted process, so one fake covers the whole matrix. Everything is
/// selected by environment variable rather than by generating a new module per
/// case, so what the sidecar imports is identical in every test.
const FAKE_MODAL: &str = r#"
import json, os


class FakeProcess:
    def __init__(self):
        mode = os.environ.get("FAKE_STDOUT_MODE", "lines")
        if mode == "none":
            self.stdout = None
        elif mode == "raise":
            self.stdout = self._raising()
        elif mode == "bytes":
            self.stdout = iter([b"bytes-line\n"])
        elif mode == "long":
            self.stdout = iter(["y" * 60000 + "\n"])
        elif mode == "flood":
            count = int(os.environ.get("FAKE_STDOUT_LINES") or 0)
            self.stdout = iter(["line-%d\n" % index for index in range(count)])
        else:
            self.stdout = iter(["first\n", "second\n"])
        self.stderr = iter(["warned\n"])

    @staticmethod
    def _raising():
        yield "partial\n"
        raise RuntimeError("stream died")

    def wait(self):
        raw = os.environ.get("FAKE_WAIT", "0")
        if raw == "none":
            return None
        if raw == "true":
            return True
        if raw == "text":
            return "7"
        return int(raw)


class FakeSandbox:
    if os.environ.get("FAKE_NO_WORKDIR") == "1":

        def exec(self, *argv, timeout=None):
            self._record(argv, {"timeout": timeout})
            return FakeProcess()

    else:

        def exec(self, *argv, workdir=None, timeout=None):
            self._record(argv, {"workdir": workdir, "timeout": timeout})
            return FakeProcess()

    @staticmethod
    def _record(argv, kwargs):
        with open(os.environ["FAKE_CALL_LOG"], "w", encoding="utf-8") as handle:
            json.dump({"argv": list(argv), "kwargs": kwargs}, handle)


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

    fn call_log(&self) -> Value {
        let raw = fs::read_to_string(self.directory.path().join("call.json"))
            .expect("the fake sandbox recorded an exec call");
        serde_json::from_str(&raw).expect("the call log is JSON")
    }

    /// Run the shipped `exec` verb and return every JSON line it printed.
    fn exec(&self, environment: &[(&str, &str)], argv: &[&str]) -> Vec<Value> {
        let mut command = Command::new("python3");
        command
            .arg(Self::sidecar())
            .arg("exec")
            .env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(self.directory.path()),
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("FAKE_CALL_LOG", self.directory.path().join("call.json"))
            .env_remove("FAKE_STDOUT_MODE")
            .env_remove("FAKE_WAIT")
            .env_remove("FAKE_NO_WORKDIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("spawn the sidecar");
        let request = json!({
            "sandbox_id": "sb-fake",
            "argv": argv,
            "workdir": "/workspace/platform",
            "exec_timeout_seconds": 1234,
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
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

/// The verb's final answer.
///
/// Every line the streaming protocol carries is `ok`-bearing, so "has an `ok`"
/// no longer identifies it: a `result` event is what ends an `exec`, and a
/// failure line is the one that does not say `ok` at all.
fn response(lines: &[Value]) -> &Value {
    lines
        .iter()
        .find(|line| line["event"] == "result" || line["ok"] != Value::Bool(true))
        .expect("the sidecar emits a structured response")
}

fn streamed(lines: &[Value]) -> Vec<(&str, &str)> {
    lines
        .iter()
        .filter(|line| line["event"] == "line")
        .filter_map(|line| Some((line.get("stream")?.as_str()?, line.get("line")?.as_str()?)))
        .collect()
}

#[test]
fn exec_passes_argv_as_a_vector_with_the_workdir_and_the_remote_deadline() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.exec(&[("FAKE_WAIT", "7")], &["sh", "-c", "exit 7; echo ${HOME}"]);

    let call = harness.call_log();
    assert_eq!(
        call["argv"],
        json!(["sh", "-c", "exit 7; echo ${HOME}"]),
        "argv must reach Sandbox.exec as a vector, never joined into a string"
    );
    assert_eq!(call["kwargs"]["workdir"], "/workspace/platform");
    assert_eq!(call["kwargs"]["timeout"], 1234);

    let response = response(&lines);
    assert_eq!(response["ok"], true);
    assert_eq!(response["returncode"], 7);
    assert_eq!(response["argv_head"], "sh");
    assert_eq!(response["workdir"], "/workspace/platform");
    assert_eq!(response.get("output_truncated"), None);
    assert_eq!(
        streamed(&lines),
        [
            ("stdout", "first"),
            ("stdout", "second"),
            ("stderr", "warned")
        ]
    );
}

/// The old code caught `TypeError` and retried without `workdir`, which ran
/// the command in the image's default directory while every receipt still said
/// `/workspace/platform`. `uv run --with modal` pins no version, so that was
/// one upstream signature change away from live.
#[test]
fn an_sdk_without_workdir_still_runs_in_the_checkout() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.exec(
        &[("FAKE_NO_WORKDIR", "1"), ("FAKE_WAIT", "0")],
        &["rm", "-rf", "build; echo pwned"],
    );

    let call = harness.call_log();
    let argv = call["argv"].as_array().expect("argv is a list");
    assert_eq!(argv[0], "sh");
    assert_eq!(argv[1], "-c");
    assert_eq!(argv[3], "sh");
    assert_eq!(
        argv[4], "/workspace/platform",
        "the checkout must be the directory the wrapper changes to"
    );
    // The caller's argv is still a vector inside the wrapper: the `;` stays
    // inside one argument instead of becoming shell syntax.
    assert_eq!(
        &argv[5..],
        &[json!("rm"), json!("-rf"), json!("build; echo pwned")]
    );
    assert!(
        call["kwargs"]["workdir"].is_null(),
        "the fallback must not pass a keyword this SDK rejects"
    );
    assert_eq!(
        call["kwargs"]["timeout"], 1234,
        "the remote deadline is the one keyword that must never be lost"
    );
    assert_eq!(response(&lines)["workdir"], "/workspace/platform");
}

/// A fabricated exit code is worse than none: the agent reads `exit 1` plus a
/// `result` receipt and concludes its suite failed, when the truth is that the
/// wait status was unreadable. Omitting the key is what makes the launcher's
/// fail-closed guard reachable at all.
#[test]
fn an_unreadable_wait_status_omits_the_returncode_instead_of_inventing_one() {
    let Some(harness) = Harness::new() else {
        return;
    };
    for wait in ["none", "true", "text"] {
        let lines = harness.exec(&[("FAKE_WAIT", wait)], &["true"]);
        let response = response(&lines);
        assert_eq!(
            response.get("returncode"),
            None,
            "wait()={wait} must not produce a returncode: {response}"
        );
    }
    // A signal death is readable, and keeps the local path's mapping.
    let lines = harness.exec(&[("FAKE_WAIT", "-15")], &["true"]);
    assert_eq!(response(&lines)["returncode"], 143);
    let lines = harness.exec(&[("FAKE_WAIT", "0")], &["true"]);
    assert_eq!(response(&lines)["returncode"], 0);
}

/// A stream that dies takes the command's output with it, and "printed
/// nothing" is indistinguishable from "lost everything" at the caller.
#[test]
fn a_broken_output_stream_is_reported_rather_than_reported_as_success() {
    let Some(harness) = Harness::new() else {
        return;
    };
    for mode in ["none", "raise"] {
        let lines = harness.exec(&[("FAKE_STDOUT_MODE", mode), ("FAKE_WAIT", "0")], &["true"]);
        let response = response(&lines);
        assert_eq!(
            response["output_truncated"], true,
            "stdout mode {mode} lost output and did not say so: {response}"
        );
        assert!(
            streamed(&lines)
                .iter()
                .any(|(_, line)| line.contains("stream ended")),
            "the lost stream must be named on the stream too"
        );
    }
    // Bytes are decoded rather than treated as a broken stream.
    let lines = harness.exec(
        &[("FAKE_STDOUT_MODE", "bytes"), ("FAKE_WAIT", "0")],
        &["true"],
    );
    assert_eq!(response(&lines).get("output_truncated"), None);
    assert!(streamed(&lines).contains(&("stdout", "bytes-line")));
}

/// The sandbox must not materialize a minified bundle either, so the sidecar
/// bounds every line it emits.
#[test]
fn one_enormous_remote_line_is_bounded_by_the_sidecar() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.exec(
        &[("FAKE_STDOUT_MODE", "long"), ("FAKE_WAIT", "0")],
        &["true"],
    );
    let (_, line) = streamed(&lines)
        .into_iter()
        .find(|(stream, _)| *stream == "stdout")
        .expect("a streamed stdout line");
    assert_eq!(line.chars().count(), 20_001);
    assert!(line.ends_with('…'));
}

/// A command that prints faster than the launcher reads must be *slowed*, not
/// truncated. The queue between the reader threads and the emitter is bounded,
/// and the bound is blocking backpressure rather than a drop policy — so a
/// flood many times deeper than the queue still arrives whole and in order.
///
/// The unbounded version grew until the sidecar was OOM-killed, which loses the
/// command's remaining output *and* its exit status; `output_truncated` exists
/// so a caller never reads a clean exit over output that went missing, and a
/// drop policy would have had to either raise that flag on every chatty command
/// or quietly stop meaning it.
#[test]
fn a_flood_of_short_lines_is_slowed_rather_than_dropped() {
    // Ten times the sidecar's 256-line queue bound, so the readers block on a
    // full queue many times over rather than never reaching it.
    const FLOOD: usize = 2_560;

    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.exec(
        &[
            ("FAKE_STDOUT_MODE", "flood"),
            ("FAKE_STDOUT_LINES", &FLOOD.to_string()),
            ("FAKE_WAIT", "0"),
        ],
        &["true"],
    );

    let streamed = streamed(&lines);
    let stdout = streamed
        .iter()
        .filter(|(stream, _)| *stream == "stdout")
        .map(|(_, line)| *line)
        .collect::<Vec<_>>();
    assert_eq!(stdout.len(), FLOOD, "every line must survive the bound");
    // In order, and none of them coalesced or replaced by a drop marker.
    for (index, line) in stdout.iter().enumerate() {
        assert_eq!(*line, format!("line-{index}"), "line {index} was altered");
    }
    // And the exit status still comes back, which is what an OOM-killed
    // sidecar could not deliver.
    let response = response(&lines);
    assert_eq!(response["event"], "result");
    assert_eq!(response["returncode"], 0);
    assert_eq!(response.get("output_truncated"), None);
}

/// The argv validator runs before anything touches Modal.
#[test]
fn a_malformed_argv_is_refused_before_the_sandbox_is_opened() {
    let Some(harness) = Harness::new() else {
        return;
    };
    let lines = harness.exec(&[], &[]);
    let response = response(&lines);
    assert_eq!(response["ok"], false);
    assert_eq!(response["kind"], "sidecar_failed");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("non-empty argv array"),
        "{response}"
    );
    assert!(
        !harness.directory.path().join("call.json").exists(),
        "a refused argv must not reach Sandbox.exec"
    );
}
