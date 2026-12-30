//! `visdom` starting an agent through the AI Gateway, against local stand-ins
//! for the tracing server, Control Plane and the gateway (one server plays
//! all three) and a script standing in for the agent.
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::http::MockServer;
use common::{stderr, stdout, Sandbox, FAKE_LOGIN_TOKEN};

const PERSON_TOKEN: &str = "person-access-token";
const VARIABLES: [&str; 8] = [
    "VISDOM_GATEWAY_SESSION",
    "CLAUDE_CODE_USE_BEDROCK",
    "VISDOM_TRACING_MODE",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
];

const SUITE: (&str, u16, &str) = (
    "GET /api/v1/auth/public-config",
    200,
    r#"{"oidc_enabled":true,"control_plane_url":"{URL}","ai_gateway_url":"{URL}"}"#,
);
const SETTINGS: (&str, u16, &str) = (
    "GET /api/settings",
    200,
    r#"{"llmGatewayUrl":"{URL}","mcpGatewayUrl":"{URL}","suite":[],"controlPlaneUrl":"{URL}"}"#,
);
const ONE_PROJECT: (&str, u16, &str) = (
    "GET /api/me/keys",
    200,
    r#"{"hours":24,"projects":[{"id":"p-1","slug":"alpha","name":"Alpha","budget":null}],"keys":[]}"#,
);
const NO_PROJECT: (&str, u16, &str) = (
    "GET /api/me/keys",
    200,
    r#"{"hours":24,"projects":[],"keys":[]}"#,
);
const ISSUE: (&str, u16, &str) = (
    "POST /api/me/keys",
    201,
    r#"{"secret":"sk-personal","id":"h","name":"personal-dev-1","expiresAt":"2099-01-01T00:00:00Z"}"#,
);
const SUB_ISSUE: (&str, u16, &str) = (
    "POST /api/me/keys",
    201,
    r#"{"secret":"sk-subscription","id":"sub-hash-1","name":"subscription-dev-1","expiresAt":"2099-01-01T00:00:00Z","billing":"subscription"}"#,
);
const MESSAGES: (&str, u16, &str) = (
    "POST /v1/messages",
    200,
    r#"{"type":"message","content":[{"type":"text","text":"hi"}]}"#,
);
const MODELS: (&str, u16, &str) = (
    "GET /v1/models",
    200,
    r#"{"object":"list","data":[{"id":"gpt-general"},{"id":"claude-sonnet"}]}"#,
);

fn policy(name: &str) -> String {
    format!(r#"{{"timezone":"UTC","ai_traffic_policy":"{name}"}}"#)
}

/// A sandbox logged in to `server`, whose Claude Code is a recording script.
fn sandbox(server: &MockServer) -> (Sandbox, std::path::PathBuf) {
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&VARIABLES);
    sb.write_user_config(&format!(
        "[agents]\nclaude_code = \"{}\"\n",
        agent.display()
    ));
    (sb, log)
}

fn lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

fn args(log: &Path) -> Vec<String> {
    lines(log)
        .iter()
        .filter_map(|l| l.strip_prefix("arg:").map(String::from))
        .collect()
}

#[test]
fn a_chosen_gateway_session_gets_a_key_a_model_and_its_ids() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--", "--verbose"])
        // Left over from working with another provider.
        .env("CLAUDE_CODE_USE_BEDROCK", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let recorded = lines(&log);
    let has = |line: &str| recorded.iter().any(|l| l == line);
    assert!(has("VISDOM_TRACING_MODE=gateway"), "{recorded:?}");
    assert!(has("VISDOM_GATEWAY_SESSION=claude-code"), "{recorded:?}");
    assert!(has("CLAUDE_CODE_USE_BEDROCK unset"), "{recorded:?}");
    assert!(
        has(&format!("ANTHROPIC_BASE_URL={}", server.url)),
        "{recorded:?}"
    );
    assert!(has("ANTHROPIC_API_KEY unset"), "{recorded:?}");
    assert!(has("ANTHROPIC_MODEL=claude-sonnet"), "{recorded:?}");
    assert!(
        has("CLAUDE_CODE_API_KEY_HELPER_TTL_MS=300000"),
        "{recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|l| l == "ANTHROPIC_CUSTOM_HEADERS=x-tracevault-agent: claude-code"),
        "{recorded:?}"
    );

    let args = args(&log);
    assert_eq!(args[0], "--settings");
    let helper = serde_json::from_str::<serde_json::Value>(&args[1]).unwrap()["apiKeyHelper"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(helper.contains("gateway-key"), "{helper}");
    assert_eq!(args[2], "--session-id");
    assert_eq!(args[4], "--verbose");
    // The key reaches the agent through the helper only.
    assert!(
        !recorded.iter().any(|l| l.contains("sk-personal")),
        "{recorded:?}"
    );

    // Control Plane and the gateway were asked as the person.
    for asked in server.requests() {
        if asked.route != "GET /api/v1/auth/public-config" && asked.route != "GET /v1/models" {
            assert_eq!(
                asked.authorization.as_deref(),
                Some("Bearer person-access-token"),
                "{}",
                asked.route
            );
        }
    }
    assert_eq!(
        server
            .routes()
            .iter()
            .filter(|r| *r == "POST /api/me/keys")
            .count(),
        1
    );

    // The key is kept, for the user alone, and the helper prints it without
    // asking anybody again.
    let store = sb.home.path().join(".config/visdom/gateway-keys.json");
    let mode = std::fs::metadata(&store).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let before = server.routes().len();
    let helper_run = std::process::Command::new("sh")
        .arg("-c")
        .arg(&helper)
        .current_dir(sb.repo.path())
        .env("HOME", sb.home.path())
        .env("XDG_CONFIG_HOME", sb.home.path().join(".config"))
        .output()
        .unwrap();
    assert_eq!(
        stdout(&helper_run),
        "sk-personal\n",
        "{}",
        stderr(&helper_run)
    );
    assert_eq!(server.routes().len(), before, "answered from the kept key");
}

#[test]
fn a_second_session_shares_the_kept_key() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    for _ in 0..2 {
        let output = sb
            .visdom(sb.repo.path())
            .args(["--mode", "gateway"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    let issued = server
        .routes()
        .iter()
        .filter(|r| *r == "POST /api/me/keys")
        .count();
    assert_eq!(issued, 1, "a new key would revoke the first session's");
    let sessions: Vec<String> = args(&log)
        .windows(2)
        .filter(|w| w[0] == "--session-id")
        .map(|w| w[1].clone())
        .collect();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0], sessions[1], "each session has its own id");
}

#[test]
fn an_enforcing_workspace_puts_every_session_through_the_gateway() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    // Nothing chosen, and then hooks chosen: the gateway either way.
    for chosen in [vec![], vec!["--mode", "hooks"]] {
        let output = sb.visdom(sb.repo.path()).args(&chosen).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        if !chosen.is_empty() {
            assert!(
                stderr(&output).contains("`enforced`"),
                "{}",
                stderr(&output)
            );
        }
    }
    let modes: Vec<String> = lines(&log)
        .into_iter()
        .filter(|l| l.starts_with("VISDOM_TRACING_MODE"))
        .collect();
    assert_eq!(
        modes,
        ["VISDOM_TRACING_MODE=gateway", "VISDOM_TRACING_MODE=gateway"]
    );
}

#[test]
fn an_enforcing_workspace_does_not_start_an_agent_it_cannot_route() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        NO_PROJECT,
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb.visdom(sb.repo.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains("personal keys on"), "{said}");
    assert!(said.contains("the agent is not started"), "{said}");
    assert!(lines(&log).is_empty(), "the agent must not have run");
}

#[test]
fn a_chosen_gateway_that_is_not_ready_falls_back_to_hooks() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        NO_PROJECT,
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--", "--verbose"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("with hooks tracing instead"),
        "{}",
        stderr(&output)
    );
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"VISDOM_TRACING_MODE=hooks".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"ANTHROPIC_BASE_URL unset".to_string()),
        "{recorded:?}"
    );
    assert_eq!(args(&log), ["--verbose"]);
}

/// A workspace that keeps sessions on hooks, so nothing of the gateway's is
/// needed to start an agent.
fn hooks_workspace() -> MockServer {
    let settings = policy("direct");
    MockServer::start(&[SUITE, ("GET /api/v1/workspace/settings", 200, &settings)])
}

/// The agent's hooks, installed for the whole machine: what binds a session
/// to its repository.
fn install_hooks(sb: &Sandbox, file: &str) {
    let path = sb.home.path().join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"visdom trace session-start"}]}]}}"#,
    )
    .unwrap();
}

const CLAUDE_HOOKS: &str = ".claude/settings.json";
const CODEX_HOOKS: &str = ".codex/hooks.json";

#[test]
fn a_session_with_hooks_is_told_how_to_ask_for_its_policies() {
    let server = hooks_workspace();
    let (sb, log) = sandbox(&server);
    install_hooks(&sb, CLAUDE_HOOKS);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--", "--verbose"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        args(&log),
        ["--append-system-prompt", "# Visdom", "--verbose"]
    );
    let told = std::fs::read_to_string(&log).unwrap();
    assert!(told.contains("visdom trace agent-policies"), "{told}");
    assert!(told.contains("visdom trace repo switch <path>"), "{told}");
    assert!(told.contains("visdom trace check"), "{told}");
    assert!(!told.contains("## AI Gateway"), "{told}");
    // Nothing is registered for this agent.
    assert!(!told.contains("Bazaar"), "{told}");
}

#[test]
fn a_session_through_the_gateway_is_told_to_leave_the_provider_alone() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    install_hooks(&sb, CLAUDE_HOOKS);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--", "--verbose"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let args = args(&log);
    // After what routes the session, ahead of the caller's options.
    assert_eq!(args[0], "--settings");
    assert_eq!(args[2], "--session-id");
    assert_eq!(
        args[4..],
        ["--append-system-prompt", "# Visdom", "--verbose"]
    );
    let told = std::fs::read_to_string(&log).unwrap();
    assert!(told.contains("## AI Gateway"), "{told}");
    assert!(told.contains("visdom trace repo switch <path>"), "{told}");
    // A check made by the hooks, which record nothing of this session.
    assert!(!told.contains("visdom trace check"), "{told}");
}

