//! `visdom remote start` against a stand-in Orchestrator: a bundle without a
//! conversation, the chat created in the fixed folder, and nothing sent
//! when it may not ask, at the process level.

mod common;

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use common::handoff::{checkout_under, routes, AGENTS, CREATE, PROJECTS, UPLOAD};
use common::http::{jwt, MockServer};
use common::{stderr, stdout, Sandbox};
use tempfile::TempDir;

const CHAT: &str = "0194aaaa-1111-7000-8000-000000000002";

/// The token of a login the Orchestrator takes, whose user name is an
/// email.
fn token() -> String {
    jwt(serde_json::json!({
        "aud": ["control-plane", "orchestrator"],
        "preferred_username": "Jan.Kowalski@example.com",
        "email": "jan.kowalski@example.com",
        "sub": "0f1e2d3c",
    }))
}

/// Under the build's own temporary folder; where it is does not matter here:
/// the session's folder is not the local path.
fn checkout() -> TempDir {
    checkout_under(Path::new(env!("CARGO_TARGET_TMPDIR")), "Start-Repo-")
}

fn orchestrator() -> MockServer {
    orchestrator_with(|_| {})
}

/// [`orchestrator`], running `before` with each request's route before it
/// is answered.
fn orchestrator_with(before: impl FnMut(&str) + Send + 'static) -> MockServer {
    let create = format!(r#"{{"id":"{CHAT}","title":"t"}}"#);
    MockServer::start_with(&routes(&create), before)
}

/// `visdom remote start <args>` in `cwd`, logged in for the Orchestrator at
/// `server`, with a Claude Code folder holding nothing.
fn start(sb: &Sandbox, server: &MockServer, cwd: &Path, args: &[&str]) -> Command {
    sb.log_in("https://cp.example.com", &token());
    let mut cmd = sb.visdom(cwd);
    cmd.args(["remote", "start"])
        .args(args)
        .env("VISDOM_ORCHESTRATOR_URL", &server.url)
        .env("CLAUDE_CONFIG_DIR", sb.home.path().join("claude-config"));
    cmd
}

#[test]
fn a_login_of_another_account_made_meanwhile_sends_nothing() {
    // With a `sub`, or with only the user name the folder is named after.
    login_changed_meanwhile(
        &token(),
        serde_json::json!({
            "aud": ["orchestrator"], "preferred_username": "anna", "sub": "9a8b7c6d",
        }),
    );
    login_changed_meanwhile(
        &jwt(serde_json::json!({"aud": ["orchestrator"], "preferred_username": "jan"})),
        serde_json::json!({"aud": ["orchestrator"], "preferred_username": "anna"}),
    );
}

/// `visdom remote start` as `began`; another account, whose token claims
/// `other`, logs in on the same instance while the agent is looked up.
fn login_changed_meanwhile(began: &str, other: serde_json::Value) {
    let sb = Sandbox::new();
    let repo = checkout();
    let other = jwt(other);
    let saved = sb.config_root().join("visdom/credentials.json");
    sb.log_in("https://cp.example.com", &other);
    let login = fs::read_to_string(&saved).unwrap();
    let server = orchestrator_with(move |route| {
        if route == AGENTS {
            fs::write(&saved, &login).unwrap();
        }
    });
    let mut start = start(&sb, &server, repo.path(), &["--yes"]);
    sb.log_in("https://cp.example.com", began);
    let out = start.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("another account"), "{}", stderr(&out));
    assert_eq!(server.routes(), [PROJECTS, AGENTS]);
}

