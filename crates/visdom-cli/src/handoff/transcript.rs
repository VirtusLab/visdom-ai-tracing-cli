//! Finds the Claude Code session transcript to hand off.
//!
//! Claude Code keeps a session at
//! `<claude dir>/projects/<encoded cwd>/<session id>.jsonl`, with an optional
//! side folder `<session id>/` next to it (subagent transcripts, tool
//! results).

use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::checkout::shown_path;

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
/// the most recently written one. The folder's name does not tell every
/// directory apart (`/w/a-b` and `/w/a/b` share one), so a session recorded
/// in another directory is left out.
pub fn find(claude_dir: &Path, cwd: &Path, wanted: Option<&str>) -> Result<Transcript, String> {
    let encoded = encode_project_dir(cwd);
    let folder = claude_dir.join("projects").join(&encoded);
    let entries = fs::read_dir(&folder).map_err(|e| {
        format!(
            "no Claude Code sessions found in {} ({e}); run this from the session's directory",
            folder.display()
        )
    })?;
    let mut found: Vec<(String, SystemTime)> = Vec::new();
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
            ));
        }
    }
    if found.is_empty() {
        return Err(format!(
            "no Claude Code session transcript in {}",
            folder.display()
        ));
    }
    if let Some(wanted) = wanted {
        found.retain(|(id, _)| id.starts_with(wanted));
        if found.is_empty() {
            return Err(format!(
                "no session matches {wanted:?} in {}",
                folder.display()
            ));
        }
    }
    found.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    let mut elsewhere = None;
    let mut ours = found.into_iter().map(|(id, _)| id).filter(|id| {
        match recorded_cwd(&folder.join(format!("{id}.jsonl")), &encoded) {
            Some(dir) if !same_dir(&dir, cwd) => {
                elsewhere.get_or_insert(dir);
                false
            }
            _ => true,
        }
    });
    let id = match wanted {
        None => ours.next(),
        Some(wanted) => {
            let mut matches: Vec<String> = ours.by_ref().collect();
            if matches.len() > 1 {
                matches.sort();
                return Err(format!(
                    "{wanted:?} matches more than one session: {}",
                    matches.join(", ")
                ));
            }
            matches.pop()
        }
    };
    drop(ours);
    match id {
        Some(id) => read(&folder, id),
        None => Err(format!(
            "the Claude Code session found in {} was run in {}, not in {}",
            folder.display(),
            shown_path(&elsewhere.unwrap_or_default()),
            shown_path(cwd)
        )),
    }
}

/// The directory the session in `jsonl` was started in: the first `cwd` its
/// records name that has this folder's name (`encoded`), as a session may
/// move to other directories later; when none has it, the first one named:
/// the file was moved or copied here from another project's folder. `None`
/// when no record names any.
fn recorded_cwd(jsonl: &Path, encoded: &str) -> Option<PathBuf> {
    let mut first = None;
    let ours = BufReader::new(open_regular(jsonl).ok()?)
        .split(b'\n')
        .map_while(Result::ok)
        .filter(|line| String::from_utf8_lossy(line).contains("\"cwd\""))
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(&line).ok())
        .filter_map(|record| record["cwd"].as_str().map(PathBuf::from))
        .find(|dir| {
            first.get_or_insert_with(|| dir.clone());
            encode_project_dir(dir) == encoded
        });
    ours.or(first)
}

/// Whether two paths are one directory, a symbolic link to it included.
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The transcript `id` in `folder` as it is now. Refuses one that is, or
/// whose side folder is, a symbolic link: it would lead to files that are
/// not this session's. Refuses one with no complete record too: there is no
/// conversation to resume.
fn read(folder: &Path, id: String) -> Result<Transcript, String> {
    let jsonl = folder.join(format!("{id}.jsonl"));
    let cannot_read = |e: io::Error| {
        format!(
            "cannot read {}: {}",
            shown_path(&jsonl),
            crate::remote::shown(&e.to_string())
        )
    };
    if is_symlink(&jsonl) {
        return Err(linked(&jsonl));
    }
    let side = folder.join(&id);
    if is_symlink(&side) {
        return Err(linked(&side));
    }
    let Records {
        title,
        size,
        complete,
    } = records(open_regular(&jsonl).map_err(cannot_read)?).map_err(cannot_read)?;
    if !complete {
        return Err(format!(
            "the Claude Code session {id} has nothing recorded yet ({})",
            jsonl.display()
        ));
    }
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

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
}

