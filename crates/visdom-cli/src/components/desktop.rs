//! Will a session in the Claude Desktop app be traced, and can `visdom` open
//! the app here? Checked on top of everything the terminal is checked for:
//! the hooks, the login and the bazaar entry are in files both read.

use std::path::{Path, PathBuf};

use tracevault_cli::agent::Agent;
use tracevault_cli::desktop_evidence::Evidence;

use crate::billing::Billing;
use crate::components::gateway::GatewayPlan;
use crate::desktop_gateway::{self, Applied, Origin, State};
use crate::finding::{command_line, Finding, Fix, FixAction, Severity};
use crate::mode::{ModeReason, ResolvedMode, TracingMode, TrafficPolicy};
use crate::surface::{refusal, supports, Platform, Surface};

const COMPONENT: &str = "desktop";

/// The program installed hooks call, by this name.
const HOOK_PROGRAM: &str = "visdom";

/// What was found out about the desktop app on this machine.
#[derive(Clone, Debug)]
pub struct DesktopFacts {
    pub platform: Platform,
    /// `None`: `visdom` cannot tell on this platform.
    pub app_installed: Option<bool>,
    /// The terminal CLI `visdom` opens the app with, and whether it is there.
    pub cli: String,
    pub cli_found: bool,
    pub home: PathBuf,
    /// The running `visdom`.
    pub visdom_exe: PathBuf,
    /// The `PATH` the developer's login shell exports, which is what the app
    /// reads when it starts and gives to its sessions' hooks (macOS and
    /// Linux, per the vendor's documentation). `None` when not established.
    pub hook_path: Option<Vec<PathBuf>>,
    /// The Claude Code the app downloaded for itself.
    pub bundled_version: Option<String>,
    /// What is recorded of opening the app and of traced desktop sessions.
    pub evidence: Result<Evidence, String>,
    /// The inference configuration the app has applied.
    pub applied: Applied,
    /// Whether a key helper answers when run the way the app runs it:
    /// `None` until somebody tried ([`run_key_helper`]). Never the key.
    pub gateway_helper: Option<HelperCheck>,
}

/// One run of a key helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperCheck {
    /// Which helper was run: the one the app's applied configuration names,
    /// or (the app having none of visdom's) the one `visdom desktop config`
    /// would give it.
    pub of_the_app: bool,
    /// No helper was run: the app shows this gateway a static key from its
    /// configuration, and that key was tried as it is. `command` is empty.
    pub static_key: bool,
    /// The command, without its arguments' values being of any secrecy: a
    /// program path, a console address and a project id.
    pub command: String,
    pub result: Result<(), String>,
}

fn finding(id: &'static str, severity: Severity, message: impl Into<String>) -> Finding {
    let mut finding = Finding::new(COMPONENT, id, severity, message);
    finding.surface = Some(Surface::Desktop);
    finding
}

pub fn check(
    facts: &DesktopFacts,
    agent: Agent,
    mode: &ResolvedMode,
    billing: Billing,
    gateway: Option<&Result<GatewayPlan, String>>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    // The same decision, in the same words, as the launch's refusal.
    if let Err(why) = supports(Surface::Desktop, agent, mode, billing, &facts.platform) {
        let text = refusal(&why);
        findings.push(finding(
            "desktop.mode",
            Severity::Error,
            text.strip_prefix("visdom: ").unwrap_or(&text),
        ));
    }
    findings.push(match facts.app_installed {
        Some(true) => finding("desktop.app", Severity::Ok, "Claude Desktop is installed"),
        Some(false) => finding(
            "desktop.app",
            Severity::Error,
            "Claude Desktop is not installed (or not where visdom looks: \
             VISDOM_CLAUDE_DESKTOP_APP names it)",
        ),
        None => finding(
            "desktop.app",
            Severity::Unknown,
            "visdom cannot tell whether Claude Desktop is installed on this platform",
        ),
    });
    findings.push(if facts.cli_found {
        finding(
            "desktop.cli",
            Severity::Ok,
            format!("the Claude Code CLI is here (`{}`)", facts.cli),
        )
    } else {
        finding(
            "desktop.cli",
            Severity::Error,
            format!(
                "`{}` was not found: install the Claude Code CLI, the desktop surface needs it \
                 to open the app and to register bazaar",
                facts.cli
            ),
        )
    });
    findings.push(hook_path(facts));
    if let Some(version) = &facts.bundled_version {
        findings.push(finding(
            "desktop.version",
            Severity::Info,
            format!(
                "Claude Desktop runs its own Claude Code ({version}), not the `{}` in the \
                 terminal",
                facts.cli
            ),
        ));
    }
    if facts.platform == Platform::Linux {
        findings.push(finding(
            "desktop.platform",
            Severity::Info,
            "best effort on Linux: the app is opened by its claude://code/new link, and the \
             folder is chosen in the app",
        ));
    }
    findings.push(evidence(&facts.evidence));
    findings.extend(gateway_findings(facts, mode, gateway));
    findings
}

