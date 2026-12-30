//! `visdom remote ps`, `visdom remote stop` and `visdom remote attach`: the
//! developer's remote sessions (interactive Orchestrator chats, each running
//! Claude Code in a pod), listed, one of them stopped, and this terminal
//! attached to one (the relay itself is [`crate::terminal`]).
//!
//! A session is named by a unique prefix of an active session's id, as
//! `visdom remote ps` shows it, or by its full id. A full id is not looked
//! up among the active sessions: the Orchestrator is asked about it
//! directly, so that a session that has ended says so. `visdom remote
//! attach` resolves its id the same way ([`session_id`]).

use std::io::{BufRead, Write};

use chrono::{DateTime, Utc};

use crate::doctor::Environment;
#[cfg(unix)]
use crate::interactive::say;
use crate::orchestrator::{self, Orchestrator, RemoteSession};

/// The fewest characters of an id `visdom remote ps` shows; more when it
/// takes more to tell two sessions apart.
pub const SHORT_ID_MIN: usize = 8;

/// Why a remote command did not do what it was asked.
#[derive(Debug, PartialEq, Eq)]
pub enum RemoteError {
    /// It was asked in a way it cannot do (exit status 2), such as stopping
    /// a session without `--yes` and with no terminal to ask on.
    Usage(String),
    /// It could not be done (exit status 1).
    Failed(String),
}

impl RemoteError {
    pub fn message(&self) -> &str {
        match self {
            RemoteError::Usage(m) | RemoteError::Failed(m) => m,
        }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            RemoteError::Usage(_) => 2,
            RemoteError::Failed(_) => 1,
        }
    }
}

impl From<String> for RemoteError {
    fn from(message: String) -> Self {
        RemoteError::Failed(message)
    }
}

/// A session's state as `ps` shows it: `starting` while its pod launches,
/// `running` once it is up, `stopped` otherwise.
pub fn state(session: &RemoteSession) -> &'static str {
    match session.pod_state.as_str() {
        "launching" => "starting",
        _ if session.running() => "running",
        _ => "stopped",
    }
}

/// Each session's id as `ps` shows it: its first [`SHORT_ID_MIN`]
/// characters, or as many more as it takes for no other id to start the
/// same way, in any case: [`resolve`] tells none apart by case.
pub fn short_ids(sessions: &[RemoteSession]) -> Vec<String> {
    let lower: Vec<String> = sessions.iter().map(|s| s.id.to_ascii_lowercase()).collect();
    sessions
        .iter()
        .enumerate()
        .map(|(i, session)| {
            let chars: Vec<char> = session.id.chars().collect();
            (SHORT_ID_MIN.min(chars.len())..=chars.len())
                .map(|n| chars[..n].iter().collect::<String>())
                .find(|prefix| {
                    let prefix = prefix.to_ascii_lowercase();
                    lower
                        .iter()
                        .enumerate()
                        .all(|(j, other)| j == i || !other.starts_with(&prefix))
                })
                .unwrap_or_else(|| session.id.clone())
        })
        .collect()
}

/// A duration, short: `45s`, `12m`, `3h 2m`, `2d 1h`.
pub fn age(seconds: i64) -> String {
    match seconds.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d {}h", s / 86_400, (s % 86_400) / 3600),
    }
}

/// How long ago `created_at` (RFC 3339) was; `-` when it cannot be read.
fn age_since(created_at: &str, now: DateTime<Utc>) -> String {
    DateTime::parse_from_rfc3339(created_at)
        .map(|created| age((now - created.with_timezone(&Utc)).num_seconds()))
        .unwrap_or_else(|_| "-".to_string())
}

/// Text from elsewhere (a session's title, a file name) as printed on a
/// terminal: text with a control character (an escape sequence, a carriage
/// return, a newline) is quoted and escaped, so that it can neither steer
/// the terminal nor pass for other lines. JSON output keeps the text as it
/// is.
pub fn shown(text: &str) -> String {
    if text.chars().any(char::is_control) {
        format!("{text:?}")
    } else {
        text.to_string()
    }
}

/// A session's id as an argument in a command to copy: quoted for the shell
/// when it holds anything but what an id is made of, for it may come from the
/// server.
pub fn as_argument(id: &str) -> String {
    let id = shown(id);
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        id
    } else {
        format!("'{}'", id.replace('\'', r"'\''"))
    }
}

/// `text`, which may be several lines, as printed on a terminal: every
/// control character but the line breaks is escaped. For what is put
/// together from parts that should each be [`shown`] already: one that is
/// not still cannot steer the terminal.
pub fn printable_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

