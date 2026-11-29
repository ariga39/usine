//! Usine Rust v2, R1-3 slice.
//!
//! The library owns durable Repository/Task facts, the single-writer lease,
//! isolated Implementer activations, host checks, and normal GitHub delivery
//! with trusted native review decisions. The binary is a thin CLI over the
//! same functions.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod activation;
pub mod cli;
pub mod db;
pub mod delivery;
pub mod environment;
pub mod error;
pub mod forge;
pub mod herdr;
pub mod http;
pub mod model;
pub mod orchestrator;
pub mod store;
pub mod workspace;
