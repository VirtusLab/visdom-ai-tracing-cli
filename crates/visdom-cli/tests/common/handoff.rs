//! What the tests of `visdom push` and `visdom remote start` share: a
//! checkout to hand over, and the stand-in Orchestrator's answers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

pub const PROJECTS: &str = "GET /api/v1/projects";
pub const AGENTS: &str = "GET /api/v1/agents?project_id=P1&mode=agent";
pub const UPLOAD: &str = "POST /api/v1/projects/P1/attachments?private=true";
pub const CREATE: &str = "POST /api/v1/projects/P1/chat_sessions";

pub fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=Dev", "-c", "user.email=dev@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A folder to make repositories in whose path the Orchestrator takes for a
/// session: it refuses `/tmp`, where Linux keeps temporary directories, and
/// more. The build's own temporary folder, unless the build itself is in
/// such a place.
pub fn parent() -> PathBuf {
    let build = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let candidates = [Some(build), home, Some("/mnt".into()), Some("/".into())];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|dir| dir.canonicalize().ok())
        .find(|dir| {
            let repo = dir.join("push-123456");
            visdom_cli::handoff::workdir::validate_workdir(&repo.to_string_lossy()).is_ok()
                && tempfile::tempdir_in(dir).is_ok()
        })
        .expect("a folder whose path the Orchestrator takes")
}

/// A repository with one commit on `main`, a file changed since and an
/// untracked file, in a new folder in `parent` whose name begins with
/// `prefix`.
pub fn checkout_under(parent: &Path, prefix: &str) -> TempDir {
    let repo = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(parent)
        .unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    fs::write(repo.path().join("lib.rs"), "fn a() {}\n").unwrap();
    git(repo.path(), &["add", "lib.rs"]);
    git(repo.path(), &["commit", "-q", "-m", "first"]);
    fs::write(repo.path().join("lib.rs"), "fn a() { b() }\n").unwrap();
    fs::write(repo.path().join("notes.txt"), "to do\n").unwrap();
    repo
}

/// One project with one Claude Code agent, the upload taken, and the chat's
/// creation answered with `created`.
pub fn routes(created: &str) -> [(&str, u16, &str); 4] {
    [
        (
            PROJECTS,
            200,
            r#"[{"id":"P1","slug":"alpha","name":"Alpha"}]"#,
        ),
        (
            AGENTS,
            200,
            r#"[{"id":"A1","name":"coder","version":3,"driver":"claude-code"}]"#,
        ),
        (
            UPLOAD,
            200,
            r#"{"kind":"file","storage_ref":"ATT1","filename":"handoff.tar.gz"}"#,
        ),
        (CREATE, 201, created),
    ]
}
