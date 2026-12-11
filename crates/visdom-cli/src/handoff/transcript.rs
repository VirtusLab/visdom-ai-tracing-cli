//! Finds the Claude Code session transcript to hand off.
//!
//! Claude Code keeps a session at
//! `<claude dir>/projects/<encoded cwd>/<session id>.jsonl`, with an optional
//! side folder `<session id>/` next to it (subagent transcripts, tool
//! results).

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Where Claude Code keeps its sessions: `config_dir` (the value of
/// `CLAUDE_CONFIG_DIR`) when set and not empty, else `~/.claude`.
pub fn claude_dir(config_dir: Option<OsString>, home: &Path) -> PathBuf {
    config_dir
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

/// Claude Code's folder name for a working directory: every character outside
/// `[A-Za-z0-9]` becomes `-`.
pub fn encode_project_dir(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub id: String,
    pub jsonl: PathBuf,
    pub side_dir: Option<PathBuf>,
    /// The session's AI-generated title (the last one recorded), when it has
    /// one.
    pub title: Option<String>,
    pub size: u64,
}

/// Finds the transcript for `cwd`: the one whose id starts with `wanted`, or
/// the most recently written one.
pub fn find(claude_dir: &Path, cwd: &Path, wanted: Option<&str>) -> Result<Transcript, String> {
    let folder = claude_dir.join("projects").join(encode_project_dir(cwd));
    let entries = fs::read_dir(&folder).map_err(|e| {
        format!(
            "no Claude Code sessions found in {} ({e}); run this from the session's directory",
            folder.display()
        )
    })?;
    let mut found: Vec<(String, SystemTime, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let (Some(id), Ok(meta)) = (path.file_stem().and_then(|s| s.to_str()), entry.metadata())
        else {
            continue;
        };
        if is_session_id(id) && meta.is_file() {
            found.push((
                id.to_string(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                meta.len(),
            ));
        }
    }
    if found.is_empty() {
        return Err(format!(
            "no Claude Code session transcript in {}",
            folder.display()
        ));
    }
    let (id, _, _) = match wanted {
        None => found
            .into_iter()
            .max_by_key(|(_, modified, _)| *modified)
            .expect("not empty"),
        Some(wanted) => {
            let mut matches: Vec<_> = found
                .into_iter()
                .filter(|(id, _, _)| id.starts_with(wanted))
                .collect();
            match matches.len() {
                0 => {
                    return Err(format!(
                        "no session matches {wanted:?} in {}",
                        folder.display()
                    ))
                }
                1 => matches.remove(0),
                _ => {
                    matches.sort();
                    // Names of files in the folder: shown escaped.
                    let ids: Vec<String> = matches
                        .iter()
                        .map(|(id, _, _)| crate::remote::shown(id))
                        .collect();
                    return Err(format!(
                        "{wanted:?} matches more than one session: {}",
                        ids.join(", ")
                    ));
                }
            }
        }
    };
    read(&folder, id)
}

/// The transcript `id` in `folder` as it is now: its size, title and side
/// folder, from one read of it. One that cannot be read is an error here,
/// before anything is asked of the Orchestrator.
fn read(folder: &Path, id: String) -> Result<Transcript, String> {
    let jsonl = folder.join(format!("{id}.jsonl"));
    let bytes = fs::read(&jsonl).map_err(|e| {
        format!(
            "cannot read {}: {}",
            crate::remote::shown(&jsonl.to_string_lossy()),
            crate::remote::shown(&e.to_string())
        )
    })?;
    let size = bytes.len() as u64;
    let side = folder.join(&id);
    let title = last_title(&bytes);
    Ok(Transcript {
        side_dir: side.is_dir().then_some(side),
        id,
        jsonl,
        title,
        size,
    })
}

impl Transcript {
    /// The same session's transcript read again: what [`find`] read of it
    /// may be out of date by the time it is packed.
    pub fn read_again(&self) -> Result<Transcript, String> {
        read(
            self.jsonl.parent().unwrap_or(Path::new("")),
            self.id.clone(),
        )
    }
}

/// Whether a transcript's file stem is a session id Claude Code writes (a
/// UUID): ASCII letters, digits, `-` and `_` only. Anything else (`.` from
/// `..jsonl`, `..` from `...jsonl`, a dotfile, a separator) is not a
/// session: its side folder could be the sessions folder itself, or one
/// above it.
fn is_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The last `ai-title` line's title. Only lines that mention `"ai-title"` are
/// parsed, from the end.
fn last_title(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .filter(|line| line.contains("\"ai-title\""))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v["type"] == "ai-title")
        .find_map(|v| v["aiTitle"].as_str().map(str::to_string))
}

/// The part of a transcript up to and including its last newline: a session
/// still being written may end mid-line.
pub fn complete_lines(bytes: &[u8]) -> &[u8] {
    match bytes.iter().rposition(|b| *b == b'\n') {
        Some(i) => &bytes[..=i],
        None => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn session(claude: &Path, cwd: &Path, id: &str, body: &str, age_secs: u64) -> PathBuf {
        let dir = claude.join("projects").join(encode_project_dir(cwd));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, body).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
        path
    }

    #[test]
    fn claude_dir_is_the_config_dir_else_dot_claude_at_home() {
        let home = Path::new("/Users/me");
        assert_eq!(claude_dir(None, home), Path::new("/Users/me/.claude"));
        assert_eq!(
            claude_dir(Some("".into()), home),
            Path::new("/Users/me/.claude")
        );
        assert_eq!(
            claude_dir(Some("/Users/me/.claude-work".into()), home),
            Path::new("/Users/me/.claude-work")
        );
    }

    #[test]
    fn encodes_like_claude_code() {
        assert_eq!(
            encode_project_dir(Path::new("/private/tmp/claude-503/x")),
            "-private-tmp-claude-503-x"
        );
    }

    #[test]
    fn picks_most_recent_transcript() {
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        session(d.path(), cwd, "old", "{}\n", 100);
        session(d.path(), cwd, "new", "{}\n", 10);
        assert_eq!(find(d.path(), cwd, None).unwrap().id, "new");
    }

    #[test]
    fn picks_by_unique_prefix() {
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        session(d.path(), cwd, "9b341804-aaaa", "{}\n", 10);
        session(d.path(), cwd, "9c000000-bbbb", "{}\n", 20);
        session(d.path(), cwd, "9c111111-cccc", "{}\n", 30);
        assert_eq!(
            find(d.path(), cwd, Some("9b34")).unwrap().id,
            "9b341804-aaaa"
        );
        let ambiguous = find(d.path(), cwd, Some("9c")).unwrap_err();
        assert!(
            ambiguous.contains("9c000000-bbbb") && ambiguous.contains("9c111111-cccc"),
            "{ambiguous}"
        );
        assert!(find(d.path(), cwd, Some("zzz"))
            .unwrap_err()
            .contains("zzz"));
    }

    #[test]
    fn finds_transcript_for_subdirectory_cwd() {
        let d = tempfile::tempdir().unwrap();
        session(d.path(), Path::new("/w/repo"), "top", "{}\n", 10);
        session(d.path(), Path::new("/w/repo/sub"), "inner", "{}\n", 50);
        assert_eq!(
            find(d.path(), Path::new("/w/repo/sub"), None).unwrap().id,
            "inner"
        );
    }

    #[test]
    fn no_transcript_names_the_folder() {
        let d = tempfile::tempdir().unwrap();
        let err = find(d.path(), Path::new("/w/repo"), None).unwrap_err();
        let folder = d.path().join("projects").join("-w-repo");
        assert!(err.contains(&folder.display().to_string()), "{err}");
    }

    #[test]
    fn reads_title_and_side_dir() {
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        let body = "{\"type\":\"ai-title\",\"aiTitle\":\"A\"}\n{\"type\":\"user\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"B\"}\n";
        let jsonl = session(d.path(), cwd, "abc", body, 10);
        let found = find(d.path(), cwd, None).unwrap();
        assert_eq!(found.title.as_deref(), Some("B"));
        assert_eq!(found.side_dir, None);
        assert_eq!(found.size, body.len() as u64);
        fs::create_dir(jsonl.with_extension("")).unwrap();
        assert_eq!(
            find(d.path(), cwd, None).unwrap().side_dir,
            Some(jsonl.with_extension(""))
        );
    }

    #[test]
    fn read_again_gives_the_same_session_as_it_is_now() {
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        let jsonl = session(d.path(), cwd, "abc", "{}\n", 10);
        let found = find(d.path(), cwd, None).unwrap();
        // A newer session meanwhile, and this one written to.
        session(d.path(), cwd, "abd", "{}\n", 0);
        let body = "{}\n{\"type\":\"ai-title\",\"aiTitle\":\"Later\"}\n";
        fs::write(&jsonl, body).unwrap();
        fs::create_dir(jsonl.with_extension("")).unwrap();
        let again = found.read_again().unwrap();
        assert_eq!(again.id, "abc");
        assert_eq!(again.jsonl, jsonl);
        assert_eq!(again.title.as_deref(), Some("Later"));
        assert_eq!(again.size, body.len() as u64);
        assert_eq!(again.side_dir, Some(jsonl.with_extension("")));
        fs::remove_file(&jsonl).unwrap();
        assert!(found.read_again().unwrap_err().contains("cannot read"));
    }

    #[test]
    fn a_file_name_that_is_not_a_session_id_is_not_a_transcript() {
        // Each newer than the real one. `..jsonl` has the stem `.` and
        // `...jsonl` the stem `..`: either would make the whole sessions
        // folder, or its parent, the side folder.
        for name in [".", "..", ".hidden", "a b", "a.b"] {
            let d = tempfile::tempdir().unwrap();
            let cwd = Path::new("/w/repo");
            let real = session(d.path(), cwd, "9b341804-aaaa", "{}\n", 100);
            fs::create_dir(real.with_extension("")).unwrap();
            session(d.path(), cwd, name, "{}\n", 10);
            let found = find(d.path(), cwd, None).unwrap();
            assert_eq!(found.id, "9b341804-aaaa", "{name:?}");
            assert_eq!(found.jsonl, real, "{name:?}");
            assert_eq!(found.side_dir, Some(real.with_extension("")), "{name:?}");
            if let Ok(picked) = find(d.path(), cwd, Some(name)) {
                assert_eq!(picked.id, "9b341804-aaaa", "{name:?}");
            }
        }
    }

    #[test]
    fn trailing_partial_line_is_dropped() {
        assert_eq!(complete_lines(b"a\nb\nc"), b"a\nb\n");
        assert_eq!(complete_lines(b"a\n"), b"a\n");
        assert_eq!(complete_lines(b"abc"), b"");
    }
}
