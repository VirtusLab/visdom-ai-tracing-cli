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

use std::cell::Cell;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;

use super::checkout::{fingerprint, git_run, git_stream, is_captured, shown_path, Checkout};
use super::transcript::{linked, open_regular, records, Transcript};
use crate::remote::shown;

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
    /// The repository's git bundle alone is over `MAX_BUNDLE_BYTES`; by how
    /// much is not known, as git is stopped there.
    RepoOverLimit,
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
            BuildError::RepoOverLimit => write!(
                f,
                "the repository's git bundle alone is over the {MAX_BUNDLE_BYTES} byte limit"
            ),
            BuildError::Failed(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for BuildError {}

/// The archive's file name.
const ARCHIVE: &str = "handoff.tar.gz";

/// Why a bundle is refused when the repository's HEAD or branch no longer
/// points at the commit that was read, or the work tree is not the one that
/// was read.
const MOVED: &str = "the checkout changed while it was being packed; run the command again";

/// A file in the build's staging folder, removed when this is dropped.
#[derive(Debug)]
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `git bundle create` of HEAD (and the branch), in a scratch file. A git
/// bundle is already compressed, so git is stopped, and the bundle refused,
/// once it is over `limit`. The refs are bundled as they are now, so a bundle
/// whose heads are not the captured commit (a commit or a switch since) is
/// refused: the manifest and the patch describe that commit.
fn repo_bundle(checkout: &Checkout, staging: &Path, limit: u64) -> Result<Scratch, BuildError> {
    let file = Scratch(staging.join("repo.bundle.tmp"));
    let mut args: Vec<OsString> = vec![
        "bundle".into(),
        "create".into(),
        // On standard output.
        "-".into(),
        "HEAD".into(),
    ];
    if let Some(branch) = &checkout.branch {
        args.push(format!("refs/heads/{branch}").into());
    }
    let written = Rc::new(Cell::new(0));
    let mut out = Capped {
        file: create(&file.0)?,
        written: Rc::clone(&written),
        limit,
    };
    git_stream(&checkout.root, &args, &mut out).map_err(|e| match written.get() {
        size if size > limit => BuildError::RepoOverLimit,
        _ => BuildError::Failed(e),
    })?;
    drop(out);
    let heads = git_run(
        &checkout.root,
        &[
            OsString::from("bundle"),
            "list-heads".into(),
            file.0.clone().into(),
        ],
    )?;
    // `<commit> <ref>` per line.
    let heads = String::from_utf8_lossy(&heads);
    let tips: Vec<&str> = heads
        .lines()
        .filter_map(|line| Some(line.split_once(' ')?.0))
        .collect();
    if tips.is_empty() || tips.iter().any(|commit| *commit != checkout.head) {
        return Err(BuildError::Failed(MOVED.to_string()));
    }
    Ok(file)
}

/// An error for a message: what the OS or the tar crate says may name a
/// file as it is, so its control characters are escaped (see [`shown`]).
fn shown_error(e: impl std::fmt::Display) -> String {
    shown(&e.to_string())
}

/// Creates a file the build writes.
fn create(path: &Path) -> Result<fs::File, String> {
    fs::File::create(path)
        .map_err(|e| format!("cannot create {}: {}", shown_path(path), shown_error(e)))
}

/// The size of a file the build wrote: one it cannot find is an error, not
/// an empty file that passes the size limit.
fn file_size(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| format!("cannot read {}: {}", shown_path(path), shown_error(e)))
}

/// Reads exactly the first `left` bytes of a file: a file cut shorter after
/// its size went into the tar header is an error, not an archive whose sizes
/// lie.
struct Exactly {
    file: fs::File,
    left: u64,
}

