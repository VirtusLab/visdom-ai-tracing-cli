//! `tracevault auth token` — hand the login to another local program.
//!
//! This command is the contract other programs authenticate through. The
//! credentials file is not: where and how the credential is kept is this
//! CLI's own business, and only a short-lived bearer token ever leaves it.
//! The refresh token stays here.

use crate::api_client::ApiClient;
use crate::credentials::{resolve_login_quiet, Credential, ResolvedLogin};
use crate::program::{ENV, TOP};
use std::fmt;
use std::path::Path;

/// What `auth token` hands out. The field names are the `--json` contract.
#[derive(serde::Serialize)]
pub struct TokenOutput {
    /// SECRET. The value for an `Authorization: Bearer` header.
    pub token: String,
    /// Unix seconds; `None` (JSON `null`) for an API key, which does not
    /// expire.
    pub expires_at: Option<i64>,
    /// The Visdom server the credential belongs to: the address the login
    /// was given. A Control Plane for a login given one, else the tracing
    /// server. `GET <server_url>/api/v1/auth/public-config` tells where the
    /// rest of the suite is, whichever of the two it is.
    pub server_url: String,
    /// The AI Tracing server; `None` (JSON `null`) when the installation has
    /// none. The same as `server_url` for a login given a tracing server.
    pub tracing_url: Option<String>,
    /// `"session"` (a Keycloak access token) or `"api_key"`.
    pub kind: &'static str,
    /// The email of the logged-in user, as `login` saved it; `None` (JSON
    /// `null`) when the CLI does not know it: for an API key, and for a login
    /// saved before its email could be read.
    pub email: Option<String>,
}

impl TokenOutput {
    /// The line to print: the bare token, or the JSON object.
    pub fn render(&self, json: bool) -> String {
        if json {
            serde_json::to_string(self).expect("strings and numbers always serialise")
        } else {
            self.token.clone()
        }
    }
}

/// Hand-written so no `{:?}` can leak the token.
impl fmt::Debug for TokenOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenOutput")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("server_url", &self.server_url)
            .field("tracing_url", &self.tracing_url)
            .field("kind", &self.kind)
            .field("email", &self.email)
            .finish()
    }
}

/// The credential that resolved in a folder, whatever came of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// No login and no key.
    Nothing,
    /// An API key, from the environment or a file.
    ApiKey,
    /// A Visdom account login.
    Account,
    /// The credentials could not be read.
    Unknown,
}

/// Why [`token_or_held`] gave no token, and what it was asked of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoToken {
    pub held: Held,
    pub message: String,
}

/// The bearer token for the credential that resolves in `cwd` — the one
/// every other command would use there. A session token with less than
/// `min_ttl_secs` left is refreshed first.
///
/// Resolution is the quiet one: stderr of this command is read by whoever
/// called it, and a conflict warning there is not theirs to act on.
pub async fn token(cwd: &Path, min_ttl_secs: i64) -> Result<TokenOutput, String> {
    token_or_held(cwd, min_ttl_secs)
        .await
        .map_err(|e| e.message)
}

