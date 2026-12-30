//! Reads the state of the developer's git checkout. Only reads: nothing is
//! written to the repo, its refs or its remote.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq)]
pub struct Checkout {
    pub root: PathBuf,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
    pub head: String,
    /// The branch's remote URL, without any password or token it embeds (see
    /// [`without_credentials`]).
    pub remote_url: Option<String>,
    pub upstream: Option<String>,
    pub ahead: Option<u32>,
    /// Tracked files that differ from HEAD (staged or not).
    pub changed: Vec<String>,
    /// Untracked, non-ignored files: path relative to `root`, size in bytes.
    /// From the listing the fingerprint is taken from: what is packed is
    /// what it covers.
    pub untracked: Vec<(PathBuf, u64)>,
    /// The state of the work tree before any of it was read, to tell
    /// whether it changed while it was being read and packed.
    pub fingerprint: Fingerprint,
}

/// What tells two states of a work tree apart without reading the files
/// again: git's status of it (HEAD, the branch, the index and every file
/// that differs from HEAD or is untracked, listed by `git status`), and the
/// size, modification time and mode of each file it lists. An edit to a
/// file that already differed from HEAD leaves the status as it was, and so
/// does a `chmod` of an untracked one, which is packed with its mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fingerprint {
    status: Vec<u8>,
    /// Per path the status lists, in its order; `None`: not there.
    stamps: Vec<Option<Stamp>>,
}

/// What tells two states of one file apart.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
    /// The permission bits; 0 where there are none.
    mode: u32,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Stamp {
        #[cfg(unix)]
        let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
        #[cfg(not(unix))]
        let mode = 0;
        Stamp {
            size: meta.len(),
            modified: meta.modified().ok(),
            mode,
        }
    }
}

/// What `git status` lists of a work tree, from one listing.
struct WorkTree {
    fingerprint: Fingerprint,
    /// Untracked files with their sizes.
    untracked: Vec<(PathBuf, u64)>,
    /// Whether a path has a conflict not resolved yet.
    unmerged: bool,
    /// Untracked folders: git lists a repository inside the work tree as
    /// one entry, without its files.
    nested: Vec<PathBuf>,
}

/// What `git status` lists of the work tree at `root`.
fn work_tree(root: &Path) -> Result<WorkTree, String> {
    // Porcelain: the same whatever the user's config. No ahead/behind
    // counts, so that a fetch meanwhile changes nothing.
    let status = git_run(
        root,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=all",
        ],
    )?;
    let (mut stamps, mut untracked, mut unmerged) = (Vec::new(), Vec::new(), false);
    let mut nested = Vec::new();
    for (path, listed) in status_paths(&status) {
        let meta = std::fs::symlink_metadata(root.join(&path)).ok();
        let stamp = meta.as_ref().map(Stamp::of);
        match listed {
            Listed::Untracked if meta.is_some_and(|m| m.is_dir()) => nested.push(path),
            Listed::Untracked => untracked.push((path, stamp.as_ref().map_or(0, |s| s.size))),
            Listed::Unmerged => unmerged = true,
            Listed::Tracked => {}
        }
        stamps.push(stamp);
    }
    Ok(WorkTree {
        fingerprint: Fingerprint { status, stamps },
        untracked,
        unmerged,
        nested,
    })
}

/// The work tree's fingerprint now; see [`Fingerprint`].
pub(super) fn fingerprint(root: &Path) -> Result<Fingerprint, String> {
    work_tree(root).map(|tree| tree.fingerprint)
}

/// Whether a file `name` made in `dir` would be one of the checkout at
/// `root`: `dir` is inside it, and the file is tracked or not ignored.
pub(super) fn is_captured(root: &Path, dir: &Path, name: &str) -> bool {
    let (Ok(root), Ok(dir)) = (root.canonicalize(), dir.canonicalize()) else {
        return false;
    };
    // Asked of the file itself: a pattern may ignore the folder's other
    // files and not this one. `check-ignore` calls no tracked file ignored.
    dir.starts_with(&root)
        && git_run(
            &root,
            &[
                OsStr::new("check-ignore"),
                "-q".as_ref(),
                "--".as_ref(),
                dir.join(name).as_os_str(),
            ],
        )
        .is_err()
}

/// How `git status` lists a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listed {
    /// Tracked, and differs from HEAD.
    Tracked,
    /// With a conflict not resolved yet.
    Unmerged,
    Untracked,
}

/// The paths in `git status --porcelain=v2 -z` output, each with how it is
/// listed, byte for byte: a name that is not UTF-8 is still the file's
/// name. A rename's original path is skipped: it is not in the work tree.
fn status_paths(status: &[u8]) -> Vec<(PathBuf, Listed)> {
    let mut paths = Vec::new();
    let mut records = status.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        // Fields before the path, which may hold spaces.
        let (fields, listed) = match record[0] {
            b'1' => (8, Listed::Tracked),
            b'2' => (9, Listed::Tracked),
            b'u' => (10, Listed::Unmerged),
            b'?' => (1, Listed::Untracked),
            _ => continue,
        };
        if let Some(path) = record.splitn(fields + 1, |b| *b == b' ').nth(fields) {
            paths.push((path_from_bytes(path), listed));
        }
        if record[0] == b'2' {
            records.next();
        }
    }
    paths
}