#[test]
fn an_agent_is_told_about_the_bazaar_it_has_under_the_name_it_has_it() {
    const BAZAAR: &str = "https://ctx.example.com/mcp/remote";
    let server = hooks_workspace();
    let (sb, log) = sandbox(&server);
    std::fs::write(
        sb.home.path().join(".claude.json"),
        format!(r#"{{"mcpServers":{{"org-context":{{"type":"http","url":"{BAZAAR}"}}}}}}"#),
    )
    .unwrap();
    let run = |agent_args: &[&str]| {
        let _ = std::fs::remove_file(&log);
        let output = sb
            .visdom(sb.repo.path())
            .env("VISDOM_BAZAAR_URL", BAZAAR)
            .arg("--")
            .args(agent_args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        (args(&log), std::fs::read_to_string(&log).unwrap())
    };

    // The caller's own addition stays, after visdom's.
    let (args, told) = run(&["--append-system-prompt", "Answer in Polish.", "-p", "hi"]);
    assert_eq!(args[0], "--append-system-prompt");
    assert_eq!(args[args.len() - 2..], ["-p", "hi"], "{args:?}");
    assert_eq!(
        args.iter()
            .filter(|a| *a == "--append-system-prompt")
            .count(),
        1,
        "{args:?}"
    );
    assert!(
        told.contains("## Bazaar: the `org-context` MCP server"),
        "{told}"
    );
    // Without the hooks no session is bound: nothing is said of policies.
    assert!(!told.contains("visdom trace"), "{told}");
    let (ours, theirs) = (
        told.find("visdom doctor").unwrap(),
        told.find("Answer in Polish.").unwrap(),
    );
    assert!(ours < theirs, "{told}");

    // Started without its registered servers, it has no bazaar to be told
    // of, and then nothing at all.
    let (args, _) = run(&["--strict-mcp-config", "-p", "hi"]);
    assert_eq!(args, ["--strict-mcp-config", "-p", "hi"]);
}

#[test]
fn an_agent_is_told_nothing_when_that_is_asked_for() {
    let server = hooks_workspace();
    let (sb, log) = sandbox(&server);
    install_hooks(&sb, CLAUDE_HOOKS);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--no-instructions", "--", "--verbose"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(args(&log), ["--verbose"]);

    // A Claude Code that runs no hooks has no bound session to be told of.
    std::fs::remove_file(&log).unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["--", "--bare", "-p", "hi"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(args(&log), ["--bare", "-p", "hi"]);

    std::fs::remove_file(&log).unwrap();
    let config = std::fs::read_to_string(sb.user_config()).unwrap();
    sb.write_user_config(&format!("agent_instructions = false\n{config}"));
    let output = sb
        .visdom(sb.repo.path())
        .args(["--", "--verbose"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(args(&log), ["--verbose"]);
}

#[test]
fn codex_is_told_in_its_developer_instructions_ahead_of_the_developers_own() {
    let server = hooks_workspace();
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&VARIABLES);
    sb.write_user_config(&format!("[agents]\ncodex = \"{}\"\n", agent.display()));
    install_hooks(&sb, CODEX_HOOKS);
    std::fs::write(
        sb.home.path().join(".codex/config.toml"),
        "developer_instructions = \"Keep answers short.\"\n",
    )
    .unwrap();
    let run = || {
        let _ = std::fs::remove_file(&log);
        let output = sb
            .visdom(sb.repo.path())
            .args(["--agent", "codex", "--", "exec", "say hi"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        (args(&log), stderr(&output))
    };

    let (args, said) = run();
    assert_eq!(args[0], "-c");
    assert_eq!(args[2..], ["exec", "say hi"], "{args:?}");
    // One line, a TOML string: read back as Codex reads it.
    let setting: toml::Table = toml::from_str(&args[1]).unwrap();
    let told = setting["developer_instructions"].as_str().unwrap();
    assert!(told.starts_with("# Visdom\n"), "{told}");
    assert!(told.contains("visdom trace agent-policies"), "{told}");
    assert!(told.ends_with("\n\nKeep answers short."), "{told}");
    assert!(!said.contains("developer instructions"), "{said}");

    // A project's own are Codex's to read or not (its trust): they are
    // neither replaced nor made into an option, and the developer is told.
    let project = sb.repo.path().join(".codex/config.toml");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(&project, "developer_instructions = \"Project rules.\"\n").unwrap();
    let (args, said) = run();
    assert_eq!(args, ["exec", "say hi"]);
    assert!(
        said.contains(".codex/config.toml sets Codex's developer instructions"),
        "{said}"
    );
    assert!(said.contains("visdom instructions"), "{said}");
    assert_eq!(said.matches("developer instructions").count(), 1, "{said}");
}

/// What is added for the agent takes nothing from the routing: Codex goes
/// through the gateway with the instructions, the caller's own kept, and an
/// option that would take it elsewhere still stops the launch.
#[test]
fn codex_through_the_gateway_is_told_and_still_cannot_be_sent_elsewhere() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&VARIABLES);
    sb.write_user_config(&format!("[agents]\ncodex = \"{}\"\n", agent.display()));
    install_hooks(&sb, CODEX_HOOKS);

    let output = sb
        .visdom(sb.repo.path())
        .args(["--agent", "codex", "--"])
        .args([
            "-c",
            "developer_instructions=Mine",
            "-c",
            "model_provider=openai",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("`-c model_provider=openai`"),
        "{}",
        stderr(&output)
    );
    assert!(lines(&log).is_empty(), "the agent must not have run");

    let output = sb
        .visdom(sb.repo.path())
        .args(["--agent", "codex", "--"])
        .args(["-c", "developer_instructions=Mine", "exec", "hi"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(modes(&log), ["VISDOM_TRACING_MODE=gateway"]);
    let args = args(&log);
    assert!(args.contains(&r#"model_provider="visdom-gateway""#.to_string()));
    assert_eq!(args[args.len() - 2..], ["exec", "hi"], "{args:?}");
    let told: Vec<&String> = args
        .iter()
        .filter(|a| a.starts_with("developer_instructions="))
        .collect();
    assert_eq!(told.len(), 1, "{args:?}");
    let setting: toml::Table = toml::from_str(told[0]).unwrap();
    let told = setting["developer_instructions"].as_str().unwrap();
    assert!(told.contains("## AI Gateway"), "{told}");
    assert!(told.ends_with("\n\nMine"), "{told}");
}

#[test]
fn instructions_prints_what_an_agent_would_be_told() {
    let server = hooks_workspace();
    let (sb, log) = sandbox(&server);
    let print = || {
        let output = sb
            .visdom(sb.repo.path())
            .arg("instructions")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    };
    // Logged in, but no hook binds a session here: nothing to tell.
    assert_eq!(print(), "");

    install_hooks(&sb, CLAUDE_HOOKS);
    let told = print();
    assert!(told.starts_with("# Visdom\n"), "{told}");
    assert!(told.contains("visdom trace repo switch <path>"), "{told}");
    assert!(lines(&log).is_empty(), "no agent is started");
}

#[test]
fn a_direct_workspace_keeps_sessions_on_hooks() {
    let settings = policy("direct");
    let server = MockServer::start(&[SUITE, ("GET /api/v1/workspace/settings", 200, &settings)]);
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        // What is left in the environment (of a gateway session's shell,
        // say) must not switch the hooks' capture off either.
        .env("VISDOM_TRACING_MODE", "gateway")
        .env("VISDOM_GATEWAY_SESSION", "claude-code")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stderr(&output).contains("`direct`"), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"VISDOM_TRACING_MODE=hooks".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_SESSION unset".to_string()),
        "{recorded:?}"
    );
    assert!(
        !server.routes().iter().any(|r| r.contains("/api/me/keys")),
        "the gateway is not asked for anything"
    );
}

#[test]
fn an_api_key_is_never_sent_beyond_the_tracing_server() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
    ]);
    let sb = Sandbox::new();
    let (agent, log) = sb.recording_agent(&VARIABLES);
    sb.write_user_config(&format!(
        "[agents]\nclaude_code = \"{}\"\n",
        agent.display()
    ));
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .env("VISDOM_API_KEY", "tvk_secret")
        .env("VISDOM_SERVER_URL", &server.url)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Visdom account login"),
        "{}",
        stderr(&output)
    );
    for asked in server.requests() {
        assert_eq!(asked.authorization, None, "{}", asked.route);
    }
    assert!(lines(&log).contains(&"VISDOM_TRACING_MODE=hooks".to_string()));
}

#[test]
fn doctor_reports_the_mode_without_issuing_a_key() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
    ]);
    let (sb, _log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["doctor", "--json", "--mode", "gateway"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let find = |id: &str| {
        json["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no {id} in {json}"))
    };
    assert_eq!(find("gateway.mode")["severity"], "ok");
    assert!(find("gateway.project")["message"]
        .as_str()
        .unwrap()
        .contains("`alpha`"));
    assert!(
        !server.routes().iter().any(|r| r == "POST /api/me/keys"),
        "a check issues nothing: a new key would revoke the one in use"
    );
}

fn count(server: &MockServer, route: &str) -> usize {
    server.routes().iter().filter(|r| *r == route).count()
}

fn modes(log: &Path) -> Vec<String> {
    lines(log)
        .into_iter()
        .filter(|l| l.starts_with("VISDOM_TRACING_MODE"))
        .collect()
}

/// The tracing server names Control Plane. While it is away, a workspace
/// that requires the gateway still does: what the server said last holds.
#[test]
fn an_enforcing_workspace_still_enforces_while_the_tracing_server_is_away() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/auth/public-config", 503, "{}"),
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    for _ in 0..2 {
        let output = sb.visdom(sb.repo.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    assert_eq!(count(&server, "GET /api/v1/auth/public-config"), 2);
    assert_eq!(
        modes(&log),
        ["VISDOM_TRACING_MODE=gateway", "VISDOM_TRACING_MODE=gateway"],
        "the second session must not fall to hooks"
    );
}

#[test]
fn a_chosen_gateway_whose_llm_endpoint_fails_falls_back_to_hooks() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 502, "{}"),
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(
        said.contains("cannot list the AI Gateway's models"),
        "{said}"
    );
    assert!(said.contains("with hooks tracing instead"), "{said}");
    assert_eq!(modes(&log), ["VISDOM_TRACING_MODE=hooks"]);
    assert!(lines(&log).contains(&"ANTHROPIC_BASE_URL unset".to_string()));
}

#[test]
fn an_enforcing_workspace_does_not_start_an_agent_whose_llm_endpoint_fails() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 502, "{}"),
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb.visdom(sb.repo.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(
        said.contains("cannot list the AI Gateway's models"),
        "{said}"
    );
    assert!(said.contains("the agent is not started"), "{said}");
    assert!(lines(&log).is_empty(), "the agent must not have run");
}

/// A key issued elsewhere (the console) revokes the kept one: the gateway
/// refuses it, and the session gets a new key instead of a dead one.
#[test]
fn a_kept_key_the_gateway_refuses_is_replaced() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        (
            "POST /api/me/keys",
            201,
            r#"{"secret":"sk-second","id":"h2","name":"personal-dev-2","expiresAt":"2099-01-01T00:00:00Z"}"#,
        ),
        MODELS,
        ("GET /v1/models", 401, r#"{"error":"revoked"}"#),
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    for _ in 0..2 {
        let output = sb
            .visdom(sb.repo.path())
            .args(["--mode", "gateway"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    assert_eq!(count(&server, "POST /api/me/keys"), 2);
    assert_eq!(count(&server, "GET /v1/models"), 3);
    let asked: Vec<Option<String>> = server
        .requests()
        .into_iter()
        .filter(|r| r.route == "GET /v1/models")
        .map(|r| r.authorization)
        .collect();
    assert_eq!(
        asked,
        ["sk-personal", "sk-personal", "sk-second"].map(|k| Some(format!("Bearer {k}")))
    );
    assert_eq!(modes(&log), ["VISDOM_TRACING_MODE=gateway"; 2]);
    let kept =
        std::fs::read_to_string(sb.home.path().join(".config/visdom/gateway-keys.json")).unwrap();
    assert!(
        kept.contains("sk-second") && !kept.contains("sk-personal"),
        "{kept}"
    );
}

fn key_helper(sb: &Sandbox, server: &MockServer) -> std::process::Output {
    sb.visdom(sb.repo.path())
        .args(["gateway-key", "--console", &server.url, "--project", "p-1"])
        .output()
        .unwrap()
}

/// What Claude Code runs during a long session: a key about to expire is
/// renewed with the stored login, kept, and nothing but the key is printed.
#[test]
fn the_key_helper_renews_an_expiring_key() {
    let server = MockServer::start(&[ISSUE]);
    let (sb, _log) = sandbox(&server);
    let store = sb.home.path().join(".config/visdom/gateway-keys.json");
    let soon = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60;
    std::fs::write(
        &store,
        serde_json::json!([{
            "console_url": server.url, "project_id": "p-1", "account": "",
            "secret": "sk-expiring", "expires_at": soon,
        }])
        .to_string(),
    )
    .unwrap();

    let output = key_helper(&sb, &server);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "sk-personal\n");
    let asked = server.requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].route, "POST /api/me/keys");
    assert_eq!(
        asked[0].authorization.as_deref(),
        Some("Bearer person-access-token")
    );
    let kept = std::fs::read_to_string(&store).unwrap();
    assert!(
        kept.contains("sk-personal") && !kept.contains("sk-expiring"),
        "{kept}"
    );
    assert_eq!(
        std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // And from then on it is answered from the store.
    assert_eq!(stdout(&key_helper(&sb, &server)), "sk-personal\n");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_key_helper_that_cannot_renew_fails_without_printing_anything() {
    let server = MockServer::start(&[(
        "POST /api/me/keys",
        403,
        r#"{"error":"Alpha does not allow personal keys"}"#,
    )]);
    let (sb, _log) = sandbox(&server);
    let output = key_helper(&sb, &server);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "", "stdout is the key, or nothing");
    let said = stderr(&output);
    assert!(said.contains("does not allow personal keys"), "{said}");
    assert!(!said.contains(PERSON_TOKEN), "{said}");

    // Without a login there is nobody to renew it for.
    let anonymous = Sandbox::new();
    let output = key_helper(&anonymous, &server);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("visdom login"),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        server.requests().len(),
        1,
        "nothing was asked without a login"
    );
}

