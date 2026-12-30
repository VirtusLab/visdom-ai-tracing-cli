//! `visdom endpoints` as another program runs it: stdout is the addresses and
//! nothing else, so it is pinned at the process level.

mod common;

use common::http::MockServer;
use common::{stderr, stdout, Sandbox};

const PUBLIC_CONFIG: &str = "GET /api/v1/auth/public-config";

/// A tracing server that publishes the whole suite.
fn whole_suite() -> MockServer {
    MockServer::start(&[(
        PUBLIC_CONFIG,
        200,
        r#"{"control_plane_url":"https://cp.example.com/","ai_gateway_url":"https://gw.example.com","bazaar_mcp_url":"https://bazaar.example.com/mcp","orchestrator_url":"https://orch.example.com/"}"#,
    )])
}

/// `visdom endpoints <args>` logged in (an API key) to the server at `url`.
fn endpoints(sb: &Sandbox, url: &str, args: &[&str]) -> std::process::Command {
    let mut cmd = sb.visdom(sb.repo.path());
    cmd.arg("endpoints")
        .args(args)
        .env("VISDOM_API_KEY", "tvk_test")
        .env("VISDOM_SERVER_URL", url);
    cmd
}

#[test]
fn endpoints_prints_the_tracing_server_and_what_it_publishes() {
    let server = whole_suite();
    let sb = Sandbox::new();
    let output = endpoints(&sb, &server.url, &[]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "tracing        {}\n\
             control-plane  https://cp.example.com\n\
             ai-gateway     https://gw.example.com\n\
             bazaar-mcp     https://bazaar.example.com/mcp\n\
             orchestrator   https://orch.example.com\n",
            server.url
        )
    );
    assert_eq!(stderr(&output), "");
}

#[test]
fn endpoints_json_prints_only_the_object() {
    let server = whole_suite();
    let sb = Sandbox::new();
    let output = endpoints(&sb, &server.url, &["--json"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "{{\"tracing_url\":\"{}\",\"control_plane_url\":\"https://cp.example.com\",\
             \"ai_gateway_url\":\"https://gw.example.com\",\
             \"bazaar_mcp_url\":\"https://bazaar.example.com/mcp\",\
             \"orchestrator_url\":\"https://orch.example.com\"}}\n",
            server.url
        )
    );
}

/// What the server does not publish is left out of the text and `null` in
/// the object, whose keys do not come and go.
#[test]
fn an_endpoint_nobody_knows_is_left_out_of_the_text_and_null_in_json() {
    let server = MockServer::start(&[(
        PUBLIC_CONFIG,
        200,
        r#"{"bazaar_mcp_url":"https://bazaar.example.com/mcp"}"#,
    )]);
    let sb = Sandbox::new();
    let text = endpoints(&sb, &server.url, &[]).output().unwrap();
    assert_eq!(
        stdout(&text),
        format!(
            "tracing        {}\nbazaar-mcp     https://bazaar.example.com/mcp\n",
            server.url
        )
    );
    let json = endpoints(&sb, &server.url, &["--json"]).output().unwrap();
    assert_eq!(
        stdout(&json),
        format!(
            "{{\"tracing_url\":\"{}\",\"control_plane_url\":null,\"ai_gateway_url\":null,\
             \"bazaar_mcp_url\":\"https://bazaar.example.com/mcp\",\"orchestrator_url\":null}}\n",
            server.url
        )
    );
}

/// The addresses are the ones the other commands use: the environment, then
/// the user config, then the server.
#[test]
fn the_environment_and_the_user_config_win_over_the_server() {
    let server = whole_suite();
    let sb = Sandbox::new();
    sb.write_user_config(
        "bazaar_url = \"https://bazaar.user.example.com/mcp\"\n\
         control_plane_url = \"https://cp.user.example.com\"\n\
         orchestrator_url = \"https://orch.user.example.com\"\n\
         [gateway]\nurl = \"https://gw.user.example.com\"\n",
    );
    let output = endpoints(&sb, &server.url, &[])
        .env("VISDOM_CONTROL_PLANE_URL", "https://cp.env.example.com")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "tracing        {}\n\
             control-plane  https://cp.env.example.com\n\
             ai-gateway     https://gw.user.example.com\n\
             bazaar-mcp     https://bazaar.user.example.com/mcp\n\
             orchestrator   https://orch.user.example.com\n",
            server.url
        )
    );
}

/// The Orchestrator's address follows the same order: the environment, then
/// the user config, then the server.
#[test]
fn the_orchestrator_is_found_in_the_environment_the_config_and_the_server() {
    let server = whole_suite();
    let sb = Sandbox::new();
    let orchestrator = |cmd: &mut std::process::Command| {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output)
            .lines()
            .find_map(|line| line.strip_prefix("orchestrator   "))
            .map(str::to_string)
    };
    assert_eq!(
        orchestrator(&mut endpoints(&sb, &server.url, &[])).as_deref(),
        Some("https://orch.example.com")
    );
    sb.write_user_config("orchestrator_url = \"https://orch.user.example.com\"\n");
    assert_eq!(
        orchestrator(&mut endpoints(&sb, &server.url, &[])).as_deref(),
        Some("https://orch.user.example.com")
    );
    assert_eq!(
        orchestrator(
            endpoints(&sb, &server.url, &[])
                .env("VISDOM_ORCHESTRATOR_URL", "https://orch.env.example.com")
        )
        .as_deref(),
        Some("https://orch.env.example.com")
    );
}

