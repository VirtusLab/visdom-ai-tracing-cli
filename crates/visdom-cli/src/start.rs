//! `visdom remote start`: a fresh Claude Code session in an Orchestrator pod,
//! in the repository and on the branch this folder is in.
//!
//! It takes the way `visdom push` takes ([`crate::push`]): the same
//! checkout (commits, uncommitted changes, untracked files), summary,
//! question, upload and chat, with two differences. The bundle carries no
//! transcript (its manifest has no `claude` part), so Claude Code starts a
//! new conversation; and the session runs in a fixed folder,
//! `/<user>/<workspace>/<project>/<repo>` ([`names`]), instead of at the
//! repository's local path, which a new conversation does not need.
//!
//! The steps run in `visdom push`'s order: what is wrong on this machine
//! (the terminal, the repository, its folder's name, the project setting)
//! is said before the Orchestrator is asked anything; the folder is checked
//! against the Orchestrator's rules once the project is chosen; and the
//! checkout is read only then, right before it is packed
//! ([`Prepared::read`]), so that what is sent is the work tree as it is
//! then.

use std::path::Path;

use crate::doctor::Environment;
use crate::handoff::checkout;
use crate::orchestrator;
use crate::push::{self, Prepared, PushOptions, Pushed, Terminal, Workdir};
use crate::remote::RemoteError;

/// The workspace part of the folder. Control Plane has one workspace and no
/// slug for it (its id is the nil UUID, `DEFAULT_WORKSPACE_ID`; no route
/// names it), so every session is under this name until it has one.
pub const WORKSPACE: &str = "default";

/// The parts of a session's folder known before the project is chosen,
/// each already [`path_safe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    pub user: String,
    pub repo: String,
}

impl Names {
    /// The session's folder, `/<user>/<workspace>/<project>/<repo>`, for the
    /// Orchestrator project whose slug is `project`, checked against the
    /// Orchestrator's rules; an error says why it is refused.
    pub fn workdir(&self, project: &str) -> Result<String, String> {
        let slug = path_safe(project)
            .ok_or_else(|| format!("the project's slug `{project}` cannot name a folder"))?;
        let path = format!("/{}/{WORKSPACE}/{slug}/{}", self.user, self.repo);
        orchestrator::validate_workdir(&path).map_err(|why| {
            format!(
                "the Orchestrator cannot run this session in {path}: {why}. `visdom remote start` \
                 names the folder /<user>/<workspace>/<project>/<repo>: your login's user name, \
                 the workspace, the Orchestrator project and the repository's folder name"
            )
        })?;
        Ok(path)
    }
}

/// Where the names of a session's folder come from. A best guess, kept in
/// this one place so that it is easy to change:
///
/// - `user`: the login's user name, from the token's claims (read, not
///   verified: they name a folder, they decide nothing):
///   `preferred_username`, its part before `@` when it is an email; else
///   the part of `email` before `@`; else `sub`.
/// - `workspace`: [`WORKSPACE`], added by [`Names::workdir`].
/// - `project`: the chosen Orchestrator project's slug (Orchestrator
///   projects mirror Control Plane's), added by [`Names::workdir`].
/// - `repo`: the name of the repository root's folder ([`repo_name`]),
///   known before the login is read.
///
/// Each is made [`path_safe`]; a source that leaves nothing is skipped.
pub fn names(token: &str, repo: String) -> Result<Names, String> {
    let claims = tracevault_cli::oidc::unverified_claims(token);
    let user = user_name(claims.as_ref()).ok_or(
        "cannot tell your user name from your Visdom login (its token has no usable \
         preferred_username, email or sub), and the session's folder is named after it",
    )?;
    Ok(Names { user, repo })
}

/// The `repo` part of a session's folder ([`names`]): the name of the
/// folder `repo_root` is, [`path_safe`].
pub fn repo_name(repo_root: &Path) -> Result<String, String> {
    let folder = repo_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path_safe(&folder).ok_or_else(|| {
        format!(
            "the repository's folder {} has no name to name the session's folder after",
            repo_root.display()
        )
    })
}

/// The user name in a login's claims, as [`names`] takes it.
fn user_name(claims: Option<&serde_json::Value>) -> Option<String> {
    let claim = |key: &str| claims?.get(key)?.as_str().map(str::to_string);
    let local_part = |s: String| s.split('@').next().unwrap_or_default().to_string();
    [
        claim("preferred_username").map(local_part),
        claim("email").map(local_part),
        claim("sub"),
    ]
    .into_iter()
    .flatten()
    .find_map(|name| path_safe(name.trim()))
}

/// `part` as one part of a folder: lowercase, each character outside
/// `[a-z0-9._-]` replaced by `-`. `None` when that leaves an empty, `.` or
/// `..` part.
pub fn path_safe(part: &str) -> Option<String> {
    let safe: String = part
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .collect();
    (!matches!(safe.as_str(), "" | "." | "..")).then_some(safe)
}

