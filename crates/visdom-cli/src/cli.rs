//! The `visdom` command line.

use clap::{Parser, Subcommand};
use tracevault_cli::agent::Agent;
use tracevault_cli::cli::{AuthCmd, Command, InitArgs, LoginArgs};

use crate::billing::Billing;
use crate::mode::TracingMode;
use crate::push::PushOptions;
use crate::surface::Surface;

#[derive(Parser)]
#[command(
    name = "visdom",
    version,
    about = "Visdom developer CLI",
    long_about = "Visdom developer CLI.\n\nWithout a subcommand: checks that this project is wired \
                  for the coding agent (tracing, bazaar MCP), offers to fix what is not, and \
                  launches the agent — with hooks tracing, or through the AI Gateway (--mode). \
                  Arguments after `--` go to the agent."
)]
pub struct VisdomCli {
    /// The agent to check and launch: claude-code or codex. Default: the
    /// VISDOM_AGENT variable, then `.visdom/config.toml` in the repository,
    /// then the user config, then claude-code.
    #[arg(long, value_enum)]
    pub agent: Option<Agent>,
    /// How the session is traced: by hooks, or through the AI Gateway.
    /// Default: the VISDOM_TRACING_MODE variable, then `.visdom/config.toml`
    /// in the repository, then the user config (`tracing_mode`), then hooks.
    /// The workspace's AI traffic policy may require one of them.
    #[arg(long, value_enum)]
    pub mode: Option<TracingMode>,
    /// Who pays for the agent's calls through the AI Gateway: the project
    /// (its gateway key) or your Claude subscription (Claude Code only).
    /// Default: the VISDOM_GATEWAY_BILLING variable, then `billing` under
    /// [gateway] in `.visdom/config.toml`, then in the user config, then
    /// project. `visdom --billing … init` saves it.
    #[arg(long, value_enum)]
    pub billing: Option<Billing>,
    /// Where the agent opens: terminal or desktop (the Claude Desktop app).
    /// Default: the VISDOM_SURFACE variable, then `.visdom/config.toml` in the
    /// repository, then the user config (`surface`), then terminal.
    #[arg(long, value_enum)]
    pub surface: Option<Surface>,
    /// Apply every offered fix without asking. With no terminal to ask on, it
    /// also runs the update when a newer major version stops the launch.
    #[arg(long)]
    pub yes: bool,
    /// Start the agent without telling it about Visdom's tools (see `visdom
    /// instructions`). To leave them out always: `agent_instructions = false`
    /// in the user config.
    #[arg(long)]
    pub no_instructions: bool,
    #[command(subcommand)]
    pub command: Option<VisdomCommand>,
    /// Arguments passed to the agent unchanged.
    #[arg(last = true)]
    pub agent_args: Vec<String>,
}

/// `visdom desktop`.
#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopCommand {
    /// Write the app's AI Gateway configuration for this project and say how
    /// to import it. The whole app then uses the gateway, in every folder:
    /// no claude.ai sign-in, and the project pays. The file holds no key.
    Config {
        /// Print the configuration instead of writing the file (for an
        /// administrator who distributes it).
        #[arg(long)]
        print: bool,
    },
    /// Say how to take the app back to the claude.ai sign-in, and remove the
    /// file `visdom desktop config` wrote. The app's own files are not
    /// touched.
    Reset,
}