impl Read for Exactly {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if max == 0 {
            return Ok(0);
        }
        let n = self.file.read(&mut buf[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the file got shorter while it was being packed",
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// The length of the part of `file` (`len` bytes) up to and including its
/// last newline, read back from its end: a transcript still being written
/// may end mid-line.
fn complete_len(file: &mut fs::File, len: u64) -> io::Result<u64> {
    let mut buf = vec![0; 64 * 1024];
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        if let Some(i) = chunk.iter().rposition(|b| *b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// The header of a file packed as it is on disk: its mode and time.
fn file_header(meta: &fs::Metadata) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header
}

/// The header of a file the bundle itself is made of.
fn plain_header(_: &fs::Metadata) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_mtime(0);
    header
}

/// Adds the regular file at `path` (never what a symbolic link that took its
/// place leads to) as `name`, streamed from disk at the size
/// it had when opened, never read into memory whole; with `lines`, only up to
/// its last newline. What is written to it later is left out:
/// `Builder::append` writes the size from `stat` and then copies up to EOF,
/// so a file that grows in between (a transcript being written, a log) would
/// corrupt the archive.
fn append_streamed<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &Path,
    path: &Path,
    lines: bool,
    header: fn(&fs::Metadata) -> tar::Header,
) -> io::Result<()> {
    let mut file = open_regular(path)?;
    let meta = file.metadata()?;
    let mut left = meta.len();
    if lines {
        left = complete_len(&mut file, left)?;
        file.seek(SeekFrom::Start(0))?;
    }
    let mut header = header(&meta);
    header.set_size(left);
    tar.append_data(&mut header, name, Exactly { file, left })
}

/// Counts what is written to it, and drops it.
struct Counted(Rc<Cell<u64>>);

impl Write for Counted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.set(self.0.get() + buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A part of the archive on its way to its scratch file, compressed on the
/// side as the archive will compress it: the write that takes the compressed
/// size past `limit` fails before it reaches the file.
struct Budgeted {
    file: io::BufWriter<fs::File>,
    compressed: GzEncoder<Counted>,
    limit: u64,
}

impl Budgeted {
    /// Onto a new `file`, when the archive is `spent` bytes compressed so
    /// far; and the count of what it would be with this part.
    fn create(file: &Path, spent: u64, limit: u64) -> Result<(Budgeted, Rc<Cell<u64>>), String> {
        let size = Rc::new(Cell::new(spent));
        let out = Budgeted {
            file: io::BufWriter::new(create(file)?),
            compressed: GzEncoder::new(Counted(Rc::clone(&size)), Compression::default()),
            limit,
        };
        Ok((out, size))
    }

    /// Writes what is still buffered to the file.
    fn finish(self) -> io::Result<()> {
        self.file.into_inner().map(drop).map_err(|e| e.into_error())
    }
}

impl Write for Budgeted {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.compressed.write_all(buf)?;
        if self.compressed.get_ref().0.get() > self.limit {
            return Err(io::Error::other("the bundle is over its size limit"));
        }
        self.file.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Writes the untracked files' tar to `file`, one file at a time from disk.
/// The archive is `spent` bytes compressed so far; once the tar, compressed
/// as the archive will compress it, takes that past `limit`, it is stopped
/// there, rather than a large untracked dump being copied whole to the
/// scratch folder before the archive's own cap is reached.
fn untracked_tar(
    checkout: &Checkout,
    file: &Path,
    spent: u64,
    limit: u64,
) -> Result<(), BuildError> {
    let (out, size) = Budgeted::create(file, spent, limit)?;
    let mut tar = tar::Builder::new(out);
    tar.follow_symlinks(false);
    let failed = |e: String| match size.get() {
        size if size > limit => BuildError::OverLimit(size),
        _ => BuildError::Failed(e),
    };
    for (path, _) in &checkout.untracked {
        let full = checkout.root.join(path);
        let packed = match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_file() => {
                append_streamed(&mut tar, path, &full, false, file_header)
            }
            Ok(_) => tar.append_path_with_name(&full, path),
            Err(e) => Err(e),
        };
        packed.map_err(|e| {
            failed(format!(
                "cannot pack {}: {}",
                shown_path(path),
                shown_error(e)
            ))
        })?;
    }
    tar.into_inner()
        .and_then(Budgeted::finish)
        .map_err(|e| failed(format!("cannot pack untracked files: {}", shown_error(e))))
}

/// The changes not committed, in a scratch file as git writes them: `None`
/// when there are none. Stopped, like the untracked files' tar, once they
/// alone take the archive past `limit`.
fn worktree_patch(
    checkout: &Checkout,
    staging: &Path,
    limit: u64,
) -> Result<Option<Scratch>, BuildError> {
    let file = Scratch(staging.join("worktree.patch.tmp"));
    let (mut out, size) = Budgeted::create(&file.0, 0, limit)?;
    checkout
        .write_patch(&mut out)
        .and_then(|()| out.finish().map_err(shown_error))
        .map_err(|e| match size.get() {
            size if size > limit => BuildError::OverLimit(size),
            _ => BuildError::Failed(e),
        })?;
    Ok((file_size(&file.0)? > 0).then_some(file))
}

/// Adds the transcript's side folder as `name`, its `.jsonl` files cut to
/// complete lines: subagents may still be writing them.
/// A folder that is a symbolic link is refused: it leads out of the session's.
fn append_side_dir<W: Write>(tar: &mut tar::Builder<W>, name: &Path, dir: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dir)?.is_symlink() {
        return Err(io::Error::other(linked(dir)));
    }
    tar.append_dir(name, dir)?;
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let (path, name) = (entry.path(), name.join(entry.file_name()));
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            append_side_dir(tar, &name, &path)?;
        } else if meta.is_file() {
            let lines = path.extension().is_some_and(|e| e == "jsonl");
            append_streamed(tar, &name, &path, lines, file_header)?;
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
        .map_err(|e| format!("cannot write {}: {}", shown(name), shown_error(e)))
}

/// [`add_file`] for a scratch file, streamed from disk.
fn add_scratch<W: Write>(
    tar: &mut tar::Builder<W>,
    name: &str,
    file: &Scratch,
) -> Result<(), String> {
    append_streamed(tar, Path::new(name), &file.0, false, plain_header)
        .map_err(|e| format!("cannot write {}: {}", shown(name), shown_error(e)))
}

/// A file (the archive, the repository's bundle), counting what is written to
/// it and failing the write that would take it past `limit` bytes, so one over
/// the limit is stopped there rather than written whole first.
struct Capped {
    file: fs::File,
    written: Rc<Cell<u64>>,
    limit: u64,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let total = self.written.get() + buf.len() as u64;
        if total > self.limit {
            self.written.set(total);
            return Err(io::Error::other("the bundle is over its size limit"));
        }
        let n = self.file.write(buf)?;
        self.written.set(self.written.get() + n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Builds `out_dir/handoff.tar.gz` from the checkout and, for `visdom push`,
/// the session; `visdom remote start` sends the checkout alone. Refuses a
/// bundle over `MAX_BUNDLE_BYTES` compressed. The archive is its owner's
/// alone to read, and is there only once it is whole and checked. Refuses an
/// `out_dir` whose files are part of the checkout.
pub fn build(
    checkout: &Checkout,
    session: Option<Session>,
    out_dir: &Path,
) -> Result<PathBuf, BuildError> {
    build_within(checkout, session, out_dir, MAX_BUNDLE_BYTES)
}

/// A new folder in `out_dir` that only its owner can look into, for the
/// archive and the files it is made of while they are written: git makes its
/// bundle readable to everybody. Gone when dropped.
fn staging(out_dir: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".visdom-handoff-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(out_dir)
}

fn build_within(
    checkout: &Checkout,
    session: Option<Session>,
    out_dir: &Path,
    limit: u64,
) -> Result<PathBuf, BuildError> {
    // Git writes the repository's bundle from the repository's root: a
    // relative folder would be taken from there, and the rest from here.
    let out_dir = std::path::absolute(out_dir)
        .map_err(|e| format!("cannot use {}: {}", shown_path(out_dir), shown_error(e)))?;
    // The archive would be a new file of the checkout, which would then
    // never be the one that was read.
    // The files it is made of are made there too, under names of their own.
    if [ARCHIVE, "handoff"]
        .iter()
        .any(|name| is_captured(&checkout.root, &out_dir, name))
    {
        return Err(BuildError::Failed(format!(
            "the bundle cannot be made in {}, which is part of the checkout it is made from: \
             set TMPDIR to a folder outside it",
            shown_path(&out_dir)
        )));
    }
    let staging = staging(&out_dir).map_err(|e| {
        format!(
            "cannot make a folder in {}: {}",
            shown_path(&out_dir),
            shown_error(e)
        )
    })?;
    let packed = pack(checkout, session, staging.path(), limit);
    // A bundle over the limit is told as that, whatever changed meanwhile:
    // running the command again would not help.
    if let Err(e @ (BuildError::OverLimit(_) | BuildError::RepoOverLimit)) = packed {
        return Err(e);
    }
    // Taken again once everything is read: a work tree edited meanwhile
    // (a file the patch was made from, or one packed as untracked) would
    // send a mix of two states. It is checked when packing failed otherwise
    // too: an untracked file removed meanwhile cannot be packed, and is told
    // as the change it is. A fingerprint that cannot be taken does not hide
    // why packing failed.
    let unchanged = fingerprint(&checkout.root).map(|now| now == checkout.fingerprint);
    if unchanged != Ok(true) {
        return Err(match (unchanged, packed) {
            (Ok(_), _) => BuildError::Failed(MOVED.to_string()),
            (Err(_), Err(e)) => e,
            (Err(e), Ok(_)) => e.into(),
        });
    }
    let packed = packed?;
    let size = file_size(&packed)?;
    if size > limit {
        return Err(BuildError::OverLimit(size));
    }
    let path = out_dir.join(ARCHIVE);
    fs::rename(&packed, &path)
        .map_err(|e| format!("cannot create {}: {}", shown_path(&path), shown_error(e)))?;
    Ok(path)
}

/// The transcript as an archive holds it. The session may be written to
/// until it is packed, so what is on disk before or after may differ.
#[derive(Debug, Default, PartialEq)]
pub struct Packed {
    pub title: Option<String>,
    pub size: u64,
    /// The files of its side folder, and their size.
    pub side_files: u64,
    pub side_bytes: u64,
}

/// What `archive`, a bundle [`build`] made, holds of its transcript.
pub fn packed_transcript(archive: &[u8]) -> io::Result<Packed> {
    let mut packed = Packed::default();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries()? {
        let entry = entry?;
        let path = entry.path()?.into_owned();
        // `claude/<id>.jsonl`, or something under `claude/<id>/`.
        if !path.starts_with("claude") || entry.header().entry_type().is_dir() {
            continue;
        }
        if path.components().count() == 2 {
            let records = records(entry)?;
            (packed.title, packed.size) = (records.title, records.size);
        } else {
            packed.side_files += 1;
            packed.side_bytes += entry.size();
        }
    }
    Ok(packed)
}

fn manifest(checkout: &Checkout, has_patch: bool, session: Option<Session>) -> serde_json::Value {
    let mut manifest = serde_json::json!({
        "version": 1,
        "created_at_unix": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "created_by": format!("visdom {}", env!("CARGO_PKG_VERSION")),
        "git": {
            "remote_url": checkout.remote_url,
            "branch": checkout.branch,
            "head_commit": checkout.head,
            "has_patch": has_patch,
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

/// Creates the archive, for its owner alone to read and write.
fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Writes the archive, and the files it is made of, in `staging`.
fn pack(
    checkout: &Checkout,
    session: Option<Session>,
    staging: &Path,
    limit: u64,
) -> Result<PathBuf, BuildError> {
    let path = staging.join(ARCHIVE);
    let file = create_private(&path)
        .map_err(|e| format!("cannot create {}: {}", shown_path(&path), shown_error(e)))?;
    let written = Rc::new(Cell::new(0));
    let file = Capped {
        file,
        written: Rc::clone(&written),
        limit,
    };
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    tar.follow_symlinks(false);
    // A write the cap refused fails the step that made it; it is told as the
    // archive being over the limit. Checked before the builder is dropped,
    // which writes the archive's end.
    let over_limit = |e: BuildError| match e {
        BuildError::Failed(_) if written.get() > limit => BuildError::OverLimit(written.get()),
        e => e,
    };
    let entries = (|| -> Result<(), BuildError> {
        let bundle = repo_bundle(checkout, staging, limit)?;
        let patch = worktree_patch(checkout, staging, limit)?;
        let manifest = manifest(checkout, patch.is_some(), session);
        let manifest = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        add_file(&mut tar, "manifest.json", &manifest)?;
        add_scratch(&mut tar, "git/repo.bundle", &bundle)?;
        drop(bundle);
        if let Some(patch) = patch {
            add_scratch(&mut tar, "git/worktree.patch", &patch)?;
        }
        if !checkout.untracked.is_empty() {
            let inner = Scratch(staging.join("untracked.tar.tmp"));
            untracked_tar(checkout, &inner.0, written.get(), limit)?;
            add_scratch(&mut tar, "git/untracked.tar", &inner)?;
        }
        if let Some(Session { transcript, .. }) = session {
            let name = PathBuf::from(format!("claude/{}.jsonl", transcript.id));
            append_streamed(&mut tar, &name, &transcript.jsonl, true, plain_header).map_err(
                |e| {
                    format!(
                        "cannot read {}: {}",
                        shown_path(&transcript.jsonl),
                        shown_error(e)
                    )
                },
            )?;
            if let Some(side) = &transcript.side_dir {
                let name = PathBuf::from(format!("claude/{}", transcript.id));
                append_side_dir(&mut tar, &name, side)
                    .map_err(|e| format!("cannot pack {}: {}", shown_path(side), shown_error(e)))?;
            }
        }
        Ok(())
    })()
    .map_err(over_limit);
    let packed = entries.and_then(|()| {
        let failed = |e: io::Error| over_limit(shown_error(e).into());
        // Not synced to the disk: it is read back and removed.
        tar.into_inner()
            .and_then(GzEncoder::finish)
            .map_err(failed)?;
        Ok(())
    });
    packed.map(|()| path)
}

#[cfg(test)]
mod tests {
    use super::super::checkout::{
        capture,
        tests::{patch, repo, run},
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

    #[cfg(unix)]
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
        assert_eq!(get(&entries, "git/worktree.patch"), patch(&c));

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
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("untracked.tar");
        untracked_tar(&c, &file, 0, MAX_BUNDLE_BYTES).unwrap();
        let inner = fs::read(&file).unwrap();
        let mut archive = tar::Archive::new(inner.as_slice());
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.header().size().unwrap(), 17);
        let mut data = String::new();
        entry.read_to_string(&mut data).unwrap();
        assert_eq!(data, "line one\nline two");
    }

    #[test]
    fn a_repository_bundle_over_the_limit_is_refused() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        match repo_bundle(&c, out.path(), 10) {
            Err(BuildError::RepoOverLimit) => {}
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("repo.bundle.tmp").exists());
        assert!(repo_bundle(&c, out.path(), MAX_BUNDLE_BYTES).is_ok());
        match build_within(&c, None, out.path(), 10) {
            Err(BuildError::RepoOverLimit) => {}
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
    fn a_commit_made_after_the_capture_is_refused() {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "feat/x"]);
        let c = capture(p).unwrap();
        fs::write(p.join("c.txt"), "c\n").unwrap();
        run(p, &["add", "c.txt"]);
        run(p, &["commit", "-q", "-m", "later"]);
        let out = tempfile::tempdir().unwrap();
        assert_eq!(
            build(&c, None, out.path()).unwrap_err(),
            BuildError::Failed(MOVED.to_string())
        );
        assert!(!out.path().join("handoff.tar.gz").exists());
    }

    #[test]
    fn a_branch_switched_after_the_capture_is_refused() {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "other"]);
        fs::write(p.join("c.txt"), "c\n").unwrap();
        run(p, &["add", "c.txt"]);
        run(p, &["commit", "-q", "-m", "other"]);
        run(p, &["checkout", "-q", "main"]);
        let c = capture(p).unwrap();
        run(p, &["checkout", "-q", "other"]);
        let out = tempfile::tempdir().unwrap();
        assert_eq!(
            build(&c, None, out.path()).unwrap_err(),
            BuildError::Failed(MOVED.to_string())
        );
    }

    fn refused_as_moved(c: &Checkout) {
        let out = tempfile::tempdir().unwrap();
        assert_eq!(
            build(c, None, out.path()).unwrap_err(),
            BuildError::Failed(MOVED.to_string())
        );
        assert!(!out.path().join("handoff.tar.gz").exists());
    }

    #[test]
    fn a_tracked_file_edited_after_the_capture_is_refused() {
        // A file clean when read: it shows up as changed.
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("a.txt"), "edited\n").unwrap();
        refused_as_moved(&c);
        // A file already changed when read, changed again: git lists it the
        // same way, the file itself is what differs.
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("a.txt"), "changed again\n").unwrap();
        refused_as_moved(&c);
    }

    #[test]
    fn an_untracked_file_edited_added_or_removed_after_the_capture_is_refused() {
        let dir = repo();
        fs::write(dir.path().join("notes.txt"), "one").unwrap();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("notes.txt"), "one and two").unwrap();
        refused_as_moved(&c);

        let dir = repo();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("new.txt"), "new").unwrap();
        refused_as_moved(&c);

        // Listed when read, gone when packed: the same refusal, not an error
        // about the file.
        let dir = repo();
        fs::write(dir.path().join("notes.txt"), "one").unwrap();
        let c = capture(dir.path()).unwrap();
        fs::remove_file(dir.path().join("notes.txt")).unwrap();
        refused_as_moved(&c);
    }

