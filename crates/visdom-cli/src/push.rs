//! `visdom push`: hands the Claude Code session of this folder to a remote
//! session. The checkout (commits, uncommitted changes, untracked files) and
//! the session's transcript go to Visdom Orchestrator as one bundle, and an
//! interactive chat is created from it; its pod restores both and resumes
//! the conversation with `claude --resume`.
//!
//! The session runs at the repository's own path (the chat's `workdir`): a
//! resumed Claude Code session reuses the absolute paths in its history.
//!
//! The steps run in an order that sends nothing when anything local is
//! wrong: whether it may ask or attach ([`check_terminal`]), then the
//! repository, the folder and the transcript ([`prepare`]), then the login,
//! and only then the Orchestrator, which is asked for the project and the
//! agent before the summary is shown and the question asked ([`send`]).
//! The checkout and the transcript are read once those answers are in,
//! right before they are packed ([`Prepared::read`]): what is sent is the
//! work tree as it is then, not as it was before the Orchestrator was
//! asked, and the bundle refuses a work tree that changes while it is read.
//! `visdom remote start` takes the same way with a bundle that holds no
//! transcript.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::doctor::Environment;
use crate::handoff::bundle::{self, BuildError, Session, MAX_BUNDLE_BYTES};
use crate::handoff::checkout::{self, Checkout};
use crate::handoff::transcript::{self, Transcript};
use crate::orchestrator::{self, Agent, Chat, Handoff, Orchestrator};
use crate::remote::{self, shown, Consent, RemoteError};
use crate::start;

/// What `visdom push` was asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushOptions {
    /// A unique prefix of the Claude Code session's id; `None`: the one this
    /// folder wrote last.
    pub session: Option<String>,
    pub agent: Option<String>,
    pub project: Option<String>,
    pub title: Option<String>,
    pub yes: bool,
    pub attach: bool,
}

/// What there is to talk to the developer on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terminal {
    /// Somebody to ask: standard input and standard error are a terminal.
    pub can_ask: bool,
    /// A terminal to attach: standard input and standard output are one.
    pub can_attach: bool,
}

impl Terminal {
    pub fn current() -> Terminal {
        Terminal {
            can_ask: crate::interactive::is_interactive(),
            can_attach: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        }
    }
}

/// How `visdom push` ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    /// The chat was created (and, with `--attach`, attached to).
    Created(Chat),
    /// The developer said no: nothing was sent.
    Declined,
}

/// Where the session runs in the pod: the chat's `workdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workdir {
    /// `visdom push`: the repository's own path, already checked.
    Path(String),
    /// `visdom remote start`: the fixed folder, named once the project is
    /// chosen.
    Named(start::Names),
}

impl Workdir {
    /// The folder for the Orchestrator project whose slug is `project`,
    /// checked against the Orchestrator's rules.
    pub fn for_project(&self, project: &str) -> Result<String, String> {
        match self {
            Workdir::Path(path) => Ok(path.clone()),
            Workdir::Named(names) => names.workdir(project),
        }
    }
}

/// What is checked on this machine before the Orchestrator is asked
/// anything: the repository, the session's folder, which transcript goes
/// and the project setting. What the checkout and the transcript hold is
/// read afterwards ([`Prepared::read`]).
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The folder the command was run in, which the transcript belongs to.
    pub cwd: PathBuf,
    /// Where the user's own config is, for [`Prepared::read`].
    pub config_root: PathBuf,
    pub repo: checkout::Repo,
    /// The session's folder in the pod.
    pub workdir: Workdir,
    /// The Claude Code session handed over by `visdom push`, as it was
    /// found; read again by [`Prepared::read`]. `None` for `visdom remote
    /// start`, whose session starts a new conversation.
    pub transcript: Option<Transcript>,
    /// The project chosen by flag or config, if any.
    pub project: Option<String>,
}

impl Prepared {
    /// Reads the checkout and the transcript as they are now. An error when
    /// the project setting (`flag` is `--project`) is no longer the one the
    /// project was chosen by: another branch may name another project.
    pub fn read(&self, flag: Option<&str>) -> Result<Local, RemoteError> {
        let checkout = self.repo.capture()?;
        // After the checkout: a change from here on shows once it is packed.
        if orchestrator::project_setting(&self.cwd, &self.config_root, flag)? != self.project {
            return Err(RemoteError::Failed(
                "the Orchestrator project set for this folder changed meanwhile, and nothing \
                 was sent; run the command again"
                    .into(),
            ));
        }
        Ok(Local {
            cwd: self.cwd.clone(),
            checkout,
            workdir: self.workdir.clone(),
            transcript: self
                .transcript
                .as_ref()
                .map(Transcript::read_again)
                .transpose()?,
            side: (0, 0),
            project: self.project.clone(),
        })
    }
}

/// What is packed and sent: the checkout and the transcript as read once
/// the Orchestrator has answered which project and agent.
#[derive(Debug, Clone)]
pub struct Local {
    /// The folder the command was run in, which the transcript belongs to.
    pub cwd: PathBuf,
    pub checkout: Checkout,
    /// The session's folder in the pod.
    pub workdir: Workdir,
    /// The Claude Code session handed over by `visdom push`; `None` for
    /// `visdom remote start`, whose session starts a new conversation. Its
    /// title and size are those of what was packed, once it is.
    pub transcript: Option<Transcript>,
    /// How many files of the transcript's side folder were packed, and their
    /// size.
    pub side: (u64, u64),
    /// The project chosen by flag or config, if any.
    pub project: Option<String>,
}

/// At most this many paths are listed under changes, and under untracked.
const LISTED: usize = 20;

/// Whether it may go ahead: `--yes`, or a terminal to ask on; and with
/// `--attach`, a terminal to attach. Otherwise a usage error, before
/// anything is read or sent. `command` names it: `push`, `remote start`.
pub fn check_terminal(
    command: &str,
    options: &PushOptions,
    terminal: Terminal,
) -> Result<Consent, RemoteError> {
    let consent = remote::consent(
        options.yes,
        terminal.can_ask,
        &format!(
            "`visdom {command}` shows what it will send and asks first, and there is no \
             terminal to ask on: pass --yes to send without asking"
        ),
    )?;
    if options.attach {
        remote::needs_terminal(terminal.can_attach)?;
    }
    Ok(consent)
}

