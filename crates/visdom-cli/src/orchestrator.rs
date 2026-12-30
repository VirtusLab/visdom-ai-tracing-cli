//! Visdom Orchestrator, as the remote-session commands use it: who may talk
//! to it, which project and agent a session runs as, and the calls that
//! upload a session bundle, create a chat and list, read and end chats.
//!
//! Every remote command (`visdom remote ps | stop | attach | start`,
//! `visdom push`) goes through here. The Orchestrator takes a Visdom account
//! login only, and only one whose token names it among its audiences; both
//! are checked here, so a developer is told what is wrong instead of getting
//! a bare 401.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tracevault_cli::commands::auth::{Held, NoToken, TokenOutput};

use crate::config::{RepoConfig, UserConfig};
use crate::desktop::percent_encode;
use crate::doctor::Environment;
use crate::gateway::{parse, pick_named, NamedProject};
use crate::remote::shown;

/// The audience the Orchestrator requires in a token (its
/// `VP_OIDC_AUDIENCE`, `orchestrator` in its Helm chart). It checks `aud`
/// strictly, so a token without it is refused whatever else it carries.
pub const ORCHESTRATOR_AUDIENCE: &str = "orchestrator";

/// The only agent driver that can run an interactive session and resume a
/// Claude Code transcript.
pub const CLAUDE_CODE_DRIVER: &str = "claude-code";

/// Listing sessions (`visdom remote ps`) must not hang on an Orchestrator
/// that is away.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// Every other call but the upload.
pub const API_TIMEOUT: Duration = Duration::from_secs(20);
/// Uploading a bundle of up to 25 MB.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// A token with less than this left is refreshed first. It has to last for
/// the call it is read for, not for a whole command: a realm's tokens may live
/// five minutes only, and asking for more would refresh every one of them.
/// Each call reads the login again ([`Orchestrator::bearer`]).
const MIN_TOKEN_SECONDS: i64 = 60;

/// The Orchestrator's own rules for a session's folder (`workdir`).
const WORKDIR_MAX_BYTES: usize = 200;
const RESERVED_ROOTS: &[&str] = &[
    "workspace",
    "project-workspace",
    "work",
    "bin",
    "boot",
    "dev",
    "etc",
    "lib",
    "lib64",
    "nix",
    "opt",
    "proc",
    "root",
    "run",
    "sbin",
    "srv",
    "sys",
    "tmp",
    "usr",
    "var",
];

/// An Orchestrator project, as `GET /api/v1/projects` lists it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Project {
    pub id: String,
    pub slug: String,
    pub name: String,
    /// Set on an archived project, which no session is started in.
    #[serde(default)]
    pub archived_at: Option<serde_json::Value>,
}

/// An agent a remote session can run as: one with the Claude Code driver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub version: i32,
    /// The agent's slug.
    pub name: String,
}

/// What a chat is created from besides the agent: the uploaded bundle and
/// the folder the session runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    /// The upload's `storage_ref`, as [`Orchestrator::upload`] returns it.
    pub attachment_id: String,
    pub workdir: String,
}

/// A chat the Orchestrator created.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Chat {
    pub id: String,
    /// Set when the chat exists but its pod did not start; the chat page
    /// offers a retry.
    #[serde(default)]
    pub pod_launch_error: Option<String>,
}

/// An interactive chat (a remote session), as
/// `GET /api/v1/chat_sessions/interactive` lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct RemoteSession {
    pub id: String,
    pub project_slug: String,
    pub title: Option<String>,
    pub pod_state: String,
    pub terminal_attached: bool,
    /// RFC 3339; empty when the answer holds anything else (an older
    /// Orchestrator sends `time`'s tuple). For display only, so one
    /// unreadable value does not fail the whole list.
    #[serde(default, deserialize_with = "lenient_timestamp")]
    pub created_at: String,
}

impl RemoteSession {
    /// Whether the session's pod is up.
    pub fn running(&self) -> bool {
        self.pod_state == "ready"
    }
}

/// What `GET /api/v1/chat_sessions/{id}` says about a chat, as far as the
/// remote commands need it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ChatStatus {
    /// `Active`, `Completed`, `Failed`, …
    pub status: String,
    pub title: Option<String>,
    /// Whether it is a remote session, and not a chat on the console's page.
    #[serde(default)]
    pub interactive: bool,
}

fn lenient_timestamp<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => s,
        _ => String::new(),
    })
}

/// The Orchestrator at one address, called with one developer's token.
pub struct Orchestrator {
    base: String,
    token: String,
    http: reqwest::Client,
    /// Where the login was read ([`connect`]) and the instance it was for,
    /// to read it again.
    login_from: Option<LoginSource>,
}

/// Where [`connect`] read the login, and the Visdom instance (its
/// `server_url`) that login was for.
struct LoginSource {
    cwd: std::path::PathBuf,
    server_url: String,
}

/// Whose token it is: its issuer, and the first claim it carries that names
/// a person. `None` when none does, or the token cannot be read.
fn identity(token: &str) -> Option<(Option<String>, &'static str, String)> {
    let claims = tracevault_cli::oidc::unverified_claims(token)?;
    let text = |key: &str| {
        let value = claims.get(key)?.as_str()?;
        (!value.is_empty()).then(|| value.to_string())
    };
    ["sub", "preferred_username", "email"]
        .into_iter()
        .find_map(|key| Some((text("iss"), key, text(key)?)))
}

/// Whether the token `now` is of the account `began` was: the same token, or
/// one that names the same person. Tokens that do not tell are not.
fn same_account(began: &str, now: &str) -> bool {
    began == now || matches!((identity(began), identity(now)), (Some(a), Some(b)) if a == b)
}

/// A call that did not succeed: the message, and the status and the
/// server's code when it answered.
struct Failure {
    status: Option<u16>,
    code: Option<String>,
    message: String,
}

/// The server's answer to a refused call (RFC 7807: `code`, `detail`).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Problem {
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) detail: Option<String>,
}

/// What a developer whose login the Orchestrator refused (401) is told to do.
pub(crate) const LOG_IN_AGAIN: &str = "log in again with `visdom login`";

impl Problem {
    /// The problem a refusal's body holds; none of it when the body is not
    /// one.
    pub(crate) fn from_body(body: &[u8]) -> Problem {
        serde_json::from_slice(body).unwrap_or_default()
    }

    /// `answered {status} ({code}): {detail}`, the code and the detail when
    /// the body has them, as [`shown`].
    pub(crate) fn answered(&self, status: u16) -> String {
        let mut message = format!("answered {status}");
        if let Some(code) = &self.code {
            message.push_str(&format!(" ({})", shown(code)));
        }
        if let Some(detail) = &self.detail {
            message.push_str(&format!(": {}", shown(detail)));
        }
        message
    }
}

