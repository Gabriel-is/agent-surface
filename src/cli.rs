//! The same commands from a terminal:
//!
//! ```text
//! app list
//! app do go_to folder=C:\Videos
//! app do recycle paths=a.txt paths=b.txt --dry-run
//! app events
//! ```

use std::io::Write;

use serde_json::{json, Map, Value};

use crate::command::{Command, Kind, Level};
use crate::surface::{Dispatch, Reply, MAX_WAIT};

/// Between two requests, in case the app answers at once instead of waiting.
const PAUSE: std::time::Duration = std::time::Duration::from_millis(100);
const HELP: &str = "list                         every command\ndo <command> [name=value]    run one; repeat a name for a list; --dry-run to only look\nevents                       print what happens, until stopped";

/// Turn `name=value` words into arguments, by the command's own kinds.
pub fn parse_args(c: &Command, words: &[String]) -> Result<(Map<String, Value>, bool), String> {
    let mut args = Map::new();
    let mut dry = false;
    for w in words {
        if w == "--dry-run" {
            dry = true;
            continue;
        }
        let (k, v) = w.split_once('=').ok_or_else(|| format!("{w:?} isn't name=value"))?;
        let a = c.args.iter().find(|a| a.name == k).ok_or_else(|| format!("{} has no {k:?}", c.name))?;
        let bad = || format!("{k} must be {}", a.kind.expects());
        let v = match &a.kind {
            Kind::Bool => json!(v.parse::<bool>().map_err(|_| bad())?),
            Kind::Int { .. } => json!(v.parse::<i64>().map_err(|_| bad())?),
            Kind::Number { .. } => json!(v.parse::<f64>().map_err(|_| bad())?),
            Kind::Text { .. } | Kind::Choice { .. } => json!(v),
            Kind::Texts { .. } => {
                if let Some(Value::Array(l)) = args.get_mut(k) {
                    l.push(json!(v));
                    continue;
                }
                json!([v])
            }
        };
        if args.insert(k.into(), v).is_some() {
            return Err(format!("{k} is there twice"));
        }
    }
    c.check(&args)?;
    Ok((args, dry))
}

/// Run the words after the program's name; the exit code.
pub fn run(d: &dyn Dispatch, words: &[String], out: &mut dyn Write) -> i32 {
    match go(d, words, out) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            let _ = writeln!(out, "{e}");
            2
        }
    }
}

fn go(d: &dyn Dispatch, words: &[String], out: &mut dyn Write) -> Result<bool, String> {
    let io = |e: std::io::Error| e.to_string();
    match words.first().map(String::as_str) {
        Some("list") => {
            for c in d.manifest()?.commands {
                let mark = match c.level {
                    Level::Read => "",
                    Level::Change => " [changes]",
                    Level::Destructive => " [asks the user]",
                    Level::UserOnly => " [user only]",
                };
                writeln!(out, "{}{mark}  {}", c.name, c.description).map_err(io)?;
                for a in &c.args {
                    writeln!(out, "    {}{}  {} ({})", a.name, if a.required { "" } else { "?" }, a.description, a.kind.expects()).map_err(io)?;
                }
            }
            Ok(true)
        }
        Some("do") => {
            let name = words.get(1).ok_or(HELP)?;
            let m = d.manifest()?;
            let c = m.commands.iter().find(|c| c.name == *name).ok_or("There is no such command; try list.")?;
            let (args, dry) = parse_args(c, &words[2..])?;
            let mut r = d.call(name, args, dry, MAX_WAIT)?;
            while let Reply::Waiting { ticket, .. } = r {
                std::thread::sleep(PAUSE);
                r = d.result(ticket, MAX_WAIT)?;
            }
            let ok = matches!(r, Reply::Done(_));
            writeln!(out, "{}", serde_json::to_string_pretty(&r.to_json()).unwrap_or_default()).map_err(io)?;
            Ok(ok)
        }
        Some("events") => {
            let mut since = None;
            loop {
                let v = d.events(since, MAX_WAIT)?;
                for e in v["events"].as_array().into_iter().flatten() {
                    writeln!(out, "{e}").and_then(|_| out.flush()).map_err(io)?;
                }
                since = v["next"].as_u64();
                std::thread::sleep(PAUSE);
            }
        }
        _ => Err(HELP.into()),
    }
}
