//! A throw-away home directory and git repository for running the built
//! `visdom` binary without touching the developer's own.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// The library's own test server, shared with these tests.
#[path = "../../src/test_http.rs"]
pub mod http;

pub mod handoff;

/// The subscription token [`Sandbox::fake_claude_code`] sends for its
/// claude.ai login: shaped like Claude Code's OAuth tokens.
pub const FAKE_LOGIN_TOKEN: &str = "sk-ant-oat01-fake-login";

/// What the stand-ins for Claude Code answer to `auth status` unless
/// `FAKE_CLAUDE_AUTH_STATUS` gives another answer: signed in with a
/// claude.ai subscription, as Claude Code 2.1.332 prints it.
pub const SUBSCRIPTION_LOGIN: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"team"}"#;

/// What Claude Code 2.1.332 answers to `auth status` when a key helper in
/// the user's settings outranks the claude.ai login.
pub const HELPER_LOGIN: &str = r#"{"loggedIn":true,"authMethod":"api_key_helper","apiProvider":"firstParty","apiKeySource":"apiKeyHelper"}"#;

/// What Claude Code 2.1.332 answers to `auth status` signed in with a
/// `CLAUDE_CODE_OAUTH_TOKEN` (`claude setup-token`) and no stored login.
pub const TOKEN_LOGIN: &str =
    r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#;

/// What it answers signed out.
pub const SIGNED_OUT: &str = r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}"#;

/// The first lines of a shell stand-in for Claude Code: `auth status` (the
/// last two arguments, after any `--settings <JSON or file>`) answers as
/// [`SUBSCRIPTION_LOGIN`] — or `FAKE_CLAUDE_AUTH_STATUS`; or, with
/// `FAKE_CLAUDE_NO_LOGIN` set, [`TOKEN_LOGIN`] when the settings carry a
/// `CLAUDE_CODE_OAUTH_TOKEN` and [`SIGNED_OUT`] otherwise; or
/// [`HELPER_LOGIN`] when the user's Claude settings have an `apiKeyHelper`
/// that the settings do not set to nothing. A token on the command line
/// itself gets no JSON at all. Exits 1 when signed out as Claude Code does,
/// and is not recorded as a run.
fn shell_auth_status() -> String {
    format!(
        "case \" $* \" in *' auth status ') \n  \
         given=; prev=; for a in \"$@\"; do [ \"$prev\" = --settings ] && given=\"$a\"; prev=\"$a\"; done\n  \
         case \"$given\" in *CLAUDE_CODE_OAUTH_TOKEN*) echo 'token on the command line'; exit 3;; esac\n  \
         if [ -f \"$given\" ]; then given=$(cat \"$given\"); fi\n  \
         if [ -n \"$FAKE_CLAUDE_AUTH_STATUS\" ]; then status=\"$FAKE_CLAUDE_AUTH_STATUS\"; \
         elif [ -n \"$FAKE_CLAUDE_NO_LOGIN\" ]; then \
         case \"$given\" in *CLAUDE_CODE_OAUTH_TOKEN*) status='{TOKEN_LOGIN}';; *) status='{SIGNED_OUT}';; esac; \
         elif grep -q apiKeyHelper \"$HOME/.claude/settings.json\" 2>/dev/null && \
         ! printf '%s' \"$given\" | grep -q '\"apiKeyHelper\":\"\"'; then status='{HELPER_LOGIN}'; \
         else status='{SUBSCRIPTION_LOGIN}'; fi\n  \
         printf '%s\\n' \"$status\"\n  \
         case \"$status\" in *'\"loggedIn\":false'*) exit 1;; esac\n  exit 0;;\nesac\n"
    )
}

pub struct Sandbox {
    pub home: TempDir,
    pub repo: TempDir,
}

impl Sandbox {
    pub fn new() -> Self {
        let repo = TempDir::new().unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(status.success());
        Sandbox {
            home: TempDir::new().unwrap(),
            repo,
        }
    }

    /// The repository as git reports it (macOS temp dirs are symlinked).
    pub fn repo_dir(&self) -> PathBuf {
        self.repo.path().canonicalize().unwrap()
    }

