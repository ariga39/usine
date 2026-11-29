//! Usine Rust v3 T2: one daemon, thin CLI, and ephemeral sandbox activations.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod cli;
mod daemon;
mod error;
mod git;
mod runner;
mod sandbox;
mod store;

use std::process::ExitCode;

use clap::Parser;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    cli::run(cli::Cli::parse()).await
}
