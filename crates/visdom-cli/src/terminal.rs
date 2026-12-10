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
//! over, and a close without it that the relay ended on the server's side.
//! The server pings every minute and drops a client it has not heard from
//! for two, so the relay answers pings while nobody types.
//!
//! The relay is a blocking `tungstenite` socket on the calling thread; the
//! keyboard is read on a thread of its own. The terminal is in raw mode for
//! the relay and is put back however it ends: detached, an error, a panic
//! or a signal. Ctrl-\ ([`DETACH_KEY`]) detaches and leaves the session
//! running.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::error::Error as WsError;
use tungstenite::Message;

/// The key that detaches: Ctrl-\.
pub const DETACH_KEY: u8 = 0x1c;
/// The Orchestrator starts a pod that is not running and waits up to 120 s
/// for it before it upgrades, so the handshake outlasts that.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(150);
/// Reaching the Orchestrator at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one read from the socket may block, so the loop can look at the
/// keyboard, the window size and frames waiting to be sent.
const POLL: Duration = Duration::from_millis(50);
/// How often the window size is looked at.
const SIZE_POLL: Duration = Duration::from_millis(200);
/// What the Orchestrator sends a terminal before closing it, once another
/// terminal attached (its `chat_terminal::TAKEOVER_MESSAGE`).
pub const TAKEOVER_MESSAGE: &str = "detached: another terminal attached";
/// The size sent when the terminal's own cannot be read.
const DEFAULT_SIZE: (u16, u16) = (24, 80);

/// How an attached session came to an end.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// The developer pressed the detach key (or standard input ended); the
    /// session keeps running in its pod.
    Detached,
    /// Another terminal attached to the session.
    TakenOver,
    /// The Orchestrator closed the connection, or it dropped; the text says
    /// how.
    Closed(String),
}

/// The relay's address: `http` becomes `ws`, `https` becomes `wss`.
pub fn terminal_url(base: &str, id: &str) -> String {
    let base = base.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    format!("{base}/api/v1/chat_sessions/{id}/terminal")
}

/// The text frame that resizes the pod's terminal.
pub fn resize_frame(rows: u16, cols: u16) -> String {
    format!(r#"{{"resize":{{"rows":{rows},"cols":{cols}}}}}"#)
}

/// The `code` and `detail` of a refusal's body (RFC 7807), when it has them.
fn problem(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None);
    };
    let field = |k: &str| {
        v.get(k)
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    (field("code"), field("detail"))
}

/// The session status a 409 names. The Orchestrator answers
/// `application/problem+json` whose `detail` is `status=<Status>` (`status`
/// there is the HTTP code, a number); other shapes are read as well as they
/// can be. `None` when the body names nothing.
fn status_in(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
        let field = |k: &str| {
            v.get(k)
                .and_then(|s| s.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(d) = field("detail") {
            return Some(d.strip_prefix("status=").unwrap_or(d).to_owned());
        }
        return field("status")
            .or_else(|| field("message"))
            .or_else(|| field("error"))
            .map(str::to_owned);
    }
    Some(text.chars().take(120).collect())
}

/// What a refused handshake means, in the developer's words.
pub fn refusal(id: &str, status: u16, body: &[u8]) -> String {
    let (code, detail) = problem(body);
    match status {
        401 => "the Orchestrator did not accept your Visdom login (401): log in again with \
                `visdom login`"
            .to_string(),
        403 if code.as_deref() == Some("rbac.permission_denied") => format!(
            "your role in the project of remote session {id} does not allow posting to its \
             chat, which attaching needs"
        ),
        403 => format!(
            "remote session {id} is not yours: only the developer who started it can attach"
        ),
        404 => format!("the Orchestrator has no remote session {id} of yours"),
        409 => match status_in(body) {
            Some(s) => {
                format!("remote session {id} is not running ({s}): there is nothing to attach to")
            }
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
        other => {
            let mut message = format!(
                "the Orchestrator refused to attach to remote session {id}: it answered {other}"
            );
            if let Some(code) = code {
                message.push_str(&format!(" ({code})"));
            }
            if let Some(detail) = detail {
                message.push_str(&format!(": {detail}"));
            }
            message
        }
    }
}

type Socket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

/// An open relay: the WebSocket, and its TCP stream once more to change its
/// timeouts after the handshake.
pub struct Connection {
    socket: Socket,
    control: TcpStream,
}

/// Opens the relay to session `id` of the Orchestrator at `base`. A refusal
/// before the upgrade is an error in the developer's words ([`refusal`]).
pub fn connect(base: &str, token: &str, id: &str) -> Result<Connection, String> {
    let url = terminal_url(base, id);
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
    let host = uri
        .host()
        .ok_or_else(|| format!("the Orchestrator's address {base} names no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let unreachable = |e: std::io::Error| format!("cannot reach the Orchestrator at {base} ({e})");
    // Each address in turn, as long as none answers.
    let mut tcp = None;
    let mut last = None;
    for address in (host.as_str(), port)
        .to_socket_addrs()
        .map_err(unreachable)?
    {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        unreachable(last.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{host} has no address"),
            )
        }))
    })?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .and_then(|()| tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT)))
        .map_err(unreachable)?;
    let control = tcp.try_clone().map_err(unreachable)?;
    match tungstenite::client_tls_with_config(request, tcp, None, None) {
        Ok((socket, _)) => Ok(Connection { socket, control }),
        Err(tungstenite::HandshakeError::Failure(WsError::Http(response))) => {
            let body = response.body().clone().unwrap_or_default();
            Err(refusal(id, response.status().as_u16(), &body))
        }
        Err(tungstenite::HandshakeError::Failure(WsError::Io(e))) if is_timeout(&e) => {
            Err(format!(
                "the Orchestrator at {base} did not open the terminal within {} s",
                HANDSHAKE_TIMEOUT.as_secs()
            ))
        }
        Err(e) => Err(format!(
            "could not open the terminal of remote session {id} at {base}: {e}"
        )),
    }
}

