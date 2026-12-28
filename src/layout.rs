//! Where an app's panels are, as data: the person drags them, an agent moves
//! them by name, and the file can be edited by hand. All three go through
//! the same rules.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::command::{Command, Kind, Level};
use crate::surface::{Call, Refusal};

/// A panel the app can draw.
#[derive(Clone, Debug)]
pub struct Panel {
    pub id: String,
    pub description: String,
    /// Where it can go; the first is where it starts.
    pub regions: Vec<String>,
    pub can_hide: bool,
    pub hidden: bool,
    /// Smallest, usual and largest size, if it has one.
    pub size: Option<(f32, f32, f32)>,
}

impl Panel {
    pub fn new(id: &str, description: &str, regions: &[&str]) -> Panel {
        Panel { id: id.into(), description: description.into(), regions: regions.iter().map(|r| r.to_string()).collect(), can_hide: true, hidden: false, size: None }
    }
    pub fn always_shown(mut self) -> Panel {
        self.can_hide = false;
        self
    }
    pub fn starts_hidden(mut self) -> Panel {
        self.hidden = true;
        self
    }
    pub fn sized(mut self, min: f32, usual: f32, max: f32) -> Panel {
        self.size = Some((min, usual, max));
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub panel: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
}

/// Region → its panels in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    #[serde(default)]
    pub regions: BTreeMap<String, Vec<Slot>>,
}

const NO_PANEL: Refusal = Refusal::new("unknown_panel", "There is no such panel; see layout_get.");

impl Layout {
    pub fn new(panels: &[Panel]) -> Layout {
        let mut l = Layout::default();
        l.normalize(panels);
        l
    }

    /// Make any layout usable: panels that don't exist, are there twice or are
    /// in the wrong region go, missing ones come back, sizes stay in range.
    /// The answer says what had to go: after loading a file, tell the person,
    /// since the next save writes the file without it.
    pub fn normalize(&mut self, panels: &[Panel]) -> Vec<String> {
        let mut gone = Vec::new();
        let mut seen = Vec::new();
        for (region, slots) in &mut self.regions {
            slots.retain_mut(|s| {
                let Some(p) = panels.iter().find(|p| p.id == s.panel) else {
                    gone.push(format!("there is no panel {:?}", s.panel));
                    return false;
                };
                if !p.regions.contains(region) || seen.contains(&s.panel) {
                    gone.push(format!("{:?} can't be in {region:?}, or is there twice", s.panel));
                    return false;
                }
                seen.push(s.panel.clone());
                s.hidden &= p.can_hide;
                s.size = fit(p, s.size);
                true
            });
        }
        for p in panels.iter().filter(|p| !seen.contains(&p.id)) {
            if let Some(r) = p.regions.first() {
                self.regions.entry(r.clone()).or_default().push(Slot { panel: p.id.clone(), hidden: p.hidden && p.can_hide, size: fit(p, None) });
            }
        }
        self.regions.retain(|_, s| !s.is_empty());
        gone
    }

    fn at(&self, panel: &str) -> Option<(String, usize)> {
        self.regions.iter().find_map(|(r, s)| s.iter().position(|s| s.panel == panel).map(|i| (r.clone(), i)))
    }

    pub fn slot(&self, panel: &str) -> Option<&Slot> {
        self.regions.values().flatten().find(|s| s.panel == panel)
    }

    /// The panels to draw in a region, in order.
    pub fn shown(&self, region: &str) -> Vec<&Slot> {
        self.regions.get(region).into_iter().flatten().filter(|s| !s.hidden).collect()
    }

    /// Put a panel in `region` before the one now at `place`, counting only
    /// panels that show and not itself; past the end is last.
    pub fn move_to(&mut self, panels: &[Panel], panel: &str, region: &str, place: usize) -> Result<(), Refusal> {
        let p = panels.iter().find(|p| p.id == panel).ok_or(NO_PANEL)?;
        if !p.regions.iter().any(|r| r == region) {
            return Err(Refusal::new("wrong_region", "This panel can't go there; see layout_get."));
        }
        let (from, i) = self.at(panel).ok_or(NO_PANEL)?;
        let slot = self.regions.get_mut(&from).ok_or(NO_PANEL)?.remove(i);
        let to = self.regions.entry(region.into()).or_default();
        let place = to.iter().enumerate().filter(|(_, s)| !s.hidden).nth(place).map_or(to.len(), |(i, _)| i);
        to.insert(place, slot);
        self.regions.retain(|_, s| !s.is_empty());
        Ok(())
    }