    /// The user config directory on this platform, as `visdom` finds it.
    pub fn config_root(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home.path().join("Library/Application Support")
        } else {
            self.home.path().join(".config")
        }
    }

    /// Where `visdom` reads its user config on this platform.
    pub fn user_config(&self) -> PathBuf {
        self.config_root().join("visdom/config.toml")
    }

    /// Where `visdom` reads the Claude Code settings an organisation manages,
    /// in this sandbox (none unless a test writes them).
    pub fn managed_settings(&self) -> PathBuf {
        self.home.path().join("managed-settings.json")
    }

    pub fn write_user_config(&self, content: &str) {
        let path = self.user_config();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// `visdom` in `cwd`, seeing only this sandbox: no login, no variables of
    /// the developer's, nothing on stdin.
    pub fn visdom(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_visdom"));
        cmd.current_dir(cwd)
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("CODEX_HOME", self.home.path().join(".codex"))
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            // The machine's own managed Claude Code settings are not the
            // sandbox's.
            .env("VISDOM_CLAUDE_MANAGED_SETTINGS", self.managed_settings())
            // Nor is the machine's Claude Desktop: none unless a test puts
            // one there ([`Sandbox::fake_app`]).
            .env("VISDOM_CLAUDE_DESKTOP_APP", self.fake_app_path())
            // Nor is the machine's managed Claude Desktop configuration.
            .env(
                "VISDOM_CLAUDE_DESKTOP_MANAGED",
                self.home.path().join("claude-desktop-managed.json"),
            )
            .env("XDG_DATA_HOME", self.home.path().join(".local/share"))
            // No test reaches crates.io or GitHub: the update check is off
            // unless a test turns it on and points it at its own server.
            .env("VISDOM_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::null());
        for name in [
            "SERVER_URL",
            "API_KEY",
            "SESSION_ID",
            "NO_BROWSER",
            "PROJECT",
            "PROJECT_ATTRIBUTION",
        ] {
            cmd.env_remove(format!("TRACEVAULT_{name}"));
            cmd.env_remove(format!("VISDOM_{name}"));
        }
        for name in [
            "VISDOM_AGENT",
            "VISDOM_SURFACE",
            "VISDOM_LAUNCHED",
            "VISDOM_BAZAAR_URL",
            "VISDOM_TRACING_MODE",
            "VISDOM_GATEWAY_SESSION",
            "VISDOM_GATEWAY_URL",
            "VISDOM_CONTROL_PLANE_URL",
            "VISDOM_ORCHESTRATOR_URL",
            "VISDOM_GATEWAY_BILLING",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "VISDOM_INSTALL_CHANNEL",
            "VISDOM_UPDATE_INDEX_URL",
            "VISDOM_UPDATE_FORMULA_URL",
            "VISDOM_JUST_UPDATED",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    /// Log this sandbox in to the tracing server at `server_url` with a
    /// Visdom account whose access token is `token` (valid for an hour).
    pub fn log_in(&self, server_url: &str, token: &str) {
        self.log_in_for(server_url, token, 3600);
    }

    /// [`Sandbox::log_in`], the access token valid for `seconds`.
    pub fn log_in_for(&self, server_url: &str, token: &str, seconds: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let credentials = serde_json::json!({
            "server_url": server_url,
            "email": "dev@example.com",
            "auth": {
                "issuer": "https://idp.invalid/realms/visdom",
                "client_id": "visdom-cli",
                "refresh_token": "refresh",
                "access_token": token,
                "access_expires_at": now + seconds,
            },
        });
        let path = self.config_root().join("visdom/credentials.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, credentials.to_string()).unwrap();
    }

    /// An executable standing in for an agent that also records the
    /// environment it was given: every invocation appends its arguments (one
    /// `arg:` line each) and the named variables (`NAME=value`, or
    /// `NAME unset`) to the returned log file.
    pub fn recording_agent(&self, variables: &[&str]) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.home.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("recording-agent");
        let log = dir.join("recording-agent.log");
        let mut text = format!(
            "#!/bin/sh\n{}exec >> '{}'\nfor a in \"$@\"; do printf 'arg:%s\\n' \"$a\"; done\n",
            shell_auth_status(),
            log.display()
        );
        for name in variables {
            text.push_str(&format!(
                "if [ \"${{{name}+set}}\" = set ]; then printf '%s=%s\\n' {name} \"${name}\"; \
                 else printf '%s unset\\n' {name}; fi\n"
            ));
        }
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (script, log)
    }

    /// An executable standing in for Claude Code on a claude.ai login, as far
    /// as where its requests go and which credential they carry: it applies
    /// the `env` of the user's settings (`~/.claude/settings.json`) and then
    /// of `--settings` over its environment, picks the credential in Claude
    /// Code's order (`ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`,
    /// `apiKeyHelper`, then the login, whose token is
    /// [`FAKE_LOGIN_TOKEN`]; an empty value counts as none, as checked by
    /// hand with Claude Code 2.1.332), adds `ANTHROPIC_CUSTOM_HEADERS` and
    /// sends one `POST /v1/messages` to `ANTHROPIC_BASE_URL`.
    ///
    /// Each run appends one JSON line to the returned log: its arguments,
    /// the `--settings` file's path, mode and content (read while it runs),
    /// whether that file still existed at the end, and the HTTP status. With
    /// `FAKE_CLAUDE_WAIT_FOR` set, it waits for that file to exist before
    /// sending.
    pub fn fake_claude_code(&self) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.home.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-claude");
        let log = dir.join("fake-claude.log");
        let text = format!(
            r#"#!/usr/bin/env python3
import json, os, stat, subprocess, sys, time, urllib.request, urllib.error
args = sys.argv[1:]
if args[-2:] == ["auth", "status"]:
    status = os.environ.get("FAKE_CLAUDE_AUTH_STATUS") or '{SUBSCRIPTION_LOGIN}'
    user_file = os.path.join(os.environ["HOME"], ".claude", "settings.json")
    given = {{}}
    if "--settings" in args:
        raw = args[args.index("--settings") + 1]
        if os.path.isfile(raw):
            with open(raw) as f:
                raw = f.read()
        given = json.loads(raw)
    if not os.environ.get("FAKE_CLAUDE_AUTH_STATUS") and os.path.isfile(user_file):
        with open(user_file) as f:
            helper = given["apiKeyHelper"] if "apiKeyHelper" in given else json.load(f).get("apiKeyHelper")
        if helper:
            status = '{HELPER_LOGIN}'
    print(status)
    sys.exit(0 if json.loads(status).get("loggedIn") else 1)
record = {{"args": args}}
flag = {{}}
if "--settings" in args:
    path = args[args.index("--settings") + 1]
    record["settings_path"] = path
    if os.path.isfile(path):
        record["settings_mode"] = oct(stat.S_IMODE(os.stat(path).st_mode))
        with open(path) as f:
            flag = json.load(f)
    else:
        flag = json.loads(path)
    record["settings"] = flag
user = {{}}
user_file = os.path.join(os.environ["HOME"], ".claude", "settings.json")
if os.path.isfile(user_file):
    with open(user_file) as f:
        user = json.load(f)
env = dict(os.environ)
env.update(user.get("env", {{}}))
env.update(flag.get("env", {{}}))
helper = flag["apiKeyHelper"] if "apiKeyHelper" in flag else user.get("apiKeyHelper", "")
headers = {{"content-type": "application/json"}}
if env.get("ANTHROPIC_AUTH_TOKEN"):
    headers["authorization"] = "Bearer " + env["ANTHROPIC_AUTH_TOKEN"]
elif env.get("ANTHROPIC_API_KEY"):
    headers["x-api-key"] = env["ANTHROPIC_API_KEY"]
elif helper:
    headers["x-api-key"] = subprocess.run(helper, shell=True, capture_output=True, text=True).stdout.strip()
else:
    headers["authorization"] = "Bearer {FAKE_LOGIN_TOKEN}"
for line in env.get("ANTHROPIC_CUSTOM_HEADERS", "").splitlines():
    if ":" in line:
        name, value = line.split(":", 1)
        headers[name.strip()] = value.strip()
wait = os.environ.get("FAKE_CLAUDE_WAIT_FOR")
if wait:
    open(wait + ".started", "w").close()
while wait and not os.path.exists(wait):
    time.sleep(0.05)
request = urllib.request.Request(env["ANTHROPIC_BASE_URL"].rstrip("/") + "/v1/messages",
    data=b'{{"model":"m","max_tokens":1,"messages":[]}}', headers=headers, method="POST")
try:
    record["status"] = urllib.request.urlopen(request, timeout=10).status
except urllib.error.HTTPError as e:
    record["status"] = e.code
record["settings_left"] = os.path.isfile(record.get("settings_path", ""))
with open({log:?}, "a") as f:
    f.write(json.dumps(record) + "\n")
"#,
            log = log.display().to_string()
        );
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (script, log)
    }

    /// Where this sandbox's Claude Desktop would be.
    pub fn fake_app_path(&self) -> PathBuf {
        self.home.path().join("Claude.app")
    }

    /// Claude Desktop, as far as `visdom` looks: installed.
    pub fn fake_app(&self) {
        fs::create_dir_all(self.fake_app_path()).unwrap();
    }

    /// A directory to put first on `PATH`, holding an `xdg-open` that appends
    /// its arguments (one line per run) to the returned log and exits with
    /// `status`.
    pub fn fake_opener(&self, status: i32) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.home.path().join("opener");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("xdg-open");
        let log = dir.join("xdg-open.log");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit {status}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (dir, log)
    }

    /// An executable `name` running the shell `script`, in the directory the
    /// other stand-ins are written to: put its parent first on `PATH` to have
    /// `visdom` run it.
    pub fn fake_tool(&self, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.home.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// An executable standing in for an agent: every invocation appends
    /// `<cwd>|<arguments>` to the returned log file.
    pub fn fake_agent(&self) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.home.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-agent");
        let log = dir.join("fake-agent.log");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n{}printf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'\n",
                shell_auth_status(),
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        (script, log)
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Every file under `root` with its content.
pub fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.insert(path.clone(), Vec::new());
                walk(&path, out);
            } else {
                out.insert(path.clone(), fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

/// The token of a login the Orchestrator takes.
pub fn orchestrator_token() -> String {
    http::jwt(serde_json::json!({"aud": ["control-plane", "orchestrator"], "sub": "dev"}))
}

/// A pseudo-terminal of `rows` by `cols`: (the side the test holds,
/// the side `visdom` gets as its terminal).
pub fn pty(rows: u16, cols: u16) -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills the two descriptors; default settings.
    let ok = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            // A raw pointer: Linux takes `*const winsize`, macOS `*mut`.
            &raw mut size,
        )
    };
    assert_eq!(ok, 0, "openpty");
    // SAFETY: both were just opened and belong to nobody else.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

/// Waits until `ok`, for at most 20 seconds.
pub fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    use std::time::{Duration, Instant};
    let end = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