/// Git with `args` in `dir`, not refreshing the index.
fn git_command<A: AsRef<OsStr>>(dir: &Path, args: &[A]) -> Command {
    let mut git = Command::new("git");
    git.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(args);
    git
}

/// What is said when git with `args` exits non-zero, having written
/// `stderr`.
fn git_failed<A: AsRef<OsStr>>(args: &[A], stderr: &[u8]) -> String {
    format!(
        "git {} failed: {}",
        args.first()
            .map_or("".into(), |a| a.as_ref().to_string_lossy()),
        crate::remote::shown(String::from_utf8_lossy(stderr).trim())
    )
}

fn no_git(e: io::Error) -> String {
    format!("cannot run git: {e}")
}

/// Runs git in `dir` without refreshing the index; `Err` when it cannot run or
/// exits non-zero.
pub(super) fn git_run<A: AsRef<OsStr>>(dir: &Path, args: &[A]) -> Result<Vec<u8>, String> {
    let out = git_command(dir, args).output().map_err(no_git)?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(git_failed(args, &out.stderr))
    }
}

/// `git_run` with what git prints written to `to` as it comes, never held in
/// memory whole. Git is stopped at the first write that fails, whose error
/// is then the one returned.
pub(super) fn git_stream<A: AsRef<OsStr>>(
    dir: &Path,
    args: &[A],
    to: &mut dyn Write,
) -> Result<(), String> {
    let mut child = git_command(dir, args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(no_git)?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    // Read on a thread: a full stderr pipe would stop git before the end of
    // its output.
    let errors = std::thread::spawn(move || {
        let mut errors = Vec::new();
        let _ = stderr.read_to_end(&mut errors);
        errors
    });
    let copied = io::copy(&mut stdout, to);
    drop(stdout);
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(no_git)?;
    let errors = errors.join().unwrap_or_default();
    copied.map_err(|e| crate::remote::shown(&e.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(git_failed(args, &errors))
    }
}

/// How the work tree is compared with a commit: fixed prefixes, normal
/// context and no color/external/textconv, so that user config cannot change
/// what `git apply` must read.
const DIFF: [&str; 7] = [
    "diff",
    "--unified=3",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
];

impl Checkout {
    /// Writes the changes not committed, `git diff --binary` against the
    /// commit that was read, to `to`: nothing when there are none. The
    /// fingerprint tells whether they are still those that were read.
    pub(super) fn write_patch(&self, to: &mut dyn Write) -> Result<(), String> {
        git_stream(
            &self.root,
            &[&DIFF[..], &["--binary", &self.head]].concat(),
            to,
        )
    }
}

/// Like `git_run`, for probes where failure just means "not there".
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    git_run(dir, args).ok()
}

fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let text = String::from_utf8(git(dir, args)?).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty()).then(|| text.to_string())
}

fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// `path` for a message: control characters in a file name are escaped, so
/// that a name cannot write to the terminal.
pub(super) fn shown_path(path: &Path) -> String {
    crate::remote::shown(&path.to_string_lossy())
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Whether the index holds a gitlink (mode 160000: a submodule's commit,
/// `.gitmodules` or not).
fn has_gitlink(root: &Path) -> Result<bool, String> {
    // `<mode> <object> <stage>\t<path>`, per entry.
    let staged = git_run(root, &["ls-files", "--stage", "-z"])?;
    Ok(staged
        .split(|b| *b == 0)
        .any(|entry| entry.starts_with(b"160000 ")))
}

/// Whether a tracked file is stored with Git LFS, by any `.gitattributes` in
/// the tree (or `.git/info/attributes`), as git itself reads them.
fn uses_lfs(root: &Path) -> Result<bool, String> {
    Ok(!git_run(root, &["ls-files", "-z", "--", ":(attr:filter=lfs)"])?.is_empty())
}

/// The remote's URL is not repeated here: it holds what must not be shown.
const REMOTE_CREDENTIALS: &str = "the URL of this branch's git remote is malformed and may hold a \
    password or a token, which visdom cannot take out before sending it; correct it with `git \
    remote set-url` (`git remote -v` shows it)";

/// A remote URL without the credentials it may embed, which would otherwise be
/// printed, uploaded in the manifest and planted in the pod's `.git/config`.
/// `ssh://` and `git://` keep the user, which is part of the address, and
/// lose the password; with `file://` they keep `?` and `#`, which are part of
/// the path there. Any other `scheme://` (`http(s)://`, `ftp(s)://`) loses
/// user, password, query and fragment, as each can hold a token. What has no
/// scheme (scp-style `user@host:path`, local paths) is unchanged.
///
/// `None` when an http(s) or ftp(s) URL still has any of these, as a
/// malformed one without `://` does.
pub fn without_credentials(url: &str) -> Option<String> {
    let stripped = strip_credentials(url);
    (!may_hold_credentials(&stripped)).then_some(stripped)
}

fn strip_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // `<helper>::<url>` names the program git reaches the URL with.
    let transport = scheme.rsplit("::").next().unwrap_or(scheme);
    let is = |names: &[&str]| names.iter().any(|t| transport.eq_ignore_ascii_case(t));
    let keep_user = is(&["ssh", "git+ssh", "ssh+git", "git"]);
    let rest = match rest.find(['?', '#']) {
        Some(end) if !keep_user && !is(&["file"]) => &rest[..end],
        _ => rest,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return format!("{scheme}://{rest}");
    };
    let user = userinfo.split(':').next().unwrap_or_default();
    if keep_user && !user.is_empty() {
        format!("{scheme}://{user}@{host}{path}")
    } else {
        format!("{scheme}://{host}{path}")
    }
}

/// Whether `url` is an http(s) or ftp(s) one, however malformed, with a user,
/// a password, a query or a fragment.
fn may_hold_credentials(url: &str) -> bool {
    let mut url = url.trim();
    // The names of remote helpers in front of it.
    while let Some((helper, rest)) = url.split_once("::") {
        if helper.contains(|c: char| !c.is_ascii_alphanumeric() && !"+-._".contains(c)) {
            break;
        }
        url = rest;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    ["http", "https", "ftp", "ftps"]
        .iter()
        .any(|t| scheme.eq_ignore_ascii_case(t))
        && (rest.contains(['?', '#'])
            || rest
                .trim_start_matches(['/', '\\'])
                .split(['/', '\\'])
                .next()
                .is_some_and(|authority| authority.contains('@')))
}

/// Whether the repository is a partial clone (`git clone --filter`): one
/// with a promisor remote, or `extensions.partialClone` set as older git
/// does. Objects it lacks are fetched from the remote when read, so a
/// bundle of it could be made only online, after fetching them all into
/// the repository.
fn is_partial(root: &Path) -> bool {
    git_text(root, &["config", "--get", "extensions.partialClone"]).is_some()
        || git_text(
            root,
            &[
                "config",
                "--type=bool",
                "--get-regexp",
                r"^remote\..*\.promisor$",
            ],
        )
        .is_some_and(|lines| lines.lines().any(|line| line.ends_with(" true")))
}

/// Why a checkout with conflicts not resolved yet is refused: what is left
/// to finish, by the operation git is in the middle of.
fn unresolved(root: &Path) -> String {
    let ongoing = [
        ("rebase-merge", "the rebase"),
        ("rebase-apply", "the rebase"),
        ("CHERRY_PICK_HEAD", "the cherry-pick"),
        ("REVERT_HEAD", "the revert"),
        ("MERGE_HEAD", "the merge"),
    ]
    .into_iter()
    .find(|(name, _)| {
        git_text(root, &["rev-parse", "--git-path", name])
            .is_some_and(|path| root.join(path).exists())
    });
    match ongoing {
        Some((_, what)) => {
            format!("this checkout has unresolved conflicts; finish or abort {what} first")
        }
        None => "this checkout has unresolved conflicts; resolve them first".to_string(),
    }
}

/// The repository a checkout is read from, checked to be one a remote
/// session can rebuild; what its work tree holds is not read yet (see
/// [`Repo::capture`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Repo {
    pub root: PathBuf,
}

const NO_COMMITS: &str = "this repository has no commits yet";

/// The repository `cwd` is in. Refuses a repository with no commits, with
/// a shallow or partial clone, with submodules or with Git LFS: a
/// remote session could not rebuild them.
pub fn open(cwd: &Path) -> Result<Repo, String> {
    let root =
        git_text(cwd, &["rev-parse", "--show-toplevel"]).ok_or("not inside a git repository")?;
    let root = PathBuf::from(root);
    git_text(&root, &["rev-parse", "--verify", "-q", "HEAD"]).ok_or(NO_COMMITS)?;
    // Before anything that reads objects: in a partial clone, reading one it
    // lacks fetches it.
    if git_text(&root, &["rev-parse", "--is-shallow-repository"]).as_deref() == Some("true") {
        return Err(
            "this checkout is a shallow clone, which visdom cannot carry to a remote \
             session; run `git fetch --unshallow` first"
                .into(),
        );
    }
    if is_partial(&root) {
        return Err(
            "this checkout is a partial clone, which visdom cannot carry to a remote \
             session; clone the repository again without `--filter`"
                .into(),
        );
    }
    refuse_unsupported(&root)?;
    Ok(Repo { root })
}

/// Refuses submodules and Git LFS, by what is checked out now.
fn refuse_unsupported(root: &Path) -> Result<(), String> {
    if has_gitlink(root)? || root.join(".gitmodules").exists() {
        return Err(
            "this repository uses submodules, which visdom cannot carry to a remote session".into(),
        );
    }
    if uses_lfs(root)? {
        return Err(
            "this repository uses Git LFS, which visdom cannot carry to a remote session".into(),
        );
    }
    Ok(())
}

/// Reads the checkout `cwd` is in: [`open`], then [`Repo::capture`].
pub fn capture(cwd: &Path) -> Result<Checkout, String> {
    open(cwd)?.capture()
}

impl Repo {
    /// Reads the checkout: HEAD, the branch and its upstream, the changes
    /// not committed and the untracked files. Refuses a checkout with
    /// conflicts not resolved yet (the state git keeps of them does not
    /// travel) and one with an untracked repository inside it (packed, it
    /// would be an empty folder).
    pub fn capture(&self) -> Result<Checkout, String> {
        let root = self.root.clone();
        // Before anything else is read: a change from here on shows when it
        // is taken again once the checkout is packed.
        let WorkTree {
            fingerprint,
            untracked,
            unmerged,
            nested,
        } = work_tree(&root)?;
        if unmerged {
            return Err(unresolved(&root));
        }
        // Another branch may have been checked out since `open`.
        refuse_unsupported(&root)?;
        if let Some(nested) = nested.first() {
            return Err(format!(
                "{} is a git repository inside this one, which visdom cannot carry to a remote \
                 session; ignore it or move it out",
                shown_path(nested)
            ));
        }
        let head = git_text(&root, &["rev-parse", "--verify", "-q", "HEAD"]).ok_or(NO_COMMITS)?;
        // Whole, not `--short`: that says `heads/<branch>` when a tag has the
        // branch's name.
        let branch = git_text(&root, &["symbolic-ref", "-q", "HEAD"])
            .and_then(|head| head.strip_prefix("refs/heads/").map(str::to_string));
        let upstream = git_text(
            &root,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        );
        let ahead = upstream
            .as_ref()
            .and_then(|_| git_text(&root, &["rev-list", "--count", "@{u}..HEAD"]))
            .and_then(|n| n.parse().ok());
        // The branch's remote, else `origin`: a branch tracking a local one
        // (`.`) or a remote since removed has no URL of its own.
        let remote_url = branch
            .as_ref()
            .and_then(|b| git_text(&root, &["config", &format!("branch.{b}.remote")]))
            .and_then(|r| git_text(&root, &["remote", "get-url", &r]))
            .or_else(|| git_text(&root, &["remote", "get-url", "origin"]))
            .map(|u| without_credentials(&u).ok_or(REMOTE_CREDENTIALS))
            .transpose()?;
        // Against the commit read above, not HEAD, which may have moved since.
        let changed = split_z(&git_run(
            &root,
            &[&DIFF[..], &["--name-only", "-z", &head]].concat(),
        )?);
        Ok(Checkout {
            root,
            branch,
            head,
            remote_url,
            upstream,
            ahead,
            changed,
            untracked,
            fingerprint,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    pub fn run(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The patch a bundle of `c` carries.
    pub fn patch(c: &Checkout) -> Vec<u8> {
        let mut patch = Vec::new();
        c.write_patch(&mut patch).unwrap();
        patch
    }

    /// `git apply` of `patch` in `dir`.
    fn apply(dir: &Path, patch: &[u8]) {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), patch).unwrap();
        run(dir, &["apply", file.path().to_str().unwrap()]);
    }

    pub fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        run(dir.path(), &["add", "."]);
        run(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn captures_branch_remote_changes_and_untracked() {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "feat/x"]);
        run(p, &["remote", "add", "origin", "git@github.com:o/r.git"]);
        fs::write(p.join(".gitignore"), "ignored.log\n").unwrap();
        run(p, &["add", ".gitignore"]);
        run(p, &["commit", "-q", "-m", "ignore"]);
        fs::write(p.join("a.txt"), "staged\n").unwrap();
        run(p, &["add", "a.txt"]);
        fs::write(p.join("b.txt"), "unstaged\n").unwrap();
        fs::write(p.join("new.txt"), "new").unwrap();
        fs::write(p.join("ignored.log"), "x").unwrap();
        let c = capture(p).unwrap();
        assert_eq!(c.branch.as_deref(), Some("feat/x"));
        assert_eq!(c.remote_url.as_deref(), Some("git@github.com:o/r.git"));
        let mut changed = c.changed.clone();
        changed.sort();
        assert_eq!(changed, ["a.txt", "b.txt"]);
        assert!(!patch(&c).is_empty());
        assert_eq!(c.untracked, [(PathBuf::from("new.txt"), 3)]);
        assert_eq!(c.head.len(), 40);
        assert_eq!(c.upstream, None);
    }

    #[test]
    fn counts_commits_ahead_of_the_upstream() {
        let upstream = repo();
        let clone = tempfile::tempdir().unwrap();
        let p = clone.path();
        run(p, &["clone", "-q", upstream.path().to_str().unwrap(), "."]);
        fs::write(p.join("c.txt"), "c\n").unwrap();
        run(p, &["add", "c.txt"]);
        run(p, &["commit", "-q", "-m", "one"]);
        fs::write(p.join("d.txt"), "d\n").unwrap();
        run(p, &["add", "d.txt"]);
        run(p, &["commit", "-q", "-m", "two"]);
        let c = capture(p).unwrap();
        assert_eq!(c.upstream.as_deref(), Some("origin/main"));
        assert_eq!(c.ahead, Some(2));
        assert_eq!(
            c.remote_url.as_deref(),
            Some(upstream.path().to_str().unwrap())
        );
    }

    #[test]
    fn remote_urls_lose_their_credentials() {
        for (url, want) in [
            (
                "https://dev:ghp_x@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            (
                "https://ghp_x@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("http://u:p@host:8080/r?x=1", "http://host:8080/r"),
            ("HTTPS://u:p@github.com/o/r", "HTTPS://github.com/o/r"),
            ("https://u:p@host", "https://host"),
            ("https://a@b:c@host/r", "https://host/r"),
            (
                "ssh://git:pw@github.com/o/r.git",
                "ssh://git@github.com/o/r.git",
            ),
            (
                "ssh://git@github.com:22/o/r.git",
                "ssh://git@github.com:22/o/r.git",
            ),
            ("ssh://:pw@host/r", "ssh://host/r"),
            ("https://github.com/o/r.git", "https://github.com/o/r.git"),
            (
                "https://github.com/o/r@v1.git",
                "https://github.com/o/r@v1.git",
            ),
            ("ftp://user:pw@host/r.git", "ftp://host/r.git"),
            ("ftps://user:pw@host:990/r.git", "ftps://host:990/r.git"),
            ("FTPS://token@host/r.git", "FTPS://host/r.git"),
            ("git+ssh://git:pw@host/r.git", "git+ssh://git@host/r.git"),
            ("git://u:pw@host/r.git", "git://u@host/r.git"),
            (
                "persistent-https::https://tok@host/r.git",
                "persistent-https::https://host/r.git",
            ),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("user:pw@host:o/r.git", "user:pw@host:o/r.git"),
            ("git://u@host/r.git", "git://u@host/r.git"),
            ("/srv/repos/r.git", "/srv/repos/r.git"),
            ("ssh+git://git:pw@host/r", "ssh+git://git@host/r"),
            ("helper::ssh://git:pw@host/r", "helper::ssh://git@host/r"),
            ("other://token@host", "other://host"),
            ("file:///srv/a@b/r.git", "file:///srv/a@b/r.git"),
            ("https://host/r?access_token=t", "https://host/r"),
            ("https://u:p@host/r.git?token=t#u:p@x", "https://host/r.git"),
            ("https://host/r#t", "https://host/r"),
            ("https://host?t@x", "https://host"),
            ("ftps://host/r?t", "ftps://host/r"),
            ("helper::https://host/r?t", "helper::https://host/r"),
            ("https://[::1]:8443/r", "https://[::1]:8443/r"),
            ("ssh://git@host/a#b?c.git", "ssh://git@host/a#b?c.git"),
            ("git://host/a#b?c.git", "git://host/a#b?c.git"),
            ("file:///srv/a#b?c.git", "file:///srv/a#b?c.git"),
        ] {
            assert_eq!(without_credentials(url).as_deref(), Some(want), "{url}");
        }
        // Forms the removal does not take apart, in which it is still seen.
        for url in [
            "https:/u:p@host/r",
            "https:u:p@host/r",
            "https:/host/r?t",
            "https:/host/r#t",
            "https:///u:p@host/r",
            "https:\\\\u:p@host\\r",
            "HTTP:/tok@host/r",
            "ftp:/u:p@host/r",
            "helper::https:/u:p@host/r",
        ] {
            assert_eq!(without_credentials(url), None, "{url}");
        }
    }

    #[test]
    fn capture_strips_credentials_from_the_remote() {
        let dir = repo();
        run(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://dev:ghp_secret@github.com/o/r.git",
            ],
        );
        assert_eq!(
            capture(dir.path()).unwrap().remote_url.as_deref(),
            Some("https://github.com/o/r.git")
        );
    }

    #[test]
    fn a_malformed_remote_url_with_credentials_is_refused_without_showing_it() {
        let dir = repo();
        let url = "https:/dev:ghp_secret@github.com/o/r.git";
        run(dir.path(), &["remote", "add", "origin", url]);
        let err = capture(dir.path()).unwrap_err();
        assert!(err.contains("git remote set-url"), "{err}");
        assert!(!err.contains("ghp_secret"), "{err}");
    }

    #[test]
    fn a_branch_whose_remote_has_no_url_falls_back_to_origin() {
        // Tracking a local branch (stacked branches), or a removed remote.
        for remote in [".", "gone"] {
            let dir = repo();
            let p = dir.path();
            run(p, &["remote", "add", "origin", "git@github.com:o/r.git"]);
            run(p, &["checkout", "-q", "-b", "feat/x"]);
            run(p, &["config", "branch.feat/x.remote", remote]);
            run(p, &["config", "branch.feat/x.merge", "refs/heads/main"]);
            assert_eq!(
                capture(p).unwrap().remote_url.as_deref(),
                Some("git@github.com:o/r.git"),
                "branch remote {remote:?}"
            );
        }
    }

    #[test]
    fn a_branch_with_a_tag_of_its_name_keeps_its_name() {
        let dir = repo();
        let p = dir.path();
        run(p, &["remote", "add", "up", "git@github.com:o/up.git"]);
        run(p, &["checkout", "-q", "-b", "release"]);
        run(p, &["config", "branch.release.remote", "up"]);
        run(p, &["tag", "release"]);
        let c = capture(p).unwrap();
        assert_eq!(c.branch.as_deref(), Some("release"));
        assert_eq!(c.remote_url.as_deref(), Some("git@github.com:o/up.git"));
        let out = tempfile::tempdir().unwrap();
        super::super::bundle::build(&c, None, out.path()).unwrap();
    }

    #[test]
    fn detached_head_has_no_branch() {
        let dir = repo();
        run(dir.path(), &["checkout", "-q", "--detach"]);
        let c = capture(dir.path()).unwrap();
        assert_eq!(c.branch, None);
        assert_eq!(patch(&c), b"");
    }

    #[test]
    fn refuses_unborn_head() {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this repository has no commits yet"
        );
    }

    #[test]
    fn refuses_submodules() {
        let dir = repo();
        fs::write(dir.path().join(".gitmodules"), "[submodule \"s\"]\n").unwrap();
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this repository uses submodules, which visdom cannot carry to a remote session"
        );
    }

    /// A repository with three versions of `a.txt`, cloned with `flags`
    /// over `file://` (as over the network: a plain path ignores
    /// `--depth` and `--filter`).
    fn cloned(flags: &[&str]) -> (tempfile::TempDir, tempfile::TempDir) {
        let src = repo();
        for v in ["v1\n", "v2\n"] {
            fs::write(src.path().join("a.txt"), v).unwrap();
            run(src.path(), &["commit", "-q", "-am", v.trim()]);
        }
        run(src.path(), &["config", "uploadpack.allowFilter", "true"]);
        let url = format!("file://{}", src.path().display());
        let clone = tempfile::tempdir().unwrap();
        let mut args = vec!["clone", "-q"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&[&url, "."]);
        run(clone.path(), &args);
        (src, clone)
    }

    const SHALLOW_REFUSAL: &str = "this checkout is a shallow clone, which visdom cannot carry \
        to a remote session; run `git fetch --unshallow` first";
    const PARTIAL_REFUSAL: &str = "this checkout is a partial clone, which visdom cannot carry \
        to a remote session; clone the repository again without `--filter`";

    #[test]
    fn refuses_a_shallow_clone() {
        // Its bundle is made and verifies, but a clone of it fails: the
        // oldest commit's parents are not there.
        let (_src, clone) = cloned(&["--depth", "1"]);
        assert_eq!(capture(clone.path()).unwrap_err(), SHALLOW_REFUSAL);
    }

    #[test]
    fn refuses_a_partial_clone() {
        // Its bundle would fetch every missing object from the remote first,
        // and fails without it.
        let (_src, clone) = cloned(&["--filter=blob:none"]);
        assert_eq!(capture(clone.path()).unwrap_err(), PARTIAL_REFUSAL);
        // Older git marks a partial clone with `extensions.partialClone`.
        let dir = repo();
        run(dir.path(), &["config", "core.repositoryFormatVersion", "1"]);
        run(dir.path(), &["config", "extensions.partialClone", "origin"]);
        assert_eq!(capture(dir.path()).unwrap_err(), PARTIAL_REFUSAL);
    }

    #[test]
    fn a_full_clone_is_read() {
        let (_src, clone) = cloned(&[]);
        let c = capture(clone.path()).unwrap();
        assert_eq!(c.upstream.as_deref(), Some("origin/main"));
        // A promisor setting turned off is not a partial clone.
        run(clone.path(), &["config", "remote.origin.promisor", "false"]);
        assert!(capture(clone.path()).is_ok());
    }

    /// A repository whose `main` and branch `other` both changed `a.txt`.
    fn diverged() -> tempfile::TempDir {
        let dir = repo();
        let p = dir.path();
        run(p, &["checkout", "-q", "-b", "other"]);
        fs::write(p.join("a.txt"), "other\n").unwrap();
        run(p, &["commit", "-q", "-am", "other"]);
        run(p, &["checkout", "-q", "main"]);
        fs::write(p.join("a.txt"), "main\n").unwrap();
        run(p, &["commit", "-q", "-am", "main"]);
        dir
    }

    /// Runs git expecting it to stop on a conflict.
    fn conflicts(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "git {args:?} did not conflict");
    }

    #[test]
    fn refuses_a_merge_with_conflicts() {
        let dir = diverged();
        conflicts(dir.path(), &["merge", "-q", "other"]);
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this checkout has unresolved conflicts; finish or abort the merge first"
        );
    }

    #[test]
    fn refuses_a_rebase_or_cherry_pick_with_conflicts() {
        let dir = diverged();
        conflicts(dir.path(), &["rebase", "-q", "other"]);
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this checkout has unresolved conflicts; finish or abort the rebase first"
        );
        let dir = diverged();
        conflicts(dir.path(), &["cherry-pick", "other"]);
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this checkout has unresolved conflicts; finish or abort the cherry-pick first"
        );
    }

    #[test]
    fn a_merge_with_its_conflicts_resolved_is_read() {
        let dir = diverged();
        conflicts(dir.path(), &["merge", "-q", "other"]);
        fs::write(dir.path().join("a.txt"), "both\n").unwrap();
        run(dir.path(), &["add", "a.txt"]);
        assert!(capture(dir.path()).is_ok());
    }

    #[test]
    fn refuses_an_untracked_repository_inside_the_checkout() {
        let dir = repo();
        let nested = dir.path().join("vendor/lib");
        fs::create_dir_all(&nested).unwrap();
        run(&nested, &["init", "-q"]);
        fs::write(nested.join("lib.rs"), "code").unwrap();
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "vendor/lib/ is a git repository inside this one, which visdom cannot carry \
             to a remote session; ignore it or move it out"
        );
    }

    #[test]
    fn an_untracked_repository_is_named_with_its_control_characters_escaped() {
        let dir = repo();
        let nested = dir.path().join("x\x1b[2J\r\ny");
        fs::create_dir(&nested).unwrap();
        run(&nested, &["init", "-q"]);
        let err = capture(dir.path()).unwrap_err();
        assert!(
            err.starts_with(r#""x\u{1b}[2J\r\ny/" is a git repository"#),
            "{err}"
        );
    }

    #[test]
    fn refuses_a_gitlink_without_gitmodules() {
        let dir = repo();
        let p = dir.path();
        let head = String::from_utf8(git(p, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        let cacheinfo = format!("160000,{},vendor/sub", head.trim());
        run(p, &["update-index", "--add", "--cacheinfo", &cacheinfo]);
        run(p, &["commit", "-q", "-m", "gitlink"]);
        assert!(!p.join(".gitmodules").exists());
        assert_eq!(
            capture(p).unwrap_err(),
            "this repository uses submodules, which visdom cannot carry to a remote session"
        );
    }

    #[test]
    fn what_was_checked_out_since_it_was_opened_is_refused_too() {
        let dir = repo();
        let opened = open(dir.path()).unwrap();
        fs::write(dir.path().join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        fs::write(dir.path().join("a.bin"), "x").unwrap();
        run(dir.path(), &["-c", "filter.lfs.clean=cat", "add", "."]);
        assert_eq!(opened.capture().unwrap_err(), LFS_REFUSAL);
        run(dir.path(), &["rm", "-q", "-f", ".gitattributes", "a.bin"]);
        opened.capture().unwrap();
        fs::write(dir.path().join(".gitmodules"), "[submodule \"s\"]\n").unwrap();
        let err = opened.capture().unwrap_err();
        assert!(err.contains("uses submodules"), "{err}");
    }

    const LFS_REFUSAL: &str =
        "this repository uses Git LFS, which visdom cannot carry to a remote session";

    #[test]
    fn refuses_lfs() {
        let dir = repo();
        fs::write(
            dir.path().join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        fs::write(dir.path().join("x.bin"), "pointer").unwrap();
        run(dir.path(), &["add", "."]);
        run(dir.path(), &["commit", "-q", "-m", "lfs"]);
        assert_eq!(capture(dir.path()).unwrap_err(), LFS_REFUSAL);
    }

    #[test]
    fn refuses_lfs_set_in_a_nested_gitattributes() {
        let dir = repo();
        let p = dir.path();
        fs::create_dir(p.join("assets")).unwrap();
        fs::write(
            p.join("assets/.gitattributes"),
            "*.png filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        fs::write(p.join("assets/logo.png"), "pointer").unwrap();
        run(p, &["add", "."]);
        run(p, &["commit", "-q", "-m", "lfs"]);
        assert_eq!(capture(p).unwrap_err(), LFS_REFUSAL);
    }

    #[test]
    fn refuses_lfs_set_in_the_repositorys_own_attributes_and_only_for_tracked_files() {
        let dir = repo();
        let p = dir.path();
        fs::write(
            p.join(".gitattributes"),
            "*.bin filter=lfs\n*.txt filter=other\n",
        )
        .unwrap();
        run(p, &["add", ".gitattributes"]);
        run(p, &["commit", "-q", "-m", "attributes"]);
        capture(p).unwrap();
        fs::create_dir_all(p.join(".git/info")).unwrap();
        fs::write(p.join(".git/info/attributes"), "a.txt filter=lfs\n").unwrap();
        assert_eq!(capture(p).unwrap_err(), LFS_REFUSAL);
    }

    #[test]
    fn git_is_stopped_once_its_output_is_not_taken() {
        struct Full(usize);
        impl Write for Full {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0 += buf.len();
                Err(io::Error::other("full"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "x\n".repeat(1024 * 1024)).unwrap();
        let c = capture(dir.path()).unwrap();
        let mut full = Full(0);
        assert_eq!(c.write_patch(&mut full).unwrap_err(), "full");
        assert!(full.0 < 64 * 1024, "{}", full.0);
        // Git's own failure is told in its words.
        let err = git_stream(dir.path(), &["show", "gone"], &mut Vec::new()).unwrap_err();
        assert!(err.starts_with("git show failed: "), "{err}");
    }

    #[test]
    fn a_zero_context_diff_config_still_gives_a_patch_git_applies() {
        let dir = repo();
        let p = dir.path();
        fs::write(p.join("long.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
        run(p, &["add", "long.txt"]);
        run(p, &["commit", "-q", "-m", "long"]);
        let clone = tempfile::tempdir().unwrap();
        run(clone.path(), &["clone", "-q", p.to_str().unwrap(), "."]);
        run(p, &["config", "diff.context", "0"]);
        run(p, &["config", "diff.noprefix", "true"]);
        run(p, &["config", "diff.mnemonicPrefix", "true"]);
        fs::write(p.join("long.txt"), "1\n2\n3\n4\nfive\n6\n7\n8\n9\n").unwrap();
        let patch = patch(&capture(p).unwrap());
        apply(clone.path(), &patch);
        assert_eq!(
            fs::read_to_string(clone.path().join("long.txt")).unwrap(),
            "1\n2\n3\n4\nfive\n6\n7\n8\n9\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_name_git_lists_keeps_its_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let raw: &[u8] = b"bad\xff.txt";
        let names = status_paths(b"? bad\xff.txt\0? ok.txt\0");
        assert_eq!(names.len(), 2);
        assert_eq!(names[0].0.as_os_str().as_bytes(), raw);
        assert_eq!(names[1], (PathBuf::from("ok.txt"), Listed::Untracked));
    }

    #[test]
    fn every_kind_of_status_entry_gives_its_path() {
        let z = |s: &str| s.replace('|', "\0");
        let status = z("# branch.oid abc|# branch.head main|\
            1 .M N... 100644 100644 100644 h1 h1 a b.txt|\
            2 R. N... 100644 100644 100644 h1 h1 R100 new name.txt|old name.txt|\
            u UU N... 100644 100644 100644 100644 h1 h2 h3 c.txt|\
            ? d e.txt|");
        assert_eq!(
            status_paths(status.as_bytes()),
            [
                (PathBuf::from("a b.txt"), Listed::Tracked),
                (PathBuf::from("new name.txt"), Listed::Tracked),
                (PathBuf::from("c.txt"), Listed::Unmerged),
                (PathBuf::from("d e.txt"), Listed::Untracked),
            ]
        );
    }

    /// Where the file system takes a name that is not UTF-8 (Linux; not
    /// APFS), the untracked file is listed under its own name.
    #[cfg(unix)]
    #[test]
    fn an_untracked_name_that_is_not_utf8_is_listed_as_it_is() {
        use std::os::unix::ffi::OsStrExt;
        let dir = repo();
        let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
        if fs::write(dir.path().join(name), "x").is_err() {
            return;
        }
        let c = capture(dir.path()).unwrap();
        assert_eq!(c.untracked, [(PathBuf::from(name), 1)]);
    }

    #[test]
    fn user_diff_config_does_not_break_the_patch() {
        let dir = repo();
        let p = dir.path();
        run(p, &["config", "diff.noprefix", "true"]);
        run(p, &["config", "color.ui", "always"]);
        fs::write(p.join("a.txt"), "changed\n").unwrap();
        let c = capture(p).unwrap();
        let patch = patch(&c);
        assert!(!String::from_utf8_lossy(&patch).contains('\x1b'));
        let clone = tempfile::tempdir().unwrap();
        run(clone.path(), &["clone", "-q", p.to_str().unwrap(), "."]);
        apply(clone.path(), &patch);
        assert_eq!(
            fs::read_to_string(clone.path().join("a.txt")).unwrap(),
            "changed\n"
        );
    }

    #[test]
    fn capture_from_a_subdirectory_uses_the_repo_root() {
        let dir = repo();
        let p = dir.path();
        fs::create_dir(p.join("sub")).unwrap();
        fs::write(p.join("sub/n.txt"), "n").unwrap();
        let c = capture(&p.join("sub")).unwrap();
        assert_eq!(c.root.canonicalize().unwrap(), p.canonicalize().unwrap());
        assert_eq!(c.untracked, [(PathBuf::from("sub/n.txt"), 1)]);
    }

    #[test]
    fn refuses_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "not inside a git repository"
        );
    }
}
