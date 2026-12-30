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
