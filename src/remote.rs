//! Talks to a running app over its local API. The MCP bridge and the command
//! line use this from a second, short-lived process.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::http::{new_token, proof, Clients, Running, MAX_BODY, RUNNING};
use crate::surface::{Dispatch, Manifest, Reply, MAX_WAIT};

/// A running app, as one of its clients. It's looked up again on every call,
/// so it keeps working when the app restarts.
pub struct Remote {
    dir: PathBuf,
    client: String,
}

const NOT_RUNNING: &str = "The app isn't running, or its agent access is off.";

impl Remote {
    /// `dir` is the app's folder; `client` a name the user allowed there.
    pub fn new(dir: &Path, client: &str) -> Remote {
        Remote { dir: dir.into(), client: client.into() }
    }

    fn connect(&self) -> Result<(u16, String), String> {
        let r: Running = std::fs::read(self.dir.join(RUNNING)).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or(NOT_RUNNING)?;
        let clients = Clients::load(&self.dir).map_err(|_| "The list of allowed clients can't be read.")?;
        let a = clients.list.iter().find(|a| a.client.name == self.client).ok_or("This client isn't allowed yet: the user turns it on in the app.")?;
        // Something else may have the port by now. It gets no token unless it
        // can show it reads the app's folder too.
        let nonce = new_token();
        let hello = http(r.port, "GET", &format!("/hello?nonce={nonce}"), None, None, Duration::ZERO)?.1;
        if hello["proof"].as_str() != Some(&proof(&r.secret, &nonce)) {
            return Err(NOT_RUNNING.into());
        }
        Ok((r.port, a.token.clone()))
    }

    fn ask(&self, method: &str, path: &str, body: Option<Value>, wait: Duration) -> Result<Value, String> {
        let (port, token) = self.connect()?;
        let (status, v) = http(port, method, path, Some(&token), body, wait)?;
        // A problem with the request itself, not with the command.
        if status != 200 {
            return Err(v["message"].as_str().unwrap_or("The app refused the request.").into());
        }
        Ok(v)
    }
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<Value>, wait: Duration) -> Result<(u16, Value), String> {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    if body.len() > MAX_BODY {
        return Err("The arguments are too long.".into());
    }
    let run = || -> std::io::Result<Vec<u8>> {
        let mut c = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))?;
        c.set_read_timeout(Some(wait.min(MAX_WAIT) + Duration::from_secs(10)))?;
        c.set_write_timeout(Some(Duration::from_secs(10)))?;
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        // In one piece: some servers read a request in one go.
        let request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        c.write_all(request.as_bytes())?;
        let mut out = Vec::new();
        c.take(64 << 20).read_to_end(&mut out)?;
        Ok(out)
    };
    let out = run().map_err(|_| NOT_RUNNING)?;
    let at = out.windows(4).position(|w| w == b"\r\n\r\n").ok_or(NOT_RUNNING)?;
    let status = std::str::from_utf8(&out[..at]).ok().and_then(|h| h.split(' ').nth(1)?.parse().ok()).ok_or(NOT_RUNNING)?;
    Ok((status, serde_json::from_slice(&out[at + 4..]).map_err(|_| "The app's answer wasn't readable.")?))
}

fn reply(v: Value) -> Result<Reply, String> {
    Reply::from_json(&v).ok_or_else(|| "The app's answer wasn't readable.".into())
}

impl Dispatch for Remote {
    fn manifest(&self) -> Result<Manifest, String> {
        let v = self.ask("GET", "/manifest", None, Duration::ZERO)?;
        serde_json::from_value(v).ok().filter(|m: &Manifest| m.surface == 1).ok_or_else(|| "The app speaks another version.".into())
    }
    fn call(&self, command: &str, args: Map<String, Value>, dry_run: bool, wait: Duration) -> Result<Reply, String> {
        reply(self.ask("POST", "/do", Some(json!({"command": command, "args": args, "dry_run": dry_run, "wait_ms": wait.min(MAX_WAIT).as_millis() as u64})), wait)?)
    }
    fn result(&self, ticket: u64, wait: Duration) -> Result<Reply, String> {
        reply(self.ask("GET", &format!("/result?ticket={ticket}&wait_ms={}", wait.min(MAX_WAIT).as_millis()), None, wait)?)
    }
    fn events(&self, since: Option<u64>, wait: Duration) -> Result<Value, String> {
        let since = since.map(|s| format!("since={s}&")).unwrap_or_default();
        self.ask("GET", &format!("/events?{since}wait_ms={}", wait.min(MAX_WAIT).as_millis()), None, wait)
    }
}
