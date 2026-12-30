//! `visdom remote ps` and `visdom remote stop` against a stand-in
//! Orchestrator: what reaches stdout, what goes to the server, and the exit
//! status, at the process level.

mod common;

use common::http::MockServer;
use common::{stderr, stdout, Sandbox};

const LIST: &str = "GET /api/v1/chat_sessions/interactive";

const FIRST: &str = "0194aaaa-1111-7000-8000-000000000001";
const SECOND: &str = "0194aaaa-2222-7000-8000-000000000002";
const OTHER: &str = "0195ffff-3333-7000-8000-000000000003";

/// Two sessions whose ids share their first eight characters, and one
/// whose id does not: one running with a terminal attached, one whose pod
/// is still launching, one stopped.
const THREE_SESSIONS: &str = r#"[
  {"id":"0194aaaa-1111-7000-8000-000000000001","project_slug":"alpha","title":"fix the build","pod_state":"ready","terminal_attached":true,"created_at":"2026-12-08T10:00:00Z"},
  {"id":"0194aaaa-2222-7000-8000-000000000002","project_slug":"alpha","title":null,"pod_state":"launching","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"},
  {"id":"0195ffff-3333-7000-8000-000000000003","project_slug":"beta","title":"docs","pod_state":"absent","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"}
]"#;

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

/// `visdom remote <args>` logged in with `token`, the Orchestrator at
/// `orchestrator`.
fn remote_as(
    sb: &Sandbox,
    token: &str,
    orchestrator: &str,
    args: &[&str],
) -> std::process::Command {
    sb.log_in("https://cp.example.com", token);
    let mut cmd = sb.visdom(sb.repo.path());
    cmd.arg("remote")
        .args(args)
        .env("VISDOM_ORCHESTRATOR_URL", orchestrator);
    cmd
}

fn remote(sb: &Sandbox, server: &MockServer, args: &[&str]) -> std::process::Command {
    remote_as(sb, &orchestrator_token(), &server.url, args)
}

#[test]
fn ps_lists_the_sessions_as_a_table() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["ps"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    for column in ["ID", "PROJECT", "STATE", "ATTACHED", "AGE", "TITLE"] {
        assert!(lines[0].contains(column), "{text}");
    }
    // Short ids, as long as it takes to tell the sessions apart.
    assert!(lines[1].starts_with("0194aaaa-1 "), "{text}");
    assert!(lines[2].starts_with("0194aaaa-2 "), "{text}");
    assert!(lines[3].starts_with("0195ffff "), "{text}");
    assert!(!text.contains(FIRST), "{text}");
    for (line, words) in [
        (lines[1], ["alpha", "running", "yes", "fix the build"]),
        (lines[2], ["alpha", "starting", "no", "-"]),
        (lines[3], ["beta", "stopped", "no", "docs"]),
    ] {
        for word in words {
            assert!(line.contains(word), "{word} in {text}");
        }
    }
    let requests = server.requests();
    assert_eq!(server.routes(), [LIST]);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some(format!("Bearer {}", orchestrator_token()).as_str())
    );
}

#[test]
fn ps_json_prints_only_the_rows_as_json() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["ps", "--json"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let text = stdout(&output);
    assert!(text.ends_with("]\n"), "{text}");
    let rows: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["id"], FIRST);
    assert_eq!(rows[0]["project_slug"], "alpha");
    assert_eq!(rows[0]["title"], "fix the build");
    assert_eq!(rows[0]["state"], "running");
    assert_eq!(rows[0]["pod_state"], "ready");
    assert_eq!(rows[0]["terminal_attached"], true);
    assert_eq!(rows[0]["created_at"], "2026-12-08T10:00:00Z");
    assert_eq!(rows[1]["id"], SECOND);
    assert_eq!(rows[1]["state"], "starting");
    assert_eq!(rows[1]["title"], serde_json::Value::Null);
    assert_eq!(rows[2]["state"], "stopped");
}

/// A realm may issue tokens that live five minutes: one of those is taken as
/// it is, without the identity provider (which cannot be reached here) and
/// without a warning.
#[test]
fn a_five_minute_token_is_not_refreshed_for_a_listing() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let mut ps = remote(&sb, &server, &["ps"]);
    sb.log_in_for("https://cp.example.com", &orchestrator_token(), 290);
    let output = ps.output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

#[test]
fn ps_with_no_session_says_so_and_json_is_an_empty_list() {
    let server = MockServer::start(&[(LIST, 200, "[]")]);
    let sb = Sandbox::new();
    let text = remote(&sb, &server, &["ps"]).output().unwrap();
    assert!(text.status.success(), "{}", stderr(&text));
    assert_eq!(stdout(&text), "No remote sessions.\n");
    let json = remote(&sb, &server, &["ps", "--json"]).output().unwrap();
    assert!(json.status.success(), "{}", stderr(&json));
    assert_eq!(stdout(&json), "[]\n");
}