/// What the Claude Desktop app runs as its credential helper: outside any
/// repository, with next to nothing in the environment. The key, and nothing
/// else, is what it reads.
#[test]
fn the_key_helper_answers_outside_any_repository_with_a_bare_environment() {
    let server = MockServer::start(&[ISSUE]);
    let (sb, _log) = sandbox(&server);
    let elsewhere = tempfile::tempdir().unwrap();
    let as_the_app = |sb: &Sandbox| {
        std::process::Command::new(env!("CARGO_BIN_EXE_visdom"))
            .current_dir(elsewhere.path())
            .env_clear()
            .env("HOME", sb.home.path())
            .env("XDG_CONFIG_HOME", sb.home.path().join(".config"))
            .env("XDG_STATE_HOME", sb.home.path().join(".local/state"))
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_HELPER_CONTEXT", "interactive")
            .stdin(std::process::Stdio::null())
            .args(["gateway-key", "--console", &server.url, "--project", "p-1"])
            .output()
            .unwrap()
    };
    // A new key is issued with the stored login...
    let output = as_the_app(&sb);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "sk-personal\n");
    assert_eq!(stderr(&output), "");
    // ...and the kept one is handed out without asking anybody.
    let output = as_the_app(&sb);
    assert_eq!(stdout(&output), "sk-personal\n");
    assert_eq!(stderr(&output), "");
    assert_eq!(server.requests().len(), 1);

    // Without a login: nothing on stdout, and one line that says what to do.
    let anonymous = Sandbox::new();
    let output = as_the_app(&anonymous);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let said = stderr(&output);
    assert!(said.contains("visdom login"), "{said}");
    assert_eq!(said.trim_end().lines().count(), 1, "{said}");
}

#[test]
fn logging_out_forgets_the_kept_keys() {
    let server = MockServer::start(&[ISSUE]);
    let (sb, _log) = sandbox(&server);
    assert_eq!(stdout(&key_helper(&sb, &server)), "sk-personal\n");
    let store = sb.home.path().join(".config/visdom/gateway-keys.json");
    assert!(store.exists());
    // Whether or not the identity provider can be told.
    let _ = sb.visdom(sb.repo.path()).arg("logout").output().unwrap();
    assert!(!store.exists(), "the keys go with the login");
}

/// Codex takes the caller's `-c` overrides after visdom's: one that names
/// another provider would take the session past a gateway the workspace
/// requires, so nothing is started.
#[test]
fn an_enforcing_workspace_does_not_start_codex_told_to_use_another_provider() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&VARIABLES);
    sb.write_user_config(&format!("[agents]\ncodex = \"{}\"\n", agent.display()));
    let output = sb
        .visdom(sb.repo.path())
        .args(["--agent", "codex", "--", "-c", "model_provider=openai"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains("`-c model_provider=openai`"), "{said}");
    assert!(said.contains("the agent is not started"), "{said}");
    assert!(lines(&log).is_empty(), "the agent must not have run");

    // Without it, Codex starts on the gateway's provider.
    let output = sb
        .visdom(sb.repo.path())
        .args(["--agent", "codex"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(modes(&log), ["VISDOM_TRACING_MODE=gateway"]);
    assert!(args(&log).contains(&r#"model_provider="visdom-gateway""#.to_string()));
}

const TWO_PROJECTS: (&str, u16, &str) = (
    "GET /api/me/keys",
    200,
    r#"{"hours":24,"projects":[{"id":"p-1","slug":"alpha","name":"Alpha","budget":null},{"id":"p-2","slug":"beta","name":"Beta","budget":null}],"keys":[]}"#,
);

/// Run `script` (the output of `visdom env`) in a shell of the sandbox, then
/// `command` in the same shell.
fn sourced(sb: &Sandbox, script: &str, command: &str) -> std::process::Output {
    // The sandbox's own environment, as `visdom` is given it.
    let shell = sb.visdom(sb.repo.path());
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{script}\n{command}"))
        .current_dir(sb.repo.path());
    for (name, value) in shell.get_envs() {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    // `visdom` in the script is named by its full path.
    cmd.output().unwrap()
}

/// `visdom env`: what makes a Claude Code started by hand go through the
/// gateway. The key is not in it — only the command that gets it.
#[test]
fn env_sends_a_claude_started_without_visdom_through_the_gateway() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&[
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_MODEL",
        "ANTHROPIC_CUSTOM_HEADERS",
        "VISDOM_GATEWAY_SESSION",
        "CLAUDE_CODE_USE_BEDROCK",
    ]);
    // Hooks at rest: asking for the variables is asking for the gateway.
    let output = sb.visdom(sb.repo.path()).arg("env").output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let script = stdout(&output);
    assert!(!script.contains("sk-personal"), "{script}");
    assert!(script.contains("gateway-key --console"), "{script}");
    assert!(script.contains("project `alpha`"), "{script}");

    let run = sourced(
        &sb,
        &format!("export ANTHROPIC_API_KEY=sk-mine CLAUDE_CODE_USE_BEDROCK=1\n{script}"),
        &format!("'{}' --verbose", agent.display()),
    );
    assert!(run.status.success(), "{}", stderr(&run));
    let recorded = lines(&log);
    let has = |line: &str| recorded.iter().any(|l| l == line);
    assert!(
        has(&format!("ANTHROPIC_BASE_URL={}", server.url)),
        "{recorded:?}"
    );
    assert!(has("ANTHROPIC_AUTH_TOKEN=sk-personal"), "{recorded:?}");
    assert!(has("ANTHROPIC_API_KEY unset"), "{recorded:?}");
    assert!(has("ANTHROPIC_MODEL=claude-sonnet"), "{recorded:?}");
    assert!(has("VISDOM_GATEWAY_SESSION=claude-code"), "{recorded:?}");
    assert!(has("CLAUDE_CODE_USE_BEDROCK unset"), "{recorded:?}");
    assert!(
        has("ANTHROPIC_CUSTOM_HEADERS=x-tracevault-agent: claude-code"),
        "{recorded:?}"
    );
    assert_eq!(args(&log), ["--verbose"]);
}

/// Codex takes its provider as options, so the script defines a `codex`
/// function that adds them to whatever it is called with.
#[test]
fn env_gives_codex_a_function_that_adds_the_gateway() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&["VISDOM_GATEWAY_API_KEY", "VISDOM_GATEWAY_SESSION"]);
    sb.write_user_config(&format!("[agents]\ncodex = \"{}\"\n", agent.display()));
    let output = sb
        .visdom(sb.repo.path())
        .args(["env", "--agent", "codex"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let script = stdout(&output);
    assert!(!script.contains("sk-personal"), "{script}");

    let run = sourced(&sb, &script, "codex exec 'say hi'");
    assert!(run.status.success(), "{}", stderr(&run));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_API_KEY=sk-personal".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_SESSION=codex".to_string()),
        "{recorded:?}"
    );
    let args = args(&log);
    assert!(
        args.contains(&"model_provider=\"visdom-gateway\"".to_string()),
        "{args:?}"
    );
    assert!(
        args.iter().any(|a| a
            == &format!(
                "model_providers.visdom-gateway.base_url=\"{}/v1\"",
                server.url
            )),
        "{args:?}"
    );
    assert_eq!(&args[args.len() - 2..], ["exec", "say hi"], "{args:?}");
}

/// Where the workspace keeps sessions off the gateway there is nothing to
/// set, and nothing is printed for a shell to run.
#[test]
fn env_prints_nothing_where_the_workspace_keeps_sessions_on_hooks() {
    let settings = policy("direct");
    let server = MockServer::start(&[SUITE, ("GET /api/v1/workspace/settings", 200, &settings)]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let output = sb.visdom(sb.repo.path()).arg("env").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("AI traffic policy"),
        "{}",
        stderr(&output)
    );
}

/// A setting left out of the config is taken from the environment: the
/// project among several, and the model alias.
#[test]
fn the_project_and_the_model_can_come_from_the_environment() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        TWO_PROJECTS,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    // Several projects and nobody said which: no gateway session.
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .output()
        .unwrap();
    assert!(
        stderr(&output).contains("VISDOM_GATEWAY_PROJECT"),
        "{}",
        stderr(&output)
    );
    assert!(lines(&log).contains(&"VISDOM_GATEWAY_SESSION unset".to_string()));
    std::fs::remove_file(&log).unwrap();

    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .env("VISDOM_GATEWAY_PROJECT", "beta")
        .env("VISDOM_GATEWAY_MODEL", "gpt-general")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"ANTHROPIC_MODEL=gpt-general".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()),
        "{recorded:?}"
    );
}

/// `visdom init` leaves the gateway ready: the mode asked for is kept, the
/// model alias is written down, a key is issued and tried, and what was set
/// up is shown with where each setting comes from.
#[test]
fn init_leaves_the_gateway_ready_and_says_where_its_settings_are() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stdout(&output);
    assert!(said.contains("AI Gateway ready for Claude Code"), "{said}");
    for line in [
        "published by the tracing server",
        "project under [gateway]",
        "claude_code_model under [gateway]",
        "VISDOM_GATEWAY_PROJECT",
        "source <(visdom env)",
    ] {
        assert!(said.contains(line), "{line}: {said}");
    }
    assert!(!said.contains("sk-personal"), "{said}");
    // What was settled is in the config: the next `visdom` needs no option.
    let config = std::fs::read_to_string(sb.user_config()).unwrap();
    assert!(config.contains("tracing_mode = \"gateway\""), "{config}");
    // The only project open today too: one more opened later changes nothing.
    assert!(config.contains("project = \"alpha\""), "{config}");
    assert!(
        config.contains("claude_code_model = \"claude-sonnet\""),
        "{config}"
    );
    assert_eq!(count(&server, "POST /api/me/keys"), 1);
    assert_eq!(count(&server, "GET /v1/models"), 1);

    let (agent, log) = sb.recording_agent(&VARIABLES);
    let mut config = std::fs::read_to_string(sb.user_config()).unwrap();
    config.push_str(&format!(
        "\n[agents]\nclaude_code = \"{}\"\n",
        agent.display()
    ));
    sb.write_user_config(&config);
    let output = sb.visdom(sb.repo.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()),
        "{recorded:?}"
    );
    // The key issued by init is the one used.
    assert_eq!(count(&server, "POST /api/me/keys"), 1);
}

/// A gateway that cannot be made ready fails init, with what to set and
/// where: init does not end "done" on a setup whose first start would fail.
#[test]
fn init_fails_when_the_gateway_cannot_be_made_ready() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        TWO_PROJECTS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    // Nobody to ask which of the two projects.
    let output = sb.visdom(sb.repo.path()).arg("init").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains("the AI Gateway is not ready"), "{said}");
    assert!(said.contains("alpha, beta"), "{said}");
    assert!(said.contains("`project`"), "{said}");
    assert!(said.contains("VISDOM_GATEWAY_PROJECT"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));

    // Said in the environment, it is set up.
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        TWO_PROJECTS,
        ISSUE,
        MODELS,
    ]);
    sb.log_in(&server.url, PERSON_TOKEN);
    let output = sb
        .visdom(sb.repo.path())
        .arg("init")
        .env("VISDOM_GATEWAY_PROJECT", "beta")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stdout(&output);
    assert!(
        said.contains("VISDOM_GATEWAY_PROJECT in the environment"),
        "{said}"
    );
    assert!(said.contains("required by the workspace"), "{said}");
}

