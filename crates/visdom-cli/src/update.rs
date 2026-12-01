//! Deciding whether a newer `visdom` is published, and how to update to it.
//! Pure functions only: fetching and caching live elsewhere.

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
}
