//! Deciding whether a newer `visdom` is published, and how to update to it.
//! The decision code is pure; fetching the published version and its small
//! on-disk cache sit at the end.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// A strict `major.minor.patch` version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Strict `x.y.z` after trimming whitespace. Pre-release and build
    /// suffixes, a leading `v` and any other shape give `None`.
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.trim().split('.');
        let mut next = || {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()
        };
        let version = Version {
            major: next()?,
            minor: next()?,
            patch: next()?,
        };
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The version of the running binary, or `None` when the crate version is not
/// a strict `x.y.z` (a pre-release build, say). Callers skip the check then.
pub fn running() -> Option<Version> {
    Version::parse(env!("CARGO_PKG_VERSION"))
}

/// How the running binary was installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Brew,
    Cargo,
    Unknown,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Channel::Brew => "brew",
            Channel::Cargo => "cargo",
            Channel::Unknown => "unknown",
        }
    }
}

/// The install channel. `exe` is the canonicalised running executable;
/// `forced` is `VISDOM_INSTALL_CHANNEL` ("brew" or "cargo"; anything else is
/// ignored) and wins over the path.
pub fn detect_channel(
    exe: &Path,
    cargo_home: Option<&Path>,
    home: &Path,
    forced: Option<&str>,
) -> Channel {
    match forced {
        Some("brew") => return Channel::Brew,
        Some("cargo") => return Channel::Cargo,
        _ => {}
    }
    if exe.components().any(|c| c.as_os_str() == "Cellar") {
        return Channel::Brew;
    }
    let Some(dir) = exe.parent() else {
        return Channel::Unknown;
    };
    let in_cargo_bin =
        cargo_home.is_some_and(|c| dir == c.join("bin")) || dir == home.join(".cargo").join("bin");
    if in_cargo_bin {
        Channel::Cargo
    } else {
        Channel::Unknown
    }
}

/// Where the running version stands against the published one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Current,
    Behind(Version),
    MajorBehind(Version),
}

/// A published version is only news when it is newer; a newer major is a
/// block.
pub fn standing(running: Version, published: Version) -> Standing {
    if published <= running {
        Standing::Current
    } else if published.major > running.major {
        Standing::MajorBehind(published)
    } else {
        Standing::Behind(published)
    }
}

/// The highest strict, non-yanked version among the lines of a crates.io
/// sparse-index body. Lines that are not JSON are skipped.
pub fn latest_in_index(body: &str) -> Option<Version> {
    body.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry.get("yanked").and_then(|y| y.as_bool()) != Some(true))
        .filter_map(|entry| Version::parse(entry.get("vers")?.as_str()?))
        .max()
}

/// The version of the first `version "…"` line of a Homebrew formula.
pub fn version_in_formula(body: &str) -> Option<Version> {
    body.lines().find_map(|line| {
        let quoted = line.trim().strip_prefix("version")?.trim_start();
        let quoted = quoted.strip_prefix('"')?;
        Version::parse(quoted.split_once('"')?.0)
    })
}

/// The program and arguments that update `visdom` through `channel`.
pub fn update_command(channel: Channel) -> Option<(&'static str, &'static [&'static str])> {
    match channel {
        Channel::Brew => Some(("brew", &["upgrade", "VirtusLab/visdom/visdom"])),
        Channel::Cargo => Some(("cargo", &["install", "visdom-cli"])),
        Channel::Unknown => None,
    }
}

/// The command as shown to the user.
pub fn update_hint(channel: Channel) -> &'static str {
    match channel {
        Channel::Brew => "brew upgrade VirtusLab/visdom/visdom",
        Channel::Cargo => "cargo install visdom-cli",
        Channel::Unknown => "brew upgrade VirtusLab/visdom/visdom, or cargo install visdom-cli",
    }
}

/// What to start after an update: for brew, the formula's stable
/// `<prefix>/opt/visdom/bin/visdom` instead of the versioned
/// `<prefix>/Cellar/visdom/<v>/bin/visdom` that the upgrade removes (not
/// `<prefix>/bin/visdom`, which is whatever is linked there); otherwise `exe`
/// itself.
pub fn relaunch_path(channel: Channel, exe: &Path) -> PathBuf {
    if channel == Channel::Brew {
        let mut prefix = PathBuf::new();
        for component in exe.components() {
            if component.as_os_str() == "Cellar" {
                return prefix.join("opt").join("visdom").join("bin").join("visdom");
            }
            prefix.push(component);
        }
    }
    exe.to_path_buf()
}

