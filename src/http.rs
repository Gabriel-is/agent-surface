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

use std::collections::HashMap;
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
pub(crate) const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;
/// Requests of one client that may wait at the same time; more are answered
/// at once.
const MAX_WAITS: usize = 8;
/// How often the list of clients is looked at.
const REREAD: Duration = Duration::from_secs(1);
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
/// The file is what counts: every copy of the app reads it again for each
/// request, so a forgotten client is out everywhere at once.
/// Whoever can read that folder can use the tokens: keep it private to the user.
#[derive(Clone, Debug)]
pub struct Clients {
    dir: PathBuf,
    pub list: Vec<Allowed>,
}

fn read_clients(dir: &Path) -> std::io::Result<Vec<Allowed>> {
    match std::fs::read(dir.join("clients.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

impl Clients {
    /// No file means no clients. A file that can't be read is an error, not
    /// an empty list, so it's never overwritten by accident.
    pub fn load(dir: &Path) -> std::io::Result<Clients> {
        Ok(Clients { dir: dir.into(), list: read_clients(dir)? })
    }

    /// Allow a client (or change what it may do), with a new token.
    pub fn allow(&mut self, name: &str, level: Level) -> std::io::Result<&Allowed> {
        let name = name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("user") {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "that name is taken"));
        }
        // Nothing over the API is ever "user only".
        let client = Client { name: name.into(), level: level.min(Level::Destructive) };
        self.change(|l| {
            l.retain(|a| a.client.name != name);
            l.push(Allowed { client, token: new_token() });
        })?;
        Ok(self.list.last().unwrap())
    }

    pub fn forget(&mut self, name: &str) -> std::io::Result<()> {
        self.change(|l| l.retain(|a| a.client.name != name))
    }

    /// Change what the file says now, not what it said when this was loaded.
    fn change(&mut self, f: impl FnOnce(&mut Vec<Allowed>)) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut o = std::fs::OpenOptions::new();
        o.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let lock = o.open(self.dir.join("clients.lock"))?;
        lock.lock()?;
        let mut list = read_clients(&self.dir)?;
        f(&mut list);
        write_private(&self.dir.join("clients.json"), &serde_json::to_vec_pretty(&list)?)?;
        self.list = list;
        Ok(())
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
    dir: PathBuf,
    /// As they were at the last request, to notice who is gone.
    known: Mutex<Vec<Allowed>>,
    waits: Mutex<HashMap<String, usize>>,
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
    /// app's private folder. The clients in that folder may use it. With two
    /// copies of an app running, clients reach the one that started last.
    pub fn start(surface: Arc<Surface>, dir: &Path) -> std::io::Result<Server> {
        let known = Mutex::new(read_clients(dir)?);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let secret = new_token();
        let file = dir.join(RUNNING);
        write_private(&file, &serde_json::to_vec(&Running { port, pid: std::process::id(), secret: secret.clone() })?)?;
        let shared = Arc::new(Shared { surface, dir: dir.into(), known, waits: Mutex::default(), secret, port, stop: AtomicBool::new(false), open: AtomicUsize::new(0) });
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
        // Clients are also dropped when nobody asks anything.
        let s = Arc::downgrade(&shared);
        std::thread::Builder::new().name("agent-surface-clients".into()).spawn(move || loop {
            std::thread::sleep(REREAD);
            let Some(s) = s.upgrade().filter(|s| !s.stop.load(Ordering::Acquire)) else { break };
            let _ = s.reread(&mut s.known.lock().unwrap_or_else(|e| e.into_inner()));
        })?;
        Ok(Server { shared, file })
    }

    /// Look at the list of clients now. It's looked at every second anyway;
    /// this is for right after the person changed it.
    pub fn refresh(&self) {
        let _ = self.shared.reread(&mut self.shared.known.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }
}

impl Shared {
    /// Who has this token, by the file as it is now; then `f`, before anyone
    /// can be dropped again. So a call is either refused here, or there to be
    /// dropped later.
    fn who<R>(&self, token: &str, f: impl FnOnce(&Client) -> R) -> Result<R, (u16, Value)> {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Ordering::Acquire) {
            return Err((503, problem("closed", "The app no longer takes calls.")));
        }
        self.reread(&mut known).map_err(|_| (503, problem("no_clients", "The list of allowed clients can't be read.")))?;
        // Looks at all of them, whichever matches.
        let found = known.iter().fold(None, |f, a| if is_key(&a.token) && same(&a.token, token) { Some(&a.client) } else { f });
        found.map(f).ok_or_else(|| (401, problem("no_token", "A token from the app is needed.")))
    }

    /// Drop the clients that are gone from the file.
    fn reread(&self, known: &mut Vec<Allowed>) -> std::io::Result<()> {
        let now = read_clients(&self.dir)?;
        for old in std::mem::replace(known, now) {
            if !known.iter().any(|n| n.token == old.token) {
                self.surface.drop_client(&old.client.name);
            }
        }
        Ok(())
    }
}

/// A request that may wait, for as long as it does.
struct Wait<'a>(&'a Shared, String);

impl<'a> Wait<'a> {
    /// How long this one may wait.
    fn new(s: &'a Shared, client: &str, asked: Duration) -> (Wait<'a>, Duration) {
        let mut w = s.waits.lock().unwrap_or_else(|e| e.into_inner());
        let n = w.entry(client.into()).or_insert(0);
        *n += 1;
        (Wait(s, client.into()), if *n > MAX_WAITS { Duration::ZERO } else { asked })
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut w = self.0.waits.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = w.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                w.remove(&self.1);
            }
        }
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
        {
            // Whatever still waits is refused, and no new call gets in.
            let known = self.shared.known.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.stop.store(true, Ordering::Release);
            for a in known.iter() {
                self.shared.surface.drop_client(&a.client.name);
            }
        }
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
    let client = match s.who(token, Client::clone) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Whoever was dropped while it waited gets nothing.
    let waited = |v: Value| match s.who(token, |_| ()) {
        Ok(()) => (200, v),
        Err(e) => e,
    };
    let waits = |d: Duration| Wait::new(s, &client.name, d);
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/manifest") => (200, json!(s.surface.manifest())),
        ("GET", "/events") => match r.param("since").map(str::parse).transpose() {
            Ok(since) => {
                let (_held, wait) = waits(r.wait());
                waited(s.surface.events(since, wait))
            }
            Err(_) => (400, problem("bad_request", "since is a number.")),
        },
        ("GET", "/result") => match r.param("ticket").and_then(|v| v.parse().ok()) {
            Some(t) => {
                let (_held, wait) = waits(r.wait());
                waited(s.surface.result(&client, t, wait).to_json())
            }
            None => (400, problem("bad_request", "A ticket is a number.")),
        },
        ("POST", "/do") => match serde_json::from_slice::<Do>(&r.body) {
            Ok(d) => {
                let (_held, wait) = waits(Duration::from_millis(d.wait_ms));
                match s.who(token, |c| s.surface.submit(c, &d.command, d.args, d.dry_run)) {
                    Ok(Ok(ticket)) => waited(s.surface.result(&client, ticket, wait).to_json()),
                    Ok(Err(reply)) => (200, reply.to_json()),
                    Err(e) => e,
                }
            }
            Err(_) => (400, problem("bad_request", "Send JSON with command, args, dry_run and wait_ms.")),
        },
        _ => (404, problem("not_found", "There is nothing at that address.")),
    }
}
