//! Checks an app runs in its own tests, so no command ships half-described:
//!
//! ```ignore
//! assert_eq!(agent_surface::conform::check(surface.manifest()), Vec::<String>::new());
//! ```

use crate::command::{Kind, Level};
use crate::surface::Manifest;

/// Everything missing or odd in a manifest, in words. Empty is good.
pub fn check(m: &Manifest) -> Vec<String> {
    let mut out = Vec::new();
    let name_ok = |s: &str| !s.is_empty() && s.len() <= 48 && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if m.about.trim().is_empty() {
        out.push("the app has no description".into());
    }
    for c in &m.commands {
        let n = &c.name;
        if !name_ok(n) || crate::mcp::TOOLS.contains(&n.as_str()) {
            out.push(format!("{n:?}: use a short lower_case name that isn't one of the built-in tools"));
        }
        if c.description.trim().len() < 10 {
            out.push(format!("{n}: needs a description"));
        }
        if matches!(c.level, Level::Change | Level::Destructive) && c.undo.is_none() {
            out.push(format!("{n}: say if it can be undone (undoable or no_undo)"));
        }
        if c.level == Level::Destructive && !c.dry_run {
            out.push(format!("{n}: a destructive command needs a dry run"));
        }
        for a in &c.args {
            if !name_ok(&a.name) || a.name == "dry_run" {
                out.push(format!("{n}.{}: use a short lower_case name other than dry_run", a.name));
            }
            if a.description.trim().is_empty() {
                out.push(format!("{n}.{}: needs a description", a.name));
            }
            if c.args.iter().filter(|b| b.name == a.name).count() > 1 {
                out.push(format!("{n}.{}: is there twice", a.name));
            }
            if matches!(&a.kind, Kind::Choice { of } if of.is_empty()) {
                out.push(format!("{n}.{}: has no choices", a.name));
            }
        }
    }
    for e in &m.events {
        if !name_ok(&e.name) || e.description.trim().is_empty() {
            out.push(format!("event {:?}: needs a lower_case name and a description", e.name));
        }
    }
    out
}
