//! The server the last `login` was given, remembered so the next `login` can
//! omit `--server-url` (VIS-1373).
//!
//! Kept apart from `credentials.json` on purpose: logging out removes the
//! credential, and the address of the installation is not a secret worth
//! forgetting with it. A user who logs out and back in should not have to
//! look the URL up again.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "last_login.toml";

#[derive(Serialize, Deserialize)]
struct LastLogin {
    server_url: String,
}

/// `dirs::config_dir()/visdom/last_login.toml`, beside `credentials.json`.
pub fn path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| crate::layout::user_dir_in(&d).join(FILE))
}

fn load_from(path: &Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    let last: LastLogin = toml::from_str(&s).ok()?;
    let url = last.server_url.trim();
    (!url.is_empty()).then(|| url.to_string())
}

fn save_to(path: &Path, server_url: &str) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Atomic write, as for the other user-level files: a concurrent reader
    // never sees half a file.
    let tmp = path.with_file_name(format!("{FILE}.{}.tmp", std::process::id()));
    let body = toml::to_string(&LastLogin {
        server_url: server_url.to_string(),
    })?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The server URL the last login was given; `None` if there was none, or the
/// file is unreadable.
pub fn load() -> Option<String> {
    load_from(&path()?)
}

/// The server the next `login` defaults to: the remembered one, else — for a
/// login made before this was remembered — the address the current
/// credentials file was given.
pub fn load_or_current_login() -> Option<String> {
    load().or_else(|| {
        crate::credentials::Credentials::load()?
            .login_url()
            .map(str::to_string)
    })
}

/// Remember `server_url` as the one the next `login` uses by default.
pub fn save(server_url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let path = path().ok_or("cannot determine user config dir")?;
    save_to(&path, server_url)
}

/// The server `login` should use: the flag when given, else the remembered
/// one. With neither, the error says how to pass it.
pub fn resolve(flag: Option<String>) -> Result<String, String> {
    if let Some(url) = flag {
        return Ok(url);
    }
    load_or_current_login().ok_or_else(|| {
        format!(
            "no server URL given, and none remembered from an earlier login. \
             Pass it once with `{} login --server-url <URL>` (your Control Plane \
             or tracing server); later logins reuse it.",
            crate::program::TOP
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_ignores_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("visdom").join(FILE);
        assert_eq!(load_from(&p), None);
        save_to(&p, "https://cp.example.com").unwrap();
        assert_eq!(load_from(&p).as_deref(), Some("https://cp.example.com"));
        std::fs::write(&p, "not toml [").unwrap();
        assert_eq!(load_from(&p), None);
        std::fs::write(&p, "server_url = \"  \"").unwrap();
        assert_eq!(load_from(&p), None);
    }

    #[tokio::test]
    async fn nothing_remembered_and_no_flag_says_how_to_pass_the_url() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let dir = tempfile::tempdir().unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", dir.path());

        let err = resolve(None).expect_err("nothing to use");
        assert!(err.contains("--server-url <URL>"), "{err}");
    }

    /// A login from before the server was remembered still counts.
    #[tokio::test]
    async fn an_older_login_without_a_remembered_server_is_used() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let dir = tempfile::tempdir().unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", dir.path());

        let creds_dir = dir.path().join("visdom");
        std::fs::create_dir_all(&creds_dir).unwrap();
        std::fs::write(
            creds_dir.join("credentials.json"),
            r#"{"server_url":"https://tv.example.com","control_plane_url":"https://cp.example.com","token":"tvk_abc","email":"a@b.com"}"#,
        )
        .unwrap();

        assert_eq!(resolve(None).unwrap(), "https://cp.example.com");
    }

    #[tokio::test]
    async fn the_flag_wins_over_the_remembered_server() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let dir = tempfile::tempdir().unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", dir.path());

        save("https://old.example.com").unwrap();
        assert_eq!(resolve(None).unwrap(), "https://old.example.com");
        assert_eq!(
            resolve(Some("https://new.example.com".into())).unwrap(),
            "https://new.example.com"
        );
    }
}