#[test]
fn remote_start_yes_sends_the_checkout_without_a_conversation_into_the_fixed_folder() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let folder = root.file_name().unwrap().to_string_lossy().to_lowercase();
    let workdir = format!("/jan.kowalski/default/alpha/{folder}");
    let server = orchestrator();

    let output = start(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
    let requests = server.requests();

    // The checkout, uncommitted and untracked work included; no transcript.
    let entries = requests[2].uploaded();
    let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
    for name in [
        "manifest.json",
        "git/repo.bundle",
        "git/worktree.patch",
        "git/untracked.tar",
    ] {
        assert!(names.contains(&name), "{name} in {names:?}");
    }
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("claude/") && *n != "claude"),
        "{names:?}"
    );
    let manifest = &entries
        .iter()
        .find(|(n, _)| n == "manifest.json")
        .unwrap()
        .1;
    let manifest: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    assert!(manifest.get("claude").is_none(), "{manifest}");
    assert_eq!(manifest["git"]["branch"], "main");

    // The chat runs in the fixed folder, titled after the repository and
    // branch.
    let body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
    let name = root.file_name().unwrap().to_string_lossy();
    assert_eq!(
        body,
        serde_json::json!({
            "agent_id": "A1",
            "agent_version": 3,
            "title": format!("{name} on main"),
            "visibility": "private",
            "interactive": true,
            "handoff": {"attachment_id": "ATT1", "workdir": workdir},
        })
    );

    let err = stderr(&output);
    for shown in [
        "Start a session on",
        "project alpha",
        "agent coder v3",
        "branch main",
        "lib.rs",
        "notes.txt",
        &format!("{workdir} (in the remote session)"),
    ] {
        assert!(err.contains(shown), "{shown:?} in {err}");
    }
    assert!(!err.contains("transcript"), "{err}");
    let out = stdout(&output);
    assert!(
        out.contains(&format!("{}/orchestrator/operate/chats/{CHAT}", server.url))
            && out.contains(&format!("visdom remote attach {CHAT}")),
        "{out}"
    );
}

#[test]
fn what_is_edited_while_the_orchestrator_is_asked_is_what_remote_start_sends() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    // Claude Code, still at work, edits a tracked and an untracked file
    // while the project is being looked up.
    let edited = root.clone();
    let server = orchestrator_with(move |route| {
        if route == PROJECTS {
            fs::write(edited.join("lib.rs"), "fn a() { c() }\n").unwrap();
            fs::write(edited.join("notes.txt"), "to do, and done\n").unwrap();
        }
    });

    let output = start(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
    let entries = server.requests()[2].uploaded();
    let entry = |name: &str| {
        entries
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .1
            .clone()
    };
    // Both as they are after the edits: one state of the checkout.
    let patch = String::from_utf8(entry("git/worktree.patch")).unwrap();
    assert!(patch.contains("+fn a() { c() }\n"), "{patch}");
    let untracked = entry("git/untracked.tar");
    let mut inner = tar::Archive::new(untracked.as_slice());
    let mut notes = inner.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(notes.path().unwrap().to_string_lossy(), "notes.txt");
    let mut text = String::new();
    notes.read_to_string(&mut text).unwrap();
    assert_eq!(text, "to do, and done\n");
}

#[test]
fn remote_start_without_a_terminal_needs_yes_and_sends_nothing() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let server = orchestrator();

    let output = start(&sb, &server, &root, &[]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote start: ") && err.contains("--yes"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
    assert_eq!(stdout(&output), "");
}

#[test]
fn remote_start_attach_without_a_terminal_is_a_usage_error_before_anything_is_sent() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let server = orchestrator();

    let output = start(&sb, &server, &root, &["--yes", "--attach"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("terminal"), "{}", stderr(&output));
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn remote_start_for_a_user_named_like_a_reserved_root_says_why_and_sends_nothing() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let server = orchestrator();
    let mut cmd = start(&sb, &server, &root, &["--yes"]);
    sb.log_in(
        "https://cp.example.com",
        &jwt(serde_json::json!({"aud": "orchestrator", "preferred_username": "tmp"})),
    );

    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote start: ")
            && err.contains("/tmp/default/alpha/")
            && err.contains("reserves"),
        "{err}"
    );
    // Asked which project and agent, nothing uploaded or created.
    assert_eq!(server.routes(), [PROJECTS, AGENTS]);
}