/// Set on the process started after an update; `main` removes it and skips
/// the check once.
pub const JUST_UPDATED_ENV: &str = "VISDOM_JUST_UPDATED";

/// A `[Y/n]` question: empty, "y" or "yes" (any case) is yes; "n" or "no" is
/// no; anything else asks again; the end of input is no.
pub fn ask_update(question: &str, input: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    loop {
        let _ = write!(out, "{question} ");
        let _ = out.flush();
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => {
                let _ = writeln!(out);
                return false;
            }
            Ok(_) => {}
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => return true,
            "n" | "no" => return false,
            _ => {}
        }
    }
}

/// Run the channel's update command with the terminal attached, its output
/// on stderr: stdout is the agent's. `Err`: the command could not start or
/// exited non-zero.
pub fn run_update(channel: Channel) -> Result<(), String> {
    let (program, args) = update_command(channel)
        .ok_or_else(|| "no update command for this installation".to_string())?;
    let status = std::process::Command::new(program)
        .args(args)
        .stdout(std::io::stderr())
        .status()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(status.to_string())
    }
}

/// The version `<path> --version` reports (`visdom 1.4.0`).
pub fn installed_version(path: &Path) -> Option<Version> {
    let output = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Version::parse(
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .strip_prefix("visdom ")?,
    )
}

/// What `visdom` does after the check.
#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    /// Go on and start the agent.
    Launch,
    /// Start the updated binary at this path in place of this process.
    Relaunch(PathBuf),
    /// Stop: the version is too old to be used.
    Refuse,
}

/// Whom the gate may ask, and what `--yes` allows.
pub struct Asking {
    /// A terminal to ask on.
    pub interactive: bool,
    /// `--yes`: update without asking where nobody can be asked, for a
    /// major version only.
    pub yes: bool,
}

/// Everything the check does at launch besides fetching and replacing the
/// process: tells of a newer version on `out`, asks on `input`, runs
/// `update`, and reads the result back with `installed`.
#[allow(clippy::too_many_arguments)]
pub fn gate(
    standing: Standing,
    running: Version,
    channel: Channel,
    exe: &Path,
    asking: Asking,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    update: &mut dyn FnMut(Channel) -> Result<(), String>,
    installed: &dyn Fn(&Path) -> Option<Version>,
) -> Gate {
    let (new, major) = match standing {
        Standing::Current => return Gate::Launch,
        Standing::Behind(new) => (new, false),
        Standing::MajorBehind(new) => (new, true),
    };
    let hint = update_hint(channel);
    if major {
        let _ = writeln!(
            out,
            "visdom: version {new} is available (you have {running}); this version can no \
             longer be used"
        );
    } else {
        let _ = writeln!(
            out,
            "visdom: version {new} is available (you have {running})"
        );
    }
    let wanted = if channel == Channel::Unknown {
        false
    } else if asking.interactive {
        ask_update(&format!("Update now with `{hint}`? [Y/n]"), input, out)
    } else {
        // A script must not start compiling on every minor release.
        major && asking.yes
    };
    let asked = channel != Channel::Unknown && asking.interactive;
    if !wanted && !asked {
        let _ = writeln!(out, "  Update with: {hint}");
    }
    if wanted {
        let updated = update(channel);
        if let Err(why) = &updated {
            let _ = writeln!(out, "visdom: the update failed: {why}");
        }
        let path = relaunch_path(channel, exe);
        let now_installed = installed(&path);
        // Past a major block only onto the new major: a newer minor of the
        // old one (a stale tap, say) is still too old to be used.
        let usable = |version: Version| {
            version > running
                && !(major && matches!(self::standing(version, new), Standing::MajorBehind(_)))
        };
        match now_installed {
            Some(version) if usable(version) => return Gate::Relaunch(path),
            _ if updated.is_ok() => {
                let _ = writeln!(
                    out,
                    "visdom: the update did not change the installed version ({})",
                    now_installed.unwrap_or(running)
                );
                // `brew upgrade` on a stale tap (auto-update off) succeeds
                // and installs nothing new.
                if channel == Channel::Brew {
                    let _ = writeln!(out, "  Run `brew update` first, then try again");
                }
            }
            _ => {}
        }
    }
    if major {
        let _ = writeln!(out, "visdom: the agent is not started: update visdom first");
        Gate::Refuse
    } else {
        Gate::Launch
    }
}

