//! `visdom remote attach`: this terminal connected to a remote session's
//! Claude through the Orchestrator's terminal relay,
//! `GET /api/v1/chat_sessions/{id}/terminal` (a WebSocket, the developer's
//! bearer token in `Authorization`).
//!
//! The frames, as the Orchestrator's `chat_terminal` route speaks them:
//! binary frames carry terminal bytes both ways; a text frame
//! `{"resize":{"rows":R,"cols":C}}` from here resizes the pod's TTY (the
//! first one is what lets herdr attach: a fresh exec TTY is 0x0); the
//! server's text frame [`TAKEOVER_MESSAGE`] says another terminal took
//! over, [`REVOKED_MESSAGE`] that the user lost access, and a close without
//! either that the relay ended on the server's side.
//! The server pings every minute and drops a client it has not heard from
//! for two, so the relay answers pings while nobody types.
//!
//! The relay runs on the calling thread over a non-blocking socket: it waits
//! in `poll` on the connection and on a pipe the keyboard rings, so a frame
//! that arrives slowly never keeps it from what is typed, and a paste never
//! keeps it from what arrives (it sends a pass's worth, then reads). The
//! keyboard is read on a thread of its own into a bounded queue, and that
//! thread is stopped and joined before the relay returns. Sending is
//! bounded: a connection that takes nothing for [`SEND_TIMEOUT`] ends the
//! relay, and so does one that brings nothing for [`SILENCE_TIMEOUT`]. The terminal is in raw mode for the relay and is put back however
//! it ends: detached, an error, a panic or a signal. Ctrl-\ ([`DETACH_KEY`])
//! detaches and leaves the session running.
//!
//! The upgrade request is made here rather than by tungstenite, so that a
//! refusal's body is read whole, however it is split on the way. It goes
//! through the proxy the environment names (`HTTPS_PROXY`, `NO_PROXY`, …), as
//! the Orchestrator's other calls do: an `http://` one, over `CONNECT`.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use tungstenite::client::IntoClientRequest;
use tungstenite::error::{Error as WsError, ProtocolError, SubProtocolError};
use tungstenite::protocol::Role;
use tungstenite::Message;

use crate::orchestrator::{id_segment, Problem, LOG_IN_AGAIN};
use crate::remote::shown;

/// The key that detaches: Ctrl-\.
pub const DETACH_KEY: u8 = 0x1c;
/// What is said once [`DETACH_KEY`] works.
const DETACH_HINT: &str = "Connected. Ctrl-\\ detaches.";
/// The Orchestrator starts a pod that is not running and waits up to 120 s
/// for it before it upgrades, so the handshake outlasts that.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(150);
/// Reaching the Orchestrator at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a refusal's body may take to come after its headers.
const BODY_WAIT: Duration = Duration::from_secs(5);
/// The most of a refusal's body that is read.
const MAX_BODY: usize = 64 * 1024;
/// The longest headers an answer to the upgrade may have.
const MAX_HEAD: usize = 64 * 1024;
/// How often the window size is looked at.
const SIZE_POLL: Duration = Duration::from_millis(200);
/// What the Orchestrator sends a terminal before closing it, once another
/// terminal attached (its `chat_terminal::TAKEOVER_MESSAGE`).
pub const TAKEOVER_MESSAGE: &str = "detached: another terminal attached";
/// What it sends before closing a terminal whose user may no longer use the
/// session (its `chat_terminal::REVOKED_MESSAGE`).
pub const REVOKED_MESSAGE: &str = "detached: you no longer have access to this session";
/// The size sent when the terminal's own cannot be read.
const DEFAULT_SIZE: (u16, u16) = (24, 80);
/// How long the connection may accept nothing of what is sent before the
/// relay gives up on it.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(20);
/// How long nothing may arrive before the connection counts as lost: the
/// Orchestrator pings every minute, and drops a client after two.
pub const SILENCE_TIMEOUT: Duration = Duration::from_secs(150);
/// How long closing the connection may take when the relay ends from this
/// side.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the start of an escape sequence is held back, waiting for the
/// rest of it in the next read, before it is sent as it is (a lone Escape
/// key).
const ESCAPE_WAIT: Duration = Duration::from_millis(25);
/// The longest start of an escape sequence held back.
const MAX_HELD: usize = 32;
/// How many reads of the keyboard (of at most 4 KiB each) may wait for the
/// relay; past that the keyboard is held back, and the terminal holds what
/// is typed.
const KEY_QUEUE: usize = 16;
/// How much of what was typed one pass of the relay reads, and sends, before
/// it looks at the connection again.
const KEY_BUDGET: usize = 64 * 1024;
/// How much of what was typed may wait here for the connection, so that a
/// Ctrl-\ behind a large paste is still seen; past that the keyboard is held
/// back.
const MAX_TYPED_AHEAD: usize = 16 * 1024 * 1024;
/// How much of what arrived (bytes of its frames) one pass of the relay takes
/// before it looks at the keyboard again.
const OUTPUT_BUDGET: usize = 64 * 1024;
/// How often the relay looks again whether the terminal takes output, when
/// it did not.
const OUTPUT_RETRY: Duration = Duration::from_millis(10);
/// How long nothing must be typed for a paste to count as over, once the
/// session it was meant for is gone, and how long that may take, in
/// milliseconds.
const PASTE_QUIET_MS: libc::c_int = 50;
const PASTE_WAIT_MS: i64 = 1000;
/// How often a keyboard reader whose queue is full looks again.
const QUEUE_RETRY: Duration = Duration::from_millis(10);

/// How an attached session came to an end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The developer pressed the detach key (or standard input ended); the
    /// session keeps running in its pod.
    Detached,
    /// Another terminal attached to the session.
    TakenOver,
    /// The user may no longer use the session.
    AccessLost,
    /// The Orchestrator closed the connection, or it dropped; the text says
    /// how.
    Closed(String),
    /// What the session showed could not be written here (standard output
    /// closed, a full disk); the text says why. The session keeps running.
    LocalOutput(String),
}

/// The relay's address: `http` becomes `ws`, `https` becomes `wss`, in
/// any case. Any other scheme is left as it is, for [`connect`] to refuse.
/// The id is one segment of its path ([`id_segment`]); one that cannot be
/// is refused.
pub fn terminal_url(base: &str, id: &str) -> Result<String, String> {
    let segment = id_segment(id).map_err(|e| format!("cannot attach: {e}"))?;
    let base = base.trim_end_matches('/');
    let base = match base.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => format!("wss://{rest}"),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => format!("ws://{rest}"),
        _ => base.to_owned(),
    };
    Ok(format!("{base}/api/v1/chat_sessions/{segment}/terminal"))
}

/// The text frame that resizes the pod's terminal.
pub fn resize_frame(rows: u16, cols: u16) -> String {
    format!(r#"{{"resize":{{"rows":{rows},"cols":{cols}}}}}"#)
}

/// The session status a 409 names. The Orchestrator answers
/// `application/problem+json` whose `detail` is `status=<Status>` (`status`
/// there is the HTTP code, a number); a body `{"status":"<Status>"}` is read
/// as well. `None` when the body names nothing.
fn status_in(problem: &Problem, body: &[u8]) -> Option<String> {
    let named = |s: &str| Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_owned);
    if let Some(detail) = problem.detail.as_deref().and_then(named) {
        return Some(
            detail
                .strip_prefix("status=")
                .map(str::to_owned)
                .unwrap_or(detail),
        );
    }
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    value.get("status")?.as_str().and_then(named)
}

/// The Orchestrator's code for a terminal refused to anybody but the chat's
/// creator (`ChatError::Forbidden`).
const NOT_THE_CREATOR: &str = "chat.creator_only";

/// What a refused handshake means, in the developer's words. What the
/// server named (and the id, which may come from it) is escaped.
pub fn refusal(id: &str, status: u16, body: &[u8]) -> String {
    let id = shown(id);
    let problem = Problem::from_body(body);
    match status {
        401 => format!("the Orchestrator did not accept your Visdom login (401): {LOG_IN_AGAIN}"),
        403 if problem.code.as_deref() == Some("rbac.permission_denied") => format!(
            "your role in the project of remote session {id} does not allow posting to its \
             chat, which attaching needs"
        ),
        // What the Orchestrator answers a developer who is not the chat's
        // creator. Any other 403, or one whose body did not come with the
        // headers, is told as it was answered.
        403 if problem.code.as_deref() == Some(NOT_THE_CREATOR) => format!(
            "remote session {id} is not yours: only the developer who started it can attach"
        ),
        404 => format!("the Orchestrator has no remote session {id} of yours"),
        409 => match status_in(&problem, body) {
            Some(s) => format!(
                "remote session {id} is not running ({}): there is nothing to attach to",
                shown(&s)
            ),
            None => format!("remote session {id} is not running: there is nothing to attach to"),
        },
        422 => format!(
            "remote session {id} is a chat without a terminal: only a session started with \
             `visdom push` or `visdom remote start` can be attached to"
        ),
        504 => format!(
            "the pod of remote session {id} did not start within the Orchestrator's 120 s: try \
             again in a moment"
        ),
        other => format!(
            "the Orchestrator refused to attach to remote session {id}: it {}",
            problem.answered(other)
        ),
    }
}

/// The connection under the relay's WebSocket: TCP, or TLS over it.
enum Transport {
    Plain(Tcp),
    Tls(Box<Tls>),
}

/// A TCP stream that counts what the connection took of what was sent, and
/// what it brought.
struct Tcp {
    stream: TcpStream,
    sent: u64,
    received: u64,
    /// While set (until the upgrade is answered), every read and write
    /// waits only for what is left until then, and fails with `TimedOut`
    /// once it has passed: a peer that drips a byte at a time cannot
    /// stretch a TLS handshake or a refusal's body past it.
    deadline: Option<Instant>,
}

impl Tcp {
    /// `io` on the stream, by the deadline if there is one: the socket's
    /// timeout (`set` sets it) is what is left of it, and an interrupted
    /// call is tried again while time is left.
    fn by_deadline<T>(
        &mut self,
        set: fn(&TcpStream, Option<Duration>) -> std::io::Result<()>,
        mut io: impl FnMut(&mut TcpStream) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let Some(deadline) = self.deadline else {
            return io(&mut self.stream);
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            set(&self.stream, Some(left))?;
            match io(&mut self.stream) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                done => return done,
            }
        }
    }
}

impl Read for Tcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.by_deadline(TcpStream::set_read_timeout, |s| s.read(buf))?;
        self.received += n as u64;
        Ok(n)
    }
}

impl Write for Tcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.by_deadline(TcpStream::set_write_timeout, |s| s.write(buf))?;
        self.sent += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// TLS over [`Tcp`]. Unlike `rustls::StreamOwned`, a read does not wait for
/// the records still to be sent: on a non-blocking socket, a connection that
/// is slow to take what is sent can still be read from.
struct Tls {
    conn: rustls::ClientConnection,
    tcp: Tcp,
}

impl Tls {
    /// Sends the records that wait, as far as the connection takes them.
    fn send_records(&mut self) -> std::io::Result<()> {
        while self.conn.wants_write() {
            if self.conn.write_tls(&mut self.tcp)? == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
        }
        Ok(())
    }
}

impl Read for Tls {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            // What is decrypted already comes first, without the socket.
            match self.conn.reader().read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                done => return done,
            }
            // What the peer is owed (a handshake message, a key update),
            // as far as it goes now; then the next records.
            if let Err(e) = self.send_records() {
                if !would_block(&e) {
                    return Err(e);
                }
            }
            let got = self.conn.read_tls(&mut self.tcp)?;
            self.conn
                .process_new_packets()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if got == 0 {
                // The end of the stream, and nothing more to wait for: what
                // was decrypted before it, then the end itself, clean after
                // a close_notify and cut short without one. Never a
                // `WouldBlock`, which would have the caller wait for good.
                return match self.conn.reader().read(buf) {
                    Err(e) if would_block(&e) => Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the connection closed without a TLS close_notify",
                    )),
                    done => done,
                };
            }
        }
    }
}

impl Write for Tls {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Room first: the records that wait go out as far as they can.
        if let Err(e) = self.send_records() {
            if !would_block(&e) {
                return Err(e);
            }
        }
        let n = self.conn.writer().write(buf)?;
        // What was taken is the caller's to count; a failure to send it on
        // shows in the next call.
        let _ = self.send_records();
        if n == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.conn.writer().flush()?;
        self.send_records()?;
        self.tcp.flush()
    }
}

impl Transport {
    fn tcp(&self) -> &Tcp {
        match self {
            Transport::Plain(tcp) => tcp,
            Transport::Tls(tls) => &tls.tcp,
        }
    }

    /// Every read and write from now on by `deadline` ([`Tcp::deadline`]).
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Transport::Plain(tcp) => tcp.deadline = deadline,
            Transport::Tls(tls) => tls.tcp.deadline = deadline,
        }
    }

    /// The bytes the connection took, all told.
    fn sent(&self) -> u64 {
        self.tcp().sent
    }

    fn fd(&self) -> RawFd {
        self.tcp().stream.as_raw_fd()
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Transport::Plain(tcp) => tcp.read(buf),
            Transport::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Transport::Plain(tcp) => tcp.write(buf),
            Transport::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Transport::Plain(tcp) => tcp.flush(),
            Transport::Tls(tls) => tls.flush(),
        }
    }
}

type Socket = tungstenite::WebSocket<Transport>;

/// An open relay.
pub struct Connection {
    socket: Socket,
    /// How long the connection may accept nothing of what is sent.
    send_timeout: Duration,
    /// How long the connection may bring nothing.
    silence_timeout: Duration,
}

/// Opens the relay to session `id` of the Orchestrator at `base`. A refusal
/// before the upgrade is an error in the developer's words ([`refusal`]).
pub fn connect(base: &str, token: &str, id: &str) -> Result<Connection, String> {
    let proxies = Matcher::from_system();
    open(base, token, id, HANDSHAKE_TIMEOUT, None, &proxies)
}

/// A connection to the first address of `host` that answers.
fn dial(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{host} has no address"),
        )
    }))
}