/// The relay, until it ends. Every pass sends what was typed, notices a new
/// window size, flushes (which also sends the Pong that answers the
/// server's Ping, so an idle terminal is not dropped) and reads from the
/// socket for at most [`POLL`]. `size` is the terminal's (rows, columns).
pub fn relay(
    connection: Connection,
    input: Receiver<Vec<u8>>,
    out: &mut dyn Write,
    size: &mut dyn FnMut() -> Option<(u16, u16)>,
) -> Ended {
    let Connection {
        mut socket,
        control,
    } = connection;
    let _ = control.set_write_timeout(None);
    let _ = control.set_read_timeout(Some(POLL));
    let closed = |e: WsError| {
        Ended::Closed(match e {
            WsError::ConnectionClosed | WsError::AlreadyClosed => "the connection closed".into(),
            other => format!("the connection broke: {other}"),
        })
    };
    let detach = |socket: &mut Socket| {
        let _ = socket.close(None);
        let _ = socket.flush();
        Ended::Detached
    };
    // The first thing the pod's terminal hears: its size.
    let mut last_size = size();
    let (rows, cols) = last_size.unwrap_or(DEFAULT_SIZE);
    if let Err(e) = socket.send(Message::Text(resize_frame(rows, cols).into())) {
        return closed(e);
    }
    let mut last_size_check = Instant::now();
    loop {
        loop {
            match input.try_recv() {
                Ok(chunk) => {
                    let (keys, detached) = split_at_detach(&chunk);
                    if !keys.is_empty() {
                        if let Err(e) = socket.send(Message::Binary(keys.to_vec().into())) {
                            return closed(e);
                        }
                    }
                    if detached {
                        return detach(&mut socket);
                    }
                }
                Err(TryRecvError::Empty) => break,
                // Standard input ended: nothing more can be typed, so leave
                // the session running.
                Err(TryRecvError::Disconnected) => return detach(&mut socket),
            }
        }
        if last_size_check.elapsed() >= SIZE_POLL {
            last_size_check = Instant::now();
            let now = size();
            if now != last_size {
                last_size = now;
                if let Some((rows, cols)) = now {
                    if let Err(e) = socket.send(Message::Text(resize_frame(rows, cols).into())) {
                        return closed(e);
                    }
                }
            }
        }
        match socket.flush() {
            Ok(()) => {}
            Err(WsError::Io(e)) if is_timeout(&e) => {}
            Err(e) => return closed(e),
        }
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                let _ = out.write_all(&bytes);
                let _ = out.flush();
            }
            Ok(Message::Text(text)) if text.as_str().trim() == TAKEOVER_MESSAGE => {
                let _ = socket.close(None);
                let _ = socket.flush();
                return Ended::TakenOver;
            }
            Ok(Message::Close(frame)) => {
                let _ = socket.flush();
                let why = frame
                    .map(|f| f.reason.to_string())
                    .filter(|r| !r.trim().is_empty());
                return Ended::Closed(match why {
                    Some(why) => format!("the Orchestrator closed the connection: {why}"),
                    None => "the Orchestrator closed the connection".into(),
                });
            }
            Ok(_) => {}
            Err(WsError::Io(e)) if is_timeout(&e) => {}
            Err(e) => return closed(e),
        }
    }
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
pub fn attach(base: &str, token: &str, id: &str) -> Result<Ended, String> {
    let connection = connect(base, token, id)?;
    let _raw = RawMode::enter(0);
    let (keys, input) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: reads into a buffer we own, at most its length.
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if n <= 0 || keys.send(buf[..n as usize].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut stdout = std::io::stdout();
    Ok(relay(connection, input, &mut stdout, &mut || {
        terminal_size(0)
    }))
}

/// If `input` starts with an escape sequence that encodes Ctrl-\, its
/// length.
///
/// Agents put the terminal into an extended keyboard mode, and the key then
/// arrives as `ESC [ 92 ; <mods> u` (kitty protocol; sub-fields after `:`
/// carry alternate keys and the event type) or `ESC [ 27 ; <mods> ; 92 ~`
/// (xterm modifyOtherKeys). `<mods>` is 1 plus a bit mask; ctrl is bit 4,
/// and the caps-lock and num-lock bits are ignored.
fn detach_sequence(input: &[u8]) -> Option<usize> {
    let body = input.strip_prefix(b"\x1b[")?;
    let end = body
        .iter()
        .position(|b| !(b.is_ascii_digit() || *b == b';' || *b == b':'))?;
    let terminator = body[end];
    let text = std::str::from_utf8(&body[..end]).ok()?;
    let fields: Vec<&str> = text.split(';').collect();
    let first = |field: &str| field.split(':').next().and_then(|n| n.parse::<u32>().ok());
    let ctrl_only =
        |field: &str| first(field).is_some_and(|m| m >= 1 && (m - 1) & 0b1111 == 0b0100);
    let is_detach = match (terminator, fields.as_slice()) {
        (b'u', [key, mods]) => {
            // Event type 3 is a key release; 1 (or absent) a press, 2 a repeat.
            let event = mods
                .split(':')
                .nth(1)
                .and_then(|e| e.parse::<u32>().ok())
                .unwrap_or(1);
            first(key) == Some(u32::from(b'\\')) && ctrl_only(mods) && event != 3
        }
        (b'~', [intro, mods, key]) => *intro == "27" && ctrl_only(mods) && *key == "92",
        _ => false,
    };
    is_detach.then_some(2 + end + 1)
}

/// Splits terminal input at the detach key, in any of its encodings: the
/// bytes before it, and whether it was there.
pub fn split_at_detach(input: &[u8]) -> (&[u8], bool) {
    for (i, byte) in input.iter().enumerate() {
        if *byte == DETACH_KEY || (*byte == 0x1b && detach_sequence(&input[i..]).is_some()) {
            return (&input[..i], true);
        }
    }
    (input, false)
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

/// Puts the terminal back, then lets the signal do what it would have done.
extern "C" fn restore_and_reraise(signal: libc::c_int) {
    let fd = SAVED_FD.load(Ordering::SeqCst);
    let saved = SAVED.load(Ordering::SeqCst);
    // SAFETY: write, tcsetattr, signal and raise are async-signal-safe;
    // `saved` points at settings that are never freed.
    unsafe {
        if fd >= 0 {
            libc::write(1, TERMINAL_RESET.as_ptr().cast(), TERMINAL_RESET.len());
        }
        if fd >= 0 && !saved.is_null() {
            libc::tcsetattr(fd, libc::TCSANOW, saved);
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Raw mode on a terminal. Dropping it puts the terminal back: its
/// settings, and what the remote program switched on in it. A signal that
/// ends the process while it is on puts the terminal back first.
pub struct RawMode {
    fd: RawFd,
    saved: Option<libc::termios>,
    handlers: Vec<(libc::c_int, libc::sigaction)>,
}

impl RawMode {
    /// Raw mode on `fd`; nothing changes if it is not a terminal.
    pub fn enter(fd: RawFd) -> RawMode {
        // SAFETY: tcgetattr fills the struct we pass.
        let saved = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            (libc::tcgetattr(fd, &mut t) == 0).then_some(t)
        };
        let mut handlers = Vec::new();
        if let Some(settings) = saved {
            // Never freed: a signal handler may read it at any time.
            SAVED.store(Box::into_raw(Box::new(settings)), Ordering::SeqCst);
            SAVED_FD.store(fd, Ordering::SeqCst);
            for signal in SIGNALS {
                // SAFETY: a zeroed sigaction with a handler that only calls
                // async-signal-safe functions; the old one is kept.
                unsafe {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction =
                        restore_and_reraise as extern "C" fn(libc::c_int) as usize;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(signal, &action, &mut old) == 0 {
                        handlers.push((signal, old));
                    }
                }
            }
            let mut raw = settings;
            // SAFETY: termios calls on the descriptor the settings came from.
            unsafe {
                libc::cfmakeraw(&mut raw);
                libc::tcsetattr(fd, libc::TCSANOW, &raw);
            }
        }
        RawMode {
            fd,
            saved,
            handlers,
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let Some(saved) = &self.saved else {
            return;
        };
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(TERMINAL_RESET);
        let _ = stdout.flush();
        // SAFETY: restores settings read from the same descriptor, and the
        // handlers that were there before.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, saved);
            for (signal, old) in &self.handlers {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
        }
        SAVED_FD.store(-1, Ordering::SeqCst);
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
            terminal_url("http://h:8071", "X"),
            "ws://h:8071/api/v1/chat_sessions/X/terminal"
        );
        assert_eq!(
            terminal_url("https://o.example/", "X"),
            "wss://o.example/api/v1/chat_sessions/X/terminal"
        );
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
        assert_eq!(split_at_detach(b"abc"), (&b"abc"[..], false));
        assert_eq!(split_at_detach(b"ab\x1ccd"), (&b"ab"[..], true));
        assert_eq!(split_at_detach(b"\x1c"), (&b""[..], true));
        assert_eq!(split_at_detach(b""), (&b""[..], false));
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
                split_at_detach(&input),
                (&b"ab"[..], true),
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
                split_at_detach(seq),
                (seq, false),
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

    fn client(base: &str, input: Receiver<Vec<u8>>, sink: Sink) -> Receiver<Ended> {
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
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (keys, input) = std::sync::mpsc::channel();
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
        let (keys, input) = std::sync::mpsc::channel();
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
        let (keys, input) = std::sync::mpsc::channel::<Vec<u8>>();
        drop(keys);
        let ended = client(&rig.base, input, Sink::default());
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::Detached
        );
        rig.server.join().unwrap();
    }

    #[test]
    fn the_takeover_message_ends_with_taken_over() {
        let rig = rig(|mut ws| {
            ws.send(Message::Text(TAKEOVER_MESSAGE.into())).unwrap();
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = std::sync::mpsc::channel();
        let ended = client(&rig.base, input, Sink::default());
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ended::TakenOver
        );
    }

    #[test]
    fn other_text_from_the_server_is_ignored() {
        let rig = rig(|mut ws| {
            ws.send(Message::Text("hello".into())).unwrap();
            ws.send(Message::Binary(b"out".to_vec().into())).unwrap();
            finish(&mut ws);
            vec![]
        });
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (_keys, input) = std::sync::mpsc::channel();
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
        let (_keys, input) = std::sync::mpsc::channel();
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

    /// A server that refuses the upgrade with this status line and body.
    fn refusing(status: &str, body: &'static str, split: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let status = status.to_owned();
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
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if split {
                // The headers and the body in separate segments.
                let _ = s.write_all(head.as_bytes());
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(100));
                let _ = s.write_all(body.as_bytes());
            } else {
                let _ = s.write_all(format!("{head}{body}").as_bytes());
            }
        });
        base
    }

    fn refused_with(status: &str, body: &'static str, split: bool) -> String {
        match connect(&refusing(status, body, split), "tok", ID) {
            Err(e) => e,
            Ok(_) => panic!("the handshake should fail"),
        }
    }

    fn refused(status: &str, body: &'static str) -> String {
        refused_with(status, body, false)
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
        // tungstenite keeps only the body that came with the headers.
        assert_eq!(
            refused_with("409 Conflict", problem, true),
            format!("remote session {ID} is not running: there is nothing to attach to")
        );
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
        let busy = r#"{"status":503,"code":"runs.no_capacity","detail":"no room for another pod"}"#;
        assert_eq!(
            refused("503 Service Unavailable", busy),
            format!(
                "the Orchestrator refused to attach to remote session {ID}: it answered 503 \
                 (runs.no_capacity): no room for another pod"
            )
        );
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
            let _raw = RawMode::enter(fd);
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
    fn raw_mode_on_something_that_is_not_a_terminal_does_nothing() {
        let (read, _write) = std::io::pipe().unwrap();
        use std::os::fd::AsRawFd;
        let raw = RawMode::enter(read.as_raw_fd());
        assert!(raw.saved.is_none() && raw.handlers.is_empty());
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
