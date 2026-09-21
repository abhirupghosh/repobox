#![cfg(unix)]
use assert_cmd::Command;
use repobox_core::paths::RepoboxPaths;
use repobox_core::workspace::WorkspaceConfig;
use repobox_runtime_hosted::record::{HostedRecord, record_path, write_hosted_record};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let manifest = include_str!("fixtures/neura-workspace/repobox.workspace.yml");
    fs::write(dir.path().join("repobox.workspace.yml"), manifest).unwrap();
    let config = WorkspaceConfig::load(&dir.path().join("repobox.workspace.yml")).unwrap();
    let paths = paths(dir.path());
    let mut record =
        HostedRecord::reservation_for("daytona", "sandbox", config.workspace.id, "demo");
    record.sandbox_id = Some("sandbox-fixture".into());
    record.boot_command_id = Some("boot-1".into());
    write_hosted_record(
        &record_path(&paths, "daytona", config.workspace.id, "demo", "launch"),
        &record,
    )
    .unwrap();
    let fake = dir.path().join("sidecar");
    fs::write(&fake,r"#!/usr/bin/env python3
import sys,json,pathlib,hashlib
r=json.load(sys.stdin); v=sys.argv[1]; root=pathlib.Path(__file__).parent
with (root/'calls').open('a') as log:log.write(v+'\n')
def load():return json.loads((root/'remote.json').read_text())
def save(m):(root/'remote.json').write_text(json.dumps(m))
if v=='poll':d={'repobox_state':'running'}
elif v=='browser_open':d={'session_id':r['session_id'],'preset':r['preset'],'remote_session_id':'owned-session','remote_command_id':'owned-command'}
elif v=='browser_close':d={'status':'closed'}
elif v=='browser_fetch':pathlib.Path(r['destination']).write_bytes(b'captured');d={'downloaded':True}
elif v=='browser_request':
 q=r['request'];method=q['method']
 if method=='status':
  m=load() if (root/'remote.json').exists() else {}
  d={'active_run_id':m.get('id') if m.get('status')=='recording' else None,'recording':m.get('status')=='recording'}
 elif method=='action':d={'action':q['args'][0],'completed':True,'recording':True}
 elif method=='record.start':
  d={'schema_version':1,'id':q['run_id'],'session_id':r['session_id'],'status':'recording','preset':'phone','artifacts':[]};save(d)
 elif method=='record.screenshot':
  d=load();d['artifacts']=[{'id':'image-1','kind':'image','filename':'screenshot-1.png','sha256':hashlib.sha256(b'captured').hexdigest(),'bytes':8,'width':1170,'height':2532}];save(d)
 elif method=='record.stop':d=load();d['status']='incomplete' if (root/'dead').exists() else 'complete';save(d)
 else:raise RuntimeError('unexpected method')
else:raise RuntimeError('unexpected sidecar verb')
print(json.dumps({'ok':True,'event':'result','data':d}))
").unwrap();
    fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}
