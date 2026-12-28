//! The smallest app: a number people and agents can change.
//!
//! ```text
//! cargo run --example counter                     the app
//! cargo run --example counter -- do add by=2      from another terminal
//! cargo run --example counter -- do reset         then answer y in the app
//! cargo run --example counter -- --mcp            an MCP server for an agent
//! ```

use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use agent_surface::http::{Clients, Server};
use agent_surface::remote::Remote;
use agent_surface::{cli, mcp, Call, Command, Host, Kind, Level, Ran, Refusal, Surface};
use serde_json::{json, Value};

struct Counter {
    n: i64,
    before: Vec<i64>,
}

impl Host for Counter {
    fn state(&mut self) -> Value {
        json!({"count": self.n})
    }

    fn run(&mut self, c: &Call) -> Result<Ran, Refusal> {
        let new = match c.command.as_str() {
            "add" => self.n + c.int("by").unwrap_or(1),
            "reset" if c.dry_run => return Ok(json!({"would_lose": self.n}).into()),
            "reset" => 0,
            "undo" => {
                self.n = self.before.pop().ok_or(Refusal::new("nothing_to_undo", "Nothing to undo."))?;
                return Ok(json!(self.n).into());
            }
            _ => return Err(Refusal::new("unknown_command", "There is no such command.")),
        };
        self.before.push(self.n);
        self.n = new;
        Ok(json!(self.n).into())
    }
}

fn commands() -> Vec<Command> {
    vec![
        Command::new("add", Level::Change, "Add to the count.").opt("by", Kind::Int { min: -100, max: 100 }, "How much; 1 if left out.").undoable(),
        Command::new("reset", Level::Destructive, "Set the count back to zero.").dry_run().undoable(),
        Command::new("undo", Level::Change, "Take back the last change.").no_undo("change it again instead"),
    ]
}

fn main() {
    // Private to the user: it holds the tokens.
    let dir = std::env::home_dir().expect("no home folder").join(".agent-surface-counter");
    let words: Vec<String> = std::env::args().skip(1).collect();
    if words.first().is_some_and(|w| w == "--mcp") {
        return mcp::serve(Arc::new(Remote::new(&dir, "example")), "counter", "0.1", std::io::stdin().lock(), std::io::stdout());
    }
    if !words.is_empty() {
        std::process::exit(cli::run(&Remote::new(&dir, "example"), &words, &mut std::io::stdout()));
    }

    let (tx, rx) = mpsc::channel::<Option<String>>();
    let wake = Mutex::new(tx.clone());
    let surface = Surface::builder("counter", "0.1", "A number that can be changed.")
        .commands(commands())
        .wake(move || {
            let _ = wake.lock().unwrap().send(None);
        })
        .build();
    let mut clients = Clients::load(&dir).expect("clients.json can't be read");
    clients.allow("example", Level::Destructive).expect("the folder can't be written");
    let _server = Server::start(surface.clone(), &dir).expect("the server can't start");
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let _ = tx.send(Some(line));
        }
    });

    println!("Running. Try: cargo run --example counter -- do add by=2");
    let mut app = Counter { n: 0, before: Vec::new() };
    let (mut shown, mut asked) = (-1, 0);
    loop {
        let line = rx.recv_timeout(Duration::from_secs(1)).ok().flatten();
        // The app's own question, answered by whoever sits at the app.
        if let (Some(l), Some(a)) = (line, surface.asks().iter().find(|a| a.id == asked)) {
            surface.answer(a.id, l.trim() == "y");
        }
        surface.poll(&mut app);
        if let Some(a) = surface.asks().first().filter(|a| a.id != asked) {
            println!("{} wants: {} Allow? y/n", a.call.client, a.description);
            asked = a.id;
        }
        if app.n != shown {
            println!("count: {}", app.n);
            shown = app.n;
        }
    }
}
