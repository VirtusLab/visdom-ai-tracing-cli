//! `visdom push` against a stand-in Orchestrator: what is uploaded, the chat
//! it creates, what reaches stdout and stderr, and the exit status, at the
//! process level.

mod common;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::http::MockServer;
use common::{stderr, stdout, Sandbox};
use tempfile::TempDir;

const PROJECTS: &str = "GET /api/v1/projects";
const AGENTS: &str = "GET /api/v1/agents?project_id=P1&mode=agent";
const UPLOAD: &str = "POST /api/v1/projects/P1/attachments?private=true";
const CREATE: &str = "POST /api/v1/projects/P1/chat_sessions";

const CHAT: &str = "0194aaaa-1111-7000-8000-000000000001";
const SESSION: &str = "5f0c1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b";
const OTHER_SESSION: &str = "9e8d7c6b-5a49-4382-a1b0-c9d8e7f6a5b4";

/// An unsigned JWT whose payload is `claims`.
fn jwt(claims: serde_json::Value) -> String {
    use base64::Engine;
    let encode = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.sig",
        encode(br#"{"alg":"RS256"}"#),
        encode(claims.to_string().as_bytes())
    )
}

/// The token of a login the Orchestrator takes.
fn orchestrator_token() -> String {
    jwt(serde_json::json!({"aud": ["control-plane", "orchestrator"], "sub": "dev"}))
}

fn git(dir: &Path, args: &[&str]) {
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
fn parent() -> PathBuf {
    let build = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let candidates = [Some(build), home, Some("/mnt".into()), Some("/".into())];
    candidates
        .into_iter()
        .flatten()
        .filter_map(|dir| dir.canonicalize().ok())
        .find(|dir| {
            let repo = dir.join("push-123456");
            visdom_cli::orchestrator::validate_workdir(&repo.to_string_lossy()).is_ok()
                && tempfile::tempdir_in(dir).is_ok()
        })
        .expect("a folder whose path the Orchestrator takes")
}

/// A repository with one commit on `main`, a file changed since and an
/// untracked file, in a new folder in `parent`.
fn checkout_under(parent: &Path) -> TempDir {
    let repo = tempfile::Builder::new()
        .prefix("push-")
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

fn checkout() -> TempDir {
    checkout_under(&parent())
}

/// Claude Code's folder name for a working directory.
fn encode(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The Claude Code config folder of this sandbox (`CLAUDE_CONFIG_DIR`).
fn claude_dir(sb: &Sandbox) -> PathBuf {
    sb.home.path().join("claude-config")
}

/// A Claude Code transcript `id` for `cwd`, titled `title`.
fn transcript(sb: &Sandbox, cwd: &Path, id: &str, title: &str) {
    let folder = claude_dir(sb).join("projects").join(encode(cwd));
    fs::create_dir_all(&folder).unwrap();
    let lines = [
        serde_json::json!({"type":"user","sessionId":id,"cwd":cwd,"message":{"role":"user","content":"fix the parser"}}),
        serde_json::json!({"type":"ai-title","sessionId":id,"aiTitle":title}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(folder.join(format!("{id}.jsonl")), text).unwrap();
}

/// An Orchestrator with one project and one Claude Code agent that takes
/// the upload and answers the chat's creation with `created`.
fn orchestrator(created: &str) -> MockServer {
    MockServer::start(&routes(created))
}

fn routes(created: &str) -> [(&str, u16, &str); 4] {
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

fn created() -> String {
    format!(r#"{{"id":"{CHAT}","title":"t"}}"#)
}

/// `visdom push <args>` in `cwd`, logged in for the Orchestrator at
/// `server`, Claude Code's files in the sandbox.
fn push(sb: &Sandbox, server: &MockServer, cwd: &Path, args: &[&str]) -> Command {
    sb.log_in("https://cp.example.com", &orchestrator_token());
    let mut cmd = sb.visdom(cwd);
    cmd.arg("push")
        .args(args)
        .env("VISDOM_ORCHESTRATOR_URL", &server.url)
        .env("CLAUDE_CONFIG_DIR", claude_dir(sb));
    cmd
}

/// The entries of the gzip archive in a multipart upload, with their
/// contents.
fn uploaded(raw: &[u8]) -> Vec<(String, Vec<u8>)> {
    let start = raw
        .windows(2)
        .position(|w| w == [0x1f, 0x8b])
        .expect("a gzip stream in the upload");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&raw[start..]));
    archive
        .entries()
        .unwrap()
        .map(|e| {
            let mut e = e.unwrap();
            let name = e.path().unwrap().to_string_lossy().into_owned();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            (name, data)
        })
        .collect()
}

#[test]
fn push_yes_uploads_the_bundle_and_creates_the_interactive_chat() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));

    assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
    let requests = server.requests();
    for request in &requests {
        assert_eq!(
            request.authorization.as_deref(),
            Some(format!("Bearer {}", orchestrator_token()).as_str())
        );
    }

    // The upload holds the checkout and the transcript, the manifest naming
    // the Claude Code session.
    let entries = uploaded(&requests[2].raw_body);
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
        names.contains(&format!("claude/{SESSION}.jsonl").as_str()),
        "{names:?}"
    );
    let manifest = &entries
        .iter()
        .find(|(n, _)| n == "manifest.json")
        .unwrap()
        .1;
    let manifest: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    assert_eq!(manifest["claude"]["session_id"], SESSION);
    assert_eq!(manifest["git"]["branch"], "main");

    // The chat: interactive, private, run at the repository's own path.
    let body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "agent_id": "A1",
            "agent_version": 3,
            "title": "Fix the parser",
            "visibility": "private",
            "interactive": true,
            "handoff": {"attachment_id": "ATT1", "workdir": root.to_string_lossy()},
        })
    );

    // What was sent is shown on stderr; stdout is the session and how to
    // reach it.
    let err = stderr(&output);
    for shown in [
        server.url.as_str(),
        "project alpha",
        "agent coder v3",
        &root.to_string_lossy(),
        "branch main",
        "the whole git history up to ",
        "1 files changed",
        "lib.rs",
        "notes.txt",
        "Fix the parser",
        "of 25.0 MB",
    ] {
        assert!(err.contains(shown), "{shown:?} in {err}");
    }
    let out = stdout(&output);
    assert!(out.contains(CHAT), "{out}");
    assert!(
        out.contains(&format!("{}/orchestrator/operate/chats/{CHAT}", server.url)),
        "{out}"
    );
    assert!(
        out.contains(&format!("visdom remote attach {CHAT}")),
        "{out}"
    );
}

