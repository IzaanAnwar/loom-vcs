//! A git host on 127.0.0.1 that speaks git's smart HTTP protocol through `git http-backend`, the way any self-hosted
//! server does, and asks for a login with HTTP Basic authentication when told to.
//!
//! It records what it was asked and which logins it took or refused, never the passwords themselves.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    password: Option<String>,
    redirect: Option<String>,
    requests: usize,
    accepted: Vec<String>,
    refused: usize,
}

/// A loopback listener that hands each connection to its own thread, and stops accepting when dropped.
struct Listener {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Listener {
    fn start(handle: impl Fn(TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding a loopback server");
        let addr = listener.local_addr().expect("local address");
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, handle) = (stop.clone(), Arc::new(handle));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let handle = handle.clone();
                std::thread::spawn(move || handle(stream));
            }
        });
        Self { addr, stop }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accepting thread so it sees the flag.
        let _ = TcpStream::connect(self.addr);
    }
}

pub struct GitHttpServer {
    listener: Listener,
    root: PathBuf,
    state: Arc<Mutex<State>>,
}

impl GitHttpServer {
    /// Serves the bare repositories under `root` on a free loopback port until dropped.
    pub fn start(root: &Path) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (shared, root_dir) = (state.clone(), root.to_path_buf());
        let listener = Listener::start(move |stream| {
            let _ignored = serve(stream, &root_dir, &shared);
        });
        Self { listener, root: root.to_path_buf(), state }
    }

    /// The URL of the bare repository at `root/<rel>`.
    pub fn url(&self, rel: &str) -> String {
        format!("http://{}/{rel}", self.listener.addr)
    }

    /// The `host:port` git and credential helpers see.
    pub fn host(&self) -> String {
        self.listener.addr.to_string()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// From now on every request needs a login with this password; any user name is taken, as hosts do for tokens.
    pub fn require_password(&self, password: &str) {
        self.lock().password = Some(password.to_string());
    }

    /// From now on every request is answered with a redirect to `base` plus the same path.
    pub fn redirect_to(&self, base: &str) {
        self.lock().redirect = Some(base.to_string());
    }

    /// How many requests arrived.
    pub fn requests(&self) -> usize {
        self.lock().requests
    }

    /// The user names of the logins taken, one per request that carried one.
    pub fn accepted(&self) -> Vec<String> {
        self.lock().accepted.clone()
    }

    /// How many requests carried a login that was refused.
    pub fn refused(&self) -> usize {
        self.lock().refused
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("server state")
    }
}

/// A proxy that asks for a login (407) on every request and records the `Proxy-Authorization` headers it was sent.
pub struct RefusingProxy {
    listener: Listener,
    authorizations: Arc<Mutex<Vec<String>>>,
}