/// `host` of a URL, an IPv6 address without its brackets.
fn bare(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// Has the proxy behind `tcp` connect it to `to` (`host:port`): what is sent
/// from then on reaches `to`, and only `to`.
fn tunnel(tcp: &mut Tcp, to: &str, proxy: &Intercept) -> std::io::Result<()> {
    let mut ask = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n").into_bytes();
    if let Some(login) = proxy.basic_auth() {
        ask.extend_from_slice(b"Proxy-Authorization: ");
        ask.extend_from_slice(login.as_bytes());
        ask.extend_from_slice(b"\r\n");
    }
    ask.extend_from_slice(b"\r\n");
    tcp.write_all(&ask)?;
    let head = read_head(tcp)?;
    if !(200..300).contains(&head.status) {
        return Err(std::io::Error::other(format!(
            "it answered {}",
            head.status
        )));
    }
    // Nothing was asked of the other side yet.
    if !head.rest.is_empty() {
        return Err(std::io::Error::other("it sent more than its answer"));
    }
    Ok(())
}

/// [`connect`], the upgrade given `timeout` to finish, TLS checked against
/// `tls` (the system's roots when `None`), through the proxy `proxies` names
/// for the address, if any.
fn open(
    base: &str,
    token: &str,
    id: &str,
    timeout: Duration,
    tls: Option<Arc<rustls::ClientConfig>>,
    proxies: &Matcher,
) -> Result<Connection, String> {
    let url = terminal_url(base, id)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("the Orchestrator's address {base} cannot be used: {e}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| "your Visdom login's token cannot be sent".to_string())?,
    );
    let uri = request.uri().clone();
    // Never plain TCP for an address that did not ask for it: the token
    // would go in the clear.
    let secure = match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("wss") => true,
        Some(s) if s.eq_ignore_ascii_case("ws") => false,
        _ => {
            return Err(format!(
                "the Orchestrator's address {base} cannot be used: it is not an http or https \
                 address"
            ))
        }
    };
    let named = uri
        .host()
        .ok_or_else(|| format!("the Orchestrator's address {base} names no host"))?;
    let host = bare(named).to_owned();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    // Asked as for the Orchestrator's other calls, by its http(s) address.
    let to = format!("{named}:{port}");
    let proxy = format!("{}://{to}/", if secure { "https" } else { "http" })
        .parse()
        .ok()
        .and_then(|address| proxies.intercept(&address));
    // Its login is not part of the address.
    let proxied = proxy.as_ref().map(|p| p.uri().to_string());
    let unreachable = |e: std::io::Error| match &proxied {
        Some(proxy) => format!(
            "cannot reach the Orchestrator at {base} through the proxy {proxy} ({})",
            if is_timeout(&e) {
                format!("nothing within {} s", CONNECT_TIMEOUT.as_secs())
            } else {
                e.to_string()
            }
        ),
        None => format!("cannot reach the Orchestrator at {base} ({e})"),
    };
    let tcp = match &proxy {
        Some(proxy) if proxy.uri().scheme_str() != Some("http") => {
            return Err(format!(
                "cannot reach the Orchestrator at {base}: attaching goes through an http:// \
                 proxy only, and the one set for it (HTTPS_PROXY, HTTP_PROXY or ALL_PROXY) is \
                 {}; set another, or list the Orchestrator in NO_PROXY",
                proxy.uri()
            ))
        }
        Some(proxy) => dial(
            bare(proxy.uri().host().unwrap_or_default()),
            proxy.uri().port_u16().unwrap_or(80),
        ),
        None => dial(&host, port),
    }
    .map_err(unreachable)?;
    let _ = tcp.set_nodelay(true);
    let deadline = Instant::now() + timeout;
    let timed_out = || {
        format!(
            "the Orchestrator at {base} did not open the terminal within {} s",
            timeout.as_secs()
        )
    };
    let failed = |e: &dyn std::fmt::Display| {
        format!(
            "could not open the terminal of remote session {} at {base}: {e}",
            shown(id)
        )
    };
    let broke = |e: std::io::Error| {
        if is_timeout(&e) {
            timed_out()
        } else {
            failed(&WsError::Io(e))
        }
    };
    // Each read and write of the TLS handshake and the upgrade waits only
    // for what is left of the timeout.
    let mut tcp = Tcp {
        stream: tcp,
        sent: 0,
        received: 0,
        deadline: Some(deadline),
    };
    if let Some(proxy) = &proxy {
        tcp.deadline = Some(deadline.min(Instant::now() + CONNECT_TIMEOUT));
        tunnel(&mut tcp, &to, proxy).map_err(unreachable)?;
        tcp.deadline = Some(deadline);
    }
    let mut transport = if secure {
        let config = match tls {
            Some(config) => config,
            None => system_tls().map_err(|e| failed(&e))?,
        };
        let name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| failed(&format!("{host} is not a name a certificate can be for")))?;
        let conn = rustls::ClientConnection::new(config, name).map_err(|e| failed(&e))?;
        let mut tls = Tls { conn, tcp };
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.tcp).map_err(broke)?;
        }
        Transport::Tls(Box::new(tls))
    } else {
        Transport::Plain(tcp)
    };
    let (upgrade, key) =
        tungstenite::handshake::client::generate_request(request).map_err(|e| failed(&e))?;
    transport
        .write_all(&upgrade)
        .and_then(|()| transport.flush())
        .map_err(broke)?;
    let head = read_head(&mut transport).map_err(broke)?;
    if head.status != 101 {
        transport.set_deadline(Some(deadline.min(Instant::now() + BODY_WAIT)));
        let body = read_body(&mut transport, &head);
        return Err(refusal(id, head.status, &body));
    }
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    accepts(&head, &accept).map_err(|e| failed(&e))?;
    // The relay's socket does not block, and keeps its own deadlines.
    transport.set_deadline(None);
    Ok(Connection {
        socket: tungstenite::WebSocket::from_partially_read(
            transport,
            head.rest,
            Role::Client,
            None,
        ),
        send_timeout: SEND_TIMEOUT,
        silence_timeout: SILENCE_TIMEOUT,
    })
}

/// TLS checked against the system's root certificates.
fn system_tls() -> Result<Arc<rustls::ClientConfig>, String> {
    let found = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        return Err(format!(
            "no root certificates were found on this system ({:?})",
            found.errors
        ));
    }
    Ok(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// The status line and headers of the answer to the upgrade, and what came
/// after them.
struct Head {
    status: u16,
    /// Names in lower case.
    headers: Vec<(String, Vec<u8>)>,
    rest: Vec<u8>,
}

impl Head {
    /// The values of every header `name` (lower case), in order.
    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.headers
            .iter()
            .filter(move |(n, _)| n == name)
            .map(|(_, v)| v.trim_ascii())
    }

    /// The first header `name`, as text.
    fn header<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.values(name)
            .next()
            .and_then(|v| std::str::from_utf8(v).ok())
    }

    /// Whether there is a header `name`, whatever its value.
    fn has(&self, name: &str) -> bool {
        self.values(name).next().is_some()
    }

    /// Whether any header `name` lists `token`, in any case.
    fn lists(&self, name: &str, token: &str) -> bool {
        self.values(name)
            .filter_map(|v| std::str::from_utf8(v).ok())
            .any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    }
}

/// Reads an answer (to the upgrade, or a proxy's) up to the end of its
/// headers, by the stream's deadline.
fn read_head(stream: &mut impl Read) -> std::io::Result<Head> {
    let invalid = |what: String| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
    let mut buf = Vec::new();
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut answer = httparse::Response::new(&mut headers);
        match answer.parse(&buf) {
            Ok(httparse::Status::Complete(len)) => {
                return Ok(Head {
                    status: answer.code.unwrap_or_default(),
                    headers: answer
                        .headers
                        .iter()
                        .map(|h| (h.name.to_ascii_lowercase(), h.value.to_vec()))
                        .collect(),
                    rest: buf[len..].to_vec(),
                });
            }
            Ok(httparse::Status::Partial) => {}
            Err(e) => return Err(invalid(format!("the answer is not HTTP: {e}"))),
        }
        if buf.len() > MAX_HEAD {
            return Err(invalid(
                "the answer to the upgrade has headers too long".into(),
            ));
        }
        if !read_more(stream, &mut buf)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the connection closed before the upgrade was answered",
            ));
        }
    }
}

/// Reads what comes, by the stream's deadline, onto `buf`; false at the end
/// of the stream.
fn read_more(stream: &mut impl Read, buf: &mut Vec<u8>) -> std::io::Result<bool> {
    let mut chunk = [0u8; 4096];
    let n = stream.read(&mut chunk)?;
    buf.extend_from_slice(&chunk[..n]);
    Ok(n > 0)
}

/// A refusal's body: as much of it as comes by the transport's deadline, at
/// most [`MAX_BODY`]. Its length is the `Content-Length`, or what the chunks of
/// `Transfer-Encoding: chunked` hold, or else what comes until the
/// connection closes.
fn read_body(stream: &mut Transport, head: &Head) -> Vec<u8> {
    let chunked = head.lists("transfer-encoding", "chunked");
    let length = head
        .header("content-length")
        .and_then(|l| l.parse::<usize>().ok());
    let mut raw = head.rest.clone();
    loop {
        let (mut body, whole) = if chunked {
            dechunk(&raw)
        } else {
            let want = length.unwrap_or(usize::MAX);
            (raw[..raw.len().min(want)].to_vec(), raw.len() >= want)
        };
        if whole
            || body.len() >= MAX_BODY
            // Chunk headers of a body cut into tiny chunks.
            || raw.len() >= 4 * MAX_BODY
            || !matches!(read_more(stream, &mut raw), Ok(true))
        {
            body.truncate(MAX_BODY);
            return body;
        }
    }
}

/// The body that the chunks in `raw` hold, and whether its last chunk is
/// there.
fn dechunk(raw: &[u8]) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    let mut at = 0;
    loop {
        match httparse::parse_chunk_size(&raw[at..]) {
            Ok(httparse::Status::Complete((_, 0))) => return (body, true),
            Ok(httparse::Status::Complete((start, size))) => {
                let from = at + start;
                let end = from.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
                if end > raw.len() {
                    body.extend_from_slice(&raw[from..]);
                    return (body, false);
                }
                body.extend_from_slice(&raw[from..end]);
                // The line end after the chunk.
                at = end + 2;
                if at > raw.len() {
                    return (body, false);
                }
            }
            Ok(httparse::Status::Partial) => return (body, false),
            // Not chunks after all: what there is, is all there is.
            Err(_) => return (body, true),
        }
    }
}

/// Whether a 101 answer accepts the upgrade asked for with key whose answer
/// is `accept`, as RFC 6455 (and tungstenite) checks it.
fn accepts(head: &Head, accept: &str) -> Result<(), WsError> {
    if !head.lists("upgrade", "websocket") {
        return Err(WsError::Protocol(
            ProtocolError::MissingUpgradeWebSocketHeader,
        ));
    }
    if !head.lists("connection", "upgrade") {
        return Err(WsError::Protocol(
            ProtocolError::MissingConnectionUpgradeHeader,
        ));
    }
    // One answer, or the same one repeated: never a second that differs.
    let mut answers = head.values("sec-websocket-accept").peekable();
    if answers.peek().is_none() || !answers.all(|a| a == accept.as_bytes()) {
        return Err(WsError::Protocol(
            ProtocolError::SecWebSocketAcceptKeyMismatch,
        ));
    }
    if head.has("sec-websocket-protocol") {
        return Err(WsError::Protocol(
            ProtocolError::SecWebSocketSubProtocolError(
                SubProtocolError::ServerSentSubProtocolNoneRequested,
            ),
        ));
    }
    // Nor an extension: none was offered, and its frames could not be read.
    if head.has("sec-websocket-extensions") {
        return Err(WsError::Protocol(ProtocolError::InvalidHeader(Box::new(
            tungstenite::http::header::SEC_WEBSOCKET_EXTENSIONS,
        ))));
    }
    Ok(())
}

/// The relay, until it ends. Every pass shows what arrived (answering the
/// server's Ping as it goes, so an idle terminal is not dropped), sends what
/// was typed, notices a new window size, flushes, and waits for the
/// connection or the keyboard. Each pass takes a bounded share of both, and
/// what was typed is sent only once what was sent before has gone; until
/// then up to [`MAX_TYPED_AHEAD`] of it is read ahead and held, so that Ctrl-\
/// or the end of standard input still detaches at once. An `out` that does not
/// block (`WouldBlock`) is tried again on a later pass, and no more is read
/// from the connection meanwhile than [`OUTPUT_BUDGET`]: a terminal that
/// stopped taking output holds up neither Ctrl-\ nor the timeouts. `size` is the
/// terminal's (rows, columns).
pub fn relay(
    connection: Connection,
    keys: Keys,
    out: &mut dyn Write,
    size: &mut dyn FnMut() -> Option<(u16, u16)>,
) -> Ended {
    let Connection {
        mut socket,
        send_timeout,
        silence_timeout,
    } = connection;
    let closed = |e: WsError| {
        Ended::Closed(match e {
            WsError::ConnectionClosed | WsError::AlreadyClosed => "the connection closed".into(),
            other => format!("the connection broke: {other}"),
        })
    };
    // Never unbounded: a connection that stopped taking what is sent would
    // otherwise hold the terminal, raw and deaf to Ctrl-C, for good.
    let stalled = || {
        Ended::Closed(format!(
            "the connection stopped accepting input: nothing could be sent for {} s",
            send_timeout.as_secs()
        ))
    };
    if let Err(e) = socket.get_ref().tcp().stream.set_nonblocking(true) {
        return closed(WsError::Io(e));
    }
    let fd = socket.get_ref().fd();
    // The first thing the pod's terminal hears: its size.
    let mut last_size = size();
    let (rows, cols) = last_size.unwrap_or(DEFAULT_SIZE);
    if let Err(e) = queue(&mut socket, Message::Text(resize_frame(rows, cols).into())) {
        return closed(e);
    }
    let mut last_size_check = Instant::now();
    let mut scanner = DetachScanner::default();
    let mut held_since: Option<Instant> = None;
    // Whether some of what was sent waits for the connection to take it.
    let mut unsent = false;
    // What was typed and not yet sent, in order: a Ctrl-\ or the end of
    // standard input is seen when it is read, however slow the connection
    // is to take what came before it.
    let mut typed_ahead: VecDeque<u8> = VecDeque::new();
    // What arrived and the terminal has not taken yet.
    let mut unshown: VecDeque<u8> = VecDeque::new();
    // What the connection had taken, and since when it took no more.
    let mut progress = (socket.get_ref().sent(), Instant::now());
    // What it had brought, and since when it brought no more.
    let mut heard = (socket.get_ref().tcp().received, Instant::now());
    loop {
        // What arrived, as far as it is there now and up to a pass's worth.
        let mut taken = 0;
        let mut more_arrived = false;
        if let Err(e) = show(out, &mut unshown) {
            close(&mut socket);
            return Ended::LocalOutput(e.to_string());
        }
        while unshown.len() < OUTPUT_BUDGET {
            if taken >= OUTPUT_BUDGET {
                more_arrived = true;
                break;
            }
            match socket.read() {
                Ok(Message::Binary(bytes)) => {
                    unshown.extend(bytes.iter());
                    if let Err(e) = show(out, &mut unshown) {
                        close(&mut socket);
                        return Ended::LocalOutput(e.to_string());
                    }
                    // An empty one counts too: a stream of them must not
                    // keep the relay here.
                    taken += bytes.len().max(1);
                }
                Ok(Message::Text(text)) => {
                    let how = match text.as_str().trim() {
                        TAKEOVER_MESSAGE => Ended::TakenOver,
                        REVOKED_MESSAGE => Ended::AccessLost,
                        _ => {
                            taken += text.len().max(1);
                            continue;
                        }
                    };
                    finish_showing(out, unshown, CLOSE_TIMEOUT);
                    close(&mut socket);
                    return how;
                }
                Ok(Message::Close(frame)) => {
                    // The answer to the close, briefly.
                    finish_sending(&mut socket, CLOSE_TIMEOUT);
                    finish_showing(out, unshown, CLOSE_TIMEOUT);
                    let why = frame
                        .map(|f| f.reason.to_string())
                        .filter(|r| !r.trim().is_empty());
                    return Ended::Closed(match why {
                        Some(why) => {
                            format!("the Orchestrator closed the connection: {}", shown(&why))
                        }
                        None => "the Orchestrator closed the connection".into(),
                    });
                }
                // Pings (their Pong is queued).
                Ok(other) => taken += other.len().max(1),
                // The rest of a frame, if it started, comes later: tungstenite
                // keeps what it has of it.
                Err(WsError::Io(e)) if would_block(&e) => break,
                Err(WsError::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    finish_showing(out, unshown, CLOSE_TIMEOUT);
                    return closed(e);
                }
            }
        }
        // What was typed, read as far as there is room for it.
        let mut more_typed = false;
        // Whether all that was typed has been read.
        let mut all_read = false;
        let mut typed = 0;
        keys.drain_wake();
        while typed_ahead.len() < MAX_TYPED_AHEAD {
            if typed >= KEY_BUDGET {
                more_typed = true;
                break;
            }
            match keys.queue.try_recv() {
                Ok(chunk) => {
                    typed += chunk.len();
                    let (bytes, detached) = scanner.feed(&chunk);
                    typed_ahead.extend(bytes);
                    // What was typed before it goes too, as far as closing
                    // gets it out.
                    if detached {
                        let _ = send_keys(&mut socket, typed_ahead.into());
                        close(&mut socket);
                        return Ended::Detached;
                    }
                    held_since = scanner.holding().then(Instant::now);
                }
                Err(TryRecvError::Empty) => {
                    all_read = true;
                    break;
                }
                // Standard input ended: nothing more can be typed, so
                // leave the session running.
                Err(TryRecvError::Disconnected) => {
                    typed_ahead.extend(scanner.take_held());
                    let _ = send_keys(&mut socket, typed_ahead.into());
                    close(&mut socket);
                    return Ended::Detached;
                }
            }
        }
        if (unsent || !typed_ahead.is_empty()) && held_since.is_some() {
            // A held sequence is not let go while what was typed before it
            // has not gone, however long a pass takes: its wait starts again
            // once that has.
            held_since = Some(Instant::now());
        }
        // The rest of an escape sequence did not come: it is what was typed.
        if !unsent && all_read && held_since.is_some_and(|since| since.elapsed() >= ESCAPE_WAIT) {
            held_since = None;
            typed_ahead.extend(scanner.take_held());
        }
        // Sent a pass's worth at a time, once what was sent before has gone.
        if !unsent {
            let now = typed_ahead.len().min(KEY_BUDGET);
            if let Err(e) = send_keys(&mut socket, typed_ahead.drain(..now).collect()) {
                return closed(e);
            }
        }
        if last_size_check.elapsed() >= SIZE_POLL {
            last_size_check = Instant::now();
            let now = size();
            if now != last_size {
                last_size = now;
                if let Some((rows, cols)) = now {
                    if let Err(e) =
                        queue(&mut socket, Message::Text(resize_frame(rows, cols).into()))
                    {
                        return closed(e);
                    }
                }
            }
        }
        unsent = match socket.flush() {
            Ok(()) => false,
            Err(WsError::Io(e)) if would_block(&e) => true,
            Err(e) => return closed(e),
        };
        let sent = socket.get_ref().sent();
        if !unsent || sent != progress.0 {
            progress = (sent, Instant::now());
        } else if progress.1.elapsed() >= send_timeout {
            return stalled();
        }
        // Silence counts only while there is room to listen.
        let received = socket.get_ref().tcp().received;
        if received != heard.0 || unshown.len() >= OUTPUT_BUDGET {
            heard = (received, Instant::now());
        } else if heard.1.elapsed() >= silence_timeout {
            return Ended::Closed(format!(
                "the connection was lost: nothing came from the Orchestrator for {} s",
                silence_timeout.as_secs()
            ));
        }
        // Whether the keyboard is read on the next pass.
        let reading = typed_ahead.len() < MAX_TYPED_AHEAD;
        // Until there is something to do.
        let mut wait = SIZE_POLL.saturating_sub(last_size_check.elapsed());
        if let Some(since) = held_since.filter(|_| !unsent) {
            wait = wait.min(ESCAPE_WAIT.saturating_sub(since.elapsed()));
        }
        if unsent {
            wait = wait.min(send_timeout.saturating_sub(progress.1.elapsed()));
        }
        if more_arrived || (more_typed && reading) || (!unsent && !typed_ahead.is_empty()) {
            wait = Duration::ZERO;
        }
        // The connection is read only while there is room for what it brings.
        let mut events = if unsent { libc::POLLOUT } else { 0 };
        if unshown.len() < OUTPUT_BUDGET {
            events |= libc::POLLIN;
        }
        if !unshown.is_empty() {
            wait = wait.min(OUTPUT_RETRY);
        }
        // A negative descriptor is left out: one closed at the other end is
        // always ready, whatever is asked of it.
        let fd = if events == 0 { -1 } else { fd };
        wait_ready(fd, events, reading.then(|| keys.fd()), wait);
    }
}