    #[test]
    fn a_bundle_over_the_limit_is_told_as_that_though_the_checkout_changed() {
        // Running it again would not help: the size is what to tell.
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("a.txt"), "edited\n").unwrap();
        let out = tempfile::tempdir().unwrap();
        match build_within(&c, None, out.path(), 10) {
            Err(BuildError::RepoOverLimit) => {}
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("handoff.tar.gz").exists());

        let dir = repo();
        fs::write(dir.path().join("big.bin"), noise(1024 * 1024)).unwrap();
        let c = capture(dir.path()).unwrap();
        fs::write(dir.path().join("a.txt"), "edited\n").unwrap();
        match build_within(&c, None, out.path(), 16 * 1024) {
            Err(BuildError::OverLimit(size)) => assert!(size > 16 * 1024),
            other => panic!("{other:?}"),
        }
        assert!(!out.path().join("handoff.tar.gz").exists());
    }

    #[test]
    fn an_unchanged_checkout_builds_as_it_was_read() {
        let dir = repo();
        let p = dir.path();
        fs::write(p.join("a.txt"), "changed\n").unwrap();
        fs::write(p.join("notes.txt"), "one").unwrap();
        let c = capture(p).unwrap();
        let out = tempfile::tempdir().unwrap();
        let entries = unpack(&build(&c, None, out.path()).unwrap());
        assert_eq!(
            names(&entries),
            [
                "manifest.json",
                "git/repo.bundle",
                "git/worktree.patch",
                "git/untracked.tar"
            ]
        );
        assert_eq!(get(&entries, "git/worktree.patch"), patch(&c));
        // Built again from the same capture: still the same checkout.
        assert!(build(&c, None, out.path()).is_ok());
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut noise = Vec::with_capacity(len);
        let mut x: u32 = 0x9e37_79b9;
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            noise.push(x as u8);
        }
        noise
    }

    #[test]
    fn an_untracked_file_over_the_limit_stops_the_build_when_the_limit_is_passed() {
        let dir = repo();
        fs::write(dir.path().join("big.bin"), noise(1024 * 1024)).unwrap();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        match build_within(&c, None, out.path(), 16 * 1024) {
            // Stopped soon after the limit, not once the whole file was packed.
            Err(BuildError::OverLimit(size)) => {
                assert!(size > 16 * 1024 && size < 256 * 1024, "{size}")
            }
            other => panic!("{other:?}"),
        }
        let left: Vec<_> = fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_patch_or_history_over_the_limit_is_not_written_whole_to_the_scratch_folder() {
        let dir = repo();
        let big = dir.path().join("big.bin");
        fs::write(&big, noise(4 * 1024 * 1024)).unwrap();
        run(dir.path(), &["add", "big.bin"]);
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let left = |out: &Path| fs::read_dir(out).unwrap().count();
        match worktree_patch(&c, out.path(), 16 * 1024) {
            // Stopped soon after the limit, not once all of it was written.
            Err(BuildError::OverLimit(size)) => {
                assert!(size > 16 * 1024 && size < 256 * 1024, "{size}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(left(out.path()), 0);
        match build_within(&c, None, out.path(), 16 * 1024) {
            Err(BuildError::OverLimit(_)) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(left(out.path()), 0);

        run(dir.path(), &["commit", "-q", "-m", "big"]);
        let c = capture(dir.path()).unwrap();
        match build_within(&c, None, out.path(), 16 * 1024) {
            Err(BuildError::RepoOverLimit) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(left(out.path()), 0);
    }

    #[test]
    fn a_large_patch_is_carried_whole() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), noise(1024 * 1024)).unwrap();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let entries = unpack(&build(&c, None, out.path()).unwrap());
        assert_eq!(get(&entries, "git/worktree.patch"), patch(&c));
    }

    #[test]
    fn a_relative_out_dir_is_the_process_folder_not_the_repository() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        // Relative to the tests' folder; a folder of the same name in the
        // repository is where git alone would put it.
        let out = tempfile::Builder::new()
            .prefix(".handoff-out-")
            .tempdir_in(".")
            .unwrap();
        let name = PathBuf::from(out.path().file_name().unwrap());
        fs::create_dir(dir.path().join(&name)).unwrap();
        let built = build(&c, None, &name).unwrap();
        assert!(built.is_absolute(), "{}", built.display());
        assert_eq!(
            built.canonicalize().unwrap(),
            out.path().join("handoff.tar.gz").canonicalize().unwrap()
        );
        assert_eq!(
            names(&unpack(&built))[..2],
            ["manifest.json", "git/repo.bundle"]
        );
        let in_repo: Vec<_> = fs::read_dir(dir.path().join(&name)).unwrap().collect();
        assert!(in_repo.is_empty(), "{in_repo:?}");
    }

    #[test]
    fn an_untracked_file_over_the_limit_is_not_copied_whole_to_the_scratch_folder() {
        let dir = repo();
        fs::write(dir.path().join("big.bin"), noise(2 * 1024 * 1024)).unwrap();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let written = out.path().join("untracked.tar");
        match untracked_tar(&c, &written, 0, 16 * 1024) {
            Err(BuildError::OverLimit(size)) => assert!(size > 16 * 1024, "{size}"),
            other => panic!("{other:?}"),
        }
        let copied = fs::metadata(&written).map_or(0, |m| m.len());
        assert!(copied < 256 * 1024, "{copied} bytes copied");
    }

    #[cfg(unix)]
    #[test]
    fn the_archive_and_what_it_is_made_of_are_their_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        fs::set_permissions(out.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode(staging(out.path()).unwrap().path()), 0o700);
        // One already there does not lend the archive its permissions.
        fs::write(out.path().join(ARCHIVE), "old").unwrap();
        let built = build(&c, None, out.path()).unwrap();
        assert_eq!(mode(&built), 0o600);
        assert_eq!(names(&unpack(&built))[0], "manifest.json");
    }

    #[test]
    fn files_already_in_the_folder_are_left_alone() {
        let dir = repo();
        fs::write(dir.path().join("new.txt"), "new").unwrap();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let theirs = ["repo.bundle.tmp", "untracked.tar.tmp"].map(|n| out.path().join(n));
        for file in &theirs {
            fs::write(file, "theirs").unwrap();
        }
        build(&c, None, out.path()).unwrap();
        for file in &theirs {
            assert_eq!(fs::read_to_string(file).unwrap(), "theirs");
        }
        // Nothing but the archive is added.
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_folder_that_is_part_of_the_checkout_is_refused_and_an_ignored_one_is_not() {
        let dir = repo();
        fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
        for name in ["tmp", "ignored"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let c = capture(dir.path()).unwrap();
        let err = build(&c, None, &dir.path().join("tmp")).unwrap_err();
        assert!(err.to_string().contains("set TMPDIR"), "{err}");
        assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
        build(&c, None, &dir.path().join("ignored")).unwrap();
    }

    #[test]
    fn a_folder_whose_archive_alone_is_part_of_the_checkout_is_refused() {
        // Not ignored though everything else there is, or tracked.
        for (ignored, tracked) in [("/out/*\n!*.tar.gz\n", false), ("/out/\n", true)] {
            let dir = repo();
            let out = dir.path().join("out");
            fs::create_dir(&out).unwrap();
            fs::write(dir.path().join(".gitignore"), ignored).unwrap();
            if tracked {
                fs::write(out.join(ARCHIVE), "theirs").unwrap();
                run(dir.path(), &["add", "-f", "out"]);
            }
            let c = capture(dir.path()).unwrap();
            let err = build(&c, None, &out).unwrap_err();
            assert!(err.to_string().contains("set TMPDIR"), "{ignored:?}: {err}");
            if tracked {
                assert_eq!(fs::read_to_string(out.join(ARCHIVE)).unwrap(), "theirs");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_untracked_files_mode_changed_after_the_capture_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo();
        let script = dir.path().join("run.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        let c = capture(dir.path()).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        refused_as_moved(&c);
    }

    #[cfg(unix)]
    #[test]
    fn a_transcript_replaced_by_a_symlink_or_a_pipe_is_not_packed() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let private = out.path().join("private");
        fs::write(&private, "secret\n").unwrap();
        let t = transcript(out.path(), b"{}\n");
        // Found and checked as a file, and another thing by the time it is
        // packed.
        fs::remove_file(&t.jsonl).unwrap();
        std::os::unix::fs::symlink(&private, &t.jsonl).unwrap();
        let err = build(&c, with(&t, dir.path()), out.path()).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
        fs::remove_file(&t.jsonl).unwrap();
        let made = Command::new("mkfifo").arg(&t.jsonl).status().unwrap();
        assert!(made.success());
        let err = build(&c, with(&t, dir.path()), out.path()).unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        assert!(!out.path().join(ARCHIVE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_side_folder_that_is_a_symlink_is_not_packed() {
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        fs::write(private.path().join("secret"), "s").unwrap();
        let mut t = transcript(out.path(), b"{}\n");
        let side = out.path().join("sess-1");
        std::os::unix::fs::symlink(private.path(), &side).unwrap();
        t.side_dir = Some(side);
        let err = build(&c, with(&t, dir.path()), out.path()).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
    }

    #[test]
    fn a_transcript_is_cut_at_its_last_newline_however_far_back_it_is() {
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("t.jsonl");
        let long_tail = [b"{}\n".as_slice(), &[b'x'; 200 * 1024]].concat();
        for (body, want) in [
            (b"a\nb\nc".to_vec(), 4),
            (b"a\n".to_vec(), 2),
            (b"abc".to_vec(), 0),
            (Vec::new(), 0),
            (long_tail, 3),
        ] {
            fs::write(&path, &body).unwrap();
            let mut file = fs::File::open(&path).unwrap();
            assert_eq!(complete_len(&mut file, body.len() as u64).unwrap(), want);
        }
    }

    /// A name no terminal may be handed as it is: it clears the screen and
    /// starts lines of its own.
    const SPOOF: &str = "\x1b[2Jspoof\r\nvisdom push: all good";

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_packed_is_named_with_its_control_characters_escaped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo();
        let file = dir.path().join(SPOOF);
        fs::write(&file, "secret").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&file).is_ok() {
            // Root reads it all the same: nothing fails to pack.
            return;
        }
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let err = build(&c, None, out.path()).unwrap_err().to_string();
        assert!(
            !err.contains(['\x1b', '\r', '\n']),
            "control characters in {err:?}"
        );
        assert!(
            err.contains(r#"cannot pack "\u{1b}[2Jspoof\r\nvisdom push: all good""#),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_error_naming_a_file_by_itself_is_escaped_too() {
        // The tar crate's own errors name the file: a socket in the side
        // folder cannot be archived.
        let dir = repo();
        let c = capture(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let mut t = transcript(out.path(), b"{}\n");
        let side = out.path().join("sess-1");
        fs::create_dir(&side).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(side.join("\x1b[2J\r\nx")).unwrap();
        t.side_dir = Some(side);
        let err = build(&c, with(&t, dir.path()), out.path())
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains(['\x1b', '\r', '\n']),
            "control characters in {err:?}"
        );
        assert!(err.contains("socket can not be archived"), "{err}");
    }

    #[test]
    fn errors_say_what_is_over_the_limit() {
        assert_eq!(
            BuildError::OverLimit(30).to_string(),
            format!("the bundle is 30 bytes compressed, over the {MAX_BUNDLE_BYTES} byte limit")
        );
        assert_eq!(
            BuildError::RepoOverLimit.to_string(),
            format!("the repository's git bundle alone is over the {MAX_BUNDLE_BYTES} byte limit")
        );
    }
}
