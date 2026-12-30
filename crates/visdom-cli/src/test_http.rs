//! A local HTTP server for tests: canned JSON answers per `METHOD /path`, and
//! a record of what was asked.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

/// One request the server received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// `GET /api/settings` (the query string included).
    pub route: String,
    pub authorization: Option<String>,
    pub body: String,
    /// The body as sent, for one that is not text (a multipart upload).
    #[allow(dead_code)]
    pub raw_body: Vec<u8>,
    /// Every header, its name in lower case, in the order sent.
    pub headers: Vec<(String, String)>,
}

impl Recorded {
    /// The values of the header `name` (lower case). Used by the CLI tests.
    #[allow(dead_code)]
    pub fn header(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// The entries of the gzip archive in this multipart upload, with their
    /// contents.
    #[allow(dead_code)]
    pub fn uploaded(&self) -> Vec<(String, Vec<u8>)> {
        let raw = &self.raw_body;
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
}

/// An unsigned JWT whose payload is `claims`.
#[allow(dead_code)]
pub fn jwt(claims: serde_json::Value) -> String {
    use base64::Engine;
    let encode = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.sig",
        encode(br#"{"alg":"RS256"}"#),
        encode(claims.to_string().as_bytes())
    )
}

pub struct MockServer {
    pub url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl MockServer {
    /// Serve `routes` (`("GET /path", status, json body)`) until the test
    /// process ends. A route asked for more often than listed keeps giving
    /// its last answer; listing it twice gives two answers in turn. Anything
    /// else is a 404. `{URL}` in a body stands for this server's address.
    pub fn start(routes: &[(&str, u16, &str)]) -> MockServer {
        MockServer::start_with(routes, |_| {})
    }

    /// [`MockServer::start`], running `before` with each request's route
    /// before it is answered: what the test does there happens while the
    /// client waits for the answer.
    #[allow(dead_code)]
    pub fn start_with(
        routes: &[(&str, u16, &str)],
        mut before: impl FnMut(&str) + Send + 'static,
    ) -> MockServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut answers: Vec<(String, u16, String)> = routes
            .iter()
            .map(|(route, status, body)| (route.to_string(), *status, body.replace("{URL}", &url)))
            .collect();
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                before(&request.route);
                let position = answers
                    .iter()
                    .position(|(route, ..)| *route == request.route);
                let (status, body) = match position {
                    Some(i) => {
                        let later = answers[i + 1..]
                            .iter()
                            .any(|(route, ..)| *route == request.route);
                        let (_, status, body) = if later {
                            answers.remove(i)
                        } else {
                            answers[i].clone()
                        };
                        (status, body)
                    }
                    None => (404, r#"{"error":"no such route"}"#.to_string()),
                };
                seen.lock().unwrap().push(request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        MockServer { url, requests }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    /// The routes asked for, in order.
    pub fn routes(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.route).collect()
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<Recorded> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let route = format!("{} {}", parts.next()?, parts.next()?);
    let mut authorization = None;
    let mut length = 0usize;
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            match name.trim().to_ascii_lowercase().as_str() {
                "authorization" => authorization = Some(value.trim().to_string()),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    Some(Recorded {
        route,
        authorization,
        body: String::from_utf8_lossy(&body).into_owned(),
        raw_body: body,
        headers,
    })
}
