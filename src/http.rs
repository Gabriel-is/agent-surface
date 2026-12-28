//! The local API: HTTP on 127.0.0.1, for this computer only.
//!
//! - `POST /do` `{"command", "args", "dry_run", "wait_ms"}`
//! - `GET /result?ticket=&wait_ms=`
//! - `GET /events?since=&wait_ms=`
//! - `GET /manifest`
//! - `GET /hello?nonce=` (no token; see [`proof`])
//!
//! Every other request needs `Authorization: Bearer <token>`. Browsers are
//! kept out: a request with an `Origin`, or for another `Host`, is refused.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::command::Level;
use crate::surface::{Client, Surface};

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
/// A whole request has to arrive within this.
const READ_TIME: Duration = Duration::from_secs(10);

/// 32 random bytes, in hex.
pub fn new_token() -> String {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).expect("the system has no random numbers");
    hex(&b)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Shows that a server can read the running file, so it's the app and not
/// something that took over its port: SHA-256 of the secret and the nonce,
/// both 64 hex characters.
pub fn proof(secret: &str, nonce: &str) -> String {
    hex(&Sha256::digest(format!("{secret}{nonce}")))
}

pub(crate) fn is_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Takes the same time wherever the two differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// A client the user allowed, with its token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Allowed {
    #[serde(flatten)]
    pub client: Client,
    pub token: String,
}

/// The clients the user allowed, kept in `clients.json` in the app's folder.
/// Whoever can read that folder can use the tokens: keep it private to the user.
#[derive(Clone, Debug, Default)]
pub struct Clients {
    path: PathBuf,
    pub list: Vec<Allowed>,
}

impl Clients {
    /// No file means no clients. A file that can't be read is an error, not
    /// an empty list, so it's never overwritten by accident.
    pub fn load(dir: &Path) -> std::io::Result<Clients> {
        let path = dir.join("clients.json");
        let list = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Clients { path, list })
    }

    /// Allow a client (or change what it may do), with a new token.
    pub fn allow(&mut self, name: &str, level: Level) -> std::io::Result<&Allowed> {
        let name = name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("user") {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "that name is taken"));
        }
        // Nothing over the API is ever "user only".
        let client = Client { name: name.into(), level: level.min(Level::Destructive) };
        self.list.retain(|a| a.client.name != name);
        self.list.push(Allowed { client, token: new_token() });
        self.save()?;
        Ok(self.list.last().unwrap())
    }

    pub fn forget(&mut self, name: &str) -> std::io::Result<()> {
        self.list.retain(|a| a.client.name != name);
        self.save()
    }

    fn save(&self) -> std::io::Result<()> {
        write_private(&self.path, &serde_json::to_vec_pretty(&self.list)?)
    }

    fn find(&self, token: &str) -> Option<Client> {
        // Looks at all of them, whichever matches.
        self.list.iter().fold(None, |found, a| if is_key(&a.token) && same(&a.token, token) { Some(a.client.clone()) } else { found })
    }
}

/// Write a file whole or not at all, readable by the user only.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let r = o.open(&tmp).and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all())).and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Where the running app is: `running.json` in the app's folder.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Running {
    pub port: u16,
    pub pid: u32,
    /// New at every start; only used in [`proof`].
    pub secret: String,
}

pub const RUNNING: &str = "running.json";

struct Shared {
    surface: Arc<Surface>,
    clients: Mutex<Clients>,
    secret: String,
    port: u16,
    stop: AtomicBool,
    open: AtomicUsize,
}

/// The server; it stops when this is dropped.
pub struct Server {
    shared: Arc<Shared>,
    file: PathBuf,
}

impl Server {
    /// Listen on a free local port and write `running.json` into `dir`, the
    /// app's private folder.
    pub fn start(surface: Arc<Surface>, clients: Clients, dir: &Path) -> std::io::Result<Server> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let secret = new_token();
        let file = dir.join(RUNNING);
        write_private(&file, &serde_json::to_vec(&Running { port, pid: std::process::id(), secret: secret.clone() })?)?;
        let shared = Arc::new(Shared { surface, clients: Mutex::new(clients), secret, port, stop: AtomicBool::new(false), open: AtomicUsize::new(0) });
        let s = shared.clone();
        std::thread::Builder::new().name("agent-surface".into()).spawn(move || {
            for c in listener.incoming() {
                if s.stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(c) = c else {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                };
                if s.open.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                    continue; // dropped
                }
                s.open.fetch_add(1, Ordering::AcqRel);
                let held = Open(s.clone());
                let _ = std::thread::Builder::new().name("agent-surface-call".into()).spawn(move || serve(&held.0, c));
            }
        })?;
        Ok(Server { shared, file })
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// Allow, change or forget clients while running.
    pub fn clients<R>(&self, f: impl FnOnce(&mut Clients) -> R) -> R {
        f(&mut self.shared.clients.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Counts a connection for as long as it's open.
struct Open(Arc<Shared>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        // Wakes the thread waiting for a connection.
        let _ = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, self.shared.port).into(), Duration::from_millis(200));
        // Only our own: another copy of the app may have started since.
        if std::fs::read(&self.file).ok().and_then(|b| serde_json::from_slice::<Running>(&b).ok()).is_some_and(|r| r.secret == self.shared.secret) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0 == name).map(|h| h.1.as_str())
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.query.split('&').find_map(|p| p.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))
    }

    fn wait(&self) -> Duration {
        Duration::from_millis(self.param("wait_ms").and_then(|v| v.parse().ok()).unwrap_or(0))
    }
}

