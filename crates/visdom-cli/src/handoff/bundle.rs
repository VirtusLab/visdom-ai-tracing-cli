//! Packs the checkout, and the transcript when there is one, into
//! `handoff.tar.gz`, the archive the Orchestrator pod unpacks:
//!
//! ```text
//! manifest.json
//! git/repo.bundle          # git bundle of HEAD [and refs/heads/<branch>]
//! git/worktree.patch       # when the work tree differs from HEAD
//! git/untracked.tar        # untracked, non-ignored files; symlinks as links
//! claude/<id>.jsonl        # with a transcript only
//! claude/<id>/...          # its side folder, when it has one
//! ```
//!
//! Entry names and manifest fields are what the Orchestrator's restore reads;
//! they match what `visbox push` writes.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;

use super::checkout::Checkout;
use super::transcript::{complete_lines, Transcript};

pub const MAX_BUNDLE_BYTES: u64 = 25 * 1024 * 1024;

/// The Claude Code session that goes with the checkout: its transcript and the
/// directory it was run in.
#[derive(Debug, Clone, Copy)]
pub struct Session<'a> {
    pub transcript: &'a Transcript,
    pub cwd: &'a Path,
}

#[derive(Debug, PartialEq)]
pub enum BuildError {
    /// The archive is this many bytes, over `MAX_BUNDLE_BYTES`.
    OverLimit(u64),
    /// The repository's git bundle alone is this many bytes, over
    /// `MAX_BUNDLE_BYTES`.
    RepoOverLimit(u64),
    Failed(String),
}

impl From<String> for BuildError {
    fn from(e: String) -> BuildError {
        BuildError::Failed(e)
    }
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::OverLimit(size) => write!(
                f,
                "the bundle is {size} bytes compressed, over the {MAX_BUNDLE_BYTES} byte limit"
            ),
            BuildError::RepoOverLimit(size) => write!(
                f,
                "the repository's git bundle alone is {size} bytes, over the {MAX_BUNDLE_BYTES} byte limit"
            ),
            BuildError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for BuildError {}

/// `git bundle create` of HEAD (and the branch), returning the bundle's bytes.
/// A git bundle is already compressed, so one over `limit` is refused before
/// it is read.
fn repo_bundle(checkout: &Checkout, out_dir: &Path, limit: u64) -> Result<Vec<u8>, BuildError> {
    let file = out_dir.join("repo.bundle.tmp");
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(&checkout.root)
        .args(["bundle", "create"])
        .arg(&file)
        .arg("HEAD");
    if let Some(branch) = &checkout.branch {
        cmd.arg(format!("refs/heads/{branch}"));
    }
    let out = cmd.output().map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        let _ = fs::remove_file(&file);
        return Err(format!(
            "git bundle failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    let size = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
    let bytes = if size > limit {
        Err(BuildError::RepoOverLimit(size))
    } else {
        fs::read(&file).map_err(|e| format!("cannot read the git bundle: {e}").into())
    };
    let _ = fs::remove_file(&file);
    bytes
}

fn whole(bytes: &[u8]) -> &[u8] {
    bytes
}

/// Adds the file at `path` as `name` from a single read, cut by `trim`.
/// `Builder::append` writes the size from `stat` and then copies up to EOF, so
/// a file that grows in between (a transcript being written, a log) corrupts
/// the archive.
fn append_snapshot<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &Path,
    path: &Path,
    meta: &fs::Metadata,
    trim: fn(&[u8]) -> &[u8],
) -> io::Result<()> {
    let bytes = fs::read(path)?;
    let bytes = trim(&bytes);
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header.set_size(bytes.len() as u64);
    tar.append_data(&mut header, name, bytes)
}

fn untracked_tar(checkout: &Checkout) -> Result<Vec<u8>, String> {
    let mut tar = tar::Builder::new(Vec::new());
    tar.follow_symlinks(false);
    for (path, _) in &checkout.untracked {
        let full = checkout.root.join(path);
        let packed = match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_file() => append_snapshot(&mut tar, path, &full, &meta, whole),
            Ok(_) => tar.append_path_with_name(&full, path),
            Err(e) => Err(e),
        };
        packed.map_err(|e| format!("cannot pack {}: {e}", path.display()))?;
    }
    tar.into_inner()
        .map_err(|e| format!("cannot pack untracked files: {e}"))
}

/// Adds the transcript's side folder as `name`, its `.jsonl` files cut to
/// complete lines: subagents may still be writing them.
fn append_side_dir<W: Write>(tar: &mut tar::Builder<W>, name: &Path, dir: &Path) -> io::Result<()> {
    tar.append_dir(name, dir)?;
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let (path, name) = (entry.path(), name.join(entry.file_name()));
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            append_side_dir(tar, &name, &path)?;
        } else if meta.is_file() {
            let trim = if path.extension().is_some_and(|e| e == "jsonl") {
                complete_lines
            } else {
                whole
            };
            append_snapshot(tar, &name, &path, &meta, trim)?;
        } else {
            tar.append_path_with_name(&path, &name)?;
        }
    }
    Ok(())
}

