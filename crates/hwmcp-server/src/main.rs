//! `hardware-mcp`: an MCP server for test and measurement instruments.
//!
//! This binary is a thin adapter: all behavior lives in the library crates
//! behind `SessionManager`, so other frontends can reuse it.

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use hwmcp_driver::Registry;
use hwmcp_session::{Policy, RawPolicy, SessionManager};
use rmcp::ServiceExt;

mod mcp;

#[derive(Parser)]
#[command(
    name = "hardware-mcp",
    version,
    about = "Give AI models hands on the lab bench."
)]
struct Cli {
    /// Directory with additional driver descriptors (*.toml). They override built-in drivers with the same id.
    #[arg(long, global = true, value_name = "DIR")]
    drivers: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server on stdio.
    Serve {
        /// Pre-connect simulated instruments, for example `--sim dmm,scope`.
        #[arg(long, value_delimiter = ',', value_name = "MODEL")]
        sim: Vec<String>,
        /// What the `raw` tool may send to instruments.
        #[arg(long, value_enum, default_value_t = RawArg::Deny, value_name = "MODE")]
        allow_raw: RawArg,
        /// Allow commands that energize or switch hardware (output enable, source levels, relays).
        #[arg(long)]
        allow_actuate: bool,
        /// Where waveform captures and screenshots are saved. Defaults to a `hardware-mcp` folder
        /// in the system's temporary directory.
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
    },
    /// List the drivers in the library.
    Drivers,
}

#[derive(Clone, Copy, ValueEnum)]
enum RawArg {
    /// No raw access.
    Deny,
    /// Queries only (commands ending in '?').
    Queries,
    /// Queries and writes. The server cannot check what a raw write does.
    All,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("hardware-mcp: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let mut registry = Registry::builtin()?;
    if let Some(dir) = &cli.drivers {
        let count = registry.load_dir(dir)?;
        eprintln!("hardware-mcp: loaded {count} driver(s) from {}", dir.display());
    }

    match cli.command {
        Command::Drivers => {
            for d in registry.drivers() {
                let classes: Vec<_> = d
                    .classes
                    .iter()
                    .map(|c| format!("{c:?}").to_lowercase())
                    .collect();
                println!(
                    "{:<22} {:<10} {:<14} {}",
                    d.id,
                    format!("{:?}", d.status).to_lowercase(),
                    classes.join(","),
                    d.name
                );
            }
        }
        Command::Serve {
            sim,
            allow_raw,
            allow_actuate,
            data_dir,
        } => {
            let raw = match allow_raw {
                RawArg::Deny => RawPolicy::Deny,
                RawArg::Queries => RawPolicy::Queries,
                RawArg::All => RawPolicy::All,
            };
            let manager = Arc::new(SessionManager::new(
                registry,
                Policy {
                    raw,
                    actuate: allow_actuate,
                },
            ));
            for model in &sim {
                let info = manager.connect(&format!("sim://{model}"), None).await?;
                eprintln!("hardware-mcp: simulated device {:?} ready", info.alias);
            }
            // stdout carries the protocol; anything human-readable goes to stderr.
            let data_dir = data_dir.unwrap_or_else(|| std::env::temp_dir().join("hardware-mcp"));
            let service = mcp::Server::new(manager, data_dir)
                .serve(rmcp::transport::stdio())
                .await?;
            service.waiting().await?;
        }
    }
    Ok(())
}
