//! The update check of plain `visdom`, against a local stand-in for the
//! published index. The sandbox gives no terminal, so nobody is asked here.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::http::MockServer;
use common::{stderr, stdout, Sandbox};

/// The major version of the binary under test.
fn running_major() -> u64 {
    env!("CARGO_PKG_VERSION")
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .unwrap()
}

fn index_with(version: &str) -> String {
    format!("{{\"vers\":\"{version}\",\"yanked\":false}}\n")
}

/// An index whose newest version is a newer minor of the running major.
fn minor_index() -> MockServer {
    MockServer::start(&[(
        "GET /index",
        200,
        &index_with(&format!("{}.999.0", running_major())),
    )])
}

/// An index and a formula whose newest version is the next major.
fn major_index() -> MockServer {
    let next = format!("{}.0.0", running_major() + 1);
    MockServer::start(&[
        ("GET /index", 200, &index_with(&next)),
        (
            "GET /formula",
            200,
            &format!("class Visdom < Formula\n  version \"{next}\"\nend\n"),
        ),
    ])
}

/// A sandbox whose agent is a stand-in that records its runs in the log.
fn sandbox_with_agent() -> (Sandbox, PathBuf) {
    let sb = Sandbox::new();
    let (script, log) = sb.fake_agent();
    sb.write_user_config(&format!(
        "[agents]\nclaude_code = \"{}\"\n",
        script.display()
    ));
    (sb, log)
}

/// `visdom` in the sandbox repository with the check on, reading `server`.
fn checking(sb: &Sandbox, server: &MockServer) -> Command {
    let mut cmd = sb.visdom(sb.repo.path());
    cmd.env_remove("VISDOM_NO_UPDATE_CHECK")
        .env("VISDOM_UPDATE_INDEX_URL", format!("{}/index", server.url))
        .env(
            "VISDOM_UPDATE_FORMULA_URL",
            format!("{}/formula", server.url),
        );
    cmd
}

/// Where `visdom` keeps the last answer, beside the user config.
fn update_cache(sb: &Sandbox) -> PathBuf {
    sb.user_config().with_file_name("update-check.json")
}

fn agent_runs(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .count()
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().unwrap()
}

#[test]
fn a_newer_minor_is_announced_and_the_agent_starts() {
    let (sb, log) = sandbox_with_agent();
    let server = minor_index();
    let output = run(checking(&sb, &server).env("VISDOM_INSTALL_CHANNEL", "cargo"));
    let err = stderr(&output);
    assert!(output.status.success(), "{err}");
    assert!(err.contains("is available (you have"), "{err}");
    assert!(
        err.contains("  Update with: cargo install visdom-cli"),
        "{err}"
    );
    assert_eq!(agent_runs(&log), 1, "{err}");
}

#[test]
fn a_newer_major_stops_the_launch() {
    let (sb, log) = sandbox_with_agent();
    let server = major_index();
    let output = run(&mut checking(&sb, &server));
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.contains("this version can no longer be used"), "{err}");
    assert!(
        err.contains("visdom: the agent is not started: update visdom first"),
        "{err}"
    );
    assert_eq!(agent_runs(&log), 0);
    // A major withdrawn after this does not keep blocking from the cache.
    assert!(!update_cache(&sb).exists());
}

#[test]
fn yes_on_a_major_runs_the_update_and_refuses_when_nothing_changed() {
    let (sb, log) = sandbox_with_agent();
    let server = major_index();
    let record = sb.home.path().join("brew.log");
    let brew = sb.fake_tool(
        "brew",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\necho 'brew progress'\nexit 0",
            record.display()
        ),
    );
    let path = format!(
        "{}:{}",
        brew.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = run(checking(&sb, &server)
        .arg("--yes")
        .env("VISDOM_INSTALL_CHANNEL", "brew")
        .env("PATH", path));
    let err = stderr(&output);
    assert_eq!(
        std::fs::read_to_string(&record).unwrap_or_default(),
        "upgrade VirtusLab/visdom/visdom\n",
        "{err}"
    );
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(
        err.contains("the update did not change the installed version"),
        "{err}"
    );
    assert!(
        err.contains("  Run `brew update` first, then try again"),
        "{err}"
    );
    // The update's own output stays off stdout, the agent's channel.
    assert!(
        !stdout(&output).contains("brew progress"),
        "{}",
        stdout(&output)
    );
    assert!(err.contains("brew progress"), "{err}");
    assert_eq!(server.routes(), ["GET /formula"]);
    assert_eq!(agent_runs(&log), 0);
}

#[test]
fn an_unreachable_index_changes_nothing() {
    let (sb, log) = sandbox_with_agent();
    // Twice: the second run reads the remembered failure.
    for runs in 1..=2 {
        let output = run(sb
            .visdom(sb.repo.path())
            .env_remove("VISDOM_NO_UPDATE_CHECK")
            .env("VISDOM_UPDATE_INDEX_URL", "http://127.0.0.1:1/x")
            .env("VISDOM_UPDATE_FORMULA_URL", "http://127.0.0.1:1/x"));
        let err = stderr(&output);
        assert!(output.status.success(), "{err}");
        assert!(!err.contains("is available"), "{err}");
        assert_eq!(agent_runs(&log), runs, "{err}");
    }
}

#[test]
fn the_switch_turns_the_block_off() {
    let (sb, log) = sandbox_with_agent();
    let server = major_index();
    let output = run(checking(&sb, &server).env("VISDOM_NO_UPDATE_CHECK", "1"));
    let err = stderr(&output);
    assert!(output.status.success(), "{err}");
    assert_eq!(agent_runs(&log), 1, "{err}");
    assert!(server.requests().is_empty());
}

#[test]
fn subcommands_do_not_check() {
    let sb = Sandbox::new();
    let server = major_index();
    for args in [&["doctor", "--json"][..], &["trace", "status"][..]] {
        let output = run(checking(&sb, &server).args(args));
        let err = stderr(&output);
        assert!(!err.contains("is available"), "{args:?}: {err}");
    }
    assert!(server.requests().is_empty(), "{:?}", server.routes());
}

/// `visdom init` as an existing test runs it, with the check on.
fn init_checking(sb: &Sandbox, server_index: &str, server: &MockServer) -> Output {
    run(checking(sb, server)
        .args(["init", "--agent", "codex"])
        .env("VISDOM_UPDATE_INDEX_URL", server_index)
        .env("VISDOM_API_KEY", "tvk_test"))
}

#[test]
fn init_warns_about_a_newer_major_and_still_sets_up() {
    let sb = Sandbox::new();
    let server = major_index();
    let output = init_checking(&sb, &format!("{}/index", server.url), &server);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(err.contains("visdom: warning: version "), "{err}");
    assert!(err.contains("; update with: "), "{err}");
    assert!(!err.contains("can no longer be used"), "{err}");
    assert!(!err.contains("the agent is not started"), "{err}");
    assert!(sb.repo.path().join(".codex/hooks.json").exists());
}

#[test]
fn init_with_an_unreachable_index_is_silent() {
    let sb = Sandbox::new();
    let server = major_index();
    let output = init_checking(&sb, "http://127.0.0.1:1/x", &server);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(!err.contains("is available"), "{err}");
}
