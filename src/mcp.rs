//! The same commands as MCP tools. [`serve`] is a whole server on stdin and
//! stdout; an app with its own server mounts [`tools`] and [`call`] instead.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::command::{Level, Undo};
use crate::surface::{Dispatch, Manifest, Reply, MAX_WAIT};

/// Tools that aren't commands of the app.
pub const TOOLS: &[&str] = &["wait_for_answer", "wait_for_events"];
const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Tool calls at the same time.
const MAX_CALLS: usize = 16;

/// One tool per command, under the command's own name.
pub fn tools(m: &Manifest) -> Vec<Value> {
    let mut out: Vec<Value> = m
        .commands
        .iter()
        .map(|c| {
            let mut props = Map::new();
            for a in &c.args {
                let mut s = a.kind.schema();
                s["description"] = json!(a.description);
                props.insert(a.name.clone(), s);
            }
            if c.dry_run {
                props.insert("dry_run".into(), json!({"type": "boolean", "description": "Only say what would happen."}));
            }
            let required: Vec<&str> = c.args.iter().filter(|a| a.required).map(|a| a.name.as_str()).collect();
            let mut text = c.description.clone();
            match c.level {
                Level::Destructive => text.push_str(" The user confirms this in the app first."),
                Level::UserOnly => text.push_str(" Only the user can do this, in the app; calling it is refused."),
                _ => {}
            }
            if let Some(Undo::No(why)) = &c.undo {
                text.push_str(&format!(" No undo: {why}"));
            }
            json!({"name": c.name, "description": text,
                "inputSchema": {"type": "object", "properties": props, "required": required, "additionalProperties": false},
                "annotations": {"readOnlyHint": c.level == Level::Read, "destructiveHint": c.level == Level::Destructive, "openWorldHint": false}})
        })
        .collect();
    out.push(json!({"name": TOOLS[0], "description": "Wait for the answer to a call that came back with a ticket, for example while the user decides.",
        "inputSchema": {"type": "object", "properties": {"ticket": {"type": "integer", "minimum": 0}}, "required": ["ticket"], "additionalProperties": false},
        "annotations": {"readOnlyHint": true}}));
    if !m.events.is_empty() {
        let list: Vec<String> = m.events.iter().map(|e| format!("{} ({})", e.name, e.description)).collect();
        out.push(json!({"name": TOOLS[1], "description": format!("Wait up to 25 seconds for something to happen in the app: {}. Pass the last answer's next as since to miss nothing.", list.join("; ")),
            "inputSchema": {"type": "object", "properties": {"since": {"type": "integer", "minimum": 0}}, "additionalProperties": false},
            "annotations": {"readOnlyHint": true}}));
    }
    out
}

/// Run one tool; the answer is an MCP tool result.
pub fn call(d: &dyn Dispatch, name: &str, args: &Value) -> Value {
    let mut args = match args {
        Value::Null => Map::new(),
        Value::Object(o) => o.clone(),
        _ => return result(&json!({"ok": false, "code": "invalid_args", "message": "Arguments are an object."}), true),
    };
    let reply = if name == TOOLS[0] {
        match args.get("ticket").and_then(Value::as_u64) {
            Some(t) => d.result(t, MAX_WAIT),
            None => Ok(Reply::Refused { code: "invalid_args".into(), message: "ticket must be a number".into() }),
        }
    } else if name == TOOLS[1] {
        let since = args.get("since").filter(|v| !v.is_null());
        if since.is_some_and(|v| !v.is_u64()) {
            return result(&json!({"ok": false, "code": "invalid_args", "message": "since must be a number"}), true);
        }
        return match d.events(since.and_then(Value::as_u64), MAX_WAIT) {
            Ok(v) => result(&v, false),
            Err(e) => result(&json!({"ok": false, "code": "unreachable", "message": e}), true),
        };
    } else {
        match args.remove("dry_run") {
            None => d.call(name, args, false, Duration::from_secs(20)),
            Some(Value::Bool(dry)) => d.call(name, args, dry, Duration::from_secs(20)),
            // Never guessed: "true" as text mustn't become the real thing.
            Some(_) => Ok(Reply::Refused { code: "invalid_args".into(), message: "dry_run must be true or false".into() }),
        }
    };
    match reply {
        Ok(Reply::Done(v)) => result(&v, false),
        Ok(r @ Reply::Waiting { .. }) => {
            let mut v = r.to_json();
            v["next"] = json!("Call wait_for_answer with this ticket. Don't repeat the command.");
            result(&v, false)
        }
        Ok(r) => result(&r.to_json(), true),
        Err(e) => result(&json!({"ok": false, "code": "unreachable", "message": e}), true),
    }
}