/// The innermost cause of `e` ("Connection refused (os error 61)"), which
/// says why; reqwest's own text only names the request.
fn root_cause(e: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// The Orchestrator's code for an interactive chat whose agent's container
/// image is not tagged `capability:herdr`.
const NO_HERDR: &str = "chat.interactive_image";

/// What to tell a developer whose agent cannot run an interactive session.
fn no_herdr(agent: &Agent, answered: &str) -> String {
    format!(
        "agent `{}` cannot run a remote session: its container image is not tagged \
         `capability:herdr`, which an interactive session needs. Ask a project operator to give \
         it a container with that tag, or choose another agent with --agent ({answered})",
        agent.name
    )
}

/// `names` joined for a message.
fn listed<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names.into_iter().collect::<Vec<_>>().join(", ")
}

impl Orchestrator {
    pub fn new(base: &str, token: &str) -> Orchestrator {
        // No redirects: the token is for this address and no other.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Orchestrator {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            login_from: None,
        }
    }

    /// The token to send now: the developer's login read again, as
    /// [`connect`] read it (refreshed when it is about to expire), as a
    /// question, a pod's start or an upload may have outlasted the token the
    /// command began with. The one given, when not made by [`connect`].
    ///
    /// A login made meanwhile to another Visdom instance is refused, and
    /// nothing is sent with it: its token is not this Orchestrator's to see.
    /// So is one not known to be of the same account: what was shown and
    /// confirmed (the session's folder, say) was the first one's.
    pub async fn bearer(&self) -> Result<String, String> {
        match &self.login_from {
            None => Ok(self.token.clone()),
            Some(from) => self.renewed(from, checked_login(&from.cwd).await?),
        }
    }

    /// The token of `login`, when it may take the place of the one this
    /// began with.
    fn renewed(&self, from: &LoginSource, login: TokenOutput) -> Result<String, String> {
        if !tracevault_cli::credentials::same_server(&login.server_url, &from.server_url) {
            return Err(changed_instance(&from.server_url, &login.server_url));
        }
        if !same_account(&self.token, &login.token) {
            return Err(
                "your Visdom login changed since this command began, to another account or to \
                 one that cannot be told to be the same: run it again to go on with that login"
                    .to_string(),
            );
        }
        Ok(login.token)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Sends `request` with the token ([`Orchestrator::bearer`]), and gives the answer's body when it
    /// is a success. `step` names what was being done, so that an error
    /// says where it happened.
    async fn send(
        &self,
        step: &str,
        timeout: Duration,
        request: reqwest::RequestBuilder,
    ) -> Result<String, Failure> {
        let token = self.bearer().await.map_err(|message| Failure {
            status: None,
            code: None,
            message,
        })?;
        let response = request
            .bearer_auth(token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| Failure {
                status: None,
                code: None,
                message: if e.is_timeout() {
                    format!(
                        "{step}: the Orchestrator at {} did not answer within {} s",
                        self.base,
                        timeout.as_secs()
                    )
                } else {
                    format!(
                        "{step}: cannot reach the Orchestrator at {} ({e})",
                        self.base
                    )
                },
            })?;
        let status = response.status().as_u16();
        let body = match response.text().await {
            Ok(body) => body,
            // A refusal is told by its status even when its detail is lost.
            Err(_) if !(200..300).contains(&status) => String::new(),
            Err(e) => {
                return Err(Failure {
                    status: Some(status),
                    code: None,
                    message: format!(
                        "{step}: the Orchestrator answered {status}, but its answer could not \
                         be read ({})",
                        root_cause(&e)
                    ),
                })
            }
        };
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let problem = Problem::from_body(body.as_bytes());
        let mut message = format!("{step}: the Orchestrator {}", problem.answered(status));
        if status == 401 {
            message.push_str(&format!(
                "; it did not accept your Visdom login: {LOG_IN_AGAIN}"
            ));
        }
        Err(Failure {
            status: Some(status),
            code: problem.code,
            message,
        })
    }

    async fn get(&self, step: &str, timeout: Duration, path: &str) -> Result<String, String> {
        self.send(step, timeout, self.http.get(self.url(path)))
            .await
            .map_err(|f| f.message)
    }

    /// The address, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The token it was made with: for what it says of the developer, not to
    /// be sent ([`Orchestrator::bearer`]).
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The projects open to the developer; archived ones are left out.
    pub async fn projects(&self) -> Result<Vec<Project>, String> {
        let step = "listing projects";
        let body = self.get(step, API_TIMEOUT, "/api/v1/projects").await?;
        let projects: Vec<Project> = parse(step, &body)?;
        Ok(projects
            .into_iter()
            .filter(|p| p.archived_at.is_none())
            .collect())
    }

    /// The project's agents that can run a remote session (the Claude Code
    /// driver), latest published version of each.
    pub async fn agents(&self, project_id: &str) -> Result<Vec<Agent>, String> {
        #[derive(Deserialize)]
        struct Listed {
            id: String,
            version: i32,
            name: String,
            #[serde(default)]
            driver: Option<String>,
        }
        let step = "listing agents";
        let path = format!("/api/v1/agents?project_id={project_id}&mode=agent");
        let listed: Vec<Listed> = parse(step, &self.get(step, API_TIMEOUT, &path).await?)?;
        Ok(listed
            .into_iter()
            .filter(|a| a.driver.as_deref() == Some(CLAUDE_CODE_DRIVER))
            .map(|a| Agent {
                id: a.id,
                version: a.version,
                name: a.name,
            })
            .collect())
    }

    /// Uploads a session bundle (`handoff.tar.gz`) to the project and
    /// returns its `storage_ref`, the `attachment_id` of a [`Handoff`].
    /// Private: until its session exists only the uploader can open it (an
    /// Orchestrator that does not know the parameter ignores it).
    pub async fn upload(&self, project_id: &str, file: &Path) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Stored {
            storage_ref: String,
        }
        let step = "uploading the bundle";
        let bytes = std::fs::read(file)
            .map_err(|e| format!("{step}: cannot read {}: {e}", file.display()))?;
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name("handoff.tar.gz")
            .mime_str("application/gzip")
            .expect("a valid MIME type");
        let form = reqwest::multipart::Form::new().part("file", part);
        let request = self
            .http
            .post(self.url(&format!(
                "/api/v1/projects/{project_id}/attachments?private=true"
            )))
            .multipart(form);
        let body = self
            .send(step, UPLOAD_TIMEOUT, request)
            .await
            .map_err(|f| f.message)?;
        Ok(parse::<Stored>(step, &body)?.storage_ref)
    }

    /// Creates an interactive, private chat running `agent`, from `handoff`
    /// when given.
    pub async fn create_chat(
        &self,
        project_id: &str,
        agent: &Agent,
        title: &str,
        handoff: Option<&Handoff>,
    ) -> Result<Chat, String> {
        let step = "creating the chat";
        let mut payload = serde_json::json!({
            "agent_id": agent.id,
            "agent_version": agent.version,
            "title": title,
            "visibility": "private",
            "interactive": true,
        });
        if let Some(handoff) = handoff {
            payload["handoff"] = serde_json::json!({
                "attachment_id": handoff.attachment_id,
                "workdir": handoff.workdir,
            });
        }
        let request = self
            .http
            .post(self.url(&format!("/api/v1/projects/{project_id}/chat_sessions")))
            .json(&payload);
        let body =
            self.send(step, API_TIMEOUT, request)
                .await
                .map_err(|f| match f.code.as_deref() {
                    Some(NO_HERDR) => no_herdr(agent, &f.message),
                    _ => f.message,
                })?;
        parse(step, &body)
    }

    /// The developer's interactive chats, newest first as the Orchestrator
    /// orders them.
    pub async fn list_interactive(&self) -> Result<Vec<RemoteSession>, String> {
        let step = "listing remote sessions";
        let body = self
            .get(step, LIST_TIMEOUT, "/api/v1/chat_sessions/interactive")
            .await?;
        parse(step, &body)
    }

    /// One chat's status and title; `None` when the Orchestrator has no such
    /// chat (or does not show it to this developer).
    pub async fn chat_session(&self, id: &str) -> Result<Option<ChatStatus>, String> {
        let step = "looking up the remote session";
        let Ok(segment) = id_segment(id) else {
            return Ok(None);
        };
        let request = self
            .http
            .get(self.url(&format!("/api/v1/chat_sessions/{segment}")));
        match self.send(step, API_TIMEOUT, request).await {
            Ok(body) => parse(step, &body).map(Some),
            Err(Failure {
                status: Some(404), ..
            }) => Ok(None),
            Err(f) => Err(f.message),
        }
    }

    /// Completes a chat: its pod is stopped and the session ends.
    pub async fn complete_chat(&self, id: &str) -> Result<(), String> {
        let step = "completing the remote session";
        let segment = id_segment(id).map_err(|e| format!("{step}: {e}"))?;
        let request = self
            .http
            .post(self.url(&format!("/api/v1/chat_sessions/{segment}/complete")))
            .json(&serde_json::json!({}));
        self.send(step, API_TIMEOUT, request)
            .await
            .map(|_| ())
            .map_err(|f| f.message)
    }
}