/// `visdom remote`: sessions running in a pod of Visdom Orchestrator.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum RemoteCommand {
    /// List your remote sessions: id (as much as it takes to tell them
    /// apart), project, state, whether a terminal is attached, age and title.
    Ps {
        /// Print the sessions as a JSON array instead, with their full ids.
        #[arg(long)]
        json: bool,
    },
    /// Stop a remote session: its pod is stopped and the session ends. Asks
    /// first on a terminal.
    Stop {
        /// The session: a unique prefix of an active session's id (as
        /// `visdom remote ps` shows it), or its full id.
        id: String,
        /// Stop it without asking. Needed when there is no terminal to ask on.
        #[arg(long)]
        yes: bool,
    },
    /// Attach this terminal to a remote session's Claude Code. Ctrl-\
    /// detaches and leaves the session running; another terminal that
    /// attaches takes over. Needs a terminal.
    Attach {
        /// The session: a unique prefix of an active session's id (as
        /// `visdom remote ps` shows it), or its full id. Without it, the only
        /// active session.
        id: Option<String>,
    },
    /// Start a new Claude Code session in a pod, in this repository and on
    /// this branch: the checkout (commits, uncommitted changes, untracked
    /// files) goes to Visdom Orchestrator, without a conversation, and the
    /// session runs in /<user>/<workspace>/<project>/<repo>. Shows what will
    /// be sent and asks first.
    #[command(mut_arg("title", |a| a.help(
        "The remote session's title. Default: \"<repo> on <branch>\""
    )))]
    Start {
        #[command(flatten)]
        args: SessionArgs,
    },
}

/// The flags `visdom push` and `visdom remote start` share.
#[derive(clap::Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionArgs {
    /// The Orchestrator agent to run it (its name). Default: the project's
    /// only Claude Code agent.
    #[arg(long)]
    pub agent: Option<String>,
    /// The Orchestrator project (slug, id or name). Default: `project` under
    /// `[orchestrator]` in `.visdom/config.toml`, then in the user config,
    /// then the only project open to you.
    #[arg(long)]
    pub project: Option<String>,
    /// The remote session's title. Default: the Claude Code session's title,
    /// else "Handoff from <branch>".
    #[arg(long)]
    pub title: Option<String>,
    /// Send without asking. Needed when there is no terminal to ask on.
    #[arg(long)]
    pub yes: bool,
    /// Attach this terminal to the remote session once it is created.
    #[arg(long)]
    pub attach: bool,
}

impl SessionArgs {
    /// What `visdom push` (with the Claude Code `session` it hands over) or
    /// `visdom remote start` (with none) runs with.
    pub fn options(self, session: Option<String>) -> PushOptions {
        PushOptions {
            session,
            agent: self.agent,
            project: self.project,
            title: self.title,
            yes: self.yes,
            attach: self.attach,
        }
    }
}

impl RemoteCommand {
    /// The command's name, for its messages: `remote ps`.
    pub fn name(&self) -> &'static str {
        match self {
            RemoteCommand::Ps { .. } => "remote ps",
            RemoteCommand::Stop { .. } => "remote stop",
            RemoteCommand::Attach { .. } => "remote attach",
            RemoteCommand::Start { .. } => "remote start",
        }
    }
}

/// What `doctor --surface` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SurfaceChoice {
    Terminal,
    Desktop,
    /// Both. The desktop is checked on top of the terminal's checks, so this
    /// reports what `desktop` does.
    All,
}

impl SurfaceChoice {
    /// The surface whose checks cover the choice.
    pub fn surface(self) -> Surface {
        match self {
            SurfaceChoice::Terminal => Surface::Terminal,
            SurfaceChoice::Desktop | SurfaceChoice::All => Surface::Desktop,
        }
    }
}