/// Opens the regular file at `path` for reading. What a symbolic link there
/// leads to is never opened, not even when it took the file's place a moment
/// ago; nor is anything waited for that is no file (a pipe).
pub(super) fn open_regular(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(not(unix))]
    if is_symlink(path) {
        return Err(io::Error::other(linked(path)));
    }
    let file = options.open(path).map_err(|e| {
        if is_symlink(path) {
            io::Error::other(linked(path))
        } else {
            e
        }
    })?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::other("it is not a regular file"))
    }
}

/// Why a symbolic link in place of a session's files is refused.
pub(super) fn linked(path: &Path) -> String {
    format!(
        "{} is a symbolic link, which visdom does not follow out of the session's folder",
        shown_path(path)
    )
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

/// What one pass over a transcript's records tells.
#[derive(Debug, Default)]
pub(super) struct Records {
    /// The last `ai-title` record's title.
    pub title: Option<String>,
    pub size: u64,
    /// Whether any record is there whole, its newline included.
    complete: bool,
}

/// Reads a transcript a line at a time: a long session's is not held in
/// memory whole. Only lines that mention `"ai-title"` are parsed.
pub(super) fn records(transcript: impl io::Read) -> io::Result<Records> {
    let mut reader = BufReader::new(transcript);
    let (mut found, mut line) = (Records::default(), Vec::new());
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(found);
        }
        found.size += n as u64;
        found.complete |= line.ends_with(b"\n") && !line.trim_ascii().is_empty();
        if !String::from_utf8_lossy(&line).contains("\"ai-title\"") {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        if record["type"] == "ai-title" {
            if let Some(title) = record["aiTitle"].as_str() {
                found.title = Some(title.to_string());
            }
        }
    }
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

    /// A record as Claude Code writes it, run in `cwd`.
    fn record(cwd: &str) -> String {
        format!("{}\n", serde_json::json!({"type": "user", "cwd": cwd}))
    }

    #[test]
    fn a_session_of_another_directory_with_the_same_folder_name_is_not_taken() {
        let d = tempfile::tempdir().unwrap();
        let (ours, theirs) = (Path::new("/w/foo-bar"), Path::new("/w/foo/bar"));
        assert_eq!(encode_project_dir(ours), encode_project_dir(theirs));
        session(d.path(), theirs, "9b-theirs", &record("/w/foo/bar"), 10);
        // Alone, by default or by its id: refused, naming where it was run.
        for wanted in [None, Some("9b")] {
            let err = find(d.path(), ours, wanted).unwrap_err();
            assert!(err.contains("was run in /w/foo/bar"), "{err}");
        }
        // The older one of this directory is the one, though it moved later.
        let body = format!("{{}}\n{}{}", record("/w/foo-bar"), record("/w/foo/bar"));
        session(d.path(), ours, "9b-ours", &body, 100);
        for wanted in [None, Some("9b")] {
            assert_eq!(find(d.path(), ours, wanted).unwrap().id, "9b-ours");
        }
        assert_eq!(find(d.path(), theirs, None).unwrap().id, "9b-theirs");
    }

    #[test]
    fn a_session_that_records_only_other_directories_is_not_taken() {
        // Copied here from a project whose folder has another name.
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        let body = format!("{{}}\n{}{}", record("/w/other"), record("/w/third"));
        session(d.path(), cwd, "9b-copied", &body, 10);
        for wanted in [None, Some("9b")] {
            let err = find(d.path(), cwd, wanted).unwrap_err();
            assert!(err.contains("was run in /w/other"), "{err}");
        }
        // One that names no directory may be this one's.
        session(d.path(), cwd, "9c-silent", "{}\n", 100);
        assert_eq!(find(d.path(), cwd, None).unwrap().id, "9c-silent");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_place_of_the_side_folder_or_the_transcript_is_refused() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let cwd = Path::new("/w/repo");
        let private = tempfile::tempdir().unwrap();
        fs::write(private.path().join("secret"), "{}\n").unwrap();
        let jsonl = session(d.path(), cwd, "abc", "{}\n", 10);
        symlink(private.path(), jsonl.with_extension("")).unwrap();
        let err = find(d.path(), cwd, None).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        fs::remove_file(jsonl.with_extension("")).unwrap();
        fs::remove_file(&jsonl).unwrap();
        symlink(private.path().join("secret"), &jsonl).unwrap();
        let err = read(jsonl.parent().unwrap(), "abc".into()).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
    }

    #[test]
    fn a_transcript_without_a_complete_record_is_refused() {
        for body in ["", "\n", "{\"type\":\"user\""] {
            let d = tempfile::tempdir().unwrap();
            let cwd = Path::new("/w/repo");
            session(d.path(), cwd, "abc", body, 10);
            let err = find(d.path(), cwd, None).unwrap_err();
            assert!(err.contains("nothing recorded yet"), "{body:?}: {err}");
        }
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