const CUSTOM_MODELS: (&str, u16, &str) = (
    "GET /v1/models",
    200,
    r#"{"object":"list","data":[{"id":"team-assistant"},{"id":"team-fast"}]}"#,
);

/// A gateway whose aliases say nothing about the agent, and nobody to ask
/// which to use: the agent would ask for its own default, which the project
/// does not have. That is not a gateway left ready, nor one to hand out
/// variables for.
#[test]
fn init_and_env_fail_without_a_model_alias_to_ask_for() {
    let settings = policy("per_agent");
    let routes = [
        SUITE,
        ("GET /api/v1/workspace/settings", 200, settings.as_str()),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        CUSTOM_MODELS,
    ];
    let server = MockServer::start(&routes);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains("the AI Gateway is not ready"), "{said}");
    assert!(said.contains("team-assistant, team-fast"), "{said}");
    assert!(said.contains("claude_code_model"), "{said}");
    assert!(said.contains("VISDOM_GATEWAY_MODEL"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));

    let output = sb.visdom(sb.repo.path()).arg("env").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("team-assistant"),
        "{}",
        stderr(&output)
    );

    // An alias the project does not have is no better than none.
    for command in ["init", "env"] {
        let output = sb
            .visdom(sb.repo.path())
            .args(["--mode", "gateway", command])
            .env("VISDOM_GATEWAY_MODEL", "claude-sonnet")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{command}: {}",
            stdout(&output)
        );
        let said = stderr(&output);
        assert!(said.contains("`claude-sonnet`"), "{command}: {said}");
        assert!(
            said.contains("VISDOM_GATEWAY_MODEL in the environment"),
            "{said}"
        );
        assert!(said.contains("team-assistant, team-fast"), "{said}");
        assert!(!stdout(&output).contains("ready"), "{command}");
    }

    // Named, it is ready.
    let output = sb
        .visdom(sb.repo.path())
        .arg("init")
        .env("VISDOM_GATEWAY_MODEL", "team-assistant")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("VISDOM_GATEWAY_MODEL in the environment"),
        "{}",
        stdout(&output)
    );
}

/// What init settles has to be found by the next `visdom`: a config that
/// cannot be written is a failed init, not a summary of a setup that is gone
/// when the command ends.
#[cfg(unix)]
#[test]
fn init_fails_when_what_it_settled_cannot_be_saved() {
    use std::os::unix::fs::PermissionsExt;
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    sb.write_user_config("agent = \"claude-code\"\n");
    let config = sb.user_config();
    let read_only = std::fs::Permissions::from_mode(0o444);
    std::fs::set_permissions(&config, read_only).unwrap();
    let output = sb.visdom(sb.repo.path()).arg("init").output().unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
    if std::fs::read_to_string(&config)
        .unwrap()
        .contains("[gateway]")
    {
        // Running as root: nothing is read-only.
        return;
    }
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains("could not be saved"), "{said}");
    assert!(said.contains("VISDOM_GATEWAY_PROJECT"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));

    // The mode asked for is such a setting too.
    sb.write_user_config("[gateway]\nproject = \"alpha\"\nclaude_code_model = \"claude-sonnet\"\n");
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    sb.log_in(&server.url, PERSON_TOKEN);
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o444)).unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "init"])
        .output()
        .unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains("tracing mode could not be saved"), "{said}");
    assert!(said.contains("VISDOM_TRACING_MODE=gateway"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));
}

/// A variable that is set wins over the files: the project over the
/// repository's and the user's, the model over the user's.
#[test]
fn the_environment_wins_over_the_config_files() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        TWO_PROJECTS,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let mut config = std::fs::read_to_string(sb.user_config()).unwrap();
    config.push_str("\n[gateway]\nproject = \"alpha\"\nclaude_code_model = \"claude-sonnet\"\n");
    sb.write_user_config(&config);
    std::fs::create_dir_all(sb.repo.path().join(".visdom")).unwrap();
    std::fs::write(
        sb.repo.path().join(".visdom/config.toml"),
        "[gateway]\nproject = \"alpha\"\n",
    )
    .unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .env("VISDOM_GATEWAY_PROJECT", "beta")
        .env("VISDOM_GATEWAY_MODEL", "gpt-general")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"ANTHROPIC_MODEL=gpt-general".to_string()),
        "{recorded:?}"
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.route == "POST /api/me/keys" && r.body.contains("p-2")),
        "{:?}",
        server.routes()
    );
}

/// A model alias the project no longer has does not stop a launch — the
/// gateway refuses the request, and the developer was told why.
#[test]
fn a_launch_warns_about_a_model_alias_the_project_does_not_have() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway"])
        .env("VISDOM_GATEWAY_MODEL", "removed-alias")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains("`removed-alias` is not among"), "{said}");
    assert!(said.contains("gpt-general, claude-sonnet"), "{said}");
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"ANTHROPIC_MODEL=removed-alias".to_string()),
        "{recorded:?}"
    );
}

/// `visdom --mode gateway init` keeps the mode in the user config. Where the
/// repository's config (or the environment) says otherwise, that wins at the
/// next `visdom`: init says so instead of calling the setup done.
#[test]
fn init_fails_when_the_mode_it_saves_would_be_overruled() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    std::fs::create_dir_all(sb.repo.path().join(".visdom")).unwrap();
    std::fs::write(
        sb.repo.path().join(".visdom/config.toml"),
        "tracing_mode = \"hooks\"\n",
    )
    .unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains(".visdom/config.toml"), "{said}");
    assert!(said.contains("hooks"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));
}

/// `visdom init --global` is the whole setup too, for the machine: bazaar is
/// registered for all of the user's projects, and the gateway is left ready.
#[test]
fn a_machine_wide_init_sets_up_bazaar_and_the_gateway_too() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.recording_agent(&[]);
    sb.write_user_config(&format!(
        "bazaar_url = \"https://context.example.com/mcp/remote\"\n\n[agents]\nclaude_code = \"{}\"\n",
        agent.display()
    ));
    // Not in a repository: a machine-wide setup needs none.
    let elsewhere = tempfile::tempdir().unwrap();
    let output = sb
        .visdom(elsewhere.path())
        .args(["init", "--global"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stdout(&output);
    assert!(said.contains("AI Gateway ready for Claude Code"), "{said}");
    let args = args(&log);
    let scope = args.iter().position(|a| a == "--scope").expect("mcp add");
    assert_eq!(args[scope + 1], "user", "{args:?}");
}

/// A folder of checkouts set up as a workspace keeps its gateway project in
/// its own `.visdom/config.toml`, which applies in it and below it although
/// it is no git checkout.
#[test]
fn a_workspace_folder_names_its_own_gateway_project() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        TWO_PROJECTS,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".visdom")).unwrap();
    std::fs::write(
        workspace.path().join(".visdom/config.toml"),
        "tracing_mode = \"gateway\"\n\n[gateway]\nproject = \"beta\"\n",
    )
    .unwrap();
    let below = workspace.path().join("notes");
    std::fs::create_dir_all(&below).unwrap();
    let output = sb.visdom(&below).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(
        recorded.contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()),
        "{recorded:?} {}",
        stderr(&output)
    );
    // The key is the workspace's project's.
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.route == "POST /api/me/keys" && r.body.contains("p-2")),
        "{:?}",
        server.routes()
    );
}

/// `visdom init --workspace` binds the folder to its project and then goes
/// on with the rest of the setup, like any other init.
#[test]
fn a_workspace_init_binds_the_folder_and_sets_up_the_gateway() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        (
            "GET /api/v1/projects",
            200,
            r#"[{"id":"11111111-2222-3333-4444-555555555555","name":"my-platform"}]"#,
        ),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    // The developer's own default, from an earlier setup.
    sb.write_user_config("[gateway]\nproject = \"alpha\"\n");
    let folder = tempfile::tempdir().unwrap();
    let output = sb
        .visdom(folder.path())
        .args(["init", "--workspace", "--project", "my-platform"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // The folder keeps its gateway project itself: a later change of the
    // developer's default does not move it.
    let own = std::fs::read_to_string(folder.path().join(".visdom/config.toml")).unwrap();
    assert!(own.contains("project = \"alpha\""), "{own}");
    assert!(
        stdout(&output).contains(".visdom/config.toml"),
        "{}",
        stdout(&output)
    );
    let bound = std::fs::read_to_string(folder.path().join(".visdom/tracing.toml")).unwrap();
    assert!(
        bound.contains("11111111-2222-3333-4444-555555555555"),
        "{bound}"
    );
    let said = stdout(&output);
    assert!(said.contains("AI Gateway ready for Claude Code"), "{said}");
    // Said with the flag, it is `tracevault init --workspace` as it is: the
    // machine-wide hooks are not installed behind the developer's back.
    let hooks =
        std::fs::read_to_string(sb.home.path().join(".claude/settings.json")).unwrap_or_default();
    assert!(!hooks.contains(" stream --event"), "{hooks}");
}

const PROJECTS: (&str, u16, &str) = (
    "GET /api/v1/projects",
    200,
    r#"[{"id":"11111111-2222-3333-4444-555555555555","name":"my-platform"}]"#,
);

/// A project whose slug is another one's id is written down by its own id:
/// the slug would name the other one the next time.
#[test]
fn a_workspace_keeps_a_project_whose_slug_is_anothers_id_by_its_id() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        PROJECTS,
        SETTINGS,
        (
            "GET /api/me/keys",
            200,
            r#"{"hours":24,"projects":[{"id":"p-1","slug":"p-2","name":"Alpha","budget":null},{"id":"p-2","slug":"beta","name":"Beta","budget":null}],"keys":[]}"#,
        ),
        ISSUE,
        MODELS,
    ]);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    sb.write_user_config("[gateway]\nproject = \"p-1\"\n");
    let folder = tempfile::tempdir().unwrap();
    let output = sb
        .visdom(folder.path())
        .args(["init", "--workspace", "--project", "my-platform"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let own = std::fs::read_to_string(folder.path().join(".visdom/config.toml")).unwrap();
    assert!(own.contains("project = \"p-1\""), "{own}");
}

/// A workspace may be a checkout's top level: its gateway project is kept in
/// that checkout's `.visdom/config.toml` — the inherited one written down,
/// one already named there (an empty value is none) left as it is.
#[test]
fn a_workspace_at_a_checkouts_top_level_keeps_its_gateway_project_there() {
    let settings = policy("enforced");
    let routes = [
        SUITE,
        ("GET /api/v1/workspace/settings", 200, settings.as_str()),
        PROJECTS,
        SETTINGS,
        TWO_PROJECTS,
        ISSUE,
        MODELS,
    ];
    let init = |sb: &Sandbox| {
        sb.visdom(sb.repo.path())
            .args(["init", "--workspace", "--project", "my-platform"])
            .output()
            .unwrap()
    };
    let own =
        |sb: &Sandbox| std::fs::read_to_string(sb.repo.path().join(".visdom/config.toml")).unwrap();

    for before in [None, Some("[gateway]\nproject = \"  \"\n")] {
        let server = MockServer::start(&routes);
        let sb = Sandbox::new();
        sb.log_in(&server.url, PERSON_TOKEN);
        sb.write_user_config("[gateway]\nproject = \"alpha\"\n");
        if let Some(before) = before {
            std::fs::create_dir_all(sb.repo.path().join(".visdom")).unwrap();
            std::fs::write(sb.repo.path().join(".visdom/config.toml"), before).unwrap();
        }
        let output = init(&sb);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(
            own(&sb).contains("project = \"alpha\""),
            "{before:?}: {}",
            own(&sb)
        );
    }

    let server = MockServer::start(&routes);
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    sb.write_user_config("[gateway]\nproject = \"alpha\"\n");
    std::fs::create_dir_all(sb.repo.path().join(".visdom")).unwrap();
    std::fs::write(
        sb.repo.path().join(".visdom/config.toml"),
        "[gateway]\nproject = \"beta\"\n",
    )
    .unwrap();
    let output = init(&sb);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(own(&sb).contains("project = \"beta\""), "{}", own(&sb));
    assert!(!own(&sb).contains("alpha"), "{}", own(&sb));
}

/// A folder's new config comes before one further up. Where that one chose
/// the gateway, the choice is carried into the new file, so that the folder
/// does not fall back to hooks after an init that called the gateway ready.
#[test]
fn a_workspaces_new_config_keeps_the_mode_chosen_further_up() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        PROJECTS,
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let above = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(above.path().join(".visdom")).unwrap();
    std::fs::write(
        above.path().join(".visdom/config.toml"),
        "tracing_mode = \"gateway\"\n",
    )
    .unwrap();
    let folder = above.path().join("platform");
    std::fs::create_dir_all(&folder).unwrap();
    let output = sb
        .visdom(&folder)
        .args(["init", "--workspace", "--project", "my-platform"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("AI Gateway ready"),
        "{}",
        stdout(&output)
    );
    let own = std::fs::read_to_string(folder.join(".visdom/config.toml")).unwrap();
    assert!(own.contains("tracing_mode = \"gateway\""), "{own}");
    assert!(own.contains("project = \"alpha\""), "{own}");

    let output = sb.visdom(&folder).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        lines(&log).contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()),
        "{:?}",
        lines(&log)
    );
}

