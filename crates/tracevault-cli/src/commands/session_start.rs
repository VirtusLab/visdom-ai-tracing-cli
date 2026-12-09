//! `tracevault session-start` — the Claude Code `SessionStart` hook.
//!
//! Installed (sub-plan C) as the `SessionStart` hook for `init --global`. Runs
//! on every session start/resume and does these things, all best-effort:
//!
//! 1. Exports `TRACEVAULT_SESSION_ID` into Claude Code's session env file (when
//!    present) so agent-invoked `tracevault repo …` commands can find the
//!    session without an explicit `--session-id` flag.
//! 2. Resolves the effective repo binding (workspace-mode precedence chain;
//!    with none, binds the session from its checkout's origin remote — see
//!    `auto_bind`) and, if one exists, injects that repo's policies as
//!    `SessionStart` `additionalContext` — the reliable way to hand an agent
//!    up-to-date policy text at the start of a session.
//! 3. Once per CLI upgrade, refreshes the installed hooks and turns telemetry
//!    on (`upgrade`, VIS-1109).
//! 4. After its response is printed, sends the `cost-state` reports earlier
//!    sessions of the repo left unsent (`catch_up`, VIS-1108).
//!
//! This hook must NEVER hard-fail: a failing `SessionStart` hook blocks
//! Claude Code from starting the session. Every fallible step below is
//! handled internally, and the function always prints a valid `HookOutput`
//! JSON payload before returning `Ok(())`.

use crate::program::TOP;
use std::path::Path;

use crate::commands::session_hooks::{read_hook_event_or_allow, resolve_and_inject_with};

/// Append `export TRACEVAULT_SESSION_ID='<session_id>'` to the Claude Code
/// session env file, unless that exact line is already present. Pure I/O
/// helper factored out so it can be unit-tested without touching the real
/// `CLAUDE_ENV_FILE` env var. Creates the file if it doesn't exist.
///
/// `SessionStart` fires on startup *and* on resume/clear/compact — all with
/// the same session id — so an unconditional append would grow the env file
/// with duplicate export lines every time. Reading the file first and
/// skipping an already-present line makes the write idempotent.
///
/// `session_id` is untrusted input from the hook event JSON, and this file is
/// later `source`d by the shell — a naive unquoted interpolation would be a
/// shell-injection sink. Defend in depth: reject anything outside the
/// existing session-id allowlist (`[A-Za-z0-9_-]`, non-empty) by silently
/// skipping the write (best-effort: a malformed id is simply never
/// exported), and single-quote the value we do write. After the allowlist
/// check there are no quote or metacharacters left, so single-quoting closes
/// the sink.
pub fn write_session_env(env_file: &Path, session_id: &str) -> std::io::Result<()> {
    write_session_env_as(env_file, session_id, crate::program::is_visdom())
}

/// [`write_session_env`] for the binary chosen by `visdom`.
fn write_session_env_as(env_file: &Path, session_id: &str, visdom: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    if !crate::session_state::is_safe_session_id(session_id) {
        return Ok(());
    }
    // `TRACEVAULT_SESSION_ID` is what every command reads. Run as `visdom`,
    // the variable is exported under that name as well: it is the one the
    // messages name, and `visdom` takes it for the other.
    let mut names = vec!["TRACEVAULT_SESSION_ID"];
    if visdom {
        names.push("VISDOM_SESSION_ID");
    }
    let existing = std::fs::read_to_string(env_file).unwrap_or_default();
    let missing: Vec<String> = names
        .iter()
        .map(|name| format!("export {name}='{session_id}'"))
        .filter(|line| !existing.lines().any(|l| l == line))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(env_file)?;
    for line in missing {
        writeln!(file, "{line}")?;
    }
    Ok(())
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    run_with(None).await
}