/// Where the app stands with the AI Gateway. Facts that are never inferred
/// from one another: what the app is configured for, and whether the key
/// helper answers. (What a session was seen to use is not established yet.)
/// A gateway that could not be planned is the gateway component's to report.
fn gateway_findings(
    facts: &DesktopFacts,
    mode: &ResolvedMode,
    gateway: Option<&Result<GatewayPlan, String>>,
) -> Vec<Finding> {
    const CONFIG: &str = "desktop.gateway_config";
    const SET_UP: &str = "run `visdom desktop config` and import the file it writes in the app";
    if mode.mode != TracingMode::Gateway {
        // Worth knowing: the developer's calls go to a gateway although this
        // session's mode does not ask for one.
        return desktop_gateway::gateway_address(&facts.applied)
            .map(|address| {
                finding(
                    CONFIG,
                    Severity::Info,
                    format!(
                        "the Claude app is configured for a gateway ({address}) although the \
                         tracing mode here is hooks"
                    ),
                )
            })
            .into_iter()
            .collect();
    }
    let Some(Ok(plan)) = gateway else {
        return Vec::new();
    };
    let enforced = mode.reason == ModeReason::Policy(TrafficPolicy::Enforced);
    let project = &plan.project.slug;
    let state = desktop_gateway::judge_for(
        &facts.applied,
        &plan.llm_url,
        &plan.console_url,
        &plan.project.id,
        &facts.platform,
    );
    let config = match &state {
        State::Matches(origin) => finding(
            CONFIG,
            Severity::Ok,
            format!(
                "the Claude app is configured for the AI Gateway project \"{project}\" ({} \
                 configuration)",
                origin.name()
            ),
        ),
        State::OtherProject { project_id, .. } => finding(
            CONFIG,
            Severity::Warn,
            format!(
                "the Claude app is set to another AI Gateway project (id {project_id}) than this \
                 repository's (\"{project}\", id {}): model calls from the app, in every folder, \
                 are billed and recorded under that one. The app has one configuration for all \
                 folders; to move the whole app to \"{project}\", {SET_UP}",
                plan.project.id
            ),
        ),
        State::OtherCredential(origin) => finding(
            CONFIG,
            Severity::Info,
            format!(
                "the Claude app is configured for this AI Gateway with a credential that is not \
                 visdom's ({} configuration): visdom cannot say whose key or which project pays",
                origin.name()
            ),
        ),
        State::NoCredential(Origin::Managed) => finding(
            CONFIG,
            Severity::Error,
            "the Claude app is set by your organisation to this AI Gateway with no key and no \
             key helper: it has nothing to show the gateway, so sessions in the app cannot use \
             it. Only the organisation can change that; use --surface terminal"
                .to_string(),
        ),
        State::NoCredential(_) => finding(
            CONFIG,
            Severity::Error,
            format!(
                "the Claude app is configured for this AI Gateway with no key and no key helper: \
                 it has nothing to show the gateway, so sessions in the app cannot use it. To \
                 set it up, {SET_UP}"
            ),
        ),
        State::OtherEndpoint {
            origin: Origin::Managed,
            names,
        } => finding(
            CONFIG,
            Severity::Error,
            format!(
                "the Claude app is set by your organisation to {names}, not to this AI Gateway: \
                 sessions in the app do not go through it. Only the organisation can change \
                 that; use --surface terminal"
            ),
        ),
        State::OtherEndpoint { names, .. } => finding(
            CONFIG,
            Severity::Error,
            format!(
                "the Claude app is configured for {names}, not for this AI Gateway: sessions in \
                 the app do not go through it. To change that, {SET_UP}"
            ),
        ),
        State::NotApplied => finding(
            CONFIG,
            Severity::Error,
            format!(
                "the Claude app is not configured for the AI Gateway: sessions in the app go \
                 directly to Anthropic{}. To set it up, {SET_UP}",
                if enforced {
                    ", which the workspace does not allow"
                } else {
                    ""
                }
            ),
        ),
        State::CannotTell(why) => finding(
            CONFIG,
            Severity::Unknown,
            format!("visdom cannot tell whether the Claude app is on the AI Gateway: {why}"),
        ),
    };
    let mut findings = vec![config];
    if let Some(key) = facts
        .gateway_helper
        .as_ref()
        .filter(|check| check.static_key)
    {
        const KEY: &str = "desktop.gateway_key";
        findings.push(match &key.result {
            Ok(()) => finding(
                KEY,
                Severity::Ok,
                "the AI Gateway takes the static key the Claude app is configured with",
            ),
            Err(why) => finding(
                KEY,
                Severity::Error,
                format!(
                    "the AI Gateway does not take the static key the Claude app is configured \
                     with, so sessions in the app cannot use it: {why}"
                ),
            ),
        });
    } else if let Some(helper) = &facts.gateway_helper {
        const HELPER: &str = "desktop.gateway_helper";
        let which = if helper.of_the_app {
            "the key helper the Claude app is configured with"
        } else {
            "the key helper `visdom desktop config` would give the Claude app (the app has none \
             of visdom's applied for this AI Gateway, so this is not what it runs today)"
        };
        findings.push(match &helper.result {
            Ok(()) => finding(
                HELPER,
                Severity::Ok,
                format!(
                    "{which} answers when run outside any repository, and the AI Gateway takes \
                     its key (`{}`)",
                    helper.command
                ),
            ),
            Err(why) => finding(
                HELPER,
                Severity::Error,
                format!(
                    "{which} fails (`{}`), so the app gets no usable AI Gateway key from it: \
                     {why}",
                    helper.command
                ),
            ),
        });
    }
    findings
}

