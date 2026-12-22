//! VIS-1621 end to end: a user-level default (`project switch --user`,
//! `repo switch --user`) attributes nothing unless the machine is marked as
//! given over to Visdom (`TRACEVAULT_MACHINE_WIDE_DEFAULTS=1`).
//!
//! The case this pins is a developer's machine with a stored default and a
//! session in a directory that has nothing to do with Visdom — no git, no
//! `.visdom/`, no session binding. It used to be sent, content and all, under
//! the default project. Runs the real `tracevault stream` hook binary against
//! a raw-TCP mock server; everything the hook reads is isolated to a tempdir.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const PROJECT_ID: &str = "11111111-1111-4111-8111-111111111111";
const REPO_ID: &str = "22222222-2222-4222-8222-222222222222";
const SESSION_ID: &str = "vis1621-private-session";
const MARKER: &str = "TRACEVAULT_MACHINE_WIDE_DEFAULTS";

/// Answer every connection within `wait` with `200 accepted`, reporting each
/// request line.
fn spawn_server(wait: Duration) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let _ = tx.send(request_line.trim_end().to_string());
            let body =
                serde_json::to_string(&tracevault_protocol::streaming::StreamEventResponse {
                    session_db_id: uuid::Uuid::nil(),
                    event_db_id: Some(uuid::Uuid::nil()),
                    status: "accepted".to_string(),
                })
                .unwrap();
            let mut stream = reader.into_inner();
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), rx)
}

/// A private directory (no git, no `.visdom/`), a transcript, and isolated
/// home/config/state dirs.
struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    private: PathBuf,
    transcript: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let private = tmp.path().join("private-project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, "{\"n\":1}\n").unwrap();
        Fixture {
            _tmp: tmp,
            home,
            state,
            private,
            transcript,
        }
    }

    /// What `dirs::config_dir()` is for this home: macOS has its own and
    /// ignores `XDG_CONFIG_HOME`.
    fn config_root(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home.join("Library").join("Application Support")
        } else {
            self.home.join(".config")
        }
    }

    fn user_dir(&self) -> PathBuf {
        self.config_root().join("visdom")
    }

    /// What `project switch --user` leaves behind.
    fn store_default_project(&self) {
        std::fs::create_dir_all(self.user_dir()).unwrap();
        std::fs::write(
            self.user_dir().join("user_project.toml"),
            format!(
                "project_id = \"{PROJECT_ID}\"\nproject_name = \"payments\"\nupdated_at = \"\"\n"
            ),
        )
        .unwrap();
    }

    /// What `repo switch --user` leaves behind.
    fn store_default_repo(&self) {
        std::fs::create_dir_all(self.user_dir()).unwrap();
        std::fs::write(
            self.user_dir().join("default_repo.toml"),
            format!("repo_id = \"{REPO_ID}\"\nupdated_at = \"\"\n"),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str], marker: Option<&str>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tracevault"));
        cmd.args(args)
            .current_dir(&self.private)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", &self.state)
            .env_remove("TRACEVAULT_SERVER_URL")
            .env_remove("TRACEVAULT_API_KEY")
            .env_remove("TRACEVAULT_SESSION_ID")
            .env_remove("AMP_CURRENT_THREAD_ID")
            .env_remove("TRACEVAULT_PROJECT")
            .env_remove("TRACEVAULT_PROJECT_ATTRIBUTION")
            .env_remove(MARKER);
        if let Some(value) = marker {
            cmd.env(MARKER, value);
        }
        cmd
    }

    /// Run the stream hook for one event in the private directory; returns
    /// the request lines the server saw.
    fn run_hook(&self, marker: Option<&str>) -> Vec<String> {
        let (base, rx) = spawn_server(Duration::from_secs(20));
        let event = serde_json::json!({
            "session_id": SESSION_ID,
            "transcript_path": self.transcript.to_string_lossy(),
            "cwd": self.private.to_string_lossy(),
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
        });
        let mut child = self
            .command(
                &[
                    "stream",
                    "--event",
                    "post-tool-use",
                    "--agent",
                    "claude-code",
                ],
                marker,
            )
            .env("TRACEVAULT_SERVER_URL", &base)
            .env("TRACEVAULT_API_KEY", "tvk_test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to run the tracevault binary");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(event.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "the hook never fails; stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The hook has exited: every request it made is already answered.
        rx.try_iter().collect()
    }

    fn run(&self, args: &[&str], marker: Option<&str>) -> (bool, String, String) {
        let out = self
            .command(args, marker)
            .output()
            .expect("failed to run the tracevault binary");
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[test]
fn a_stored_default_project_sends_nothing_on_an_unmarked_machine() {
    let fx = Fixture::new();
    fx.store_default_project();
    for marker in [None, Some("0"), Some("")] {
        let requests = fx.run_hook(marker);
        assert!(
            requests.is_empty(),
            "marker {marker:?}: a private directory must send nothing: {requests:?}"
        );
    }
    // Nothing was queued for later either.
    let leftovers: Vec<_> = walk(&fx.private)
        .into_iter()
        .chain(walk(&fx.state))
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("pending"))
        })
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_stored_default_repo_sends_nothing_on_an_unmarked_machine() {
    let fx = Fixture::new();
    fx.store_default_repo();
    let requests = fx.run_hook(None);
    assert!(requests.is_empty(), "{requests:?}");
}