/// `visdom remote ps`: one row per session, the title last as it may hold
/// spaces.
pub fn ps_table(sessions: &[RemoteSession], now: DateTime<Utc>) -> String {
    if sessions.is_empty() {
        return "No remote sessions.\n".to_string();
    }
    let ids: Vec<String> = short_ids(sessions).iter().map(|id| shown(id)).collect();
    let projects: Vec<String> = sessions.iter().map(|s| shown(&s.project_slug)).collect();
    let ages: Vec<String> = sessions
        .iter()
        .map(|s| age_since(&s.created_at, now))
        .collect();
    let width = |header: &str, cells: &mut dyn Iterator<Item = usize>| {
        cells.max().unwrap_or(0).max(header.len())
    };
    let iw = width("ID", &mut ids.iter().map(|id| id.chars().count()));
    let pw = width("PROJECT", &mut projects.iter().map(|p| p.chars().count()));
    let sw = width("STATE", &mut sessions.iter().map(|s| state(s).len()));
    let aw = width("AGE", &mut ages.iter().map(String::len));
    let row = |id: &str, project: &str, state: &str, attached: &str, age: &str, title: &str| {
        format!("{id:<iw$}  {project:<pw$}  {state:<sw$}  {attached:<8}  {age:<aw$}  {title}\n")
    };
    let mut out = row("ID", "PROJECT", "STATE", "ATTACHED", "AGE", "TITLE");
    for (i, s) in sessions.iter().enumerate() {
        let title = match s.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => shown(t),
            _ => "-".to_string(),
        };
        out.push_str(&row(
            &ids[i],
            &projects[i],
            state(s),
            if s.terminal_attached { "yes" } else { "no" },
            &ages[i],
            &title,
        ));
    }
    out
}

/// `visdom remote ps --json`: the sessions as the Orchestrator lists them
/// (full ids), each with the `state` the table shows, as one JSON array.
pub fn ps_json(sessions: &[RemoteSession]) -> String {
    let rows: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let mut row = serde_json::to_value(s).expect("a session serializes");
            row["state"] = state(s).into();
            row
        })
        .collect();
    format!(
        "{}\n",
        serde_json::to_string(&rows).expect("JSON values serialize")
    )
}

/// A full session id (a UUID: 8-4-4-4-12 hex digits), as opposed to a
/// prefix of one.
pub fn is_full_id(wanted: &str) -> bool {
    wanted.len() == 36 && uuid::Uuid::parse_str(wanted).is_ok()
}