#[derive(Subcommand)]
pub enum VisdomCommand {
    /// Check this project's Visdom wiring without launching an agent. Exits
    /// with 1 when a check fails.
    Doctor {
        /// Offer the fixes (asking for each; with --yes, apply all).
        #[arg(long)]
        fix: bool,
        /// Print the findings as JSON.
        #[arg(long)]
        json: bool,
        /// With --fix: apply every fix without asking.
        #[arg(long)]
        yes: bool,
        /// The agent to check (see `visdom --help`).
        #[arg(long, value_enum)]
        agent: Option<Agent>,
        /// The tracing mode to check (see `visdom --help`).
        #[arg(long, value_enum)]
        mode: Option<TracingMode>,
        /// Who pays through the gateway, to check (see `visdom --help`).
        #[arg(long, value_enum)]
        billing: Option<Billing>,
        /// The surface to check: terminal, desktop (the Claude Desktop app,
        /// on top of everything the terminal is checked for) or all.
        /// Default: the one a plain `visdom` would open here.
        #[arg(long, value_enum)]
        surface: Option<SurfaceChoice>,
    },
    /// Print the developer's AI Gateway key for a project: what a launched
    /// agent runs to get, and renew, its key.
    #[command(hide = true)]
    GatewayKey {
        /// The gateway console's address.
        #[arg(long)]
        console: String,
        /// The gateway project's id.
        #[arg(long)]
        project: String,
        /// The kind of key: an ordinary personal key (the project pays) or a
        /// subscription key (Claude Code on your claude.ai login).
        #[arg(long, value_enum, default_value_t = Billing::Project)]
        billing: Billing,
    },
    /// Set the Claude Desktop app up for the AI Gateway, or take it back to
    /// the claude.ai sign-in.
    Desktop {
        #[command(subcommand)]
        command: DesktopCommand,
    },
    /// Print shell commands that send an agent started without `visdom`
    /// through the AI Gateway: `source <(visdom env)`. The key is not in the
    /// output, only the command that gets it.
    Env {
        /// The agent the commands are for (see `visdom --help`).
        #[arg(long, value_enum)]
        agent: Option<Agent>,
    },
    /// Print the addresses of the Visdom suite known here: the tracing
    /// server, and Control Plane, the AI Gateway console, the bazaar MCP
    /// endpoint and the Orchestrator as set in the environment or the user
    /// config, or published by the suite. One `name  address` line per known
    /// endpoint.
    Endpoints {
        /// Print a JSON object (tracing_url, control_plane_url,
        /// ai_gateway_url, bazaar_mcp_url, orchestrator_url; null when not
        /// known) instead.
        #[arg(long)]
        json: bool,
    },
    /// Remote sessions, which run in a pod of Visdom Orchestrator: list
    /// them, start one, stop one, attach to one. macOS and Linux only.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Hand this folder's Claude Code session to a remote session: the
    /// checkout (commits, uncommitted changes, untracked files) and the
    /// conversation go to Visdom Orchestrator, which resumes it in a pod at
    /// the same path. Shows what will be sent and asks first. macOS and
    /// Linux only.
    Push {
        /// The Claude Code session to hand over: a unique prefix of its id.
        /// Default: the one this folder wrote last.
        #[arg(long)]
        session: Option<String>,
        #[command(flatten)]
        args: SessionArgs,
    },
    /// Print what an agent started here with `visdom` is told about Visdom's
    /// tools: the tracing commands, the bazaar MCP server, the AI Gateway —
    /// each only if this session has it. Prints nothing when it has none.
    Instructions {
        /// The agent the text is for (see `visdom --help`).
        #[arg(long, value_enum)]
        agent: Option<Agent>,
        /// The tracing mode it is for (see `visdom --help`).
        #[arg(long, value_enum)]
        mode: Option<TracingMode>,
    },
    /// Log in to Visdom
    Login(LoginArgs),
    /// Log out from Visdom
    Logout,
    /// Credentials for other programs: `auth token` prints a bearer token.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Set up this repository for Visdom: tracing, and
    /// the bazaar MCP server for the agent.
    Init {
        #[command(flatten)]
        args: InitArgs,
    },
    /// Tracing commands: status, check, repo, project, context and the rest.
    Trace {
        #[command(subcommand)]
        command: Command,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> VisdomCli {
        match VisdomCli::try_parse_from(args) {
            Ok(cli) => cli,
            Err(e) => panic!("{args:?} must parse: {e}"),
        }
    }

    #[test]
    fn the_surface_is_an_option_of_the_launch() {
        assert_eq!(
            parse(&["visdom", "--surface", "desktop"]).surface,
            Some(Surface::Desktop)
        );
        assert!(VisdomCli::try_parse_from(["visdom", "--surface", "web"]).is_err());
    }

    #[test]
    fn the_mode_is_an_option_of_the_launch_and_of_doctor() {
        let cli = parse(&["visdom", "--mode", "gateway", "--", "--verbose"]);
        assert_eq!(cli.mode, Some(TracingMode::Gateway));
        assert_eq!(cli.agent_args, ["--verbose"]);
        let cli = parse(&["visdom", "doctor", "--mode", "hooks"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Doctor {
                mode: Some(TracingMode::Hooks),
                ..
            })
        ));
        assert!(VisdomCli::try_parse_from(["visdom", "--mode", "proxy"]).is_err());
    }

