//! User-level default project binding: a session-independent binding any Claude
//! Code session inherits when nothing more specific resolves. Set by
//! `tracevault project switch --user`; read by
//! `project status` as the lowest-precedence tier, and by the capture path:
//! `commands::stream::capture_project` reads it as its last tier, so this
//! store can decide the project an event is attributed to. Since repo-less
//! ingest landed it can do more than that — for a session with no repo
//! binding it is the sole reason the event ships at all (see
//! `commands::stream::attribution_for`). Lets a container bind its project
//! *before* Claude launches — no session id required, which is exactly why it
//! is the tier that carries pre-clone runs.
//!
//! For the same reason it applies only on a machine marked as given over to
//! Visdom ([`crate::machine_wide`], VIS-1621). On a developer's machine it
//! sent every session nothing else bound, including ones in private
//! directories that had nothing to do with Visdom.

use std::path::{Path, PathBuf};

use crate::session_state::ProjectBinding;

/// `dirs::config_dir()/visdom/user_project.toml` — beside `credentials.json`.
pub fn default_project_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| crate::layout::user_dir_in(&d).join("user_project.toml"))
}

/// The directory an earlier release kept the binding in.
fn legacy_dir() -> Option<PathBuf> {
    crate::layout::legacy_sibling(default_project_path()?.parent()?)
}

fn load_from(dir: &Path) -> Option<ProjectBinding> {
    let path = dir.join("user_project.toml");
    let s = std::fs::read_to_string(path).ok()?;
    toml::from_str(&s).ok()
}

fn save_in(dir: &Path, binding: &ProjectBinding) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(dir)?;
    // Atomic write: temp file in the same dir, then rename over the target so a
    // crash or concurrent reader never sees a partial file (mirrors session_state).
    let path = dir.join("user_project.toml");
    let tmp = dir.join(format!("user_project.toml.{}.tmp", std::process::id()));
    std::fs::write(&tmp, toml::to_string(binding)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn clear_at(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The user-level default binding as every attribution path uses it: the
/// stored one where user-level defaults apply ([`crate::machine_wide`]),
/// `None` anywhere else (VIS-1621).
pub fn load() -> Option<ProjectBinding> {
    crate::machine_wide::enabled().then(stored).flatten()
}

/// The user-level default binding on disk, applied or not; `None` if unset or
/// malformed. For the commands that manage it and for `status`, which says
/// when one is stored and unused. Attribution reads [`load`].
pub fn stored() -> Option<ProjectBinding> {
    let path = default_project_path()?;
    if !path.exists() {
        if let Some(legacy) = legacy_dir() {
            return load_from(&legacy);
        }
    }
    load_from(path.parent()?)
}

/// Persist the user-level default binding, creating the config dir if needed.
pub fn save(binding: &ProjectBinding) -> Result<(), Box<dyn std::error::Error>> {
    let path = default_project_path().ok_or("cannot determine user config dir")?;
    let dir = path.parent().ok_or("cannot determine parent directory")?;
    save_in(dir, binding)
}

/// Remove the user-level default binding (ok if already absent).
pub fn clear() -> Result<(), Box<dyn std::error::Error>> {
    let path = default_project_path().ok_or("cannot determine user config dir")?;
    clear_at(&path)?;
    // Otherwise the binding an earlier release left would come back.
    if let Some(legacy) = legacy_dir() {
        clear_at(&legacy.join("user_project.toml"))?;
    }
    Ok(())
}

/// Default force lifetime: roughly one working day. A persisted force is
/// strictly worse than a stale project binding, because it also disables the
/// check that would have caught the binding going stale.
pub const DEFAULT_FORCE_LIFETIME_HOURS: i64 = 12;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_project_default_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let pb = ProjectBinding {
            project_id: "id".into(),
            project_name: "p".into(),
            updated_at: "t".into(),
            forced_until: None,
        };
        save_in(tmp.path(), &pb).unwrap();
        assert_eq!(load_from(tmp.path()), Some(pb));
    }

    #[test]
    fn user_project_default_absent_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_from(tmp.path()), None);
    }

    #[test]
    fn save_then_load_roundtrips_via_real_paths() {
        // Exercises the REAL `save()`/`load()` entry points (not `save_in`/
        // `load_from` directly) so a regression like `load()` looking for
        // `.../user_project.toml/user_project.toml` (passing the file path
        // instead of its parent dir into `load_from`) would be caught.

        // `commands::project`'s `switch_without_session_needs_the_user_flag_which_skips_the_$
        // codebase_check` test also redirects XDG_CONFIG_HOME (to keep its
        // credential resolution off the developer's real config); both hold
        // this process-wide lock for their duration so they can't interleave.
        let _env_lock = crate::test_helpers::lock_env_mutation_sync();
        let tmp = tempfile::tempdir().unwrap();

        // SAFETY: test-scoped env mutation, restored in a guard so a panic
        // in `save`/`load` still cleans up the process env.
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());

        let pb = ProjectBinding {
            project_id: "id".into(),
            project_name: "p".into(),
            updated_at: "t".into(),
            forced_until: None,
        };
        save(&pb).unwrap();
        assert_eq!(stored(), Some(pb));
    }

    /// `forced_until` round-trips through the real `save`/`load` on-disk
    /// format. The LIVENESS check itself (is a given `forced_until` still in
    /// the future?) lives entirely in
    /// `commands::stream::attribution_mode` now — this store only persists
    /// the binding, it doesn't interpret it (see that function's doc comment
    /// for why: a force is scoped to the binding that carries it, and this
    /// module has no notion of "the binding that won").
    #[test]
    fn forced_until_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let until = (chrono::Utc::now() + chrono::Duration::hours(4)).to_rfc3339();
        let binding = ProjectBinding {
            project_id: "3f2504e0-4f89-11d3-9a0c-0305e82c3301".into(),
            project_name: "p".into(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            forced_until: Some(until),
        };
        save_in(dir.path(), &binding).unwrap();
        assert_eq!(load_from(dir.path()), Some(binding));
    }

    #[test]
    fn clearing_removes_the_legacy_default_too() {
        let _env_lock = crate::test_helpers::lock_env_mutation_sync();
        let tmp = tempfile::tempdir().unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        let pb = |name: &str| ProjectBinding {
            project_id: "id".into(),
            project_name: name.into(),
            updated_at: "t".into(),
            forced_until: None,
        };
        let legacy = tmp.path().join("tracevault");
        save_in(&legacy, &pb("old")).unwrap();
        assert_eq!(stored(), Some(pb("old")));
        save(&pb("new")).unwrap();
        assert_eq!(stored(), Some(pb("new")));

        clear().unwrap();

        assert!(!legacy.join("user_project.toml").exists());
        assert!(!tmp.path().join("visdom/user_project.toml").exists());
        assert_eq!(stored(), None);
    }
}
