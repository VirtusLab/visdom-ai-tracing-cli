//! Where a remote session runs in the pod: the chat's `workdir`, and the
//! Orchestrator's rules for it.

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

/// The workspace part of the folder. Control Plane has one workspace and no
/// slug for it (its id is the nil UUID, `DEFAULT_WORKSPACE_ID`; no route
/// names it), so every session is under this name until it has one.
pub const WORKSPACE: &str = "default";

/// Where the session runs in the pod: the chat's `workdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workdir {
    /// `visdom push`: the repository's own path, already checked.
    Path(String),
    /// `visdom remote start`: the fixed folder, named once the project is
    /// chosen.
    Named(Names),
}

impl Workdir {
    /// The folder for the Orchestrator project whose slug is `project`,
    /// checked against the Orchestrator's rules.
    pub fn for_project(&self, project: &str) -> Result<String, String> {
        match self {
            Workdir::Path(path) => Ok(path.clone()),
            Workdir::Named(names) => names.workdir(project),
        }
    }
}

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
        validate_workdir(&path).map_err(|why| {
            format!(
                "the Orchestrator cannot run this session in {path}: {why}. `visdom remote start` \
                 names the folder /<user>/<workspace>/<project>/<repo>: your login's user name, \
                 the workspace, the Orchestrator project and the repository's folder name"
            )
        })?;
        Ok(path)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_named_folder_is_the_projects_and_a_path_is_itself() {
        assert_eq!(
            Workdir::Named(named("jan")).for_project("alpha").as_deref(),
            Ok("/jan/default/alpha/r")
        );
        assert_eq!(
            Workdir::Path("/r".into()).for_project("alpha").as_deref(),
            Ok("/r")
        );
    }
}
