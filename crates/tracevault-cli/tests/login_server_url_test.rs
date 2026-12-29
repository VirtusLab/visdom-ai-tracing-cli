//! VIS-1373 through the binary: `login` without `--server-url` uses the
//! remembered server, the flag overrides it, and with neither the error says
//! how to pass one.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

/// A server that answers one request with "no Keycloak here", so `login`
/// stops right after asking it, and reports the request line it got.
fn spawn_no_keycloak() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        let _ = reader.read_line(&mut request_line);
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                break;
            }
        }
        let body = r#"{"oidc_enabled":false}"#;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = tx.send(request_line.trim_end().to_string());
    });
    (base, rx)
}

fn remember(home: &Path, url: &str) {
    let dir = home.join(".config/visdom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("last_login.toml"),
        format!("server_url = \"{url}\"\n"),
    )
    .unwrap();
}

fn run_login(home: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_tracevault"))
        .arg("login")
        .arg("--no-browser")
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("TRACEVAULT_API_KEY")
        .env_remove("TRACEVAULT_SERVER_URL")
        .env_remove("VISDOM_API_KEY")
        .env_remove("VISDOM_SERVER_URL")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to run tracevault binary");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn without_flag_or_remembered_server_login_says_how_to_pass_one() {
    let home = tempfile::tempdir().unwrap();
    let (code, stderr) = run_login(home.path(), &[]);
    assert_eq!(code, Some(1), "stderr={stderr}");
    assert!(stderr.contains("--server-url <URL>"), "stderr={stderr}");
}

#[test]
fn without_flag_login_goes_to_the_remembered_server() {
    let home = tempfile::tempdir().unwrap();
    let (base, rx) = spawn_no_keycloak();
    remember(home.path(), &base);

    let (code, stderr) = run_login(home.path(), &[]);
    assert_eq!(code, Some(1), "no Keycloak there: stderr={stderr}");
    assert!(
        stderr.contains(&format!("Using the server from your last login: {base}")),
        "stderr={stderr}"
    );
    let request = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("login must ask the remembered server");
    assert!(request.contains("/api/v1/auth/public-config"), "{request}");
}

#[test]
fn the_flag_overrides_the_remembered_server() {
    let home = tempfile::tempdir().unwrap();
    let (base, rx) = spawn_no_keycloak();
    // Nothing listens there: going to it would fail differently.
    remember(home.path(), "http://127.0.0.1:1");

    let (code, stderr) = run_login(home.path(), &["--server-url", &base]);
    assert_eq!(code, Some(1), "stderr={stderr}");
    assert!(!stderr.contains("from your last login"), "stderr={stderr}");
    rx.recv_timeout(Duration::from_secs(5))
        .expect("login must ask the server the flag names");
}
