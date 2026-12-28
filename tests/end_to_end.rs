use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use agent_surface::http::{Clients, Running, Server, RUNNING};
use agent_surface::remote::Remote;
use agent_surface::*;
use serde_json::{json, Map, Value};

static N: AtomicUsize = AtomicUsize::new(0);

fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("agent-surface-{name}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Notes that can be added, renamed (not to "secret") and erased.
#[derive(Default)]
struct Notes(Arc<Mutex<Vec<String>>>);

impl Host for Notes {
    fn state(&mut self) -> Value {
        json!({"notes": *self.0.lock().unwrap(), "key": "hunter2"})
    }
    fn check(&mut self, c: &Call) -> Verdict {
        match c.text("text") {
            Some("forbidden") => Verdict::Refuse(Refusal::new("not_that", "The app doesn't take that.").detail("because of rule 7")),
            Some("careful") => Verdict::Ask(Some("this one is odd".into())),
            _ => Verdict::Allow,
        }
    }
    fn run(&mut self, c: &Call) -> Result<Value, Refusal> {
        let mut n = self.0.lock().unwrap();
        match c.command.as_str() {
            "add" => n.push(c.text("text").unwrap().into()),
            "erase" if c.dry_run => return Ok(json!({"would_erase": n.len()})),
            "erase" => n.clear(),
            _ => unreachable!(),
        }
        Ok(json!(n.len()))
    }
}

fn hide_keys(mut v: Value) -> Value {
    if let Some(k) = v.get_mut("key") {
        *k = json!("(hidden)");
    }
    v
}

struct App {
    surface: Arc<Surface>,
    notes: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl App {
    fn start() -> App {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let surface = Surface::builder("notes", "1.0", "A notes app.")
            .commands([
                Command::new("add", Level::Change, "Add a note at the end.").arg("text", Kind::Text { max: 20 }, "The note.").undoable(),
                Command::new("erase", Level::Destructive, "Erase every note there is.").dry_run().no_undo("notes aren't kept"),
                Command::new("allow_agents", Level::UserOnly, "Let more agents in.").no_undo("turn it off again"),
            ])
            .event("added", "a note was added")
            .redact(hide_keys)
            .wake(move || {
                let _ = tx.lock().unwrap().send(());
            })
            .build();
        let notes = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, n, st) = (surface.clone(), notes.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut host = Notes(n);
            while !st.load(Ordering::Relaxed) {
                let _ = rx.recv_timeout(Duration::from_millis(20));
                s.poll(&mut host);
            }
        });
        App { surface, notes, stop, thread: Some(thread) }
    }

    fn wait_for_ask(&self) -> Ask {
        for _ in 0..1000 {
            if let Some(a) = self.surface.asks().pop() {
                return a;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("nothing was asked");
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

fn client(level: Level) -> Client {
    Client { name: "tester".into(), level }
}

fn args(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn code(r: &Reply) -> &str {
    match r {
        Reply::Refused { code, .. } => code,
        r => panic!("not refused: {r:?}"),
    }
}

const LONG: Duration = Duration::from_secs(20);

#[test]
fn a_manifest_that_says_everything_passes_and_gaps_are_named() {
    let app = App::start();
    assert_eq!(conform::check(app.surface.manifest()), Vec::<String>::new());
    let bad = Surface::builder("x", "1", "An app.")
        .commands([Command::new("Bad", Level::Destructive, "short").arg("dry_run", Kind::Choice { of: vec![] }, "")])
        .build();
    assert_eq!(conform::check(bad.manifest()).len(), 7, "{:?}", conform::check(bad.manifest()));
}

#[test]
fn calls_run_and_bad_ones_never_reach_the_app() {
    let app = App::start();
    let (s, c) = (&app.surface, client(Level::Change));
    assert_eq!(s.call(&c, "add", args(json!({"text": "milk"})), false, LONG), Reply::Done(json!(1)));
    for (cmd, a, dry, want) in [
        ("nope", json!({}), false, "unknown_command"),
        ("add", json!({}), false, "invalid_args"),
        ("add", json!({"text": 5}), false, "invalid_args"),
        ("add", json!({"text": "x".repeat(21)}), false, "invalid_args"),
        ("add", json!({"text": "x", "more": 1}), false, "invalid_args"),
        ("add", json!({"text": "x"}), true, "no_dry_run"),
        ("add", json!({"text": "forbidden"}), false, "not_that"),
        ("erase", json!({}), false, "not_allowed"),
        ("erase", json!({}), true, "not_allowed"),
        ("allow_agents", json!({}), false, "user_only"),
    ] {
        assert_eq!(code(&s.call(&c, cmd, args(a), dry, LONG)), want, "{cmd}");
    }
    assert_eq!(*app.notes.lock().unwrap(), ["milk"]);
    // Refusals carry fixed text only; the detail stays in the app.
    let r = s.call(&c, "add", args(json!({"text": "forbidden"})), false, LONG).to_json().to_string();
    assert!(!r.contains("rule 7") && !r.contains("forbidden"), "{r}");
}

#[test]
fn destructive_commands_wait_for_a_person() {
    let app = App::start();
    let c = client(Level::Destructive);
    app.notes.lock().unwrap().extend(["a".to_string(), "b".to_string()]);
    let s = &app.surface;
    // A dry run says what would happen, without a question.
    assert_eq!(s.call(&c, "erase", Map::new(), true, LONG), Reply::Done(json!({"would_erase": 2})));
    let r = s.call(&c, "erase", Map::new(), false, Duration::from_millis(300));
    let Reply::Waiting { ticket, for_user: true } = r else { panic!("{r:?}") };
    assert_eq!(app.notes.lock().unwrap().len(), 2);
    // Someone else's ticket tells nothing.
    assert_eq!(code(&s.result(&Client { name: "other".into(), level: Level::Destructive }, ticket, Duration::ZERO)), "unknown_ticket");
    s.answer(app.wait_for_ask().id, false);
    assert_eq!(code(&s.result(&c, ticket, LONG)), "declined");
    assert_eq!(app.notes.lock().unwrap().len(), 2);
    // Yes.
    let r = s.call(&c, "erase", Map::new(), false, Duration::ZERO);
    let Reply::Waiting { ticket, .. } = r else { panic!("{r:?}") };
    s.answer(app.wait_for_ask().id, true);
    assert_eq!(s.result(&c, ticket, LONG), Reply::Done(json!(0)));
    // An answer is given out once.
    assert_eq!(code(&s.result(&c, ticket, Duration::ZERO)), "unknown_ticket");
    let log: Vec<_> = s.log().into_iter().map(|e| (e.actor, e.command, e.outcome)).collect();
    let line = |o: &str| ("tester".to_string(), "erase".to_string(), o.to_string());
    assert_eq!(log, [line("declined"), line("done")]);
}

#[test]
fn the_app_can_ask_about_a_value_and_questions_are_limited() {
    let app = App::start();
    let c = client(Level::Change);
    for _ in 0..3 {
        assert!(matches!(app.surface.call(&c, "add", args(json!({"text": "careful"})), false, Duration::ZERO), Reply::Waiting { .. }));
    }
    let r = app.surface.call(&c, "add", args(json!({"text": "careful"})), false, LONG);
    assert_eq!(code(&r), "too_many_questions");
    assert_eq!(app.surface.asks()[0].detail.as_deref(), Some("this one is odd"));
    assert!(app.notes.lock().unwrap().is_empty());
}

#[test]
fn what_leaves_is_redacted() {
    let app = App::start();
    let c = client(Level::Read);
    let Reply::Done(v) = app.surface.call(&c, "state", Map::new(), false, LONG) else { panic!() };
    assert_eq!(v["key"], "(hidden)");
    app.surface.emit("added", json!({"key": "hunter2"}));
    app.surface.user_did("add", json!({"key": "hunter2"}));
    let Reply::Done(log) = app.surface.call(&c, "changes", Map::new(), false, LONG) else { panic!() };
    let all = format!("{}{log}", app.surface.events(Some(0), Duration::ZERO));
    assert!(all.contains("(hidden)") && !all.contains("hunter2"), "{all}");
}

fn raw(port: u16, text: &str) -> String {
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.write_all(text.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = c.read_to_string(&mut out);
    out
}

#[test]
fn the_local_api_lets_in_only_allowed_programs() {
    let app = App::start();
    let d = folder("api");
    let mut clients = Clients::load(&d).unwrap();
    let token = clients.allow("bot", Level::Change).unwrap().token.clone();
    assert!(clients.allow("user", Level::Read).is_err());
    let server = Server::start(app.surface.clone(), clients, &d).unwrap();
    let p = server.port();
    let get = |host: &str, extra: &str| raw(p, &format!("GET /manifest HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n"));
    let (host, auth) = (format!("127.0.0.1:{p}"), format!("Authorization: Bearer {token}\r\n"));
    assert!(get(&host, &auth).contains("200 OK"));
    assert!(get(&host, "").contains(" 401 "));
    assert!(get(&host, "Authorization: Bearer \r\n").contains(" 401 "));
    assert!(get(&host, &format!("Authorization: Bearer {}\r\n", "0".repeat(64))).contains(" 401 "));
    // Web pages: another origin, or a name pointed at this computer.
    assert!(get(&host, &format!("{auth}Origin: https://example.com\r\n")).contains(" 403 "));
    assert!(get(&format!("example.com:{p}"), &auth).contains(" 403 "));
    assert!(raw(p, &format!("POST /do HTTP/1.1\r\nHost: {host}\r\nContent-Length: 99999999\r\n\r\n")).contains(" 413 "));
    assert!(raw(p, "nonsense\r\n\r\n").contains(" 400 "));

    let bot = Remote::new(&d, "bot");
    assert_eq!(bot.manifest().unwrap(), *app.surface.manifest());
    assert_eq!(bot.call("add", args(json!({"text": "eggs"})), false, LONG).unwrap(), Reply::Done(json!(1)));
    assert!(Remote::new(&d, "stranger").manifest().is_err());
    // Events.
    let next = bot.events(None, Duration::ZERO).unwrap()["next"].as_u64().unwrap();
    app.surface.emit("added", json!({"n": 1}));
    assert_eq!(bot.events(Some(next), LONG).unwrap()["events"][0]["event"], "added");
    // Forgotten: out at once.
    server.clients(|c| c.forget("bot")).unwrap();
    assert!(get(&host, &auth).contains(" 401 "));
    drop(server);
    assert!(!d.join(RUNNING).exists());
    assert!(bot.manifest().is_err());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_program_on_the_apps_old_port_gets_no_token() {
    let d = folder("squat");
    Clients::load(&d).unwrap().allow("bot", Level::Read).unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(d.join(RUNNING), serde_json::to_vec(&Running { port: l.local_addr().unwrap().port(), pid: 1, secret: "a".repeat(64) }).unwrap()).unwrap();
    let t = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut b = [0u8; 4096];
        let n = c.read(&mut b).unwrap();
        c.write_all(b"HTTP/1.1 200 OK\r\n\r\n{\"proof\":\"00\"}").unwrap();
        String::from_utf8_lossy(&b[..n]).to_string()
    });
    assert!(Remote::new(&d, "bot").manifest().is_err());
    let asked = t.join().unwrap();
    assert!(asked.starts_with("GET /hello?nonce=") && !asked.contains("Bearer"), "{asked}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn mcp_offers_every_command_as_a_tool() {
    let app = App::start();
    let d = Session { surface: app.surface.clone(), client: client(Level::Destructive) };
    let ask = |m: Value| mcp::handle(&d, "notes", "1.0", &m).unwrap()["result"].clone();
    let init = ask(json!({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}));
    assert_eq!(init["protocolVersion"], "2025-03-26");
    assert!(init["instructions"].as_str().unwrap().starts_with("A notes app."));
    let tools = ask(json!({"id": 2, "method": "tools/list"}));
    let names: Vec<&str> = tools["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["state", "changes", "add", "erase", "allow_agents", "wait_for_answer", "wait_for_events"]);
    let call = |name: &str, a: Value| ask(json!({"id": 3, "method": "tools/call", "params": {"name": name, "arguments": a}}));
    assert_eq!(call("add", json!({"text": "tea"}))["content"][0]["text"], "1");
    assert_eq!(call("erase", json!({"dry_run": true}))["content"][0]["text"], "{\"would_erase\":1}");
    // Not quite a dry run: refused, never taken for the real thing.
    assert_eq!(call("erase", json!({"dry_run": "true"}))["isError"], true);
    assert!(app.surface.asks().is_empty());
    assert_eq!(call("allow_agents", json!({}))["isError"], true);
    assert!(mcp::handle(&d, "notes", "1.0", &json!({"method": "notifications/initialized"})).is_none());
    // The whole server, on streams.
    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);
    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let out = Out::default();
    let input = "{\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"state\"}}\nnot json\n{\"id\":2,\"method\":\"ping\"}\n";
    mcp::serve(Arc::new(d), "notes", "1.0", input.as_bytes(), out.clone());
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    assert_eq!(text.lines().count(), 3, "{text}");
    assert!(text.contains("tea") && text.contains("-32700"));
}

#[test]
fn the_command_line_runs_the_same_commands() {
    let app = App::start();
    let d = Session { surface: app.surface.clone(), client: client(Level::Destructive) };
    let run = |w: &[&str]| {
        let mut out = Vec::new();
        let code = cli::run(&d, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut out);
        (code, String::from_utf8(out).unwrap())
    };
    assert!(run(&["list"]).1.contains("erase [asks the user]"));
    assert_eq!(run(&["do", "add", "text=a=b"]).0, 0);
    assert_eq!(*app.notes.lock().unwrap(), ["a=b"]);
    assert!(run(&["do", "erase", "--dry-run"]).1.contains("would_erase"));
    assert_eq!(run(&["do", "add", "text=forbidden"]).0, 1);
    for bad in [&["do", "add"][..], &["do", "add", "text"], &["do", "add", "no=1"], &["do"], &["what"], &[]] {
        assert_eq!(run(bad).0, 2, "{bad:?}");
    }
}