/// A session's `id` (from the Orchestrator, or from the command line) as one
/// segment of a URL's path: everything but RFC 3986's unreserved characters
/// is percent-encoded, so that a `/`, `?`, `#` or space in it can neither
/// reach another path nor add a query or fragment. An empty id, `.` and `..`
/// are refused: a URL reads those as steps within its path however they are
/// written.
pub fn id_segment(id: &str) -> Result<String, String> {
    if matches!(id, "" | "." | "..") {
        return Err(format!("{id:?} is not a remote session id"));
    }
    Ok(percent_encode(id))
}

/// The chat's page in the Orchestrator's console.
pub fn chat_url(base: &str, id: &str) -> String {
    format!(
        "{}/orchestrator/operate/chats/{}",
        base.trim_end_matches('/'),
        percent_encode(id)
    )
}

/// Checks a session's folder against the Orchestrator's rules
/// (`vp_chat::validate_handoff_workdir`; keep the two in step) before
/// anything is built or sent: absolute, at most 200 bytes, no empty, `.` or
/// `..` component, no control character, and not a system directory, the
/// runtime image's home `/home/node`, or `/home`, which holds it.
pub fn validate_workdir(path: &str) -> Result<(), String> {
    if path.len() > WORKDIR_MAX_BYTES {
        return Err(format!(
            "the session's folder is longer than {WORKDIR_MAX_BYTES} bytes"
        ));
    }
    let Some(rest) = path.strip_prefix('/') else {
        return Err("the session's folder must be an absolute path".into());
    };
    if path.chars().any(char::is_control) {
        return Err("the session's folder has a control character in its name".into());
    }
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.iter().any(|c| matches!(*c, "" | "." | "..")) {
        return Err("the session's folder has an empty, `.` or `..` part".into());
    }
    if RESERVED_ROOTS.contains(&parts[0]) {
        return Err(format!(
            "the session's folder may not be under /{}, which the Orchestrator reserves",
            parts[0]
        ));
    }
    if parts[0] == "home" && parts.get(1) == Some(&"node") {
        return Err("the session's folder may not be under /home/node, the pod's home".into());
    }
    if parts == ["home"] {
        return Err("the session's folder may not be /home, which holds the pod's home".into());
    }
    Ok(())
}

/// What a developer whose credential is an API key is told: the
/// Orchestrator takes none.
const API_KEY_REFUSED: &str = "the Orchestrator takes a Visdom account login, and this login is \
                               an API key: run `visdom login` (and unset VISDOM_API_KEY or \
                               TRACEVAULT_API_KEY if one is set)";

/// Whether the Orchestrator can take this login: a Visdom account login (not
/// an API key) whose token names [`ORCHESTRATOR_AUDIENCE`]. A token whose
/// audiences cannot be read is let through; the Orchestrator decides.
pub fn check_login(login: &TokenOutput) -> Result<(), String> {
    if login.kind != "session" {
        return Err(API_KEY_REFUSED.to_string());
    }
    let Some(audiences) = tracevault_cli::oidc::unverified_audiences(&login.token) else {
        return Ok(());
    };
    if audiences.iter().any(|a| a == ORCHESTRATOR_AUDIENCE) {
        return Ok(());
    }
    // A login given a Control Plane names it; one given a tracing server
    // does not know it.
    let control_plane = match &login.tracing_url {
        Some(tracing) if *tracing == login.server_url => "<Control Plane address>",
        _ => login.server_url.as_str(),
    };
    let carried = if audiences.is_empty() {
        "none".to_string()
    } else {
        listed(audiences.iter().map(String::as_str))
    };
    Err(format!(
        "your Visdom login does not carry the Orchestrator's audience \
         (`{ORCHESTRATOR_AUDIENCE}`); it carries: {carried}. The Keycloak client `visdom-cli` \
         has to add that audience to the tokens it issues (ask your Visdom administrator); once \
         it does, log in again: `visdom login --server-url {control_plane}`"
    ))
}

/// The login that applies in `cwd`, checked, its token refreshed if needed:
/// the token and the address it is for, from one reading of the
/// credentials.
pub async fn checked_login(cwd: &Path) -> Result<TokenOutput, String> {
    let login = tracevault_cli::commands::auth::token_or_held(cwd, MIN_TOKEN_SECONDS)
        .await
        .map_err(|e| login_failure(&e))?;
    check_login(&login)?;
    Ok(login)
}

/// What to say when the login gives no token, by the credential held.
/// An API key is refused as [`check_login`] refuses it, whatever kept it
/// from giving a token (a missing server URL, say): setting that would not
/// help. With nothing, how to log in, and not the tracing commands' "or set
/// VISDOM_API_KEY": the Orchestrator takes no API key. Otherwise why.
fn login_failure(NoToken { held, message }: &NoToken) -> String {
    match held {
        Held::ApiKey => API_KEY_REFUSED.to_string(),
        Held::Nothing => "the Orchestrator needs a Visdom account login, and you are not logged \
                          in: run `visdom login --server-url <Control Plane address>`"
            .to_string(),
        Held::Account | Held::Unknown => {
            format!("the Orchestrator needs a Visdom account login: {message}")
        }
    }
}

/// What a developer whose login moved to another Visdom instance (`now`)
/// while a command for `began` ran is told.
fn changed_instance(began: &str, now: &str) -> String {
    format!(
        "your Visdom login changed to another Visdom instance ({now}) since this command began \
         with {began}, and its token is not sent to this Orchestrator: log back in with `visdom \
         login --server-url {began}`"
    )
}