/// Run a key helper as the app runs it, outside any repository: the one the
/// app's applied configuration names when that is a `visdom` (its own path,
/// its own project) and the app is on `plan`'s gateway, else `visdom` for
/// `plan`'s project, which is what `visdom desktop config` would configure.
/// The key is shown to `taken`, which asks `plan`'s gateway whether it takes
/// it, and dropped; only whether one came, and was taken, is kept. The key
/// of a helper for another gateway is not this gateway's to be shown: that
/// helper is not run.
pub fn run_key_helper(
    facts: &DesktopFacts,
    visdom: &Path,
    plan: &GatewayPlan,
    taken: &dyn Fn(&str) -> Result<(), String>,
) -> HelperCheck {
    let on_this_gateway = desktop_gateway::judge_for(
        &facts.applied,
        &plan.llm_url,
        &plan.console_url,
        &plan.project.id,
        &facts.platform,
    )
    .on_this_gateway();
    // An app that shows this gateway a static key runs no helper: that key
    // is what is tried. Running the helper `visdom desktop config` would
    // give instead says nothing of the app, and could issue a key in the
    // static one's place.
    if let Some(key) =
        desktop_gateway::static_key(&facts.applied, &facts.platform).filter(|_| on_this_gateway)
    {
        return HelperCheck {
            of_the_app: true,
            static_key: true,
            command: String::new(),
            result: taken(&key),
        };
    }
    let applied = desktop_gateway::applied_helper(&facts.applied, &facts.platform)
        .filter(|_| on_this_gateway);
    // A helper that asks for a subscription key is not run: whatever it
    // gives, the app cannot use it.
    if let Some((program, args)) = applied
        .as_ref()
        .filter(|_| desktop_gateway::helper_bills_subscription(&facts.applied, &facts.platform))
    {
        return HelperCheck {
            of_the_app: true,
            static_key: false,
            command: command_line(&program.to_string_lossy(), args),
            result: Err(crate::desktop::SUBSCRIPTION_HELPER.to_string()),
        };
    }
    let of_the_app = applied.is_some();
    let (program, args) = applied.unwrap_or_else(|| {
        (
            visdom.to_path_buf(),
            desktop_gateway::helper_args(&plan.console_url, &plan.project.id),
        )
    });
    HelperCheck {
        of_the_app,
        static_key: false,
        command: command_line(&program.to_string_lossy(), &args),
        result: run_helper(&program, &args).and_then(|key| {
            taken(&key)
                .map_err(|why| format!("the key it gives is not one the AI Gateway takes ({why})"))
        }),
    }
}