/// Who pays, named further up, is kept in a workspace folder's new config
/// too: otherwise that file would hide it and the project would pay.
#[test]
fn a_workspaces_new_config_keeps_the_billing_chosen_further_up() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        PROJECTS,
        SUB_SETTINGS,
        SUB_PROJECT,
        SUB_ISSUE,
        MODELS,
    ]);
    let (sb, log) = sandbox(&server);
    let above = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(above.path().join(".visdom")).unwrap();
    std::fs::write(
        above.path().join(".visdom/config.toml"),
        "tracing_mode = \"gateway\"\n\n[gateway]\nbilling = \"subscription\"\n",
    )
    .unwrap();
    let folder = above.path().join("platform");
    std::fs::create_dir_all(&folder).unwrap();
    let output = sb
        .visdom(&folder)
        .args(["init", "--workspace", "--project", "my-platform"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let own = std::fs::read_to_string(folder.join(".visdom/config.toml")).unwrap();
    assert!(own.contains("billing = \"subscription\""), "{own}");

    // Still the subscription: Claude Code is started on it, and only a
    // subscription key was ever asked for.
    let output = sb.visdom(&folder).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(lines(&log).contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()));
    for asked in server.requests() {
        if asked.route == "POST /api/me/keys" {
            assert!(
                asked.body.contains(r#""billing":"subscription""#),
                "{}",
                asked.body
            );
        }
    }
    let args = args(&log);
    assert!(!args[1].starts_with('{'), "settings in a file: {args:?}");
}

fn gateway_server(policy_name: &str) -> MockServer {
    let settings = policy(policy_name);
    MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ])
}

/// The console's settings of a gateway that takes subscription traffic.
const SUB_SETTINGS: (&str, u16, &str) = (
    "GET /api/settings",
    200,
    r#"{"llmGatewayUrl":"{URL}","mcpGatewayUrl":"{URL}","suite":[],"controlPlaneUrl":"{URL}","subscriptionTraffic":"allowed"}"#,
);
/// One project, whose models say which take a subscription call.
const SUB_PROJECT: (&str, u16, &str) = (
    "GET /api/me/keys",
    200,
    r#"{"hours":24,"projects":[{"id":"p-1","slug":"alpha","name":"Alpha","budget":null,"models":[{"alias":"gpt-general","subscription":false},{"alias":"claude-sonnet","subscription":true}]}],"keys":[]}"#,
);

/// A gateway that takes subscription traffic, whose console issues a
/// subscription key first, then an ordinary one, and whose LLM endpoint
/// answers messages.
fn subscription_server(policy_name: &str) -> MockServer {
    let settings = policy(policy_name);
    MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SUB_SETTINGS,
        SUB_PROJECT,
        SUB_ISSUE,
        ISSUE,
        MODELS,
        MESSAGES,
    ])
}

fn finding(output: &std::process::Output, id: &str) -> serde_json::Value {
    let json: serde_json::Value =
        serde_json::from_str(&stdout(output)).unwrap_or_else(|e| panic!("{e}: {}", stdout(output)));
    json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no {id} in {json}"))
}

/// `visdom --mode gateway --billing subscription init` saves who pays without
/// asking, gets a subscription key and shows it with its source; the next
/// `visdom` starts Claude Code on it, `--billing project` on the project.
#[test]
fn init_saves_the_billing_given_on_the_command_line() {
    let server = subscription_server("per_agent");
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "subscription", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stdout(&output);
    assert!(said.contains("AI Gateway ready for Claude Code"), "{said}");
    assert!(said.contains("my Claude subscription"), "{said}");
    assert!(said.contains("(--billing)"), "{said}");
    assert!(said.contains("a subscription key"), "{said}");
    assert!(!said.to_lowercase().contains("terms"), "{said}");
    let config = std::fs::read_to_string(sb.user_config()).unwrap();
    assert!(config.contains("billing = \"subscription\""), "{config}");
    assert!(config.contains("tracing_mode = \"gateway\""), "{config}");
    assert!(lines(&log).is_empty(), "`auth status` is not a run");

    let output = sb.visdom(sb.repo.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let recorded = lines(&log);
    assert!(recorded.contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()));
    assert!(
        recorded.contains(&"CLAUDE_CODE_API_KEY_HELPER_TTL_MS unset".to_string()),
        "no key helper: {recorded:?}"
    );
    assert_eq!(count(&server, "POST /api/me/keys"), 1, "init's key is kept");
    // `--billing project` for one run starts it, paid by the project.
    let output = sb
        .visdom(sb.repo.path())
        .args(["--billing", "project"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(lines(&log).contains(&"VISDOM_GATEWAY_SESSION=claude-code".to_string()));
}

/// A billing saved earlier is used by `init` without asking, and shown with
/// the file it comes from; `doctor` reports it too.
#[test]
fn init_and_doctor_show_a_saved_billing_and_where_it_is() {
    let server = gateway_server("enforced");
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    sb.write_user_config("[gateway]\nbilling = \"project\"\n");
    let output = sb.visdom(sb.repo.path()).arg("init").output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let said = stdout(&output);
    assert!(said.contains("project (gateway key)"), "{said}");
    assert!(said.contains("billing under [gateway] in"), "{said}");
    assert!(!said.contains("not available"), "{said}");

    // `enforced` is satisfied by a subscription too: reported, not refused.
    sb.write_user_config("[gateway]\nbilling = \"subscription\"\n");
    let output = sb
        .visdom(sb.repo.path())
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let billing = finding(&output, "gateway.billing");
    assert_eq!(billing["severity"], "ok", "{billing}");
    let message = billing["message"].as_str().unwrap();
    assert!(message.contains("billing under [gateway] in"), "{message}");
    assert!(
        message.contains("your Claude subscription pays"),
        "{message}"
    );
    // The environment comes before the file.
    let output = sb
        .visdom(sb.repo.path())
        .args(["doctor", "--json"])
        .env("VISDOM_GATEWAY_BILLING", "project")
        .output()
        .unwrap();
    let billing = finding(&output, "gateway.billing");
    assert_eq!(billing["severity"], "ok", "{billing}");
    assert!(billing["message"]
        .as_str()
        .unwrap()
        .contains("VISDOM_GATEWAY_BILLING in the environment"));
    // A blank variable is not set; one that names nothing is an error.
    let output = sb
        .visdom(sb.repo.path())
        .args(["doctor", "--json"])
        .env("VISDOM_GATEWAY_BILLING", " ")
        .output()
        .unwrap();
    let billing = finding(&output, "gateway.billing");
    let message = billing["message"].as_str().unwrap();
    assert!(
        message.starts_with("billing = subscription (billing under [gateway] in"),
        "the file's, not the blank variable's: {message}"
    );
    let output = sb
        .visdom(sb.repo.path())
        .args(["doctor", "--json"])
        .env("VISDOM_GATEWAY_BILLING", "free")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("VISDOM_GATEWAY_BILLING"),
        "{}",
        stderr(&output)
    );
}

/// A subscription outside the gateway, or for Codex, is an error that says
/// why, and nothing is started or saved.
#[test]
fn a_subscription_where_it_cannot_be_used_is_refused() {
    let server = gateway_server("per_agent");
    let (sb, log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "hooks", "--billing", "subscription"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains("hooks tracing has no gateway key"), "{said}");
    assert!(lines(&log).is_empty(), "the agent must not have run");

    let output = sb
        .visdom(sb.repo.path())
        .args([
            "--agent",
            "codex",
            "--mode",
            "gateway",
            "--billing",
            "subscription",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("not supported yet for Codex"),
        "{}",
        stderr(&output)
    );

    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "hooks", "--billing", "subscription", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let config = std::fs::read_to_string(sb.user_config()).unwrap();
    assert!(!config.contains("billing"), "{config}");

    let output = sb
        .visdom(sb.repo.path())
        .args([
            "doctor",
            "--json",
            "--mode",
            "hooks",
            "--billing",
            "subscription",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(finding(&output, "gateway.billing")["severity"], "error");
}

/// Where the repository's config names who pays, a different `--billing`
/// saved by init would not be used by a plain `visdom`: init says so.
#[test]
fn init_fails_when_the_billing_it_saves_would_be_overruled() {
    let server = gateway_server("per_agent");
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    std::fs::create_dir_all(sb.repo.path().join(".visdom")).unwrap();
    std::fs::write(
        sb.repo.path().join(".visdom/config.toml"),
        "[gateway]\nbilling = \"project\"\n",
    )
    .unwrap();
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "subscription", "init"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = stderr(&output);
    assert!(said.contains(".visdom/config.toml"), "{said}");
    assert!(!stdout(&output).contains("AI Gateway ready"));
}

/// `visdom env` with the subscription: no bearer token; the subscription key
/// goes into the custom headers through `visdom gateway-key --billing
/// subscription`, so the script holds no secret. A Claude Code started from
/// that shell keeps its login. Codex is refused outright.
#[test]
fn env_sends_a_claude_on_its_subscription_through_the_gateway() {
    let server = subscription_server("per_agent");
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let output = sb
        .visdom(sb.repo.path())
        .args(["--billing", "subscription", "env"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let script = stdout(&output);
    assert!(!script.contains("sk-subscription"), "{script}");
    assert!(!script.contains("ANTHROPIC_AUTH_TOKEN="), "{script}");
    assert!(script.contains("--billing subscription"), "{script}");
    let (agent, log) = sb.fake_claude_code();
    let run = sourced(
        &sb,
        &format!("export ANTHROPIC_API_KEY=sk-mine ANTHROPIC_AUTH_TOKEN=tok-mine\n{script}"),
        &format!("'{}' -p hi", agent.display()),
    );
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(fake_runs(&log)[0]["status"], 200);
    let sent = last_message(&server);
    assert_eq!(
        sent.authorization.as_deref(),
        Some(format!("Bearer {FAKE_LOGIN_TOKEN}").as_str())
    );
    assert_eq!(sent.header("x-litellm-api-key"), ["Bearer sk-subscription"]);
    assert_eq!(count(&server, "POST /api/me/keys"), 1, "the kept key");
    let output = sb
        .visdom(sb.repo.path())
        .args(["env", "--agent", "codex"])
        .env("VISDOM_GATEWAY_BILLING", "subscription")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("not supported yet for Codex"),
        "{}",
        stderr(&output)
    );
}

/// Codex is not asked who pays, but `--billing project` given to its init is
/// kept: a subscription saved earlier (for Claude Code) would otherwise stop
/// every Codex launch.
#[test]
fn codex_init_keeps_an_explicit_project_billing() {
    let server = gateway_server("per_agent");
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    sb.write_user_config("[gateway]\nbilling = \"subscription\"\n");
    let output = sb
        .visdom(sb.repo.path())
        .args([
            "--mode",
            "gateway",
            "--billing",
            "project",
            "init",
            "--agent",
            "codex",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let config = std::fs::read_to_string(sb.user_config()).unwrap();
    assert!(config.contains("billing = \"project\""), "{config}");
    assert!(stdout(&output).contains("AI Gateway ready for Codex"));
}

/// The runs [`Sandbox::fake_claude_code`] logged, one JSON object each.
fn fake_runs(log: &Path) -> Vec<serde_json::Value> {
    lines(log)
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The last `POST /v1/messages` the gateway got.
fn last_message(server: &MockServer) -> common::http::Recorded {
    server
        .requests()
        .into_iter()
        .rfind(|r| r.route == "POST /v1/messages")
        .expect("a message was sent")
}

/// A sandbox logged in to `server` whose Claude Code is the stand-in that
/// sends one request, and whose developer has a key helper and a key of
/// their own in Claude Code's user settings.
fn subscription_sandbox(server: &MockServer) -> (Sandbox, std::path::PathBuf) {
    let sb = Sandbox::new();
    sb.log_in(&server.url, PERSON_TOKEN);
    let (agent, log) = sb.fake_claude_code();
    sb.write_user_config(&format!(
        "[agents]\nclaude_code = \"{}\"\n",
        agent.display()
    ));
    let claude = sb.home.path().join(".claude");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        claude.join("settings.json"),
        r#"{"apiKeyHelper":"echo sk-dev-helper","env":{"ANTHROPIC_API_KEY":"sk-dev-settings"}}"#,
    )
    .unwrap();
    (sb, log)
}

/// Where a launch writes its private settings in the sandbox.
fn private_dir(sb: &Sandbox) -> std::path::PathBuf {
    sb.home.path().join(".local/state/visdom")
}

fn settings_files(sb: &Sandbox) -> Vec<String> {
    std::fs::read_dir(private_dir(sb))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("claude-settings-"))
                .collect()
        })
        .unwrap_or_default()
}

/// `billing = subscription`: Claude Code keeps its claude.ai login, so the
/// request carries the subscription token as it is, and the subscription key
/// in `x-litellm-api-key`. Nothing of the developer's own — a key helper or a
/// key in their Claude settings, keys in the environment, a stale gateway
/// header — takes over. The key is on no command line: the settings are in a
/// file only the user can read, removed when the agent exits.
#[test]
fn a_subscription_session_keeps_the_login_and_sends_the_key_in_a_header() {
    let server = subscription_server("per_agent");
    let (sb, log) = subscription_sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args([
            "--mode",
            "gateway",
            "--billing",
            "subscription",
            "--",
            "-p",
            "hi",
        ])
        .env("ANTHROPIC_API_KEY", "sk-dev-env")
        .env("ANTHROPIC_AUTH_TOKEN", "tok-dev-env")
        .env(
            "ANTHROPIC_CUSTOM_HEADERS",
            "x-litellm-api-key: Bearer sk-stale\nx-team: blue",
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let sent = last_message(&server);
    assert_eq!(
        sent.authorization.as_deref(),
        Some(format!("Bearer {FAKE_LOGIN_TOKEN}").as_str()),
        "the login's token, untouched"
    );
    assert_eq!(sent.header("x-litellm-api-key"), ["Bearer sk-subscription"]);
    assert!(sent.header("x-api-key").is_empty(), "{:?}", sent.headers);
    assert_eq!(sent.header("x-tracevault-agent"), ["claude-code"]);
    assert_eq!(sent.header("x-team"), ["blue"]);
    assert_eq!(sent.header("x-tracevault-session").len(), 1);

    let run = &fake_runs(&log)[0];
    assert_eq!(run["status"], 200);
    assert_eq!(run["settings"]["apiKeyHelper"], "", "no key helper");
    assert_eq!(run["settings_mode"], "0o600");
    assert_eq!(run["settings_left"], true, "there while the agent ran");
    let path = run["settings_path"].as_str().unwrap();
    assert!(
        path.starts_with(&private_dir(&sb).to_string_lossy().into_owned()),
        "{path}"
    );
    let args: Vec<String> = serde_json::from_value(run["args"].clone()).unwrap();
    assert!(
        !args.iter().any(|a| a.contains("sk-subscription")),
        "{args:?}"
    );
    assert_eq!(args[args.len() - 2..], ["-p", "hi"]);
    assert!(settings_files(&sb).is_empty(), "removed when it exited");

    // Asked for as a subscription key, and checked on the LLM gateway with
    // it as the bearer token.
    let issued: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.route == "POST /api/me/keys")
        .collect();
    assert_eq!(issued.len(), 1);
    assert_eq!(
        issued[0].body,
        r#"{"projectId":"p-1","billing":"subscription"}"#
    );
    let models = server
        .requests()
        .into_iter()
        .find(|r| r.route == "GET /v1/models")
        .unwrap();
    assert_eq!(
        models.authorization.as_deref(),
        Some("Bearer sk-subscription")
    );

    // The same stand-in paid by the project: the key helper's key is sent
    // instead of the login — so the one above is the subscription's doing.
    let output = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "project"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let sent = last_message(&server);
    assert_eq!(sent.header("x-api-key"), ["sk-personal"]);
    assert!(sent.header("x-litellm-api-key").is_empty());
    assert_eq!(sent.authorization, None);
}

/// A second `visdom` started while the first runs gets the kept subscription
/// key and its own settings file; the first one's key is not revoked and its
/// file is not touched, so it carries on.
#[test]
fn a_second_subscription_session_does_not_break_the_first() {
    let server = subscription_server("per_agent");
    let (sb, log) = subscription_sandbox(&server);
    let go = sb.home.path().join("go");
    let first = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "subscription"])
        .env("FAKE_CLAUDE_WAIT_FOR", &go)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while settings_files(&sb).is_empty() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the first session did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let second = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "subscription"])
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert_eq!(
        settings_files(&sb).len(),
        1,
        "the first one's is still there"
    );
    std::fs::write(&go, "").unwrap();
    let first = first.wait_with_output().unwrap();
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));

    let runs = fake_runs(&log);
    assert_eq!(runs.len(), 2);
    for run in &runs {
        assert_eq!(run["status"], 200, "{run}");
        assert_eq!(run["settings_left"], true, "{run}");
    }
    assert_ne!(runs[0]["settings_path"], runs[1]["settings_path"]);
    let messages: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.route == "POST /v1/messages")
        .collect();
    assert_eq!(messages.len(), 2);
    for sent in &messages {
        assert_eq!(sent.header("x-litellm-api-key"), ["Bearer sk-subscription"]);
    }
    assert_eq!(count(&server, "POST /api/me/keys"), 1, "one key, shared");
    assert!(
        !server.routes().iter().any(|r| r.starts_with("DELETE")),
        "nothing revoked"
    );
    assert!(settings_files(&sb).is_empty());
}