    #[test]
    fn who_pays_is_an_option_of_the_launch_init_and_doctor() {
        let cli = parse(&[
            "visdom",
            "--mode",
            "gateway",
            "--billing",
            "subscription",
            "init",
        ]);
        assert_eq!(cli.billing, Some(Billing::Subscription));
        assert!(matches!(cli.command, Some(VisdomCommand::Init { .. })));
        let cli = parse(&["visdom", "doctor", "--billing", "project"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Doctor {
                billing: Some(Billing::Project),
                ..
            })
        ));
        assert!(VisdomCli::try_parse_from(["visdom", "--billing", "free"]).is_err());
    }

    #[test]
    fn the_key_helper_takes_a_console_and_a_project() {
        let cli = parse(&[
            "visdom",
            "gateway-key",
            "--console",
            "https://gw.example.com",
            "--project",
            "p-1",
        ]);
        match cli.command {
            Some(VisdomCommand::GatewayKey {
                console,
                project,
                billing,
            }) => {
                assert_eq!(
                    (console.as_str(), project.as_str(), billing),
                    ("https://gw.example.com", "p-1", Billing::Project)
                );
            }
            _ => panic!("expected gateway-key"),
        }
        let cli = parse(&[
            "visdom",
            "gateway-key",
            "--console",
            "https://gw.example.com",
            "--project",
            "p-1",
            "--billing",
            "subscription",
        ]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::GatewayKey {
                billing: Billing::Subscription,
                ..
            })
        ));
    }

    #[test]
    fn parses_auth_token() {
        let cli = parse(&["visdom", "auth", "token", "--json"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Auth {
                cmd: AuthCmd::Token { json: true, .. }
            })
        ));
    }

    #[test]
    fn parses_endpoints() {
        let cli = parse(&["visdom", "endpoints", "--json"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Endpoints { json: true })
        ));
    }

    #[test]
    fn parses_remote_ps_and_stop() {
        let command = |args: &[&str]| match parse(args).command {
            Some(VisdomCommand::Remote { command }) => command,
            _ => panic!("expected remote"),
        };
        assert_eq!(
            command(&["visdom", "remote", "ps"]),
            RemoteCommand::Ps { json: false }
        );
        assert_eq!(
            command(&["visdom", "remote", "ps", "--json"]),
            RemoteCommand::Ps { json: true }
        );
        assert_eq!(
            command(&["visdom", "remote", "stop", "0194a", "--yes"]),
            RemoteCommand::Stop {
                id: "0194a".into(),
                yes: true
            }
        );
        assert_eq!(
            command(&["visdom", "remote", "stop", "0194a"]).name(),
            "remote stop"
        );
        // Which session to stop is never guessed.
        assert!(VisdomCli::try_parse_from(["visdom", "remote", "stop"]).is_err());
        assert!(VisdomCli::try_parse_from(["visdom", "remote"]).is_err());
    }

    #[test]
    fn parses_remote_start() {
        let command = |args: &[&str]| match parse(args).command {
            Some(VisdomCommand::Remote { command }) => command,
            _ => panic!("expected remote"),
        };
        assert_eq!(
            command(&[
                "visdom",
                "remote",
                "start",
                "--agent",
                "coder",
                "--project",
                "alpha",
                "--title",
                "Explore",
                "--yes",
                "--attach",
            ]),
            RemoteCommand::Start {
                args: SessionArgs {
                    agent: Some("coder".into()),
                    project: Some("alpha".into()),
                    title: Some("Explore".into()),
                    yes: true,
                    attach: true,
                }
            }
        );
        let bare = command(&["visdom", "remote", "start"]);
        assert_eq!(
            bare,
            RemoteCommand::Start {
                args: SessionArgs::default()
            }
        );
        assert_eq!(bare.name(), "remote start");
        // It hands over no conversation, so it takes no session.
        assert!(
            VisdomCli::try_parse_from(["visdom", "remote", "start", "--session", "12ab"]).is_err()
        );
    }

    #[test]
    fn parses_push() {
        let cli = parse(&[
            "visdom",
            "push",
            "--session",
            "12ab",
            "--agent",
            "coder",
            "--project",
            "alpha",
            "--title",
            "Fix it",
            "--yes",
            "--attach",
        ]);
        match cli.command {
            Some(VisdomCommand::Push {
                session,
                args:
                    SessionArgs {
                        agent,
                        project,
                        title,
                        yes,
                        attach,
                    },
            }) => {
                assert_eq!(session.as_deref(), Some("12ab"));
                assert_eq!(agent.as_deref(), Some("coder"));
                assert_eq!(project.as_deref(), Some("alpha"));
                assert_eq!(title.as_deref(), Some("Fix it"));
                assert!(yes && attach);
            }
            _ => panic!("expected push"),
        }
        assert!(matches!(
            parse(&["visdom", "push"]).command,
            Some(VisdomCommand::Push {
                session: None,
                args: SessionArgs {
                    agent: None,
                    project: None,
                    title: None,
                    yes: false,
                    attach: false
                }
            })
        ));
    }

    #[test]
    fn parses_trace_auth_token() {
        let cli = parse(&["visdom", "trace", "auth", "token"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Trace {
                command: Command::Auth { .. }
            })
        ));
    }

    #[test]
    fn command_definition_is_consistent() {
        use clap::CommandFactory;
        VisdomCli::command().debug_assert();
    }

    #[test]
    fn parses_trace_status() {
        let cli = parse(&["visdom", "trace", "status"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Trace {
                command: Command::Status { .. }
            })
        ));
    }

    #[test]
    fn parses_hidden_trace_stream() {
        let cli = parse(&["visdom", "trace", "stream", "--event", "stop"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Trace {
                command: Command::Stream { .. }
            })
        ));
    }

    #[test]
    fn bare_visdom_with_agent_args() {
        let cli = parse(&["visdom", "--agent", "codex", "--", "--model", "x"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.agent, Some(Agent::Codex));
        assert_eq!(cli.agent_args, ["--model", "x"]);
    }

    #[test]
    fn bare_visdom_without_arguments() {
        let cli = parse(&["visdom"]);
        assert!(cli.command.is_none());
        assert!(cli.agent.is_none() && !cli.yes && cli.agent_args.is_empty());
    }

    #[test]
    fn parses_doctor_json() {
        let cli = parse(&["visdom", "doctor", "--json"]);
        assert!(matches!(
            cli.command,
            Some(VisdomCommand::Doctor {
                json: true,
                fix: false,
                yes: false,
                agent: None,
                mode: None,
                billing: None,
                surface: None
            })
        ));
    }

    #[test]
    fn init_takes_tracevault_init_flags() {
        let cli = parse(&["visdom", "init", "--agent", "codex", "--no-gitignore"]);
        match cli.command {
            Some(VisdomCommand::Init { args }) => {
                assert_eq!(args.agent, Agent::Codex);
                assert!(args.no_gitignore);
            }
            _ => panic!("expected init"),
        }
    }

    #[test]
    fn desktop_config_and_reset_parse() {
        let command = |args: &[&str]| match parse(args).command {
            Some(VisdomCommand::Desktop { command }) => command,
            _ => panic!("expected desktop"),
        };
        assert_eq!(
            command(&["visdom", "desktop", "config"]),
            DesktopCommand::Config { print: false }
        );
        assert_eq!(
            command(&["visdom", "desktop", "config", "--print"]),
            DesktopCommand::Config { print: true }
        );
        assert_eq!(
            command(&["visdom", "desktop", "reset"]),
            DesktopCommand::Reset
        );
    }
}