/// Run the helper the app's applied configuration names, when that is a
/// `visdom`: `None` when the app has none of visdom's. What a launch asks
/// before saying the app is set up: the app gets its key from this program
/// and this project, which need not be the ones of the session.
pub fn run_applied_helper(applied: &Applied, platform: &Platform) -> Option<Result<(), String>> {
    applied_helper_key(applied, platform).map(|key| key.map(drop))
}

/// [`run_applied_helper`], with the key the helper gave: what the app would
/// send the gateway. For asking the gateway whether it takes that key; it is
/// never printed or written.
pub fn applied_helper_key(
    applied: &Applied,
    platform: &Platform,
) -> Option<Result<String, String>> {
    desktop_gateway::applied_helper(applied, platform)
        .map(|(program, args)| run_helper(&program, &args))
}

fn run_helper(visdom: &Path, args: &[String]) -> Result<String, String> {
    // The app does not have this terminal session's variables: a helper
    // that answers only with them would not answer the app.
    let names: Vec<String> = std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .collect();
    let mut command = std::process::Command::new(visdom);
    crate::desktop::without_session_variables(&mut command, &names);
    let output = command
        .args(args)
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{} could not be run: {e}", visdom.display()))?;
    let key = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !key.is_empty() {
        return Ok(key);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let said = said.lines().next().unwrap_or("").trim();
    Err(if said.is_empty() {
        format!("it printed no key ({})", output.status)
    } else {
        said.strip_prefix("visdom: ").unwrap_or(said).to_string()
    })
}

/// Hooks are installed as `visdom trace …`, by bare name: a desktop session
/// runs them with the `PATH` the app got, which is not this terminal's.
fn hook_path(facts: &DesktopFacts) -> Finding {
    const ID: &str = "desktop.hook_path";
    let Some(path) = &facts.hook_path else {
        return finding(
            ID,
            Severity::Unknown,
            format!(
                "visdom cannot tell which PATH desktop sessions get on {}: their hooks run \
                 `visdom` by name, and it is at {}",
                platform_name(&facts.platform),
                facts.visdom_exe.display()
            ),
        );
    };
    // What the hooks run: the name, looked up as a shell would.
    let on_path = std::env::join_paths(path)
        .ok()
        .and_then(|joined| crate::desktop::find_program(HOOK_PROGRAM, Some(joined.as_os_str())));
    if on_path.is_some() {
        return finding(
            ID,
            Severity::Ok,
            "hooks in desktop sessions will find `visdom` (it is on the PATH your login shell \
             exports, which the app reads when it starts)",
        );
    }
    let message = format!(
        "hooks in desktop sessions will not find `visdom`: {} is not on the PATH your login \
         shell exports, which is the one Claude Desktop reads when it starts. Add its directory \
         to your shell profile, then quit and reopen the app",
        facts.visdom_exe.display()
    );
    let found = finding(ID, Severity::Error, message);
    match link_target(path, &facts.visdom_exe, &facts.home) {
        Some(link) => {
            let args = vec![
                "-s".to_string(),
                facts.visdom_exe.display().to_string(),
                link.display().to_string(),
            ];
            found.with_fix(Fix {
                description: format!(
                    "run `{}` (a link to this visdom in a directory the app does search), then \
                     quit and reopen Claude Desktop",
                    command_line("ln", &args)
                ),
                action: FixAction::RunCommand {
                    program: "ln".to_string(),
                    args,
                    cwd: None,
                },
            })
        }
        None => found,
    }
}

/// Where a link to `exe` can be made: the first directory on `path` that is
/// the developer's own to write in and has no such name yet.
fn link_target(path: &[PathBuf], exe: &Path, home: &Path) -> Option<PathBuf> {
    if !cfg!(unix) {
        return None;
    }
    exe.file_name()?;
    let name = HOOK_PROGRAM;
    path.iter()
        .filter(|dir| dir.starts_with(home) && dir.is_dir())
        .filter(|dir| {
            dir.metadata()
                .is_ok_and(|meta| !meta.permissions().readonly())
        })
        .map(|dir| dir.join(name))
        .find(|link| link.symlink_metadata().is_err())
}

fn platform_name(platform: &Platform) -> &str {
    match platform {
        Platform::MacOs => "macOS",
        Platform::WindowsX64 => "Windows",
        Platform::Linux => "Linux",
        Platform::Other(name) => name,
    }
}

fn at(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| seconds.to_string())
}

