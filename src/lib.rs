//! Usine Rust v2, R1-2 slice.
//!
//! The library owns the durable Repository/Task facts, the single-writer lease,
//! and one isolated Implementer activation. The binary is a thin CLI over the
//! same functions.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod activation;
pub mod cli;
pub mod db;
pub mod environment;
pub mod error;
pub mod herdr;
pub mod model;
pub mod store;
pub mod workspace;