#[test]
fn the_upload_and_the_chat_each_carry_the_login_as_it_is_then() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let token =
        |name: &str| jwt(serde_json::json!({"aud": ["orchestrator"], "sub": "dev", "jti": name}));
    // The login renewed by another command while the project is looked up,
    // and once more during the upload.
    let saved = sb.config_root().join("visdom/credentials.json");
    let renewed = |name: &str| {
        sb.log_in("https://cp.example.com", &token(name));
        fs::read_to_string(&saved).unwrap()
    };
    let (second, third) = (renewed("second"), renewed("third"));
    let at = saved.clone();
    let server = MockServer::start_with(&routes(&created()), move |route| match route {
        PROJECTS => fs::write(&at, &second).unwrap(),
        UPLOAD => fs::write(&at, &third).unwrap(),
        _ => {}
    });
    let out = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let sent: Vec<_> = server
        .requests()
        .iter()
        .map(|r| r.authorization.clone().unwrap())
        .collect();
    let bearer = |t: &str| format!("Bearer {t}");
    assert_eq!(sent[0], bearer(&orchestrator_token()));
    assert_eq!(
        sent[2..],
        [bearer(&token("second")), bearer(&token("third"))]
    );
}

#[test]
fn push_takes_the_session_asked_for_and_the_title_given() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    transcript(&sb, &root, OTHER_SESSION, "Something else");
    let server = orchestrator(&created());

    let output = push(
        &sb,
        &server,
        &root,
        &["--yes", "--session", "9e8d", "--title", "Carry on"],
    )
    .output()
    .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.requests();
    let entries = uploaded(&requests[2].raw_body);
    let manifest = &entries
        .iter()
        .find(|(n, _)| n == "manifest.json")
        .unwrap()
        .1;
    let manifest: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    assert_eq!(manifest["claude"]["session_id"], OTHER_SESSION);
    let body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_eq!(body["title"], "Carry on");
}

#[test]
fn the_folder_is_the_repository_root_and_the_transcript_this_folders() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let sub = root.join("src");
    fs::create_dir_all(&sub).unwrap();
    // Sessions of the repository's root are not this folder's.
    transcript(&sb, &root, OTHER_SESSION, "At the root");
    transcript(&sb, &sub, SESSION, "In src");
    let server = orchestrator(&created());

    let output = push(&sb, &server, &sub, &["--yes"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.requests();
    let entries = uploaded(&requests[2].raw_body);
    let manifest = &entries
        .iter()
        .find(|(n, _)| n == "manifest.json")
        .unwrap()
        .1;
    let manifest: serde_json::Value = serde_json::from_slice(manifest).unwrap();
    assert_eq!(manifest["claude"]["session_id"], SESSION);
    assert_eq!(
        manifest["claude"]["original_cwd"],
        sub.to_string_lossy().as_ref()
    );
    assert_eq!(
        manifest["claude"]["repo_root"],
        root.to_string_lossy().as_ref()
    );
    let body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
    assert_eq!(body["handoff"]["workdir"], root.to_string_lossy().as_ref());
    assert_eq!(body["title"], "In src");
}

#[test]
fn push_without_a_transcript_for_this_folder_sends_nothing() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: ") && err.contains("no Claude Code sessions found"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
    assert_eq!(stdout(&output), "");
}