/// [`run`], also handing the agent `extra_context` (ready text) with the
/// policies: what `visdom` tells a session it did not start about its tools.
pub async fn run_with(extra_context: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    // 1. Read the hook event from stdin. A parse error must never fail the
    // hook — print the minimal allow response and return Ok.
    let Some(hook_event) = read_hook_event_or_allow() else {
        return Ok(());
    };

    // 2. Export the session id, best-effort. Older Claude Code versions don't
    // set CLAUDE_ENV_FILE — silently skip in that case.
    if let Ok(env_file) = std::env::var("CLAUDE_ENV_FILE") {
        let _ = write_session_env(Path::new(&env_file), &hook_event.session_id);
    }

    // 2b. Anchor the session dir to where the session started (VIS-1257),
    // before anything below can bind the session and save its state.
    if let Some(dir) = crate::session_state::sessions_dir() {
        let _ = record_storage_root(&dir, Path::new(&hook_event.cwd), &hook_event.session_id);
    }

    // 3. Once per CLI upgrade: refresh this repo's hooks and turn telemetry
    // on (VIS-1109). Its notice is shown with whatever step 4 prints.
    let notice = run_upgrade_step(Path::new(&hook_event.cwd));

    // 4. Resolve the effective repo binding and, if warranted, inject its
    // policies. Shared with `user-prompt` (sub-plan C's UserPromptSubmit hook).
    let injected = resolve_and_inject_with(&hook_event, notice, extra_context).await;

    // 5. Send the cost reports earlier sessions of this repo left unsent
    // (VIS-1108). After the response is printed, so it never delays it, and
    // within what is left of the hook's timeout.
    run_catch_up(Path::new(&hook_event.cwd), &hook_event.session_id, started).await;
    injected
}

/// Record the `.visdom/` root `cwd` resolves to as the session's storage
/// root (see [`crate::session_state::SessionState::storage_root`]) — unless
/// nothing resolves there: a [`Fallback`](crate::paths::ProjectRootSource::Fallback)
/// root would put a stray `.visdom/` in, say, the home directory and keep
/// the session out of the repo it then works in, so that session keeps
/// resolving per event. Best-effort; returns whether it wrote.
fn record_storage_root(
    sessions_dir: &Path,
    cwd: &Path,
    session_id: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let resolved = crate::paths::resolve_project_root(cwd);
    if resolved.source == crate::paths::ProjectRootSource::Fallback {
        return Ok(false);
    }
    crate::session_state::record_storage_root(sessions_dir, session_id, &resolved.root)
}

/// [`catch_up::sweep`](crate::commands::catch_up::sweep) for the repo of a
/// session in `cwd`, in a hook that started at `started`. It must never fail
/// the hook, so a panic in it is caught too (a spawned task's panic is
/// returned, not propagated).
async fn run_catch_up(cwd: &Path, session_id: &str, started: std::time::Instant) {
    use crate::commands::catch_up;
    let project_root = crate::paths::resolve_project_root(cwd).root;
    let deadline = catch_up::deadline(started, std::time::Instant::now());
    let worktree = crate::paths::worktree_toplevel(cwd);
    let sweep = catch_up::sweep(project_root, worktree, session_id.to_string(), deadline);
    if tokio::spawn(sweep).await.is_err() {
        eprintln!("{TOP}: the catch-up sweep failed unexpectedly");
    }
}