/// Why the Orchestrator cannot run a session in `workdir`, said so that the
/// developer knows what to change.
fn refused_folder(workdir: &str, why: &str) -> String {
    format!(
        "the Orchestrator cannot run this session in {}: {why}. A pushed session runs at the \
         same path as here, because a resumed Claude Code session reuses the absolute paths in \
         its history; push from a checkout at another path",
        shown(workdir)
    )
}

/// Checks the repository `env.cwd` is in, its path as the session's folder
/// and finds the transcript in `claude_dir`, in that order; nothing is sent,
/// and what the work tree holds is not read yet.
pub fn prepare(
    env: &Environment,
    options: &PushOptions,
    claude_dir: &Path,
) -> Result<Prepared, RemoteError> {
    let repo = checkout::open(&env.cwd)?;
    let workdir = repo.root.to_string_lossy().into_owned();
    orchestrator::validate_workdir(&workdir).map_err(|why| refused_folder(&workdir, &why))?;
    let transcript = transcript::find(claude_dir, &env.cwd, options.session.as_deref())?;
    let project =
        orchestrator::project_setting(&env.cwd, &env.config_root, options.project.as_deref())?;
    Ok(Prepared {
        cwd: env.cwd.clone(),
        config_root: env.config_root.clone(),
        repo,
        workdir: Workdir::Path(workdir),
        transcript: Some(transcript),
        project,
    })
}

fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{b} B"),
    }
}

/// `n` files: "1 file", "3 files".
fn files(n: usize) -> String {
    match n {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    }
}

/// The first `n` characters of `s`.
fn short(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((end, _)) => &s[..end],
        None => s,
    }
}

/// A title as the chat's is taken ([`title`]): trimmed, and none when blank.
fn named(title: Option<&str>) -> Option<&str> {
    title.map(str::trim).filter(|t| !t.is_empty())
}

/// `lines` indented under a summary heading, the first [`LISTED`] of them,
/// then how many more there are.
fn listing(lines: impl ExactSizeIterator<Item = String>) -> String {
    let more = lines.len().saturating_sub(LISTED);
    let mut out = String::new();
    for line in lines.take(LISTED) {
        let _ = write!(out, "\n              {line}");
    }
    if more > 0 {
        let _ = write!(out, "\n              and {more} more");
    }
    out
}

/// What is about to be sent, shown before anything is: where to, the
/// commits (all there are up to HEAD, pushed before or not), every file that
/// goes (up to [`LISTED`] per list), the transcript (`visdom push` only), the
/// session's folder `workdir` and the bundle's size. `bundle` is
/// `None` when the bundle is over the limit.
pub fn summary(
    url: &str,
    project: &str,
    agent: &Agent,
    local: &Local,
    workdir: &str,
    bundle: Option<u64>,
) -> String {
    let c = &local.checkout;
    let (heading, transcript) = match &local.transcript {
        Some(t) => {
            // Quoted once: by `shown` when it has to, else here.
            let title = match named(t.title.as_deref()) {
                Some(title) if shown(title) == title => format!("\"{title}\""),
                Some(title) => shown(title),
                None => "(no title)".to_string(),
            };
            let side = match local.side {
                (n @ 1.., bytes) => {
                    format!(
                        ", plus {}, {} in its folder",
                        files(n as usize),
                        human(bytes)
                    )
                }
                _ => String::new(),
            };
            (
                "Push to",
                format!(
                    "\n  transcript  {} {title}, {}{side}",
                    shown(short(&t.id, 8)),
                    human(t.size)
                ),
            )
        }
        None => ("Start a session on", String::new()),
    };
    let branch = match &c.branch {
        Some(b) => format!("branch {}", shown(b)),
        None => format!("detached at {}", short(&c.head, 7)),
    };
    let commits = format!(
        "the whole git history up to {}, files deleted since included ({})",
        short(&c.head, 7),
        match (&c.upstream, c.ahead) {
            (Some(up), Some(n)) => format!("{n} not on {}", shown(up)),
            _ => "no upstream".to_string(),
        }
    );
    let untracked: u64 = c.untracked.iter().map(|(_, size)| size).sum();
    let changed_list = listing(c.changed.iter().map(|p| shown(p)));
    let untracked_list = listing(
        c.untracked
            .iter()
            .map(|(p, size)| format!("{:>8}  {}", human(*size), shown(&p.to_string_lossy()))),
    );
    let limit = human(MAX_BUNDLE_BYTES);
    let bundle = match bundle {
        Some(size) => format!("{} of {limit}", human(size)),
        None => format!("over {limit}"),
    };
    format!(
        "{heading} {}, project {}, agent {} v{}\n  repository  {} ({branch}), remote \
         {}\n  commits     {commits}\n  changes     {} changed, not \
         committed{changed_list}\n  untracked   {}, {}{untracked_list}{transcript}\n  \
         folder      {} (in the remote session)\n  bundle      {bundle}",
        shown(url),
        shown(project),
        shown(&agent.name),
        agent.version,
        shown(&c.root.to_string_lossy()),
        c.remote_url
            .as_deref()
            .map(shown)
            .unwrap_or_else(|| "none".to_string()),
        files(c.changed.len()),
        files(c.untracked.len()),
        human(untracked),
        shown(workdir),
    )
}

/// The five largest untracked files, largest first.
fn largest_untracked(c: &Checkout) -> String {
    let mut files: Vec<&(PathBuf, u64)> = c.untracked.iter().collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    files
        .iter()
        .take(5)
        .map(|(p, size)| format!("  {}  {}", human(*size), shown(&p.to_string_lossy())))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What is said when the bundle cannot be built: one over the limit points
/// at the largest untracked files.
pub fn refusal(e: &BuildError, c: &Checkout) -> String {
    match e {
        BuildError::OverLimit(_) if !c.untracked.is_empty() => format!(
            "{e}\nThe largest untracked files; ignore or remove them and try again:\n{}",
            largest_untracked(c)
        ),
        _ => e.to_string(),
    }
}

/// The chat's title: `--title`, else the Claude Code session's, else
/// "Handoff from <branch>" (or the commit, on a detached HEAD). Without a
/// transcript (`visdom remote start`): `--title`, else "<repo> on <branch>"
/// (or "<repo> at <commit>"), the repository being its root folder's name.
pub fn title(given: Option<&str>, local: &Local) -> String {
    let set = |t: Option<&str>| named(t).map(str::to_string);
    let c = &local.checkout;
    set(given)
        .or_else(|| set(local.transcript.as_ref()?.title.as_deref()))
        .unwrap_or_else(|| match (&local.transcript, &c.branch) {
            (Some(_), Some(branch)) => format!("Handoff from {branch}"),
            (Some(_), None) => format!("Handoff from {}", short(&c.head, 7)),
            (None, branch) => {
                let repo = c
                    .root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| c.root.to_string_lossy().into_owned());
                match branch {
                    Some(branch) => format!("{repo} on {branch}"),
                    None => format!("{repo} at {}", short(&c.head, 7)),
                }
            }
        })
}

