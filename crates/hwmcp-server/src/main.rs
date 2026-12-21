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

use crate::bench::{Bench, Entry};

mod bench;
mod board;
mod clients;
mod daemon;
mod lint;
mod mcp;
mod store;

/// The operator's configuration file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    policy: Policy,
    /// Instruments to connect when the server starts.
    #[serde(default)]
    connect: Vec<Connect>,
    /// Bridge programs, reachable as `plugin://<name>`.
    #[serde(default)]
    plugin: Vec<Plugin>,
}

/// A program that presents an instrument as line-based SCPI on its standard
/// input and output. Only this file can define one: a model can connect to a
/// plugin by name but cannot choose what is run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    name: String,
    /// The program and its arguments; no shell is involved.
    command: Vec<String>,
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
        for (i, plugin) in config.plugin.iter().enumerate() {
            if config.plugin[..i].iter().any(|other| other.name == plugin.name) {
                return Err(format!(
                    "{}: plugin {:?} is defined twice",
                    path.display(),
                    plugin.name
                ));
            }
        }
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

/// What the server works with: instruments, policy and where data goes.
#[derive(clap::Args)]
struct BenchArgs {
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
    /// Where `connect` may lead besides instruments that were discovered or saved under a
    /// name: a host name, an IP address, a network such as `192.168.1.0/24`, a serial port,
    /// or `any`. Repeat it or separate targets with commas. Adds to the config file's list.
    #[arg(long, value_delimiter = ',', value_name = "TARGET")]
    allow_connect: Vec<String>,
    /// Record every session (all messages exchanged with each instrument) to transcript
    /// files in this directory. Transcripts contain serial numbers.
    #[arg(long, value_name = "DIR")]
    record: Option<PathBuf>,
    /// Where captures, sweeps, screenshots and snapshots are saved. Defaults to a `hardware-mcp/data`
    /// folder in your own data directory, readable by you only.
    #[arg(long, env = "HARDWARE_MCP_DATA", value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// How many megabytes of saved files to keep. When a new file takes the total over this
    /// (or over 5000 files), the oldest saved files are removed. 0 keeps everything.
    #[arg(long, value_name = "MB", default_value_t = store::DEFAULT_LIMIT_MB)]
    data_limit: u64,
    /// The file that remembers the instruments you have named. Defaults to `hardware-mcp/bench.toml`
    /// in your configuration directory; `hardware-mcp bench path` prints it.
    #[arg(long = "bench", env = "HARDWARE_MCP_BENCH", value_name = "FILE")]
    bench_file: Option<PathBuf>,
}

/// What to do with the saved instruments.
#[derive(Subcommand)]
enum BenchCommand {
    /// List the saved instruments.
    List,
    /// Save an instrument under a name, or replace the one with that name.
    Add {
        /// What you will call it, e.g. `vna`.
        name: String,
        /// Where it is, e.g. `nanovna2:///dev/ttyACM0` or `tcp://192.168.1.50`.
        address: String,
        /// What it is and what it is wired to; models read this to pick the right device.
        #[arg(long, short, default_value = "")]
        description: String,
    },
    /// Forget a saved instrument.
    Remove { name: String },
    /// Print where the bench file is.
    Path,
}