/// [`upgrade::run`](crate::commands::upgrade::run) for a session in `cwd`.
/// It must never fail the hook, so a panic in it is caught too.
fn run_upgrade_step(cwd: &Path) -> Option<String> {
    use crate::commands::{claude_telemetry, upgrade};
    std::panic::catch_unwind(|| {
        // An installation without AI Tracing has nothing of tracing's to
        // upgrade, and a hook does not say so at every session start. It is
        // left for the session after a login that has a tracing server.
        if crate::credentials::login_without_tracing().is_some() {
            return None;
        }
        let paths = upgrade::Paths::current(cwd)?;
        let env = claude_telemetry::Environment::current(&paths.claude_dir);
        let credentials_root = paths
            .project_root
            .clone()
            .unwrap_or_else(|| cwd.to_path_buf());
        upgrade::run(&paths, crate::install_state::CURRENT_VERSION, &env, || {
            claude_telemetry::telemetry_server_url(&credentials_root, None)
        })
    })
    .unwrap_or_else(|_| {
        eprintln!("{TOP}: the upgrade step failed unexpectedly");
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_storage_root_skips_a_fallback_root() {
        let state = tempfile::tempdir().unwrap();
        let nowhere = tempfile::tempdir().unwrap();
        assert!(!record_storage_root(state.path(), nowhere.path(), "sess-1").unwrap());
        assert_eq!(
            crate::session_state::load_from(state.path(), "sess-1").storage_root,
            None
        );
    }

    #[test]
    fn record_storage_root_records_an_ancestor_tracevault_dir() {
        let state = tempfile::tempdir().unwrap();
        let umbrella = tempfile::tempdir().unwrap();
        std::fs::create_dir(umbrella.path().join(".visdom")).unwrap();
        let sub = umbrella.path().join("notes");
        std::fs::create_dir(&sub).unwrap();
        assert!(record_storage_root(state.path(), &sub, "sess-1").unwrap());
        assert_eq!(
            crate::session_state::load_from(state.path(), "sess-1").storage_root,
            Some(umbrella.path().to_string_lossy().into_owned())
        );
    }

    #[test]
    fn write_session_env_appends_export_line() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.sh");

        write_session_env(&env_file, "sess-123").unwrap();

        let content = std::fs::read_to_string(&env_file).unwrap();
        assert_eq!(content, "export TRACEVAULT_SESSION_ID='sess-123'\n");
    }

    #[test]
    fn write_session_env_appends_on_repeated_calls_with_different_ids() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.sh");

        write_session_env(&env_file, "sess-a").unwrap();
        write_session_env(&env_file, "sess-b").unwrap();

        let content = std::fs::read_to_string(&env_file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(
            lines,
            vec![
                "export TRACEVAULT_SESSION_ID='sess-a'",
                "export TRACEVAULT_SESSION_ID='sess-b'",
            ]
        );
    }

    #[test]
    fn write_session_env_is_idempotent_for_repeated_calls_with_same_id() {
        // SessionStart fires on startup, resume, clear, AND compact — all
        // with the SAME session id — so repeated calls for the same id must
        // not grow the file with duplicate export lines.
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.sh");

        write_session_env(&env_file, "sess-a").unwrap();
        write_session_env(&env_file, "sess-a").unwrap();
        write_session_env(&env_file, "sess-a").unwrap();

        let content = std::fs::read_to_string(&env_file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines, vec!["export TRACEVAULT_SESSION_ID='sess-a'"]);
    }

    #[test]
    fn write_session_env_creates_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("nested").join("env.sh");
        // Parent dir does not exist — OpenOptions::create only creates the
        // file itself, not parent dirs, so this must error rather than panic.
        assert!(write_session_env(&env_file, "sess-x").is_err());
    }

    #[test]
    fn write_session_env_quotes_valid_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.sh");
        let uuid = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

        write_session_env(&env_file, uuid).unwrap();

        let content = std::fs::read_to_string(&env_file).unwrap();
        assert_eq!(content, format!("export TRACEVAULT_SESSION_ID='{uuid}'\n"));
    }

    #[test]
    fn write_session_env_skips_unsafe_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env.sh");

        // Shell-metacharacter / path-traversal ids must never be written.
        write_session_env(&env_file, "x; rm -rf /").unwrap();
        write_session_env(&env_file, "../evil").unwrap();

        // Nothing was written — the file wasn't even created for the first
        // call, and the second call didn't add anything either.
        match std::fs::read_to_string(&env_file) {
            Ok(content) => assert!(content.is_empty()),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        }
    }

    #[test]
    fn run_as_visdom_the_session_id_is_exported_under_both_names_once() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("env");
        // A line an earlier `tracevault` hook of this session already wrote.
        write_session_env_as(&env_file, "sess-1", false).unwrap();
        write_session_env_as(&env_file, "sess-1", true).unwrap();
        write_session_env_as(&env_file, "sess-1", true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&env_file).unwrap(),
            "export TRACEVAULT_SESSION_ID='sess-1'\nexport VISDOM_SESSION_ID='sess-1'\n"
        );
        // A new id is appended under both names, after the old ones: the
        // shell sources the file in order, so the last wins for each.
        write_session_env_as(&env_file, "sess-2", true).unwrap();
        assert!(std::fs::read_to_string(&env_file).unwrap().ends_with(
            "export TRACEVAULT_SESSION_ID='sess-2'\nexport VISDOM_SESSION_ID='sess-2'\n"
        ));
    }
}