#[test]
fn ps_on_an_orchestrator_that_cannot_be_reached_says_so_once() {
    let sb = Sandbox::new();
    // Nothing listens on port 1.
    let started = std::time::Instant::now();
    let output = remote_as(&sb, &orchestrator_token(), "http://127.0.0.1:1", &["ps"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.starts_with("visdom remote ps: ") && err.contains("http://127.0.0.1:1"),
        "{err}"
    );
    // Why it cannot be reached, not reqwest's "error sending request".
    assert!(err.contains("refused"), "{err}");
    assert!(!err.contains("error sending request"), "{err}");
}

#[test]
fn ps_when_not_logged_in_says_how_to_log_in_and_not_to_use_an_api_key() {
    let sb = Sandbox::new();
    let output = sb
        .visdom(sb.repo.path())
        .args(["remote", "ps"])
        .env("VISDOM_ORCHESTRATOR_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote ps: ")
            && err.contains("not logged in")
            && err.contains("visdom login --server-url"),
        "{err}"
    );
    // The Orchestrator takes no API key, so none is suggested.
    assert!(!err.contains("API_KEY"), "{err}");
}

#[test]
fn stop_yes_completes_the_session_a_prefix_names() {
    let complete = format!("POST /api/v1/chat_sessions/{OTHER}/complete");
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS), (&complete, 200, "{}")]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", "0195", "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(server.routes(), [LIST.to_string(), complete]);
    assert!(stdout(&output).contains(OTHER), "{}", stdout(&output));
}

#[test]
fn stop_yes_on_a_full_id_asks_the_orchestrator_about_that_session_only() {
    let look = format!("GET /api/v1/chat_sessions/{FIRST}");
    let complete = format!("POST /api/v1/chat_sessions/{FIRST}/complete");
    let server = MockServer::start(&[
        (
            &look,
            200,
            r#"{"status":"Active","title":"fix the build","interactive":true}"#,
        ),
        (&complete, 200, "{}"),
    ]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", FIRST, "--yes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(server.routes(), [look, complete]);
}

#[test]
fn stop_on_a_full_id_that_is_not_active_names_its_status() {
    let look = format!("GET /api/v1/chat_sessions/{FIRST}");
    let server = MockServer::start(&[(
        &look,
        200,
        r#"{"status":"Completed","title":null,"interactive":true}"#,
    )]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", FIRST, "--yes"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote stop: ") && err.contains("not active (Completed)"),
        "{err}"
    );
    assert_eq!(server.routes(), [look]);
}

#[test]
fn stop_on_an_id_that_matches_nothing_names_the_active_sessions() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", "zz", "--yes"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.starts_with("visdom remote stop: "), "{err}");
    assert!(
        err.contains("\"zz\"")
            && err.contains("0194aaaa-1")
            && err.contains("0194aaaa-2")
            && err.contains("0195ffff"),
        "{err}"
    );
    assert_eq!(server.routes(), [LIST]);
}

#[test]
fn stop_on_an_ambiguous_prefix_names_the_matches() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", "0194", "--yes"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.contains("0194aaaa-1") && err.contains("0194aaaa-2") && !err.contains("0195ffff"),
        "{err}"
    );
    assert_eq!(server.routes(), [LIST]);
}

