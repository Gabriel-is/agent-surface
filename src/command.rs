//! What an app can do, as data.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// How much a command can do, and so who may run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Changes nothing.
    Read,
    /// Changes something that's easy to put back.
    Change,
    /// Can lose something. A person confirms each one in the app.
    Destructive,
    /// Listed, so an agent can tell the person about it, but always refused.
    UserOnly,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Bool,
    Int { min: i64, max: i64 },
    Number { min: f64, max: f64 },
    /// At most `max` characters.
    Text { max: usize },
    Choice { of: Vec<String> },
    /// A list of texts: at most `items`, each at most `max` characters.
    Texts { items: usize, max: usize },
}

impl Kind {
    pub fn choice(of: &[&str]) -> Kind {
        Kind::Choice { of: of.iter().map(|s| s.to_string()).collect() }
    }

    fn accepts(&self, v: &Value) -> bool {
        let text = |v: &Value, max: usize| v.as_str().is_some_and(|s| s.chars().count() <= max);
        match self {
            Kind::Bool => v.is_boolean(),
            Kind::Int { min, max } => v.as_i64().is_some_and(|n| n >= *min && n <= *max),
            Kind::Number { min, max } => v.as_f64().is_some_and(|n| n >= *min && n <= *max),
            Kind::Text { max } => text(v, *max),
            Kind::Choice { of } => v.as_str().is_some_and(|s| of.iter().any(|o| o == s)),
            Kind::Texts { items, max } => v.as_array().is_some_and(|a| a.len() <= *items && a.iter().all(|v| text(v, *max))),
        }
    }

    /// What to send, in words.
    pub fn expects(&self) -> String {
        match self {
            Kind::Bool => "true or false".into(),
            Kind::Int { min, max } => format!("a whole number from {min} to {max}"),
            Kind::Number { min, max } => format!("a number from {min} to {max}"),
            Kind::Text { max } => format!("text, up to {max} characters"),
            Kind::Choice { of } => format!("one of: {}", of.join(", ")),
            Kind::Texts { items, max } => format!("a list of up to {items} texts, each up to {max} characters"),
        }
    }

    /// The same as a JSON Schema.
    pub fn schema(&self) -> Value {
        use serde_json::json;
        match self {
            Kind::Bool => json!({"type": "boolean"}),
            Kind::Int { min, max } => json!({"type": "integer", "minimum": min, "maximum": max}),
            Kind::Number { min, max } => json!({"type": "number", "minimum": min, "maximum": max}),
            Kind::Text { max } => json!({"type": "string", "maxLength": max}),
            Kind::Choice { of } => json!({"type": "string", "enum": of}),
            Kind::Texts { items, max } => json!({"type": "array", "maxItems": items, "items": {"type": "string", "maxLength": max}}),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arg {
    pub name: String,
    pub description: String,
    pub kind: Kind,
    pub required: bool,
}

/// Whether a change can be undone. A command that changes something has to
/// say (see [`crate::conform`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Undo {
    Yes,
    /// It can't, and why (or how to put it back by hand).
    No(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub level: Level,
    pub args: Vec<Arg>,
    /// `dry_run` is understood: the host says what would happen, and does nothing.
    pub dry_run: bool,
    pub undo: Option<Undo>,
}

impl Command {
    pub fn new(name: &str, level: Level, description: &str) -> Command {
        Command { name: name.into(), description: description.into(), level, args: Vec::new(), dry_run: false, undo: None }
    }

    /// An argument that has to be there.
    pub fn arg(self, name: &str, kind: Kind, description: &str) -> Command {
        self.push(name, kind, description, true)
    }

    /// An argument that can be left out.
    pub fn opt(self, name: &str, kind: Kind, description: &str) -> Command {
        self.push(name, kind, description, false)
    }

    fn push(mut self, name: &str, kind: Kind, description: &str, required: bool) -> Command {
        self.args.push(Arg { name: name.into(), description: description.into(), kind, required });
        self
    }

    pub fn dry_run(mut self) -> Command {
        self.dry_run = true;
        self
    }

    pub fn undoable(mut self) -> Command {
        self.undo = Some(Undo::Yes);
        self
    }

    pub fn no_undo(mut self, why: &str) -> Command {
        self.undo = Some(Undo::No(why.into()));
        self
    }

    /// Every argument known, present when required, and of its kind. The
    /// message never repeats what was sent.
    pub fn check(&self, args: &Map<String, Value>) -> Result<(), String> {
        if args.keys().any(|k| !self.args.iter().any(|a| a.name == *k)) {
            let known: Vec<&str> = self.args.iter().map(|a| a.name.as_str()).collect();
            return Err(if known.is_empty() { format!("{} takes no arguments", self.name) } else { format!("{} takes only: {}", self.name, known.join(", ")) });
        }
        for a in &self.args {
            match args.get(&a.name) {
                None if a.required => return Err(format!("{} is missing: {}", a.name, a.kind.expects())),
                Some(v) if !a.kind.accepts(v) => return Err(format!("{} must be {}", a.name, a.kind.expects())),
                _ => {}
            }
        }
        Ok(())
    }
}
