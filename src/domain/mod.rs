//! The domain: what a check is and how its status changes, with no database,
//! HTTP or background task in sight.
//!
//! - `model`: the core types (checks, statuses, pings, flips).
//! - `schedule`: the schedule math (when the next ping is due, when a check
//!   goes down).
//! - `state`: the status transitions and the in-memory `Registry` that holds
//!   every check, which the hot path reads and updates.
//!
//! The rest of the crate builds on these; they depend on nothing above them.
//!
//! Rust concepts shown here:
//! - A directory module: `domain/mod.rs` declares its children with `pub mod`,
//!   and callers reach them by path (`crate::domain::state::Registry`).

pub mod model;
pub mod schedule;
pub mod state;