fn add_file<W: Write>(tar: &mut tar::Builder<W>, name: &str, data: &[u8]) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    tar.append_data(&mut header, name, data)
        .map_err(|e| format!("cannot write {name}: {e}"))
}

/// Builds `out_dir/handoff.tar.gz` from the checkout and, for `visdom push`,
/// the session; `visdom remote start` sends the checkout alone. Refuses a
/// bundle over `MAX_BUNDLE_BYTES` compressed, leaving no archive behind.
pub fn build(
    checkout: &Checkout,
    session: Option<Session>,
    out_dir: &Path,
) -> Result<PathBuf, BuildError> {
    build_within(checkout, session, out_dir, MAX_BUNDLE_BYTES)
}

fn build_within(
    checkout: &Checkout,
    session: Option<Session>,
    out_dir: &Path,
    limit: u64,
) -> Result<PathBuf, BuildError> {
    let path = pack(checkout, session, out_dir, limit)?;
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size > limit {
        let _ = fs::remove_file(&path);
        return Err(BuildError::OverLimit(size));
    }
    Ok(path)
}

fn manifest(checkout: &Checkout, session: Option<Session>) -> serde_json::Value {
    let mut manifest = serde_json::json!({
        "version": 1,
        "created_at_unix": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "created_by": format!("visdom {}", env!("CARGO_PKG_VERSION")),
        "git": {
            "remote_url": checkout.remote_url,
            "branch": checkout.branch,
            "head_commit": checkout.head,
            "has_patch": checkout.patch.is_some(),
            "has_untracked": !checkout.untracked.is_empty(),
        },
    });
    if let Some(Session { transcript, cwd }) = session {
        manifest["claude"] = serde_json::json!({
            "session_id": transcript.id,
            "original_cwd": cwd.to_string_lossy(),
            "repo_root": checkout.root.to_string_lossy(),
        });
    }
    manifest
}