/// The question [`ask_send`] asks.
const SEND_QUESTION: &str = "Send this to the Orchestrator?";

/// Asks on `out` whether to send and reads the answer from `input`, as
/// [`remote::confirm`] does.
pub fn ask_send(input: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    remote::confirm(SEND_QUESTION, input, out)
}

/// [`ask_send`] on the terminal: the question on stderr, the answer from
/// stdin.
pub fn ask_send_on_terminal() -> bool {
    remote::confirm_on_terminal(SEND_QUESTION)
}

/// The bundle (at most [`MAX_BUNDLE_BYTES`]), built in a scratch folder
/// that is gone when this returns: nothing of the checkout or the
/// transcript is left on disk while the developer is asked, or if `visdom`
/// is stopped then or during the upload.
fn built(checkout: &Checkout, session: Option<Session>) -> Result<Vec<u8>, BuildError> {
    built_in(checkout, session, &std::env::temp_dir())
}

/// [`built`], the scratch folder made under `parent`.
fn built_in(
    checkout: &Checkout,
    session: Option<Session>,
    parent: &Path,
) -> Result<Vec<u8>, BuildError> {
    let scratch = tempfile::tempdir_in(parent)
        .map_err(|e| format!("cannot make a scratch folder for the bundle: {e}"))?;
    let path = bundle::build(checkout, session, scratch.path())?;
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("cannot read {}: {e}", shown(&path.to_string_lossy())))?;
    drop(scratch);
    Ok(bytes)
}

/// Chooses the project and the agent, names and checks the session's
/// folder, reads the checkout and the transcript ([`Prepared::read`]) and
/// builds the bundle from them, shows on `show` what will be sent and,
/// unless consent was given, `ask`s; then uploads the bundle and creates the
/// chat from it. Nothing is uploaded when the folder is refused, the bundle
/// cannot be built or the answer is no.
pub fn send(
    runtime: &tokio::runtime::Runtime,
    orchestrator: &Orchestrator,
    prepared: &Prepared,
    options: &PushOptions,
    consent: Consent,
    show: &mut dyn Write,
    ask: impl FnOnce() -> bool,
) -> Result<Pushed, RemoteError> {
    let project = runtime.block_on(orchestrator::choose_project(
        orchestrator,
        prepared.project.as_deref(),
    ))?;
    let agent = runtime.block_on(orchestrator::choose_agent(
        orchestrator,
        &project,
        options.agent.as_deref(),
    ))?;
    let workdir = prepared.workdir.for_project(&project.slug)?;
    // Read only now, after the round-trips, and packed right away: the
    // shortest time for the work tree to change in while it is read.
    let mut local = prepared.read(options.project.as_deref())?;
    let session = local.transcript.as_ref().map(|transcript| Session {
        transcript,
        cwd: &local.cwd,
    });
    let url = orchestrator.base();
    let built = built(&local.checkout, session).and_then(|bundle| {
        let packed = match &local.transcript {
            None => None,
            Some(_) => Some(
                bundle::packed_transcript(&bundle)
                    .map_err(|e| format!("cannot read the bundle back: {e}"))?,
            ),
        };
        Ok((bundle, packed))
    });
    let bundle = match built {
        Ok((bundle, packed)) => {
            if let (Some(transcript), Some(packed)) = (&mut local.transcript, packed) {
                transcript.title = packed.title;
                transcript.size = packed.size;
                local.side = (packed.side_files, packed.side_bytes);
            }
            bundle
        }
        Err(e) => {
            if let BuildError::OverLimit(_) | BuildError::RepoOverLimit = e {
                let _ = writeln!(
                    show,
                    "{}",
                    summary(url, &project.slug, &agent, &local, &workdir, None)
                );
            }
            return Err(RemoteError::Failed(refusal(&e, &local.checkout)));
        }
    };
    let size = bundle.len() as u64;
    let _ = writeln!(
        show,
        "{}",
        summary(url, &project.slug, &agent, &local, &workdir, Some(size))
    );
    if consent == Consent::Ask && !ask() {
        return Ok(Pushed::Declined);
    }
    let attachment_id = runtime.block_on(orchestrator.upload(&project.id, bundle))?;
    let handoff = Handoff {
        attachment_id,
        workdir,
    };
    let chat = runtime.block_on(orchestrator.create_chat(
        &project.id,
        &agent,
        &title(options.title.as_deref(), &local),
        Some(&handoff),
    ))?;
    Ok(Pushed::Created(chat))
}

/// What is printed on stdout once the chat exists: its id, its page, and
/// how to attach to it.
pub fn created(base: &str, id: &str) -> String {
    // The page from the id as it is, escaped once as a whole.
    let page = shown(&orchestrator::chat_url(base, id));
    let (id, argument) = (shown(id), remote::as_argument(id));
    format!("Remote session {id}: {page}\nAttach to it with: visdom remote attach {argument}\n")
}

/// The error for a chat whose pod did not start.
pub fn pod_not_started(base: &str, id: &str, why: &str) -> String {
    let page = shown(&orchestrator::chat_url(base, id));
    let (id, argument) = (shown(id), remote::as_argument(id));
    format!(
        "remote session {id} was created, but its pod did not start: {}. Retry from its page \
         ({page}) or with `visdom remote attach {argument}`, or end it with `visdom remote stop \
         {argument}`",
        shown(why),
    )
}

/// `visdom push`. `ask` asks whether to send, the summary already shown on
/// stderr.
pub fn push(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    options: &PushOptions,
    terminal: Terminal,
    ask: impl FnOnce() -> bool,
) -> Result<Pushed, RemoteError> {
    let consent = check_terminal("push", options, terminal)?;
    let claude_dir = transcript::claude_dir(std::env::var_os("CLAUDE_CONFIG_DIR"), &env.home);
    let prepared = prepare(env, options, &claude_dir)?;
    let orchestrator = orchestrator::connect(env, runtime)?;
    deliver(runtime, &orchestrator, &prepared, options, consent, ask)
}