/// Set to a non-empty value to turn the update check off.
pub const NO_CHECK_ENV: &str = "VISDOM_NO_UPDATE_CHECK";

/// How long a fetched version is trusted.
pub const CACHE_TTL_SECS: i64 = 6 * 60 * 60;

/// How long a failed lookup is remembered: no new request until then.
pub const FAILURE_TTL_SECS: i64 = 60 * 60;

const DEFAULT_INDEX_URL: &str = "https://index.crates.io/vi/sd/visdom-cli";
const DEFAULT_FORMULA_URL: &str =
    "https://raw.githubusercontent.com/VirtusLab/homebrew-visdom/HEAD/Formula/visdom.rb";

/// Whether the check is turned off (`get` reads an environment variable).
pub fn check_disabled(get: impl Fn(&str) -> Option<String>) -> bool {
    get(NO_CHECK_ENV).is_some_and(|v| !v.trim().is_empty())
}

/// Where the last answer is kept, beside `config.toml`.
pub fn cache_path_in(config_root: &Path) -> PathBuf {
    config_root.join("visdom").join("update-check.json")
}

/// Where the published version is read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sources {
    /// The crates.io sparse-index entry of `visdom-cli`.
    pub index_url: String,
    /// The Homebrew formula.
    pub formula_url: String,
}

impl Sources {
    /// The public sources; `VISDOM_UPDATE_INDEX_URL` and
    /// `VISDOM_UPDATE_FORMULA_URL` override them (tests).
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Sources {
        let pick = |name: &str, default: &str| {
            get(name)
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        Sources {
            index_url: pick("VISDOM_UPDATE_INDEX_URL", DEFAULT_INDEX_URL),
            formula_url: pick("VISDOM_UPDATE_FORMULA_URL", DEFAULT_FORMULA_URL),
        }
    }
}

/// The client for version lookups: 2 s for the whole request.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .user_agent(concat!("visdom-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// The version published in `channel`, from the cache when it is fresh, else
/// fetched and cached. `None` on any failure; a failure is remembered for
/// [`FAILURE_TTL_SECS`], and answers `None` without a request until then.
pub async fn published(
    http: &reqwest::Client,
    channel: Channel,
    sources: &Sources,
    cache: &Path,
    now: i64,
) -> Option<Version> {
    match read_cache(cache, channel, now) {
        Some(Cached::Version(version)) => return Some(version),
        Some(Cached::Failed) => return None,
        None => {}
    }
    match fetch(http, channel, sources).await {
        Some(version) => {
            write_cache(cache, channel, version, now);
            Some(version)
        }
        None => {
            write_failure(cache, channel, now);
            None
        }
    }
}

/// A usable cache entry.
enum Cached {
    Version(Version),
    Failed,
}

/// Drop the cached answer, e.g. after an update. Best effort.
pub fn forget_cache(cache: &Path) {
    let _ = std::fs::remove_file(cache);
}

async fn fetch(http: &reqwest::Client, channel: Channel, sources: &Sources) -> Option<Version> {
    let url = match channel {
        Channel::Brew => &sources.formula_url,
        Channel::Cargo | Channel::Unknown => &sources.index_url,
    };
    let response = http.get(url).send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let body = response.text().await.ok()?;
    match channel {
        Channel::Brew => version_in_formula(&body),
        Channel::Cargo | Channel::Unknown => latest_in_index(&body),
    }
}

fn read_cache(cache: &Path, channel: Channel, now: i64) -> Option<Cached> {
    let entry: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cache).ok()?).ok()?;
    if entry.get("channel")?.as_str()? != channel.name() {
        return None;
    }
    let fresh = |field: &str, ttl: i64| {
        let age = now.checked_sub(entry.get(field)?.as_i64()?)?;
        (0..ttl).contains(&age).then_some(())
    };
    if entry.get("failed_at").is_some() {
        return fresh("failed_at", FAILURE_TTL_SECS).map(|()| Cached::Failed);
    }
    fresh("checked_at", CACHE_TTL_SECS)?;
    Version::parse(entry.get("version")?.as_str()?).map(Cached::Version)
}

fn write_cache(cache: &Path, channel: Channel, version: Version, now: i64) {
    let entry = serde_json::json!({
        "channel": channel.name(),
        "version": version.to_string(),
        "checked_at": now,
    });
    let _ = write_atomically(cache, &entry.to_string());
}

fn write_failure(cache: &Path, channel: Channel, now: i64) {
    let entry = serde_json::json!({
        "channel": channel.name(),
        "failed_at": now,
    });
    let _ = write_atomically(cache, &entry.to_string());
}

