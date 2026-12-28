//! The middle: calls come in from any thread, wait for the app's thread,
//! and get their answer.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::command::{Command, Kind, Level};

/// Calls waiting for the app's thread, at most.
const MAX_QUEUE: usize = 64;
const MAX_QUEUE_PER_CLIENT: usize = 16;
/// Questions one client can have open in the app at a time.
const MAX_ASKS_PER_CLIENT: usize = 3;
/// A question nobody answers goes away, unanswered means no.
const ASK_LASTS: Duration = Duration::from_secs(300);
/// Answers nobody fetched.
const KEEP_RESULTS: Duration = Duration::from_secs(600);
const MAX_RESULTS_PER_CLIENT: usize = 32;
const MAX_EVENTS: usize = 1000;
const MAX_LOG: usize = 1000;
/// One request never holds its connection longer than this.
pub const MAX_WAIT: Duration = Duration::from_secs(25);

/// Someone who may call: a name for the log and the most it may do.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Client {
    pub name: String,
    pub level: Level,
}

/// A "no". The agent gets the code and the fixed text. `user_detail` is for
/// the app's own screen; the API never returns it.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub agent_text: &'static str,
    pub user_detail: Option<String>,
}

impl Refusal {
    pub const fn new(code: &'static str, agent_text: &'static str) -> Refusal {
        Refusal { code, agent_text, user_detail: None }
    }

    pub fn detail(mut self, d: impl Into<String>) -> Refusal {
        self.user_detail = Some(d.into());
        self
    }
}

/// What the app thinks of a call before it runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Allow,
    /// Ask the person first; the text is for the app's own card. After a yes
    /// the call is checked again, and a different text means a new question:
    /// put in it what matters ("501 files"), and nothing that always changes.
    /// A dry run is never asked about: refuse it if its answer tells too much.
    Ask(Option<String>),
    Refuse(Refusal),
}

/// How a command ended.
#[derive(Clone, Debug)]
pub enum Ran {
    Done(Value),
    /// It's still going, on a worker of the app's: [`Surface::complete`] gives
    /// the answer, with the call's id. The client waits until then.
    Later,
}

impl From<Value> for Ran {
    fn from(v: Value) -> Ran {
        Ran::Done(v)
    }
}

/// What the redaction hook is looking at.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Leaving<'a> {
    /// The answer to a call.
    Answer { client: &'a str, command: &'a str },
    /// An event's data.
    Event { name: &'a str },
    /// The arguments of a line in the change log.
    Change { command: &'a str },
}

/// One command to run.
#[derive(Clone, Debug)]
pub struct Call {
    /// The call's own number, for [`Surface::complete`].
    pub id: u64,
    pub client: String,
    pub command: String,
    pub args: Map<String, Value>,
    /// Say what would happen; change nothing.
    pub dry_run: bool,
}

impl Call {
    pub fn text(&self, name: &str) -> Option<&str> {
        self.args.get(name)?.as_str()
    }
    pub fn int(&self, name: &str) -> Option<i64> {
        self.args.get(name)?.as_i64()
    }
    pub fn number(&self, name: &str) -> Option<f64> {
        self.args.get(name)?.as_f64()
    }
    pub fn flag(&self, name: &str) -> Option<bool> {
        self.args.get(name)?.as_bool()
    }
    pub fn texts(&self, name: &str) -> Vec<&str> {
        self.args.get(name).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
    }
}

/// The app's side. All of it runs on the thread that calls [`Surface::poll`].
pub trait Host {
    /// What an agent may know about the app right now.
    fn state(&mut self) -> Value;

    /// Look at a call before it runs, `state` too; the answer can depend on
    /// the values. Only `changes` doesn't come here: the library answers it.
    /// Destructive commands are asked about even if this says `Allow`.
    fn check(&mut self, _call: &Call) -> Verdict {
        Verdict::Allow
    }

    fn run(&mut self, call: &Call) -> Result<Ran, Refusal>;
}

/// A question for the person at the app. The arguments come from an agent:
/// show them as plain text.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Ask {
    /// The question's own number. When a call is asked about again, that's a
    /// new question: an answer to the old one doesn't count for it.
    pub id: u64,
    pub call: Call,
    pub level: Level,
    /// The command's description.
    pub description: String,
    pub detail: Option<String>,
    pub asked: Instant,
}

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Reply {
    Done(Value),
    /// No answer yet; ask again with the ticket. `for_user`: a person has to
    /// answer in the app first.
    Waiting { ticket: u64, for_user: bool },
    Refused { code: String, message: String },
}