fn result(v: &Value, error: bool) -> Value {
    let text = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
    json!({"content": [{"type": "text", "text": text}], "isError": error})
}

/// Answer one JSON-RPC message, or a batch of them; `None` for notifications.
pub fn handle(d: &dyn Dispatch, app: &str, version: &str, msg: &Value) -> Option<Value> {
    if let Value::Array(l) = msg {
        if l.is_empty() || l.iter().any(|m| !m.is_object()) {
            return Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "invalid request"}}));
        }
        let out: Vec<Value> = l.iter().filter_map(|m| handle(d, app, version, m)).collect();
        return (!out.is_empty()).then_some(Value::Array(out));
    }
    let id = msg.get("id")?.clone();
    let params = &msg["params"];
    let ok = |r: Value| Some(json!({"jsonrpc": "2.0", "id": id, "result": r}));
    let err = |code: i64, m: &str| Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}));
    match msg["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let v = PROTOCOLS.iter().find(|p| **p == asked).unwrap_or(&PROTOCOLS[0]);
            // The app may not be running yet; that shouldn't end the session.
            let about = d.manifest().map(|m| m.about).unwrap_or_default();
            ok(json!({"protocolVersion": v, "capabilities": {"tools": {}}, "serverInfo": {"name": app, "version": version},
                "instructions": format!("{about} Start with state. A call can come back waiting for the user: use wait_for_answer, don't repeat it.").trim()}))
        }
        "ping" => ok(json!({})),
        "tools/list" => match d.manifest() {
            Ok(m) => ok(json!({"tools": tools(&m)})),
            Err(e) => err(-32000, &e),
        },
        "tools/call" => match params["name"].as_str() {
            Some(n) => ok(call(d, n, &params["arguments"])),
            None => err(-32602, "a tool needs a name"),
        },
        _ => err(-32601, "method not found"),
    }
}

/// A call's place, free again however the call ends.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// An MCP server on these streams, until `input` ends.
pub fn serve<W: Write + Send + 'static>(d: Arc<dyn Dispatch>, app: &str, version: &str, input: impl BufRead, out: W) {
    let out = Arc::new(Mutex::new(out));
    let send = |out: &Mutex<W>, v: &Value| {
        let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(o, "{v}").and_then(|_| o.flush());
    };
    let running = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for line in input.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            send(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}));
            continue;
        };
        // Calls can wait for a person: they get their own thread, so a ping
        // still gets through.
        if (msg["method"] == "tools/call" || msg.is_array()) && running.load(Ordering::Acquire) < MAX_CALLS {
            running.fetch_add(1, Ordering::AcqRel);
            let held = Held(running.clone());
            let (d, out, app, version) = (d.clone(), out.clone(), app.to_string(), version.to_string());
            threads.retain(|t: &std::thread::JoinHandle<()>| !t.is_finished());
            threads.push(std::thread::spawn(move || {
                let _held = held;
                if let Some(r) = handle(&*d, &app, &version, &msg) {
                    send(&out, &r);
                }
            }));
        } else if let Some(r) = handle(&*d, app, version, &msg) {
            send(&out, &r);
        }
    }
    for t in threads {
        let _ = t.join();
    }
}