fn write_atomically(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_strict_versions() {
        assert_eq!(
            Version::parse("1.4.0"),
            Some(Version {
                major: 1,
                minor: 4,
                patch: 0
            })
        );
        assert_eq!(
            Version::parse(" 10.0.3\n"),
            Some(Version {
                major: 10,
                minor: 0,
                patch: 3
            })
        );
        for bad in [
            "1.4",
            "1.4.0-rc.1",
            "1.4.0+b1",
            "v1.4.0",
            "1.4.0.1",
            "",
            "a.b.c",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn running_is_the_crate_version_when_strict() {
        assert_eq!(running(), Version::parse(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn standing_compares_numerically_and_by_major() {
        let v = |s| Version::parse(s).unwrap();
        assert_eq!(standing(v("1.4.0"), v("1.4.0")), Standing::Current);
        assert_eq!(standing(v("1.5.0"), v("1.4.9")), Standing::Current); // local is newer
        assert_eq!(standing(v("2.0.0"), v("1.9.9")), Standing::Current);
        assert_eq!(
            standing(v("1.9.0"), v("1.10.0")),
            Standing::Behind(v("1.10.0"))
        );
        assert_eq!(
            standing(v("1.4.0"), v("1.4.1")),
            Standing::Behind(v("1.4.1"))
        );
        assert_eq!(
            standing(v("1.99.99"), v("2.0.0")),
            Standing::MajorBehind(v("2.0.0"))
        );
    }

    #[test]
    fn channel_from_the_executable_path() {
        let home = Path::new("/home/u");
        let d = |exe: &str, cargo_home: Option<&str>, forced| {
            detect_channel(Path::new(exe), cargo_home.map(Path::new), home, forced)
        };
        assert_eq!(
            d("/opt/homebrew/Cellar/visdom/1.4.0/bin/visdom", None, None),
            Channel::Brew
        );
        assert_eq!(
            d(
                "/home/linuxbrew/.linuxbrew/Cellar/visdom/1.4.0/bin/visdom",
                None,
                None
            ),
            Channel::Brew
        );
        assert_eq!(d("/home/u/.cargo/bin/visdom", None, None), Channel::Cargo);
        assert_eq!(
            d("/data/cargo/bin/visdom", Some("/data/cargo"), None),
            Channel::Cargo
        );
        assert_eq!(d("/usr/local/bin/visdom", None, None), Channel::Unknown);
        assert_eq!(
            d("/home/u/.cargo/bin/sub/visdom", None, None),
            Channel::Unknown
        );
        assert_eq!(
            d("/usr/local/bin/visdom", None, Some("brew")),
            Channel::Brew
        );
        assert_eq!(
            d("/home/u/.cargo/bin/visdom", None, Some("nonsense")),
            Channel::Cargo
        );
    }

    #[test]
    fn index_takes_the_highest_stable_unyanked() {
        let body = "{\"vers\":\"1.3.0\",\"yanked\":false}\n{\"vers\":\"1.10.0\",\"yanked\":false}\n\
                    {\"vers\":\"3.0.0\",\"yanked\":true}\n{\"vers\":\"2.0.0-rc.1\",\"yanked\":false}\nnot json\n\
                    {\"vers\":\"1.9.0\",\"yanked\":false}\n";
        assert_eq!(latest_in_index(body), Version::parse("1.10.0"));
        assert_eq!(latest_in_index(""), None);
        assert_eq!(latest_in_index("<html>"), None);
    }

    #[test]
    fn formula_version_line() {
        let body =
            "class Visdom < Formula\n  desc \"x\"\n  version \"1.4.0\"\n  url \"…/v0.29.11/…\"\n";
        assert_eq!(version_in_formula(body), Version::parse("1.4.0"));
        assert_eq!(version_in_formula("class Visdom < Formula\nend\n"), None);
    }

    #[test]
    fn commands_and_relaunch() {
        assert_eq!(
            update_command(Channel::Brew),
            Some(("brew", &["upgrade", "VirtusLab/visdom/visdom"][..]))
        );
        assert_eq!(
            update_command(Channel::Cargo),
            Some(("cargo", &["install", "visdom-cli"][..]))
        );
        assert_eq!(update_command(Channel::Unknown), None);
        assert_eq!(
            update_hint(Channel::Unknown),
            "brew upgrade VirtusLab/visdom/visdom, or cargo install visdom-cli"
        );
        assert_eq!(
            relaunch_path(
                Channel::Brew,
                Path::new("/opt/homebrew/Cellar/visdom/1.3.0/bin/visdom")
            ),
            PathBuf::from("/opt/homebrew/opt/visdom/bin/visdom")
        );
        assert_eq!(
            relaunch_path(Channel::Brew, Path::new("/tmp/visdom")),
            PathBuf::from("/tmp/visdom")
        );
        assert_eq!(
            relaunch_path(Channel::Cargo, Path::new("/home/u/.cargo/bin/visdom")),
            PathBuf::from("/home/u/.cargo/bin/visdom")
        );
    }

    use crate::test_http::MockServer;

    const INDEX_BODY: &str =
        "{\"vers\":\"1.9.0\",\"yanked\":false}\n{\"vers\":\"1.10.0\",\"yanked\":false}\n";
    const FORMULA_BODY: &str = "class Visdom < Formula\n  version \"1.4.0\"\nend\n";

    fn sources(server: &MockServer) -> Sources {
        Sources {
            index_url: format!("{}/index", server.url),
            formula_url: format!("{}/formula", server.url),
        }
    }

    fn server() -> MockServer {
        MockServer::start(&[
            ("GET /index", 200, INDEX_BODY),
            ("GET /formula", 200, FORMULA_BODY),
        ])
    }

    fn v(s: &str) -> Option<Version> {
        Version::parse(s)
    }

    #[tokio::test]
    async fn cargo_and_unknown_read_the_index_brew_reads_the_formula() {
        let server = server();
        let s = sources(&server);
        let dir = tempfile::TempDir::new().unwrap();
        let http = http_client();
        let at = |name: &str| dir.path().join(name);
        assert_eq!(
            published(&http, Channel::Cargo, &s, &at("a"), 1000).await,
            v("1.10.0")
        );
        assert_eq!(
            published(&http, Channel::Unknown, &s, &at("b"), 1000).await,
            v("1.10.0")
        );
        assert_eq!(
            published(&http, Channel::Brew, &s, &at("c"), 1000).await,
            v("1.4.0")
        );
    }

    #[tokio::test]
    async fn a_fresh_cache_answers_without_a_request() {
        let server = server();
        let s = sources(&server);
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let http = http_client();
        let first = published(&http, Channel::Cargo, &s, &cache, 1000).await;
        let second = published(&http, Channel::Cargo, &s, &cache, 1000 + CACHE_TTL_SECS - 1).await;
        assert_eq!(first, v("1.10.0"));
        assert_eq!(second, first);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_stale_cache_is_refetched() {
        let server = server();
        let s = sources(&server);
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let http = http_client();
        published(&http, Channel::Cargo, &s, &cache, 1000).await;
        let again = published(&http, Channel::Cargo, &s, &cache, 1000 + CACHE_TTL_SECS).await;
        assert_eq!(again, v("1.10.0"));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_cache_for_another_channel_is_not_used() {
        let server = server();
        let s = sources(&server);
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let http = http_client();
        published(&http, Channel::Cargo, &s, &cache, 1000).await;
        let brew = published(&http, Channel::Brew, &s, &cache, 1001).await;
        assert_eq!(brew, v("1.4.0"));
        assert_eq!(server.routes(), ["GET /index", "GET /formula"]);
    }

    #[tokio::test]
    async fn a_corrupt_or_future_cache_is_ignored() {
        let server = server();
        let s = sources(&server);
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let http = http_client();
        std::fs::write(&cache, "not json").unwrap();
        assert_eq!(
            published(&http, Channel::Cargo, &s, &cache, 1000).await,
            v("1.10.0")
        );
        std::fs::write(
            &cache,
            r#"{"channel":"cargo","version":"9.9.9","checked_at":1100}"#,
        )
        .unwrap();
        assert_eq!(
            published(&http, Channel::Cargo, &s, &cache, 1000).await,
            v("1.10.0")
        );
        assert_eq!(server.requests().len(), 2);
    }

    fn remembered_failure(cache: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(cache).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn failures_give_none_and_are_remembered() {
        let server =
            MockServer::start(&[("GET /index", 500, "boom"), ("GET /formula", 200, "<html>")]);
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| dir.path().join(name);
        let mut s = sources(&server);
        assert_eq!(
            published(&http, Channel::Cargo, &s, &at("a"), 1000).await,
            None
        );
        assert_eq!(
            published(&http, Channel::Brew, &s, &at("b"), 1000).await,
            None
        );
        s.index_url = "http://127.0.0.1:1".to_string();
        assert_eq!(
            published(&http, Channel::Cargo, &s, &at("c"), 1000).await,
            None
        );
        for (name, channel) in [("a", "cargo"), ("b", "brew"), ("c", "cargo")] {
            assert_eq!(
                remembered_failure(&at(name)),
                serde_json::json!({"channel": channel, "failed_at": 1000}),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_remembered_failure_answers_without_a_request() {
        let server = MockServer::start(&[("GET /index", 500, "boom")]);
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let s = sources(&server);
        published(&http, Channel::Cargo, &s, &cache, 1000).await;
        let again = published(
            &http,
            Channel::Cargo,
            &s,
            &cache,
            1000 + FAILURE_TTL_SECS - 1,
        )
        .await;
        assert_eq!(again, None);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_remembered_failure_is_retried_after_an_hour() {
        let server =
            MockServer::start(&[("GET /index", 500, "boom"), ("GET /index", 200, INDEX_BODY)]);
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let s = sources(&server);
        published(&http, Channel::Cargo, &s, &cache, 1000).await;
        let retried = published(&http, Channel::Cargo, &s, &cache, 1000 + FAILURE_TTL_SECS).await;
        assert_eq!(retried, v("1.10.0"));
        // The success replaced the failure.
        let kept = published(&http, Channel::Cargo, &s, &cache, 1001 + FAILURE_TTL_SECS).await;
        assert_eq!(kept, v("1.10.0"));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_failure_remembered_for_another_channel_is_ignored() {
        let server = server();
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, r#"{"channel":"brew","failed_at":1000}"#).unwrap();
        assert_eq!(
            published(&http, Channel::Cargo, &sources(&server), &cache, 1001).await,
            v("1.10.0")
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_failure_remembered_in_the_future_is_ignored() {
        let server = server();
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, r#"{"channel":"cargo","failed_at":1100}"#).unwrap();
        assert_eq!(
            published(&http, Channel::Cargo, &sources(&server), &cache, 1000).await,
            v("1.10.0")
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn check_disabled_reads_a_non_empty_value() {
        let env = |value: Option<&'static str>| move |_: &str| value.map(String::from);
        assert!(check_disabled(env(Some("1"))));
        assert!(!check_disabled(env(Some(""))));
        assert!(!check_disabled(env(Some("  "))));
        assert!(!check_disabled(env(None)));
    }

    #[test]
    fn sources_default_and_override() {
        let none = Sources::from_env(|_| None);
        assert_eq!(none.index_url, DEFAULT_INDEX_URL);
        assert_eq!(none.formula_url, DEFAULT_FORMULA_URL);
        let set = Sources::from_env(|k| {
            (k == "VISDOM_UPDATE_INDEX_URL").then(|| "http://x/i".to_string())
        });
        assert_eq!(set.index_url, "http://x/i");
        assert_eq!(set.formula_url, DEFAULT_FORMULA_URL);
    }

    fn ask(input: &str) -> (bool, String) {
        let mut out = Vec::new();
        let answer = ask_update("Update?", &mut input.as_bytes(), &mut out);
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn ask_update_defaults_to_yes() {
        for input in ["\n", "y\n", "YES\n", " yes \n"] {
            assert!(ask(input).0, "{input:?}");
        }
        for input in ["n\n", "No\n", ""] {
            assert!(!ask(input).0, "{input:?}");
        }
    }

    #[test]
    fn ask_update_asks_again_on_anything_else() {
        let (answer, out) = ask("maybe\nn\n");
        assert!(!answer);
        assert_eq!(out.matches("Update?").count(), 2, "{out}");
    }

    const RUNNING: &str = "1.4.0";
    const NOT_STARTED: &str = "visdom: the agent is not started: update visdom first";

    fn ver(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    struct Gated {
        gate: Gate,
        out: String,
        updates: Vec<Channel>,
    }

    /// The gate with a running 1.4.0 at `exe`; `update` answers `result`
    /// and the installed binary then reports `installed`.
    fn run_gate(
        standing: Standing,
        channel: Channel,
        exe: &str,
        (interactive, yes): (bool, bool),
        input: &[u8],
        result: Result<(), String>,
        installed: Option<&str>,
    ) -> Gated {
        let mut out = Vec::new();
        let mut updates = Vec::new();
        let mut update = |channel| {
            updates.push(channel);
            result.clone()
        };
        let installed = |_: &Path| installed.map(ver);
        let mut input = input;
        let gate = gate(
            standing,
            ver(RUNNING),
            channel,
            Path::new(exe),
            Asking { interactive, yes },
            &mut input,
            &mut out,
            &mut update,
            &installed,
        );
        Gated {
            gate,
            out: String::from_utf8(out).unwrap(),
            updates,
        }
    }

    const EXE: &str = "/home/u/.cargo/bin/visdom";
    const CELLAR_EXE: &str = "/opt/homebrew/Cellar/visdom/1.4.0/bin/visdom";
    const ASK_BREW: &str = "Update now with `brew upgrade VirtusLab/visdom/visdom`? [Y/n]";
    const MINOR_LINE: &str = "visdom: version 1.5.0 is available (you have 1.4.0)";
    const MAJOR_LINE: &str =
        "visdom: version 2.0.0 is available (you have 1.4.0); this version can no longer be used";

    fn behind() -> Standing {
        Standing::Behind(ver("1.5.0"))
    }

    fn major() -> Standing {
        Standing::MajorBehind(ver("2.0.0"))
    }

    #[test]
    fn current_prints_nothing() {
        let run = run_gate(
            Standing::Current,
            Channel::Brew,
            CELLAR_EXE,
            (true, true),
            b"y\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Launch);
        assert_eq!(run.out, "");
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_minor_on_an_unknown_channel_is_announced_with_the_hint() {
        let run = run_gate(
            behind(),
            Channel::Unknown,
            "/usr/local/bin/visdom",
            (true, true),
            b"y\n",
            Ok(()),
            Some("1.5.0"),
        );
        assert_eq!(run.gate, Gate::Launch);
        assert_eq!(
            run.out,
            format!(
                "{MINOR_LINE}\n  Update with: brew upgrade VirtusLab/visdom/visdom, or cargo \
                 install visdom-cli\n"
            )
        );
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_minor_without_a_terminal_is_announced_even_with_yes() {
        let run = run_gate(
            behind(),
            Channel::Cargo,
            EXE,
            (false, true),
            b"y\n",
            Ok(()),
            Some("1.5.0"),
        );
        assert_eq!(run.gate, Gate::Launch);
        assert_eq!(
            run.out,
            format!("{MINOR_LINE}\n  Update with: cargo install visdom-cli\n")
        );
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_minor_on_a_terminal_is_offered_and_no_launches() {
        let run = run_gate(
            behind(),
            Channel::Brew,
            CELLAR_EXE,
            (true, false),
            b"n\n",
            Ok(()),
            Some("1.5.0"),
        );
        assert_eq!(run.gate, Gate::Launch);
        assert_eq!(run.out.lines().next(), Some(MINOR_LINE));
        assert!(run.out.contains(ASK_BREW), "{}", run.out);
        assert!(!run.out.contains("Update with:"), "{}", run.out);
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_minor_on_a_terminal_answered_yes_updates_and_relaunches() {
        let run = run_gate(
            behind(),
            Channel::Cargo,
            EXE,
            (true, false),
            b"\n",
            Ok(()),
            Some("1.5.0"),
        );
        assert_eq!(run.gate, Gate::Relaunch(PathBuf::from(EXE)));
        assert!(
            run.out
                .contains("Update now with `cargo install visdom-cli`? [Y/n]"),
            "{}",
            run.out
        );
        assert_eq!(run.updates, [Channel::Cargo]);
    }

    #[test]
    fn a_major_on_an_unknown_channel_refuses_without_asking() {
        let run = run_gate(
            major(),
            Channel::Unknown,
            "/usr/local/bin/visdom",
            (true, true),
            b"y\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert_eq!(
            run.out,
            format!(
                "{MAJOR_LINE}\n  Update with: brew upgrade VirtusLab/visdom/visdom, or cargo \
                 install visdom-cli\n{NOT_STARTED}\n"
            )
        );
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_major_on_a_terminal_answered_no_refuses() {
        let run = run_gate(
            major(),
            Channel::Brew,
            CELLAR_EXE,
            (true, false),
            b"no\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert_eq!(run.out.lines().next(), Some(MAJOR_LINE));
        assert!(run.out.contains(ASK_BREW), "{}", run.out);
        assert!(
            run.out.ends_with(&format!("{NOT_STARTED}\n")),
            "{}",
            run.out
        );
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_major_on_a_terminal_answered_yes_updates() {
        let run = run_gate(
            major(),
            Channel::Cargo,
            EXE,
            (true, false),
            b"y\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Relaunch(PathBuf::from(EXE)));
        assert_eq!(run.updates, [Channel::Cargo]);
        assert!(!run.out.contains(NOT_STARTED), "{}", run.out);
    }

    #[test]
    fn a_major_without_a_terminal_updates_with_yes() {
        let run = run_gate(
            major(),
            Channel::Cargo,
            EXE,
            (false, true),
            b"",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Relaunch(PathBuf::from(EXE)));
        assert_eq!(run.updates, [Channel::Cargo]);
        assert!(!run.out.contains("[Y/n]"), "{}", run.out);
    }

    #[test]
    fn a_major_without_a_terminal_or_yes_refuses_with_the_hint() {
        let run = run_gate(
            major(),
            Channel::Brew,
            CELLAR_EXE,
            (false, false),
            b"y\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert_eq!(
            run.out,
            format!(
                "{MAJOR_LINE}\n  Update with: brew upgrade VirtusLab/visdom/visdom\n{NOT_STARTED}\n"
            )
        );
        assert!(run.updates.is_empty());
    }

    #[test]
    fn a_minor_update_that_fails_still_launches() {
        let run = run_gate(
            behind(),
            Channel::Cargo,
            EXE,
            (true, false),
            b"y\n",
            Err("exit status 1".to_string()),
            Some(RUNNING),
        );
        assert_eq!(run.gate, Gate::Launch);
        assert!(
            run.out
                .contains("visdom: the update failed: exit status 1\n"),
            "{}",
            run.out
        );
        assert!(!run.out.contains("did not change"), "{}", run.out);
        assert!(!run.out.contains(NOT_STARTED), "{}", run.out);
    }

    #[test]
    fn a_major_update_that_changes_nothing_refuses() {
        let run = run_gate(
            major(),
            Channel::Cargo,
            EXE,
            (true, false),
            b"y\n",
            Ok(()),
            Some(RUNNING),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert!(
            run.out
                .contains("visdom: the update did not change the installed version (1.4.0)\n"),
            "{}",
            run.out
        );
        assert!(
            run.out.ends_with(&format!("{NOT_STARTED}\n")),
            "{}",
            run.out
        );
        assert!(!run.out.contains("brew update"), "{}", run.out);
    }

    #[test]
    fn a_brew_update_that_changes_nothing_suggests_brew_update() {
        let run = run_gate(
            major(),
            Channel::Brew,
            CELLAR_EXE,
            (true, false),
            b"y\n",
            Ok(()),
            Some(RUNNING),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert!(
            run.out.contains(
                "visdom: the update did not change the installed version (1.4.0)\n  Run \
                 `brew update` first, then try again\n"
            ),
            "{}",
            run.out
        );
    }

    #[test]
    fn a_major_update_that_stays_on_the_old_major_refuses() {
        let run = run_gate(
            major(),
            Channel::Brew,
            CELLAR_EXE,
            (true, false),
            b"y\n",
            Ok(()),
            Some("1.5.0"),
        );
        assert_eq!(run.gate, Gate::Refuse);
        assert!(
            run.out
                .contains("visdom: the update did not change the installed version (1.5.0)\n"),
            "{}",
            run.out
        );
        assert!(
            run.out.ends_with(&format!("{NOT_STARTED}\n")),
            "{}",
            run.out
        );
    }

    #[test]
    fn a_successful_update_relaunches_from_the_brew_prefix() {
        let run = run_gate(
            major(),
            Channel::Brew,
            CELLAR_EXE,
            (true, false),
            b"y\n",
            Ok(()),
            Some("2.0.0"),
        );
        assert_eq!(
            run.gate,
            Gate::Relaunch(PathBuf::from("/opt/homebrew/opt/visdom/bin/visdom"))
        );
        assert_eq!(run.updates, [Channel::Brew]);
    }

    #[cfg(unix)]
    #[test]
    fn installed_version_reads_the_version_line() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let good = script("good", "[ \"$1\" = --version ] && echo 'visdom 2.1.0'");
        let failing = script("failing", "echo 'visdom 2.1.0'; exit 1");
        let other = script("other", "echo 'nonsense'");
        assert_eq!(installed_version(&good), Version::parse("2.1.0"));
        assert_eq!(installed_version(&failing), None);
        assert_eq!(installed_version(&other), None);
        assert_eq!(installed_version(&dir.path().join("missing")), None);
    }
}