/// The active session `wanted` names: the one whose id it begins (in any
/// case). An empty `wanted` names the only session there is. The error
/// names the sessions to choose from, as `ps` shows them.
pub fn resolve(active: &[RemoteSession], wanted: &str) -> Result<String, String> {
    if active.is_empty() {
        return Err("you have no active remote session".to_string());
    }
    let short = short_ids(active);
    let named = |which: &[usize]| {
        which
            .iter()
            .map(|&i| shown(&short[i]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let all: Vec<usize> = (0..active.len()).collect();
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return match active {
            [only] => Ok(only.id.clone()),
            _ => Err(format!(
                "{} remote sessions are active ({}): say which one",
                active.len(),
                named(&all)
            )),
        };
    }
    let lower = wanted.to_ascii_lowercase();
    let matches: Vec<usize> = all
        .iter()
        .copied()
        .filter(|&i| active[i].id.to_ascii_lowercase().starts_with(&lower))
        .collect();
    match matches.as_slice() {
        [i] => Ok(active[*i].id.clone()),
        [] => Err(format!(
            "no active remote session's id starts with {wanted:?}; the active ones are: {} \
             (see `visdom remote ps`)",
            named(&all)
        )),
        _ => Err(format!(
            "{wanted:?} is the start of more than one remote session's id ({}): give more of it",
            named(&matches)
        )),
    }
}

/// The session `visdom remote attach` connects to: a full id as it is (the
/// Orchestrator says why it cannot attach), else [`resolve`] among the
/// active sessions.
pub async fn session_id(orchestrator: &Orchestrator, wanted: &str) -> Result<String, String> {
    let wanted = wanted.trim();
    if is_full_id(wanted) {
        return Ok(wanted.to_string());
    }
    resolve(&orchestrator.list_interactive().await?, wanted)
}

/// The session `visdom remote stop` completes, and its title. A full id is
/// asked about directly, so that a session that is no longer active says
/// so.
pub async fn stop_target(
    orchestrator: &Orchestrator,
    wanted: &str,
) -> Result<(String, Option<String>), String> {
    let wanted = wanted.trim();
    if is_full_id(wanted) {
        return match orchestrator.chat_session(wanted).await? {
            None => Err(format!(
                "the Orchestrator has no remote session {wanted} of yours"
            )),
            Some(s) if !s.interactive => Err(format!(
                "{wanted} is a chat, not a remote session: end it on its page in the Orchestrator"
            )),
            Some(s) if s.status != "Active" => Err(format!(
                "remote session {wanted} is not active ({}): there is nothing to stop",
                shown(&s.status)
            )),
            Some(s) => Ok((wanted.to_string(), s.title)),
        };
    }
    let active = orchestrator.list_interactive().await?;
    let id = resolve(&active, wanted)?;
    let title = active
        .iter()
        .find(|s| s.id == id)
        .and_then(|s| s.title.clone());
    Ok((id, title))
}

/// Whether stopping may go ahead without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consent {
    /// `--yes`.
    Given,
    /// Ask on the terminal first.
    Ask,
}

/// What `visdom remote stop` says when it has nobody to ask.
pub const STOP_NEEDS_TERMINAL: &str = "stopping a remote session asks first, and there is no \
                                       terminal to ask on: pass --yes to stop it without asking";

/// What `visdom remote stop` says when given a blank id.
pub const STOP_NEEDS_ID: &str =
    "say which remote session to stop: give its id, or the start of it, as `visdom remote ps` \
     shows it";

/// `--yes` goes ahead without asking; otherwise there must be a terminal to
/// ask on, or it is a usage error saying `usage`. Decided before anything is
/// sent.
pub fn consent(yes: bool, terminal: bool, usage: &str) -> Result<Consent, RemoteError> {
    match (yes, terminal) {
        (true, _) => Ok(Consent::Given),
        (false, true) => Ok(Consent::Ask),
        (false, false) => Err(RemoteError::Usage(usage.to_string())),
    }
}

/// Asks `question` on `out`, followed by `[y/N]`, and reads the answer from
/// `input`: `y` or `yes` (any case) is yes; anything else, or the end of
/// input, is no.
pub fn confirm(question: &str, input: &mut dyn BufRead, out: &mut dyn Write) -> bool {
    let _ = write!(out, "{question} [y/N] ");
    let _ = out.flush();
    let mut answer = String::new();
    match input.read_line(&mut answer) {
        Ok(0) | Err(_) => {
            let _ = writeln!(out);
            false
        }
        Ok(_) => matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }
}

/// [`confirm`] on the terminal: the question on stderr, the answer from
/// stdin.
pub fn confirm_on_terminal(question: &str) -> bool {
    confirm(
        question,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
}

/// The question [`ask_stop`] asks.
fn stop_question(id: &str, title: Option<&str>) -> String {
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!(" ({})", shown(t)))
        .unwrap_or_default();
    let id = shown(id);
    format!("Stop remote session {id}{title}? Its pod is stopped and the session ends.")
}

/// Asks on `out` whether to stop session `id` and reads the answer from
/// `input`, as [`confirm`] does.
pub fn ask_stop(
    id: &str,
    title: Option<&str>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> bool {
    confirm(&stop_question(id, title), input, out)
}

/// [`ask_stop`] on the terminal: the question on stderr, the answer from
/// stdin.
pub fn ask_stop_on_terminal(id: &str, title: Option<&str>) -> bool {
    confirm_on_terminal(&stop_question(id, title))
}

/// `visdom remote ps`: what to print on stdout.
pub fn ps(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    json: bool,
) -> Result<String, RemoteError> {
    let orchestrator = orchestrator::connect(env, runtime)?;
    let sessions = runtime.block_on(orchestrator.list_interactive())?;
    Ok(if json {
        ps_json(&sessions)
    } else {
        ps_table(&sessions, Utc::now())
    })
}

/// How `visdom remote stop` ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The session with this id was completed.
    Completed(String),
    /// The developer said no.
    Declined,
}

/// `visdom remote stop <wanted>`. `terminal`: whether there is somebody to
/// ask, which `ask` does (given the session's id and title).
pub fn stop(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    wanted: &str,
    yes: bool,
    terminal: bool,
    ask: impl FnOnce(&str, Option<&str>) -> bool,
) -> Result<Stopped, RemoteError> {
    // A blank id would name "the only session", and stop it.
    if wanted.trim().is_empty() {
        return Err(RemoteError::Usage(STOP_NEEDS_ID.to_string()));
    }
    let consent = consent(yes, terminal, STOP_NEEDS_TERMINAL)?;
    let orchestrator = orchestrator::connect(env, runtime)?;
    let (id, title) = runtime.block_on(stop_target(&orchestrator, wanted))?;
    if consent == Consent::Ask && !ask(&id, title.as_deref()) {
        return Ok(Stopped::Declined);
    }
    runtime.block_on(orchestrator.complete_chat(&id))?;
    Ok(Stopped::Completed(id))
}

/// `visdom remote attach` (and `--attach`) needs a terminal on standard
/// input and on standard output (raw mode, and what the session shows, are
/// for a terminal, not a file); without both it is a usage error, decided
/// before anything is sent.
pub fn needs_terminal(terminal: bool) -> Result<(), RemoteError> {
    if terminal {
        Ok(())
    } else {
        Err(RemoteError::Usage(
            "attaching needs a terminal on standard input and output, and one of them is not: \
             run it in a terminal, without redirecting its input or output"
                .to_string(),
        ))
    }
}

/// What to tell the developer about how attaching to session `id` ended.
/// `status` is the session's status, looked up when the Orchestrator closed
/// the connection (`Ok(None)` when it was not, or the Orchestrator has no
/// such session; `Err` why the lookup failed). A close by the other side is
/// a failure unless the session ended.
#[cfg(unix)]
pub fn ended(
    id: &str,
    how: &crate::terminal::Ended,
    status: Result<Option<&str>, &str>,
) -> Result<String, RemoteError> {
    use crate::terminal::Ended;
    // The id may come from the server (`visdom push --attach`).
    let (id, argument) = (shown(id), as_argument(id));
    match how {
        Ended::Detached => Ok(format!(
            "Detached; remote session {id} keeps running in its pod. Back with: visdom remote \
             attach {argument}"
        )),
        Ended::TakenOver => Ok(format!(
            "Detached: another terminal attached to remote session {id}."
        )),
        Ended::AccessLost => Err(RemoteError::Failed(format!(
            "you no longer have access to remote session {id}: its terminal needs the Operator \
             role in its project"
        ))),
        Ended::LocalOutput(why) => Err(RemoteError::Failed(format!(
            "the remote session's output could not be written here ({why}); remote session {id} \
             keeps running in its pod: attach again with `visdom remote attach {argument}`"
        ))),
        Ended::Closed(why) => {
            if let Ok(Some(status)) = status.map(|s| s.filter(|s| *s != "Active")) {
                return Ok(format!("Remote session {id} ended ({}).", shown(status)));
            }
            let unknown = match status {
                Err(lookup) => format!(" (its status could not be looked up: {lookup})"),
                Ok(_) => String::new(),
            };
            Err(RemoteError::Failed(format!(
                "{why}; remote session {id} may still be running: attach again with `visdom \
                 remote attach {argument}`{unknown}"
            )))
        }
    }
}

/// What is said as attaching to session `id` begins.
pub fn connecting(id: &str) -> String {
    let id = shown(id);
    format!("Connecting to remote session {id} (its pod is started first if it is not running)…")
}

/// Attaches this terminal to remote session `id` until the developer
/// detaches or the session or its connection ends, then says on stderr how
/// it ended. The way in for `visdom push --attach` and `visdom remote start
/// --attach` once they have a session: call [`needs_terminal`] before
/// anything is sent, and this outside `runtime`'s `block_on` (it blocks).
#[cfg(unix)]
pub fn attach_session(
    runtime: &tokio::runtime::Runtime,
    orchestrator: &Orchestrator,
    id: &str,
) -> Result<(), RemoteError> {
    say(&connecting(id));
    let token = runtime.block_on(orchestrator.bearer())?;
    let how = crate::terminal::attach(orchestrator.base(), &token, id)?;
    let status = match how {
        crate::terminal::Ended::Closed(_) => runtime
            .block_on(orchestrator.chat_session(id))
            .map(|s| s.map(|s| s.status)),
        _ => Ok(None),
    };
    let status = match &status {
        Ok(status) => Ok(status.as_deref()),
        Err(why) => Err(why.as_str()),
    };
    say(&ended(id, &how, status)?);
    Ok(())
}

/// Remote sessions are not supported here yet.
#[cfg(not(unix))]
pub fn attach_session(
    _runtime: &tokio::runtime::Runtime,
    _orchestrator: &Orchestrator,
    _id: &str,
) -> Result<(), RemoteError> {
    Err(RemoteError::Failed(
        "attaching to a remote session is not supported on Windows yet: use macOS or Linux"
            .to_string(),
    ))
}

/// `visdom remote attach [<wanted>]`: `wanted` as [`session_id`] takes it
/// (empty: the only active session). `terminal`: whether standard input and
/// output are terminals.
pub fn attach(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    wanted: &str,
    terminal: bool,
) -> Result<(), RemoteError> {
    needs_terminal(terminal)?;
    let orchestrator = orchestrator::connect(env, runtime)?;
    let id = runtime.block_on(session_id(&orchestrator, wanted))?;
    attach_session(runtime, &orchestrator, &id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::MockServer;

    const FULL_ID: &str = "01a2563d-14c1-7483-b52c-4197d64c6f3a";

    fn session(id: &str) -> RemoteSession {
        RemoteSession {
            id: id.into(),
            project_slug: "alpha".into(),
            title: None,
            pod_state: "ready".into(),
            terminal_attached: false,
            created_at: "2026-12-08T10:00:00Z".into(),
        }
    }

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_unique_prefix_names_a_session_and_an_ambiguous_one_names_the_matches() {
        let rows = [
            session("0194aaaa-1111"),
            session("0194aaab-2222"),
            session("0195ffff-3333"),
        ];
        assert_eq!(resolve(&rows, "0195").unwrap(), "0195ffff-3333");
        assert_eq!(resolve(&rows, "0194AAAB").unwrap(), "0194aaab-2222");
        assert_eq!(resolve(&rows, "0194aaab-2222").unwrap(), "0194aaab-2222");
        let err = resolve(&rows, "0194").unwrap_err();
        assert!(
            err.contains("more than one")
                && err.contains("0194aaaa, 0194aaab")
                && !err.contains("0195ffff"),
            "{err}"
        );
        let err = resolve(&rows, "").unwrap_err();
        assert!(
            err.contains("3 remote sessions are active") && err.contains("say which one"),
            "{err}"
        );
        assert_eq!(resolve(&rows[..1], "").unwrap(), "0194aaaa-1111");
        assert_eq!(
            resolve(&[], "0194").unwrap_err(),
            "you have no active remote session"
        );
    }

    #[test]
    fn a_prefix_that_matches_nothing_names_the_active_sessions() {
        let rows = [session("0194aaaa-1111"), session("0195ffff-3333")];
        assert_eq!(
            resolve(&rows, "zz").unwrap_err(),
            "no active remote session's id starts with \"zz\"; the active ones are: 0194aaaa, \
             0195ffff (see `visdom remote ps`)"
        );
    }

    #[test]
    fn full_ids_are_uuids() {
        assert!(is_full_id(FULL_ID));
        assert!(is_full_id(&FULL_ID.to_ascii_uppercase()));
        for not in [
            "01a2563d",
            "01a2563d-14c1-7483-b52c-4197d64c6f3",
            "01a2563d-14c1-7483-b52c-4197d64c6f3az",
            "01a2563d_14c1_7483_b52c_4197d64c6f3a",
            "s-0a1b2c3d",
        ] {
            assert!(!is_full_id(not), "{not}");
        }
    }

    #[tokio::test]
    async fn a_full_id_is_not_looked_up_among_the_active_sessions() {
        let server = MockServer::start(&[]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        assert_eq!(session_id(&orchestrator, FULL_ID).await.unwrap(), FULL_ID);
        assert!(server.routes().is_empty(), "{:?}", server.routes());
    }

    #[tokio::test]
    async fn a_prefix_is_looked_up_among_the_active_sessions() {
        let server = MockServer::start(&[(
            "GET /api/v1/chat_sessions/interactive",
            200,
            r#"[{"id":"0194aaaa-1111","project_slug":"alpha","title":"fix it","pod_state":"ready","terminal_attached":false,"created_at":"2026-12-08T10:00:00Z"}]"#,
        )]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        assert_eq!(
            session_id(&orchestrator, "0194").await.unwrap(),
            "0194aaaa-1111"
        );
        assert_eq!(
            stop_target(&orchestrator, "0194").await.unwrap(),
            ("0194aaaa-1111".to_string(), Some("fix it".to_string()))
        );
    }

    #[tokio::test]
    async fn stopping_a_full_id_that_is_not_active_names_its_status() {
        let look = format!("GET /api/v1/chat_sessions/{FULL_ID}");
        let server = MockServer::start(&[(
            &look,
            200,
            r#"{"status":"Completed","title":"t","interactive":true}"#,
        )]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        assert_eq!(
            stop_target(&orchestrator, FULL_ID).await.unwrap_err(),
            format!("remote session {FULL_ID} is not active (Completed): there is nothing to stop")
        );
        assert_eq!(server.routes(), [look]);

        let server = MockServer::start(&[(
            &format!("GET /api/v1/chat_sessions/{FULL_ID}"),
            200,
            r#"{"status":"Active","title":"fix it","interactive":true}"#,
        )]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        assert_eq!(
            stop_target(&orchestrator, FULL_ID).await.unwrap(),
            (FULL_ID.to_string(), Some("fix it".to_string()))
        );

        // Nothing routed: a 404.
        let server = MockServer::start(&[]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        assert_eq!(
            stop_target(&orchestrator, FULL_ID).await.unwrap_err(),
            format!("the Orchestrator has no remote session {FULL_ID} of yours")
        );
    }

    #[tokio::test]
    async fn a_full_id_of_a_chat_that_is_not_a_remote_session_is_not_stopped() {
        let look = format!("GET /api/v1/chat_sessions/{FULL_ID}");
        for body in [
            r#"{"status":"Active","title":"t","interactive":false}"#,
            r#"{"status":"Active","title":"t"}"#,
        ] {
            let server = MockServer::start(&[(&look, 200, body)]);
            let orchestrator = Orchestrator::new(&server.url, "t");
            let err = stop_target(&orchestrator, FULL_ID).await.unwrap_err();
            assert!(err.contains("not a remote session"), "{err}");
        }
    }

    #[tokio::test]
    async fn an_orchestrator_that_cannot_be_reached_is_one_line() {
        // Nothing listens on port 1.
        let orchestrator = Orchestrator::new("http://127.0.0.1:1", "t");
        let err = orchestrator.list_interactive().await.unwrap_err();
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains("http://127.0.0.1:1"), "{err}");
    }

    #[test]
    fn attaching_without_a_terminal_is_a_usage_error() {
        let err = needs_terminal(false).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.message().contains("needs a terminal"), "{err:?}");
        assert_eq!(needs_terminal(true), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn how_an_attach_ended_is_said() {
        use crate::terminal::Ended;
        let detached = ended(FULL_ID, &Ended::Detached, Ok(None)).unwrap();
        assert!(
            detached.contains("keeps running")
                && detached.ends_with(&format!("visdom remote attach {FULL_ID}")),
            "{detached}"
        );
        assert_eq!(
            ended(FULL_ID, &Ended::TakenOver, Ok(None)).unwrap(),
            format!("Detached: another terminal attached to remote session {FULL_ID}.")
        );
        let lost = ended(FULL_ID, &Ended::AccessLost, Ok(Some("Active"))).unwrap_err();
        let lost = format!("{lost:?}");
        assert!(
            lost.contains("no longer have access") && !lost.contains("attach again"),
            "{lost}"
        );
        let closed = Ended::Closed("the Orchestrator closed the connection".into());
        assert_eq!(
            ended(FULL_ID, &closed, Ok(Some("Completed"))).unwrap(),
            format!("Remote session {FULL_ID} ended (Completed).")
        );
        for status in [Some("Active"), None] {
            let err = ended(FULL_ID, &closed, Ok(status)).unwrap_err();
            assert_eq!(err.exit_code(), 1);
            assert!(
                err.message()
                    .starts_with("the Orchestrator closed the connection; remote session")
                    && err.message().contains("attach again"),
                "{err:?}"
            );
        }
    }

    /// Whether `text` has no control character that could steer a terminal.
    fn plain(text: &str) -> bool {
        !text.chars().any(char::is_control)
    }

    #[test]
    fn the_id_attaching_begins_with_is_escaped() {
        assert!(
            connecting(FULL_ID).starts_with(&format!("Connecting to remote session {FULL_ID} ("))
        );
        let said = connecting("x\x1b[2J\r\nfake");
        assert!(
            plain(&said) && said.contains(r"\u{1b}[2J\r\nfake"),
            "{said:?}"
        );
    }

    #[test]
    fn an_id_in_a_command_to_copy_is_one_word_to_the_shell() {
        assert_eq!(as_argument(FULL_ID), FULL_ID);
        for id in ["", "a b", "$(touch x)", "`x`;y", "it's", "\n$(x)", "a\"b"] {
            let output = std::process::Command::new("sh")
                .args(["-c", &format!("printf '%s|' {}", as_argument(id))])
                .output()
                .unwrap();
            let words = String::from_utf8(output.stdout).unwrap();
            assert_eq!(words, format!("{}|", shown(id)), "{id:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn what_the_server_named_is_escaped_when_an_attach_ends() {
        use crate::terminal::Ended;
        let said = |id: &str, how: &Ended, status: Result<Option<&str>, &str>| match ended(
            id, how, status,
        ) {
            Ok(text) => text,
            Err(e) => e.message().to_string(),
        };
        let closed = Ended::Closed("the Orchestrator closed the connection".into());
        let status = "Completed\x1b[31m\r\nRemote session done";
        let text = said(FULL_ID, &closed, Ok(Some(status)));
        assert!(plain(&text) && text.contains(r"\u{1b}[31m"), "{text:?}");
        // An id from the server (`visdom push --attach`), however it ended.
        let id = "x\x1b[2J\r\nfake";
        for (how, status) in [
            (Ended::Detached, Ok(None)),
            (Ended::TakenOver, Ok(None)),
            (Ended::AccessLost, Ok(Some("Active"))),
            (Ended::LocalOutput("Broken pipe".into()), Ok(None)),
            (closed.clone(), Ok(Some("Completed"))),
            (closed.clone(), Ok(None)),
            (closed, Err("lookup failed")),
        ] {
            let text = said(id, &how, status);
            assert!(plain(&text), "{how:?}: {text:?}");
        }
    }

    #[tokio::test]
    async fn the_status_of_a_session_not_to_stop_is_escaped() {
        let look = format!("GET /api/v1/chat_sessions/{FULL_ID}");
        let server = MockServer::start(&[(
            &look,
            200,
            r#"{"status":"Completed\u001b[2J\r\nok","title":"t"}"#,
        )]);
        let orchestrator = Orchestrator::new(&server.url, "t");
        let err = stop_target(&orchestrator, FULL_ID).await.unwrap_err();
        assert!(plain(&err), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_status_that_could_not_be_looked_up_is_said_with_why() {
        use crate::terminal::Ended;
        let closed = Ended::Closed("the Orchestrator closed the connection".into());
        let why = "looking up the remote session: the Orchestrator answered 401";
        let err = ended(FULL_ID, &closed, Err(why)).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(
            err.message()
                .starts_with("the Orchestrator closed the connection; remote session")
                && err.message().contains("may still be running")
                && err
                    .message()
                    .ends_with(&format!("(its status could not be looked up: {why})"))
                && err.message().contains("attach again"),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_that_could_not_be_written_is_a_failure_of_its_own() {
        use crate::terminal::Ended;
        let how = Ended::LocalOutput("Broken pipe (os error 32)".into());
        let err = ended(FULL_ID, &how, Ok(None)).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(
            err.message().starts_with(
                "the remote session's output could not be written here (Broken pipe (os error \
                 32)); remote session"
            ) && err.message().contains("keeps running"),
            "{err:?}"
        );
    }

    #[test]
    fn attaching_needs_standard_input_and_output_on_a_terminal() {
        let err = needs_terminal(false).unwrap_err();
        assert!(
            err.message().contains("standard input and output"),
            "{err:?}"
        );
    }

    #[test]
    fn stopping_without_a_terminal_or_yes_is_a_usage_error() {
        let consent = |yes, terminal| consent(yes, terminal, STOP_NEEDS_TERMINAL);
        let err = consent(false, false).unwrap_err();
        assert!(matches!(err, RemoteError::Usage(_)), "{err:?}");
        assert!(err.message().contains("--yes"), "{err:?}");
        assert_eq!(err.exit_code(), 2);
        assert_eq!(consent(true, false), Ok(Consent::Given));
        assert_eq!(consent(true, true), Ok(Consent::Given));
        assert_eq!(consent(false, true), Ok(Consent::Ask));
    }

    #[test]
    fn the_question_is_no_unless_answered_yes() {
        let ask = |input: &str| {
            let mut out = Vec::new();
            let yes = ask_stop("0194a", Some("fix it"), &mut input.as_bytes(), &mut out);
            (yes, String::from_utf8(out).unwrap())
        };
        let (yes, out) = ask("y\n");
        assert!(yes);
        assert!(
            out.starts_with("Stop remote session 0194a (fix it)?") && out.contains("[y/N]"),
            "{out}"
        );
        assert!(ask("YES\n").0);
        assert!(!ask("\n").0);
        assert!(!ask("n\n").0);
        assert!(!ask("maybe\n").0);
        assert!(!ask("").0);
        let mut out = Vec::new();
        ask_stop("0194a", None, &mut "y\n".as_bytes(), &mut out);
        assert!(String::from_utf8(out)
            .unwrap()
            .starts_with("Stop remote session 0194a? "));
    }

    #[test]
    fn short_ids_are_as_long_as_it_takes_to_tell_them_apart() {
        let rows = [
            session("0194aaaa-1111-7000"),
            session("0194aaaa-2222-7000"),
            session("0195ffff-3333-7000"),
            session("abc"),
        ];
        assert_eq!(
            short_ids(&rows),
            ["0194aaaa-1", "0194aaaa-2", "0195ffff", "abc"]
        );
        // Told apart as `resolve` does, which takes any case.
        let cased = [session("0194AAAA-1"), session("0194aaaa-2")];
        assert_eq!(short_ids(&cased), ["0194AAAA-1", "0194aaaa-2"]);
        for (short, s) in short_ids(&cased).iter().zip(&cased) {
            assert_eq!(resolve(&cased, short).unwrap(), s.id);
        }
        // The same id twice cannot be shortened.
        let twice = [session("0194aaaa-1111"), session("0194aaaa-1111")];
        assert_eq!(short_ids(&twice), ["0194aaaa-1111", "0194aaaa-1111"]);
    }

    #[test]
    fn ages_are_short_and_readable() {
        assert_eq!(age(5), "5s");
        assert_eq!(age(-3), "0s");
        assert_eq!(age(65), "1m");
        assert_eq!(age(3 * 3600 + 120), "3h 2m");
        assert_eq!(age(2 * 86_400 + 3600), "2d 1h");
        let now = at("2026-12-08T10:02:05Z");
        assert_eq!(age_since("2026-12-08T10:00:00Z", now), "2m");
        assert_eq!(age_since("2026-12-08T11:00:00.5+01:00", now), "2m");
        assert_eq!(age_since("", now), "-");
    }

    #[test]
    fn the_table_shows_state_terminal_age_and_title() {
        let now = at("2026-12-08T10:02:05Z");
        let mut running = session("0194aaaa-1111");
        running.terminal_attached = true;
        running.title = Some("fix the build".into());
        let mut starting = session("0195ffff-2222");
        starting.pod_state = "launching".into();
        starting.project_slug = "a-longer-project".into();
        let mut stopped = session("0196eeee-3333");
        stopped.pod_state = "absent".into();
        stopped.created_at = String::new();
        let table = ps_table(&[running, starting, stopped], now);
        assert_eq!(
            table,
            "ID        PROJECT           STATE     ATTACHED  AGE  TITLE\n\
             0194aaaa  alpha             running   yes       2m   fix the build\n\
             0195ffff  a-longer-project  starting  no        2m   -\n\
             0196eeee  alpha             stopped   no        -    -\n"
        );
        assert_eq!(ps_table(&[], now), "No remote sessions.\n");
    }

    const FORGED_TITLES: [&str; 3] = [
        "\x1b[2J\x1b[Hcleared",
        "half\rrewritten",
        "fix it\n0195ffff  alpha  running  yes  1m   forged row",
    ];

    #[test]
    fn titles_cannot_steer_the_terminal_or_forge_rows() {
        let now = at("2026-12-08T10:02:05Z");
        let sessions: Vec<RemoteSession> = FORGED_TITLES
            .iter()
            .enumerate()
            .map(|(i, title)| {
                let mut s = session(&format!("019{i}aaaa-1111"));
                s.title = Some(title.to_string());
                s
            })
            .collect();
        let table = ps_table(&sessions, now);
        assert!(!table.contains(['\x1b', '\r']), "{table:?}");
        assert_eq!(table.lines().count(), 4, "{table}");
        assert!(table.contains(r#""\u{1b}[2J\u{1b}[Hcleared""#), "{table}");
        assert!(table.contains(r#""half\rrewritten""#), "{table}");
        assert!(table.contains(r#""fix it\n0195ffff"#), "{table}");
        // Plain titles are shown as they are.
        assert!(
            shown("fix the build") == "fix the build" && shown("ü ok") == "ü ok",
            "{}",
            shown("fix the build")
        );
    }

    #[test]
    fn ids_and_projects_cannot_steer_the_terminal_or_forge_rows() {
        let mut forged = session("0194\r\n\x1b[2Jx");
        forged.project_slug = "al\npha\x1b[H".into();
        let sessions = [forged, session("0195ffff-1111")];
        let table = ps_table(&sessions, at("2026-12-08T10:02:05Z"));
        assert!(!table.contains(['\x1b', '\r']), "{table:?}");
        assert_eq!(table.lines().count(), 3, "{table}");
        let said = [
            resolve(&sessions, "zz").unwrap_err(),
            stop_question(&sessions[0].id, None),
        ];
        for text in said {
            assert!(!text.chars().any(char::is_control), "{text:?}");
        }
        // The id itself is kept for the calls made with it.
        assert_eq!(resolve(&sessions, "0194").unwrap(), sessions[0].id);
    }

    #[test]
    fn the_stop_question_cannot_be_rewritten_by_the_title() {
        for title in FORGED_TITLES {
            let question = stop_question(FULL_ID, Some(title));
            assert!(!question.chars().any(char::is_control), "{question:?}");
            assert!(question.starts_with(&format!("Stop remote session {FULL_ID} (\"")));
        }
    }

    #[test]
    fn the_json_keeps_titles_as_they_are() {
        let sessions: Vec<RemoteSession> = FORGED_TITLES
            .iter()
            .map(|title| {
                let mut s = session(FULL_ID);
                s.title = Some(title.to_string());
                s
            })
            .collect();
        let json: serde_json::Value = serde_json::from_str(&ps_json(&sessions)).unwrap();
        for (row, title) in json.as_array().unwrap().iter().zip(FORGED_TITLES) {
            assert_eq!(row["title"], title);
        }
    }

    #[test]
    fn the_json_is_the_sessions_with_their_state() {
        let mut starting = session(FULL_ID);
        starting.pod_state = "launching".into();
        let json: serde_json::Value = serde_json::from_str(&ps_json(&[starting])).unwrap();
        assert_eq!(
            json,
            serde_json::json!([{
                "id": FULL_ID,
                "project_slug": "alpha",
                "title": null,
                "pod_state": "launching",
                "terminal_attached": false,
                "created_at": "2026-12-08T10:00:00Z",
                "state": "starting",
            }])
        );
        assert_eq!(ps_json(&[]), "[]\n");
    }
}