/// `visdom gateway-key --billing subscription` hands out the kept
/// subscription key until a week before it expires, then a new one — and
/// the old one is not revoked, and stays kept for logout to revoke.
#[test]
fn the_subscription_key_is_renewed_a_week_before_it_expires() {
    let server = MockServer::start(&[SUB_ISSUE]);
    let (sb, _log) = sandbox(&server);
    let store = sb.home.path().join(".config/visdom/gateway-keys.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let kept = |days: u64| {
        serde_json::json!([{
            "console_url": server.url, "project_id": "p-1", "account": "",
            "secret": "sk-sub-old", "expires_at": now + days * 86_400,
            "billing": "subscription", "id": "old-id",
        }])
        .to_string()
    };
    let helper = || {
        sb.visdom(sb.repo.path())
            .args([
                "gateway-key",
                "--console",
                &server.url,
                "--project",
                "p-1",
                "--billing",
                "subscription",
            ])
            .output()
            .unwrap()
    };
    std::fs::write(&store, kept(8)).unwrap();
    assert_eq!(stdout(&helper()), "sk-sub-old\n");
    assert!(server.requests().is_empty());

    std::fs::write(&store, kept(6)).unwrap();
    let output = helper();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "sk-subscription\n");
    let asked = server.requests();
    assert_eq!(asked.len(), 1);
    assert_eq!(
        asked[0].body,
        r#"{"projectId":"p-1","billing":"subscription"}"#
    );
    let kept = std::fs::read_to_string(&store).unwrap();
    assert!(
        kept.contains("sk-sub-old") && kept.contains("sk-subscription"),
        "{kept}"
    );
    // An ordinary key is another kind: the subscription key is not it.
    let plain = MockServer::start(&[ISSUE]);
    let output = sb
        .visdom(sb.repo.path())
        .args(["gateway-key", "--console", &plain.url, "--project", "p-1"])
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "sk-personal\n");
}

/// `visdom logout` revokes the kept subscription key at the console (as the
/// person) before it forgets it.
#[test]
fn logging_out_revokes_the_kept_subscription_key() {
    let server = MockServer::start(&[SUB_ISSUE, ("DELETE /api/me/keys/sub-hash-1", 204, "")]);
    let (sb, _log) = sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .args([
            "gateway-key",
            "--console",
            &server.url,
            "--project",
            "p-1",
            "--billing",
            "subscription",
        ])
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "sk-subscription\n", "{}", stderr(&output));
    let store = sb.home.path().join(".config/visdom/gateway-keys.json");
    assert!(store.exists());
    let output = sb.visdom(sb.repo.path()).arg("logout").output().unwrap();
    let revoked: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.route.starts_with("DELETE"))
        .collect();
    assert_eq!(revoked.len(), 1, "{}", stderr(&output));
    assert_eq!(revoked[0].route, "DELETE /api/me/keys/sub-hash-1");
    assert_eq!(
        revoked[0].authorization.as_deref(),
        Some("Bearer person-access-token")
    );
    assert!(!store.exists(), "the keys go with the login");
    assert!(
        !stderr(&output).contains("could not be revoked"),
        "{}",
        stderr(&output)
    );
}

