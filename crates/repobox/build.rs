use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

fn main() {
    let package = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    emit_git_reruns(&manifest_dir);

    let revision = git_revision(&manifest_dir);
    let display = match revision.as_deref() {
        Some(revision) if !revision.is_empty() => format!("{package} ({revision})"),
        _ => package,
    };
    println!("cargo:rustc-env=REPOBOX_VERSION={display}");
    println!(
        "cargo:rustc-env=REPOBOX_GIT_SHA={}",
        revision.as_deref().unwrap_or("")
    );
}

fn emit_git_reruns(manifest_dir: &str) {
    let Some(git_dir) = git_stdout(manifest_dir, &["rev-parse", "--absolute-git-dir"]) else {
        return;
    };
    let head = Path::new(&git_dir).join("HEAD");
    println!("cargo:rerun-if-changed={}", head.display());
    let Ok(contents) = fs::read_to_string(&head) else {
        return;
    };
    let Some(reference) = contents.strip_prefix("ref: ") else {
        return;
    };
    let reference = reference.trim();
    let worktree_ref = Path::new(&git_dir).join(reference);
    if worktree_ref.exists() {
        println!("cargo:rerun-if-changed={}", worktree_ref.display());
        return;
    }
    let Some(common_dir) = git_stdout(manifest_dir, &["rev-parse", "--git-common-dir"]) else {
        return;
    };
    let common_dir = PathBuf::from(&common_dir);
    let common_dir = if common_dir.is_absolute() {
        common_dir
    } else {
        Path::new(manifest_dir).join(common_dir)
    };
    let common_ref = common_dir.join(reference);
    if common_ref.exists() {
        println!("cargo:rerun-if-changed={}", common_ref.display());
    }
}

fn git_revision(manifest_dir: &str) -> Option<String> {
    let sha = git_stdout(manifest_dir, &["rev-parse", "--short=12", "HEAD"])?;
    if sha.is_empty() || !sha.chars().all(|character| character.is_ascii_hexdigit()) {
        return None;
    }
    let dirty = Command::new("git")
        .args([
            "-C",
            manifest_dir,
            "status",
            "--porcelain",
            "--untracked-files=no",
        ])
        .output()
        .ok()
        .is_some_and(|output| output.status.success() && !output.stdout.is_empty());
    if dirty {
        Some(format!("{sha}-dirty"))
    } else {
        Some(sha)
    }
}

fn git_stdout(manifest_dir: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(["-C", manifest_dir])
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}