#[test]
fn a_marked_machine_records_under_the_default_project() {
    let fx = Fixture::new();
    fx.store_default_project();
    let requests = fx.run_hook(Some("1"));
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].contains(PROJECT_ID),
        "sent project-scoped under the default: {requests:?}"
    );
}

#[test]
fn a_marked_machine_records_under_the_default_repo() {
    let fx = Fixture::new();
    fx.store_default_repo();
    let requests = fx.run_hook(Some("1"));
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].contains(REPO_ID), "{requests:?}");
}

#[test]
fn status_says_a_stored_default_is_not_used_and_reset_removes_it() {
    let fx = Fixture::new();
    fx.store_default_project();
    fx.store_default_repo();
    // The file an earlier release kept the default in comes back otherwise.
    let legacy = fx.config_root().join("tracevault");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::copy(
        fx.user_dir().join("user_project.toml"),
        legacy.join("user_project.toml"),
    )
    .unwrap();

    let (_, stdout, stderr) = fx.run(&["project", "status", "--session-id", SESSION_ID], None);
    let said = format!("{stdout}{stderr}");
    assert!(said.contains("recording: nothing"), "{said}");
    assert!(said.contains("project payments"), "{said}");
    assert!(said.contains("stored but not used"), "{said}");
    assert!(said.contains("project reset --user"), "{said}");

    // Either status names both: a stored repo default explains "recording
    // nothing" as much as a stored project default does.
    assert!(said.contains(REPO_ID), "{said}");
    assert!(said.contains("repo reset --user"), "{said}");

    let (_, stdout, stderr) = fx.run(&["repo", "status", "--session-id", SESSION_ID], None);
    let said = format!("{stdout}{stderr}");
    assert!(said.contains(REPO_ID), "{said}");
    assert!(said.contains("repo reset --user"), "{said}");
    assert!(said.contains("project reset --user"), "{said}");

    // On a marked machine the default is simply the binding: no note.
    let (_, stdout, stderr) = fx.run(
        &["project", "status", "--session-id", SESSION_ID],
        Some("1"),
    );
    let said = format!("{stdout}{stderr}");
    assert!(said.contains("payments via user default"), "{said}");
    assert!(!said.contains("stored but not used"), "{said}");

    // `clear` is `reset` under the name the remedy is usually asked for.
    let (ok, _, stderr) = fx.run(&["project", "clear", "--user"], None);
    assert!(ok, "{stderr}");
    assert!(!fx.user_dir().join("user_project.toml").exists());
    assert!(!legacy.join("user_project.toml").exists());
    // The project default is gone; the repo default is still reported.
    let (_, stdout, stderr) = fx.run(&["project", "status", "--session-id", SESSION_ID], None);
    let said = format!("{stdout}{stderr}");
    assert!(!said.contains("project payments"), "{said}");
    assert!(said.contains("repo reset --user"), "{said}");

    let (ok, _, stderr) = fx.run(&["repo", "reset", "--user"], None);
    assert!(ok, "{stderr}");
    let (_, stdout, stderr) = fx.run(&["project", "status", "--session-id", SESSION_ID], None);
    assert!(
        !format!("{stdout}{stderr}").contains("stored but not used"),
        "{stdout}{stderr}"
    );
}

#[test]
fn switch_without_a_session_changes_nothing() {
    let fx = Fixture::new();
    for args in [["project", "switch", "payments"], ["repo", "switch", "."]] {
        let (ok, stdout, stderr) = fx.run(&args, None);
        assert!(
            !ok,
            "{args:?} must fail without a session: {stdout}{stderr}"
        );
        assert!(stderr.contains("no session to bind"), "{stderr}");
        assert!(stderr.contains("--user"), "{stderr}");
    }
    assert!(!fx.user_dir().join("user_project.toml").exists());
    assert!(!fx.user_dir().join("default_repo.toml").exists());
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