#[derive(Subcommand)]
enum Command {
    /// Show how to connect an AI client (Claude, ChatGPT, Grok, Gemini, editors, ...) to this server.
    /// Without a name it lists the clients it knows.
    Setup {
        /// The client, e.g. `claude-desktop`, `chatgpt`, `codex`, `grok-build`; or `tunnel`.
        client: Option<String>,
        /// The daemon's MCP address to show, if it is not the default one.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// Print the whole guide as Markdown (this is how docs/CLIENTS.md is made).
        #[arg(long, conflicts_with_all = ["client", "url"])]
        markdown: bool,
    },
    /// Manage the instruments saved by name: `bench list`, `bench add`, `bench remove`.
    Bench {
        /// The bench file, if not the default one.
        #[arg(
            long = "bench",
            env = "HARDWARE_MCP_BENCH",
            value_name = "FILE",
            global = true
        )]
        bench_file: Option<PathBuf>,
        #[command(subcommand)]
        action: BenchCommand,
    },
    /// Run the MCP server on stdio, for one client that starts it.
    Serve {
        #[command(flatten)]
        bench: BenchArgs,
    },
    /// Run as a long-lived daemon: MCP over HTTP at `/mcp` for any number of clients sharing
    /// the same connected instruments, and a live view of the bench in the browser at `/`.
    Daemon {
        #[command(flatten)]
        bench: BenchArgs,
        /// Address to listen on. Anything other than a loopback address requires `--token`.
        #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:7878")]
        listen: std::net::SocketAddr,
        /// Require this token from every client, as `Authorization: Bearer <token>` (the live
        /// view takes `?token=<token>`). Can also be set as HARDWARE_MCP_TOKEN.
        #[arg(
            long,
            value_name = "TOKEN",
            env = "HARDWARE_MCP_TOKEN",
            hide_env_values = true
        )]
        token: Option<String>,
    },
    /// List the drivers in the library.
    Drivers,
    /// Look for instruments on the local network (mDNS), USB and serial ports.
    Discover {
        /// How long to listen for network announcements, in seconds.
        #[arg(long, default_value_t = 2.0, value_name = "SECONDS")]
        wait: f64,
    },
    /// Tools for writing drivers.
    Driver {
        #[command(subcommand)]
        action: DriverAction,
    },
    /// Replay recorded session transcripts against the driver library, without hardware.
    /// Fails if a driver would now send different messages or reach different results.
    Replay {
        /// Transcript files, or directories to search for `*.session` files.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DriverAction {
    /// Check driver descriptors: that they load, that every template fits the driver's
    /// protocol, and for habits that make a driver unsafe or hard to trust.
    Lint {
        /// Descriptor files, or directories to search for `*.toml`. Without any, the whole
        /// library (built-in and `--drivers`) is checked.
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Fail on warnings too.
        #[arg(long)]
        strict: bool,
    },
    /// Show how much of each driver is exercised by recorded sessions, and optionally how
    /// much of an instrument's command list a driver maps.
    Coverage {
        /// Directories with `*.session` transcripts.
        #[arg(long, value_name = "DIR")]
        sessions: Vec<PathBuf>,
        /// Show one driver in detail, listing the commands no session exercises.
        #[arg(long, value_name = "ID")]
        driver: Option<String>,
        /// With `--driver`: a text file listing the instrument's SCPI commands, one per line,
        /// in the manual's notation (`:SOURce[<n>]:VOLTage`). Lists the ones the driver lacks.
        #[arg(long, value_name = "FILE", requires = "driver")]
        reference: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RawArg {
    /// No raw access.
    Deny,
    /// Single commands that only read: SCPI queries except self-test and calibration;
    /// on shell devices only the driver's own read queries.
    Queries,
    /// Reads freely; the user is asked to confirm everything else.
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
        Command::Setup { markdown: true, .. } => print!("{}", clients::guide()),
        Command::Setup { client, url, .. } => {
            let setup = clients::Setup::here(url);
            match client.as_deref().map(str::trim) {
                None => print!("{}", clients::overview()),
                Some("tunnel") => print!("{}", clients::tunnel(&setup)),
                Some(name) => match clients::find(name) {
                    Some(client) => print!("{}", clients::instructions(client, &setup)),
                    None => {
                        return Err(format!(
                            "no setup instructions for {name:?}; run `hardware-mcp setup` for the list"
                        )
                        .into())
                    }
                },
            }
        }
        Command::Bench { bench_file, action } => {
            let mut bench = Bench::load(&bench_file.unwrap_or_else(Bench::default_path))?;
            match action {
                BenchCommand::Path => println!("{}", bench.path().display()),
                BenchCommand::List => {
                    for e in bench.entries() {
                        println!("{:<16} {}", e.name, e.address);
                        if let Some(kind) = &e.kind {
                            println!("{:<16}   {kind}", "");
                        }
                        if !e.description.is_empty() {
                            println!("{:<16}   {}", "", e.description);
                        }
                    }
                    println!(
                        "{} saved device(s) in {}",
                        bench.entries().len(),
                        bench.path().display()
                    );
                }
                BenchCommand::Add {
                    name,
                    address,
                    description,
                } => {
                    // What the server learned about a device stays when only its description changes.
                    let known = bench
                        .get(&name)
                        .filter(|e| bench::same_address(&e.address, &address))
                        .cloned();
                    bench.put(Entry {
                        name: name.clone(),
                        address,
                        description,
                        kind: known.as_ref().and_then(|e| e.kind.clone()),
                        classes: known.map(|e| e.classes).unwrap_or_default(),
                    })?;
                    println!("saved {name:?} in {}", bench.path().display());
                }
                BenchCommand::Remove { name } => {
                    let entry = bench.remove(&name)?;
                    println!("removed {:?} ({})", entry.name, entry.address);
                }
            }
        }
        Command::Drivers => {
            for d in registry.drivers() {
                let classes: Vec<_> = d
                    .classes
                    .iter()
                    .map(|c| format!("{c:?}").to_lowercase())
                    .collect();
                println!(
                    "{:<22} {:<10} {:<10} {:<17} {}",
                    d.id,
                    d.protocol.name(),
                    format!("{:?}", d.status).to_lowercase(),
                    classes.join(","),
                    d.name
                );
            }
        }
        Command::Discover { wait } => {
            if !wait.is_finite() {
                return Err("--wait takes a number of seconds".into());
            }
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
        Command::Driver {
            action: DriverAction::Lint { paths, strict },
        } => {
            let report = if paths.is_empty() {
                lint::lint_registry(&registry)
            } else {
                lint::lint_paths(&paths)?
            };
            print!("{}", report.text());
            let (errors, warnings) = report.counts();
            if errors > 0 || (strict && warnings > 0) {
                return Err(format!("{errors} error(s), {warnings} warning(s)").into());
            }
        }
        Command::Driver {
            action:
                DriverAction::Coverage {
                    sessions,
                    driver,
                    reference,
                },
        } => {
            let mut files = Vec::new();
            for path in &sessions {
                transcripts(path, &mut files).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            let mut usage = lint::Usage::default();
            for file in &files {
                let transcript = Transcript::load(file)?;
                // Replaying is how a transcript's driver is established.
                match hwmcp_session::replay(registry.clone(), &transcript).await {
                    Ok(report) => usage.add(&report.driver, &transcript),
                    Err(e) => eprintln!("hardware-mcp: skipping {}: {e}", file.display()),
                }
            }
            match driver {
                None => print!("{}", lint::coverage_table(&registry, &usage)),
                Some(id) => {
                    let driver = registry
                        .get(&id)
                        .ok_or_else(|| format!("no driver {id:?}; `hardware-mcp drivers` lists them"))?;
                    let reference = match &reference {
                        Some(path) => Some(
                            std::fs::read_to_string(path)
                                .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
                        ),
                        None => None,
                    };
                    print!("{}", lint::coverage_detail(&driver, &usage, reference.as_deref()));
                }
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
        Command::Serve { bench } => {
            let (manager, data_dir, saved) = bench.open(registry).await?;
            // stdout carries the protocol; anything human-readable goes to stderr.
            let service = mcp::Server::new(Arc::clone(&manager), data_dir, saved)
                .serve(rmcp::transport::stdio())
                .await?;
            let ended = service.waiting().await;
            daemon::close_devices(&manager).await;
            ended?;
        }
        Command::Daemon { bench, listen, token } => {
            let (manager, data_dir, saved) = bench.open(registry).await?;
            daemon::run(manager, data_dir, saved, listen, token).await?;
        }
    }
    Ok(())
}

impl BenchArgs {
    /// Build the session manager and connect what was asked for at startup.
    async fn open(
        self,
        registry: Registry,
    ) -> Result<(Arc<SessionManager>, store::Saved, Arc<tokio::sync::Mutex<Bench>>), Box<dyn std::error::Error>>
    {
        let Self {
            sim,
            config,
            allow_raw,
            allow_actuate,
            allow_connect,
            record,
            data_dir,
            data_limit,
            bench_file,
        } = self;
        let bench = Bench::load(&bench_file.unwrap_or_else(Bench::default_path))?;
        if !bench.entries().is_empty() {
            eprintln!(
                "hardware-mcp: {} saved device(s) in {}",
                bench.entries().len(),
                bench.path().display()
            );
        }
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
        policy.connect.extend(allow_connect);
        policy.validate()?;
        let plugins = config
            .plugin
            .into_iter()
            .map(|p| (p.name, p.command))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut manager = SessionManager::new(registry, policy).with_plugins(plugins)?;
        for name in manager.plugins() {
            eprintln!("hardware-mcp: plugin {name:?} available as plugin://{name}");
        }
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
            manager.trust(&device.address);
            match manager.connect(&device.address, device.alias.as_deref()).await {
                Ok(info) => eprintln!("hardware-mcp: connected {:?} at {}", info.alias, info.address),
                Err(e) => eprintln!("hardware-mcp: could not connect {}: {e}", device.address),
            }
        }
        // A directory the operator names may be reached through links; what it resolves to is used.
        let data_dir = match data_dir {
            Some(dir) => dir.canonicalize().unwrap_or(dir),
            None => store::data_dir(),
        };
        let saved = store::Saved {
            dir: data_dir,
            limit_bytes: data_limit.saturating_mul(1 << 20),
        };
        Ok((manager, saved, Arc::new(tokio::sync::Mutex::new(bench))))
    }
}