/// Writes as much of `unshown` to the terminal as it takes now.
fn show(out: &mut dyn Write, unshown: &mut VecDeque<u8>) -> std::io::Result<()> {
    if unshown.is_empty() {
        return Ok(());
    }
    while !unshown.is_empty() {
        match out.write(unshown.as_slices().0) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => drop(unshown.drain(..n)),
            Err(e) if would_block(&e) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    out.flush()
}

/// Writes what is left of `unshown`, for at most `within`.
fn finish_showing(out: &mut dyn Write, mut unshown: VecDeque<u8>, within: Duration) {
    let end = Instant::now() + within;
    while show(out, &mut unshown).is_ok() && !unshown.is_empty() && Instant::now() < end {
        std::thread::sleep(OUTPUT_RETRY);
    }
}

/// The terminal that `fd` is, opened anew so that a write to it does not
/// block: set on `fd` itself, that would hold for the shell's use of the
/// terminal too. Opened by its name, or, where that is not open to this user
/// (under `sudo -u`, say), as the terminal this process is controlled by, if
/// it is that one.
fn unblocking_terminal(fd: RawFd) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let open = |name: &std::ffi::OsStr| {
        std::fs::File::options()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(name)
    };
    let mut name = [0; 1024];
    // SAFETY: fills a buffer we own, at most its length, NUL included.
    let by_name = match unsafe { libc::ttyname_r(fd, name.as_mut_ptr(), name.len()) } {
        0 => {
            // SAFETY: ttyname_r ended the name with a NUL.
            let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
            open(std::ffi::OsStr::from_bytes(name.to_bytes()))
        }
        errno => Err(std::io::Error::from_raw_os_error(errno)),
    };
    by_name.or_else(|e| {
        // SAFETY: both only ask for a session's id; -1, for a terminal that
        // controls no session of ours, is no session's.
        if unsafe { libc::tcgetsid(fd) == libc::getsid(0) } {
            open("/dev/tty".as_ref())
        } else {
            Err(e)
        }
    })
}

/// Writes `text` to the terminal `fd` is, for at most [`CLOSE_TIMEOUT`]: one
/// that stopped taking output must not keep `visdom` from ending. False,
/// with nothing written, when `fd` is no terminal that can be written to so.
pub fn say(fd: RawFd, text: &str) -> bool {
    let Ok(mut terminal) = unblocking_terminal(fd) else {
        return false;
    };
    finish_showing(&mut terminal, text.bytes().collect(), CLOSE_TIMEOUT);
    true
}

/// Queues `message` to be sent: what the connection does not take now waits
/// in the socket for the next flush.
fn queue(socket: &mut Socket, message: Message) -> Result<(), WsError> {
    match socket.write(message) {
        Err(WsError::Io(e)) if would_block(&e) => Ok(()),
        done => done,
    }
}

/// Queues what was typed, if anything was.
fn send_keys(socket: &mut Socket, keys: Vec<u8>) -> Result<(), WsError> {
    if keys.is_empty() {
        Ok(())
    } else {
        queue(socket, Message::Binary(keys.into()))
    }
}

/// Closes from this side, briefly: the relay is over either way.
fn close(socket: &mut Socket) {
    match socket.close(None) {
        Ok(()) => {}
        Err(WsError::Io(e)) if would_block(&e) => {}
        Err(_) => return,
    }
    finish_sending(socket, CLOSE_TIMEOUT);
}

/// Sends what waits to be sent, for at most `within`.
fn finish_sending(socket: &mut Socket, within: Duration) {
    let end = Instant::now() + within;
    let fd = socket.get_ref().fd();
    loop {
        match socket.flush() {
            Err(WsError::Io(e)) if would_block(&e) => {}
            _ => return,
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        wait_ready(fd, libc::POLLOUT, None, left);
    }
}

/// Waits at most `wait` for `events` on `socket`, or for `keys` to be
/// readable.
fn wait_ready(socket: RawFd, events: libc::c_short, keys: Option<RawFd>, wait: Duration) {
    let mut fds = [
        libc::pollfd {
            fd: socket,
            events,
            revents: 0,
        },
        libc::pollfd {
            // A negative descriptor is left out.
            fd: keys.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // Rounded up, so a wait of under a millisecond is not a busy loop.
    let ms = libc::c_int::try_from(wait.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
    // SAFETY: polls the two descriptors of an array we own. An interrupted
    // wait is a short one: the relay looks again.
    unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
}

fn would_block(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::WouldBlock
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Attaches this terminal (standard input and output) to session `id` until
/// it ends. Opens the relay first, so a refusal is printed on a terminal as
/// it was; then raw mode, which is undone however this returns.
///
/// A terminal that cannot be written to without waiting is refused before
/// anything is sent: once it took no more output, neither Ctrl-\ nor the
/// relay's timeouts would work.
pub fn attach(base: &str, token: &str, id: &str) -> Result<Ended, String> {
    let output = unblocking_terminal(1).map_err(|e| {
        format!(
            "cannot attach here: this terminal could not be opened for writing ({e}), which \
             attaching needs so that Ctrl-\\ works even when the terminal takes no more output"
        )
    })?;
    let connection = connect(base, token, id)?;
    let mut raw = RawMode::enter(0, &output)
        .map_err(|e| format!("could not put the terminal in raw mode ({e})"))?;
    // Said only now: before raw mode the key would end `visdom`.
    let hint = format!("{DETACH_HINT}\r\n");
    if !say(2, &hint) {
        eprint!("{hint}");
    }
    let ended = run_attached(connection, 0, &mut &output, &mut || terminal_size(0));
    // What is typed after Ctrl-\ is for the shell. However else it ended,
    // what was still being typed was for the session.
    raw.keep_typed = matches!(ended, Ok(Ended::Detached));
    ended
}

/// The relay with the keys read from `fd`, on a thread that is stopped and
/// joined before this returns: nothing typed afterwards is taken from the
/// shell.
fn run_attached(
    connection: Connection,
    fd: RawFd,
    out: &mut dyn Write,
    size: &mut dyn FnMut() -> Option<(u16, u16)>,
) -> Result<Ended, String> {
    let (reader, input) =
        KeyReader::start(fd).map_err(|e| format!("could not read the keyboard ({e})"))?;
    let ended = relay(connection, input, out, size);
    reader.stop();
    Ok(ended)
}

/// What is typed, for the relay: the reads of the keyboard on a bounded
/// queue, and a pipe that becomes readable when one is queued or the
/// keyboard is gone.
pub struct Keys {
    queue: Receiver<Vec<u8>>,
    wake: std::io::PipeReader,
}

/// The keyboard's end of [`Keys`].
pub struct KeySender {
    queue: SyncSender<Vec<u8>>,
    wake: std::io::PipeWriter,
}

/// A queue for `capacity` reads of the keyboard: its two ends.
pub fn key_queue(capacity: usize) -> std::io::Result<(KeySender, Keys)> {
    let (wake_out, wake_in) = std::io::pipe()?;
    set_nonblocking(wake_out.as_raw_fd())?;
    set_nonblocking(wake_in.as_raw_fd())?;
    let (queue_in, queue_out) = std::sync::mpsc::sync_channel(capacity);
    Ok((
        KeySender {
            queue: queue_in,
            wake: wake_in,
        },
        Keys {
            queue: queue_out,
            wake: wake_out,
        },
    ))
}

impl KeySender {
    /// Queues `chunk`, waiting while the queue is full; an error once the
    /// relay is gone.
    #[cfg(test)]
    fn send(&self, chunk: Vec<u8>) -> Result<(), std::sync::mpsc::SendError<Vec<u8>>> {
        self.queue.send(chunk)?;
        self.ring();
        Ok(())
    }

    /// Queues `chunk` if there is room.
    pub fn try_send(&self, chunk: Vec<u8>) -> Result<(), TrySendError<Vec<u8>>> {
        self.queue.try_send(chunk)?;
        self.ring();
        Ok(())
    }

    /// Wakes the relay. A full pipe already would.
    fn ring(&self) {
        let _ = (&self.wake).write(&[1]);
    }
}

impl Keys {
    /// Takes the rings, so the pipe is readable again only on a new one.
    fn drain_wake(&self) {
        let mut rings = [0u8; 256];
        while matches!((&self.wake).read(&mut rings), Ok(n) if n > 0) {}
    }

    fn fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: reads and sets the status flags of a descriptor we own.
    let ok = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The keyboard, read on a thread of its own until [`KeyReader::stop`].
struct KeyReader {
    /// Closing it wakes the thread, which then ends.
    stop: std::io::PipeWriter,
    thread: std::thread::JoinHandle<()>,
}

impl KeyReader {
    /// Reads `fd` on a new thread: every read, until it ends, on the
    /// returned queue.
    fn start(fd: RawFd) -> std::io::Result<(KeyReader, Keys)> {
        let (stopped, stop) = std::io::pipe()?;
        let (keys, input) = key_queue(KEY_QUEUE)?;
        let thread = std::thread::spawn(move || read_keys(fd, &stopped, &keys));
        Ok((KeyReader { stop, thread }, input))
    }

    /// Ends the thread and waits for it.
    fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}

/// Whether `fd` becomes readable within `wait`.
fn readable(fd: RawFd, wait: Duration) -> bool {
    let mut ready = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: polls one descriptor we own.
    unsafe { libc::poll(&mut ready, 1, ms) > 0 && ready.revents != 0 }
}

/// Sends what is read from `fd` to `keys` until `fd` ends, `keys` is gone or
/// `stop` becomes readable (its writer closed). Never blocks in a read: it
/// waits on both descriptors and reads only what is there. While the queue
/// is full it reads nothing more, but still stops when told.
fn read_keys(fd: RawFd, stop: &std::io::PipeReader, keys: &KeySender) {
    let mut buf = [0u8; 4096];
    loop {
        let mut fds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: polls the two descriptors of an array we own.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[1].revents != 0 || fds[0].revents & libc::POLLNVAL != 0 {
            return;
        }
        if fds[0].revents == 0 {
            continue;
        }
        // SAFETY: reads into a buffer we own, at most its length.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0
            && matches!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            )
        {
            continue;
        }
        if n <= 0 {
            return;
        }
        let mut chunk = buf[..n as usize].to_vec();
        loop {
            match keys.try_send(chunk) {
                Ok(()) => break,
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(back)) => {
                    chunk = back;
                    if readable(stop.as_raw_fd(), QUEUE_RETRY) {
                        return;
                    }
                }
            }
        }
    }
}

/// If `input` starts with an escape sequence that encodes Ctrl-\, its
/// length.
///
/// Agents put the terminal into an extended keyboard mode, and the key then
/// arrives as `ESC [ 92 ; <mods> u` or `ESC [ 92 ; <mods> ; <text> u` (kitty
/// protocol; sub-fields after `:` carry alternate keys and the event type,
/// the third field the key's text) or `ESC [ 27 ; <mods> ; 92 ~` (xterm
/// modifyOtherKeys). `<mods>` is 1 plus a bit mask; ctrl is bit 4, and only
/// the caps-lock (64) and num-lock (128) bits are ignored.
fn detach_sequence(input: &[u8]) -> Option<usize> {
    let body = input.strip_prefix(b"\x1b[")?;
    let end = body.iter().position(|b| !is_parameter(*b))?;
    let terminator = body[end];
    let text = std::str::from_utf8(&body[..end]).ok()?;
    let fields: Vec<&str> = text.split(';').collect();
    let first = |field: &str| field.split(':').next().and_then(|n| n.parse::<u32>().ok());
    const LOCKS: u32 = 64 | 128;
    let ctrl_only = |field: &str| first(field).is_some_and(|m| m >= 1 && (m - 1) & !LOCKS == 4);
    // Event type 3 is a key release; 1 (or absent) a press, 2 a repeat.
    let pressed = |mods: &str| {
        mods.split(':')
            .nth(1)
            .and_then(|e| e.parse::<u32>().ok())
            .unwrap_or(1)
            != 3
    };
    let is_detach = match (terminator, fields.as_slice()) {
        (b'u', [key, mods] | [key, mods, _]) => {
            first(key) == Some(u32::from(b'\\')) && ctrl_only(mods) && pressed(mods)
        }
        (b'~', [intro, mods, key]) => *intro == "27" && ctrl_only(mods) && *key == "92",
        _ => false,
    };
    is_detach.then_some(2 + end + 1)
}

/// A byte of an escape sequence's parameters.
fn is_parameter(b: u8) -> bool {
    b.is_ascii_digit() || b == b';' || b == b':'
}

/// Whether `rest`, from an Escape to the end of what was read, may be the
/// start of a detach sequence whose remainder is still to come.
fn may_continue(rest: &[u8]) -> bool {
    rest.len() <= MAX_HELD
        && match rest {
            [0x1b] => true,
            [0x1b, b'[', params @ ..] => params.iter().all(|b| is_parameter(*b)),
            _ => false,
        }
}

/// Finds the detach key in what is typed, read by read. A read that ends in
/// what may be the start of a detach sequence (a terminal can split one
/// between two reads) holds that start back until the next read tells; the
/// relay sends it as it is if nothing follows within [`ESCAPE_WAIT`].
#[derive(Default)]
pub struct DetachScanner {
    held: Vec<u8>,
}

impl DetachScanner {
    /// The keys of `chunk` (after what was held) to send now, and whether
    /// the detach key came; the keys stop before it.
    pub fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, bool) {
        let mut keys = std::mem::take(&mut self.held);
        keys.extend_from_slice(chunk);
        for i in 0..keys.len() {
            let escape = keys[i] == 0x1b;
            if keys[i] == DETACH_KEY || (escape && detach_sequence(&keys[i..]).is_some()) {
                keys.truncate(i);
                return (keys, true);
            }
            if escape && may_continue(&keys[i..]) {
                self.held = keys.split_off(i);
                return (keys, false);
            }
        }
        (keys, false)
    }

    /// Whether the start of an escape sequence is held back.
    pub fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// What is held back, to be sent now.
    pub fn take_held(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

/// The size of the terminal at `fd`: (rows, columns).
pub fn terminal_size(fd: RawFd) -> Option<(u16, u16)> {
    // SAFETY: TIOCGWINSZ fills the struct we pass.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        (libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 && ws.ws_col > 0)
            .then_some((ws.ws_row, ws.ws_col))
    }
}

/// Puts a terminal back to plain behaviour: leave the alternate screen,
/// show the cursor, reset colours, and switch off bracketed paste, mouse
/// and focus reporting, the kitty keyboard protocol and xterm's
/// modifyOtherKeys. Claude may have switched any of these on and had no
/// chance to undo them (we detached); undoing them twice is harmless.
const TERMINAL_RESET: &[u8] = b"\x1b[?1049l\x1b[?25h\x1b[0m\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[=0u\x1b[>4;0m";

/// The signals that end `visdom` while it is attached. In raw mode the
/// keyboard raises none of them; they come from outside (a closed terminal
/// window, `kill`).
const SIGNALS: [libc::c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

/// The settings to restore, and on which descriptor, for the signal
/// handler. Null while no raw mode is on.
static SAVED: AtomicPtr<libc::termios> = AtomicPtr::new(std::ptr::null_mut());
static SAVED_FD: AtomicI32 = AtomicI32::new(-1);
/// Where the signal handler writes [`TERMINAL_RESET`]: a descriptor of the
/// terminal that does not block. -1 while no raw mode is on.
static RESET_FD: AtomicI32 = AtomicI32::new(-1);

/// Throws away what was typed at the terminal `fd` and not read: a paste cut
/// off by the session's end would otherwise be the shell's to run, line by
/// line. The rest of one still arrives (the terminal holds a few KiB of it
/// at a time), so it waits for a pause, [`PASTE_WAIT_MS`] at most.
///
/// Called by the signal handler: only async-signal-safe functions.
fn discard_typed(fd: RawFd) {
    // SAFETY: a zeroed timespec, filled by the call.
    let now = || unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
        t.tv_sec as i64 * 1000 + t.tv_nsec as i64 / 1_000_000
    };
    let end = now() + PASTE_WAIT_MS;
    let mut typed = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: drops the terminal's unread input, then polls one
        // descriptor.
        let more = unsafe {
            libc::tcflush(fd, libc::TCIFLUSH);
            libc::poll(&mut typed, 1, PASTE_QUIET_MS) > 0 && typed.revents == libc::POLLIN
        };
        if !more || now() >= end {
            return;
        }
    }
}

/// Puts the terminal back, then lets the signal do what it would have done.
extern "C" fn restore_and_reraise(signal: libc::c_int) {
    let fd = SAVED_FD.load(Ordering::SeqCst);
    let saved = SAVED.load(Ordering::SeqCst);
    let reset = RESET_FD.load(Ordering::SeqCst);
    // SAFETY: tcsetattr, write, signal and raise are async-signal-safe;
    // `saved` points at settings that are never freed.
    unsafe {
        // The settings first: they never wait for the terminal. Its reset is
        // written as far as it takes it.
        if fd >= 0 && !saved.is_null() {
            discard_typed(fd);
            libc::tcsetattr(fd, libc::TCSANOW, saved);
        }
        if reset >= 0 {
            libc::write(reset, TERMINAL_RESET.as_ptr().cast(), TERMINAL_RESET.len());
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Raw mode on a terminal. Dropping it puts the terminal back: its
/// settings, and what the remote program switched on in it. A signal that
/// ends the process while it is on puts the terminal back first.
pub struct RawMode<'a> {
    fd: RawFd,
    /// The same terminal, for writing without blocking.
    output: &'a std::fs::File,
    /// Whether what was typed and not read is left for the shell, rather
    /// than thrown away.
    keep_typed: bool,
    saved: libc::termios,
    handlers: Vec<(libc::c_int, libc::sigaction)>,
}

impl RawMode<'_> {
    /// Raw mode on `fd`, put back through `output` ([`unblocking_terminal`]); an error, and nothing changed, when it cannot be
    /// had: Ctrl-\ would not detach, and Ctrl-C would end `visdom`.
    pub fn enter(fd: RawFd, output: &std::fs::File) -> std::io::Result<RawMode<'_>> {
        // SAFETY: tcgetattr fills the struct we pass.
        let saved = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            t
        };
        // Never freed: a signal handler may read it at any time.
        SAVED.store(Box::into_raw(Box::new(saved)), Ordering::SeqCst);
        SAVED_FD.store(fd, Ordering::SeqCst);
        RESET_FD.store(output.as_raw_fd(), Ordering::SeqCst);
        let mut entered = RawMode {
            fd,
            output,
            keep_typed: false,
            saved,
            handlers: Vec::new(),
        };
        for signal in SIGNALS {
            // SAFETY: a zeroed sigaction with a handler that only calls
            // async-signal-safe functions; the old one is kept.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = restore_and_reraise as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut action.sa_mask);
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, &action, &mut old) == 0 {
                    entered.handlers.push((signal, old));
                }
            }
        }
        let mut raw = saved;
        // SAFETY: termios calls on the descriptor the settings came from.
        let set = unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(fd, libc::TCSANOW, &raw)
        };
        if set != 0 {
            // Dropping `entered` puts the handlers back.
            return Err(std::io::Error::last_os_error());
        }
        Ok(entered)
    }
}