/// [`token`], for a caller that words a failure by the credential it was:
/// the one this reading found, not one found by reading again.
pub async fn token_or_held(cwd: &Path, min_ttl_secs: i64) -> Result<TokenOutput, NoToken> {
    let no_token = |held, message| NoToken { held, message };
    let project_root = crate::paths::resolve_project_root(cwd).root;
    // One reading of the credentials file gives the token and the addresses
    // it is for: a login made meanwhile cannot lend its address to this token.
    let ResolvedLogin {
        server_url: tracing_url,
        credential,
        control_plane_url,
        email,
    } = resolve_login_quiet(&project_root).map_err(|e| no_token(Held::Unknown, e.to_string()))?;
    let Some(credential) = credential else {
        return Err(no_token(
            Held::Nothing,
            format!("Not logged in to Visdom. Run `{TOP} login` (or set {ENV}_API_KEY)."),
        ));
    };
    let (kind, held) = match &credential {
        Credential::ApiKey(_) => ("api_key", Held::ApiKey),
        Credential::Keycloak(_) => ("session", Held::Account),
    };
    // A token is only useful together with the server it is for, and a
    // caller left to guess could send it somewhere else.
    //
    // The login's Control Plane counts only when the credential is the login's
    // own: a key named in the environment is a tracing server's, whatever the
    // file says.
    let Some(server_url) = control_plane_url.or_else(|| tracing_url.clone()) else {
        return Err(no_token(
            held,
            format!(
                "No Visdom server URL is configured for this credential: set {ENV}_SERVER_URL or \
                 run `{TOP} login`."
            ),
        ));
    };
    // Refreshing is between this CLI and the identity provider; the address
    // only says whose login the credentials file must be for the result to be
    // saved there. Without a tracing server that is the Control Plane.
    let login_of = tracing_url.as_deref().unwrap_or(&server_url);
    let issued = ApiClient::with_credential(login_of, Some(credential))
        .token_valid_for(min_ttl_secs)
        .await
        .map_err(|e| no_token(held, e.to_string()))?
        .expect("a client built with a credential has a token");
    // A refresh takes over the session it finds in the credentials file,
    // which by then can be another login than the one read above: the email
    // is the one saved with the session the token is of.
    let email = match issued.adopted_login_email {
        Some(adopted) => Some(adopted).filter(|email| !email.is_empty()),
        None => email,
    };
    Ok(TokenOutput {
        token: issued.token,
        expires_at: issued.expires_at,
        server_url,
        tracing_url,
        kind,
        email,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{http_json, spawn_seq_with, EnvVarGuard};
    use std::fs;
    use std::sync::mpsc::Receiver;
    use tokio::sync::MutexGuard;

    /// Far enough ahead that the real clock never reaches it.
    const NEVER: i64 = 9_999_999_999;

    /// An isolated machine: its own config directory, an empty working
    /// directory outside any repository, and none of the variables that
    /// would supply a credential or a server.
    struct Machine {
        config: tempfile::TempDir,
        cwd: tempfile::TempDir,
        env: EnvVarGuard,
        _lock: MutexGuard<'static, ()>,
    }

    async fn machine() -> Machine {
        let lock = crate::test_helpers::lock_env_mutation().await;
        let config = tempfile::tempdir().unwrap();
        let mut env = EnvVarGuard::new();
        env.set("XDG_CONFIG_HOME", config.path());
        env.remove("TRACEVAULT_API_KEY");
        env.remove("TRACEVAULT_SERVER_URL");
        Machine {
            config,
            cwd: tempfile::tempdir().unwrap(),
            env,
            _lock: lock,
        }
    }

    impl Machine {
        fn credentials_path(&self) -> std::path::PathBuf {
            self.config.path().join("visdom").join("credentials.json")
        }

        fn write_credentials(&self, body: &str) {
            let path = self.credentials_path();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }

        fn write_session(&self, issuer: &str, expires_at: i64) {
            self.write_credentials(&format!(
                r#"{{"server_url":"https://example.com","email":"a@b.com","auth":{{"issuer":"{issuer}","client_id":"tracing-cli","refresh_token":"secret-rt","access_token":"secret-at","access_expires_at":{expires_at}}}}}"#
            ));
        }
    }

    /// A fake IdP: discovery, then `token_response` to the refresh.
    fn idp(status: &'static str, token_response: &'static str) -> (String, Receiver<String>) {
        spawn_seq_with(move |base| {
            vec![
                http_json(
                    "200 OK",
                    &format!(r#"{{"issuer":"{base}","token_endpoint":"{base}/token"}}"#),
                ),
                http_json(status, token_response),
            ]
        })
    }

    fn output(token: &str, expires_at: Option<i64>, kind: &'static str) -> TokenOutput {
        TokenOutput {
            token: token.into(),
            expires_at,
            server_url: "https://example.com".into(),
            tracing_url: Some("https://example.com".into()),
            kind,
            email: (kind == "session").then(|| "a@b.com".into()),
        }
    }

    fn session_file(addresses: &str, issuer: &str, expires_at: i64) -> String {
        format!(
            r#"{{{addresses}"email":"a@b.com","auth":{{"issuer":"{issuer}","client_id":"visdom-cli","refresh_token":"secret-rt","access_token":"secret-at","access_expires_at":{expires_at}}}}}"#
        )
    }

    /// A login to a tracing server: it is both the login's server and the
    /// tracing server, as before there was anything else to log in to.
    #[tokio::test]
    async fn a_login_to_a_tracing_server_reports_it_as_both() {
        let m = machine().await;
        m.write_session("http://127.0.0.1:9", NEVER);

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.server_url, "https://example.com");
        assert_eq!(out.tracing_url.as_deref(), Some("https://example.com"));
    }

    /// A login given a Control Plane: that is the login's server, and the
    /// tracing server is told beside it.
    #[tokio::test]
    async fn a_login_given_a_control_plane_reports_it_as_the_server() {
        let m = machine().await;
        m.write_credentials(&session_file(
            r#""server_url":"https://tv.example.com","control_plane_url":"https://cp.example.com","#,
            "http://127.0.0.1:9",
            NEVER,
        ));

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "secret-at");
        assert_eq!(out.server_url, "https://cp.example.com");
        assert_eq!(out.tracing_url.as_deref(), Some("https://tv.example.com"));
    }

    /// A suite without AI Tracing still has a login to hand out.
    #[tokio::test]
    async fn a_login_without_tracing_is_handed_out_with_a_null_tracing_url() {
        let m = machine().await;
        m.write_credentials(&session_file(
            r#""control_plane_url":"https://cp.example.com","#,
            "http://127.0.0.1:9",
            NEVER,
        ));

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "secret-at");
        assert_eq!(out.kind, "session");
        assert_eq!(out.server_url, "https://cp.example.com");
        assert_eq!(out.tracing_url, None);
        let value: serde_json::Value = serde_json::from_str(&out.render(true)).unwrap();
        assert!(value["tracing_url"].is_null(), "present and null: {value}");
    }

    /// ... also in a checkout whose config pins a tracing server.
    #[tokio::test]
    async fn a_login_without_tracing_is_handed_out_in_a_repo_that_pins_a_server() {
        let m = machine().await;
        m.write_credentials(&session_file(
            r#""control_plane_url":"https://cp.example.com","#,
            "http://127.0.0.1:9",
            NEVER,
        ));
        let visdom = m.cwd.path().join(".visdom");
        fs::create_dir_all(&visdom).unwrap();
        fs::write(
            visdom.join("tracing.toml"),
            "server_url = \"https://pinned.example.com\"\n",
        )
        .unwrap();

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.server_url, "https://cp.example.com");
        assert_eq!(out.tracing_url, None);
    }

    /// ... and its refresh is saved back, though no tracing server names the file.
    #[tokio::test]
    async fn an_expired_login_without_tracing_is_refreshed_and_saved() {
        let m = machine().await;
        let (issuer, _rx) = idp(
            "200 OK",
            r#"{"access_token":"fresh-at","refresh_token":"fresh-rt","expires_in":300}"#,
        );
        m.write_credentials(&session_file(
            r#""control_plane_url":"https://cp.example.com","#,
            &issuer,
            1,
        ));

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "fresh-at");
        let saved = fs::read_to_string(m.credentials_path()).unwrap();
        assert!(saved.contains("fresh-at"), "refresh was not saved: {saved}");
        assert!(
            !saved.contains("server_url"),
            "no tracing server was invented: {saved}"
        );
    }

    /// An API key named in the environment is a tracing server's: the login
    /// file's Control Plane has nothing to do with it.
    #[tokio::test]
    async fn an_env_api_key_ignores_the_saved_logins_control_plane() {
        let mut m = machine().await;
        m.write_credentials(&session_file(
            r#""control_plane_url":"https://cp.example.com","#,
            "http://127.0.0.1:9",
            NEVER,
        ));
        m.env.set("TRACEVAULT_API_KEY", "tvk_env");
        m.env.set("TRACEVAULT_SERVER_URL", "https://ci.example.com");

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.kind, "api_key");
        assert_eq!(out.server_url, "https://ci.example.com");
        assert_eq!(out.tracing_url.as_deref(), Some("https://ci.example.com"));
    }

    /// The session is the saved login's, and so is the email beside it.
    #[tokio::test]
    async fn a_session_names_the_logged_in_user() {
        let m = machine().await;
        m.write_session("http://127.0.0.1:9", NEVER);

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.email.as_deref(), Some("a@b.com"));
    }

    /// ... also for a login given a Control Plane.
    #[tokio::test]
    async fn a_control_plane_session_names_the_logged_in_user() {
        let m = machine().await;
        m.write_credentials(&session_file(
            r#""control_plane_url":"https://cp.example.com","#,
            "http://127.0.0.1:9",
            NEVER,
        ));

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.email.as_deref(), Some("a@b.com"));
    }

    /// ... and after a refresh, which replaces the tokens and nothing else.
    #[tokio::test]
    async fn a_refreshed_session_still_names_the_logged_in_user() {
        let m = machine().await;
        let (issuer, _rx) = idp(
            "200 OK",
            r#"{"access_token":"fresh-at","refresh_token":"fresh-rt","expires_in":300}"#,
        );
        m.write_session(&issuer, 1);

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "fresh-at");
        assert_eq!(out.email.as_deref(), Some("a@b.com"));
    }

    /// `login` saves the credential even when it could not read the email;
    /// an empty string in the answer would look like an answer.
    #[tokio::test]
    async fn a_login_saved_without_an_email_has_a_null_email() {
        let m = machine().await;
        for email in [r#""email":"","#, ""] {
            m.write_credentials(&format!(
                r#"{{"server_url":"https://example.com",{email}"auth":{{"issuer":"http://127.0.0.1:9","client_id":"visdom-cli","refresh_token":"secret-rt","access_token":"secret-at","access_expires_at":{NEVER}}}}}"#
            ));

            let out = token(m.cwd.path(), 60).await.unwrap();
            assert_eq!(out.kind, "session");
            assert_eq!(out.email, None, "file with {email:?}");
            let value: serde_json::Value = serde_json::from_str(&out.render(true)).unwrap();
            assert!(value["email"].is_null(), "present and null: {value}");
        }
    }

    /// A key in the file says nothing about who uses it, whatever email an
    /// earlier login left beside it.
    #[tokio::test]
    async fn an_api_key_from_the_file_has_a_null_email() {
        let m = machine().await;
        m.write_credentials(
            r#"{"server_url":"https://example.com","token":"tvk_abc","email":"a@b.com"}"#,
        );

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.kind, "api_key");
        assert_eq!(out.email, None);
    }

    /// A key from the environment is not the saved login's: its user is not
    /// the one in the file.
    #[tokio::test]
    async fn an_env_api_key_does_not_borrow_the_saved_logins_email() {
        let mut m = machine().await;
        m.write_session("http://127.0.0.1:9", NEVER);
        m.env.set("TRACEVAULT_API_KEY", "tvk_env");

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.kind, "api_key");
        assert_eq!(out.email, None);
    }

    /// No IdP call: the issuer is unreachable, so one would fail the test.
    #[tokio::test]
    async fn a_valid_session_is_handed_out_as_is() {
        let m = machine().await;
        m.write_session("http://127.0.0.1:9", NEVER);

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "secret-at");
        assert_eq!(out.expires_at, Some(NEVER));
        assert_eq!(out.kind, "session");
        assert_eq!(out.server_url, "https://example.com");
    }

    #[tokio::test]
    async fn an_expired_session_is_refreshed_first() {
        let m = machine().await;
        let (issuer, _rx) = idp(
            "200 OK",
            r#"{"access_token":"fresh-at","refresh_token":"fresh-rt","expires_in":300}"#,
        );
        m.write_session(&issuer, 1);
        let before = chrono::Utc::now().timestamp();

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "fresh-at");
        let expires_at = out.expires_at.expect("a session token expires");
        assert!(
            (before + 300..=before + 310).contains(&expires_at),
            "expected about now + 300, got {expires_at} (now {before})"
        );
        // The next caller — a git hook, this command again — finds it.
        let saved = fs::read_to_string(m.credentials_path()).unwrap();
        assert!(saved.contains("fresh-at"), "refresh was not saved: {saved}");
    }

    #[tokio::test]
    async fn a_rejected_refresh_is_an_error_and_names_login() {
        let m = machine().await;
        let (issuer, _rx) = idp("400 Bad Request", r#"{"error":"invalid_grant"}"#);
        m.write_session(&issuer, 1);

        let err = token(m.cwd.path(), 60).await.unwrap_err();
        assert!(err.contains("login"), "{err}");
        assert!(!err.contains("secret-rt"), "refresh token leaked: {err}");
        assert!(!err.contains("secret-at"), "access token leaked: {err}");
    }

    #[tokio::test]
    async fn an_api_key_from_the_file_has_no_expiry() {
        let m = machine().await;
        m.write_credentials(
            r#"{"server_url":"https://example.com","token":"tvk_abc","email":"a@b.com"}"#,
        );

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "tvk_abc");
        assert_eq!(out.expires_at, None);
        assert_eq!(out.kind, "api_key");
        assert_eq!(out.server_url, "https://example.com");
    }

    #[tokio::test]
    async fn no_credential_is_an_error_naming_login() {
        let m = machine().await;

        let err = token(m.cwd.path(), 60).await.unwrap_err();
        assert!(err.contains("login"), "{err}");
        assert!(err.contains("_API_KEY"), "{err}");
        let err = token_or_held(m.cwd.path(), 60).await.unwrap_err();
        assert_eq!(err.held, Held::Nothing);
    }

    /// A key alone does not say which server it is for, and a token handed
    /// out with no server would be sent to whatever the caller guessed.
    #[tokio::test]
    async fn an_env_api_key_without_a_server_url_is_an_error() {
        let mut m = machine().await;
        m.env.set("TRACEVAULT_API_KEY", "tvk_env");

        let err = token(m.cwd.path(), 60).await.unwrap_err();
        assert!(err.contains("SERVER_URL"), "{err}");
        assert!(!err.contains("tvk_env"), "key leaked: {err}");
        let err = token_or_held(m.cwd.path(), 60).await.unwrap_err();
        assert_eq!(err.held, Held::ApiKey);
    }

    #[tokio::test]
    async fn an_env_api_key_with_a_server_url_is_handed_out() {
        let mut m = machine().await;
        m.env.set("TRACEVAULT_API_KEY", "tvk_env");
        m.env.set("TRACEVAULT_SERVER_URL", "https://ci.example.com");

        let out = token(m.cwd.path(), 60).await.unwrap();
        assert_eq!(out.token, "tvk_env");
        assert_eq!(out.kind, "api_key");
        assert_eq!(out.server_url, "https://ci.example.com");
    }

    /// The saved login is for B; the caller targets A. B's credential must
    /// not be handed to a program about to talk to A.
    #[tokio::test]
    async fn a_credential_for_another_instance_is_refused() {
        let mut m = machine().await;
        m.write_credentials(
            r#"{"server_url":"https://instance-b.example.com","token":"tvk_from_file","email":"b@b.com"}"#,
        );
        m.env
            .set("TRACEVAULT_SERVER_URL", "https://instance-a.example.com");

        let err = token(m.cwd.path(), 60).await.unwrap_err();
        assert!(err.contains("https://instance-b.example.com"), "{err}");
        assert!(err.contains("https://instance-a.example.com"), "{err}");
        assert!(!err.contains("tvk_from_file"), "key leaked: {err}");
    }

    /// What a shell's `$(…)` captures must be usable as the header value.
    #[test]
    fn render_plain_is_the_bare_token() {
        assert_eq!(output("at", Some(42), "session").render(false), "at");
    }

    #[test]
    fn render_json_has_exactly_the_contract_keys() {
        let rendered = output("at", Some(42), "session").render(true);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "token": "at",
                "expires_at": 42,
                "server_url": "https://example.com",
                "tracing_url": "https://example.com",
                "kind": "session",
                "email": "a@b.com",
            })
        );
        assert!(!rendered.contains('\n'), "one line: {rendered}");
    }

    /// `expires_at` and `email` are present and null, not missing: a consumer
    /// reading the field gets "does not expire" or "not known" rather than a
    /// key error.
    #[test]
    fn render_json_of_an_api_key_has_a_null_expiry_and_email() {
        let rendered = output("tvk_abc", None, "api_key").render(true);
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "token": "tvk_abc",
                "expires_at": null,
                "server_url": "https://example.com",
                "tracing_url": "https://example.com",
                "kind": "api_key",
                "email": null,
            })
        );
    }

    #[test]
    fn debug_redacts_the_token() {
        let dbg = format!("{:?}", output("secret", Some(1), "session"));
        assert!(!dbg.contains("secret"), "token leaked: {dbg}");
    }
}
