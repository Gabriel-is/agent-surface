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
    bytes: Option<Vec<u8>>,
    /// What's wrong with the text in `bytes`.
    broken: Option<String>,
    /// Why the last look couldn't read the file: that passes by itself.
    unreadable: Option<String>,
    looked: Instant,
}

impl<T: Serialize + DeserializeOwned> Watched<T> {
    /// Read `path`, or start from `default` when there's no file.
    pub fn open(path: &Path, default: T) -> (Watched<T>, Change) {
        let mut w = Watched { path: path.into(), value: default, bytes: None, broken: None, unreadable: None, looked: Instant::now() };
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
        let bytes = match std::fs::read(&self.path) {
            Ok(t) => t,
            // Missing (an editor may be saving it right now): keep what we have.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Change::None,
            // Another program has it open, most likely. Said once.
            Err(e) => {
                let why = Some(e.to_string());
                return if self.unreadable == why { Change::None } else { self.unreadable = why; Change::Broken(e.to_string()) };
            }
        };
        self.unreadable = None;
        if self.bytes.as_ref() == Some(&bytes) {
            return Change::None;
        }
        // An empty file is more likely one that's still being written.
        let r = match std::str::from_utf8(&bytes) {
            Ok(t) if t.trim().is_empty() => Err("the file is empty".to_string()),
            Ok(t) => toml::from_str(t).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        self.bytes = Some(bytes);
        self.broken = None;
        match r {
            Ok(v) => {
                self.value = v;
                Change::Loaded
            }
            Err(e) => {
                self.broken = Some(e.clone());
                Change::Broken(e)
            }
        }
    }

    /// Why the file can't be used right now, if it can't.
    pub fn broken(&self) -> Option<&str> {
        self.broken.as_deref()
    }

    /// Write `value` to the file. Comments in it are lost. Refused when the
    /// file changed since it was last read, or has a mistake in it, so nobody's
    /// edit is overwritten: `look` and try again, or ask the person and
    /// `overwrite`.
    pub fn save(&mut self) -> Result<(), String> {
        match std::fs::read(&self.path) {
            Ok(now) if self.bytes.as_ref() != Some(&now) => return Err("the file was changed meanwhile".into()),
            Ok(_) if self.broken.is_some() => return Err("the file has a mistake in it".into()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        self.overwrite()
    }

    /// Write `value` to the file, whatever is in it.
    pub fn overwrite(&mut self) -> Result<(), String> {
        let text = toml::to_string_pretty(&self.value).map_err(|e| e.to_string())?;
        // Through a link, not over it.
        let path = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        crate::http::write_private(&path, text.as_bytes()).map_err(|e| e.to_string())?;
        self.bytes = Some(text.into_bytes());
        self.broken = None;
        Ok(())
    }
}