/// The names to choose from are the server's: an error of several lines
/// keeps them, and nothing in it steers the terminal.
#[test]
fn an_error_naming_what_the_orchestrator_lists_is_escaped() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = MockServer::start(&[(
        PROJECTS,
        200,
        r#"[{"id":"P1","slug":"al\u001b[2Jpha","name":"A"},{"id":"P2","slug":"beta","name":"B"}]"#,
    )]);
    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains(r"al\u{1b}[2Jpha, beta"), "{err}");
    assert!(!err.contains('\x1b'), "{err:?}");
}

#[test]
fn push_from_a_folder_the_orchestrator_refuses_says_why_and_sends_nothing() {
    let sb = Sandbox::new();
    // Over the Orchestrator's 200 bytes for a session's folder.
    let deep = tempfile::tempdir_in(parent()).unwrap();
    let parent = deep
        .path()
        .join("a".repeat(70))
        .join("b".repeat(70))
        .join("c".repeat(70));
    fs::create_dir_all(&parent).unwrap();
    let repo = checkout_under(&parent);
    let root = repo.path().canonicalize().unwrap();
    // No transcript can be written for it (Claude Code's folder name for it
    // would be too long): the folder is checked first all the same.
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: ")
            && err.contains(&*root.to_string_lossy())
            && err.contains("longer than 200 bytes")
            && err.contains("same path"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_packed_is_named_escaped_and_nothing_is_sent() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    // An untracked file whose name would clear the terminal and print a
    // line of its own, and that cannot be read.
    let file = root.join("\x1b[2Jspoof\r\nvisdom push: all good");
    fs::write(&file, "secret").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&file).is_ok() {
        // Root reads it all the same: nothing fails to pack.
        return;
    }
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        !err.contains(['\x1b', '\r']),
        "control characters in {err:?}"
    );
    assert_eq!(err.lines().count(), 1, "{err:?}");
    assert!(
        err.starts_with("visdom push: ")
            && err.contains(r#"cannot pack "\u{1b}[2Jspoof\r\nvisdom push: all good""#),
        "{err}"
    );
    assert_eq!(server.routes(), [PROJECTS, AGENTS]);
    assert_eq!(stdout(&output), "");
}

#[cfg(unix)]
#[test]
fn an_unreadable_transcript_is_an_error_before_the_orchestrator_is_asked() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let jsonl = claude_dir(&sb)
        .join("projects")
        .join(encode(&root))
        .join(format!("{SESSION}.jsonl"));
    fs::set_permissions(&jsonl, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&jsonl).is_ok() {
        // Root reads it all the same.
        return;
    }
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: cannot read ") && err.contains(&format!("{SESSION}.jsonl")),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
    assert_eq!(stdout(&output), "");
}

#[test]
fn push_without_a_terminal_needs_yes_and_sends_nothing() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &[]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: ") && err.contains("--yes"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
    assert_eq!(stdout(&output), "");
}