#[test]
fn stop_without_a_terminal_needs_yes() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["stop", "0195"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote stop: ") && err.contains("--yes"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn stop_on_a_blank_id_is_a_usage_error_and_asks_nothing() {
    let server = MockServer::start(&[(
        LIST,
        200,
        r#"[{"id":"0194aaaa-1111-7000-8000-000000000001","project_slug":"alpha","title":"only","pod_state":"ready","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"}]"#,
    )]);
    let sb = Sandbox::new();
    for blank in ["", "  "] {
        let output = remote(&sb, &server, &["stop", blank, "--yes"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        let err = stderr(&output);
        assert!(
            err.starts_with("visdom remote stop: ") && err.contains("id"),
            "{err}"
        );
    }
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn ps_shows_a_title_with_control_characters_escaped_on_its_own_row() {
    let server = MockServer::start(&[(
        LIST,
        200,
        r#"[{"id":"0194aaaa-1111-7000-8000-000000000001","project_slug":"alpha","title":"x\u001b[2J\r\n0195ffff  beta  running  yes  1m  forged","pod_state":"ready","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"}]"#,
    )]);
    let sb = Sandbox::new();
    let output = remote(&sb, &server, &["ps"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(!text.contains(['\x1b', '\r']), "{text:?}");
}

#[test]
fn what_the_orchestrator_answers_cannot_steer_the_terminal() {
    let sb = Sandbox::new();
    // A refusal's detail, one that forges a line of its own.
    let refused = r#"{"code":"c\u001b[2J","detail":"no\u001b[31m\r\nStopped remote session x."}"#;
    let server = MockServer::start(&[(LIST, 403, refused)]);
    let output = remote(&sb, &server, &["ps"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(!err.contains('\x1b') && !err.contains('\r'), "{err:?}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains(r"no\u{1b}[31m\r\nStopped"), "{err}");
    // A session's status.
    let route = format!("GET /api/v1/chat_sessions/{FIRST}");
    let chat = r#"{"status":"Do\u001b[2Jne\nx","title":null,"interactive":true}"#;
    let server = MockServer::start(&[(route.as_str(), 200, chat)]);
    let output = remote(&sb, &server, &["stop", FIRST, "--yes"])
        .output()
        .unwrap();
    let err = stderr(&output);
    assert!(err.contains("is not active"), "{err}");
    assert!(!err.contains('\x1b') && err.lines().count() == 1, "{err:?}");
    // A message of several lines keeps them.
    assert_eq!(
        visdom_cli::remote::printable_lines("a\x1b[2J\nb\tc\u{9b}"),
        "a\\u{1b}[2J\nb\\tc\\u{9b}"
    );
}

#[test]
fn an_api_key_is_refused_before_the_orchestrator_is_asked() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = sb
        .visdom(sb.repo.path())
        .args(["remote", "ps"])
        .env("VISDOM_API_KEY", "tvk_test")
        .env("VISDOM_SERVER_URL", "https://tracing.example.com")
        .env("VISDOM_ORCHESTRATOR_URL", &server.url)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote ps: ") && err.contains("API key"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn a_tracing_config_that_cannot_be_read_is_warned_about_once() {
    let sb = Sandbox::new();
    let config = sb.repo.path().join(".visdom/tracing.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "not = [toml").unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["remote", "ps"])
        .env("VISDOM_ORCHESTRATOR_URL", "http://127.0.0.1:1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert_eq!(err.matches("malformed tracing config").count(), 1, "{err}");
}

#[test]
fn an_api_key_without_a_tracing_server_is_refused_as_an_api_key() {
    // The key alone: no server URL to use it with. The Orchestrator would
    // not take it with one either, so setting VISDOM_SERVER_URL is not the
    // way out.
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let output = sb
        .visdom(sb.repo.path())
        .args(["remote", "ps"])
        .env("VISDOM_API_KEY", "tvk_test")
        .env("VISDOM_ORCHESTRATOR_URL", &server.url)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote ps: ")
            && err.contains("API key")
            && err.contains("unset VISDOM_API_KEY"),
        "{err}"
    );
    assert!(!err.contains("VISDOM_SERVER_URL"), "{err}");
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn a_login_without_the_orchestrators_audience_is_refused_before_it_is_asked() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    let token = jwt(serde_json::json!({"aud": ["ai-tracing", "control-plane"]}));
    let output = remote_as(&sb, &token, &server.url, &["stop", "0195", "--yes"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote stop: ")
            && err.contains("does not carry the Orchestrator's audience")
            && err.contains("ai-tracing, control-plane"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

#[test]
fn attach_without_a_terminal_is_a_usage_error_before_anything_is_sent() {
    let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
    let sb = Sandbox::new();
    // The sandbox's standard input is not a terminal.
    let output = remote(&sb, &server, &["attach", "0195"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(
        err.starts_with("visdom remote attach: ") && err.contains("needs a terminal"),
        "{err}"
    );
    assert!(server.routes().is_empty(), "{:?}", server.routes());
}

/// `visdom remote attach` on a terminal: a pseudo-terminal stands in for
/// the developer's, and a small WebSocket server for the Orchestrator.
#[cfg(unix)]
mod attach {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::{Child, ExitStatus, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tungstenite::handshake::server::{Request, Response};
    use tungstenite::{Message, WebSocket};

    /// The size of the stand-in terminal.
    const ROWS: u16 = 30;
    const COLS: u16 = 100;

    /// A pseudo-terminal of [`ROWS`] by [`COLS`]: (the side the test holds,
    /// the side `visdom` gets as its terminal).
    fn pty() -> (OwnedFd, OwnedFd) {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty fills the two descriptors; default settings.
        let ok = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                // A raw pointer: Linux takes `*const winsize`, macOS `*mut`.
                &raw mut size,
            )
        };
        assert_eq!(ok, 0, "openpty");
        // SAFETY: both were just opened and belong to nobody else.
        unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
    }

    /// Whether the terminal is in its usual, line-by-line mode.
    fn canonical(fd: &OwnedFd) -> bool {
        // SAFETY: tcgetattr fills the struct we pass.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd.as_raw_fd(), &mut t), 0);
            t.c_lflag & libc::ICANON != 0
        }
    }

    /// `visdom` running on the pseudo-terminal.
    struct OnTerminal {
        child: Child,
        master: std::fs::File,
        shown: Arc<Mutex<Vec<u8>>>,
    }

    impl OnTerminal {
        fn start(mut cmd: std::process::Command) -> OnTerminal {
            let (master, slave) = pty();
            cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave))
                .stderr(Stdio::piped());
            let child = cmd.spawn().unwrap();
            // Our copies of the terminal's side close with the command.
            drop(cmd);
            let mut reader = std::fs::File::from(master.try_clone().unwrap());
            let shown: Arc<Mutex<Vec<u8>>> = Arc::default();
            let into = shown.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = reader.read(&mut buf) {
                    into.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
            OnTerminal {
                child,
                master: std::fs::File::from(master),
                shown,
            }
        }

        fn shown(&self) -> String {
            String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
        }

        fn wait_until_shown(&self, text: &str) {
            wait_for(&format!("{text:?} on the terminal"), || {
                self.shown().contains(text)
            });
        }

        fn type_keys(&mut self, keys: &[u8]) {
            self.master.write_all(keys).unwrap();
        }

        fn canonical(&self) -> bool {
            canonical(&OwnedFd::from(self.master.try_clone().unwrap()))
        }

        /// Waits for `visdom` to end: its exit status and stderr.
        fn finish(mut self) -> (ExitStatus, String) {
            let end = Instant::now() + Duration::from_secs(30);
            let status = loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() > end {
                    let _ = self.child.kill();
                    panic!("visdom did not end; the terminal shows {:?}", self.shown());
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let mut err = String::new();
            self.child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            (status, err)
        }
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !ok() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A stand-in Orchestrator: the terminal relay of one session, run by
    /// `serve`, and `GET /api/v1/chat_sessions/{id}` answering `session`
    /// (a 404 when `None`). What reached it, in order, is in `seen`.
    struct Orchestrator {
        url: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Orchestrator {
        // The handshake callback's error type is tungstenite's, as big as it is.
        #[allow(clippy::result_large_err)]
        fn start(
            session: Option<&'static str>,
            serve: impl FnOnce(&mut WebSocket<TcpStream>, &Mutex<Vec<String>>) + Send + 'static,
        ) -> Orchestrator {
            Orchestrator::start_taking(session, None, serve)
        }

        /// [`Orchestrator::start`], its session lookup answering only a
        /// request with this token (a 401 for any other) when there is one.
        #[allow(clippy::result_large_err)]
        fn start_taking(
            session: Option<&'static str>,
            token: Option<String>,
            serve: impl FnOnce(&mut WebSocket<TcpStream>, &Mutex<Vec<String>>) + Send + 'static,
        ) -> Orchestrator {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let log = seen.clone();
            std::thread::spawn(move || {
                let mut serve = Some(serve);
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(20)))
                        .unwrap();
                    if first_line(&stream).contains("/terminal") {
                        let at = log.clone();
                        let Ok(mut ws) = tungstenite::accept_hdr(
                            stream,
                            move |request: &Request, response: Response| {
                                let auth = request
                                    .headers()
                                    .get("authorization")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("-")
                                    .to_owned();
                                at.lock()
                                    .unwrap()
                                    .push(format!("WS {} {auth}", request.uri().path()));
                                Ok(response)
                            },
                        ) else {
                            continue;
                        };
                        if let Some(serve) = serve.take() {
                            serve(&mut ws, &log);
                        }
                        let _ = ws.close(None);
                        let _ = ws.flush();
                        while ws.read().is_ok() {}
                    } else {
                        let head = read_head(&mut stream);
                        let line = head.lines().next().unwrap_or_default().to_owned();
                        let path = line.split(' ').take(2).collect::<Vec<_>>().join(" ");
                        log.lock().unwrap().push(path);
                        let taken = token.as_ref().is_none_or(|token| {
                            head.lines().any(|l| {
                                l.to_lowercase().starts_with("authorization:")
                                    && l.ends_with(&format!("Bearer {token}"))
                            })
                        });
                        let (status, body) = match session {
                            _ if !taken => ("401 Unauthorized", r#"{"code":"auth.invalid"}"#),
                            Some(body) => ("200 OK", body),
                            None => ("404 Not Found", r#"{"code":"chat_session.unknown"}"#),
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                }
            });
            Orchestrator { url, seen }
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// The request line of what came in, left unread.
    fn first_line(stream: &TcpStream) -> String {
        let mut buf = [0u8; 1024];
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let n = stream.peek(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
            if text.contains("\r\n") || n == buf.len() || Instant::now() > end {
                return text.lines().next().unwrap_or_default().to_owned();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut b).unwrap_or(0) == 1 {
            head.push(b[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    /// What the stand-in relay does on attach: notes the first frame (the
    /// terminal's size), says "hello from the pod", then notes every
    /// keystroke frame until the terminal closes.
    fn echoing(ws: &mut WebSocket<TcpStream>, seen: &Mutex<Vec<String>>) {
        if let Ok(Message::Text(size)) = ws.read() {
            seen.lock().unwrap().push(size.to_string());
        }
        ws.send(Message::Binary(b"hello from the pod".to_vec().into()))
            .unwrap();
        while let Ok(m) = ws.read() {
            match m {
                Message::Binary(keys) => seen
                    .lock()
                    .unwrap()
                    .push(format!("keys {}", String::from_utf8_lossy(&keys))),
                Message::Close(_) => {
                    seen.lock().unwrap().push("close".into());
                    return;
                }
                _ => {}
            }
        }
    }

    fn attach_to(sb: &Sandbox, orchestrator: &Orchestrator, args: &[&str]) -> OnTerminal {
        let mut full = vec!["attach"];
        full.extend_from_slice(args);
        OnTerminal::start(remote_as(
            sb,
            &orchestrator_token(),
            &orchestrator.url,
            &full,
        ))
    }

    #[test]
    fn attach_relays_the_terminal_until_ctrl_backslash() {
        let orchestrator = Orchestrator::start(None, echoing);
        let sb = Sandbox::new();
        let mut on = attach_to(&sb, &orchestrator, &[FIRST]);
        on.wait_until_shown("hello from the pod");
        assert!(!on.canonical(), "the terminal is raw while attached");
        on.type_keys(b"ls\r");
        wait_for("the keys at the pod", || {
            orchestrator.seen().contains(&"keys ls\r".to_string())
        });
        on.type_keys(b"\x1c");
        let canonical_after = OwnedFd::from(on.master.try_clone().unwrap());
        let (status, err) = on.finish();
        assert!(status.success(), "{err}");
        assert!(
            canonical(&canonical_after),
            "the terminal is back as it was"
        );
        assert!(
            err.contains(&format!("Detached; remote session {FIRST} keeps running"))
                && err.contains(&format!("visdom remote attach {FIRST}")),
            "{err}"
        );
        assert_eq!(
            orchestrator.seen(),
            [
                format!(
                    "WS /api/v1/chat_sessions/{FIRST}/terminal Bearer {}",
                    orchestrator_token()
                ),
                format!(r#"{{"resize":{{"rows":{ROWS},"cols":{COLS}}}}}"#),
                "keys ls\r".to_string(),
                "close".to_string(),
            ]
        );
    }

    #[test]
    fn the_detach_key_is_named_only_once_attached() {
        let orchestrator = Orchestrator::start(None, |_, _| {});
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        let (_, err) = on.finish();
        let (before, after) = err.split_once("Connected.").expect("connected");
        assert!(before.contains("Connecting to remote session"), "{err}");
        assert!(!before.contains("Ctrl-"), "{err}");
        assert!(after.starts_with(" Ctrl-\\ detaches."), "{err}");
    }

    #[test]
    fn attach_without_an_id_takes_the_only_active_session() {
        let only = r#"[{"id":"0195ffff-3333-7000-8000-000000000003","project_slug":"beta","title":"docs","pod_state":"ready","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"}]"#;
        // The list and the relay on one stand-in: the list is the "session".
        let orchestrator = Orchestrator::start(Some(only), echoing);
        let sb = Sandbox::new();
        let mut on = attach_to(&sb, &orchestrator, &[]);
        on.wait_until_shown("hello from the pod");
        on.type_keys(b"\x1c");
        let (status, err) = on.finish();
        assert!(status.success(), "{err}");
        let seen = orchestrator.seen();
        assert_eq!(seen[0], LIST);
        assert!(
            seen[1].starts_with(&format!("WS /api/v1/chat_sessions/{OTHER}/terminal")),
            "{seen:?}"
        );
    }

    #[test]
    fn attach_on_an_id_that_matches_nothing_names_the_active_sessions() {
        let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
        let sb = Sandbox::new();
        let on = OnTerminal::start(remote(&sb, &server, &["attach", "zz"]));
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(
            err.starts_with("visdom remote attach: ")
                && err.contains("\"zz\"")
                && err.contains("0194aaaa-1")
                && err.contains("0195ffff"),
            "{err}"
        );
        assert_eq!(server.routes(), [LIST]);
    }

    #[test]
    fn attach_without_an_id_among_several_names_them() {
        let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
        let sb = Sandbox::new();
        let on = OnTerminal::start(remote(&sb, &server, &["attach"]));
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(
            err.contains("3 remote sessions are active") && err.contains("say which one"),
            "{err}"
        );
    }

    #[test]
    fn a_refused_attach_says_why_and_leaves_the_terminal_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_head(&mut s);
            let body = r#"{"type":"about:blank","title":"Conflict","status":409,"detail":"status=Completed","code":"chat_session.not_active"}"#;
            // One write, as a server sends a small answer: tungstenite keeps
            // only the body that comes with the headers, and `write!` on a
            // socket can send them in separate segments.
            let answer = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/problem+json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(answer.as_bytes());
        });
        let sb = Sandbox::new();
        let on = OnTerminal::start(remote_as(
            &sb,
            &orchestrator_token(),
            &url,
            &["attach", FIRST],
        ));
        let terminal = OwnedFd::from(on.master.try_clone().unwrap());
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(canonical(&terminal), "the terminal was never made raw");
        assert!(!err.contains("Detached"), "{err}");
        assert!(
            err.contains(&format!(
                "visdom remote attach: remote session {FIRST} is not running (Completed)"
            )),
            "{err}"
        );
    }

    #[test]
    fn another_terminal_taking_over_is_said() {
        let orchestrator = Orchestrator::start(None, |ws, _| {
            let _ = ws.read();
            ws.send(Message::Text("detached: another terminal attached".into()))
                .unwrap();
        });
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        let (status, err) = on.finish();
        assert!(status.success(), "{err}");
        assert!(
            err.contains(&format!(
                "Detached: another terminal attached to remote session {FIRST}."
            )),
            "{err}"
        );
    }

    #[test]
    fn a_session_that_ended_is_said_when_the_relay_closes() {
        let orchestrator = Orchestrator::start(
            Some(r#"{"status":"Completed","title":"fix it"}"#),
            |ws, _| {
                let _ = ws.read();
            },
        );
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        let (status, err) = on.finish();
        assert!(status.success(), "{err}");
        assert!(
            err.contains(&format!("Remote session {FIRST} ended (Completed).")),
            "{err}"
        );
        assert_eq!(
            orchestrator.seen().last().unwrap(),
            &format!("GET /api/v1/chat_sessions/{FIRST}")
        );
    }

    #[test]
    fn a_relay_closed_while_the_session_runs_is_a_failure() {
        let orchestrator =
            Orchestrator::start(Some(r#"{"status":"Active","title":"fix it"}"#), |ws, _| {
                let _ = ws.read();
            });
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(
            err.contains("visdom remote attach: the Orchestrator closed the connection")
                && err.contains("attach again"),
            "{err}"
        );
    }

    /// A relay that hears the terminal's size, then waits for `close`
    /// before it closes.
    fn closing_on(
        close: std::sync::mpsc::Receiver<()>,
    ) -> impl FnOnce(&mut WebSocket<TcpStream>, &Mutex<Vec<String>>) + Send + 'static {
        move |ws, _| {
            let _ = ws.read();
            let _ = close.recv_timeout(Duration::from_secs(20));
        }
    }

    #[test]
    fn the_status_after_a_long_attach_is_asked_with_the_login_read_again() {
        // The token the attach began with expired while it lasted, and the
        // login was renewed meanwhile.
        let renewed =
            jwt(serde_json::json!({"aud": ["orchestrator"], "sub": "dev", "renewed": true}));
        let (close, closing) = std::sync::mpsc::channel();
        let orchestrator = Orchestrator::start_taking(
            Some(r#"{"status":"Completed","title":"fix it"}"#),
            Some(renewed.clone()),
            closing_on(closing),
        );
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        wait_for("the relay", || {
            orchestrator.seen().iter().any(|s| s.starts_with("WS "))
        });
        sb.log_in("https://cp.example.com", &renewed);
        close.send(()).unwrap();
        let (status, err) = on.finish();
        assert!(status.success(), "{err}");
        assert!(
            err.contains(&format!("Remote session {FIRST} ended (Completed).")),
            "{err}"
        );
    }

    #[test]
    fn a_login_to_another_instance_made_during_an_attach_is_not_sent_to_this_one() {
        // While attached, the developer logged in to another Visdom
        // instance in another terminal: its token is not this
        // Orchestrator's to see.
        let elsewhere = jwt(serde_json::json!({"aud": ["orchestrator"], "elsewhere": true}));
        let (close, closing) = std::sync::mpsc::channel();
        let orchestrator = Orchestrator::start_taking(
            Some(r#"{"status":"Completed","title":"fix it"}"#),
            Some(elsewhere.clone()),
            closing_on(closing),
        );
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        wait_for("the relay", || {
            orchestrator.seen().iter().any(|s| s.starts_with("WS "))
        });
        sb.log_in("https://other.example.com/", &elsewhere);
        close.send(()).unwrap();
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(
            !orchestrator
                .seen()
                .iter()
                .any(|s| s.starts_with("GET /api/v1/chat_sessions/")),
            "{:?}",
            orchestrator.seen()
        );
        assert!(
            err.contains("may still be running")
                && err.contains("its status could not be looked up")
                && err.contains("another Visdom instance")
                && err.contains("https://other.example.com")
                && err.contains("attach again"),
            "{err}"
        );
    }

    #[test]
    fn a_status_that_cannot_be_looked_up_after_the_relay_closed_says_why() {
        let (close, closing) = std::sync::mpsc::channel();
        let orchestrator = Orchestrator::start_taking(
            Some(r#"{"status":"Completed","title":"fix it"}"#),
            Some("another".into()),
            closing_on(closing),
        );
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        close.send(()).unwrap();
        let (status, err) = on.finish();
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(
            err.contains("may still be running")
                && err.contains("its status could not be looked up")
                && err.contains("answered 401")
                && err.contains("attach again"),
            "{err}"
        );
    }

    #[test]
    fn attach_with_its_output_redirected_is_a_usage_error_before_anything_is_sent() {
        let server = MockServer::start(&[(LIST, 200, THREE_SESSIONS)]);
        let sb = Sandbox::new();
        let (_master, slave) = pty();
        let output = remote(&sb, &server, &["attach", "0195"])
            .stdin(Stdio::from(slave))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert_eq!(stdout(&output), "", "nothing reaches the file");
        let err = stderr(&output);
        assert!(
            err.starts_with("visdom remote attach: ")
                && err.contains("needs a terminal")
                && err.contains("standard input and output"),
            "{err}"
        );
        assert!(server.routes().is_empty(), "{:?}", server.routes());
    }

    /// The terminal `fd` is, opened again by its name, for writing without
    /// blocking.
    fn reopened(fd: &OwnedFd) -> std::io::Result<std::fs::File> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let mut name = [0; 256];
        // SAFETY: fills a buffer we own, at most its length, and ends the
        // name with a NUL.
        let name = unsafe {
            assert_eq!(
                libc::ttyname_r(fd.as_raw_fd(), name.as_mut_ptr(), name.len()),
                0
            );
            std::ffi::CStr::from_ptr(name.as_ptr())
        };
        std::fs::File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(std::ffi::OsStr::from_bytes(name.to_bytes()))
    }

    /// `visdom remote attach` with all three of its streams on one terminal
    /// whose output nobody reads, attached to a session that prints without
    /// end; both sides of the terminal.
    fn attached_to_a_full_terminal(sb: &Sandbox) -> (Child, OwnedFd, OwnedFd) {
        let orchestrator = Orchestrator::start(None, |ws, _| {
            let _ = ws.read();
            let some = Message::Binary(vec![b'x'; 16 * 1024].into());
            while ws.send(some.clone()).is_ok() {}
        });
        let (master, slave) = pty();
        let mut cmd = remote_as(
            sb,
            &orchestrator_token(),
            &orchestrator.url,
            &["attach", FIRST],
        );
        let stream = || Stdio::from(slave.try_clone().unwrap());
        cmd.stdin(stream()).stdout(stream()).stderr(stream());
        let child = cmd.spawn().unwrap();
        wait_for("raw mode", || !canonical(&slave));
        // Time for the terminal to fill up.
        std::thread::sleep(Duration::from_millis(700));
        // Linux still takes a few short writes then: these too.
        let mut more = reopened(&slave).unwrap();
        while more.write(b"x").is_ok() {}
        (child, master, slave)
    }

    /// How `child` ended, which must not take over 15 s.
    fn ends(mut child: Child) -> ExitStatus {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > end {
                let _ = child.kill();
                panic!("visdom waited for the terminal");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn ctrl_backslash_gives_the_shell_back_though_the_terminal_takes_no_output() {
        let sb = Sandbox::new();
        let (child, master, slave) = attached_to_a_full_terminal(&sb);
        std::fs::File::from(master.try_clone().unwrap())
            .write_all(b"\x1c")
            .unwrap();
        assert!(ends(child).success());
        assert!(canonical(&slave), "the terminal is back as it was");
    }

    #[test]
    fn a_signal_puts_back_a_terminal_that_takes_no_output() {
        use std::os::unix::process::ExitStatusExt;
        let sb = Sandbox::new();
        let (child, _master, slave) = attached_to_a_full_terminal(&sb);
        // SAFETY: signals the child this test started.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        assert_eq!(ends(child).signal(), Some(libc::SIGTERM));
        assert!(canonical(&slave), "the terminal is back as it was");
    }

    /// How many bytes typed at the terminal wait for whoever reads it next.
    fn waiting(fd: &OwnedFd) -> libc::c_int {
        let mut n = 0;
        // SAFETY: FIONREAD fills the number we pass; the settings are read
        // and set on a terminal of the test's own, so that a line not ended
        // yet counts as well.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd.as_raw_fd(), &mut t), 0);
            libc::cfmakeraw(&mut t);
            assert_eq!(libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &t), 0);
            assert_eq!(libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut n), 0);
        }
        n
    }

    /// Pastes far more than a terminal holds into an attached session, does
    /// `cut` while the paste runs, and gives what is left of it for the
    /// shell.
    fn paste_cut_off(
        serve: impl FnOnce(&mut WebSocket<TcpStream>, &Mutex<Vec<String>>) + Send + 'static,
        cut: impl FnOnce(&Child),
    ) -> libc::c_int {
        let orchestrator = Orchestrator::start(None, serve);
        let sb = Sandbox::new();
        let (master, slave) = pty();
        let mut cmd = remote_as(
            &sb,
            &orchestrator_token(),
            &orchestrator.url,
            &["attach", FIRST],
        );
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::null());
        let child = cmd.spawn().unwrap();
        // What it shows is read, so that nothing waits for that.
        let mut shown = std::fs::File::from(master.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(1..) = shown.read(&mut buf) {}
        });
        wait_for("raw mode", || !canonical(&slave));
        let mut typed = std::fs::File::from(master);
        let pasting = std::thread::spawn(move || {
            let line = b"echo this was for the session\n";
            for _ in 0..4 * 1024 {
                typed.write_all(line).unwrap();
            }
            typed
        });
        cut(&child);
        let _ = ends(child);
        wait_for("the paste to be taken", || pasting.is_finished());
        let left = waiting(&slave);
        drop(pasting.join().unwrap());
        left
    }

    #[test]
    fn a_paste_cut_off_by_a_takeover_is_not_left_for_the_shell() {
        let left = paste_cut_off(
            |ws, _| {
                // The size, and the first of the paste.
                let _ = (ws.read(), ws.read());
                let _ = ws.send(Message::Text("detached: another terminal attached".into()));
                while ws.read().is_ok() {}
            },
            |_| {},
        );
        assert_eq!(left, 0);
    }

    #[test]
    fn a_paste_cut_off_by_a_signal_is_not_left_for_the_shell() {
        let (pasted, started) = std::sync::mpsc::channel();
        let left = paste_cut_off(
            move |ws, _| {
                let _ = (ws.read(), ws.read());
                let _ = pasted.send(());
                // Takes no more of it.
                std::thread::sleep(Duration::from_secs(3));
            },
            move |child| {
                started.recv_timeout(Duration::from_secs(20)).unwrap();
                // SAFETY: signals the child this test started.
                unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            },
        );
        assert_eq!(left, 0);
    }

    #[test]
    fn a_terminal_that_cannot_be_written_to_without_waiting_is_refused_before_connecting() {
        let orchestrator = Orchestrator::start(None, echoing);
        let sb = Sandbox::new();
        let (_master, slave) = pty();
        // Nobody may open it again.
        // SAFETY: takes no argument, on a terminal of the test's own.
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCEXCL as _) },
            0
        );
        if reopened(&slave).is_ok() {
            eprintln!("skipped: this user may open any terminal");
            return;
        }
        let child = remote_as(
            &sb,
            &orchestrator_token(),
            &orchestrator.url,
            &["attach", FIRST],
        )
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let output = child.wait_with_output().unwrap();
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{err}");
        assert!(
            err.contains("visdom remote attach: cannot attach here"),
            "{err}"
        );
        assert!(orchestrator.seen().is_empty(), "{:?}", orchestrator.seen());
    }

    #[test]
    fn a_signal_while_attached_puts_the_terminal_back() {
        use std::os::unix::process::ExitStatusExt;
        let orchestrator = Orchestrator::start(None, echoing);
        let sb = Sandbox::new();
        let on = attach_to(&sb, &orchestrator, &[FIRST]);
        on.wait_until_shown("hello from the pod");
        assert!(!on.canonical(), "the terminal is raw while attached");
        let terminal = OwnedFd::from(on.master.try_clone().unwrap());
        // SAFETY: signals the child this test started.
        unsafe { libc::kill(on.child.id() as i32, libc::SIGTERM) };
        let (status, _) = on.finish();
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(canonical(&terminal), "the terminal is back as it was");
    }
}