/// Send `signal` (`-INT`, `-TERM`) to process `pid`.
fn signal(pid: u32, signal: &str) {
    let status = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Start a subscription session whose agent waits for `go`, and return once
/// the agent runs (it says so in `<go>.started`).
fn waiting_session(sb: &Sandbox, go: &Path) -> std::process::Child {
    let mut marker = go.as_os_str().to_owned();
    marker.push(".started");
    let marker = std::path::PathBuf::from(marker);
    let _ = std::fs::remove_file(&marker);
    let child = sb
        .visdom(sb.repo.path())
        .args(["--mode", "gateway", "--billing", "subscription"])
        .env("FAKE_CLAUDE_WAIT_FOR", go)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !marker.exists() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the session did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child
}

/// While the agent runs as its child, `visdom` waits out an interrupt (the
/// terminal sends it to the agent too, which decides), passes a termination
/// on to the agent, and removes the settings file however the agent ends.
#[test]
fn a_subscription_session_waits_out_an_interrupt_and_passes_a_termination_on() {
    let server = subscription_server("per_agent");
    let (sb, log) = subscription_sandbox(&server);
    let go = sb.home.path().join("go");

    // An interrupt to visdom alone: it keeps waiting, the agent finishes.
    let mut session = waiting_session(&sb, &go);
    signal(session.id(), "-INT");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(session.try_wait().unwrap().is_none(), "visdom still waits");
    std::fs::write(&go, "").unwrap();
    assert_eq!(exited(&mut session).code(), Some(0));
    assert_eq!(fake_runs(&log).len(), 1);
    assert!(settings_files(&sb).is_empty());

    // A termination: the agent gets it and ends by it, and visdom reports it
    // as a shell would.
    std::fs::remove_file(&go).unwrap();
    let mut session = waiting_session(&sb, &go);
    signal(session.id(), "-TERM");
    let status = exited(&mut session);
    assert_eq!(status.code(), Some(128 + 15), "{status:?}");
    assert_eq!(fake_runs(&log).len(), 1, "the agent did not get to send");
    assert!(
        settings_files(&sb).is_empty(),
        "removed after the agent ended"
    );
}

/// `child`'s exit status, within 20 seconds: a session that does not end is
/// killed and fails the test instead of hanging it.
fn exited(child: &mut std::process::Child) -> std::process::ExitStatus {
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > std::time::Duration::from_secs(20) {
            let _ = child.kill();
            panic!("the session did not end");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A sandbox for a gateway session in the Claude Desktop app: logged in to
/// `server`, the app installed, a stand-in for the terminal CLI and a
/// stand-in link opener. Returns the `PATH` to run with and the opener's log.
fn desktop_gateway_sandbox(
    server: &MockServer,
) -> (Sandbox, std::ffi::OsString, std::path::PathBuf) {
    let (sb, _log) = sandbox(server);
    sb.fake_app();
    let (opener_dir, opener_log) = sb.fake_opener(0);
    let mut dirs = vec![opener_dir];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    (sb, std::env::join_paths(dirs).unwrap(), opener_log)
}

fn desktop_gateway_server(policy_name: &str) -> MockServer {
    let settings = policy(policy_name);
    MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        MODELS,
    ])
}

fn generated_file(sb: &Sandbox) -> std::path::PathBuf {
    sb.home
        .path()
        .join(".local/state/visdom/claude-desktop-gateway.json")
}

/// Put `config` where the app keeps the configuration it has applied.
fn apply_in_the_app(sb: &Sandbox, config: &serde_json::Value) {
    let library = sb.home.path().join(".config/Claude-3p/configLibrary");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::write(library.join("cfg-1.json"), config.to_string()).unwrap();
    std::fs::write(
        library.join("_meta.json"),
        serde_json::json!({ "appliedId": "cfg-1" }).to_string(),
    )
    .unwrap();
}

fn desktop_gateway_launch(
    sb: &Sandbox,
    path: &std::ffi::OsStr,
    more: &[&str],
) -> std::process::Output {
    sb.visdom(sb.repo.path())
        .env("PATH", path)
        .args(["--surface", "desktop", "--mode", "gateway"])
        .args(more)
        .output()
        .unwrap()
}

/// The first launch: the app is not on the gateway, and nothing says it is.
/// The file to import is written (without a key), the steps are printed, the
/// app is opened so they can be done, and the exit code says "not yet".
#[test]
fn a_desktop_gateway_launch_writes_the_configuration_and_says_the_app_is_not_set_up() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(3), "{err}");

    let file = generated_file(&sb);
    let text = std::fs::read_to_string(&file).unwrap();
    let config: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(config["inferenceProvider"], "gateway");
    assert_eq!(config["inferenceGatewayBaseUrl"], server.url.as_str());
    assert_eq!(
        config["inferenceCredentialHelperArgs"],
        serde_json::json!(["gateway-key", "--console", server.url, "--project", "p-1"])
    );
    assert_eq!(config["inferenceCredentialHelperTtlSec"], 300);
    assert_eq!(
        config["inferenceModels"],
        serde_json::json!(["claude-sonnet", "gpt-general"])
    );
    let helper = config["inferenceCredentialHelper"].as_str().unwrap();
    assert!(Path::new(helper).is_absolute(), "{helper}");
    assert!(!text.contains("sk-personal"), "no key in the file: {text}");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    for part in [
        "Enable Developer Mode",
        "Import configuration…",
        "Relaunch now",
        "the app is NOT on the AI Gateway yet",
        "Choose this folder in the app:",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert!(err.contains(&file.display().to_string()), "{err}");
    assert!(!err.contains("sk-personal"), "{err}");
    assert!(!err.contains("requires the gateway"), "{err}");
    assert_eq!(lines(&opener_log), ["claude://code/new"]);
}

#[test]
fn where_the_workspace_requires_the_gateway_the_line_says_what_happens_until_the_import() {
    let server = desktop_gateway_server("enforced");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args(["--surface", "desktop"])
        .output()
        .unwrap();
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(3), "{err}");
    assert!(err.contains("The workspace requires the gateway"), "{err}");
    assert!(err.contains("do not go through it"), "{err}");
}

/// Once the developer has imported the file, the launch says what the app is
/// configured for: no more, since no session was seen using it.
#[test]
fn a_desktop_gateway_launch_into_an_app_that_is_set_up_says_so() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    assert_eq!(
        desktop_gateway_launch(&sb, &path, &[]).status.code(),
        Some(3)
    );
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(generated_file(&sb)).unwrap()).unwrap();
    apply_in_the_app(&sb, &config);

    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains(
            "opened Claude Desktop; the app is configured for the AI Gateway project \"alpha\"."
        ),
        "{err}"
    );
    assert!(!err.contains("went through"), "{err}");
    assert!(!err.contains("Import configuration"), "{err}");
    assert_eq!(lines(&opener_log).len(), 2);
}

/// The app has one project for every folder. In a repository of another one
/// the launch says so, clearly, and opens the app all the same.
#[test]
fn an_app_set_to_another_project_is_opened_with_a_warning() {
    let server = desktop_gateway_server("enforced");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": env!("CARGO_BIN_EXE_visdom"),
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", server.url, "--project", "p-other"],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    for part in [
        "warning: the Claude app is set to AI Gateway project \"p-other\"; this repository \
         belongs to \"alpha\".",
        "are billed and recorded under \"p-other\"",
        "still traced to this repository by the hooks",
        "To move the whole app to \"alpha\": visdom desktop config",
        "the app is configured for the AI Gateway project \"p-other\"",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert_eq!(lines(&opener_log), ["claude://code/new"]);
    // The app uses its own project's key: none was asked for this
    // repository's project, and no file to import was written.
    let issued: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|r| r.route == "POST /api/me/keys")
        .map(|r| r.body)
        .collect();
    assert_eq!(issued.len(), 1, "{issued:?}");
    assert!(issued[0].contains("p-other"), "{issued:?}");
    assert!(!generated_file(&sb).exists());
}

/// The app gets its key from the helper it is configured with, not from the
/// `visdom` that was just run: a helper that is gone gives the app no key,
/// whatever this repository's key does.
#[test]
fn an_app_whose_key_helper_fails_is_not_opened() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": "/nonexistent/old/visdom",
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", server.url, "--project", "p-1"],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(err.contains("CANNOT get an AI Gateway key"), "{err}");
    assert!(err.contains("/nonexistent/old/visdom"), "{err}");
    assert!(
        !err.contains("the app is configured for the AI Gateway project"),
        "{err}"
    );
    assert!(err.contains("visdom desktop config"), "{err}");
    // Not opened, and nothing asked of the gateway for this launch's sake.
    assert!(lines(&opener_log).is_empty(), "{:?}", lines(&opener_log));
    assert!(!generated_file(&sb).exists());
}

/// Any `visdom` helper on this gateway is the app's source of keys, also one
/// whose arguments `visdom` does not read a project from: when it fails the
/// app is not opened, whatever this repository's own key does.
#[test]
fn a_failing_helper_with_other_arguments_stops_the_launch_too() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": "/nonexistent/old/visdom",
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--project", "p-1", "--console", server.url, "--billing", "project"],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(err.contains("CANNOT get an AI Gateway key"), "{err}");
    assert!(lines(&opener_log).is_empty(), "{:?}", lines(&opener_log));
}

/// A helper that prints a key is not yet a gateway that takes it: the key
/// the app would send is tried on the gateway before the app is opened, also
/// for another project, where no key of this repository's is asked for.
#[test]
fn a_key_the_gateway_does_not_take_stops_the_launch() {
    let settings = policy("enforced");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 401, r#"{"error":"revoked"}"#),
    ]);
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": env!("CARGO_BIN_EXE_visdom"),
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", server.url, "--project", "p-other"],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(
        err.contains("cannot be used with the key the app is configured to show it"),
        "{err}"
    );
    assert!(!err.contains("sk-personal"), "{err}");
    assert!(lines(&opener_log).is_empty(), "{:?}", lines(&opener_log));
    // The rejected key was set aside and another asked for, once; all for
    // the app's project.
    let issued: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|r| r.route == "POST /api/me/keys")
        .map(|r| r.body)
        .collect();
    assert_eq!(issued.len(), 2, "{issued:?}");
    assert!(issued.iter().all(|b| b.contains("p-other")), "{issued:?}");
}

/// This gateway's address with no key and no key helper is not a credential
/// of somebody else's: the app has nothing to show the gateway.
#[test]
fn an_app_on_this_gateway_with_no_credential_is_not_set_up() {
    let server = desktop_gateway_server("enforced");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(3), "{err}");
    for part in [
        "with no key and no key helper",
        "Import configuration",
        "the app is NOT on the AI Gateway yet",
        "until then sessions in the app do not go through it",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert!(!err.contains("directly to Anthropic"), "{err}");
    assert!(!err.contains("credential that is not visdom's"), "{err}");
}

/// An app on this gateway with somebody else's key helper (an
/// administrator's) needs nothing of this repository's session: it is opened
/// although no key can be issued here, and no file is written for an import
/// nobody asked for.
#[test]
fn an_app_with_somebody_elses_helper_is_opened_without_a_key_of_this_repository() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ("POST /api/me/keys", 403, r#"{"error":"no key for you"}"#),
        MODELS,
    ]);
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": "/opt/corp/get-key",
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(err.contains("credential that is not visdom's"), "{err}");
    assert_eq!(lines(&opener_log), ["claude://code/new"]);
    assert_eq!(count(&server, "POST /api/me/keys"), 0);
    assert!(!generated_file(&sb).exists());
}

/// The app runs its key helper without this terminal session's variables,
/// so the launch does too: a helper that answers only with them would not
/// answer the app.
#[test]
fn the_apps_helper_is_run_without_this_sessions_variables() {
    use std::os::unix::fs::PermissionsExt;
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let dir = sb.home.path().join("helper");
    std::fs::create_dir_all(&dir).unwrap();
    let helper = dir.join("visdom");
    let log = dir.join("env.log");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\nenv > '{}'\necho sk-from-the-helper\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": helper,
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", server.url, "--project", "p-1"],
        }),
    );
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .env("VISDOM_SESSION_ID", "s-1")
        .env("CLAUDE_CODE_SOMETHING", "1")
        .env("KEPT_FOR_THE_HELPER", "1")
        .args(["--surface", "desktop", "--mode", "gateway"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(seen.contains("KEPT_FOR_THE_HELPER=1"), "{seen}");
    assert!(!seen.contains("VISDOM_SESSION_ID"), "{seen}");
    assert!(!seen.contains("CLAUDE_CODE_SOMETHING"), "{seen}");
}

/// An app whose configuration cannot be read may still need the import: the
/// file is written, and the launch says where it is and what to do with it.
#[test]
fn an_app_that_cannot_be_read_is_told_where_the_file_is() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    let library = sb.home.path().join(".config/Claude-3p/configLibrary");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::write(library.join("_meta.json"), r#"{"somethingElse":1}"#).unwrap();
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let file = generated_file(&sb);
    assert!(file.exists());
    for part in [
        "could not be read",
        "Import configuration…",
        "cannot say whether the app is on the AI Gateway",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert!(err.contains(&file.display().to_string()), "{err}");
    assert_eq!(lines(&opener_log), ["claude://code/new"]);
}

/// `doctor` shows this gateway only the key of a helper that is for this
/// gateway. An app on another one has a helper for that one: it is not run,
/// and its key is not sent here.
#[test]
fn doctor_does_not_try_the_helper_of_another_gateway_here() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://elsewhere.example",
            "inferenceCredentialHelper": "/nonexistent/other/visdom",
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", "https://console.elsewhere.example", "--project", "p-x"],
        }),
    );
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args([
            "doctor",
            "--surface",
            "desktop",
            "--mode",
            "gateway",
            "--json",
        ])
        .output()
        .unwrap();
    let text = stdout(&output);
    let found: serde_json::Value = serde_json::from_str(&text).unwrap();
    let helper = found
        .as_array()
        .or_else(|| found["findings"].as_array())
        .unwrap()
        .iter()
        .find(|f| f["id"] == "desktop.gateway_helper")
        .unwrap_or_else(|| panic!("no desktop.gateway_helper in {text}"))
        .clone();
    let message = helper["message"].as_str().unwrap();
    assert_eq!(helper["severity"], "ok", "{helper}");
    assert!(message.contains("not what it runs today"), "{helper}");
    assert!(!message.contains("/nonexistent/other/visdom"), "{helper}");
}