impl RefusingProxy {
    pub fn start() -> Self {
        let authorizations = Arc::new(Mutex::new(vec![]));
        let seen = authorizations.clone();
        let listener = Listener::start(move |stream| {
            let Ok(clone) = stream.try_clone() else { return };
            let Ok(request) = read_request(&mut BufReader::new(clone)) else { return };
            if let Some(value) = request.header("proxy-authorization") {
                seen.lock().expect("proxy state").push(value.to_string());
            }
            let mut stream = stream;
            let _ = write!(
                stream,
                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"proxy\"\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });
        Self { listener, authorizations }
    }

    /// The proxy's URL with a user name and no password, the form for which git asks credential helpers for one.
    pub fn url_with_user(&self, user: &str) -> String {
        format!("http://{user}@{}", self.listener.addr)
    }

    /// Every `Proxy-Authorization` header received, decoded to `user:password`.
    pub fn authorizations(&self) -> Vec<String> {
        let seen = self.authorizations.lock().expect("proxy state");
        seen.iter().map(|value| basic_login(value).map(|(u, p)| format!("{u}:{p}")).unwrap_or(value.clone())).collect()
    }
}

/// One HTTP request as a loopback server reads it.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn serve(stream: TcpStream, root: &Path, state: &Mutex<State>) -> std::io::Result<()> {
    let request = read_request(&mut BufReader::new(stream.try_clone()?))?;
    let mut stream = stream;
    let (password, redirect) = {
        let mut state = state.lock().expect("server state");
        state.requests += 1;
        (state.password.clone(), state.redirect.clone())
    };
    if let Some(base) = redirect {
        let location = format!("{base}{}?{}", request.path, request.query);
        return write!(
            stream,
            "HTTP/1.1 301 Moved\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    let login = request.header("authorization").and_then(basic_login);
    if let Some(password) = password {
        match login {
            Some((user, given)) if given == password => state.lock().expect("server state").accepted.push(user),
            other => {
                if other.is_some() {
                    state.lock().expect("server state").refused += 1;
                }
                return write!(
                    stream,
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"git\"\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                );
            }
        }
    }
    let response = http_backend(root, &request)?;
    write!(stream, "HTTP/1.1 {}\r\n", response.status)?;
    for (name, value) in response.headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    write!(stream, "Content-Length: {}\r\nConnection: close\r\n\r\n", response.body.len())?;
    stream.write_all(&response.body)
}

/// Reads one request, its body whole, whether sent with a length or in chunks.
pub fn read_request(reader: &mut BufReader<TcpStream>) -> std::io::Result<Request> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("/").to_string());
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut headers = vec![];
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let mut request = Request { method, path: path.to_string(), query: query.to_string(), headers, body: vec![] };
    if request.header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        request.body = read_chunked(reader)?;
    } else if let Some(length) = request.header("content-length").and_then(|v| v.parse().ok()) {
        request.body = vec![0; length];
        reader.read_exact(&mut request.body)?;
    }
    Ok(request)
}

fn read_chunked(reader: &mut BufReader<TcpStream>) -> std::io::Result<Vec<u8>> {
    let mut body = vec![];
    loop {
        let mut size = String::new();
        reader.read_line(&mut size)?;
        let size = usize::from_str_radix(size.trim().split(';').next().unwrap_or(""), 16)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut chunk = vec![0; size + 2];
        reader.read_exact(&mut chunk)?;
        if size == 0 {
            return Ok(body);
        }
        body.extend_from_slice(&chunk[..size]);
    }
}

/// A CGI program's answer: its status line, headers and body.
pub struct Response {
    pub status: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Runs `git http-backend` as a CGI program for one request, for the bare repositories under `root`.
pub fn http_backend(root: &Path, request: &Request) -> std::io::Result<Response> {
    let mut cmd = crate::clean_command("git");
    cmd.arg("http-backend")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", "client")
        .env("REQUEST_METHOD", &request.method)
        .env("PATH_INFO", &request.path)
        .env("QUERY_STRING", &request.query)
        .env("CONTENT_LENGTH", request.body.len().to_string());
    for (header, variable) in [
        ("content-type", "CONTENT_TYPE"),
        ("content-encoding", "HTTP_CONTENT_ENCODING"),
        ("git-protocol", "GIT_PROTOCOL"),
    ] {
        if let Some(value) = request.header(header) {
            cmd.env(variable, value);
        }
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let out = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(&request.body));
        child.wait_with_output()
    })?;
    let split = out.stdout.windows(4).position(|w| w == b"\r\n\r\n").map(|at| (at, 4));
    let split = split.or_else(|| out.stdout.windows(2).position(|w| w == b"\n\n").map(|at| (at, 2)));
    let (head, body) = match split {
        Some((at, gap)) => (String::from_utf8_lossy(&out.stdout[..at]).into_owned(), out.stdout[at + gap..].to_vec()),
        None => (String::new(), out.stdout),
    };
    let mut status = "200 OK".to_string();
    let mut headers = vec![];
    for line in head.lines() {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("status") {
                status = value.trim().to_string();
            } else {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
        }
    }
    Ok(Response { status, headers, body })
}

/// The user name and password of an `Authorization: Basic ...` header.
pub fn basic_login(header: &str) -> Option<(String, String)> {
    let encoded = header.strip_prefix("Basic ")?.trim();
    let decoded = String::from_utf8(base64_decoded(encoded)?).ok()?;
    let (user, password) = decoded.split_once(':')?;
    Some((user.to_string(), password.to_string()))
}

fn base64_decoded(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let (mut out, mut bits, mut count) = (vec![], 0u32, 0);
    for c in text.bytes().filter(|c| *c != b'=') {
        bits = (bits << 6 | u32::from(value(c)?)) & 0xffff;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_logins_are_read() {
        assert_eq!(
            basic_login("Basic eC1hY2Nlc3MtdG9rZW46U0VLUklUMTIz"),
            Some(("x-access-token".into(), "SEKRIT123".into()))
        );
        assert_eq!(basic_login("Basic dTpwOnE="), Some(("u".into(), "p:q".into())));
        assert_eq!(basic_login("Bearer x"), None);
    }
}