/// The Orchestrator, at its address and with the developer's checked login.
/// The login is read once: when the suite has to be asked where the
/// Orchestrator is, it is asked at the address that login is for.
pub fn connect(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
) -> Result<Orchestrator, String> {
    let mut login = None;
    let url = crate::endpoints::orchestrator_url_for(env, runtime, || {
        let read = runtime.block_on(checked_login(&env.cwd))?;
        let suite = read.server_url.clone();
        login = Some(read);
        Ok(suite)
    })?;
    let login = match login {
        Some(login) => login,
        None => runtime.block_on(checked_login(&env.cwd))?,
    };
    Ok(Orchestrator {
        login_from: Some(LoginSource {
            cwd: env.cwd.clone(),
            server_url: login.server_url.clone(),
        }),
        ..Orchestrator::new(&url, &login.token)
    })
}

/// The project somebody chose: `--project`, then `project` under
/// `[orchestrator]` in the repository config, then in the user config.
pub fn configured_project(
    flag: Option<&str>,
    repo: &RepoConfig,
    user: &UserConfig,
) -> Option<String> {
    [
        flag.map(str::to_string),
        repo.orchestrator.project.clone(),
        user.orchestrator.project.clone(),
    ]
    .into_iter()
    .flatten()
    .map(|p| p.trim().to_string())
    .find(|p| !p.is_empty())
}

/// [`configured_project`] with the config files that apply in `env`.
pub fn project_setting(env: &Environment, flag: Option<&str>) -> Result<Option<String>, String> {
    let repo = match crate::doctor::settings_dir(&env.cwd) {
        Some(dir) => crate::config::load_repo_config_in(&dir)?,
        None => RepoConfig::default(),
    };
    let user = crate::config::load_user_config_in(&env.config_root)?;
    Ok(configured_project(flag, &repo, &user))
}

impl NamedProject for Project {
    fn slug(&self) -> &str {
        &self.slug
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
}

/// The project to use: the configured one (its id, slug or name; see
/// [`pick_named`]), else the only one there is. Otherwise the choice is the
/// developer's, and the error names what to choose from.
pub fn pick_project(configured: Option<&str>, projects: &[Project]) -> Result<Project, String> {
    pick_named(
        configured,
        projects,
        "the Orchestrator lists no project open to you: ask a project operator to grant you \
         access to one",
        |wanted, names| {
            format!("the Orchestrator has no project `{wanted}` open to you (it lists: {names})")
        },
        |wanted, names| {
            format!(
                "several Orchestrator projects open to you are named `{wanted}` ({names}): choose \
                 one by its slug or id with --project"
            )
        },
        |names| {
            format!(
                "several Orchestrator projects are open to you ({names}): choose one with \
                 --project, or set `project` under `[orchestrator]` in .visdom/config.toml or in \
                 your visdom config"
            )
        },
    )
}

/// The agent to use: the one asked for (its id, else its name), else the only
/// one.
/// Otherwise the error names what to choose from.
pub fn pick_agent(
    wanted: Option<&str>,
    project: &Project,
    agents: &[Agent],
) -> Result<Agent, String> {
    let names = || listed(agents.iter().map(|a| a.name.as_str()));
    if let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) {
        return agents
            .iter()
            .find(|a| a.id == wanted)
            .or_else(|| agents.iter().find(|a| a.name == wanted))
            .cloned()
            .ok_or_else(|| {
                if agents.is_empty() {
                    format!(
                        "project {} has no {CLAUDE_CODE_DRIVER} agent, so none named `{wanted}`",
                        project.slug
                    )
                } else {
                    format!(
                        "project {} has no {CLAUDE_CODE_DRIVER} agent `{wanted}` (it has: {})",
                        project.slug,
                        names()
                    )
                }
            });
    }
    match agents {
        [] => Err(format!(
            "project {} has no {CLAUDE_CODE_DRIVER} agent to run the session: ask a project \
             operator to publish one",
            project.slug
        )),
        [only] => Ok(only.clone()),
        _ => Err(format!(
            "project {} has several {CLAUDE_CODE_DRIVER} agents ({}): choose one with --agent",
            project.slug,
            names()
        )),
    }
}

/// [`pick_project`] among the projects the Orchestrator lists.
pub async fn choose_project(
    orchestrator: &Orchestrator,
    configured: Option<&str>,
) -> Result<Project, String> {
    pick_project(configured, &orchestrator.projects().await?)
}