/// What the Orchestrator's own commands refuse as its address is not listed
/// as one, nor is the server's in its place.
#[test]
fn an_orchestrator_override_that_is_not_an_address_is_not_listed() {
    let server = whole_suite();
    let sb = Sandbox::new();
    for set in [
        "/",
        "orch.example.com",
        "ftp://orch.example.com",
        "https://orch.example.com?tenant=abc",
    ] {
        let output = endpoints(&sb, &server.url, &["--json"])
            .env("VISDOM_ORCHESTRATOR_URL", set)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(
            stdout(&output).contains("\"orchestrator_url\":null"),
            "{set}: {}",
            stdout(&output)
        );
        // On its own it is no endpoint at all.
        let alone = sb
            .visdom(sb.repo.path())
            .args(["endpoints", "--json"])
            .env("VISDOM_ORCHESTRATOR_URL", set)
            .output()
            .unwrap();
        assert_eq!(alone.status.code(), Some(1), "{set}");
        assert_eq!(stdout(&alone), "", "{set}");
    }
}

/// A server that cannot be asked: its last answer stands, and stderr says so.
#[test]
fn an_unreachable_server_gives_what_it_said_last_time() {
    let server = MockServer::start(&[
        (
            PUBLIC_CONFIG,
            200,
            r#"{"ai_gateway_url":"https://gw.example.com"}"#,
        ),
        (PUBLIC_CONFIG, 500, "{}"),
    ]);
    let sb = Sandbox::new();
    let first = endpoints(&sb, &server.url, &[]).output().unwrap();
    assert!(first.status.success(), "{}", stderr(&first));
    let second = endpoints(&sb, &server.url, &[]).output().unwrap();
    assert!(second.status.success(), "{}", stderr(&second));
    assert_eq!(stdout(&second), stdout(&first));
    assert!(stdout(&second).contains("ai-gateway     https://gw.example.com\n"));
    let said = stderr(&second);
    assert!(said.contains("visdom endpoints:"), "{said}");
    assert!(said.contains("HTTP 500"), "{said}");
    assert!(said.contains("last"), "{said}");
}

/// Nothing on stdout to be mistaken for an address.
#[test]
fn endpoints_without_a_login_fails_with_an_empty_stdout() {
    let sb = Sandbox::new();
    for args in [&["endpoints"][..], &["endpoints", "--json"]] {
        let output = sb.visdom(sb.repo.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stdout(&output), "");
        let said = stderr(&output);
        assert!(said.contains("visdom endpoints:"), "{said}");
        assert!(said.contains("`visdom login`"), "{said}");
    }
}

/// The addresses are not secrets: they are found without anything to
/// authenticate with.
#[test]
fn a_server_named_without_a_login_is_still_asked() {
    let server = whole_suite();
    let sb = Sandbox::new();
    let output = sb
        .visdom(sb.repo.path())
        .arg("endpoints")
        .env("VISDOM_SERVER_URL", &server.url)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with(&format!("tracing        {}\n", server.url)),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("control-plane  https://cp.example.com\n"));
}

/// The tracing server of a saved login, with nothing in the environment.
#[test]
fn the_saved_login_names_the_tracing_server() {
    let server = whole_suite();
    let sb = Sandbox::new();
    sb.log_in(&server.url, "access");
    let output = sb.visdom(sb.repo.path()).arg("endpoints").output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with(&format!("tracing        {}\n", server.url)),
        "{}",
        stdout(&output)
    );
    // The login is not sent: nothing asked needs it.
    assert!(server.requests().iter().all(|r| r.authorization.is_none()));
}

/// A login for another server than the one named is no use as a credential,
/// but the named server's addresses are still the answer — and the login is
/// not sent to it.
#[test]
fn a_login_for_another_server_does_not_hide_the_one_named() {
    let server = whole_suite();
    let sb = Sandbox::new();
    sb.log_in("https://elsewhere.example.com", "access");
    let output = sb
        .visdom(sb.repo.path())
        .arg("endpoints")
        .env("VISDOM_SERVER_URL", &server.url)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with(&format!("tracing        {}\n", server.url)),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("ai-gateway     https://gw.example.com\n"));
    assert!(server.requests().iter().all(|r| r.authorization.is_none()));
}

#[test]
fn the_help_names_every_endpoint_the_command_prints() {
    let sb = Sandbox::new();
    let output = sb
        .visdom(sb.repo.path())
        .args(["endpoints", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output);
    for name in [
        "tracing_url",
        "control_plane_url",
        "ai_gateway_url",
        "bazaar_mcp_url",
        "orchestrator_url",
        "Orchestrator",
    ] {
        assert!(help.contains(name), "{name} in {help}");
    }
}