fn pack(
    checkout: &Checkout,
    session: Option<Session>,
    out_dir: &Path,
    limit: u64,
) -> Result<PathBuf, BuildError> {
    let manifest = manifest(checkout, session);
    let jsonl = match session {
        Some(Session { transcript, .. }) => Some(
            fs::read(&transcript.jsonl)
                .map_err(|e| format!("cannot read {}: {e}", transcript.jsonl.display()))?,
        ),
        None => None,
    };

    let path = out_dir.join("handoff.tar.gz");
    let file =
        fs::File::create(&path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    tar.follow_symlinks(false);
    let packed = (|| -> Result<(), BuildError> {
        let manifest = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        add_file(&mut tar, "manifest.json", &manifest)?;
        add_file(
            &mut tar,
            "git/repo.bundle",
            &repo_bundle(checkout, out_dir, limit)?,
        )?;
        if let Some(patch) = &checkout.patch {
            add_file(&mut tar, "git/worktree.patch", patch)?;
        }
        if !checkout.untracked.is_empty() {
            add_file(&mut tar, "git/untracked.tar", &untracked_tar(checkout)?)?;
        }
        if let (Some(Session { transcript, .. }), Some(jsonl)) = (session, &jsonl) {
            let name = format!("claude/{}.jsonl", transcript.id);
            add_file(&mut tar, &name, complete_lines(jsonl))?;
            if let Some(side) = &transcript.side_dir {
                let name = PathBuf::from(format!("claude/{}", transcript.id));
                append_side_dir(&mut tar, &name, side)
                    .map_err(|e| format!("cannot pack {}: {e}", side.display()))?;
            }
        }
        let gz = tar.into_inner().map_err(|e| e.to_string())?;
        Ok(gz
            .finish()
            .map_err(|e| e.to_string())?
            .sync_all()
            .map_err(|e| e.to_string())?)
    })();
    if let Err(e) = packed {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::super::checkout::{
        capture,
        tests::{repo, run},
    };
    use super::super::transcript::complete_lines;
    use super::*;
    use std::io::Read;
    use std::process::Command;

    type Entry = (String, tar::EntryType, u32, Vec<u8>);

    fn unpack(path: &Path) -> Vec<Entry> {
        let mut archive =
            tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(path).unwrap()));
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let name = e
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .trim_end_matches('/')
                    .to_string();
                let (kind, mode) = (e.header().entry_type(), e.header().mode().unwrap());
                let mut data = Vec::new();
                e.read_to_end(&mut data).unwrap();
                (name, kind, mode, data)
            })
            .collect()
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.0.as_str()).collect()
    }

    fn get(entries: &[Entry], name: &str) -> Vec<u8> {
        entries
            .iter()
            .find(|e| e.0 == name)
            .unwrap_or_else(|| panic!("{name} missing from {:?}", names(entries)))
            .3
            .clone()
    }

    fn manifest(entries: &[Entry]) -> serde_json::Value {
        serde_json::from_slice(&get(entries, "manifest.json")).unwrap()
    }

    fn transcript(dir: &Path, content: &[u8]) -> Transcript {
        let jsonl = dir.join("sess-1.jsonl");
        fs::write(&jsonl, content).unwrap();
        Transcript {
            id: "sess-1".into(),
            jsonl,
            side_dir: None,
            title: None,
            size: content.len() as u64,
        }
    }

    fn with<'a>(transcript: &'a Transcript, cwd: &'a Path) -> Option<Session<'a>> {
        Some(Session { transcript, cwd })
    }

    /// Verifies the bundle's `git/repo.bundle` in `repo` (git needs one to
    /// verify), clones it and returns the clone's path.
    fn clone_repo_bundle(entries: &[Entry], repo: &Path, out: &Path) -> PathBuf {
        let bundle = out.join("repo.bundle");
        fs::write(&bundle, get(entries, "git/repo.bundle")).unwrap();
        run(repo, &["bundle", "verify", bundle.to_str().unwrap()]);
        let clone = out.join("clone");
        run(
            out,
            &[
                "clone",
                "-q",
                bundle.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        clone
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn untracked_names_modes_and_symlinks_survive() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = repo();
        let p = dir.path();
        let weird = "n\nl.txt";
        fs::write(p.join("a b.txt"), "1").unwrap();
        fs::write(p.join("ü.txt"), "2").unwrap();
        fs::write(p.join(weird), "3").unwrap();
        fs::write(p.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("a.txt", p.join("link")).unwrap();
        let c = capture(p).unwrap();
        let names: Vec<String> = c
            .untracked
            .iter()
            .map(|(n, _)| n.to_string_lossy().into_owned())
            .collect();
        for want in ["a b.txt", "ü.txt", weird, "run.sh", "link"] {
            assert!(
                names.iter().any(|n| n == want),
                "{want:?} missing from {names:?}"
            );
        }
        let out = tempfile::tempdir().unwrap();
        let t = transcript(out.path(), b"{}\n");
        let built = build(&c, with(&t, p), out.path()).unwrap();
        let entries = unpack(&built);
        assert_eq!(manifest(&entries)["git"]["has_untracked"], true);
        let inner = get(&entries, "git/untracked.tar");
        let inner: Vec<_> = tar::Archive::new(inner.as_slice())
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().to_string_lossy().into_owned(),
                    e.header().entry_type(),
                    e.header().mode().unwrap(),
                )
            })
            .collect();
        assert!(
            inner.iter().any(|(n, k, m)| n == "run.sh"
                && *k == tar::EntryType::Regular
                && m & 0o777 == 0o755),
            "{inner:?}"
        );
        assert!(
            inner
                .iter()
                .any(|(n, k, _)| n == "link" && *k == tar::EntryType::Symlink),
            "{inner:?}"
        );
        assert!(inner.iter().any(|(n, _, _)| n == weird), "{inner:?}");
    }

    #[test]
    fn bundle_has_manifest_repo_patch_and_transcript() {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "feat/x"]);
        let clean = capture(p).unwrap();
        let out = tempfile::tempdir().unwrap();
        let src = b"{\"a\":1}\n{\"b\":2}\n{\"cut";
        let t = transcript(out.path(), src);
        let cwd = p.join("sub");
        let built = build(&clean, with(&t, &cwd), out.path()).unwrap();
        assert_eq!(
            names(&unpack(&built)),
            ["manifest.json", "git/repo.bundle", "claude/sess-1.jsonl"]
        );

        fs::write(p.join("a.txt"), "changed\n").unwrap();
        let c = capture(p).unwrap();
        let built = build(&c, with(&t, &cwd), out.path()).unwrap();
        let entries = unpack(&built);
        assert_eq!(
            names(&entries),
            [
                "manifest.json",
                "git/repo.bundle",
                "git/worktree.patch",
                "claude/sess-1.jsonl"
            ]
        );
        let m = manifest(&entries);
        // The fields visbox writes and the Orchestrator's restore reads.
        let keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["version", "created_at_unix", "created_by", "git", "claude"]
        );
        assert_eq!(m["version"], 1);
        assert!(m["created_at_unix"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(
            m["created_by"],
            format!("visdom {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(m["git"]["remote_url"], serde_json::Value::Null);
        assert_eq!(m["git"]["branch"], "feat/x");
        assert_eq!(m["git"]["head_commit"], c.head);
        assert_eq!(m["git"]["has_patch"], true);
        assert_eq!(m["git"]["has_untracked"], false);
        assert_eq!(m["claude"]["session_id"], "sess-1");
        assert_eq!(m["claude"]["original_cwd"], cwd.to_string_lossy().as_ref());
        assert_eq!(m["claude"]["repo_root"], c.root.to_string_lossy().as_ref());
        assert_eq!(get(&entries, "claude/sess-1.jsonl"), complete_lines(src));
        assert_eq!(
            get(&entries, "git/worktree.patch"),
            c.patch.clone().unwrap()
        );

        let clone = clone_repo_bundle(&entries, p, out.path());
        assert_eq!(git_out(&clone, &["rev-parse", "HEAD"]), c.head);
    }

    #[test]
    fn repo_bundle_carries_commits_ahead_and_the_branch_by_name() {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "feat/y"]);
        fs::write(p.join("c.txt"), "c\n").unwrap();
        run(p, &["add", "c.txt"]);
        run(p, &["commit", "-q", "-m", "ahead"]);
        let c = capture(p).unwrap();
        let out = tempfile::tempdir().unwrap();
        let built = build(&c, None, out.path()).unwrap();
        let clone = clone_repo_bundle(&unpack(&built), p, out.path());
        assert_eq!(git_out(&clone, &["rev-parse", "origin/feat/y"]), c.head);
        assert_eq!(git_out(&clone, &["rev-list", "--count", "HEAD"]), "2");
    }

    #[test]
    fn a_detached_head_is_bundled_without_a_branch() {
        let dir = repo();
        run(dir.path(), &["checkout", "-q", "--detach"]);
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let built = build(&c, None, out.path()).unwrap();
        let entries = unpack(&built);
        assert_eq!(manifest(&entries)["git"]["branch"], serde_json::Value::Null);
        let clone = clone_repo_bundle(&entries, dir.path(), out.path());
        assert_eq!(git_out(&clone, &["rev-parse", "HEAD"]), c.head);
    }

    #[test]
    fn a_bundle_without_a_transcript_has_no_claude_part() {
        let dir = repo();
        let p = dir.path();
        fs::write(p.join("a.txt"), "changed\n").unwrap();
        fs::write(p.join("new.txt"), "new").unwrap();
        let c = capture(p).unwrap();
        let out = tempfile::tempdir().unwrap();
        let built = build(&c, None, out.path()).unwrap();
        let entries = unpack(&built);
        assert_eq!(
            names(&entries),
            [
                "manifest.json",
                "git/repo.bundle",
                "git/worktree.patch",
                "git/untracked.tar"
            ]
        );
        let m = manifest(&entries);
        let keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["version", "created_at_unix", "created_by", "git"]);
        assert_eq!(m["git"]["head_commit"], c.head);
        assert_eq!(m["git"]["has_patch"], true);
        assert_eq!(m["git"]["has_untracked"], true);
    }

    #[test]
    fn side_folder_goes_under_the_session_id() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut t = transcript(out.path(), b"{}\n");
        let side = out.path().join("sess-1");
        fs::create_dir_all(side.join("subagents")).unwrap();
        fs::create_dir_all(side.join("tool-results")).unwrap();
        fs::write(side.join("subagents/x.jsonl"), "{}\n{\"still writ").unwrap();
        fs::write(side.join("tool-results/out.txt"), "no newline").unwrap();
        t.side_dir = Some(side);
        let built = build(&c, with(&t, dir.path()), out.path()).unwrap();
        let entries = unpack(&built);
        // A subagent still writing its transcript: only the complete lines go.
        assert_eq!(get(&entries, "claude/sess-1/subagents/x.jsonl"), b"{}\n");
        assert_eq!(
            get(&entries, "claude/sess-1/tool-results/out.txt"),
            b"no newline"
        );
        let dirs: Vec<&str> = entries
            .iter()
            .filter(|e| e.1 == tar::EntryType::Directory)
            .map(|e| e.0.as_str())
            .collect();
        assert_eq!(
            dirs,
            [
                "claude/sess-1",
                "claude/sess-1/subagents",
                "claude/sess-1/tool-results"
            ]
        );
    }

    #[test]
    fn untracked_files_are_packed_with_their_content() {
        let dir = repo();
        fs::write(dir.path().join("notes.txt"), "line one\nline two").unwrap();
        let c = capture(dir.path()).unwrap();
        let inner = untracked_tar(&c).unwrap();
        let mut archive = tar::Archive::new(inner.as_slice());
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.header().size().unwrap(), 17);
        let mut data = String::new();
        entry.read_to_string(&mut data).unwrap();
        assert_eq!(data, "line one\nline two");
    }

    #[test]
    fn a_repository_bundle_over_the_limit_is_refused_before_it_is_read() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        match repo_bundle(&c, out.path(), 10) {
            Err(BuildError::RepoOverLimit(size)) => assert!(size > 10),
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("repo.bundle.tmp").exists());
        assert!(repo_bundle(&c, out.path(), MAX_BUNDLE_BYTES).is_ok());
        match build_within(&c, None, out.path(), 10) {
            Err(BuildError::RepoOverLimit(size)) => assert!(size > 10),
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("handoff.tar.gz").exists());
    }

    #[test]
    fn a_bundle_over_the_limit_is_refused_and_removed() {
        let dir = repo();
        // Bytes gzip cannot shrink, well over the limit the repository fits in.
        let mut noise = Vec::with_capacity(64 * 1024);
        let mut x: u32 = 0x9e37_79b9;
        for _ in 0..64 * 1024 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            noise.push(x as u8);
        }
        fs::write(dir.path().join("noise.bin"), &noise).unwrap();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        match build_within(&c, None, out.path(), 16 * 1024) {
            Err(BuildError::OverLimit(size)) => assert!(size > 16 * 1024),
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("handoff.tar.gz").exists());
    }

    #[test]
    fn errors_say_what_is_over_the_limit() {
        assert_eq!(
            BuildError::OverLimit(30).to_string(),
            format!("the bundle is 30 bytes compressed, over the {MAX_BUNDLE_BYTES} byte limit")
        );
        assert_eq!(
            BuildError::RepoOverLimit(30).to_string(),
            format!(
                "the repository's git bundle alone is 30 bytes, over the {MAX_BUNDLE_BYTES} byte limit"
            )
        );
    }
}
