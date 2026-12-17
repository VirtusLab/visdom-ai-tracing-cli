//! `visdom auth token` as another program runs it: what lands on stdout is
//! what that program uses as the token, so it is pinned at the process level,
//! through this binary's own dispatch and its `VISDOM_*` variable names.

use std::process::{Command, Output};

/// `visdom <args>` on a machine of its own: an empty config directory, an
/// empty working directory, and only the variables given.
fn visdom(args: &[&str], env: &[(&str, &str)]) -> Output {
    let config = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_visdom"));
    command
        .args(args)
        .current_dir(cwd.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("HOME", config.path());
    for name in ["API_KEY", "SERVER_URL"] {
        command
            .env_remove(format!("VISDOM_{name}"))
            .env_remove(format!("TRACEVAULT_{name}"));
    }
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("failed to run visdom")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

const CI_LOGIN: [(&str, &str); 2] = [
    ("VISDOM_API_KEY", "tvk_ci"),
    ("VISDOM_SERVER_URL", "https://ci.example.com"),
];

#[test]
fn auth_token_prints_only_the_token() {
    let output = visdom(&["auth", "token"], &CI_LOGIN);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "tvk_ci\n");
}

/// The same command where every tracing command lives.
#[test]
fn trace_auth_token_prints_only_the_token() {
    let output = visdom(&["trace", "auth", "token"], &CI_LOGIN);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "tvk_ci\n");
}

#[test]
fn auth_token_json_prints_only_the_object() {
    let output = visdom(&["auth", "token", "--json"], &CI_LOGIN);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        stdout(&output),
        "{\"token\":\"tvk_ci\",\"expires_at\":null,\"server_url\":\"https://ci.example.com\",\
         \"tracing_url\":\"https://ci.example.com\",\"kind\":\"api_key\",\"email\":null}\n"
    );
}

/// A failure must not leave anything on stdout to be mistaken for a token,
/// and says what to run in this binary's own words.
#[test]
fn auth_token_without_a_login_fails_with_an_empty_stdout() {
    let output = visdom(&["auth", "token"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout(&output), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("visdom auth token:"), "{stderr}");
    assert!(stderr.contains("`visdom login`"), "{stderr}");
    assert!(stderr.contains("VISDOM_API_KEY"), "{stderr}");
}