impl Reply {
    fn refused(code: &str, message: impl Into<String>) -> Reply {
        Reply::Refused { code: code.into(), message: message.into() }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Reply::Done(v) => json!({"ok": true, "result": v}),
            Reply::Waiting { ticket, for_user } => json!({"ok": false, "code": "waiting", "ticket": ticket, "for_user": for_user,
                "message": if *for_user { "Waiting for the user to answer in the app." } else { "The app hasn't got to it yet." }}),
            Reply::Refused { code, message } => json!({"ok": false, "code": code, "message": message}),
        }
    }

    pub fn from_json(v: &Value) -> Option<Reply> {
        if v.get("ok")?.as_bool()? {
            return Some(Reply::Done(v.get("result")?.clone()));
        }
        let code = v.get("code")?.as_str()?;
        Some(match v.get("ticket").and_then(Value::as_u64) {
            Some(ticket) if code == "waiting" => Reply::Waiting { ticket, for_user: v.get("for_user").and_then(Value::as_bool).unwrap_or(false) },
            _ => Reply::refused(code, v.get("message").and_then(Value::as_str).unwrap_or_default()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Event {
    pub name: String,
    pub description: String,
}

/// Everything a client needs to know to use an app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Manifest {
    pub app: String,
    pub version: String,
    /// The version of this format.
    pub surface: u32,
    pub about: String,
    pub commands: Vec<Command>,
    pub events: Vec<Event>,
}

/// One line of the change log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Entry {
    pub seq: u64,
    /// Seconds since 1970.
    pub time: u64,
    /// Who: the client's name, or "user".
    pub actor: String,
    pub command: String,
    pub args: Value,
    /// done, declined, expired, or a refusal's code.
    pub outcome: String,
    /// How often, for a client that keeps being refused the same way: the line
    /// is about the last time.
    #[serde(default)]
    pub times: u32,
    /// A refusal's `user_detail`, for the app's own screen. Only here: it's
    /// never in the log file, in `changes` or in an answer.
    #[serde(skip)]
    pub user_detail: Option<String>,
}

struct Item {
    id: u64,
    call: Call,
    level: Level,
    approved: bool,
    /// The question's number, while there is one.
    ask: u64,
    asked: Instant,
    detail: Option<String>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    queue: VecDeque<Item>,
    asks: Vec<Item>,
    /// Calls on their way to an answer (id, client): running, or a question
    /// that was just settled. A ticket is always findable somewhere.
    running: Vec<(u64, String)>,
    /// Calls the app has, until it says how they ended.
    with_app: HashMap<u64, Item>,
    results: HashMap<u64, Kept>,
    /// Calls of a client up to this number are void: it was dropped since.
    dropped: HashMap<String, u64>,
    events: VecDeque<(u64, String, Value)>,
    event_seq: u64,
    /// Where `event_seq` started in this run.
    event_first: u64,
    log: VecDeque<Entry>,
    log_seq: u64,
}

/// An answer, for as long as it can be read.
struct Kept {
    client: String,
    reply: Reply,
    at: Instant,
    read: bool,
}

impl Inner {
    fn void(&self, item: &Item) -> bool {
        self.dropped.get(&item.call.client).is_some_and(|last| item.id <= *last)
    }
}

type Redact = dyn Fn(Value, Leaving) -> Value + Send + Sync;

/// The commands of a running app. Shared between its thread and the servers.
pub struct Surface {
    manifest: Manifest,
    inner: Mutex<Inner>,
    changed: Condvar,
    wake: Box<dyn Fn() + Send + Sync>,
    redact: Box<Redact>,
    log_file: Option<PathBuf>,
}

/// Puts a [`Surface`] together.
pub struct Builder {
    manifest: Manifest,
    wake: Box<dyn Fn() + Send + Sync>,
    redact: Box<Redact>,
    log_file: Option<PathBuf>,
}

impl Builder {
    pub fn commands(mut self, c: impl IntoIterator<Item = Command>) -> Builder {
        self.manifest.commands.extend(c);
        self
    }

    pub fn event(mut self, name: &str, description: &str) -> Builder {
        self.manifest.events.push(Event { name: name.into(), description: description.into() });
        self
    }

    /// Called from other threads when there's something for `poll`: ask the
    /// app's window to repaint, or post to its event loop.
    pub fn wake(mut self, f: impl Fn() + Send + Sync + 'static) -> Builder {
        self.wake = Box::new(f);
        self
    }

    /// Sees every value on its way out: answers, state, events and the change
    /// log. Return what may be seen.
    pub fn redact(mut self, f: impl Fn(Value, Leaving) -> Value + Send + Sync + 'static) -> Builder {
        self.redact = Box::new(f);
        self
    }

    /// Also append the change log here, one JSON object per line.
    pub fn log_file(mut self, path: impl Into<PathBuf>) -> Builder {
        self.log_file = Some(path.into());
        self
    }

    /// Panics if two commands share a name: that's a mistake in the app.
    pub fn build(self) -> Arc<Surface> {
        let mut names: Vec<&str> = self.manifest.commands.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
            panic!("two commands are called {:?}", w[0]);
        }
        // Both keep growing across restarts, so a ticket or an event number
        // from an earlier run is never taken for one of this run. In
        // microseconds, which fits a JSON number for the next two centuries.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
        let inner = Mutex::new(Inner { next: start, event_seq: start, event_first: start, ..Inner::default() });
        Arc::new(Surface { manifest: self.manifest, inner, changed: Condvar::new(), wake: self.wake, redact: self.redact, log_file: self.log_file })
    }
}

impl Surface {
    /// `about` tells an agent what the app is, in a sentence or two.
    pub fn builder(app: &str, version: &str, about: &str) -> Builder {
        let built_in = vec![
            Command::new("state", Level::Read, "What the app is showing right now."),
            Command::new("changes", Level::Read, "The latest changes, newest first, and who made them.").opt("limit", Kind::Int { min: 1, max: 200 }, "How many; 50 if left out."),
        ];
        Builder {
            manifest: Manifest { app: app.into(), version: version.into(), surface: 1, about: about.into(), commands: built_in, events: Vec::new() },
            wake: Box::new(|| {}),
            redact: Box::new(|v, _| v),
            log_file: None,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    // A panic in the app's handler must not take the servers down too.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run a command for `client`, waiting up to `wait` for the answer. Not
    /// for the app's own thread: `poll` can't run there while this waits.
    pub fn call(&self, client: &Client, command: &str, args: Map<String, Value>, dry_run: bool, wait: Duration) -> Reply {
        match self.submit(client, command, args, dry_run) {
            Ok(ticket) => self.result(client, ticket, wait),
            Err(reply) => reply,
        }
    }

    /// Hand a command to the app without waiting: a ticket for
    /// [`Surface::result`], or the answer if there already is one.
    pub fn submit(&self, client: &Client, command: &str, args: Map<String, Value>, dry_run: bool) -> Result<u64, Reply> {
        let Some(c) = self.manifest.commands.iter().find(|c| c.name == command) else {
            return Err(Reply::refused("unknown_command", "There is no such command; see the manifest."));
        };
        let mut call = Call { id: 0, client: client.name.clone(), command: c.name.clone(), args, dry_run };
        let refuse = |code: &str, text: String| {
            // Arguments that don't fit aren't worth keeping.
            let args = if c.check(&call.args).is_ok() { Value::Object(call.args.clone()) } else { Value::Null };
            self.write_down(&call.client, &call.command, args, code, None);
            Err(Reply::refused(code, text))
        };
        if c.level == Level::UserOnly {
            return refuse("user_only", "Only the user can do this, in the app.".into());
        }
        if c.level > client.level {
            return refuse("not_allowed", "This client isn't allowed to do that.".into());
        }
        if let Err(e) = c.check(&call.args) {
            return Err(Reply::refused("invalid_args", e));
        }
        if dry_run && !c.dry_run {
            return Err(Reply::refused("no_dry_run", "This command has no dry run."));
        }
        if command == "changes" {
            return Err(Reply::Done(self.changes(call.int("limit").unwrap_or(50) as usize)));
        }
        let id = {
            let mut i = self.lock();
            // Slow work the app hasn't finished counts too.
            let mine = i.queue.iter().chain(i.with_app.values()).filter(|q| q.call.client == client.name).count();
            if i.queue.len() >= MAX_QUEUE || mine >= MAX_QUEUE_PER_CLIENT {
                return Err(Reply::refused("busy", "The app has too many calls waiting."));
            }
            i.next += 1;
            let id = i.next;
            call.id = id;
            i.queue.push_back(Item { id, call, level: c.level, approved: false, ask: 0, asked: Instant::now(), detail: None });
            id
        };
        (self.wake)();
        Ok(id)
    }

    /// The answer to an earlier call that was still waiting. It can be read
    /// again for a while, in case it got lost on the way.
    pub fn result(&self, client: &Client, ticket: u64, wait: Duration) -> Reply {
        let until = Instant::now() + wait.min(MAX_WAIT);
        let mut i = self.lock();
        loop {
            if let Some(r) = i.results.get_mut(&ticket).filter(|r| r.client == client.name) {
                r.read = true;
                return r.reply.clone();
            }
            let mine = |v: &Item| v.id == ticket && v.call.client == client.name;
            let for_user = i.asks.iter().any(mine);
            if !for_user && !i.queue.iter().any(mine) && !i.running.iter().any(|r| r.0 == ticket && r.1 == client.name) {
                return Reply::refused("unknown_ticket", "There is no answer waiting under that ticket.");
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Reply::Waiting { ticket, for_user };
            }
            i = self.changed.wait_timeout(i, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Run what's waiting. Call it on the app's thread, once a frame or when
    /// `wake` fires.
    pub fn poll(&self, host: &mut dyn Host) {
        self.expire();
        // Only what's here now: calls that keep coming can't hold the frame.
        let n = self.lock().queue.len();
        for _ in 0..n {
            let mut item = {
                let mut i = self.lock();
                let Some(item) = i.queue.pop_front() else { return };
                i.running.push((item.id, item.call.client.clone()));
                item
            };
            let mut unanswered = Unanswered { surface: self, id: item.id, on: true };
            // Checked again after the person said yes: things may have changed.
            let verdict = match host.check(&item.call) {
                Verdict::Allow if item.level == Level::Destructive && !item.approved => Verdict::Ask(None),
                v => v,
            };
            if self.lock().void(&item) {
                self.finish(item, Reply::refused("not_allowed", "This client isn't allowed to do that."), None);
                continue;
            }
            match verdict {
                Verdict::Refuse(r) => {
                    self.refuse(item, r);
                    continue;
                }
                // The yes was to what the person saw. A dry run changes
                // nothing, so there's nothing to ask.
                Verdict::Ask(detail) if !item.call.dry_run && !(item.approved && item.detail == detail) => {
                    let mut i = self.lock();
                    let void = i.void(&item);
                    if !void && i.asks.iter().filter(|a| a.call.client == item.call.client).count() < MAX_ASKS_PER_CLIENT {
                        i.next += 1;
                        item.ask = i.next;
                        item.asked = Instant::now();
                        item.approved = false;
                        item.detail = detail;
                        i.running.retain(|r| r.0 != item.id);
                        i.asks.push(item);
                        unanswered.on = false;
                        drop(i);
                        self.changed.notify_all();
                        continue;
                    }
                    drop(i);
                    let why = if void { ("not_allowed", "This client isn't allowed to do that.") } else { ("too_many_questions", "The user already has questions from you to answer.") };
                    self.finish(item, Reply::refused(why.0, why.1), None);
                    continue;
                }
                _ => {}
            }
            let call = item.call.clone();
            // Before it runs: a quick worker may be done before `run` returns.
            self.lock().with_app.insert(call.id, item);
            let ran = if call.command == "state" { Ok(Ran::Done(host.state())) } else { host.run(&call) };
            match ran {
                Ok(Ran::Later) => unanswered.on = false,
                Ok(Ran::Done(v)) => drop(self.complete(call.id, Ok(v))),
                Err(r) => drop(self.complete(call.id, Err(r))),
            }
        }
    }

    /// How a call ended that `run` answered with [`Ran::Later`]; from any
    /// thread. False if nothing was waiting for it.
    pub fn complete(&self, id: u64, how: Result<Value, Refusal>) -> bool {
        let Some(item) = self.lock().with_app.remove(&id) else { return false };
        match how {
            Ok(v) => self.finish(item, Reply::Done(v), None),
            Err(r) => self.refuse(item, r),
        }
        true
    }

    /// Like [`Surface::complete`], as something for the worker to hold: if it
    /// ends without an answer, the client is told that it failed.
    pub fn finisher(self: &Arc<Self>, id: u64) -> Finisher {
        Finisher { surface: self.clone(), id }
    }

    fn refuse(&self, item: Item, r: Refusal) {
        self.finish(item, Reply::refused(r.code, r.agent_text), r.user_detail);
    }

    fn finish(&self, item: Item, reply: Reply, user_detail: Option<String>) {
        let _unanswered = Unanswered { surface: self, id: item.id, on: true };
        if user_detail.is_some() || (item.level > Level::Read && !item.call.dry_run) {
            let outcome = match &reply {
                Reply::Refused { code, .. } => code,
                _ => "done",
            };
            self.write_down(&item.call.client, &item.call.command, Value::Object(item.call.args.clone()), outcome, user_detail);
        }
        let reply = match reply {
            Reply::Done(v) => Reply::Done((self.redact)(v, Leaving::Answer { client: &item.call.client, command: &item.call.command })),
            r => r,
        };
        self.settle(item, reply);
    }

    fn settle(&self, item: Item, reply: Reply) {
        let mut i = self.lock();
        let void = i.void(&item);
        let (id, client) = (item.id, item.call.client);
        i.running.retain(|r| r.0 != id);
        i.with_app.remove(&id);
        i.results.retain(|_, r| r.at.elapsed() < KEEP_RESULTS);
        // Each client has its own room, so none can push out another's. What
        // was already read goes first.
        if i.results.values().filter(|r| r.client == client).count() >= MAX_RESULTS_PER_CLIENT {
            if let Some(old) = i.results.iter().filter(|r| r.1.client == client).min_by_key(|r| (!r.1.read, r.1.at)).map(|r| *r.0) {
                i.results.remove(&old);
            }
        }
        // A dropped client's answers aren't kept: its name may be another's now.
        if !void {
            i.results.insert(id, Kept { client, reply, at: Instant::now(), read: false });
        }
        drop(i);
        self.changed.notify_all();
    }

    /// Forget a client's answers, and refuse what it still has waiting: it
    /// isn't allowed any more, or its name now belongs to another one. The
    /// server does this for clients that are gone from its list.
    pub fn drop_client(&self, name: &str) {
        let items: Vec<Item> = {
            let mut i = self.lock();
            i.results.retain(|_, r| r.client != name);
            let last = i.next;
            i.dropped.insert(name.into(), last);
            let (mut gone, asks): (Vec<Item>, Vec<Item>) = std::mem::take(&mut i.asks).into_iter().partition(|a| a.call.client == name);
            i.asks = asks;
            let (queued, queue): (Vec<Item>, Vec<Item>) = std::mem::take(&mut i.queue).into_iter().partition(|a| a.call.client == name);
            i.queue = queue.into();
            gone.extend(queued);
            i.running.extend(gone.iter().map(|a| (a.id, a.call.client.clone())));
            gone
        };
        for item in items {
            self.finish(item, Reply::refused("not_allowed", "This client isn't allowed to do that."), None);
        }
        // Its questions may be on screen.
        (self.wake)();
        self.changed.notify_all();
    }

    fn expire(&self) {
        let old = {
            let mut i = self.lock();
            let (old, keep): (Vec<Item>, Vec<Item>) = std::mem::take(&mut i.asks).into_iter().partition(|a| a.asked.elapsed() > ASK_LASTS);
            i.asks = keep;
            i.running.extend(old.iter().map(|a| (a.id, a.call.client.clone())));
            old
        };
        for item in old {
            self.finish(item, Reply::refused("expired", "The user didn't answer in time."), None);
        }
    }

    /// The questions to show, oldest first. The app draws them.
    pub fn asks(&self) -> Vec<Ask> {
        let describe = |name: &str| self.manifest.commands.iter().find(|c| c.name == name).map(|c| c.description.clone()).unwrap_or_default();
        self.lock().asks.iter().map(|a| Ask { id: a.ask, call: a.call.clone(), level: a.level, description: describe(&a.call.command), detail: a.detail.clone(), asked: a.asked }).collect()
    }

    /// The person's answer. Only the app can give it: no command, endpoint or
    /// tool leads here. False if the question was no longer open.
    pub fn answer(&self, id: u64, yes: bool) -> bool {
        let item = {
            let mut i = self.lock();
            let Some(at) = i.asks.iter().position(|a| a.ask == id && a.asked.elapsed() <= ASK_LASTS) else { return false };
            let mut item = i.asks.remove(at);
            if yes {
                item.approved = true;
                i.queue.push_back(item);
                None
            } else {
                i.running.push((item.id, item.call.client.clone()));
                Some(item)
            }
        };
        match item {
            Some(item) => self.finish(item, Reply::refused("declined", "The user said no."), None),
            None => (self.wake)(),
        }
        true
    }

    /// Tell whoever is listening that something happened.
    pub fn emit(&self, name: &str, data: Value) {
        debug_assert!(self.manifest.events.iter().any(|e| e.name == name), "event {name:?} isn't declared");
        let data = (self.redact)(data, Leaving::Event { name });
        let mut i = self.lock();
        i.event_seq += 1;
        let seq = i.event_seq;
        i.events.push_back((seq, name.into(), data));
        if i.events.len() > MAX_EVENTS {
            i.events.pop_front();
        }
        drop(i);
        self.changed.notify_all();
    }

    /// Events after `since` (none = from now on), waiting up to `wait` for the
    /// first. Pass `next` back as `since`. `missed`: some are gone, or `since`
    /// is from before the app restarted; read the state again.
    pub fn events(&self, since: Option<u64>, wait: Duration) -> Value {
        let until = Instant::now() + wait.min(MAX_WAIT);
        let mut i = self.lock();
        let since = since.unwrap_or(i.event_seq);
        // A number this run never gave out.
        let other_run = since < i.event_first || since > i.event_seq;
        let since = if other_run { i.event_first } else { since };
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if other_run || i.event_seq > since || left.is_zero() {
                let events: Vec<Value> = i.events.iter().filter(|e| e.0 > since).map(|(s, n, d)| json!({"seq": s, "event": n, "data": d})).collect();
                let missed = other_run || i.events.front().is_some_and(|e| e.0 > since + 1);
                return json!({"events": events, "next": i.event_seq, "missed": missed});
            }
            i = self.changed.wait_timeout(i, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Write down something the person did, so the log tells the whole story.
    pub fn user_did(&self, command: &str, args: Value) {
        self.write_down("user", command, args, "done", None);
    }

    fn write_down(&self, actor: &str, command: &str, args: Value, outcome: &str, user_detail: Option<String>) {
        // Redacted first: a secret cut short might not be recognised.
        let args = shorten((self.redact)(args, Leaving::Change { command }));
        self.log_line(actor, command, args, outcome, user_detail);
    }

    fn log_line(&self, actor: &str, command: &str, args: Value, outcome: &str, user_detail: Option<String>) {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut i = self.lock();
        // A client that keeps being refused can't push out what happened.
        if !matches!(outcome, "done" | "declined" | "expired" | "failed") {
            if let Some(e) = i.log.iter_mut().rev().take(50).find(|e| e.actor == actor && e.command == command && e.outcome == outcome) {
                (e.args, e.time, e.user_detail) = (args, time, user_detail);
                e.times += 1;
                return;
            }
        }
        i.log_seq += 1;
        let e = Entry { seq: i.log_seq, time, actor: actor.into(), command: command.into(), args, outcome: outcome.into(), times: 1, user_detail };
        // Under the lock, so lines stay whole and in order.
        if let Some(p) = &self.log_file {
            let mut o = std::fs::OpenOptions::new();
            o.create(true).append(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            if let Ok(mut f) = o.open(p) {
                let _ = writeln!(f, "{}", serde_json::to_string(&e).unwrap_or_default());
            }
        }
        i.log.push_back(e);
        if i.log.len() > MAX_LOG {
            i.log.pop_front();
        }
    }

    pub fn log(&self) -> Vec<Entry> {
        self.lock().log.iter().cloned().collect()
    }

    fn changes(&self, limit: usize) -> Value {
        json!(self.lock().log.iter().rev().take(limit).collect::<Vec<_>>())
    }
}

/// A slow call's answer, still to come: see [`Surface::finisher`].
pub struct Finisher {
    surface: Arc<Surface>,
    id: u64,
}

impl Finisher {
    /// False if nothing was waiting for it.
    pub fn complete(self, how: Result<Value, Refusal>) -> bool {
        self.surface.complete(self.id, how)
    }
}

impl Drop for Finisher {
    fn drop(&mut self) {
        // Does nothing if it was completed.
        self.surface.complete(self.id, Err(BROKE));
    }
}

const BROKE: Refusal = Refusal::new("failed", "Something went wrong in the app. It may have been done in part: look at the state first.");

/// Gives a call that nobody answered an answer: the app's code panicked, and
/// the client shouldn't wait for ever.
struct Unanswered<'a> {
    surface: &'a Surface,
    id: u64,
    on: bool,
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        if !self.on {
            return;
        }
        let (client, item) = {
            let mut i = self.surface.lock();
            let Some(client) = i.running.iter().find(|r| r.0 == self.id).map(|r| r.1.clone()) else { return };
            (client, i.with_app.remove(&self.id))
        };
        let call = Call { id: self.id, client, command: String::new(), args: Map::new(), dry_run: true };
        let item = item.unwrap_or(Item { id: self.id, call, level: Level::Read, approved: false, ask: 0, asked: Instant::now(), detail: None });
        if item.level > Level::Read && !item.call.dry_run {
            // Without its arguments: the hook that clears them may be what broke.
            self.surface.log_line(&item.call.client, &item.call.command, Value::Null, BROKE.code, None);
        }
        self.surface.settle(item, Reply::refused(BROKE.code, BROKE.agent_text));
    }
}

/// Keep a log line readable, and small.
fn shorten(v: Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > 300 => json!(s.chars().take(300).chain(['…']).collect::<String>()),
        Value::Array(l) => {
            let more = l.len().saturating_sub(20);
            let mut l: Vec<Value> = l.into_iter().take(20).map(shorten).collect();
            if more > 0 {
                l.push(json!(format!("… and {more} more")));
            }
            Value::Array(l)
        }
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, shorten(v))).collect()),
        v => v,
    }
}

/// Anything the MCP server and the command line can talk to: the app in this
/// process ([`Session`]) or a running one ([`crate::remote::Remote`]).
pub trait Dispatch: Send + Sync {
    fn manifest(&self) -> Result<Manifest, String>;
    fn call(&self, command: &str, args: Map<String, Value>, dry_run: bool, wait: Duration) -> Result<Reply, String>;
    fn result(&self, ticket: u64, wait: Duration) -> Result<Reply, String>;
    fn events(&self, since: Option<u64>, wait: Duration) -> Result<Value, String>;
}

/// One client talking to a surface in the same process: for an app that has
/// its own MCP server to mount this on.
#[derive(Clone)]
pub struct Session {
    pub surface: Arc<Surface>,
    pub client: Client,
}

impl Dispatch for Session {
    fn manifest(&self) -> Result<Manifest, String> {
        Ok(self.surface.manifest.clone())
    }
    fn call(&self, command: &str, args: Map<String, Value>, dry_run: bool, wait: Duration) -> Result<Reply, String> {
        Ok(self.surface.call(&self.client, command, args, dry_run, wait))
    }
    fn result(&self, ticket: u64, wait: Duration) -> Result<Reply, String> {
        Ok(self.surface.result(&self.client, ticket, wait))
    }
    fn events(&self, since: Option<u64>, wait: Duration) -> Result<Value, String> {
        Ok(self.surface.events(since, wait))
    }
}