fn read_request(c: &mut TcpStream) -> Result<Request, u16> {
    let until = Instant::now() + READ_TIME;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut more = |buf: &mut Vec<u8>| -> Result<(), u16> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || c.set_read_timeout(Some(left)).is_err() {
            return Err(408);
        }
        match c.read(&mut chunk) {
            Ok(0) => Err(400),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                Ok(())
            }
            Err(_) => Err(408),
        }
    };
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(431);
        }
        more(&mut buf)?;
    };
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| 400u16)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(_)) = (first.next(), first.next(), first.next()) else { return Err(400) };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    let mut r = Request { method: method.into(), path: path.into(), query: query.into(), headers, body: Vec::new() };
    if r.header("transfer-encoding").is_some() || r.headers.iter().filter(|h| h.0 == "content-length").count() > 1 {
        return Err(400);
    }
    let len: usize = match r.header("content-length") {
        Some(v) => v.parse().map_err(|_| 400u16)?,
        None => 0,
    };
    if len > MAX_BODY {
        return Err(413);
    }
    let mut body = buf.split_off(end + 4);
    while body.len() < len {
        more(&mut body)?;
    }
    body.truncate(len);
    r.body = body;
    Ok(r)
}

fn serve(s: &Shared, mut c: TcpStream) {
    let _ = c.set_nodelay(true);
    let _ = c.set_write_timeout(Some(READ_TIME));
    let (code, body) = match read_request(&mut c) {
        Ok(r) => answer(s, &r),
        Err(code) => (code, problem("bad_request", "The request couldn't be read.")),
    };
    let text = body.to_string();
    let reason = if code == 200 { "OK" } else { "Error" };
    let head = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n", text.len());
    let _ = c.write_all(head.as_bytes()).and_then(|_| c.write_all(text.as_bytes()));
}

fn problem(code: &str, message: &str) -> Value {
    json!({"ok": false, "code": code, "message": message})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Do {
    command: String,
    #[serde(default)]
    args: Map<String, Value>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    wait_ms: u64,
}

fn answer(s: &Shared, r: &Request) -> (u16, Value) {
    let host = r.header("host").unwrap_or_default();
    if r.header("origin").is_some() || !(host == format!("127.0.0.1:{}", s.port) || host == format!("localhost:{}", s.port)) {
        return (403, problem("not_local", "Only programs on this computer may ask, not web pages."));
    }
    let get = r.method == "GET";
    if get && r.path == "/hello" {
        return match r.param("nonce").filter(|n| is_key(n)) {
            Some(n) => (200, json!({"proof": proof(&s.secret, n)})),
            None => (400, problem("bad_request", "A nonce is 64 hex characters.")),
        };
    }
    let token = r.header("authorization").and_then(|h| h.strip_prefix("Bearer ")).unwrap_or_default();
    let Some(client) = s.clients.lock().unwrap_or_else(|e| e.into_inner()).find(token) else {
        return (401, problem("no_token", "A token from the app is needed."));
    };
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/manifest") => (200, json!(s.surface.manifest())),
        ("GET", "/events") => (200, s.surface.events(r.param("since").and_then(|v| v.parse().ok()), r.wait())),
        ("GET", "/result") => match r.param("ticket").and_then(|v| v.parse().ok()) {
            Some(t) => (200, s.surface.result(&client, t, r.wait()).to_json()),
            None => (400, problem("bad_request", "A ticket is a number.")),
        },
        ("POST", "/do") => match serde_json::from_slice::<Do>(&r.body) {
            Ok(d) => (200, s.surface.call(&client, &d.command, d.args, d.dry_run, Duration::from_millis(d.wait_ms)).to_json()),
            Err(_) => (400, problem("bad_request", "Send JSON with command, args, dry_run and wait_ms.")),
        },
        _ => (404, problem("not_found", "There is nothing at that address.")),
    }
}
