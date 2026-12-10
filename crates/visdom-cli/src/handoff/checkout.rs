//! Reads the state of the developer's git checkout. Only reads: nothing is
//! written to the repo, its refs or its remote.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct Checkout {
    pub root: PathBuf,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
    pub head: String,
    /// The branch's remote URL, without any password or token it embeds (see
    /// `strip_userinfo`).
    pub remote_url: Option<String>,
    pub upstream: Option<String>,
    pub ahead: Option<u32>,
    /// Tracked files that differ from HEAD (staged or not).
    pub changed: Vec<String>,
    /// `git diff --binary HEAD`, when not empty.
    pub patch: Option<Vec<u8>>,
    /// Untracked, non-ignored files: path relative to `root`, size in bytes.
    pub untracked: Vec<(PathBuf, u64)>,
}

/// Runs git in `dir` without refreshing the index; `Err` when it cannot run or
/// exits non-zero.
pub(super) fn git_run<A: AsRef<OsStr>>(dir: &Path, args: &[A]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.first()
                .map_or("".into(), |a| a.as_ref().to_string_lossy()),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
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

/// A remote URL without the credentials it may embed, which would otherwise be
/// printed, uploaded in the manifest and planted in the pod's `.git/config`:
/// `http(s)://` loses user and password, `ssh://` keeps the user and loses the
/// password. Anything else (scp-style `user@host:path`, local paths) is
/// unchanged.
pub fn strip_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let keep_user = match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => false,
        "ssh" => true,
        _ => return url.to_string(),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let (userinfo, host) = (&authority[..at], &authority[at + 1..]);
    let user = userinfo.split(':').next().unwrap_or_default();
    if keep_user && !user.is_empty() {
        format!("{scheme}://{user}@{host}{path}")
    } else {
        format!("{scheme}://{host}{path}")
    }
}

/// Reads the checkout `cwd` is in. Refuses a repository with no commits, with
/// submodules or with Git LFS: a remote session could not rebuild them.
pub fn capture(cwd: &Path) -> Result<Checkout, String> {
    let root =
        git_text(cwd, &["rev-parse", "--show-toplevel"]).ok_or("not inside a git repository")?;
    let root = PathBuf::from(root);
    let head = git_text(&root, &["rev-parse", "--verify", "-q", "HEAD"])
        .ok_or("this repository has no commits yet")?;
    if root.join(".gitmodules").exists() {
        return Err(
            "this repository uses submodules, which visdom cannot carry to a remote session".into(),
        );
    }
    if std::fs::read_to_string(root.join(".gitattributes")).is_ok_and(|a| a.contains("filter=lfs"))
    {
        return Err(
            "this repository uses Git LFS, which visdom cannot carry to a remote session".into(),
        );
    }
    let branch = git_text(&root, &["symbolic-ref", "--short", "-q", "HEAD"]);
    let upstream = git_text(
        &root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    );
    let ahead = upstream
        .as_ref()
        .and_then(|_| git_text(&root, &["rev-list", "--count", "@{u}..HEAD"]))
        .and_then(|n| n.parse().ok());
    let remote = branch
        .as_ref()
        .and_then(|b| git_text(&root, &["config", &format!("branch.{b}.remote")]))
        .or_else(|| {
            git_text(&root, &["remote", "get-url", "origin"]).map(|_| "origin".to_string())
        });
    let remote_url = remote
        .and_then(|r| git_text(&root, &["remote", "get-url", &r]))
        .map(|u| strip_userinfo(&u));
    // Fixed prefixes and no color/external/textconv, so user config cannot
    // change what `git apply` must read.
    let diff = [
        "diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let patch = git_run(&root, &[&diff[..], &["--binary", "HEAD"]].concat())?;
    let patch = (!patch.is_empty()).then_some(patch);
    let changed = split_z(&git_run(
        &root,
        &[&diff[..], &["--name-only", "-z", "HEAD"]].concat(),
    )?);
    let untracked = split_z(&git_run(
        &root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?)
    .into_iter()
    .map(|name| {
        let size = std::fs::symlink_metadata(root.join(&name))
            .map(|m| m.len())
            .unwrap_or(0);
        (PathBuf::from(name), size)
    })
    .collect();
    Ok(Checkout {
        root,
        branch,
        head,
        remote_url,
        upstream,
        ahead,
        changed,
        patch,
        untracked,
    })
}

#[cfg(test)]
pub(super) mod tests {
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
        assert!(c.patch.is_some());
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
    fn strip_userinfo_drops_credentials() {
        for (url, want) in [
            (
                "https://dev:ghp_x@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            (
                "https://ghp_x@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("http://u:p@host:8080/r?x=1", "http://host:8080/r?x=1"),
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
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("user:pw@host:o/r.git", "user:pw@host:o/r.git"),
            ("git://u@host/r.git", "git://u@host/r.git"),
            ("/srv/repos/r.git", "/srv/repos/r.git"),
        ] {
            assert_eq!(strip_userinfo(url), want, "{url}");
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
    fn detached_head_has_no_branch() {
        let dir = repo();
        run(dir.path(), &["checkout", "-q", "--detach"]);
        let c = capture(dir.path()).unwrap();
        assert_eq!(c.branch, None);
        assert_eq!(c.patch, None);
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

    #[test]
    fn refuses_lfs() {
        let dir = repo();
        fs::write(
            dir.path().join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        assert_eq!(
            capture(dir.path()).unwrap_err(),
            "this repository uses Git LFS, which visdom cannot carry to a remote session"
        );
    }

    #[test]
    fn user_diff_config_does_not_break_the_patch() {
        let dir = repo();
        let p = dir.path();
        run(p, &["config", "diff.noprefix", "true"]);
        run(p, &["config", "color.ui", "always"]);
        fs::write(p.join("a.txt"), "changed\n").unwrap();
        let c = capture(p).unwrap();
        let patch = c.patch.unwrap();
        assert!(!String::from_utf8_lossy(&patch).contains('\x1b'));
        let clone = tempfile::tempdir().unwrap();
        run(clone.path(), &["clone", "-q", p.to_str().unwrap(), "."]);
        let mut apply = Command::new("git")
            .arg("-C")
            .arg(clone.path())
            .args(["apply", "-"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(apply.stdin.as_mut().unwrap(), &patch).unwrap();
        assert!(apply.wait().unwrap().success());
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
