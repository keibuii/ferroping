//! The background tasks that `app.rs` spawns next to the HTTP server.
//!
//! - `writer`: the only code that writes pings, flips and runtime state to
//!   SQLite, in batches.
//! - `scheduler`: turns "no ping arrived in time" into a `down` flip.
//! - `retention`: trims old flips and outbox rows (the writer trims pings).
//!
//! The alert dispatcher is a background task too, but it lives with the rest
//! of the alert code in `notify`.
//!
//! Rust concepts shown here:
//! - A directory module that only groups its children: no code of its own,
//!   just `pub mod` lines.

pub mod retention;
pub mod scheduler;
pub mod writer;
