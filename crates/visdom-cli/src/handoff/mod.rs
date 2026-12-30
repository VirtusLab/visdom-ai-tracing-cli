//! Handing a local Claude Code session to a remote Visdom session: what is
//! read from the developer's checkout and Claude Code's files, and the
//! `handoff.tar.gz` bundle the Orchestrator pod restores from.
//!
//! `visdom push` sends a checkout with its transcript; `visdom remote start`
//! sends a checkout alone.

pub mod bundle;
pub mod checkout;
pub mod transcript;
pub mod workdir;
