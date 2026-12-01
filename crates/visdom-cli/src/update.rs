//! Deciding whether a newer `visdom` is published, and how to update to it.
//! The decision code is pure; fetching the published version and its small
//! on-disk cache sit at the end.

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

/// What to start after an update: for brew, the stable `<prefix>/bin/visdom`
/// instead of the versioned `<prefix>/Cellar/visdom/<v>/bin/visdom` that the
/// upgrade removes; otherwise `exe` itself.
pub fn relaunch_path(channel: Channel, exe: &Path) -> PathBuf {
    if channel == Channel::Brew {
        let mut prefix = PathBuf::new();
        for component in exe.components() {
            if component.as_os_str() == "Cellar" {
                return prefix.join("bin").join("visdom");
            }
            prefix.push(component);
        }
    }
    exe.to_path_buf()
}

/// Set to a non-empty value to turn the update check off.
pub const NO_CHECK_ENV: &str = "VISDOM_NO_UPDATE_CHECK";

/// How long a fetched version is trusted.
pub const CACHE_TTL_SECS: i64 = 6 * 60 * 60;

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
/// fetched and cached. `None` on any failure.
pub async fn published(
    http: &reqwest::Client,
    channel: Channel,
    sources: &Sources,
    cache: &Path,
    now: i64,
) -> Option<Version> {
    if let Some(version) = read_cache(cache, channel, now) {
        return Some(version);
    }
    let version = fetch(http, channel, sources).await?;
    write_cache(cache, channel, version, now);
    Some(version)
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

fn read_cache(cache: &Path, channel: Channel, now: i64) -> Option<Version> {
    let entry: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(cache).ok()?).ok()?;
    if entry.get("channel")?.as_str()? != channel.name() {
        return None;
    }
    let age = now.checked_sub(entry.get("checked_at")?.as_i64()?)?;
    if !(0..CACHE_TTL_SECS).contains(&age) {
        return None;
    }
    Version::parse(entry.get("version")?.as_str()?)
}

fn write_cache(cache: &Path, channel: Channel, version: Version, now: i64) {
    let entry = serde_json::json!({
        "channel": channel.name(),
        "version": version.to_string(),
        "checked_at": now,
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
            PathBuf::from("/opt/homebrew/bin/visdom")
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

    #[tokio::test]
    async fn failures_give_none_and_cache_nothing() {
        let server =
            MockServer::start(&[("GET /index", 500, "boom"), ("GET /formula", 200, "<html>")]);
        let http = http_client();
        let dir = tempfile::TempDir::new().unwrap();
        let cache = cache_path_in(dir.path());
        let mut s = sources(&server);
        assert_eq!(
            published(&http, Channel::Cargo, &s, &cache, 1000).await,
            None
        );
        assert_eq!(
            published(&http, Channel::Brew, &s, &cache, 1000).await,
            None
        );
        s.index_url = "http://127.0.0.1:1".to_string();
        assert_eq!(
            published(&http, Channel::Cargo, &s, &cache, 1000).await,
            None
        );
        assert!(!cache.exists());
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
}