/// [`pick_agent`] among the project's Claude Code agents.
pub async fn choose_agent(
    orchestrator: &Orchestrator,
    project: &Project,
    wanted: Option<&str>,
) -> Result<Agent, String> {
    pick_agent(wanted, project, &orchestrator.agents(&project.id).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::MockServer;

    #[test]
    fn a_problems_code_and_detail_are_escaped_and_plain_text_kept() {
        let problem = Problem {
            code: Some("runs.no_capacity".into()),
            detail: Some("no room for another pod".into()),
        };
        assert_eq!(
            problem.answered(503),
            "answered 503 (runs.no_capacity): no room for another pod"
        );
        let problem = Problem {
            code: Some("x\x1b[2J".into()),
            detail: Some("no\r\nfake line".into()),
        };
        let said = problem.answered(503);
        assert!(!said.chars().any(char::is_control), "{said:?}");
    }

    fn orchestrator(server: &MockServer) -> Orchestrator {
        Orchestrator::new(&format!("{}/", server.url), "tok-1")
    }

    fn coder() -> Agent {
        Agent {
            id: "A1".into(),
            version: 3,
            name: "coder".into(),
        }
    }

    fn project(id: &str, slug: &str, name: &str) -> Project {
        Project {
            id: id.into(),
            slug: slug.into(),
            name: name.into(),
            archived_at: None,
        }
    }

    const PROJECTS: &str = "GET /api/v1/projects";
    const AGENTS: &str = "GET /api/v1/agents?project_id=P1&mode=agent";
    const UPLOAD: &str = "POST /api/v1/projects/P1/attachments?private=true";
    const CREATE: &str = "POST /api/v1/projects/P1/chat_sessions";
    const INTERACTIVE: &str = "GET /api/v1/chat_sessions/interactive";

    #[tokio::test]
    async fn projects_are_listed_with_the_developers_token() {
        let server = MockServer::start(&[(
            PROJECTS,
            200,
            r#"[{"id":"P1","slug":"alpha","name":"Alpha","created_by":"U","created_at":"2026-12-01T10:00:00Z","managed_by":"control_plane"},
                {"id":"P2","slug":"beta","name":"Beta","archived_at":"2026-12-02T10:00:00Z"},
                {"id":"P3","slug":"gamma","name":"Gamma","archived_at":null}]"#,
        )]);
        let projects = orchestrator(&server).projects().await.unwrap();
        assert_eq!(
            projects,
            vec![
                project("P1", "alpha", "Alpha"),
                project("P3", "gamma", "Gamma")
            ]
        );
        let request = &server.requests()[0];
        assert_eq!(request.route, PROJECTS);
        assert_eq!(request.authorization.as_deref(), Some("Bearer tok-1"));
    }

    #[test]
    fn the_project_is_the_flag_then_the_repository_then_the_user_config() {
        let repo: RepoConfig = toml::from_str("[orchestrator]\nproject = \"repo-p\"\n").unwrap();
        let user: UserConfig = toml::from_str("[orchestrator]\nproject = \"user-p\"\n").unwrap();
        let none_repo = RepoConfig::default();
        let none_user = UserConfig::default();
        assert_eq!(
            configured_project(Some("flag-p"), &repo, &user).as_deref(),
            Some("flag-p")
        );
        assert_eq!(
            configured_project(None, &repo, &user).as_deref(),
            Some("repo-p")
        );
        assert_eq!(
            configured_project(None, &none_repo, &user).as_deref(),
            Some("user-p")
        );
        assert_eq!(configured_project(None, &none_repo, &none_user), None);
        // A blank value is no choice.
        assert_eq!(
            configured_project(Some(" "), &repo, &user).as_deref(),
            Some("repo-p")
        );
    }

    #[test]
    fn the_project_is_the_configured_one_or_the_only_one() {
        let one = [project("P1", "alpha", "Alpha")];
        let two = [
            project("P1", "alpha", "Alpha"),
            project("P2", "beta", "Beta"),
        ];
        assert_eq!(pick_project(None, &one).unwrap().id, "P1");
        assert_eq!(pick_project(Some(" beta "), &two).unwrap().id, "P2");
        assert_eq!(pick_project(Some("P2"), &two).unwrap().slug, "beta");
        assert_eq!(pick_project(Some("Beta"), &two).unwrap().id, "P2");
        let err = pick_project(None, &two).unwrap_err();
        assert!(
            err.contains("alpha, beta")
                && err.contains("--project")
                && err.contains("`project` under `[orchestrator]`"),
            "{err}"
        );
        let err = pick_project(Some("gamma"), &two).unwrap_err();
        assert!(
            err.contains("`gamma`") && err.contains("alpha, beta"),
            "{err}"
        );
        let err = pick_project(None, &[]).unwrap_err();
        assert!(err.contains("no project"), "{err}");
    }

    #[test]
    fn an_exact_slug_wins_over_another_projects_name() {
        let projects = [
            project("P1", "one", "alpha"),
            project("P2", "alpha", "Two"),
            project("P3", "P1", "Three"),
        ];
        assert_eq!(pick_project(Some("alpha"), &projects).unwrap().id, "P2");
        // An id wins over a slug.
        assert_eq!(pick_project(Some("P1"), &projects).unwrap().id, "P1");
    }

    #[test]
    fn a_name_several_projects_have_is_refused_as_ambiguous() {
        let projects = [
            project("P1", "team-a", "Team"),
            project("P2", "team-b", "Team"),
            project("P3", "other", "Other"),
        ];
        let err = pick_project(Some("Team"), &projects).unwrap_err();
        assert!(
            err.contains("`Team`")
                && err.contains("team-a, team-b")
                && !err.contains("other")
                && err.contains("--project"),
            "{err}"
        );
        assert_eq!(pick_project(Some("team-b"), &projects).unwrap().id, "P2");
        assert_eq!(pick_project(Some("Other"), &projects).unwrap().id, "P3");
    }

    /// A server that promises `length` bytes, sends `sent` and hangs up.
    fn cut_short(status: u16, length: usize, sent: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {length}\r\nconnection: close\r\n\r\n{sent}"
                );
            }
        });
        url
    }

    #[tokio::test]
    async fn an_answer_cut_short_is_an_error_naming_the_step_and_status() {
        let o = Orchestrator::new(&cut_short(200, 100, "{\"id\""), "tok-1");
        let err = o.complete_chat("C1").await.unwrap_err();
        assert!(
            err.starts_with("completing the remote session: the Orchestrator answered 200"),
            "{err}"
        );
        assert!(err.contains("could not be read"), "{err}");
        let err = o.chat_session("C1").await.unwrap_err();
        assert!(
            err.starts_with("looking up the remote session: the Orchestrator answered 200"),
            "{err}"
        );
        assert!(!err.contains("EOF while parsing"), "{err}");
    }

    #[tokio::test]
    async fn only_claude_code_agents_are_offered() {
        let server = MockServer::start(&[(
            AGENTS,
            200,
            r#"[{"id":"A1","name":"coder","version":3,"driver":"claude-code","mode":"agent"},
                {"id":"A2","name":"other","version":1,"driver":"codex"},
                {"id":"A3","name":"none","version":1}]"#,
        )]);
        let agents = orchestrator(&server).agents("P1").await.unwrap();
        assert_eq!(agents, vec![coder()]);
        assert_eq!(server.routes(), [AGENTS]);
        assert_eq!(
            server.requests()[0].authorization.as_deref(),
            Some("Bearer tok-1")
        );
    }

    #[test]
    fn the_agent_is_the_one_asked_for_or_the_only_one() {
        let alpha = project("P1", "alpha", "Alpha");
        let fixer = Agent {
            id: "A4".into(),
            version: 2,
            name: "fixer".into(),
        };
        assert_eq!(pick_agent(None, &alpha, &[coder()]).unwrap(), coder());
        let two = [coder(), fixer.clone()];
        let err = pick_agent(None, &alpha, &two).unwrap_err();
        assert!(
            err.contains("coder, fixer") && err.contains("--agent") && err.contains("alpha"),
            "{err}"
        );
        assert_eq!(pick_agent(Some("fixer"), &alpha, &two).unwrap(), fixer);
        assert_eq!(pick_agent(Some("A1"), &alpha, &two).unwrap(), coder());
        let err = pick_agent(Some("nope"), &alpha, &two).unwrap_err();
        assert!(
            err.contains("`nope`") && err.contains("coder, fixer"),
            "{err}"
        );
        let err = pick_agent(None, &alpha, &[]).unwrap_err();
        assert!(
            err.contains("no claude-code agent") && err.contains("alpha"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_project_and_agent_are_chosen_from_what_the_orchestrator_lists() {
        let server = MockServer::start(&[
            (
                PROJECTS,
                200,
                r#"[{"id":"P1","slug":"alpha","name":"Alpha"}]"#,
            ),
            (
                AGENTS,
                200,
                r#"[{"id":"A1","name":"coder","version":3,"driver":"claude-code"}]"#,
            ),
        ]);
        let o = orchestrator(&server);
        let alpha = choose_project(&o, None).await.unwrap();
        assert_eq!(alpha.slug, "alpha");
        assert_eq!(choose_agent(&o, &alpha, None).await.unwrap(), coder());
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
    }

    #[tokio::test]
    async fn the_bundle_is_uploaded_as_multipart_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("handoff.tar.gz");
        let content: Vec<u8> = (0..=255u8).chain(*b"\r\n--x\r\n").collect();
        std::fs::write(&file, &content).unwrap();
        let server = MockServer::start(&[(
            UPLOAD,
            200,
            r#"{"kind":"file","storage_ref":"ATT1","filename":"handoff.tar.gz"}"#,
        )]);
        let stored = orchestrator(&server).upload("P1", &file).await.unwrap();
        assert_eq!(stored, "ATT1");
        let request = &server.requests()[0];
        assert_eq!(request.route, UPLOAD);
        assert_eq!(request.authorization.as_deref(), Some("Bearer tok-1"));
        let content_type = request.header("content-type")[0];
        assert!(
            content_type.starts_with("multipart/form-data; boundary="),
            "{content_type}"
        );
        let body = String::from_utf8_lossy(&request.raw_body).to_lowercase();
        assert!(
            body.contains("name=\"file\"; filename=\"handoff.tar.gz\""),
            "{body}"
        );
        assert!(body.contains("content-type: application/gzip"), "{body}");
        assert!(
            request
                .raw_body
                .windows(content.len())
                .any(|w| w == content.as_slice()),
            "the exact file bytes are in the body"
        );
    }

    #[tokio::test]
    async fn a_bundle_that_cannot_be_read_is_not_sent() {
        let server = MockServer::start(&[]);
        let err = orchestrator(&server)
            .upload("P1", Path::new("/nonexistent/handoff.tar.gz"))
            .await
            .unwrap_err();
        assert!(
            err.starts_with("uploading the bundle: cannot read /nonexistent/handoff.tar.gz"),
            "{err}"
        );
        assert!(server.routes().is_empty());
    }

    #[tokio::test]
    async fn a_chat_is_created_interactive_with_the_handoff() {
        let server = MockServer::start(&[(CREATE, 201, r#"{"id":"C1","title":"t"}"#)]);
        let handoff = Handoff {
            attachment_id: "ATT".into(),
            workdir: "/Users/tk/repo".into(),
        };
        let chat = orchestrator(&server)
            .create_chat("P1", &coder(), "My title", Some(&handoff))
            .await
            .unwrap();
        assert_eq!(
            chat,
            Chat {
                id: "C1".into(),
                pod_launch_error: None
            }
        );
        let request = &server.requests()[0];
        assert_eq!(request.route, CREATE);
        assert_eq!(request.authorization.as_deref(), Some("Bearer tok-1"));
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"agent_id":"A1","agent_version":3,"title":"My title",
                "visibility":"private","interactive":true,
                "handoff":{"attachment_id":"ATT","workdir":"/Users/tk/repo"}})
        );
    }

    #[tokio::test]
    async fn a_chat_without_a_handoff_sends_none() {
        let server = MockServer::start(&[(CREATE, 201, r#"{"id":"C1"}"#)]);
        orchestrator(&server)
            .create_chat("P1", &coder(), "t", None)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        assert_eq!(body["interactive"], serde_json::json!(true));
        assert!(body.get("handoff").is_none(), "{body}");
    }

    #[tokio::test]
    async fn a_pod_that_did_not_start_is_reported_with_the_chat() {
        let server = MockServer::start(&[(
            CREATE,
            201,
            r#"{"id":"C1","title":"t","pod_launch_error":"quota exceeded"}"#,
        )]);
        let chat = orchestrator(&server)
            .create_chat("P1", &coder(), "t", None)
            .await
            .unwrap();
        assert_eq!(chat.id, "C1");
        assert_eq!(chat.pod_launch_error.as_deref(), Some("quota exceeded"));
    }

    #[tokio::test]
    async fn http_errors_name_the_step_the_status_and_the_detail() {
        let server = MockServer::start(&[(
            CREATE,
            422,
            r#"{"code":"chat.handoff.invalid_workdir","detail":"workdir may not be under /srv"}"#,
        )]);
        let err = orchestrator(&server)
            .create_chat("P1", &coder(), "t", None)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "creating the chat: the Orchestrator answered 422 (chat.handoff.invalid_workdir): \
             workdir may not be under /srv"
        );
        let server = MockServer::start(&[(PROJECTS, 500, "oops")]);
        assert_eq!(
            orchestrator(&server).projects().await.unwrap_err(),
            "listing projects: the Orchestrator answered 500"
        );
    }

    #[tokio::test]
    async fn an_agent_without_herdr_is_named_as_the_reason() {
        let server = MockServer::start(&[(
            CREATE,
            422,
            r#"{"code":"chat.interactive_image","detail":"an interactive chat needs a container image with the capability:herdr tag"}"#,
        )]);
        let err = orchestrator(&server)
            .create_chat("P1", &coder(), "t", None)
            .await
            .unwrap_err();
        assert!(
            err.contains("agent `coder`")
                && err.contains("`capability:herdr`")
                && err.contains("--agent")
                && err.contains("422"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_refused_login_says_to_log_in_again() {
        let server = MockServer::start(&[(PROJECTS, 401, "")]);
        let err = orchestrator(&server).projects().await.unwrap_err();
        assert!(
            err.starts_with("listing projects: the Orchestrator answered 401")
                && err.contains("did not accept your Visdom login")
                && err.contains("visdom login"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_orchestrator_that_is_away_is_named() {
        // Nothing listens on port 1.
        let o = Orchestrator::new("http://127.0.0.1:1", "t");
        let err = o.list_interactive().await.unwrap_err();
        assert!(
            err.starts_with(
                "listing remote sessions: cannot reach the Orchestrator at http://127.0.0.1:1"
            ),
            "{err}"
        );
    }

    fn failure(held: Held, message: &str) -> String {
        login_failure(&NoToken {
            held,
            message: message.to_string(),
        })
    }

    #[test]
    fn no_login_at_all_says_how_to_log_in_and_not_to_use_an_api_key() {
        let err = failure(
            Held::Nothing,
            "Not logged in to Visdom. Run `visdom login` (or set X).",
        );
        assert!(
            err.contains("not logged in") && err.contains("visdom login --server-url"),
            "{err}"
        );
        assert!(!err.contains("API") && !err.contains("(or set"), "{err}");
    }

    #[test]
    fn an_api_key_that_gives_no_token_is_refused_as_an_api_key() {
        let err = failure(
            Held::ApiKey,
            "No Visdom server URL is configured for this credential: set VISDOM_SERVER_URL",
        );
        assert!(
            err.contains("this login is an API key") && err.contains("unset VISDOM_API_KEY"),
            "{err}"
        );
        assert!(!err.contains("VISDOM_SERVER_URL"), "{err}");
    }

    #[test]
    fn a_login_that_gives_no_token_says_why() {
        for held in [Held::Account, Held::Unknown] {
            let err = failure(held, "the session ran out");
            assert_eq!(
                err,
                "the Orchestrator needs a Visdom account login: the session ran out"
            );
        }
    }

    #[tokio::test]
    async fn interactive_chats_are_listed() {
        let server = MockServer::start(&[(
            INTERACTIVE,
            200,
            r#"[{"id":"0194a","project_id":"0194b","project_slug":"alpha-1a2b","title":"detached","status":"Active","pod_state":"absent","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z","last_active_at":"2026-12-08T10:00:00Z"},
                {"id":"0194c","project_id":"0194b","project_slug":"alpha-1a2b","title":null,"status":"Active","pod_state":"ready","terminal_attached":true,"created_at":"2026-12-08T10:00:00Z","last_active_at":"2026-12-08T10:00:00Z"}]"#,
        )]);
        let rows = orchestrator(&server).list_interactive().await.unwrap();
        assert_eq!(server.routes(), [INTERACTIVE]);
        assert_eq!(
            server.requests()[0].authorization.as_deref(),
            Some("Bearer tok-1")
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].project_slug, "alpha-1a2b");
        assert_eq!(rows[0].title.as_deref(), Some("detached"));
        assert_eq!(rows[0].pod_state, "absent");
        assert!(!rows[0].terminal_attached && !rows[0].running());
        assert_eq!(rows[1].title, None);
        assert!(rows[1].terminal_attached && rows[1].running());
    }

    /// A row exactly as the Orchestrator sends it: copied (by visbox) from
    /// the output of its `interactive_list_returns_only_own_active_interactive`
    /// test (vp-api, chat_interactive_list_test.rs).
    const SERVER_ROW: &str = r#"{"created_at":"2026-12-08T15:19:33.314507Z","id":"01a2563d-14c1-7483-b52c-4197d64c6f3a","last_active_at":"2026-12-08T15:19:23.314507Z","pod_state":"absent","project_id":"01a2563d-13ec-76c2-b83b-6ad4f4b9d0fb","project_slug":"alpha-01a2563d13ea773a8735ba45cf129fca","status":"Active","terminal_attached":false,"title":"detached"}"#;

    #[tokio::test]
    async fn the_servers_own_row_is_read() {
        let server = MockServer::start(&[(INTERACTIVE, 200, &format!("[{SERVER_ROW}]"))]);
        let rows = orchestrator(&server).list_interactive().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "01a2563d-14c1-7483-b52c-4197d64c6f3a");
        assert_eq!(
            rows[0].project_slug,
            "alpha-01a2563d13ea773a8735ba45cf129fca"
        );
        assert_eq!(rows[0].created_at, "2026-12-08T15:19:33.314507Z");
    }

    #[tokio::test]
    async fn tuple_timestamps_do_not_fail_the_list() {
        // `time`'s default serialisation, which an older Orchestrator sends:
        // a column shown for display only must not fail the whole list.
        let row = SERVER_ROW
            .replace(
                r#""2026-12-08T15:19:33.314507Z""#,
                "[2026,342,15,19,33,314507000,0,0,0]",
            )
            .replace(
                r#""2026-12-08T15:19:23.314507Z""#,
                "[2026,342,15,19,23,314507000,0,0,0]",
            );
        let server = MockServer::start(&[(INTERACTIVE, 200, &format!("[{row}]"))]);
        let rows = orchestrator(&server).list_interactive().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].created_at, "");
        // A missing one reads the same way.
        let row = SERVER_ROW.replace(r#""created_at":"2026-12-08T15:19:33.314507Z","#, "");
        let server = MockServer::start(&[(INTERACTIVE, 200, &format!("[{row}]"))]);
        let rows = orchestrator(&server).list_interactive().await.unwrap();
        assert_eq!(rows[0].created_at, "");
    }

    #[tokio::test]
    async fn one_chat_is_read_and_an_unknown_one_is_none() {
        let server = MockServer::start(&[
            (
                "GET /api/v1/chat_sessions/C1",
                200,
                r#"{"id":"C1","status":"Completed","title":"t","interactive":true}"#,
            ),
            (
                "GET /api/v1/chat_sessions/C3",
                500,
                r#"{"code":"internal.unexpected","detail":"boom"}"#,
            ),
        ]);
        let o = orchestrator(&server);
        assert_eq!(
            o.chat_session("C1").await.unwrap(),
            Some(ChatStatus {
                status: "Completed".into(),
                title: Some("t".into()),
                interactive: true,
            })
        );
        // The mock answers 404 for any route it was not given.
        assert_eq!(o.chat_session("C2").await.unwrap(), None);
        let err = o.chat_session("C3").await.unwrap_err();
        assert_eq!(
            err,
            "looking up the remote session: the Orchestrator answered 500 (internal.unexpected): boom"
        );
        assert_eq!(
            server.requests()[0].authorization.as_deref(),
            Some("Bearer tok-1")
        );
    }

    #[tokio::test]
    async fn completing_a_chat_posts_to_complete() {
        let server = MockServer::start(&[("POST /api/v1/chat_sessions/C1/complete", 200, "")]);
        let o = orchestrator(&server);
        o.complete_chat("C1").await.unwrap();
        let request = &server.requests()[0];
        assert_eq!(request.route, "POST /api/v1/chat_sessions/C1/complete");
        assert_eq!(request.authorization.as_deref(), Some("Bearer tok-1"));
        let err = o.complete_chat("C2").await.unwrap_err();
        assert!(
            err.starts_with("completing the remote session: the Orchestrator answered 404"),
            "{err}"
        );
    }

    /// An id with characters that would end or leave its path segment.
    const ODD_ID: &str = "a/b?c#d e";
    const ODD_SEGMENT: &str = "a%2Fb%3Fc%23d%20e";

    #[tokio::test]
    async fn a_session_id_is_one_path_segment() {
        let read = format!("GET /api/v1/chat_sessions/{ODD_SEGMENT}");
        let complete = format!("POST /api/v1/chat_sessions/{ODD_SEGMENT}/complete");
        let server = MockServer::start(&[
            (
                read.as_str(),
                200,
                r#"{"id":"x","status":"Running","title":"t","interactive":true}"#,
            ),
            (complete.as_str(), 200, ""),
        ]);
        let o = orchestrator(&server);
        assert!(o.chat_session(ODD_ID).await.unwrap().is_some());
        o.complete_chat(ODD_ID).await.unwrap();
        assert_eq!(server.routes(), vec![read, complete]);
        assert_eq!(
            chat_url("https://orch.example.com", ODD_ID),
            format!("https://orch.example.com/orchestrator/operate/chats/{ODD_SEGMENT}")
        );
    }

    #[tokio::test]
    async fn a_dot_id_is_no_session_and_nothing_is_sent() {
        let server = MockServer::start(&[]);
        let o = orchestrator(&server);
        for id in ["", ".", ".."] {
            assert_eq!(o.chat_session(id).await.unwrap(), None, "{id:?}");
            let err = o.complete_chat(id).await.unwrap_err();
            assert_eq!(
                err,
                format!("completing the remote session: {id:?} is not a remote session id")
            );
        }
        assert!(server.routes().is_empty(), "{:?}", server.routes());
    }

    #[test]
    fn the_chat_page_is_under_the_console() {
        assert_eq!(
            chat_url("https://orch.example.com/", "C1"),
            "https://orch.example.com/orchestrator/operate/chats/C1"
        );
    }

    #[test]
    fn workdir_rules_match_the_orchestrator() {
        for ok in [
            "/Users/me/Projects/repo",
            "/home/dev/src/x y",
            "/private/tmp/r",
            "/Users/me/Ünï",
            "/homework/x",
            "/workspaces/repo",
            "/Users/me/work",
        ] {
            assert!(validate_workdir(ok).is_ok(), "{ok}");
        }
        let long = format!("/{}", "a".repeat(200));
        for bad in [
            "",
            "relative/x",
            "/",
            "/Users/me/",
            "/Users//me",
            "/Users/me/../x",
            "/Users/./me",
            "/workspace/ns",
            "/project-workspace",
            "/work",
            "/work/outputs",
            "/usr/local/x",
            "/etc",
            "/tmp/x",
            "/srv/repo",
            "/opt/x",
            "/var/x",
            "/home",
            "/home/node",
            "/home/node/x",
            "/Users/me/a\nb",
            long.as_str(),
        ] {
            assert!(validate_workdir(bad).is_err(), "{bad:?}");
        }
    }

    /// An unsigned JWT with `claims` as its payload.
    fn jwt(claims: serde_json::Value) -> String {
        use base64::Engine;
        let encode = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        format!(
            "{}.{}.sig",
            encode(br#"{"alg":"RS256"}"#),
            encode(claims.to_string().as_bytes())
        )
    }

    fn login(token: String, kind: &'static str) -> TokenOutput {
        TokenOutput {
            token,
            expires_at: None,
            server_url: "https://cp.example.com".into(),
            tracing_url: Some("https://tracing.example.com".into()),
            kind,
            email: None,
        }
    }

    /// The audiences a real `visdom login` token carries today.
    const TODAYS_AUDIENCES: [&str; 5] = [
        "ai-tracing",
        "control-plane",
        "context",
        "ai-gateway",
        "account",
    ];

    #[test]
    fn a_login_read_again_is_taken_only_as_the_same_account() {
        let began =
            |claims: &serde_json::Value| Orchestrator::new("http://o", &jwt(claims.clone()));
        let from = LoginSource {
            cwd: "/".into(),
            server_url: "https://cp.example.com/".into(),
        };
        let sub = serde_json::json!({"iss": "i", "sub": "a", "email": "a@x.com", "exp": 1});
        let user = serde_json::json!({"iss": "i", "preferred_username": "ann", "exp": 1});
        let email = serde_json::json!({"email": "a@x.com", "exp": 1});
        let nobody = serde_json::json!({"iss": "i", "exp": 1});
        let with = |claims: &serde_json::Value, key: &str, value: serde_json::Value| {
            let mut claims = claims.clone();
            claims[key] = value;
            claims
        };
        for (first, then, taken) in [
            (&sub, with(&sub, "exp", 2.into()), true),
            // An account may change its email.
            (&sub, with(&sub, "email", "b@x.com".into()), true),
            (&sub, with(&sub, "sub", "b".into()), false),
            (&sub, with(&sub, "iss", "j".into()), false),
            (&sub, email.clone(), false),
            (&user, with(&user, "exp", 2.into()), true),
            (
                &user,
                with(&user, "preferred_username", "bob".into()),
                false,
            ),
            (&email, with(&email, "exp", 2.into()), true),
            (&email, with(&email, "email", "b@x.com".into()), false),
            // Nothing tells whose it is: only the very same token.
            (&nobody, nobody.clone(), true),
            (&nobody, with(&nobody, "exp", 2.into()), false),
        ] {
            let token = jwt(then.clone());
            let got = began(first).renewed(&from, login(token.clone(), "session"));
            match got {
                Ok(renewed) => assert!(taken && renewed == token, "{first} {then}"),
                Err(e) => assert!(
                    !taken && e.contains("another account"),
                    "{first} {then}: {e}"
                ),
            }
        }
        let mut elsewhere = login(jwt(sub.clone()), "session");
        elsewhere.server_url = "https://other.example.com".into();
        let err = began(&sub).renewed(&from, elsewhere).unwrap_err();
        assert!(err.contains("another Visdom instance"), "{err}");
    }

    #[test]
    fn an_agents_id_comes_before_anothers_name() {
        let named_like_it = Agent {
            id: "A2".into(),
            name: "A1".into(),
            ..coder()
        };
        let alpha = project("P1", "alpha", "Alpha");
        for agents in [
            [coder(), named_like_it.clone()],
            [named_like_it.clone(), coder()],
        ] {
            assert_eq!(pick_agent(Some("A1"), &alpha, &agents).unwrap(), coder());
        }
    }

    #[test]
    fn a_login_for_the_orchestrator_is_taken() {
        let token = jwt(serde_json::json!({"aud": ["control-plane", "orchestrator"]}));
        assert_eq!(check_login(&login(token, "session")), Ok(()));
        let token = jwt(serde_json::json!({"aud": "orchestrator"}));
        assert_eq!(check_login(&login(token, "session")), Ok(()));
        // Audiences that cannot be read are the Orchestrator's to judge.
        assert_eq!(check_login(&login("opaque".into(), "session")), Ok(()));
    }

    #[test]
    fn a_login_without_the_orchestrators_audience_says_what_to_fix() {
        let token = jwt(serde_json::json!({"aud": TODAYS_AUDIENCES}));
        let err = check_login(&login(token, "session")).unwrap_err();
        assert!(
            err.contains("does not carry the Orchestrator's audience (`orchestrator`)")
                && err.contains("ai-tracing, control-plane, context, ai-gateway, account")
                && err.contains("`visdom-cli`")
                && err.contains("visdom login --server-url https://cp.example.com"),
            "{err}"
        );
    }

    #[test]
    fn a_login_given_the_tracing_server_is_told_to_name_the_control_plane() {
        let token = jwt(serde_json::json!({"aud": TODAYS_AUDIENCES}));
        let mut given = login(token, "session");
        given.server_url = "https://tracing.example.com".into();
        let err = check_login(&given).unwrap_err();
        assert!(
            err.contains("visdom login --server-url <Control Plane address>"),
            "{err}"
        );
    }

    #[test]
    fn the_project_setting_is_read_from_the_repository_and_the_user_config() {
        let repo = tempfile::tempdir().unwrap();
        let config_root = tempfile::tempdir().unwrap();
        let mut env = Environment::current();
        env.cwd = repo.path().join("src");
        env.config_root = config_root.path().to_path_buf();
        std::fs::create_dir_all(&env.cwd).unwrap();
        assert_eq!(project_setting(&env, None), Ok(None));

        let user = crate::config::user_config_path_in(config_root.path());
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, "[orchestrator]\nproject = \"user-p\"\n").unwrap();
        assert_eq!(project_setting(&env, None), Ok(Some("user-p".into())));

        let committed = crate::config::repo_config_path_in(repo.path());
        std::fs::create_dir_all(committed.parent().unwrap()).unwrap();
        std::fs::write(&committed, "[orchestrator]\nproject = \"repo-p\"\n").unwrap();
        assert_eq!(project_setting(&env, None), Ok(Some("repo-p".into())));
        assert_eq!(
            project_setting(&env, Some("flag-p")),
            Ok(Some("flag-p".into()))
        );

        std::fs::write(&committed, "[orchestrator\n").unwrap();
        let err = project_setting(&env, None).unwrap_err();
        assert!(err.contains(&committed.display().to_string()), "{err}");
    }

    #[test]
    fn an_api_key_is_refused() {
        let err = check_login(&login("vt_key".into(), "api_key")).unwrap_err();
        assert!(
            err.contains("API key") && err.contains("visdom login"),
            "{err}"
        );
        assert!(!err.contains("audience"), "{err}");
    }
}