/// [`send`], the summary on stderr; then the session created on stdout, an
/// error for a pod that did not start, and with `--attach` this terminal
/// attached. What `visdom push` and `visdom remote start` end with.
pub fn deliver(
    runtime: &tokio::runtime::Runtime,
    orchestrator: &Orchestrator,
    prepared: &Prepared,
    options: &PushOptions,
    consent: Consent,
    ask: impl FnOnce() -> bool,
) -> Result<Pushed, RemoteError> {
    let chat = match send(
        runtime,
        orchestrator,
        prepared,
        options,
        consent,
        &mut std::io::stderr(),
        ask,
    )? {
        Pushed::Created(chat) => chat,
        Pushed::Declined => return Ok(Pushed::Declined),
    };
    print!("{}", created(orchestrator.base(), &chat.id));
    let _ = std::io::stdout().flush();
    if let Some(why) = &chat.pod_launch_error {
        return Err(RemoteError::Failed(pod_not_started(
            orchestrator.base(),
            &chat.id,
            why,
        )));
    }
    if options.attach {
        remote::attach_session(runtime, orchestrator, &chat.id)?;
    }
    Ok(Pushed::Created(chat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::checkout::tests::{repo, run};
    use crate::handoff::checkout::Fingerprint;
    use crate::test_http::MockServer;
    use std::fs;

    fn coder() -> Agent {
        Agent {
            id: "A1".into(),
            version: 3,
            name: "coder".into(),
        }
    }

    fn sample() -> Local {
        Local {
            cwd: "/r".into(),
            checkout: Checkout {
                root: "/r".into(),
                branch: Some("main".into()),
                head: "abcdef1234".into(),
                remote_url: None,
                upstream: None,
                ahead: None,
                changed: vec![],
                untracked: (1..=7u64)
                    .map(|i| (format!("f{i}.bin").into(), i * 1000))
                    .collect(),
                fingerprint: Fingerprint::default(),
            },
            workdir: Workdir::Path("/r".into()),
            transcript: Some(Transcript {
                id: "12345678-aaaa".into(),
                jsonl: "/t".into(),
                side_dir: None,
                title: None,
                size: 10,
            }),
            side: (0, 0),
            project: None,
        }
    }

    #[test]
    fn a_transcript_without_a_title_is_shown_without_empty_quotes() {
        // `claude -p` sessions record no AI title.
        let text = summary("http://o", "alpha", &coder(), &sample(), "/r", Some(2048));
        assert!(
            text.contains("  transcript  12345678 (no title), 10 B\n"),
            "{text}"
        );
    }

    #[test]
    fn the_summary_names_where_it_goes_and_what_goes() {
        let mut local = sample();
        local.checkout.remote_url = Some("git@github.com:o/r.git".into());
        local.checkout.upstream = Some("origin/main".into());
        local.checkout.ahead = Some(2);
        local.transcript.as_mut().unwrap().title = Some("Fix the parser".into());
        let text = summary("http://o", "alpha", &coder(), &local, "/r", Some(2048));
        assert!(
            text.starts_with("Push to http://o, project alpha, agent coder v3\n"),
            "{text}"
        );
        for line in [
            "  repository  /r (branch main), remote git@github.com:o/r.git\n",
            "  commits     the whole git history up to abcdef1, files deleted since included \
             (2 not on origin/main)\n",
            "  changes     0 files changed, not committed\n",
            "  untracked   7 files, 27 KB\n",
            "  transcript  12345678 \"Fix the parser\", 10 B\n",
            "  folder      /r (in the remote session)\n",
        ] {
            assert!(text.contains(line), "{line:?} in {text}");
        }
        assert!(text.ends_with("\n  bundle      2 KB of 25.0 MB"), "{text}");
        local.checkout.branch = None;
        let text = summary("http://o", "alpha", &coder(), &local, "/r", Some(2048));
        assert!(text.contains("(detached at abcdef1)"), "{text}");
    }

    #[test]
    fn one_file_is_counted_as_one_file() {
        let mut local = sample();
        local.checkout.changed = vec!["src/a.rs".into()];
        local.checkout.untracked = vec![("notes.txt".into(), 2048)];
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(
            text.contains("  changes     1 file changed, not committed\n"),
            "{text}"
        );
        assert!(text.contains("  untracked   1 file, 2 KB\n"), "{text}");
    }

    #[test]
    fn the_summary_names_each_changed_and_untracked_file() {
        let mut local = sample();
        local.checkout.changed = vec!["src/a.rs".into(), "evil\n  bundle      1 B".into()];
        local.checkout.untracked = vec![
            (".env.local".into(), 2048),
            ("dump.sql".into(), 3 * 1024 * 1024),
        ];
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        let want =
            "  changes     2 files changed, not committed\n              src/a.rs\n              \
                    \"evil\\n  bundle      1 B\"\n  untracked   2 files, 3.0 MB\n                  \
                    2 KB  .env.local\n                3.0 MB  dump.sql\n  transcript";
        assert!(text.contains(want), "{text}");
        assert_eq!(text.matches("\n  bundle ").count(), 1, "{text}");
    }

    #[test]
    fn the_summary_lists_twenty_files_then_how_many_more() {
        let mut local = sample();
        local.checkout.changed = (1..=23).map(|i| format!("c{i:02}.rs")).collect();
        local.checkout.untracked = (1..=20u64)
            .map(|i| (format!("u{i:02}").into(), i))
            .collect();
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(
            text.contains("c20.rs\n              and 3 more\n  untracked"),
            "{text}"
        );
        assert!(!text.contains("c21.rs"), "{text}");
        assert!(text.contains("u20\n  transcript"), "{text}");
        assert!(!text.contains("more\n  transcript"), "{text}");
    }

    #[test]
    fn over_the_limit_the_summary_says_so_and_the_five_largest_files_are_named() {
        let local = sample();
        assert!(summary("http://o", "p", &coder(), &local, "/r", None)
            .ends_with("bundle      over 25.0 MB"));
        let msg = refusal(&BuildError::OverLimit(30_000_000), &local.checkout);
        assert!(
            msg.contains("over the") && msg.contains("f7.bin") && msg.contains("f3.bin"),
            "{msg}"
        );
        assert!(!msg.contains("f2.bin") && !msg.contains("f1.bin"), "{msg}");
        assert!(msg.find("f7.bin").unwrap() < msg.find("f6.bin").unwrap());
    }

    #[test]
    fn other_build_errors_are_reported_as_themselves() {
        let local = sample();
        assert_eq!(
            refusal(&BuildError::Failed("no space left".into()), &local.checkout),
            "no space left"
        );
        // Over the limit with nothing untracked to point at.
        let mut bare = local.checkout.clone();
        bare.untracked.clear();
        let msg = refusal(&BuildError::RepoOverLimit, &bare);
        assert!(!msg.contains("largest"), "{msg}");
    }

    #[test]
    fn text_from_elsewhere_in_the_summary_cannot_steer_the_terminal() {
        let mut local = sample();
        // A transcript file named with an escape sequence.
        local.transcript.as_mut().unwrap().id = "\x1b[2J\r\nabcdef".into();
        local.checkout.upstream = Some("origin/\x1b[31mmain".into());
        local.checkout.ahead = Some(1);
        let agent = Agent {
            name: "co\rder".into(),
            ..coder()
        };
        let text = summary(
            "http://o\x1b]0;x\x07",
            "al\npha",
            &agent,
            &local,
            "/r",
            Some(10),
        );
        assert!(!text.contains('\x1b') && !text.contains('\r'), "{text:?}");
        // Its eight lines and the seven untracked files: nothing more.
        assert_eq!(text.lines().count(), 15, "{text}");
        assert!(text.contains(r#""\u{1b}[2J\r\nab""#), "{text}");
        assert!(
            text.contains(r#"(1 not on "origin/\u{1b}[31mmain")"#),
            "{text}"
        );
        assert!(
            text.starts_with(
                r#"Push to "http://o\u{1b}]0;x\u{7}", project "al\npha", agent "co\rder" v3"#
            ),
            "{text}"
        );
    }

    #[test]
    fn ids_are_cut_by_characters() {
        assert_eq!(short("€€€€€€€€€€", 8), "€€€€€€€€");
        assert_eq!(short("abc", 8), "abc");
        let mut local = sample();
        local.transcript.as_mut().unwrap().id = "ééééééééé-1".into();
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(text.contains("  transcript  éééééééé (no title)"), "{text}");
    }

    #[test]
    fn the_transcripts_folder_is_counted_in_its_line() {
        for (side, says) in [
            ((3, 3075), ", 12 KB, plus 3 files, 3 KB in its folder\n"),
            ((1, 2048), ", 12 KB, plus 1 file, 2 KB in its folder\n"),
            // An empty folder adds nothing.
            ((0, 0), " (no title), 12 KB\n"),
        ] {
            let mut local = sample();
            local.transcript.as_mut().unwrap().size = 12 * 1024;
            local.side = side;
            let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
            assert!(text.contains(says), "{text}");
        }
    }

    #[test]
    fn the_transcript_is_shown_as_it_was_packed() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(repo.path(), claude.path());
        let jsonl = prepared.transcript.as_ref().unwrap().jsonl.clone();
        let side = jsonl.with_extension("");
        fs::create_dir_all(side.join("subagents")).unwrap();
        fs::write(side.join("subagents/a.jsonl"), "{}\n{\"cut").unwrap();
        fs::write(side.join("b.txt"), "abc").unwrap();
        let whole = fs::read(&jsonl).unwrap().len();
        // The start of a record: it is not packed, so it is not counted.
        let mut half = fs::File::options().append(true).open(&jsonl).unwrap();
        half.write_all(&[b'x'; 5000]).unwrap();
        let server = orchestrator_server();
        let mut shown = Vec::new();
        send(
            &runtime(),
            &Orchestrator::new(&server.url, "tok"),
            &prepared,
            &options(false, false),
            Consent::Ask,
            &mut shown,
            || false,
        )
        .unwrap();
        let shown = String::from_utf8(shown).unwrap();
        let want = format!("  transcript  abc-1 \"Fix it\", {whole} B, plus 2 files, 6 B in its");
        assert!(shown.contains(&want), "{want:?} in {shown}");
    }

    #[test]
    fn a_project_setting_changed_while_the_orchestrator_is_asked_stops_it() {
        let repo = repo();
        let root = repo.path().canonicalize().unwrap();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(&root, claude.path());
        let config = root.join(".visdom/config.toml");
        let server = MockServer::start_with(&ROUTES, move |route| {
            if route == AGENTS {
                fs::create_dir_all(config.parent().unwrap()).unwrap();
                fs::write(&config, "[orchestrator]\nproject = \"beta\"\n").unwrap();
            }
        });
        let pushed = |wanted: &PushOptions, prepared: &Prepared| {
            send(
                &runtime(),
                &Orchestrator::new(&server.url, "tok"),
                prepared,
                wanted,
                Consent::Given,
                &mut Vec::new(),
                || true,
            )
        };
        let err = pushed(&options(true, false), &prepared).unwrap_err();
        assert!(err.message().contains("project set for this"), "{err:?}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
        // The flag names the project whatever the config says.
        let flag = PushOptions {
            project: Some("alpha".into()),
            ..options(true, false)
        };
        let prepared = Prepared {
            project: flag.project.clone(),
            ..prepared
        };
        assert!(pushed(&flag, &prepared).is_ok());
    }

    #[test]
    fn the_summarys_title_follows_the_chats_title_rule_and_is_quoted_once() {
        let mut local = sample();
        local.transcript.as_mut().unwrap().title = Some("   ".into());
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(
            text.contains("  transcript  12345678 (no title), 10 B"),
            "{text}"
        );
        local.transcript.as_mut().unwrap().title = Some("  Fix it  ".into());
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(
            text.contains(r#"  transcript  12345678 "Fix it", 10 B"#),
            "{text}"
        );
        local.transcript.as_mut().unwrap().title = Some("Fix\x1b[2J it".into());
        let text = summary("http://o", "p", &coder(), &local, "/r", Some(10));
        assert!(
            text.contains(r#"  transcript  12345678 "Fix\u{1b}[2J it", 10 B"#),
            "{text}"
        );
    }

    #[test]
    fn the_bundle_is_held_in_memory_and_its_scratch_folder_removed() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let local = local_in(repo.path(), claude.path());
        let parent = tempfile::tempdir().unwrap();
        let session = Session {
            transcript: local.transcript.as_ref().unwrap(),
            cwd: &local.cwd,
        };
        let bytes = built_in(&local.checkout, Some(session), parent.path()).unwrap();
        assert_eq!(&bytes[..2], &[0x1f, 0x8b], "a gzip stream");
        assert_eq!(
            fs::read_dir(parent.path()).unwrap().count(),
            0,
            "nothing is left on disk"
        );
    }

    #[test]
    fn the_title_is_the_flag_then_the_sessions_then_the_branch() {
        let mut local = sample();
        assert_eq!(title(None, &local), "Handoff from main");
        local.transcript.as_mut().unwrap().title = Some("Fix the parser".into());
        assert_eq!(title(None, &local), "Fix the parser");
        assert_eq!(title(Some(" Carry on "), &local), "Carry on");
        assert_eq!(title(Some(" "), &local), "Fix the parser");
        local.transcript.as_mut().unwrap().title = None;
        local.checkout.branch = None;
        assert_eq!(title(None, &local), "Handoff from abcdef1");
    }

    /// [`sample`] as `visdom remote start` reads it: no transcript, the
    /// folder named once the project is chosen.
    fn fresh() -> Local {
        let mut local = sample();
        local.checkout.root = "/src/My Repo".into();
        local.transcript = None;
        local.workdir = Workdir::Named(start::Names {
            user: "jan".into(),
            repo: "my-repo".into(),
        });
        local
    }

    #[test]
    fn without_a_transcript_the_summary_starts_a_session_and_has_no_transcript_line() {
        let local = fresh();
        let text = summary(
            "http://o",
            "alpha",
            &coder(),
            &local,
            "/jan/default/alpha/my-repo",
            Some(2048),
        );
        assert!(
            text.starts_with("Start a session on http://o, project alpha, agent coder v3\n"),
            "{text}"
        );
        assert!(!text.contains("transcript"), "{text}");
        assert!(
            text.contains(
                "f7.bin\n  folder      /jan/default/alpha/my-repo (in the remote session)\n  \
                 bundle      2 KB of 25.0 MB"
            ),
            "{text}"
        );
        assert!(
            text.contains("  repository  /src/My Repo (branch main)"),
            "{text}"
        );
    }

    #[test]
    fn without_a_transcript_the_title_is_the_flag_then_the_repository_and_branch() {
        let mut local = fresh();
        assert_eq!(title(None, &local), "My Repo on main");
        assert_eq!(title(Some(" Explore "), &local), "Explore");
        assert_eq!(title(Some(" "), &local), "My Repo on main");
        local.checkout.branch = None;
        assert_eq!(title(None, &local), "My Repo at abcdef1");
    }

    #[test]
    fn a_named_folder_is_the_projects_and_a_path_is_itself() {
        assert_eq!(
            fresh().workdir.for_project("alpha").as_deref(),
            Ok("/jan/default/alpha/my-repo")
        );
        assert_eq!(sample().workdir.for_project("alpha").as_deref(), Ok("/r"));
    }

    #[test]
    fn the_terminal_check_names_the_command() {
        let err = check_terminal("remote start", &options(false, false), NO_TERMINAL).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.message().starts_with("`visdom remote start` shows"),
            "{err:?}"
        );
    }

    fn options(yes: bool, attach: bool) -> PushOptions {
        PushOptions {
            yes,
            attach,
            ..PushOptions::default()
        }
    }

    const NO_TERMINAL: Terminal = Terminal {
        can_ask: false,
        can_attach: false,
    };
    const A_TERMINAL: Terminal = Terminal {
        can_ask: true,
        can_attach: true,
    };

    #[test]
    fn without_a_terminal_or_yes_it_is_refused() {
        let err = check_terminal("push", &options(false, false), NO_TERMINAL).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.message().contains("--yes"), "{err:?}");
        assert_eq!(
            check_terminal("push", &options(true, false), NO_TERMINAL),
            Ok(Consent::Given)
        );
        assert_eq!(
            check_terminal("push", &options(false, false), A_TERMINAL),
            Ok(Consent::Ask)
        );
        assert_eq!(
            check_terminal("push", &options(true, true), A_TERMINAL),
            Ok(Consent::Given)
        );
    }

    #[test]
    fn attach_needs_a_terminal_even_with_yes() {
        let err = check_terminal("push", &options(true, true), NO_TERMINAL).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.message().contains("terminal"), "{err:?}");
        // Standard error redirected: it may not ask, but it may attach.
        let redirected = Terminal {
            can_ask: false,
            can_attach: true,
        };
        assert_eq!(
            check_terminal("push", &options(true, true), redirected),
            Ok(Consent::Given)
        );
    }

    #[test]
    fn the_answer_is_yes_only_when_it_says_so() {
        for (answer, yes) in [
            ("y\n", true),
            ("YES\n", true),
            (" yes \n", true),
            ("n\n", false),
            ("\n", false),
            ("", false),
        ] {
            let mut out = Vec::new();
            assert_eq!(
                ask_send(&mut answer.as_bytes(), &mut out),
                yes,
                "{answer:?}"
            );
            assert!(String::from_utf8(out)
                .unwrap()
                .starts_with("Send this to the Orchestrator? [y/N] "));
        }
    }

    /// An environment run in `cwd`, with no config of the developer's.
    fn env_in(cwd: &Path, config_root: &Path) -> Environment {
        let mut env = Environment::current();
        env.cwd = cwd.to_path_buf();
        env.config_root = config_root.to_path_buf();
        env
    }

    /// A transcript `id` for `cwd` under `claude_dir`.
    fn write_transcript(claude_dir: &Path, cwd: &Path, id: &str) {
        let folder = claude_dir
            .join("projects")
            .join(transcript::encode_project_dir(cwd));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join(format!("{id}.jsonl")),
            "{\"type\":\"ai-title\",\"aiTitle\":\"Fix it\"}\n",
        )
        .unwrap();
    }

    #[test]
    fn the_folder_is_checked_before_the_transcript_is_looked_for() {
        let base = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let claude = tempfile::tempdir().unwrap();
        let long = base
            .path()
            .canonicalize()
            .unwrap()
            .join("a".repeat(100))
            .join("b".repeat(100));
        fs::create_dir_all(&long).unwrap();
        run(&long, &["init", "-q", "-b", "main"]);
        fs::write(long.join("a.txt"), "a\n").unwrap();
        run(&long, &["add", "."]);
        run(&long, &["commit", "-q", "-m", "init"]);
        // No transcript: the folder is what is refused.
        let err = prepare(
            &env_in(&long, config.path()),
            &options(true, false),
            claude.path(),
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(
            err.message().contains("longer than 200 bytes")
                && err.message().contains(&*long.to_string_lossy())
                && err.message().contains("same path"),
            "{err:?}"
        );
    }

    #[test]
    fn outside_a_repository_nothing_else_is_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let err = prepare(
            &env_in(dir.path(), config.path()),
            &options(true, false),
            dir.path(),
        )
        .unwrap_err();
        assert!(
            err.message().contains("not inside a git repository"),
            "{err:?}"
        );
    }

    const PROJECTS: &str = "GET /api/v1/projects";
    const AGENTS: &str = "GET /api/v1/agents?project_id=P1&mode=agent";
    const UPLOAD: &str = "POST /api/v1/projects/P1/attachments?private=true";
    const CREATE: &str = "POST /api/v1/projects/P1/chat_sessions";

    const ROUTES: [(&str, u16, &str); 4] = [
        (
            PROJECTS,
            200,
            r#"[{"id":"P1","slug":"alpha","name":"Alpha"}]"#,
        ),
        (
            AGENTS,
            200,
            r#"[{"id":"A1","name":"coder","version":3,"driver":"claude-code"}]"#,
        ),
        (UPLOAD, 200, r#"{"storage_ref":"ATT1"}"#),
        (CREATE, 201, r#"{"id":"C1"}"#),
    ];

    fn orchestrator_server() -> MockServer {
        MockServer::start(&ROUTES)
    }

    /// The entries of the gzip archive in a multipart upload, with their
    /// contents.
    fn uploaded(raw: &[u8]) -> Vec<(String, Vec<u8>)> {
        use std::io::Read;
        let start = raw
            .windows(2)
            .position(|w| w == [0x1f, 0x8b])
            .expect("a gzip stream in the upload");
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&raw[start..]));
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let name = e.path().unwrap().to_string_lossy().into_owned();
                let mut data = Vec::new();
                e.read_to_end(&mut data).unwrap();
                (name, data)
            })
            .collect()
    }

    fn entry(entries: &[(String, Vec<u8>)], name: &str) -> Vec<u8> {
        entries
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .1
            .clone()
    }

    #[test]
    fn what_is_edited_while_the_orchestrator_is_asked_is_what_is_sent() {
        let repo = repo();
        let root = repo.path().canonicalize().unwrap();
        fs::write(root.join("a.txt"), "changed\n").unwrap();
        fs::write(root.join("notes.txt"), "one\n").unwrap();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(&root, claude.path());
        // Claude Code, still at work, edits a tracked and an untracked file
        // while the project is being looked up.
        let edited = root.clone();
        let server = MockServer::start_with(&ROUTES, move |route| {
            if route == PROJECTS {
                fs::write(edited.join("a.txt"), "changed again\n").unwrap();
                fs::write(edited.join("notes.txt"), "one and two\n").unwrap();
            }
        });
        let o = Orchestrator::new(&server.url, "tok");
        let pushed = send(
            &runtime(),
            &o,
            &prepared,
            &options(true, false),
            Consent::Given,
            &mut Vec::new(),
            || true,
        );
        assert!(matches!(pushed, Ok(Pushed::Created(_))), "{pushed:?}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
        let entries = uploaded(&server.requests()[2].raw_body);
        // Both as they are after the edits: one state of the checkout.
        let patch = String::from_utf8(entry(&entries, "git/worktree.patch")).unwrap();
        assert!(patch.contains("+changed again\n"), "{patch}");
        let untracked = entry(&entries, "git/untracked.tar");
        let mut inner = tar::Archive::new(untracked.as_slice());
        let mut notes = inner.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(notes.path().unwrap().to_string_lossy(), "notes.txt");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut notes, &mut text).unwrap();
        assert_eq!(text, "one and two\n");
    }

    /// A [`Prepared`] for a fresh repository with a transcript, without the
    /// folder check (a system temp dir may be one the Orchestrator refuses).
    fn prepared_in(repo: &Path, claude: &Path) -> Prepared {
        let root = repo.canonicalize().unwrap();
        write_transcript(claude, &root, "abc-1");
        Prepared {
            cwd: root.clone(),
            config_root: claude.join("no-config"),
            repo: checkout::open(&root).unwrap(),
            workdir: Workdir::Path("/Users/me/repo".into()),
            transcript: Some(transcript::find(claude, &root, None).unwrap()),
            project: None,
        }
    }

    /// [`prepared_in`], read.
    fn local_in(repo: &Path, claude: &Path) -> Local {
        prepared_in(repo, claude).read(None).unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn nothing_is_sent_when_the_answer_is_no() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(repo.path(), claude.path());
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let mut shown = Vec::new();
        let mut asked = false;
        let pushed = send(
            &runtime(),
            &o,
            &prepared,
            &PushOptions::default(),
            Consent::Ask,
            &mut shown,
            || {
                asked = true;
                false
            },
        )
        .unwrap();
        assert_eq!(pushed, Pushed::Declined);
        assert!(asked);
        // Only asked which project and agent, for the summary.
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
        let shown = String::from_utf8(shown).unwrap();
        assert!(
            shown.starts_with(&format!(
                "Push to {}, project alpha, agent coder v3",
                server.url
            )),
            "{shown}"
        );
    }

    #[test]
    fn a_yes_sends_the_bundle_and_creates_the_chat_in_the_folder() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(repo.path(), claude.path());
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let pushed = send(
            &runtime(),
            &o,
            &prepared,
            &PushOptions::default(),
            Consent::Ask,
            &mut Vec::new(),
            || true,
        )
        .unwrap();
        assert_eq!(
            pushed,
            Pushed::Created(Chat {
                id: "C1".into(),
                pod_launch_error: None
            })
        );
        assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
        let body: serde_json::Value = serde_json::from_str(&server.requests()[3].body).unwrap();
        assert_eq!(
            body["handoff"],
            serde_json::json!({"attachment_id":"ATT1","workdir":"/Users/me/repo"})
        );
        assert_eq!(body["title"], "Fix it");
    }

    /// [`prepared_in`] as `visdom remote start` prepares it.
    fn fresh_in(repo: &Path, user: &str) -> Prepared {
        let root = repo.canonicalize().unwrap();
        Prepared {
            cwd: root.clone(),
            config_root: root.join("no-config"),
            repo: checkout::open(&root).unwrap(),
            workdir: Workdir::Named(start::Names {
                user: user.into(),
                repo: "r".into(),
            }),
            transcript: None,
            project: None,
        }
    }

    /// The entry names and the manifest of an uploaded bundle.
    fn bundle_of(raw: &[u8]) -> (Vec<String>, serde_json::Value) {
        use std::io::Read;
        let start = raw.windows(2).position(|w| w == [0x1f, 0x8b]).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&raw[start..]));
        let mut names = Vec::new();
        let mut manifest = serde_json::Value::Null;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            if name == "manifest.json" {
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                manifest = serde_json::from_slice(&data).unwrap();
            }
            names.push(name);
        }
        (names, manifest)
    }

    #[test]
    fn without_a_transcript_the_bundle_has_no_claude_part_and_the_chat_the_named_folder() {
        let repo = repo();
        let prepared = fresh_in(repo.path(), "jan");
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let mut shown = Vec::new();
        let pushed = send(
            &runtime(),
            &o,
            &prepared,
            &options(true, false),
            Consent::Given,
            &mut shown,
            || panic!("asked despite --yes"),
        )
        .unwrap();
        assert!(matches!(pushed, Pushed::Created(_)));
        assert_eq!(server.routes(), [PROJECTS, AGENTS, UPLOAD, CREATE]);
        let requests = server.requests();
        let (names, manifest) = bundle_of(&requests[2].raw_body);
        assert!(names.iter().all(|n| !n.starts_with("claude/")), "{names:?}");
        assert!(manifest.get("claude").is_none(), "{manifest}");
        assert_eq!(manifest["git"]["branch"], "main");
        let body: serde_json::Value = serde_json::from_str(&requests[3].body).unwrap();
        assert_eq!(
            body["handoff"],
            serde_json::json!({"attachment_id":"ATT1","workdir":"/jan/default/alpha/r"})
        );
        let root = repo.path().canonicalize().unwrap();
        let name = root.file_name().unwrap().to_string_lossy();
        assert_eq!(body["title"], format!("{name} on main"));
        let shown = String::from_utf8(shown).unwrap();
        assert!(
            shown.contains("/jan/default/alpha/r (in the remote session)"),
            "{shown}"
        );
    }

    #[test]
    fn a_named_folder_the_orchestrator_refuses_stops_it_before_anything_is_sent() {
        let repo = repo();
        let prepared = fresh_in(repo.path(), "tmp");
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let mut shown = Vec::new();
        let err = send(
            &runtime(),
            &o,
            &prepared,
            &options(true, false),
            Consent::Given,
            &mut shown,
            || true,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(
            err.message().contains("/tmp/default/alpha/r") && err.message().contains("reserves"),
            "{err:?}"
        );
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
        assert!(shown.is_empty());
    }

    #[test]
    fn with_yes_it_does_not_ask() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(repo.path(), claude.path());
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let pushed = send(
            &runtime(),
            &o,
            &prepared,
            &options(true, false),
            Consent::Given,
            &mut Vec::new(),
            || panic!("asked despite --yes"),
        )
        .unwrap();
        assert!(matches!(pushed, Pushed::Created(_)));
    }

    #[test]
    fn an_agent_that_is_not_there_stops_it_before_the_bundle_is_sent() {
        let repo = repo();
        let claude = tempfile::tempdir().unwrap();
        let prepared = prepared_in(repo.path(), claude.path());
        let server = orchestrator_server();
        let o = Orchestrator::new(&server.url, "tok");
        let wanted = PushOptions {
            agent: Some("fixer".into()),
            ..options(true, false)
        };
        let err = send(
            &runtime(),
            &o,
            &prepared,
            &wanted,
            Consent::Given,
            &mut Vec::new(),
            || true,
        )
        .unwrap_err();
        assert!(err.message().contains("`fixer`"), "{err:?}");
        assert_eq!(server.routes(), [PROJECTS, AGENTS]);
    }

    #[test]
    fn the_page_of_an_id_with_control_characters_is_escaped_once() {
        let forged = "C1\x1b[2J";
        // The id is percent-encoded into the link, so the link needs no
        // escaping and stays one a terminal can open.
        let page = "https://o.example.com/orchestrator/operate/chats/C1%1B%5B2J";
        assert_eq!(
            created("https://o.example.com", forged),
            format!(
                "Remote session \"C1\\u{{1b}}[2J\": {page}\n\
                 Attach to it with: visdom remote attach '\"C1\\u{{1b}}[2J\"'\n"
            )
        );
        let msg = pod_not_started("https://o.example.com", forged, "quota exceeded");
        assert!(msg.contains(&format!("({page})")), "{msg}");
    }

    #[test]
    fn an_id_the_shell_would_read_is_quoted_in_the_commands_to_copy() {
        let id = "C1; $(touch x)";
        let text = created("https://o.example.com", id);
        assert!(text.ends_with(&format!("remote attach '{id}'\n")), "{text}");
        let msg = pod_not_started("https://o.example.com", id, "quota exceeded");
        assert!(msg.contains(&format!("remote attach '{id}'`")), "{msg}");
        assert!(msg.contains(&format!("remote stop '{id}'`")), "{msg}");
    }

    #[test]
    fn the_session_and_its_page_are_printed_and_a_pod_that_did_not_start_says_why() {
        assert_eq!(
            created("https://o.example.com/", "C1"),
            "Remote session C1: https://o.example.com/orchestrator/operate/chats/C1\n\
             Attach to it with: visdom remote attach C1\n"
        );
        let forged = "C1\x1b[2J\nRemote session C2";
        let text = created("https://o.example.com\x1b[0m", forged);
        assert!(!text.contains('\x1b'), "{text:?}");
        assert_eq!(text.lines().count(), 2, "{text}");
        let msg = pod_not_started("https://o.example.com", forged, "quota\x1b[2J\nexceeded");
        assert!(!msg.contains('\x1b') && !msg.contains('\n'), "{msg:?}");
        let msg = pod_not_started("https://o.example.com", "C1", "quota exceeded");
        assert!(
            msg.contains("C1")
                && msg.contains("did not start: quota exceeded")
                && msg.contains("https://o.example.com/orchestrator/operate/chats/C1")
                && msg.contains("visdom remote stop C1"),
            "{msg}"
        );
    }
}
