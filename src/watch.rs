//! A TOML file the app, the person and an agent can all change: edits show up
//! while the app runs, and a broken one never replaces what works.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// How often the file is looked at.
const EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    None,
    /// The file changed and was read: use `value`.
    Loaded,
    /// The file changed but can't be used (why, for the person): `value` is
    /// still the last good one, and the file is left alone.
    Broken(String),
}

pub struct Watched<T> {
    path: PathBuf,
    pub value: T,
    text: Option<String>,
    looked: Instant,
}

impl<T: Serialize + DeserializeOwned> Watched<T> {
    /// Read `path`, or start from `default` when there's no file.
    pub fn open(path: &Path, default: T) -> (Watched<T>, Change) {
        let mut w = Watched { path: path.into(), value: default, text: None, looked: Instant::now() };
        let c = w.look();
        (w, c)
    }

    /// Look for changes; cheap enough to call every frame.
    pub fn poll(&mut self) -> Change {
        if self.looked.elapsed() < EVERY {
            return Change::None;
        }
        self.look()
    }

    pub fn look(&mut self) -> Change {
        self.looked = Instant::now();
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            // Missing (an editor may be saving it right now): keep what we have.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Change::None,
            Err(e) => return Change::Broken(e.to_string()),
        };
        if self.text.as_ref() == Some(&text) {
            return Change::None;
        }
        let r = toml::from_str(&text);
        self.text = Some(text);
        match r {
            Ok(v) => {
                self.value = v;
                Change::Loaded
            }
            Err(e) => Change::Broken(e.to_string()),
        }
    }

    /// Write `value` to the file. Comments in it are lost. Refused when the
    /// file changed since it was last read, so nobody's edit is overwritten:
    /// `look`, then try again.
    pub fn save(&mut self) -> Result<(), String> {
        let text = toml::to_string_pretty(&self.value).map_err(|e| e.to_string())?;
        match std::fs::read_to_string(&self.path) {
            Ok(now) if self.text.as_ref() != Some(&now) => return Err("the file was changed meanwhile".into()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        crate::http::write_private(&self.path, text.as_bytes()).map_err(|e| e.to_string())?;
        self.text = Some(text);
        Ok(())
    }
}