/// What did happen, as against what should: was a desktop session's event
/// accepted by the server since the app was last opened by `visdom`?
fn evidence(evidence: &Result<Evidence, String>) -> Finding {
    const ID: &str = "desktop.evidence";
    let evidence = match evidence {
        Ok(evidence) => evidence,
        Err(why) => return finding(ID, Severity::Unknown, why.clone()),
    };
    match (evidence.opened_at, evidence.traced_at) {
        (Some(opened), Some(traced)) if traced < opened => finding(
            ID,
            Severity::Warn,
            format!(
                "Claude Desktop was opened at {} and no traced session has been seen since \
                 (the last one: {}). If you sent a prompt there since, check the hooks' PATH \
                 above first",
                at(opened),
                at(traced)
            ),
        ),
        (_, Some(traced)) => finding(
            ID,
            Severity::Ok,
            format!("a desktop session was traced at {}", at(traced)),
        ),
        (Some(opened), None) => finding(
            ID,
            Severity::Warn,
            format!(
                "Claude Desktop was opened at {} and no traced session has been seen since. If \
                 you sent a prompt there since, check the hooks' PATH above first",
                at(opened)
            ),
        ),
        (None, None) => finding(ID, Severity::Info, "no desktop session has been traced yet"),
    }
}

/// The newest Claude Code the app keeps under `<config dir>/Claude/claude-code/`.
pub fn bundled_version(config_root: &Path) -> Option<String> {
    let numbers = |name: &str| -> Option<Vec<u64>> {
        name.split('.').map(|part| part.parse().ok()).collect()
    };
    std::fs::read_dir(config_root.join("Claude").join("claude-code"))
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| numbers(&name).map(|n| (n, name)))
        .max()
        .map(|(_, name)| name)
}

