//! Whether this machine is given over to Visdom as a whole (VIS-1621).
//!
//! The user-level defaults (`repo switch --user`, `project switch --user`)
//! bind nothing to a directory or a session: where they apply, every session
//! on the machine that nothing else binds is recorded. That is what a
//! container running one agent run needs — it binds its project before the
//! agent exists and before a repo is cloned — and it is wrong on a developer's
//! machine, where a session in an unrelated private directory was sent too.
//!
//! So the defaults apply only where the environment says the machine is one
//! of the former: `TRACEVAULT_MACHINE_WIDE_DEFAULTS=1`
//! (`VISDOM_MACHINE_WIDE_DEFAULTS=1`). Without it a stored default is kept on
//! disk and reported by `status`, and attributes nothing.

use crate::program::{CLI, ENV};

/// The variable that turns the user-level defaults on.
pub const VAR: &str = "TRACEVAULT_MACHINE_WIDE_DEFAULTS";

/// [`enabled`] on a given value: `1` or `true`, nothing else.
pub fn is_on(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// True when the user-level defaults apply on this machine.
pub fn enabled() -> bool {
    is_on(std::env::var(VAR).ok().as_deref())
}

/// What `status` says about a stored user-level default that is not applied.
/// `what` names it ("project payments", "repo 6dcd…"), `reset` is the command
/// that removes it.
pub fn unused_default_note(what: &str, reset: &str) -> String {
    format!(
        "note: a user-level default ({what}) is stored but not used: user-level defaults \
         apply only where {ENV}_MACHINE_WIDE_DEFAULTS=1 is set (a machine given over to \
         Visdom, such as an agent container). Sessions here are recorded only where a \
         repo, a workspace directory or the session itself is bound. Remove the stored \
         default with `{CLI} {reset}`."
    )
}

/// A note for each user-level default — project, repo — that is stored and
/// not applied here; empty where they apply or none is stored. Every `status`
/// command prints all of them: a stored repo default explains "recording
/// nothing" in `project status` as much as a stored project default does.
pub fn unused_default_notes() -> Vec<String> {
    if enabled() {
        return Vec::new();
    }
    let project = crate::user_project_default::stored().map(|stored| {
        let name = if stored.project_name.is_empty() {
            stored.project_id
        } else {
            stored.project_name
        };
        unused_default_note(&format!("project {name}"), "project reset --user")
    });
    let repo = crate::user_default::stored().map(|stored| {
        unused_default_note(&format!("repo {}", stored.repo_id), "repo reset --user")
    });
    project.into_iter().chain(repo).collect()
}

/// The error of a `switch` that has no session to bind and was not asked for
/// the user-level default. It used to write that default without saying so,
/// which is how a developer's machine came to send every session. `command`
/// is `project switch <name>` or `repo switch <path>`.
pub fn no_session_error(command: &str) -> String {
    format!(
        "no session to bind: `{CLI} {command}` binds the current agent session, and no          session id is available here (pass --session-id, or run it inside the session).          Nothing was changed. `--user` sets the user-level default instead, which applies          only where {ENV}_MACHINE_WIDE_DEFAULTS=1 is set."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_turns_the_defaults_on() {
        assert!(is_on(Some("1")));
        assert!(is_on(Some(" true ")));
        assert!(is_on(Some("TRUE")));
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("yes"),
            Some("on"),
        ] {
            assert!(!is_on(off), "{off:?}");
        }
    }
}