    pub fn set_hidden(&mut self, panels: &[Panel], panel: &str, hidden: bool) -> Result<(), Refusal> {
        let p = panels.iter().find(|p| p.id == panel).ok_or(NO_PANEL)?;
        if hidden && !p.can_hide {
            return Err(Refusal::new("always_shown", "This panel can't be hidden."));
        }
        self.slot_mut(panel)?.hidden = hidden;
        Ok(())
    }

    pub fn resize(&mut self, panels: &[Panel], panel: &str, size: f32) -> Result<(), Refusal> {
        let p = panels.iter().find(|p| p.id == panel).ok_or(NO_PANEL)?;
        if p.size.is_none() {
            return Err(Refusal::new("no_size", "This panel has no size of its own."));
        }
        self.slot_mut(panel)?.size = fit(p, Some(size));
        Ok(())
    }

    fn slot_mut(&mut self, panel: &str) -> Result<&mut Slot, Refusal> {
        self.regions.values_mut().flatten().find(|s| s.panel == panel).ok_or(NO_PANEL)
    }

    /// Run one of [`commands`]; `None` if it isn't one. Undo is the host's:
    /// keep a copy of the layout from before.
    pub fn run(&mut self, panels: &[Panel], call: &Call) -> Option<Result<Value, Refusal>> {
        let panel = call.text("panel").unwrap_or_default();
        let r = match call.command.as_str() {
            "layout_get" => Ok(()),
            "layout_move" => self.move_to(panels, panel, call.text("region").unwrap_or_default(), call.int("place").map_or(usize::MAX, |n| n.max(0) as usize)),
            "layout_show" => self.set_hidden(panels, panel, !call.flag("shown").unwrap_or(true)),
            "layout_resize" => self.resize(panels, panel, call.number("size").unwrap_or(0.0) as f32),
            "layout_reset" => {
                *self = Layout::new(panels);
                Ok(())
            }
            _ => return None,
        };
        Some(r.map(|_| self.describe(panels)))
    }

    fn describe(&self, panels: &[Panel]) -> Value {
        json!({"regions": self.regions, "panels": panels.iter().map(|p| json!({"id": p.id, "description": p.description, "can_go": p.regions, "can_hide": p.can_hide,
            "size": p.size.map(|(min, usual, max)| json!({"min": min, "usual": usual, "max": max}))})).collect::<Vec<_>>()})
    }
}

fn fit(p: &Panel, size: Option<f32>) -> Option<f32> {
    let (min, usual, max) = p.size?;
    Some(size.filter(|s| s.is_finite()).unwrap_or(usual).max(min).min(max))
}

/// The layout's commands, for [`crate::surface::Builder::commands`]. The host
/// promises to undo them.
pub fn commands(panels: &[Panel]) -> Vec<Command> {
    let ids: Vec<&str> = panels.iter().map(|p| p.id.as_str()).collect();
    let mut regions: Vec<&str> = panels.iter().flat_map(|p| p.regions.iter().map(String::as_str)).collect();
    regions.sort_unstable();
    regions.dedup();
    let panel = || Kind::choice(&ids);
    vec![
        Command::new("layout_get", Level::Read, "Where the app's panels are, and where each one can go."),
        Command::new("layout_move", Level::Change, "Move a panel to another place in the window.").arg("panel", panel(), "Which panel.").arg("region", Kind::choice(&regions), "Where to.").opt("place", Kind::Int { min: 0, max: 100 }, "Its place among the panels showing there, from 0; last if left out.").undoable(),
        Command::new("layout_show", Level::Change, "Show or hide a panel.").arg("panel", panel(), "Which panel.").arg("shown", Kind::Bool, "Whether it shows.").undoable(),
        Command::new("layout_resize", Level::Change, "Set a panel's size.").arg("panel", panel(), "Which panel.").arg("size", Kind::Number { min: 0.0, max: 10_000.0 }, "In the app's own points; kept within the panel's limits.").undoable(),
        Command::new("layout_reset", Level::Change, "Put every panel back where it started.").undoable(),
    ]
}