/// The `PATH` `shell` exports as a login shell, or `None` when it cannot be
/// asked within a few seconds. Marked in the output, so whatever a profile
/// prints around it does not matter.
pub fn login_shell_path(shell: &str) -> Option<Vec<PathBuf>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    const START: &str = "__VISDOM_PATH_START__";
    const END: &str = "__VISDOM_PATH_END__";
    let mut child = Command::new(shell)
        .args([
            "-l",
            "-c",
            &format!("printf '%s%s%s' {START} \"$PATH\" {END}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on a thread that is never waited for past the deadline: a profile
    // may leave a background process holding the pipe open after the shell
    // itself has gone.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let mut buffer = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buffer) {
            if n == 0 {
                break;
            }
            text.push_str(&String::from_utf8_lossy(&buffer[..n]));
            // Everything asked for has arrived, whatever else holds the pipe.
            if text.contains(END) {
                break;
            }
        }
        let _ = sender.send(text);
    });
    let text = receiver.recv_timeout(std::time::Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let text = text.ok()?;
    let path = text.split(START).nth(1)?.split(END).next()?;
    (!path.is_empty()).then(|| std::env::split_paths(path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mode::{ModeReason, TracingMode, TrafficPolicy};
    use crate::surface::Unsupported;

    fn mode(mode: TracingMode, reason: ModeReason) -> ResolvedMode {
        ResolvedMode {
            mode,
            reason,
            overruled: None,
        }
    }

    fn hooks_mode() -> ResolvedMode {
        mode(TracingMode::Hooks, ModeReason::Default)
    }

    /// A machine where everything is as it should be: `visdom` in `dir`,
    /// which the login shell has on its `PATH`.
    fn ok_facts(dir: &Path) -> DesktopFacts {
        let exe = dir.join("visdom");
        std::fs::write(&exe, "").unwrap();
        make_executable(&exe, true);
        DesktopFacts {
            platform: Platform::MacOs,
            app_installed: Some(true),
            cli: "claude".into(),
            cli_found: true,
            home: PathBuf::from("/nonexistent/home"),
            visdom_exe: exe,
            hook_path: Some(vec![PathBuf::from("/usr/bin"), dir.to_path_buf()]),
            bundled_version: Some("2.1.330".into()),
            evidence: Ok(Evidence::default()),
            applied: Applied::None,
            gateway_helper: None,
        }
    }

    fn make_executable(file: &Path, executable: bool) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = (file, executable);
    }

    #[cfg(unix)]
    #[test]
    fn a_visdom_that_cannot_be_run_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let facts = ok_facts(dir.path());
        make_executable(&facts.visdom_exe, false);
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        assert_eq!(by_id(&found, "desktop.hook_path").severity, Severity::Error);
    }

    fn by_id<'a>(findings: &'a [Finding], id: &str) -> &'a Finding {
        findings
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no {id} in {findings:?}"))
    }

    #[test]
    fn a_good_setup_has_nothing_to_attend_to() {
        let dir = tempfile::tempdir().unwrap();
        let found = check(
            &ok_facts(dir.path()),
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        for f in &found {
            assert!(matches!(f.severity, Severity::Ok | Severity::Info), "{f:?}");
            assert_eq!(f.component, "desktop");
            assert_eq!(f.surface, Some(Surface::Desktop));
        }
        let ids: Vec<&str> = found.iter().map(|f| f.id).collect();
        assert_eq!(
            ids,
            [
                "desktop.app",
                "desktop.cli",
                "desktop.hook_path",
                "desktop.version",
                "desktop.evidence"
            ]
        );
        assert!(by_id(&found, "desktop.version").message.contains("2.1.330"));
    }

    #[test]
    fn nothing_is_ok_that_was_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            app_installed: None,
            hook_path: None,
            evidence: Err("/x/desktop-evidence.json cannot be read: bad".into()),
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        for id in ["desktop.app", "desktop.hook_path", "desktop.evidence"] {
            assert_eq!(by_id(&found, id).severity, Severity::Unknown, "{id}");
        }
        assert!(by_id(&found, "desktop.evidence")
            .message
            .contains("/x/desktop-evidence.json"));
    }

    #[test]
    fn a_missing_app_or_cli_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            app_installed: Some(false),
            cli_found: false,
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        assert_eq!(by_id(&found, "desktop.app").severity, Severity::Error);
        assert_eq!(by_id(&found, "desktop.cli").severity, Severity::Error);
    }

    #[test]
    fn gateway_mode_is_the_launch_refusal_word_for_word() {
        let dir = tempfile::tempdir().unwrap();
        for reason in [
            ModeReason::Chosen,
            ModeReason::Policy(TrafficPolicy::Enforced),
        ] {
            let found = check(
                &ok_facts(dir.path()),
                Agent::ClaudeCode,
                &mode(TracingMode::Gateway, reason),
                Billing::Subscription,
                None,
            );
            let f = by_id(&found, "desktop.mode");
            assert_eq!(f.severity, Severity::Error);
            assert_eq!(
                format!("visdom: {}", f.message),
                refusal(&Unsupported::SubscriptionOnDesktop(reason))
            );
        }
        // And nothing of the kind in hooks mode.
        let found = check(
            &ok_facts(dir.path()),
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        assert!(found.iter().all(|f| f.id != "desktop.mode"));
    }

    #[test]
    fn a_visdom_the_app_will_not_find_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            hook_path: Some(vec![PathBuf::from("/usr/bin")]),
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        let f = by_id(&found, "desktop.hook_path");
        assert_eq!(f.severity, Severity::Error);
        assert!(f.message.contains(&facts.visdom_exe.display().to_string()));
        assert!(f.message.contains("quit and reopen"), "{}", f.message);
        // Nowhere of the developer's own to link it from.
        assert!(f.fix.is_none());
    }

    #[test]
    fn a_link_is_offered_only_where_none_is_in_the_way() {
        let home = tempfile::tempdir().unwrap();
        let exe = home.path().join("elsewhere/visdom");
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let path = [PathBuf::from("/usr/bin"), bin.clone()];
        if cfg!(unix) {
            assert_eq!(
                link_target(&path, &exe, home.path()),
                Some(bin.join("visdom"))
            );
            let facts = DesktopFacts {
                home: home.path().to_path_buf(),
                visdom_exe: exe.clone(),
                hook_path: Some(path.to_vec()),
                ..ok_facts(home.path())
            };
            let found = check(
                &facts,
                Agent::ClaudeCode,
                &hooks_mode(),
                Billing::Project,
                None,
            );
            let fix = by_id(&found, "desktop.hook_path").fix.clone().unwrap();
            assert_eq!(
                fix.action,
                FixAction::RunCommand {
                    program: "ln".into(),
                    args: vec![
                        "-s".into(),
                        exe.display().to_string(),
                        bin.join("visdom").display().to_string()
                    ],
                    cwd: None,
                }
            );
        }
        // Not the developer's own directory: nothing is offered there.
        assert_eq!(
            link_target(&path, &exe, Path::new("/nonexistent/home")),
            None
        );
        // Something of that name is there already: it is not replaced.
        std::fs::write(bin.join("visdom"), "").unwrap();
        assert_eq!(link_target(&path, &exe, home.path()), None);
    }

    #[test]
    fn linux_is_labelled_best_effort() {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            platform: Platform::Linux,
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        let f = by_id(&found, "desktop.platform");
        assert_eq!(f.severity, Severity::Info);
        assert!(f.message.contains("best effort"));
    }

    #[test]
    fn opened_after_the_last_trace_is_a_warning() {
        let with = |opened_at, traced_at| {
            evidence(&Ok(Evidence {
                opened_at,
                traced_at,
                ..Evidence::default()
            }))
            .severity
        };
        assert_eq!(with(Some(20), Some(10)), Severity::Warn);
        assert_eq!(with(Some(20), None), Severity::Warn);
        assert_eq!(with(Some(10), Some(20)), Severity::Ok);
        assert_eq!(with(None, Some(20)), Severity::Ok);
        assert_eq!(with(None, None), Severity::Info);
    }

    #[test]
    fn the_newest_bundled_version_is_reported() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(bundled_version(root.path()), None);
        for name in ["2.1.99", "2.1.330", "2.1.9", "staging"] {
            std::fs::create_dir_all(root.path().join("Claude/claude-code").join(name)).unwrap();
        }
        assert_eq!(bundled_version(root.path()).as_deref(), Some("2.1.330"));
    }

    #[cfg(unix)]
    #[test]
    fn the_login_shell_is_asked_for_its_path() {
        let path = login_shell_path("/bin/sh").expect("sh answers");
        assert!(!path.is_empty());
        assert_eq!(login_shell_path("/nonexistent/shell"), None);
    }

    fn plan() -> GatewayPlan {
        GatewayPlan {
            console_url: "https://console.example".into(),
            llm_url: "https://llm.example/v1".into(),
            project_setting: "payments".into(),
            project: crate::gateway::OpenProject {
                id: "p-1".into(),
                slug: "payments".into(),
                name: "Payments".into(),
                models: None,
            },
            subscription_traffic: crate::gateway::SubscriptionTraffic::Allowed,
        }
    }

    fn applied_config(config: serde_json::Value) -> Applied {
        Applied::Config {
            origin: Origin::Local,
            json: config,
        }
    }

    fn generated(project: &str) -> serde_json::Value {
        serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://llm.example",
            "inferenceCredentialHelper": "/usr/local/bin/visdom",
            "inferenceCredentialHelperArgs":
                ["gateway-key", "--console", "https://console.example", "--project", project],
        })
    }

    fn gateway_config(applied: Applied, reason: ModeReason) -> Finding {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            applied,
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &mode(TracingMode::Gateway, reason),
            Billing::Project,
            Some(&Ok(plan())),
        );
        by_id(&found, "desktop.gateway_config").clone()
    }

    #[test]
    fn an_app_set_up_for_this_project_is_fine() {
        let f = gateway_config(applied_config(generated("p-1")), ModeReason::Chosen);
        assert_eq!(f.severity, Severity::Ok);
        assert!(f.message.contains("\"payments\""), "{}", f.message);
    }

    #[test]
    fn another_project_is_a_warning_also_when_the_gateway_is_required() {
        for reason in [
            ModeReason::Chosen,
            ModeReason::Policy(TrafficPolicy::Enforced),
        ] {
            let f = gateway_config(applied_config(generated("p-2")), reason);
            assert_eq!(f.severity, Severity::Warn);
            for part in [
                "p-2",
                "p-1",
                "payments",
                "billed and recorded",
                "visdom desktop config",
            ] {
                assert!(f.message.contains(part), "{part}: {}", f.message);
            }
        }
    }

    #[test]
    fn an_app_that_is_not_set_up_is_an_error_with_the_way_out() {
        let f = gateway_config(Applied::None, ModeReason::Chosen);
        assert_eq!(f.severity, Severity::Error);
        assert!(f.message.contains("visdom desktop config"), "{}", f.message);
        assert!(!f.message.contains("does not allow"), "{}", f.message);
        let enforced = gateway_config(Applied::None, ModeReason::Policy(TrafficPolicy::Enforced));
        assert!(
            enforced
                .message
                .contains("which the workspace does not allow"),
            "{}",
            enforced.message
        );
        // Nothing here is a fix `visdom` can apply by itself: the import is
        // the developer's, in the app.
        assert!(f.fix.is_none() && enforced.fix.is_none());
    }

    #[test]
    fn another_endpoint_is_an_error_and_a_managed_one_has_no_way_out_in_the_app() {
        let elsewhere = serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://elsewhere.example"
        });
        let local = gateway_config(applied_config(elsewhere.clone()), ModeReason::Chosen);
        assert_eq!(local.severity, Severity::Error);
        assert!(local.message.contains("https://elsewhere.example"));
        assert!(local.message.contains("visdom desktop config"));
        let managed = gateway_config(
            Applied::Config {
                origin: Origin::Managed,
                json: elsewhere,
            },
            ModeReason::Chosen,
        );
        assert_eq!(managed.severity, Severity::Error);
        assert!(managed.message.contains("your organisation"));
        assert!(!managed.message.contains("visdom desktop config"));
        assert!(managed.message.contains("--surface terminal"));
    }

    #[test]
    fn a_foreign_credential_is_information_and_an_unknown_store_is_unknown() {
        let static_key = serde_json::json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://llm.example",
            "inferenceGatewayApiKey": "sk-very-secret"
        });
        let f = gateway_config(applied_config(static_key), ModeReason::Chosen);
        assert_eq!(f.severity, Severity::Info);
        assert!(!f.message.contains("sk-very-secret"));
        let f = gateway_config(
            Applied::Unreadable("/x/_meta.json cannot be read".into()),
            ModeReason::Chosen,
        );
        assert_eq!(f.severity, Severity::Unknown);
        assert!(f.message.contains("/x/_meta.json cannot be read"));
    }

    #[test]
    fn the_key_helper_is_reported_only_once_it_was_tried() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = mode(TracingMode::Gateway, ModeReason::Chosen);
        let helper = |of_the_app: bool, result: Result<(), String>| {
            Some(HelperCheck {
                of_the_app,
                static_key: false,
                command: "/usr/local/bin/visdom gateway-key --project p-9".into(),
                result,
            })
        };
        let run = |helper: Option<HelperCheck>| {
            let facts = DesktopFacts {
                gateway_helper: helper,
                ..ok_facts(dir.path())
            };
            check(
                &facts,
                Agent::ClaudeCode,
                &gateway,
                Billing::Project,
                Some(&Ok(plan())),
            )
        };
        assert!(run(None).iter().all(|f| f.id != "desktop.gateway_helper"));
        let ok = run(helper(true, Ok(())));
        let f = by_id(&ok, "desktop.gateway_helper");
        assert_eq!(f.severity, Severity::Ok);
        assert!(f.message.contains("is configured with"), "{}", f.message);
        assert!(f.message.contains("--project p-9"), "{}", f.message);
        let failed = run(helper(true, Err("run `visdom login`".into())));
        let f = by_id(&failed, "desktop.gateway_helper");
        assert_eq!(f.severity, Severity::Error);
        assert!(f.message.contains("visdom login"), "{}", f.message);
        // A helper the app does not run yet is not passed off as the app's.
        let would = run(helper(false, Ok(())));
        let f = by_id(&would, "desktop.gateway_helper");
        assert!(
            f.message.contains("not what it runs today"),
            "{}",
            f.message
        );
    }

    #[test]
    fn in_hooks_mode_an_app_on_a_gateway_is_only_said() {
        let dir = tempfile::tempdir().unwrap();
        let facts = DesktopFacts {
            applied: applied_config(generated("p-1")),
            ..ok_facts(dir.path())
        };
        let found = check(
            &facts,
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        let f = by_id(&found, "desktop.gateway_config");
        assert_eq!(f.severity, Severity::Info);
        assert!(f.message.contains("https://llm.example"), "{}", f.message);
        // And nothing when the app is not on one.
        let found = check(
            &ok_facts(dir.path()),
            Agent::ClaudeCode,
            &hooks_mode(),
            Billing::Project,
            None,
        );
        assert!(found.iter().all(|f| f.id != "desktop.gateway_config"));
    }
}