/// `visdom remote start`. `ask` asks whether to send, the summary already
/// shown on stderr. `options.session` is not used.
pub fn start(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    options: &PushOptions,
    terminal: Terminal,
    ask: impl FnOnce() -> bool,
) -> Result<Pushed, RemoteError> {
    let consent = push::check_terminal("remote start", options, terminal)?;
    // Only checked here: the work tree is read once the Orchestrator has
    // answered ([`push::send`]).
    let repo = checkout::open(&env.cwd)?;
    let repo_name = repo_name(&repo.root)?;
    let project =
        orchestrator::project_setting(&env.cwd, &env.config_root, options.project.as_deref())?;
    let orchestrator = orchestrator::connect(env, runtime)?;
    let names = names(orchestrator.token(), repo_name)?;
    let prepared = Prepared {
        cwd: env.cwd.clone(),
        config_root: env.config_root.clone(),
        repo,
        workdir: Workdir::Named(names),
        transcript: None,
        project,
    };
    push::deliver(runtime, &orchestrator, &prepared, options, consent, ask)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn user(claims: serde_json::Value) -> Option<String> {
        user_name(Some(&claims))
    }

    #[test]
    fn a_part_is_lowercase_and_only_safe_characters() {
        assert_eq!(path_safe("Jan.Kowalski").as_deref(), Some("jan.kowalski"));
        assert_eq!(path_safe("my repo!").as_deref(), Some("my-repo-"));
        assert_eq!(path_safe("a/b\\c").as_deref(), Some("a-b-c"));
        assert_eq!(path_safe("x_y-z.9").as_deref(), Some("x_y-z.9"));
        assert_eq!(path_safe("Łukasz").as_deref(), Some("-ukasz"));
        assert_eq!(path_safe("a\nb").as_deref(), Some("a-b"));
        for nothing in ["", ".", ".."] {
            assert_eq!(path_safe(nothing), None, "{nothing:?}");
        }
        // Only a whole `.` or `..` is refused.
        assert_eq!(path_safe("...").as_deref(), Some("..."));
    }

    #[test]
    fn the_user_is_the_preferred_username_then_the_email_then_sub() {
        assert_eq!(
            user(
                serde_json::json!({"preferred_username":"jkowalski","email":"jan@x.com","sub":"s"})
            )
            .as_deref(),
            Some("jkowalski")
        );
        // An email as the user name: the part before `@`.
        assert_eq!(
            user(serde_json::json!({"preferred_username":"Jan.Kowalski@VirtusLab.com"})).as_deref(),
            Some("jan.kowalski")
        );
        assert_eq!(
            user(serde_json::json!({"email":"Jan@example.com","sub":"s"})).as_deref(),
            Some("jan")
        );
        assert_eq!(
            user(serde_json::json!({"sub":"0f1e-AB"})).as_deref(),
            Some("0f1e-ab")
        );
        // A source that leaves nothing is skipped.
        assert_eq!(
            user(serde_json::json!({"preferred_username":"..","email":"@x.com","sub":"s1"}))
                .as_deref(),
            Some("s1")
        );
        assert_eq!(user(serde_json::json!({"preferred_username":7})), None);
        assert_eq!(user(serde_json::json!({})), None);
        assert_eq!(user_name(None), None);
    }

    #[test]
    fn the_names_come_from_the_login_and_the_repository_folder() {
        let token = jwt(serde_json::json!({"aud":"orchestrator","preferred_username":"jan@x.com"}));
        let repo = repo_name(Path::new("/Users/jan/src/My Repo")).unwrap();
        let names = names(&token, repo).unwrap();
        assert_eq!(
            names,
            Names {
                user: "jan".into(),
                repo: "my-repo".into(),
            }
        );
        assert_eq!(
            names.workdir("Alpha").as_deref(),
            Ok("/jan/default/alpha/my-repo")
        );
    }

    #[test]
    fn a_login_without_a_user_name_says_so() {
        let err = names("opaque-token", "r".into()).unwrap_err();
        assert!(err.contains("user name"), "{err}");
        let token = jwt(serde_json::json!({"aud":"orchestrator"}));
        assert!(names(&token, "r".into()).is_err());
    }

    #[test]
    fn a_repository_folder_without_a_name_says_so() {
        let err = repo_name(Path::new("/")).unwrap_err();
        assert!(err.contains("repository's folder"), "{err}");
    }

    fn named(user: &str) -> Names {
        Names {
            user: user.into(),
            repo: "r".into(),
        }
    }

    #[test]
    fn a_user_name_that_is_a_reserved_root_is_refused_saying_why() {
        for root in ["tmp", "usr", "workspace", "etc"] {
            let err = named(root).workdir("alpha").unwrap_err();
            assert!(
                err.contains(&format!("/{root}/default/alpha/r"))
                    && err.contains(&format!("under /{root}, which the Orchestrator reserves"))
                    && err.contains("/<user>/<workspace>/<project>/<repo>"),
                "{err}"
            );
        }
        // `/home` itself and `/home/node` are reserved, a user named `home`
        // is not.
        assert_eq!(
            named("home").workdir("alpha").as_deref(),
            Ok("/home/default/alpha/r")
        );
    }

    #[test]
    fn a_folder_over_the_orchestrators_length_is_refused() {
        let err = named(&"u".repeat(200)).workdir("alpha").unwrap_err();
        assert!(err.contains("longer than 200 bytes"), "{err}");
        let err = named("u").workdir("..").unwrap_err();
        assert!(err.contains("cannot name a folder"), "{err}");
    }
}