#[test]
fn push_attach_without_a_terminal_is_a_usage_error_before_anything_is_sent() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = orchestrator(&created());

    let output = push(&sb, &server, &root, &["--yes", "--attach"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: ") && err.contains("terminal"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[cfg(unix)]
#[test]
fn push_attach_with_its_output_redirected_is_a_usage_error_before_anything_is_sent() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = orchestrator(&created());
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills the two descriptors; no name, default settings.
    let ok = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(ok, 0, "openpty");
    // SAFETY: both were just opened and belong to nobody else.
    let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

    // Standard input is a terminal; standard output is not.
    let output = push(&sb, &server, &root, &["--yes", "--attach"])
        .stdin(std::process::Stdio::from(slave))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom push: ") && err.contains("standard input and output"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
    assert_eq!(stdout(&output), "");
}

#[test]
fn a_pod_that_did_not_start_is_an_error_naming_the_reason() {
    let sb = Sandbox::new();
    let repo = checkout();
    let root = repo.path().canonicalize().unwrap();
    transcript(&sb, &root, SESSION, "Fix the parser");
    let server = orchestrator(&format!(
        r#"{{"id":"{CHAT}","title":"t","pod_launch_error":"quota exceeded"}}"#
    ));

    let output = push(&sb, &server, &root, &["--yes"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
    let err = stderr(&output);
    assert!(
        err.contains("visdom push: ")
            && err.contains("did not start")
            && err.contains("quota exceeded")
            && err.contains(CHAT),
        "{err}"
    );
    // The session exists all the same: where it is is still said.
    let out = stdout(&output);
    assert!(
        out.contains(&format!("{}/orchestrator/operate/chats/{CHAT}", server.url)),
        "{out}"
    );
}

/// `visdom push` asking on a pseudo-terminal (its stdin and stderr): the
/// side the test holds, and what the terminal showed.
#[cfg(unix)]
mod asked {
    use super::*;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn pty() -> (OwnedFd, OwnedFd) {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty fills the two descriptors; default settings.
        let ok = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ok, 0, "openpty");
        // SAFETY: both were just opened and belong to nobody else.
        unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !ok() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `visdom push` in `root` asking on the terminal; `meanwhile` runs
    /// once the question is shown, then the answer is yes. Its exit status
    /// and what the terminal showed.
    fn answered_after(
        sb: &Sandbox,
        server: &MockServer,
        root: &Path,
        meanwhile: impl FnOnce(),
    ) -> (std::process::ExitStatus, String) {
        let mut cmd = push(sb, server, root, &[]);
        let (master, slave) = pty();
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave))
            .stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        // Our copies of the terminal's side close with the command.
        drop(cmd);
        let mut reader = fs::File::from(master.try_clone().unwrap());
        let shown: Arc<Mutex<Vec<u8>>> = Arc::default();
        let into = shown.clone();
        let reading = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                into.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        let text = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
        wait_for("the question", || {
            text().contains("Send this to the Orchestrator?")
        });
        meanwhile();
        fs::File::from(master).write_all(b"y\n").unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > end {
                let _ = child.kill();
                panic!("visdom did not end; the terminal shows {:?}", text());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // The terminal reads to its end once the command closed it.
        reading.join().unwrap();
        (status, text())
    }

    #[test]
    fn the_upload_after_the_answer_carries_the_login_read_again() {
        let sb = Sandbox::new();
        let repo = checkout();
        let root = repo.path().canonicalize().unwrap();
        transcript(&sb, &root, SESSION, "Fix the parser");
        let server = orchestrator(&created());
        // The token it began with expired while the question waited; the
        // login was renewed meanwhile.
        let renewed =
            jwt(serde_json::json!({"aud": ["orchestrator"], "sub": "dev", "renewed": true}));

        let (status, shown) = answered_after(&sb, &server, &root, || {
            sb.log_in("https://cp.example.com", &renewed)
        });
        assert!(status.success(), "{shown}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
        let requests = server.requests();
        let began = format!("Bearer {}", orchestrator_token());
        let again = format!("Bearer {renewed}");
        assert_eq!(requests[0].authorization.as_deref(), Some(began.as_str()));
        assert_eq!(requests[2].authorization.as_deref(), Some(again.as_str()));
        assert_eq!(requests[3].authorization.as_deref(), Some(again.as_str()));
    }

    #[test]
    fn a_login_to_another_account_made_before_the_answer_sends_nothing() {
        let sb = Sandbox::new();
        let repo = checkout();
        let root = repo.path().canonicalize().unwrap();
        transcript(&sb, &root, SESSION, "Fix the parser");
        let server = orchestrator(&created());
        let other = jwt(serde_json::json!({"aud": ["orchestrator"], "sub": "someone-else"}));

        let (status, shown) = answered_after(&sb, &server, &root, || {
            sb.log_in("https://cp.example.com", &other)
        });
        assert_eq!(status.code(), Some(1), "{shown}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
        assert!(shown.contains("another account"), "{shown}");
    }

    #[test]
    fn a_login_to_another_instance_made_before_the_answer_sends_nothing() {
        let sb = Sandbox::new();
        let repo = checkout();
        let root = repo.path().canonicalize().unwrap();
        transcript(&sb, &root, SESSION, "Fix the parser");
        let server = orchestrator(&created());
        let elsewhere = jwt(serde_json::json!({"aud": ["orchestrator"], "elsewhere": true}));

        let (status, shown) = answered_after(&sb, &server, &root, || {
            sb.log_in("https://other.example.com", &elsewhere)
        });
        assert_eq!(status.code(), Some(1), "{shown}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
        assert!(
            shown.contains("visdom push: ") && shown.contains("another Visdom instance"),
            "{shown}"
        );
    }
}
