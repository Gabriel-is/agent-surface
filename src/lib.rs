//! Let people and AI agents drive the same native app through one list of
//! commands.
//!
//! The app describes its [`Command`]s once and implements [`Host`]. From that
//! list come a local HTTP API ([`http`]), an MCP server ([`mcp`]) and a
//! command line ([`cli`]). The rules are the same on each of them:
//!
//! - Commands run on the app's own thread, when it calls [`Surface::poll`].
//! - Every command has a [`Level`]. A destructive one always waits for a
//!   person to answer in the app; nothing over the API can answer.
//! - What an agent reads passes the app's redaction hook first.
//! - Every change is written down with who made it.
//!
//! There's no async runtime, and nothing here draws anything.

pub mod cli;
pub mod command;
pub mod conform;
pub mod http;
pub mod layout;
pub mod mcp;
pub mod remote;
pub mod surface;
pub mod watch;

pub use command::{Arg, Command, Kind, Level, Undo};
pub use surface::{Ask, Call, Client, Dispatch, Finisher, Host, Leaving, Manifest, Ran, Refusal, Reply, Session, Surface, Verdict};