/// A matching app is opened on the strength of its own key: this
/// repository's session is not prepared a second time, so no other key is
/// issued behind the app's back.
#[test]
fn a_matching_app_is_opened_without_another_key() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    desktop_gateway_launch(&sb, &path, &[]);
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(generated_file(&sb)).unwrap()).unwrap();
    apply_in_the_app(&sb, &config);
    let issued = |server: &MockServer| {
        server
            .requests()
            .into_iter()
            .filter(|r| r.route == "POST /api/me/keys")
            .count()
    };
    let before = issued(&server);
    let output = desktop_gateway_launch(&sb, &path, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(issued(&server), before);
}

/// `desktop config` says "nothing to import" only when the app has the very
/// settings of the file: a helper at another path is still to be imported.
#[test]
fn desktop_config_does_not_call_a_moved_helper_applied() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let config = |sb: &Sandbox| {
        let output = sb
            .visdom(sb.repo.path())
            .env("PATH", &path)
            .args(["desktop", "config"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    config(&sb);
    let mut applied: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(generated_file(&sb)).unwrap()).unwrap();
    apply_in_the_app(&sb, &applied);
    assert!(config(&sb).contains("nothing to import"));
    applied["inferenceCredentialHelper"] = serde_json::json!("/old/place/visdom");
    apply_in_the_app(&sb, &applied);
    let out = config(&sb);
    assert!(!out.contains("nothing to import"), "{out}");
    assert!(
        out.contains("import it to bring the app up to date"),
        "{out}"
    );
}

/// A static key in the app's configuration is what the app shows the
/// gateway: it is tried as it is, and one the gateway refuses stops the
/// launch whatever this repository's own key would do. It is never shown.
#[test]
fn a_static_key_the_gateway_does_not_take_stops_the_launch() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 401, r#"{"error":"revoked"}"#),
    ]);
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceGatewayApiKey": "sk-static-secret",
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(!err.contains("sk-static-secret"), "{err}");
    assert!(lines(&opener_log).is_empty(), "{:?}", lines(&opener_log));
    // No key was asked for this repository on the app's behalf.
    assert!(server
        .requests()
        .iter()
        .all(|r| r.route != "POST /api/me/keys"));
}

/// Doctor asks the gateway too: a helper that prints a key the gateway does
/// not take is not reported as working.
#[test]
fn doctor_does_not_call_a_refused_key_a_working_helper() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 401, r#"{"error":"revoked"}"#),
    ]);
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args(["doctor", "--surface", "desktop", "--mode", "gateway"])
        .output()
        .unwrap();
    let out = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        out.contains("the key it gives is not one the AI Gateway takes"),
        "{out}"
    );
    assert!(!out.contains("and the AI Gateway takes its key"), "{out}");
    assert!(!out.contains("sk-personal"), "{out}");
}

/// An app that shows this gateway a static key runs no helper: doctor tries
/// that key, says so under its own finding, and runs no helper in its place.
#[test]
fn doctor_tries_the_apps_static_key_and_runs_no_helper_for_it() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        ONE_PROJECT,
        ISSUE,
        ("GET /v1/models", 401, r#"{"error":"revoked"}"#),
    ]);
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceGatewayApiKey": "sk-static-secret",
        }),
    );
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args(["doctor", "--surface", "desktop", "--mode", "gateway"])
        .output()
        .unwrap();
    let out = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        out.contains("does not take the static key the Claude app is configured with"),
        "{out}"
    );
    assert!(!out.contains("the key helper"), "{out}");
    assert!(!out.contains("sk-static-secret"), "{out}");
    // No key was issued in the static one's place.
    assert!(server
        .requests()
        .iter()
        .all(|r| r.route != "POST /api/me/keys"));
}

/// A helper that asks for a subscription key gives the app nothing it can
/// use, whatever the gateway says of the key: the app is not opened, and
/// the helper is not run.
#[test]
fn an_app_whose_helper_asks_for_a_subscription_key_is_not_opened() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": env!("CARGO_BIN_EXE_visdom"),
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", server.url, "--project", "p-1",
                 "--billing", "subscription"],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(err.contains("paid by a Claude subscription"), "{err}");
    assert!(lines(&opener_log).is_empty(), "{:?}", lines(&opener_log));
    assert!(server
        .requests()
        .iter()
        .all(|r| r.route != "POST /api/me/keys"));
}

/// The cross-project warning does not depend on how the helper's options
/// are ordered.
#[test]
fn another_project_is_warned_of_whatever_the_order_of_the_options() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": server.url,
            "inferenceCredentialHelper": env!("CARGO_BIN_EXE_visdom"),
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--project", "p-other", "--console", server.url],
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains("warning: the Claude app is set to AI Gateway project \"p-other\""),
        "{err}"
    );
}

#[test]
fn an_app_on_another_endpoint_is_not_on_the_gateway() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    apply_in_the_app(
        &sb,
        &serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://elsewhere.example",
            "inferenceGatewayApiKey": "sk-static-secret",
        }),
    );
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(3), "{err}");
    assert!(
        err.contains("configured for https://elsewhere.example"),
        "{err}"
    );
    assert!(err.contains("NOT on the AI Gateway yet"), "{err}");
    assert!(!err.contains("sk-static-secret"), "{err}");
}

/// A gateway session is opened by the app's link, which carries no
/// arguments: said before anything is asked of the gateway or written.
#[test]
fn a_desktop_gateway_launch_takes_no_arguments() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    let output = desktop_gateway_launch(&sb, &path, &["--", "--continue"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("--continue"), "{err}");
    assert!(err.contains("--surface terminal"), "{err}");
    assert!(!generated_file(&sb).exists());
    assert!(lines(&opener_log).is_empty());
    assert_eq!(count(&server, "POST /api/me/keys"), 0);
}

/// A gateway that cannot be used stops the launch: a desktop session never
/// falls back to hooks behind the developer's back.
#[test]
fn a_gateway_that_cannot_be_used_opens_nothing() {
    let settings = policy("per_agent");
    let server = MockServer::start(&[
        SUITE,
        ("GET /api/v1/workspace/settings", 200, &settings),
        SETTINGS,
        NO_PROJECT,
    ]);
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    let output = desktop_gateway_launch(&sb, &path, &[]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("Claude Desktop was not opened"), "{err}");
    assert!(err.contains("--mode hooks"), "{err}");
    assert!(lines(&opener_log).is_empty());
    assert!(!generated_file(&sb).exists());
}

#[test]
fn desktop_config_writes_or_prints_the_file_and_reset_removes_it() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, opener_log) = desktop_gateway_sandbox(&server);
    let run = |args: &[&str]| {
        sb.visdom(sb.repo.path())
            .env("PATH", &path)
            .args(args)
            .output()
            .unwrap()
    };
    // For an administrator: the JSON and nothing else, and no file.
    let printed = run(&["desktop", "config", "--print"]);
    assert_eq!(printed.status.code(), Some(0), "{}", stderr(&printed));
    let config: serde_json::Value = serde_json::from_str(&stdout(&printed)).unwrap();
    assert_eq!(config["inferenceProvider"], "gateway");
    assert!(config.get("inferenceGatewayApiKey").is_none());
    assert!(!stdout(&printed).contains("sk-personal"));
    assert!(!generated_file(&sb).exists());

    let written = run(&["desktop", "config"]);
    assert_eq!(written.status.code(), Some(0), "{}", stderr(&written));
    let said = stdout(&written);
    assert!(generated_file(&sb).exists());
    for part in [
        "\"alpha\"",
        "Import configuration…",
        "It holds no key",
        "visdom desktop reset",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(
        said.contains(&generated_file(&sb).display().to_string()),
        "{said}"
    );
    // The app is not opened by either.
    assert!(lines(&opener_log).is_empty());

    // The way back leaves the app's own files alone.
    apply_in_the_app(&sb, &config);
    let reset = run(&["desktop", "reset"]);
    assert_eq!(reset.status.code(), Some(0), "{}", stderr(&reset));
    assert!(
        stdout(&reset).contains("Anthropic sign-in"),
        "{}",
        stdout(&reset)
    );
    assert!(!generated_file(&sb).exists());
    assert!(sb
        .home
        .path()
        .join(".config/Claude-3p/configLibrary/cfg-1.json")
        .exists());
    // And once more, with nothing to remove.
    assert_eq!(run(&["desktop", "reset"]).status.code(), Some(0));
}

#[test]
fn desktop_config_refuses_a_subscription() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let output = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args(["--billing", "subscription", "desktop", "config"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--billing project"),
        "{}",
        stderr(&output)
    );
    assert!(!generated_file(&sb).exists());
}

/// `doctor` keeps the facts apart: what the app is configured for, and
/// whether the key helper answers the way the app runs it.
#[test]
fn doctor_reports_the_apps_configuration_and_the_key_helper() {
    let server = desktop_gateway_server("per_agent");
    let (sb, path, _opener_log) = desktop_gateway_sandbox(&server);
    let doctor = || {
        let output = sb
            .visdom(sb.repo.path())
            .env("PATH", &path)
            .args([
                "doctor",
                "--surface",
                "desktop",
                "--mode",
                "gateway",
                "--json",
            ])
            .output()
            .unwrap();
        let text = stdout(&output);
        assert!(!text.contains("sk-personal"), "{text}");
        let found: serde_json::Value = serde_json::from_str(&text).unwrap();
        let by_id = |id: &str| {
            found
                .as_array()
                .or_else(|| found["findings"].as_array())
                .unwrap()
                .iter()
                .find(|f| f["id"] == id)
                .unwrap_or_else(|| panic!("no {id} in {text}"))
                .clone()
        };
        (
            by_id("desktop.gateway_config"),
            by_id("desktop.gateway_helper"),
        )
    };
    // The mode is what is asked for; on the desktop it is not said to be
    // where sessions go.
    let text = stdout(
        &sb.visdom(sb.repo.path())
            .env("PATH", &path)
            .args(["doctor", "--surface", "desktop", "--mode", "gateway"])
            .output()
            .unwrap(),
    );
    assert!(
        !text.contains("sessions go through the AI Gateway"),
        "{text}"
    );
    assert!(
        text.contains("sessions are to go through the AI Gateway"),
        "{text}"
    );
    let (config, helper) = doctor();
    assert_eq!(config["severity"], "error", "{config}");
    assert!(
        config["message"]
            .as_str()
            .unwrap()
            .contains("visdom desktop config"),
        "{config}"
    );
    assert_eq!(helper["severity"], "ok", "{helper}");

    let written = sb
        .visdom(sb.repo.path())
        .env("PATH", &path)
        .args(["desktop", "config", "--print"])
        .output()
        .unwrap();
    apply_in_the_app(&sb, &serde_json::from_str(&stdout(&written)).unwrap());
    let (config, _) = doctor();
    assert_eq!(config["severity"], "ok", "{config}");
    assert!(
        config["message"].as_str().unwrap().contains("\"alpha\""),
        "{config}"
    );
}