fn paths(root: &Path) -> RepoboxPaths {
    #[cfg(target_os = "macos")]
    let state = root.join("home/Library/Application Support/dev.abhirupghosh.repobox");
    #[cfg(not(target_os = "macos"))]
    let state = root.join("state/repobox");
    RepoboxPaths {
        config_dir: root.join("config/repobox"),
        state_dir: state,
        cache_dir: root.join("cache/repobox"),
    }
}
fn command(root: &Path) -> Command {
    let mut cmd = Command::cargo_bin("repobox").unwrap();
    cmd.current_dir(root)
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env("DAYTONA_API_KEY", "test-only")
        .env("REPOBOX_DAYTONA_SIDECAR", root.join("sidecar"));
    cmd
}
fn run(root: &Path, args: &[&str]) -> Value {
    let out = command(root)
        .args(["--json", "--no-input"])
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out).unwrap();
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        return value["data"].clone();
    }
    let row: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(row["event"], "result");
    row["data"].clone()
}
#[test]
fn separate_cli_calls_preserve_session_and_download_verified_run() {
    let dir = fixture();
    let root = dir.path();
    let session = run(
        root,
        &["browser", "open", "--preset", "phone", "-e", "demo"],
    );
    let id = session["id"].as_str().unwrap();
    assert!(session["undo_command"].as_str().unwrap().contains(id));
    let capture = run(root, &["evidence", "start", "--session", id]);
    let run_id = capture["id"].as_str().unwrap();
    let before = run(root, &["evidence", "list"]).as_array().unwrap().len();
    command(root)
        .args(["evidence", "start", "--session", id, "--json"])
        .assert()
        .code(5);
    assert_eq!(
        run(root, &["evidence", "list"]).as_array().unwrap().len(),
        before,
        "rejected starts must not leave orphan intents"
    );
    let action = run(
        root,
        &[
            "browser",
            "exec",
            id,
            "--json",
            "--",
            "click",
            "role=button[name=Save]",
        ],
    );
    assert_eq!(action["recording"], true);
    run(root, &["evidence", "screenshot", run_id]);
    command(root)
        .args(["browser", "close", id, "--json"])
        .assert()
        .code(5);
    let sealed = run(root, &["evidence", "stop", run_id]);
    assert_eq!(sealed["downloaded"], true);
    let image = PathBuf::from(
        sealed["local_artifacts"]["screenshot-1.png"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(fs::read(&image).unwrap(), b"captured");
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    let fetches = calls.matches("browser_fetch").count();
    run(root, &["evidence", "stop", run_id]);
    assert_eq!(
        fs::read_to_string(root.join("calls"))
            .unwrap()
            .matches("browser_fetch")
            .count(),
        fetches
    );
    run(root, &["evidence", "view", "latest", "--exit-status"]);
    run(root, &["browser", "close", id]);
    assert_eq!(
        run(root, &["browser", "status", "latest"])["status"],
        "closed"
    );
}
#[test]
fn dry_run_never_contacts_daytona_or_creates_session() {
    let dir = fixture();
    let result = run(dir.path(), &["browser", "open", "-e", "demo", "--dry-run"]);
    assert_eq!(result["mutated"], false);
    assert!(!dir.path().join("calls").exists());
    assert!(
        run(dir.path(), &["browser", "list"])
            .as_array()
            .unwrap()
            .is_empty()
    );
}
#[test]
fn machine_skill_needs_no_workspace_and_usage_lists_presets() {
    let dir = tempfile::tempdir().unwrap();
    let skill = run(dir.path(), &["browser", "skill"]);
    assert!(
        skill["content"]
            .as_str()
            .unwrap()
            .contains("evidence publish")
    );
    command(dir.path())
        .args(["browser", "open", "--preset", "ipad", "--json"])
        .assert()
        .code(2);
}
#[test]
fn secrets_on_stdin_are_not_returned_in_action_receipt() {
    let dir = fixture();
    let session = run(dir.path(), &["browser", "open", "-e", "demo"]);
    let id = session["id"].as_str().unwrap();
    let output = command(dir.path())
        .args([
            "browser",
            "exec",
            id,
            "--stdin",
            "--json",
            "--",
            "fill",
            "label=Password",
        ])
        .write_stdin("private-secret\n")
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-secret"));
}

#[test]
fn stale_application_boot_blocks_actions_but_allows_incomplete_evidence_recovery() {
    let dir = fixture();
    let root = dir.path();
    let opened = run(root, &["browser", "open", "-e", "demo"]);
    let session = opened["id"].as_str().unwrap();
    let started = run(root, &["evidence", "start", "--session", session]);
    let id = started["id"].as_str().unwrap();
    run(root, &["evidence", "screenshot", id]);
    let config = WorkspaceConfig::load(&root.join("repobox.workspace.yml")).unwrap();
    let path = record_path(
        &paths(root),
        "daytona",
        config.workspace.id,
        "demo",
        "launch",
    );
    let mut record: HostedRecord = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record.boot_command_id = Some("new-boot".into());
    write_hosted_record(&path, &record).unwrap();
    fs::write(root.join("dead"), b"dead worker").unwrap();
    command(root)
        .args([
            "browser", "exec", session, "--json", "--", "click", "button",
        ])
        .assert()
        .code(5);
    command(root)
        .args(["evidence", "stop", id, "--json"])
        .assert()
        .code(1);
    let recovered = run(root, &["evidence", "view", id]);
    assert_eq!(recovered["manifest"]["status"], "incomplete");
    assert_eq!(recovered["downloaded"], true);
    assert!(
        Path::new(
            recovered["local_artifacts"]["screenshot-1.png"]
                .as_str()
                .unwrap()
        )
        .is_file()
    );
    run(root, &["browser", "close", session]);
}
