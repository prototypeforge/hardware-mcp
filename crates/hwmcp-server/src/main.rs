//! `hardware-mcp`: an MCP server for test and measurement instruments.
//!
//! This binary is a thin adapter: all behavior lives in the library crates
//! behind `SessionManager`, so other frontends can reuse it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use hwmcp_driver::Registry;
use hwmcp_session::transcript::Transcript;
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use rmcp::ServiceExt;
use serde::Deserialize;

mod mcp;

/// The operator's configuration file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    policy: Policy,
    /// Instruments to connect when the server starts.
    #[serde(default)]
    connect: Vec<Connect>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Connect {
    address: String,
    alias: Option<String>,
}

impl Config {
    fn load(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let config: Self = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        config
            .policy
            .validate()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(config)
    }
}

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
        /// Configuration file with the safety policy (global defaults, per-device rules, limits)
        /// and instruments to connect at startup.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
        /// What the `raw` tool may send to instruments. Overrides the config file's default
        /// [default: deny].
        #[arg(long, value_enum, value_name = "MODE")]
        allow_raw: Option<RawArg>,
        /// Commands that energize or switch hardware (output enable, source levels, relays):
        /// `--allow-actuate` allows them, `--allow-actuate=confirm` asks the user each time.
        /// Overrides the config file's default [default: deny].
        #[arg(long, value_enum, value_name = "MODE", num_args = 0..=1, require_equals = true, default_missing_value = "allow")]
        allow_actuate: Option<ActuateArg>,
        /// Record every session (all messages exchanged with each instrument) to transcript
        /// files in this directory. Transcripts contain serial numbers.
        #[arg(long, value_name = "DIR")]
        record: Option<PathBuf>,
        /// Where waveform captures and screenshots are saved. Defaults to a `hardware-mcp` folder
        /// in the system's temporary directory.
        #[arg(long, value_name = "DIR")]
        data_dir: Option<PathBuf>,
    },
    /// List the drivers in the library.
    Drivers,
    /// Look for instruments on the local network (mDNS), USB and serial ports.
    Discover {
        /// How long to listen for network announcements, in seconds.
        #[arg(long, default_value_t = 2.0, value_name = "SECONDS")]
        wait: f64,
    },
    /// Replay recorded session transcripts against the driver library, without hardware.
    /// Fails if a driver would now send different messages or reach different results.
    Replay {
        /// Transcript files, or directories to search for `*.session` files.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RawArg {
    /// No raw access.
    Deny,
    /// Queries only (commands ending in '?').
    Queries,
    /// Queries freely; the user is asked to confirm every write.
    Confirm,
    /// Queries and writes. The server cannot check what a raw write does.
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum ActuateArg {
    Deny,
    /// The user is asked to confirm each one.
    Confirm,
    Allow,
}

/// `*.session` files under `path`, in a stable order.
fn transcripts(path: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if path.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() || entry.extension().is_some_and(|e| e == "session") {
                transcripts(&entry, found)?;
            }
        }
    } else {
        // Reading a path that is no file fails here, with the path in the message.
        std::fs::metadata(path)?;
        found.push(path.to_path_buf());
    }
    Ok(())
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
        Command::Discover { wait } => {
            let wait = std::time::Duration::from_secs_f64(wait.clamp(0.1, 60.0));
            let report = hwmcp_discovery::discover(wait).await;
            for found in &report.found {
                let source = format!("{:?}", found.source).to_lowercase();
                println!(
                    "{source:<7} {:<36} {}",
                    found.address.as_deref().unwrap_or("-"),
                    found.description
                );
                if !found.note.is_empty() {
                    println!("        note: {}", found.note);
                }
            }
            if report.found.is_empty() {
                println!("no instruments found (only instruments that announce themselves can be)");
            }
            for problem in &report.problems {
                eprintln!("hardware-mcp: {problem}");
            }
        }
        Command::Replay { paths } => {
            let mut files = Vec::new();
            for path in &paths {
                transcripts(path, &mut files).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            if files.is_empty() {
                return Err("no *.session transcripts found".into());
            }
            let mut failed = 0;
            for file in &files {
                let outcome = match Transcript::load(file) {
                    Ok(transcript) => hwmcp_session::replay(registry.clone(), &transcript).await,
                    Err(e) => Err(e),
                };
                match outcome {
                    Ok(report) if report.differences.is_empty() => println!(
                        "ok      {}  ({}, {} operations, {} messages)",
                        file.display(),
                        report.driver,
                        report.operations,
                        report.messages
                    ),
                    Ok(report) => {
                        failed += 1;
                        println!("FAILED  {}  ({})", file.display(), report.driver);
                        for difference in &report.differences {
                            println!("        {difference}");
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        println!("FAILED  {}\n        {e}", file.display());
                    }
                }
            }
            if failed > 0 {
                return Err(format!("{failed} of {} transcript(s) did not replay", files.len()).into());
            }
        }
        Command::Serve {
            sim,
            config,
            allow_raw,
            allow_actuate,
            record,
            data_dir,
        } => {
            let config = match &config {
                Some(path) => Config::load(path)?,
                None => Config::default(),
            };
            let mut policy = config.policy;
            if let Some(raw) = allow_raw {
                policy.raw = match raw {
                    RawArg::Deny => RawPolicy::Deny,
                    RawArg::Queries => RawPolicy::Queries,
                    RawArg::Confirm => RawPolicy::Confirm,
                    RawArg::All => RawPolicy::All,
                };
            }
            if let Some(actuate) = allow_actuate {
                policy.actuate = match actuate {
                    ActuateArg::Deny => ActuatePolicy::Deny,
                    ActuateArg::Confirm => ActuatePolicy::Confirm,
                    ActuateArg::Allow => ActuatePolicy::Allow,
                };
            }
            let mut manager = SessionManager::new(registry, policy);
            if let Some(dir) = &record {
                manager = manager.with_recording(dir);
                eprintln!("hardware-mcp: recording sessions to {}", dir.display());
            }
            let manager = Arc::new(manager);
            for model in &sim {
                let info = manager.connect(&format!("sim://{model}"), None).await?;
                eprintln!("hardware-mcp: simulated device {:?} ready", info.alias);
            }
            for device in &config.connect {
                // An instrument that is switched off must not keep the server from starting.
                match manager.connect(&device.address, device.alias.as_deref()).await {
                    Ok(info) => eprintln!("hardware-mcp: connected {:?} at {}", info.alias, info.address),
                    Err(e) => eprintln!("hardware-mcp: could not connect {}: {e}", device.address),
                }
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