impl Drop for RawMode<'_> {
    fn drop(&mut self) {
        finish_showing(
            &mut self.output,
            TERMINAL_RESET.iter().copied().collect(),
            CLOSE_TIMEOUT,
        );
        if !self.keep_typed {
            discard_typed(self.fd);
        }
        // SAFETY: restores settings read from the same descriptor, and the
        // handlers that were there before.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
            for (signal, old) in &self.handlers {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
        }
        SAVED_FD.store(-1, Ordering::SeqCst);
        RESET_FD.store(-1, Ordering::SeqCst);
        // The settings stay allocated: a handler that is running may still
        // read them. A few bytes once per attach.
        SAVED.store(std::ptr::null_mut(), Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use tungstenite::handshake::server::{Request, Response};

    const ID: &str = "0194aaaa-1111-7000-8000-000000000001";

    #[test]
    fn the_relay_address_maps_the_scheme() {
        assert_eq!(
            terminal_url("http://h:8071", "X").unwrap(),
            "ws://h:8071/api/v1/chat_sessions/X/terminal"
        );
        assert_eq!(
            terminal_url("https://o.example/", "X").unwrap(),
            "wss://o.example/api/v1/chat_sessions/X/terminal"
        );
        // A scheme is the same in any case.
        assert_eq!(
            terminal_url("HTTPS://o.example", "X").unwrap(),
            "wss://o.example/api/v1/chat_sessions/X/terminal"
        );
        assert_eq!(
            terminal_url("Https://o.example:8443/", "X").unwrap(),
            "wss://o.example:8443/api/v1/chat_sessions/X/terminal"
        );
        assert_eq!(
            terminal_url("HTTP://h:8071", "X").unwrap(),
            "ws://h:8071/api/v1/chat_sessions/X/terminal"
        );
    }

    /// No proxy, whatever the environment says.
    fn direct() -> Matcher {
        Matcher::builder().build()
    }

    /// A server that takes one connection and reports what came on it
    /// within a moment; its address with `scheme`.
    fn listening(scheme: &str) -> (String, Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("{scheme}://{}", listener.local_addr().unwrap());
        let (tx, got) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut seen = Vec::new();
            let mut b = [0u8; 4096];
            while let Ok(n @ 1..) = s.read(&mut b) {
                seen.extend_from_slice(&b[..n]);
            }
            let _ = tx.send(seen);
        });
        (base, got)
    }

    #[test]
    fn an_https_address_in_any_case_is_spoken_to_over_tls() {
        for scheme in ["HTTPS", "Https"] {
            let (base, got) = listening(scheme);
            let opened = open(
                &base,
                "tok",
                ID,
                HANDSHAKE_TIMEOUT,
                Some(test_tls()),
                &direct(),
            );
            assert!(opened.is_err(), "{base}");
            let seen = got.recv_timeout(Duration::from_secs(10)).unwrap();
            // A TLS handshake record, and no token in the clear.
            assert_eq!(seen.first(), Some(&0x16), "{base}: {seen:?}");
            assert!(
                !String::from_utf8_lossy(&seen).contains("Bearer"),
                "{base}: the token was sent in the clear"
            );
        }
    }

    #[test]
    fn an_http_address_in_any_case_is_spoken_to() {
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        let base = rig.base.replacen("http", "HTTP", 1);
        assert!(connect(&base, "tok", ID).is_ok(), "{base}");
    }

    #[test]
    fn an_address_of_another_scheme_is_refused_before_anything_is_sent() {
        for scheme in ["ftp", "gopher"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("{scheme}://{}", listener.local_addr().unwrap());
            let err = match connect(&base, "tok", ID) {
                Err(e) => e,
                Ok(_) => panic!("{base} is not an Orchestrator's address"),
            };
            assert!(
                err.starts_with(&format!("the Orchestrator's address {base} cannot be used")),
                "{err}"
            );
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err(), "{base}: a connection was made");
        }
    }

    #[test]
    fn the_resize_frame_is_the_servers_json() {
        assert_eq!(
            resize_frame(40, 120),
            r#"{"resize":{"rows":40,"cols":120}}"#
        );
    }

    #[test]
    fn the_handshake_outlasts_the_orchestrators_wait_for_a_pod() {
        assert_eq!(HANDSHAKE_TIMEOUT, Duration::from_secs(150));
    }

    #[test]
    fn the_detach_key_splits_the_input() {
        assert_eq!(scanned(&[b"abc"]), (b"abc".to_vec(), false));
        assert_eq!(scanned(&[b"ab\x1ccd"]), (b"ab".to_vec(), true));
        assert_eq!(scanned(&[b"\x1c"]), (vec![], true));
        assert_eq!(scanned(&[b""]), (vec![], false));
    }

    #[test]
    fn the_detach_key_is_recognised_in_extended_keyboard_modes() {
        for seq in [
            &b"\x1b[92;5u"[..], // kitty: key 92 (backslash), modifiers ctrl
            b"\x1b[92;5:1u",    // with event type "press"
            b"\x1b[92:124;5u",  // with the shifted key reported
            b"\x1b[92::92;5u",  // with the base-layout key reported
            b"\x1b[92;69u",     // ctrl with caps lock on
            b"\x1b[92;133u",    // ctrl with num lock on
            b"\x1b[27;5;92~",   // xterm modifyOtherKeys
        ] {
            let mut input = b"ab".to_vec();
            input.extend_from_slice(seq);
            input.extend_from_slice(b"cd");
            assert_eq!(
                scanned(&[&input]),
                (b"ab".to_vec(), true),
                "{:?}",
                String::from_utf8_lossy(seq)
            );
        }
        for seq in [
            &b"\x1b[92;2u"[..], // shift-backslash
            b"\x1b[92;7u",      // ctrl-alt-backslash
            b"\x1b[93;5u",      // ctrl-]
            b"\x1b[92;5:3u",    // release of ctrl-backslash
            b"\x1b[27;5;93~",
            b"\x1b[A",    // arrow up
            b"\x1b[1;5C", // ctrl-right
            b"\x1b",
            b"\x1b[92;5", // cut short
        ] {
            assert_eq!(
                scanned(&[seq]),
                (seq.to_vec(), false),
                "{:?}",
                String::from_utf8_lossy(seq)
            );
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Sink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// Closes from the server's side and reads until the client's answer,
    /// so the client sees everything that was sent before (a socket closed
    /// with unread data would be reset, and the reset could overtake it).
    fn finish(ws: &mut tungstenite::WebSocket<TcpStream>) {
        let _ = ws.close(None);
        let _ = ws.flush();
        while ws.read().is_ok() {}
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The upgrade request the server saw: its path and `Authorization`.
    type Seen = Arc<Mutex<Option<(String, Option<String>)>>>;

    /// A local WebSocket server that runs `serve` on its one connection.
    struct Rig {
        base: String,
        handshake: Seen,
        server: std::thread::JoinHandle<Vec<Message>>,
    }

    // The callback's error type is tungstenite's, as big as it is.
    #[allow(clippy::result_large_err)]
    fn rig(
        serve: impl FnOnce(tungstenite::WebSocket<TcpStream>) -> Vec<Message> + Send + 'static,
    ) -> Rig {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handshake: Seen = Arc::default();
        let seen = handshake.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let ws = tungstenite::accept_hdr(stream, |request: &Request, response: Response| {
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *seen.lock().unwrap() = Some((request.uri().path().to_owned(), auth));
                Ok(response)
            })
            .unwrap();
            serve(ws)
        });
        Rig {
            base,
            handshake,
            server,
        }
    }

    /// A keyboard queue as the relay's own.
    fn keys() -> (KeySender, Keys) {
        key_queue(KEY_QUEUE).unwrap()
    }

    fn client(base: &str, input: Keys, sink: Sink) -> Receiver<Ended> {
        let (tx, rx) = std::sync::mpsc::channel();
        let base = base.to_owned();
        std::thread::spawn(move || {
            let mut sink = sink;
            let connection = connect(&base, "tok", ID).unwrap();
            let _ = tx.send(relay(connection, input, &mut sink, &mut || Some((40, 120))));
        });
        rx
    }

    #[test]
    fn the_handshake_asks_for_the_sessions_terminal_with_the_token() {
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        let _ = ended.recv_timeout(Duration::from_secs(10)).unwrap();
        rig.server.join().unwrap();
        assert_eq!(
            rig.handshake.lock().unwrap().clone(),
            Some((
                format!("/api/v1/chat_sessions/{ID}/terminal"),
                Some("Bearer tok".to_string())
            ))
        );
    }

    #[test]
    fn the_session_id_is_one_segment_of_the_relays_path() {
        const ODD_ID: &str = "a/b?c#d e";
        assert_eq!(
            terminal_url("https://o.example", ODD_ID).unwrap(),
            "wss://o.example/api/v1/chat_sessions/a%2Fb%3Fc%23d%20e/terminal"
        );
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        match connect(&rig.base, "tok", ODD_ID) {
            Ok(connection) => drop(connection),
            Err(e) => panic!("{e}"),
        }
        rig.server.join().unwrap();
        assert_eq!(
            rig.handshake.lock().unwrap().clone(),
            Some((
                "/api/v1/chat_sessions/a%2Fb%3Fc%23d%20e/terminal".to_string(),
                Some("Bearer tok".to_string())
            ))
        );
    }

    #[test]
    fn a_dot_id_is_refused_before_anything_is_sent() {
        for id in ["", ".", ".."] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let err = match connect(&base, "tok", id) {
                Err(e) => e,
                Ok(_) => panic!("{id:?} is not a session id"),
            };
            assert_eq!(
                err,
                format!("cannot attach: {id:?} is not a remote session id")
            );
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err(), "{id:?}: a connection was made");
        }
    }

    #[test]
    fn bytes_are_relayed_both_ways() {
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            loop {
                match ws.read() {
                    Ok(m @ Message::Binary(_)) => {
                        let Message::Binary(b) = &m else {
                            unreachable!()
                        };
                        ws.send(Message::Binary(b.clone())).unwrap();
                        seen.push(m);
                    }
                    Ok(m @ Message::Text(_)) => seen.push(m),
                    Ok(Message::Close(_)) | Err(_) => return seen,
                    Ok(_) => {}
                }
            }
        });
        let (keys, input) = keys();
        let sink = Sink::default();
        let ended = client(&rig.base, input, sink.clone());
        keys.send(b"ab".to_vec()).unwrap();
        wait_for("the echo", || sink.text() == "ab");
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        let seen = rig.server.join().unwrap();
        assert_eq!(
            seen[0],
            Message::Text(resize_frame(40, 120).into()),
            "the size comes first"
        );
        assert_eq!(seen[1], Message::Binary(b"ab".to_vec().into()));
        assert_eq!(seen.len(), 2, "the detach key is not sent: {seen:?}");
    }

    #[test]
    fn keys_before_the_detach_key_are_still_sent() {
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Close(_) => break,
                    Message::Binary(_) => seen.push(m),
                    _ => {}
                }
            }
            seen
        });
        let (keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        keys.send(b"xy\x1cz".to_vec()).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        assert_eq!(
            rig.server.join().unwrap(),
            vec![Message::Binary(b"xy".to_vec().into())]
        );
    }

    #[test]
    fn the_end_of_standard_input_detaches() {
        let rig = rig(|mut ws| {
            while let Ok(m) = ws.read() {
                if let Message::Close(_) = m {
                    break;
                }
            }
            vec![]
        });
        let (keys, input) = keys();
        drop(keys);
        let ended = client(&rig.base, input, Sink::default());
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        rig.server.join().unwrap();
    }

    #[test]
    fn the_servers_last_message_says_how_it_ended() {
        for (message, how) in [
            (TAKEOVER_MESSAGE, Ended::TakenOver),
            (REVOKED_MESSAGE, Ended::AccessLost),
        ] {
            let rig = rig(move |mut ws| {
                ws.send(Message::Text(message.into())).unwrap();
                finish(&mut ws);
                vec![]
            });
            let (_keys, input) = keys();
            let ended = client(&rig.base, input, Sink::default());
            assert_eq!(ended.recv_timeout(Duration::from_secs(10)).unwrap(), how);
        }
    }

    #[test]
    fn other_text_from_the_server_is_ignored() {
        let rig = rig(|mut ws| {
            ws.send(Message::Text("hello".into())).unwrap();
            ws.send(Message::Binary(b"out".to_vec().into())).unwrap();
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = keys();
        let sink = Sink::default();
        let ended = client(&rig.base, input, sink.clone());
        assert!(matches!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Closed(_)
        ));
        assert_eq!(sink.text(), "out");
    }

    #[test]
    fn a_server_close_is_reported() {
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Closed("the Orchestrator closed the connection".into())
        );
    }

    #[test]
    fn a_dropped_connection_is_reported() {
        let rig = rig(|ws| {
            drop(ws);
            vec![]
        });
        let (_keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        assert!(matches!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Closed(_)
        ));
    }

    #[test]
    fn an_idle_terminal_answers_pings() {
        let rig = rig(|mut ws| {
            ws.send(Message::Ping(b"hb".to_vec().into())).unwrap();
            let mut seen = Vec::new();
            while let Ok(m) = ws.read() {
                if let Message::Pong(_) = m {
                    seen.push(m);
                    break;
                }
            }
            finish(&mut ws);
            seen
        });
        let (_keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        let seen = rig.server.join().unwrap();
        assert_eq!(
            seen,
            vec![Message::Pong(b"hb".to_vec().into())],
            "the pong went out with no keystroke"
        );
        assert!(ended.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    #[test]
    fn a_resized_window_sends_a_resize_frame() {
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            while seen.len() < 2 {
                match ws.read() {
                    Ok(m @ Message::Text(_)) => seen.push(m),
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            finish(&mut ws);
            seen
        });
        let (_keys, input) = keys();
        let (tx, ended) = std::sync::mpsc::channel();
        let base = rig.base.clone();
        std::thread::spawn(move || {
            let connection = connect(&base, "tok", ID).unwrap();
            let mut calls = 0;
            let mut size = move || {
                calls += 1;
                Some(if calls == 1 { (24, 80) } else { (50, 132) })
            };
            let _ = tx.send(relay(connection, input, &mut Sink::default(), &mut size));
        });
        let seen = rig.server.join().unwrap();
        assert_eq!(
            seen,
            vec![
                Message::Text(resize_frame(24, 80).into()),
                Message::Text(resize_frame(50, 132).into())
            ]
        );
        let _ = ended.recv_timeout(Duration::from_secs(10));
    }

    #[test]
    fn an_unknown_size_is_sent_as_24_by_80() {
        let rig = rig(|mut ws| {
            let first = ws.read().unwrap();
            finish(&mut ws);
            vec![first]
        });
        let (_keys, input) = keys();
        let (tx, ended) = std::sync::mpsc::channel();
        let base = rig.base.clone();
        std::thread::spawn(move || {
            let connection = connect(&base, "tok", ID).unwrap();
            let _ = tx.send(relay(connection, input, &mut Sink::default(), &mut || None));
        });
        assert_eq!(
            rig.server.join().unwrap(),
            vec![Message::Text(resize_frame(24, 80).into())]
        );
        let _ = ended.recv_timeout(Duration::from_secs(10));
    }

    #[test]
    fn the_handshake_waits_for_a_pod_that_is_still_starting() {
        // Longer than a read of the relay may block: the handshake has its
        // own, long timeout.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            let mut ws = tungstenite::accept(stream).unwrap();
            finish(&mut ws);
        });
        assert!(connect(&base, "tok", ID).is_ok());
    }

    /// A server that takes the upgrade request and answers `parts`, each
    /// in a segment of its own, then holds the connection for `hold`.
    fn answering(parts: Vec<Vec<u8>>, hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = Vec::new();
            let mut b = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
                request.push(b[0]);
            }
            let text = String::from_utf8_lossy(&request).to_lowercase();
            assert!(text.contains("authorization: bearer tok"), "{text}");
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = s.write_all(part);
                let _ = s.flush();
            }
            std::thread::sleep(hold);
        });
        base
    }

    /// How a refusal's body is sent.
    #[derive(Clone, Copy)]
    enum Body {
        /// With the headers, in one segment.
        Whole,
        /// In a segment after the headers'.
        Split,
        /// `Transfer-Encoding: chunked`, a chunk a segment.
        Chunked,
    }

    /// A server that refuses the upgrade with this status line and body.
    fn refusing(status: &str, body: &'static str, how: Body) -> String {
        let head = |framing: String| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/problem+json\r\n{framing}Connection: close\r\n\r\n"
            )
            .into_bytes()
        };
        let length = format!("Content-Length: {}\r\n", body.len());
        let parts = match how {
            Body::Whole => vec![[head(length), body.as_bytes().to_vec()].concat()],
            Body::Split => vec![head(length), body.as_bytes().to_vec()],
            Body::Chunked => {
                let mut parts = vec![head("Transfer-Encoding: chunked\r\n".into())];
                let bytes = body.as_bytes();
                let half = bytes.len() / 2;
                for piece in [&bytes[..half], &bytes[half..]] {
                    if !piece.is_empty() {
                        let mut chunk = format!("{:x}\r\n", piece.len()).into_bytes();
                        chunk.extend_from_slice(piece);
                        chunk.extend_from_slice(b"\r\n");
                        parts.push(chunk);
                    }
                }
                parts.push(b"0\r\n\r\n".to_vec());
                parts
            }
        };
        answering(parts, Duration::ZERO)
    }

    fn refused_with(status: &str, body: &'static str, how: Body) -> String {
        match connect(&refusing(status, body, how), "tok", ID) {
            Err(e) => e,
            Ok(_) => panic!("the handshake should fail"),
        }
    }

    fn refused(status: &str, body: &'static str) -> String {
        refused_with(status, body, Body::Whole)
    }

    #[test]
    fn a_session_that_is_not_running_says_its_status() {
        // As the Orchestrator answers it.
        let problem = r#"{"type":"about:blank","title":"Conflict","status":409,"detail":"status=Completed","code":"chat_session.not_active","trace_id":"t"}"#;
        assert_eq!(
            refused("409 Conflict", problem),
            format!(
                "remote session {ID} is not running (Completed): there is nothing to attach to"
            )
        );
        assert_eq!(
            refused("409 Conflict", r#"{"status":"Failed"}"#),
            format!("remote session {ID} is not running (Failed): there is nothing to attach to")
        );
        assert_eq!(
            refused("409 Conflict", ""),
            format!("remote session {ID} is not running: there is nothing to attach to")
        );
        // However the body comes after the headers, it is read whole.
        for how in [Body::Split, Body::Chunked] {
            assert_eq!(
                refused_with("409 Conflict", problem, how),
                format!(
                    "remote session {ID} is not running (Completed): there is nothing to attach to"
                )
            );
        }
    }

    #[test]
    fn each_refusal_has_its_own_message() {
        let creator = r#"{"status":403,"code":"chat.creator_only","detail":"only the chat's creator may attach a terminal"}"#;
        assert_eq!(
            refused("403 Forbidden", creator),
            format!(
                "remote session {ID} is not yours: only the developer who started it can attach"
            )
        );
        // The owner, but their role in the project may not post to its chat.
        let rbac = r#"{"status":403,"code":"rbac.permission_denied","detail":"forbidden"}"#;
        assert_eq!(
            refused("403 Forbidden", rbac),
            format!(
                "your role in the project of remote session {ID} does not allow posting to its \
                 chat, which attaching needs"
            )
        );
        let unknown =
            r#"{"status":404,"code":"chat_session.unknown","detail":"chat session not found"}"#;
        assert_eq!(
            refused("404 Not Found", unknown),
            format!("the Orchestrator has no remote session {ID} of yours")
        );
        let not_interactive = r#"{"status":422,"code":"chat.not_interactive","detail":"a terminal can attach only to an interactive chat"}"#;
        assert!(refused("422 Unprocessable Entity", not_interactive)
            .starts_with(&format!("remote session {ID} is a chat without a terminal")));
        let pod = r#"{"status":504,"code":"chat.pod_not_ready","detail":"the chat's pod did not become ready in time"}"#;
        assert_eq!(
            refused("504 Gateway Timeout", pod),
            format!(
                "the pod of remote session {ID} did not start within the Orchestrator's 120 s: \
                 try again in a moment"
            )
        );
        assert!(refused("401 Unauthorized", "").contains("log in again with `visdom login`"));
        // Only the creator-only code says the session is someone else's.
        let other = r#"{"status":403,"code":"something.else","detail":"no"}"#;
        assert_eq!(
            refused("403 Forbidden", other),
            format!(
                "the Orchestrator refused to attach to remote session {ID}: it answered 403 \
                 (something.else): no"
            )
        );
        for body in ["<html><body>403 Forbidden</body></html>", ""] {
            assert_eq!(
                refused("403 Forbidden", body),
                format!(
                    "the Orchestrator refused to attach to remote session {ID}: it answered 403"
                )
            );
        }
        // A body that comes after the headers is read as well.
        for how in [Body::Split, Body::Chunked] {
            assert_eq!(
                refused_with("403 Forbidden", creator, how),
                format!(
                    "remote session {ID} is not yours: only the developer who started it can \
                     attach"
                )
            );
            assert_eq!(
                refused_with("403 Forbidden", rbac, how),
                format!(
                    "your role in the project of remote session {ID} does not allow posting to \
                     its chat, which attaching needs"
                )
            );
        }
        let busy = r#"{"status":503,"code":"runs.no_capacity","detail":"no room for another pod"}"#;
        assert_eq!(
            refused("503 Service Unavailable", busy),
            format!(
                "the Orchestrator refused to attach to remote session {ID}: it answered 503 \
                 (runs.no_capacity): no room for another pod"
            )
        );
    }

    /// Whether `text` has no control character that could steer a terminal.
    fn plain(text: &str) -> bool {
        !text.chars().any(char::is_control)
    }

    #[test]
    fn what_a_refusal_names_is_escaped() {
        let bodies: [(u16, &[u8]); 4] = [
            (409, br#"{"detail":"status=Completed\u001b[31m\r\nfake"}"#),
            (409, br#"{"status":"Failed\u001b]0;title\u0007"}"#),
            (
                503,
                br#"{"code":"runs\u001b[2J","detail":"no room\r\nfake line"}"#,
            ),
            (403, br#"{"code":"other","detail":"\u001b[1Ano"}"#),
        ];
        for (status, body) in bodies {
            let said = refusal(ID, status, body);
            assert!(plain(&said), "{status}: {said:?}");
        }
        // Plain text is left as it is.
        assert_eq!(
            refusal(ID, 409, br#"{"detail":"status=Completed"}"#),
            format!(
                "remote session {ID} is not running (Completed): there is nothing to attach to"
            )
        );
        // The id may come from the server too.
        for status in [401, 403, 404, 409, 422, 500, 504] {
            let said = refusal("x\x1b[2J\r\nfake", status, b"");
            assert!(plain(&said), "{status}: {said:?}");
        }
    }

    #[test]
    fn a_close_reason_is_escaped() {
        let rig = rig(|mut ws| {
            let _ = ws.close(Some(tungstenite::protocol::CloseFrame {
                code: tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "bye\x1b[2J\r\nfake line".into(),
            }));
            let _ = ws.flush();
            while ws.read().is_ok() {}
            vec![]
        });
        let (_keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        match ended.recv_timeout(Duration::from_secs(10)).unwrap() {
            Ended::Closed(why) => assert!(
                plain(&why) && why.starts_with("the Orchestrator closed the connection: "),
                "{why:?}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_refusals_body_is_read_up_to_a_cap() {
        // A body that never ends: only its start is read, and at once.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0u8; 4096];
            let _ = s.read(&mut b);
            let _ = s.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/problem+json\r\nContent-Length: 1000000000\r\n\r\n{\"code\":\"chat.creator_only\",\"detail\":\"",
            );
            let filler = [b'x'; 16 * 1024];
            while s.write_all(&filler).is_ok() {}
        });
        let started = Instant::now();
        let err = match connect(&base, "tok", ID) {
            Err(e) => e,
            Ok(_) => panic!("the handshake should fail"),
        };
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            err,
            format!("the Orchestrator refused to attach to remote session {ID}: it answered 403")
        );
    }

    #[test]
    fn a_refusals_body_that_does_not_come_is_not_waited_for_long() {
        // The headers promise a body that never comes; the connection stays.
        let base = answering(
            vec![b"HTTP/1.1 409 Conflict\r\nContent-Length: 100\r\n\r\n{".to_vec()],
            Duration::from_secs(10),
        );
        let started = Instant::now();
        let err = match open(&base, "tok", ID, Duration::from_secs(1), None, &direct()) {
            Err(e) => e,
            Ok(_) => panic!("the handshake should fail"),
        };
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            err,
            format!("remote session {ID} is not running: there is nothing to attach to")
        );
    }

    /// A server that answers the upgrade request with what `answer` makes
    /// of the `Sec-WebSocket-Accept` the request asks for, then holds the
    /// connection a moment.
    fn upgrading(answer: impl FnOnce(&str) -> Vec<u8> + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = Vec::new();
            let mut b = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && s.read(&mut b).unwrap_or(0) == 1 {
                request.push(b[0]);
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let key = text
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim().to_owned())
                })
                .expect("the request has a key");
            let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
            let _ = s.write_all(&answer(&accept));
            let _ = s.flush();
            std::thread::sleep(Duration::from_millis(500));
        });
        base
    }

    /// A 101 answer with these header lines (each ending in CRLF).
    fn switching(lines: &str) -> Vec<u8> {
        format!("HTTP/1.1 101 Switching Protocols\r\n{lines}\r\n").into_bytes()
    }

    fn upgrade_error(answer: impl FnOnce(&str) -> Vec<u8> + Send + 'static) -> String {
        let base = upgrading(answer);
        match connect(&base, "tok", ID) {
            Err(e) => {
                let start =
                    format!("could not open the terminal of remote session {ID} at {base}: ");
                assert!(e.starts_with(&start), "{e}");
                e[start.len()..].to_owned()
            }
            Ok(_) => panic!("the upgrade should be refused"),
        }
    }

    #[test]
    fn an_upgrade_is_accepted_with_its_headers_on_several_lines() {
        // `Connection` twice, the token on the second line.
        let base = upgrading(|accept| {
            switching(&format!(
                "Upgrade: websocket\r\nConnection: keep-alive\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n"
            ))
        });
        assert!(connect(&base, "tok", ID).is_ok());
        // The same accept twice is still the one asked for.
        let base = upgrading(|accept| {
            switching(&format!(
                "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n"
            ))
        });
        assert!(connect(&base, "tok", ID).is_ok());
    }

    #[test]
    fn an_upgrade_with_a_conflicting_second_accept_is_refused() {
        for twice in [
            "Sec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Accept: AAAA\r\n",
            "Sec-WebSocket-Accept: AAAA\r\nSec-WebSocket-Accept: {accept}\r\n",
        ] {
            let e = upgrade_error(move |accept| {
                switching(&format!(
                    "Upgrade: websocket\r\nConnection: Upgrade\r\n{}",
                    twice.replace("{accept}", accept)
                ))
            });
            assert!(e.contains("Sec-WebSocket-Accept"), "{e}");
        }
    }

    #[test]
    fn an_upgrade_with_a_wrong_accept_is_refused() {
        let e = upgrade_error(|_| {
            switching(
                "Upgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n",
            )
        });
        assert!(
            e.contains("Key mismatch in \"Sec-WebSocket-Accept\""),
            "{e}"
        );
        let e = upgrade_error(|_| switching("Upgrade: websocket\r\nConnection: Upgrade\r\n"));
        assert!(
            e.contains("Key mismatch in \"Sec-WebSocket-Accept\""),
            "{e}"
        );
    }

    #[test]
    fn an_upgrade_without_upgrade_or_connection_is_refused() {
        let e = upgrade_error(|accept| {
            switching(&format!(
                "Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n"
            ))
        });
        assert!(e.contains("No \"Upgrade: websocket\" header"), "{e}");
        let e = upgrade_error(|accept| {
            switching(&format!(
                "Upgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n"
            ))
        });
        assert!(e.contains("No \"Connection: upgrade\" header"), "{e}");
        let e = upgrade_error(|accept| {
            switching(&format!(
                "Upgrade: websocket\r\nConnection: keep-alive\r\nSec-WebSocket-Accept: {accept}\r\n"
            ))
        });
        assert!(e.contains("No \"Connection: upgrade\" header"), "{e}");
    }

    #[test]
    fn an_upgrade_with_a_subprotocol_nobody_asked_for_is_refused() {
        for protocol in [&b"chat"[..], b"", b"\xff\xfe"] {
            let protocol = protocol.to_vec();
            let e = upgrade_error(move |accept| {
                [
                    format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                         Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\
                         Sec-WebSocket-Protocol: "
                    )
                    .into_bytes(),
                    protocol,
                    b"\r\n\r\n".to_vec(),
                ]
                .concat()
            });
            assert!(
                e.contains("Server sent a subprotocol but none was requested"),
                "{e}"
            );
        }
    }

    #[test]
    fn an_upgrade_with_an_extension_nobody_asked_for_is_refused() {
        let e = upgrade_error(|accept| {
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\
                 Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
            )
            .into_bytes()
        });
        assert!(e.contains("sec-websocket-extensions"), "{e}");
    }

    #[test]
    fn an_answer_that_is_not_http_is_refused() {
        let e = upgrade_error(|_| b"SSH-2.0-OpenSSH_9.6\r\n\r\n".to_vec());
        assert!(e.contains("the answer is not HTTP"), "{e}");
    }

    #[test]
    fn an_answer_with_headers_over_the_cap_is_refused() {
        // One header that never ends, past MAX_HEAD.
        let e = upgrade_error(|_| {
            let mut answer = b"HTTP/1.1 101 Switching Protocols\r\nX-Filler: ".to_vec();
            answer.resize(answer.len() + MAX_HEAD + 8192, b'a');
            answer
        });
        assert!(
            e.contains("the answer to the upgrade has headers too long"),
            "{e}"
        );
    }

    #[test]
    fn a_chunked_refusal_named_on_a_second_line_is_read_whole() {
        let problem = r#"{"detail":"status=Completed"}"#;
        let half = problem.len() / 2;
        let base = answering(
            vec![
                b"HTTP/1.1 409 Conflict\r\nTransfer-Encoding: identity\r\nTransfer-Encoding: chunked\r\n\r\n"
                    .to_vec(),
                format!("{half:x}\r\n{}\r\n", &problem[..half]).into_bytes(),
                format!("{:x}\r\n{}\r\n0\r\n\r\n", problem.len() - half, &problem[half..])
                    .into_bytes(),
            ],
            Duration::ZERO,
        );
        match connect(&base, "tok", ID) {
            Err(e) => assert_eq!(
                e,
                format!(
                    "remote session {ID} is not running (Completed): there is nothing to attach to"
                )
            ),
            Ok(_) => panic!("the handshake should fail"),
        }
    }

    #[test]
    fn an_orchestrator_that_cannot_be_reached_says_where() {
        // Nothing listens on port 1.
        let err = match connect("http://127.0.0.1:1", "tok", ID) {
            Err(e) => e,
            Ok(_) => panic!("nothing listens there"),
        };
        assert!(
            err.starts_with("cannot reach the Orchestrator at http://127.0.0.1:1"),
            "{err}"
        );
    }

    #[test]
    fn tls_is_set_up_for_an_https_orchestrator() {
        // A server that speaks no TLS: the handshake fails, as an error,
        // which shows the client's TLS (and its crypto provider) is wired.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("https://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        });
        let err = match connect(&base, "tok", ID) {
            Err(e) => e,
            Ok(_) => panic!("there is no TLS there"),
        };
        assert!(err.contains("could not open the terminal"), "{err}");
    }

    /// A throwaway CA, and a certificate it issued for localhost and
    /// 127.0.0.1 with its key (P-256), all DER in base64: for the tests'
    /// TLS server only.
    const TEST_CA: &str = "MIIBaDCCAQ6gAwIBAgIUdeqjF508XQse2Bv5ux77zS9St7QwCgYIKoZIzj0EAwIwGTEXMBUGA1UEAwwOdmlzZG9tIHRlc3QgQ0EwIBcNMjYxMjExMDcxMzExWhgPMjEyNjExMTcwNzEzMTFaMBkxFzAVBgNVBAMMDnZpc2RvbSB0ZXN0IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEPMULYpghYU4DxZaCZBWXRV2qYUrc9SaczdqIDrY45PGCmQaOybziMLeaH48DjeG3kdSi2OOyCbwt3UBf+ov4oaMyMDAwHQYDVR0OBBYEFBCEP8XyvxWq6+2yRebn8UouQ1jYMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgOsm+w++EXFsRB/c/mxmiKhI0Ead//+QfutSw3p1UKVMCIQCJFi41Y4/D8oTBPdJmqATj92VU3zPxHD3iUyWRHGPXyA==";
    const TEST_CERT: &str = "MIIBgjCCASigAwIBAgIUY+MexhanwdwvPoAOupALKWMY9vYwCgYIKoZIzj0EAwIwGTEXMBUGA1UEAwwOdmlzZG9tIHRlc3QgQ0EwIBcNMjYxMjExMDcxMzExWhgPMjEyNjExMTcwNzEzMTFaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABImiVRqHSSkkuv1Sm88LQ7zvJ9/Yx8WbGoyc/7aTsHsavfN8SzfDvfTPNQaqKbYilL8qWa+gfOY73w9x1lw2E2KjUTBPMAwGA1UdEwEB/wQCMAAwGgYDVR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMBMGA1UdJQQMMAoGCCsGAQUFBwMBMA4GA1UdDwEB/wQEAwIHgDAKBggqhkjOPQQDAgNIADBFAiBlZCEWUehg1DolGbE4RB2dH3PHtfaGrmFvWKU9o4BoswIhAPvwH1Na6pd72QqgEoWBAIbSE+tUJsjZCq6ShZ2CxIgB";
    const TEST_KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQglVgN7ELO4FwH+29uhf/61lnQ74wzVDGMvZ5E/W6dVoGhRANCAASJolUah0kpJLr9UpvPC0O87yff2MfFmxqMnP+2k7B7Gr3zfEs3w730zzUGqim2IpS/KlmvoHzmO98PcdZcNhNi";

    fn der(base64: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(base64)
            .unwrap()
    }

    /// The client's TLS, trusting the test CA only.
    fn test_tls() -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der(TEST_CA).into()).unwrap();
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    type TlsServerStream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

    /// A local TLS server that runs `serve` on its one connection; its
    /// address, `https`.
    fn tls_server(serve: impl FnOnce(TlsServerStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("https://{}", listener.local_addr().unwrap());
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![der(TEST_CERT).into()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(der(TEST_KEY)).into(),
                )
                .unwrap(),
        );
        std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let conn = rustls::ServerConnection::new(config).unwrap();
            serve(rustls::StreamOwned::new(conn, tcp));
        });
        base
    }

    #[test]
    fn the_relay_works_over_tls_and_shows_all_that_came_in_one_record() {
        let (tx, seen) = std::sync::mpsc::channel();
        let base = tls_server(move |stream| {
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = vec![ws.read().unwrap()];
            // Three frames in one write: one TLS record. Then nothing more
            // until the client speaks.
            for part in ["a", "b", "c"] {
                ws.write(Message::Binary(part.as_bytes().to_vec().into()))
                    .unwrap();
            }
            ws.flush().unwrap();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Close(_) => break,
                    m => got.push(m),
                }
            }
            let _ = tx.send(got);
        });
        let connection = open(
            &base,
            "tok",
            ID,
            HANDSHAKE_TIMEOUT,
            Some(test_tls()),
            &direct(),
        )
        .unwrap();
        let (keys, input) = keys();
        let sink = Sink::default();
        let shown = sink.clone();
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sink = sink;
            let _ = done.send(relay(connection, input, &mut sink, &mut || Some((40, 120))));
        });
        wait_for("the three frames", || shown.text() == "abc");
        keys.send(b"k".to_vec()).unwrap();
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(10)).unwrap(),
            vec![
                Message::Text(resize_frame(40, 120).into()),
                Message::Binary(b"k".to_vec().into())
            ]
        );
    }

    #[test]
    fn a_refusal_over_tls_is_read_whole() {
        let creator = r#"{"status":403,"code":"chat.creator_only","detail":"only the chat's creator may attach a terminal"}"#;
        let base = tls_server(move |mut stream| {
            let mut request = Vec::new();
            let mut b = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut b).unwrap_or(0) == 1 {
                request.push(b[0]);
            }
            let head = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\n\r\n",
                creator.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(100));
            let _ = stream.write_all(creator.as_bytes());
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(500));
        });
        match open(
            &base,
            "tok",
            ID,
            HANDSHAKE_TIMEOUT,
            Some(test_tls()),
            &direct(),
        ) {
            Err(e) => assert_eq!(
                e,
                format!(
                    "remote session {ID} is not yours: only the developer who started it can \
                     attach"
                )
            ),
            Ok(_) => panic!("the handshake should fail"),
        }
    }

    #[test]
    fn a_tls_connection_dropped_without_close_notify_ends_the_relay() {
        // The server's TCP goes away mid-relay, with no TLS close_notify.
        let base = tls_server(|stream| {
            let mut ws = tungstenite::accept(stream).unwrap();
            let _ = ws.read();
            drop(ws);
        });
        let connection = open(
            &base,
            "tok",
            ID,
            HANDSHAKE_TIMEOUT,
            Some(test_tls()),
            &direct(),
        )
        .unwrap();
        let (_keys, input) = keys();
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(relay(connection, input, &mut Sink::default(), &mut || {
                Some((40, 120))
            }));
        });
        match ended.recv_timeout(Duration::from_secs(5)) {
            Ok(Ended::Closed(why)) => assert!(why.starts_with("the connection broke"), "{why}"),
            other => panic!("the relay should end on the dropped connection: {other:?}"),
        }
    }

    #[test]
    fn a_refusal_over_tls_without_a_length_ends_where_the_connection_drops() {
        // No Content-Length: the body is what comes until the connection
        // ends, here without a TLS close_notify.
        let base = tls_server(|mut stream| {
            let mut request = Vec::new();
            let mut b = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut b).unwrap_or(0) == 1 {
                request.push(b[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 409 Conflict\r\nContent-Type: application/problem+json\r\n\r\n",
            );
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(100));
            let _ = stream.write_all(br#"{"status":"Failed"}"#);
            let _ = stream.flush();
            drop(stream);
        });
        let (tx, refused) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let _ = tx.send(
                open(
                    &base,
                    "tok",
                    ID,
                    HANDSHAKE_TIMEOUT,
                    Some(test_tls()),
                    &direct(),
                )
                .err(),
            );
        });
        let err = refused
            .recv_timeout(Duration::from_secs(10))
            .expect("the refusal was never read to its end");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            err,
            Some(format!(
                "remote session {ID} is not running (Failed): there is nothing to attach to"
            ))
        );
    }

    #[test]
    fn a_handshake_that_is_never_answered_times_out() {
        // The server takes the upgrade request and says nothing.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b);
            std::thread::sleep(Duration::from_secs(5));
        });
        let err = match open(
            &base,
            "tok",
            ID,
            Duration::from_millis(300),
            None,
            &direct(),
        ) {
            Err(e) => e,
            Ok(_) => panic!("the upgrade was never answered"),
        };
        assert!(
            err.starts_with(&format!(
                "the Orchestrator at {base} did not open the terminal within"
            )),
            "{err}"
        );
    }

    /// An HTTP proxy for one connection: it connects what `CONNECT` names to
    /// `target`, whatever the name, or answers `refusal`. Its address, and
    /// the request it got.
    fn proxy(target: Option<String>, refusal: &'static str) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (tx, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let (mut head, mut b) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") && client.read(&mut b).unwrap_or(0) == 1 {
                head.push(b[0]);
            }
            tx.send(String::from_utf8(head).unwrap()).unwrap();
            let Some(target) = target else {
                let _ = client.write_all(refusal.as_bytes());
                return;
            };
            let mut server = TcpStream::connect(target).unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .unwrap();
            let (mut from, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
            let _ = std::io::copy(&mut server, &mut client);
            let _ = client.shutdown(std::net::Shutdown::Write);
        });
        (address, asked)
    }

    fn through(base: &str, proxies: &Matcher) -> Result<Connection, String> {
        let timeout = Duration::from_secs(10);
        open(base, "tok", ID, timeout, Some(test_tls()), proxies)
    }

    #[test]
    fn the_relay_goes_through_the_proxy_set_for_the_orchestrator() {
        // A name only the proxy can resolve.
        let rig = rig(|mut ws| {
            let _ = ws.read();
            ws.send(Message::Binary(b"through".to_vec().into()))
                .unwrap();
            finish(&mut ws);
            vec![]
        });
        let target = rig.base.strip_prefix("http://").unwrap().to_owned();
        let (address, asked) = proxy(Some(target), "");
        let proxies = Matcher::builder()
            .http(format!("http://dev:s3cret@{address}"))
            .build();
        let connection = through("http://orch.invalid", &proxies).unwrap();
        let sink = Sink::default();
        let (_keys, input) = keys();
        relay(connection, input, &mut sink.clone(), &mut || None);
        assert_eq!(*sink.0.lock().unwrap(), b"through");
        let asked = asked.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            asked,
            "CONNECT orch.invalid:80 HTTP/1.1\r\nHost: orch.invalid:80\r\n\
             Proxy-Authorization: Basic ZGV2OnMzY3JldA==\r\n\r\n"
        );
    }

    #[test]
    fn over_tls_the_proxy_sees_neither_the_token_nor_the_session() {
        let base = tls_server(|mut stream| {
            let mut b = [0u8; 4096];
            let _ = stream.read(&mut b);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
        });
        let target = base.strip_prefix("https://").unwrap().to_owned();
        let (address, asked) = proxy(Some(target.clone()), "");
        let proxies = Matcher::builder().https(address).build();
        let err = through(&base, &proxies).err().unwrap();
        assert!(err.contains("has no remote session"), "{err}");
        assert_eq!(
            asked.recv_timeout(Duration::from_secs(10)).unwrap(),
            format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n")
        );
    }

    #[test]
    fn an_address_in_no_proxy_is_connected_to_directly() {
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        let proxies = Matcher::builder()
            .all("http://127.0.0.1:1")
            .no("127.0.0.1")
            .build();
        assert!(through(&rig.base, &proxies).is_ok());
    }

    #[test]
    fn a_proxy_that_cannot_be_used_is_named_without_its_login() {
        let (address, _asked) = proxy(
            None,
            "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
        );
        for (proxy, says) in [
            (format!("http://dev:s3cret@{address}"), "it answered 407"),
            ("http://dev:s3cret@127.0.0.1:1".into(), "127.0.0.1:1"),
            ("socks5://dev:s3cret@127.0.0.1:1".into(), "NO_PROXY"),
            ("https://dev:s3cret@127.0.0.1:1".into(), "NO_PROXY"),
        ] {
            let proxies = Matcher::builder().all(proxy.clone()).build();
            let err = through("https://orch.invalid", &proxies).err().unwrap();
            assert!(
                err.starts_with("cannot reach the Orchestrator at https://orch.invalid")
                    && err.contains("proxy")
                    && err.contains(says),
                "{proxy}: {err}"
            );
            assert!(!err.contains("s3cret"), "{err}");
        }
    }

    #[test]
    fn a_stream_of_empty_frames_does_not_hold_up_the_detach_key() {
        let rig = rig(|mut ws| {
            let frames = [0x82, 0x00].repeat(32 * 1024);
            while ws.get_mut().write_all(&frames).is_ok() {}
            vec![]
        });
        let (keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        std::thread::sleep(Duration::from_millis(300));
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(CLOSE_TIMEOUT + Duration::from_secs(3)),
            Ok(Ended::Detached)
        );
        rig.server.join().unwrap();
    }

    /// `open` over TLS with a `timeout` of 1 s, on another thread: its
    /// error, and how long it took. It must not take much over the 1 s.
    fn opened_within_a_second(base: String) -> (String, Duration) {
        let (tx, done) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let opened = open(
                &base,
                "tok",
                ID,
                Duration::from_secs(1),
                Some(test_tls()),
                &direct(),
            );
            let _ = tx.send(opened.err());
        });
        let err = done
            .recv_timeout(Duration::from_secs(2))
            .expect("the deadline was not kept")
            .expect("the terminal should not open");
        (err, started.elapsed())
    }

    #[test]
    fn a_tls_handshake_that_drips_in_times_out_by_the_deadline() {
        // The server's first record promises 16 KiB and sends it a byte
        // every 20 ms: each read gets something long before its timeout.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("https://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut hello = [0u8; 4096];
            let _ = s.read(&mut hello);
            let _ = s.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]);
            for _ in 0..16 * 1024 {
                if s.write_all(&[0]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (err, took) = opened_within_a_second(base.clone());
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(
            err,
            format!("the Orchestrator at {base} did not open the terminal within 1 s")
        );
    }

    #[test]
    fn a_refusals_body_that_drips_in_over_tls_is_not_waited_for_long() {
        // The body comes in one TLS record, a byte of it every 20 ms: the
        // record would take some 20 s.
        let base = tls_server(|mut stream| {
            let mut request = Vec::new();
            let mut b = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut b).unwrap_or(0) == 1 {
                request.push(b[0]);
            }
            let _ = stream.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 1000\r\n\r\n");
            let _ = stream.flush();
            stream.conn.writer().write_all(&[b' '; 1000]).unwrap();
            let mut record = Vec::new();
            while stream.conn.wants_write() {
                stream.conn.write_tls(&mut record).unwrap();
            }
            for byte in record {
                if stream.sock.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (err, took) = opened_within_a_second(base);
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(
            err,
            format!("remote session {ID} is not running: there is nothing to attach to")
        );
    }

    /// Feeds `chunks` to a scanner: what it sent, all told, and whether it
    /// detached.
    fn scanned(chunks: &[&[u8]]) -> (Vec<u8>, bool) {
        let mut scanner = DetachScanner::default();
        let mut sent = Vec::new();
        for chunk in chunks {
            let (keys, detached) = scanner.feed(chunk);
            sent.extend_from_slice(&keys);
            if detached {
                return (sent, true);
            }
        }
        // Nothing follows: what was held back is sent as it is.
        sent.extend(scanner.take_held());
        (sent, false)
    }

    #[test]
    fn a_detach_sequence_split_between_reads_still_detaches() {
        for seq in [
            &b"\x1b[92;5u"[..],
            b"\x1b[27;5;92~",
            b"\x1b[92;5;28u",
            b"\x1b[92;5:1;28u",
        ] {
            for at in 1..seq.len() {
                let mut first = b"ab".to_vec();
                first.extend_from_slice(&seq[..at]);
                let mut second = seq[at..].to_vec();
                second.extend_from_slice(b"cd");
                assert_eq!(
                    scanned(&[&first, &second]),
                    (b"ab".to_vec(), true),
                    "{:?} split at {at}",
                    String::from_utf8_lossy(seq)
                );
            }
        }
    }

    #[test]
    fn the_kitty_form_with_text_and_only_lock_modifiers_ignored() {
        for seq in [
            &b"\x1b[92;5;28u"[..], // with the key's text
            b"\x1b[92;5:2;28u",    // a repeat, with its text
            b"\x1b[92;197u",       // ctrl with caps lock and num lock
        ] {
            assert_eq!(
                scanned(&[seq]),
                (vec![], true),
                "{:?}",
                String::from_utf8_lossy(seq)
            );
        }
        for seq in [
            &b"\x1b[92;21u"[..], // ctrl-hyper-backslash
            b"\x1b[92;37u",      // ctrl-meta-backslash
            b"\x1b[92;13u",      // ctrl-super-backslash
            b"\x1b[92;5:3;28u",  // a release, with its text
            b"\x1b[92;5;28;1u",  // a field too many
        ] {
            assert_eq!(
                scanned(&[seq]),
                (seq.to_vec(), false),
                "{:?}",
                String::from_utf8_lossy(seq)
            );
        }
    }

    #[test]
    fn an_escape_that_is_not_the_detach_key_is_sent_whole() {
        // The start of an escape waits for the next read ...
        let mut scanner = DetachScanner::default();
        assert_eq!(scanner.feed(b"a\x1b"), (b"a".to_vec(), false));
        assert_eq!(scanner.feed(b"x"), (b"\x1bx".to_vec(), false));
        assert_eq!(scanned(&[b"\x1b[", b"A"]), (b"\x1b[A".to_vec(), false));
        assert_eq!(
            scanned(&[b"\x1b[1;5", b"C"]),
            (b"\x1b[1;5C".to_vec(), false)
        );
        // ... or is let go of: a lone Escape key is not held for good.
        let mut scanner = DetachScanner::default();
        assert_eq!(scanner.feed(b"\x1b"), (vec![], false));
        assert_eq!(scanner.take_held(), b"\x1b".to_vec());
        assert_eq!(scanner.take_held(), Vec::<u8>::new());
        // What does not start a detach sequence is never held.
        let mut scanner = DetachScanner::default();
        assert_eq!(scanner.feed(b"\x1bOA"), (b"\x1bOA".to_vec(), false));
        assert_eq!(scanner.take_held(), Vec::<u8>::new());
    }

    #[test]
    fn the_relay_detaches_on_a_sequence_split_between_reads() {
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Close(_) => break,
                    Message::Binary(_) => seen.push(m),
                    _ => {}
                }
            }
            seen
        });
        let (keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        keys.send(b"x\x1b[92".to_vec()).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        keys.send(b";5u".to_vec()).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        let seen = rig.server.join().unwrap();
        assert_eq!(seen.concat_bytes(), b"x".to_vec(), "{seen:?}");
    }

    /// A listener with a small window, so that a paste of [`PASTED`] is
    /// more than the connection holds (the client's send buffer is at most
    /// 4 MiB on macOS and Linux); its address.
    fn small_window() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let window: libc::c_int = 16 * 1024;
        // SAFETY: sets an option of a socket we own from a value we own.
        let set = unsafe {
            libc::setsockopt(
                listener.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&window as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(set, 0, "SO_RCVBUF");
        let base = format!("http://{}", listener.local_addr().unwrap());
        (listener, base)
    }

    /// A paste the connection cannot take at once.
    const PASTED: usize = 8 << 20;

    /// A paste ending in `tail` backs up against a server that never reads;
    /// then `then` types (or ends standard input). The relay detaches
    /// within the close's 2 s and a moment, far short of SEND_TIMEOUT.
    fn detaches_while_backed_up(tail: &[u8], then: impl FnOnce(KeySender)) {
        let (listener, base) = small_window();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let ws = tungstenite::accept(stream).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(60));
            drop(ws);
        });
        let (keys, input) = keys();
        let ended = client(&base, input, Sink::default());
        let mut paste = vec![b'a'; PASTED];
        paste.extend_from_slice(tail);
        keys.send(paste).unwrap();
        // Long enough for the paste to back up, and for a held prefix to
        // outlast ESCAPE_WAIT many times over.
        std::thread::sleep(ESCAPE_WAIT * 20);
        let start = Instant::now();
        then(keys);
        let got = ended.recv_timeout(Duration::from_secs(3));
        let took = start.elapsed();
        let _ = release.send(());
        server.join().unwrap();
        assert_eq!(got, Ok(Ended::Detached), "after {took:?}");
        assert!(took < CLOSE_TIMEOUT + Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn the_detach_key_detaches_while_a_send_is_backed_up() {
        detaches_while_backed_up(b"", |keys| keys.send(vec![DETACH_KEY]).unwrap());
    }

    #[test]
    fn the_detach_key_behind_a_paste_detaches_while_a_send_is_backed_up() {
        // As the keyboard is read: 4 KiB at a time, with the key right after
        // the paste. Sent from here: a queue that stays full would hold it.
        detaches_while_backed_up(b"", |keys| {
            for _ in 0..(1 << 20) / 4096 {
                keys.send(vec![b'a'; 4096]).unwrap();
            }
            keys.send(vec![DETACH_KEY]).unwrap();
        });
    }

    #[test]
    fn a_split_detach_sequence_detaches_while_a_send_is_backed_up() {
        detaches_while_backed_up(b"\x1b[92", |keys| keys.send(b";5u".to_vec()).unwrap());
    }

    #[test]
    fn the_end_of_standard_input_detaches_while_a_send_is_backed_up() {
        detaches_while_backed_up(b"", drop);
    }

    #[test]
    fn keys_typed_while_a_send_is_backed_up_follow_it_in_order() {
        let (listener, base) = small_window();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let config = tungstenite::protocol::WebSocketConfig::default()
                .max_frame_size(None)
                .max_message_size(None);
            let mut ws = tungstenite::accept_with_config(stream, Some(config)).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(20));
            ws.get_mut()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut typed = Vec::new();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Binary(b) => typed.extend_from_slice(&b),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            typed
        });
        let (keys, input) = keys();
        let ended = client(&base, input, Sink::default());
        keys.send(vec![b'a'; PASTED]).unwrap();
        std::thread::sleep(ESCAPE_WAIT * 20);
        for chunk in [&b"b"[..], b"cd", b"e"] {
            keys.send(chunk.to_vec()).unwrap();
        }
        std::thread::sleep(ESCAPE_WAIT * 4);
        release.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(20)),
            Ok(Ended::Detached)
        );
        let typed = server.join().unwrap();
        assert_eq!(typed.len(), PASTED + 4);
        assert_eq!(&typed[PASTED - 1..], b"abcde");
    }

    #[test]
    fn a_detach_sequence_held_through_slow_passes_still_detaches() {
        // A terminal so slow that each pass that shows something outlasts
        // ESCAPE_WAIT, while the connection takes what is sent at once.
        struct Slow(Sink);
        impl Write for Slow {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(ESCAPE_WAIT * 2);
                self.0.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        const PASSES: usize = 40;
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Close(_) => break,
                    Message::Binary(_) => {
                        seen.push(m);
                        let _ = ws.send(Message::Binary(b"x".to_vec().into()));
                    }
                    _ => {}
                }
            }
            seen
        });
        let (keys, input) = keys();
        let sink = Sink::default();
        let mut slow = Slow(sink.clone());
        let (tx, ended) = std::sync::mpsc::channel();
        let connection = connect(&rig.base, "tok", ID).unwrap();
        std::thread::spawn(move || {
            let _ = tx.send(relay(connection, input, &mut slow, &mut || Some((40, 120))));
        });
        let mut paste = vec![b'a'; KEY_BUDGET * PASSES];
        paste.extend_from_slice(b"\x1b[92");
        keys.send(paste).unwrap();
        // Some of the paste has gone, most of it waits for later passes.
        wait_for("a few passes", || sink.text().len() >= 3);
        keys.send(b";5u".to_vec()).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(20)),
            Ok(Ended::Detached)
        );
        let typed = rig.server.join().unwrap().concat_bytes();
        assert!(
            !typed.contains(&0x1b),
            "the held start of the sequence was sent"
        );
    }

    #[test]
    fn a_detach_sequence_held_through_backpressure_still_detaches() {
        // The start of a detach sequence ends a paste the connection cannot
        // take at once; its rest comes long after ESCAPE_WAIT, while the
        // paste still waits to be sent.
        let (listener, base) = small_window();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let config = tungstenite::protocol::WebSocketConfig::default()
                .max_frame_size(None)
                .max_message_size(None);
            let mut ws = tungstenite::accept_with_config(stream, Some(config)).unwrap();
            // Takes nothing until told.
            let _ = held.recv_timeout(Duration::from_secs(20));
            ws.get_mut()
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut typed = Vec::new();
            while let Ok(m) = ws.read() {
                match m {
                    Message::Binary(b) => typed.extend_from_slice(&b),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            typed
        });
        let (keys, input) = keys();
        let ended = client(&base, input, Sink::default());
        let mut paste = vec![b'a'; PASTED];
        paste.extend_from_slice(b"\x1b[92");
        keys.send(paste).unwrap();
        std::thread::sleep(ESCAPE_WAIT * 40);
        keys.send(b";5u".to_vec()).unwrap();
        std::thread::sleep(ESCAPE_WAIT * 4);
        release.send(()).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(20)),
            Ok(Ended::Detached)
        );
        let typed = server.join().unwrap();
        assert_eq!(typed.len(), PASTED);
        assert!(
            !typed.contains(&0x1b),
            "the held start of the sequence was sent"
        );
    }

    #[test]
    fn a_lone_escape_reaches_the_session() {
        let rig = rig(|mut ws| {
            let mut seen = Vec::new();
            while let Ok(m) = ws.read() {
                if let Message::Binary(_) = m {
                    seen.push(m);
                    break;
                }
            }
            finish(&mut ws);
            seen
        });
        let (keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        keys.send(b"\x1b".to_vec()).unwrap();
        let seen = rig.server.join().unwrap();
        assert_eq!(seen, vec![Message::Binary(b"\x1b".to_vec().into())]);
        drop(keys);
        let _ = ended.recv_timeout(Duration::from_secs(10));
    }

    trait ConcatBytes {
        fn concat_bytes(&self) -> Vec<u8>;
    }
    impl ConcatBytes for Vec<Message> {
        fn concat_bytes(&self) -> Vec<u8> {
            self.iter()
                .flat_map(|m| match m {
                    Message::Binary(b) => b.to_vec(),
                    _ => vec![],
                })
                .collect()
        }
    }

    #[test]
    fn a_connection_that_stops_accepting_input_ends_the_relay() {
        // The server takes the connection and never reads from it again.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let rig = rig(move |ws| {
            let _ = held.recv_timeout(Duration::from_secs(60));
            drop(ws);
            vec![]
        });
        let (keys, input) = keys();
        std::thread::spawn(move || {
            let chunk = vec![b'a'; 64 * 1024];
            while keys.send(chunk.clone()).is_ok() {}
        });
        let (tx, ended) = std::sync::mpsc::channel();
        let base = rig.base.clone();
        std::thread::spawn(move || {
            let mut connection = connect(&base, "tok", ID).unwrap();
            connection.send_timeout = Duration::from_millis(300);
            let _ = tx.send(relay(connection, input, &mut Sink::default(), &mut || {
                Some((40, 120))
            }));
        });
        let got = ended.recv_timeout(Duration::from_secs(15));
        let _ = release.send(());
        match got {
            Ok(Ended::Closed(why)) => assert!(
                why.contains("the connection stopped accepting input"),
                "{why}"
            ),
            other => panic!("the relay should give up on the connection: {other:?}"),
        }
    }

    #[test]
    fn a_connection_that_falls_silent_ends_the_relay_and_pings_keep_it() {
        // Four pings, each well within the time allowed, then nothing on a
        // connection that stays open.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let rig = rig(move |mut ws| {
            for _ in 0..4 {
                std::thread::sleep(Duration::from_millis(400));
                ws.send(Message::Ping(b"hb".to_vec().into())).unwrap();
            }
            let _ = held.recv_timeout(Duration::from_secs(30));
            vec![]
        });
        let (_keys, input) = keys();
        let mut connection = connect(&rig.base, "tok", ID).unwrap();
        connection.silence_timeout = Duration::from_secs(1);
        let start = Instant::now();
        let ended = relay(connection, input, &mut Sink::default(), &mut || None);
        let took = start.elapsed();
        let _ = release.send(());
        match ended {
            Ended::Closed(why) => assert!(why.contains("the connection was lost"), "{why}"),
            other => panic!("the relay should give up on the connection: {other:?}"),
        }
        assert!(
            took >= Duration::from_millis(2500),
            "gave up after {took:?}"
        );
    }

    #[test]
    fn a_frame_that_trickles_in_does_not_hold_up_the_detach_key() {
        // The server starts a 4 KiB frame and sends it a byte every 10 ms:
        // the whole frame would take 40 s.
        let rig = rig(|mut ws| {
            let stream = ws.get_mut();
            let _ = stream.write_all(&[0x82, 126, 0x10, 0x00]);
            for _ in 0..4096 {
                if stream.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            vec![]
        });
        let (keys, input) = keys();
        let ended = client(&rig.base, input, Sink::default());
        std::thread::sleep(Duration::from_millis(300));
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(1)),
            Ok(Ended::Detached),
            "Ctrl-\\ waited for the frame"
        );
    }

    /// Types `total` bytes as fast as the keyboard queue takes them.
    fn paste(keys: KeySender, total: usize) {
        std::thread::spawn(move || {
            let chunk = vec![b'a'; 4096];
            for _ in 0..total / chunk.len() {
                if keys.send(chunk.clone()).is_err() {
                    return;
                }
            }
        });
    }

    const PASTE: usize = 32 << 20;

    #[test]
    fn a_paste_does_not_hold_up_the_answer_to_a_ping() {
        // A slow link: the server takes a frame a millisecond.
        let (tx, pong) = std::sync::mpsc::channel();
        let rig = rig(move |mut ws| {
            ws.send(Message::Ping(b"hb".to_vec().into())).unwrap();
            let pinged = Instant::now();
            let mut before = 0;
            loop {
                match ws.read() {
                    Ok(Message::Binary(b)) => {
                        before += b.len();
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(Message::Pong(_)) => break,
                    Ok(_) => {}
                    Err(_) => return vec![],
                }
            }
            let _ = tx.send((before, pinged.elapsed()));
            finish(&mut ws);
            vec![]
        });
        let (keys, input) = keys();
        paste(keys, PASTE);
        let ended = client(&rig.base, input, Sink::default());
        let (before, after) = pong
            .recv_timeout(Duration::from_secs(60))
            .expect("the pong never came");
        assert!(
            before < 4 << 20 && after < Duration::from_secs(3),
            "the pong came after {before} bytes of the paste, {after:?} after the ping"
        );
        assert!(matches!(
            ended.recv_timeout(Duration::from_secs(10)),
            Ok(Ended::Closed(_))
        ));
    }

    #[test]
    fn a_takeover_or_close_during_a_paste_is_noticed() {
        for takeover in [true, false] {
            let (tx, told) = std::sync::mpsc::channel();
            let rig = rig(move |mut ws| {
                let mut seen = 0;
                while seen < 256 << 10 {
                    match ws.read() {
                        Ok(Message::Binary(b)) => {
                            seen += b.len();
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Ok(_) => {}
                        Err(_) => return vec![],
                    }
                }
                if takeover {
                    ws.send(Message::Text(TAKEOVER_MESSAGE.into())).unwrap();
                } else {
                    ws.close(None).unwrap();
                    let _ = ws.flush();
                }
                let _ = tx.send(Instant::now());
                // Still a slow link.
                while ws.read().is_ok() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                vec![]
            });
            let (keys, input) = keys();
            paste(keys, PASTE);
            let ended = client(&rig.base, input, Sink::default());
            let sent = told.recv_timeout(Duration::from_secs(30)).unwrap();
            let how = ended
                .recv_timeout(Duration::from_secs(60))
                .expect("the relay never ended");
            let late = sent.elapsed();
            if takeover {
                assert_eq!(how, Ended::TakenOver);
            } else {
                assert_eq!(
                    how,
                    Ended::Closed("the Orchestrator closed the connection".into())
                );
            }
            assert!(
                late < Duration::from_secs(2),
                "noticed {late:?} after it was sent (takeover: {takeover})"
            );
        }
    }

    #[test]
    fn the_keyboard_queue_is_bounded_and_its_reader_still_stops() {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::AtomicUsize;
        let (read, mut write) = std::io::pipe().unwrap();
        let (reader, input) = KeyReader::start(read.as_raw_fd()).unwrap();
        let written = Arc::new(AtomicUsize::new(0));
        let count = written.clone();
        std::thread::spawn(move || {
            let chunk = [b'a'; 4096];
            for _ in 0..2048 {
                if write.write_all(&chunk).is_err() {
                    return;
                }
                count.fetch_add(chunk.len(), Ordering::SeqCst);
            }
        });
        // Nobody takes from the queue.
        std::thread::sleep(Duration::from_millis(500));
        let taken = written.load(Ordering::SeqCst);
        assert!(taken < 1 << 20, "the keyboard took {taken} bytes");
        let stopping = Instant::now();
        reader.stop();
        assert!(
            stopping.elapsed() < Duration::from_millis(500),
            "stopping took {:?}",
            stopping.elapsed()
        );
        drop(input);
        drop(read);
    }

    /// Standard output that cannot be written to.
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn output_that_cannot_be_written_here_ends_the_relay() {
        let rig = rig(|mut ws| {
            ws.send(Message::Binary(b"out".to_vec().into())).unwrap();
            while let Ok(m) = ws.read() {
                if let Message::Close(_) = m {
                    break;
                }
            }
            vec![]
        });
        let (_keys, input) = keys();
        let (tx, ended) = std::sync::mpsc::channel();
        let base = rig.base.clone();
        std::thread::spawn(move || {
            let connection = connect(&base, "tok", ID).unwrap();
            let _ = tx.send(relay(connection, input, &mut Broken, &mut || None));
        });
        match ended.recv_timeout(Duration::from_secs(20)).unwrap() {
            Ended::LocalOutput(why) => assert!(why.contains("broken pipe"), "{why}"),
            other => panic!("the relay should end on its output: {other:?}"),
        }
        rig.server.join().unwrap();
    }

    #[test]
    fn the_detach_key_detaches_while_the_terminal_takes_no_output() {
        use std::os::fd::AsRawFd;
        // Nobody reads the emulator's side of the pseudo-terminal, and the
        // server sends more than it and the connection hold.
        let (_master, slave) = pty();
        let mut out = unblocking_terminal(slave.as_raw_fd()).unwrap();
        let raw_out = out.try_clone().unwrap();
        let _raw = RawMode::enter(slave.as_raw_fd(), &raw_out).unwrap();
        let rig = rig(|mut ws| {
            ws.get_mut()
                .set_write_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            for _ in 0..1024 {
                let some = Message::Binary(vec![b'x'; 16 * 1024].into());
                if ws.send(some).is_err() {
                    break;
                }
            }
            vec![]
        });
        let (keys, input) = keys();
        let (tx, ended) = std::sync::mpsc::channel();
        let base = rig.base.clone();
        std::thread::spawn(move || {
            let connection = connect(&base, "tok", ID).unwrap();
            let _ = tx.send(relay(connection, input, &mut out, &mut || None));
        });
        std::thread::sleep(Duration::from_millis(300));
        keys.send(vec![DETACH_KEY]).unwrap();
        assert_eq!(
            ended.recv_timeout(CLOSE_TIMEOUT + Duration::from_secs(2)),
            Ok(Ended::Detached),
            "Ctrl-\\ waited for the terminal"
        );
        rig.server.join().unwrap();
    }

    #[test]
    fn output_a_terminal_takes_slowly_is_shown_whole_and_in_order() {
        /// Takes a little, then nothing, in turn.
        struct Slow(Sink, bool);
        impl Write for Slow {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.1 = !self.1;
                if self.1 {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                self.0.write(&b[..b.len().min(8 * 1024)])
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sent: Vec<u8> = (0..400 * 1024u32).map(|i| (i % 251) as u8).collect();
        let frames = sent.clone();
        let rig = rig(move |mut ws| {
            for frame in frames.chunks(50_000) {
                ws.send(Message::Binary(frame.to_vec().into())).unwrap();
            }
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = keys();
        let sink = Sink::default();
        let connection = connect(&rig.base, "tok", ID).unwrap();
        let mut out = Slow(sink.clone(), false);
        let ended = relay(connection, input, &mut out, &mut || None);
        assert!(matches!(ended, Ended::Closed(_)), "{ended:?}");
        assert!(*sink.0.lock().unwrap() == sent, "output lost or reordered");
    }

    #[test]
    fn attach_returns_with_its_keyboard_reader_stopped() {
        use std::os::fd::AsRawFd;
        let rig = rig(|mut ws| {
            finish(&mut ws);
            vec![]
        });
        let (read, mut write) = std::io::pipe().unwrap();
        let connection = connect(&rig.base, "tok", ID).unwrap();
        let ended = run_attached(
            connection,
            read.as_raw_fd(),
            &mut Sink::default(),
            &mut || None,
        )
        .unwrap();
        assert!(matches!(ended, Ended::Closed(_)), "{ended:?}");
        // What is typed after the attach is no longer read by it.
        write.write_all(b"x").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut ready = libc::pollfd {
            fd: read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: polls one descriptor we own, without waiting.
        assert_eq!(
            unsafe { libc::poll(&mut ready, 1, 0) },
            1,
            "the x was taken"
        );
        let mut b = [0u8; 1];
        assert_eq!((&read).read(&mut b).unwrap(), 1);
        assert_eq!(&b, b"x");
    }

    /// A pseudo-terminal: (the side a terminal emulator holds, the side a
    /// program reads as its terminal).
    fn pty() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty fills the two descriptors; no name, default settings.
        let ok = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(ok, 0, "openpty");
        // SAFETY: both were just opened and are owned by nobody else.
        unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(master),
                std::os::fd::OwnedFd::from_raw_fd(slave),
            )
        }
    }

    fn settings(fd: RawFd) -> libc::termios {
        // SAFETY: tcgetattr fills the struct we pass.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd, &mut t), 0);
            t
        }
    }

    #[test]
    fn raw_mode_is_undone_when_dropped() {
        use std::os::fd::AsRawFd;
        let (_master, slave) = pty();
        let fd = slave.as_raw_fd();
        let before = settings(fd);
        assert_ne!(before.c_lflag & libc::ICANON, 0);
        {
            let out = unblocking_terminal(fd).unwrap();
            let _raw = RawMode::enter(fd, &out).unwrap();
            let raw = settings(fd);
            assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
        }
        let after = settings(fd);
        // PENDIN is the kernel's own note that input is to be retyped.
        let pendin = libc::PENDIN;
        assert_eq!(after.c_lflag & !pendin, before.c_lflag & !pendin);
        assert_eq!(after.c_iflag, before.c_iflag);
        assert_eq!(after.c_oflag, before.c_oflag);
    }

    #[test]
    fn raw_mode_that_cannot_be_had_is_an_error() {
        let (read, _write) = std::io::pipe().unwrap();
        use std::os::fd::AsRawFd;
        let out = tempfile::tempfile().unwrap();
        assert!(RawMode::enter(read.as_raw_fd(), &out).is_err());
        assert!(!say(read.as_raw_fd(), "x"));
    }

    #[test]
    fn the_size_is_read_from_the_terminal() {
        use std::os::fd::AsRawFd;
        let (_master, slave) = pty();
        let ws = libc::winsize {
            ws_row: 33,
            ws_col: 111,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads the struct we pass.
        assert_eq!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &ws) },
            0
        );
        assert_eq!(terminal_size(slave.as_raw_fd()), Some((33, 111)));
        let (read, _write) = std::io::pipe().unwrap();
        assert_eq!(terminal_size(read.as_raw_fd()), None);
    }
}
