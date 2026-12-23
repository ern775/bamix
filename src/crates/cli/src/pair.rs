use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use pairing::{
    DEFAULT_PORT, Machines, Record, WorkerState, check_name, default_machines_file,
    default_worker_dir,
};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use worker::roots::GcRoots;
use worker::runner::{RunOptions, preflight_sandbox};

#[derive(Args)]
pub struct DaemonArgs {
    /// Address to listen on
    #[arg(long, default_value_t = format!("[::]:{DEFAULT_PORT}"))]
    listen: String,
    /// Name clients will know this worker by (default: the hostname)
    #[arg(long = "name", id = "worker_name")]
    name: Option<String>,
    /// Skip the `sandbox = true` check (development only)
    #[arg(long)]
    no_sandbox_check: bool,
    /// Longest a single build may take
    #[arg(long, default_value_t = 3600)]
    timeout_secs: u64,
    /// Fetch what this paired worker has already built instead of building it (repeatable)
    #[arg(long = "peer", value_name = "MACHINE")]
    peers: Vec<String>,
}

#[derive(Args)]
pub struct PairArgs {
    /// host or host:port of the worker
    address: String,
    code: String,
    /// Name for the worker on this machine (default: its hostname)
    #[arg(long)]
    name: Option<String>,
    /// Name for this machine on the worker (default: the hostname)
    #[arg(long)]
    client: Option<String>,
}

#[derive(Subcommand)]
pub enum WorkerCmd {
    /// Print a new single-use pairing code, valid for 10 minutes.
    Code,
    /// Allow a client to use this worker. Prints a secret record for `bamix machine add`.
    Export {
        /// Name for the client, used to revoke it later
        #[arg(long)]
        client: String,
        /// Address the client reaches this worker at, host or host:port
        #[arg(long)]
        address: String,
        /// Name the client will know this worker by (default: the hostname)
        #[arg(long)]
        name: Option<String>,
    },
    /// List the clients that were given access.
    Clients,
    /// Withdraw a client's access.
    Revoke { client: String },
}

#[derive(Subcommand)]
pub enum MachineCmd {
    /// Add a worker from the record it exported (`-` reads stdin).
    Add { file: PathBuf },
    /// List paired workers.
    List,
    /// Check that a paired worker is reachable.
    Ping { machine: String },
    /// Forget a worker.
    Remove { name: String },
}

fn hostname() -> Result<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .context("cannot read the hostname; pass --name")?;
    Ok(name.trim().to_string())
}

fn state_dir_or_default(dir: Option<PathBuf>) -> Result<PathBuf> {
    match dir {
        Some(d) => Ok(d),
        None => default_worker_dir(),
    }
}

fn print_code(state: &WorkerState) -> Result<()> {
    println!(
        "pairing code (single use, 10 minutes): {}",
        state.new_code()?
    );
    println!("on the client: bamix pair <address of this machine> <code>");
    Ok(())
}

pub async fn daemon(args: DaemonArgs, state_dir: Option<PathBuf>, nix_bin: &Path) -> Result<()> {
    let mut run = RunOptions {
        nix_bin: nix_bin.to_path_buf(),
        timeout: Duration::from_secs(args.timeout_secs),
        require_sandbox: !args.no_sandbox_check,
        ..RunOptions::default()
    };
    if run.require_sandbox {
        preflight_sandbox(&run).await?;
    }
    let name = match args.name {
        Some(n) => n,
        None => hostname()?,
    };
    check_name(&name)?;
    let machines = Machines::new(default_machines_file()?);
    let peers = args
        .peers
        .iter()
        .map(|p| machines.find(p))
        .collect::<Result<Vec<_>>>()?;
    let dir = state_dir_or_default(state_dir)?;
    let state = WorkerState::open(&dir, nix_bin)?;
    let roots = GcRoots::open(&dir.join("roots"))?;
    run.root_dir = Some(roots.dir().to_path_buf());
    let listener = TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("cannot listen on {}", args.listen))?;
    let mut terminate = signal(SignalKind::terminate())?;
    println!("worker {name} listening on {}", listener.local_addr()?);
    print_code(&state)?;
    for peer in &peers {
        println!(
            "fetching from peer {} (this user must be in Nix `trusted-users`)",
            peer.name
        );
    }
    tokio::select! {
        served = remote::serve(listener, state, name, run, peers) => served,
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    }
}

/// What a user who is not a Nix `trusted-user` needs before results can be fetched.
pub fn trust_hint(record: &Record) -> String {
    format!(
        "if nix reports a missing signature and you are not in `trusted-users`, add this to the \
         Nix configuration:\n  extra-trusted-public-keys = {}",
        record.public_key
    )
}

pub async fn pair(args: PairArgs) -> Result<()> {
    let client = match args.client {
        Some(c) => c,
        None => hostname()?,
    };
    let record = remote::pair(&args.address, &args.code, &client, args.name.as_deref()).await?;
    let (name, address) = (record.name.clone(), record.address.clone());
    let hint = trust_hint(&record);
    Machines::new(default_machines_file()?).add(record)?;
    eprintln!("paired with {name} ({address})");
    eprintln!("note: {hint}");
    Ok(())
}

pub fn worker(cmd: WorkerCmd, state_dir: Option<PathBuf>, nix_bin: &Path) -> Result<()> {
    let dir = state_dir_or_default(state_dir)?;
    match cmd {
        WorkerCmd::Code => print_code(&WorkerState::open(&dir, nix_bin)?)?,
        WorkerCmd::Export {
            client,
            address,
            name,
        } => {
            let name = match name {
                Some(n) => n,
                None => hostname()?,
            };
            let record = WorkerState::open(&dir, nix_bin)?.export(&client, &name, &address)?;
            println!("{}", serde_json::to_string_pretty(&record)?);
        }
        WorkerCmd::Clients => {
            for c in WorkerState::open(&dir, nix_bin)?.clients()? {
                println!("{c}");
            }
        }
        WorkerCmd::Revoke { client } => {
            WorkerState::open(&dir, nix_bin)?.revoke(&client)?;
            eprintln!("revoked {client}");
        }
    }
    Ok(())
}

pub async fn machine(cmd: MachineCmd) -> Result<()> {
    let machines = Machines::new(default_machines_file()?);
    match cmd {
        MachineCmd::Add { file } => {
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)?;
                text
            } else {
                std::fs::read_to_string(&file)
                    .with_context(|| format!("failed to read {}", file.display()))?
            };
            let record: Record = serde_json::from_str(&text).context("not a worker record")?;
            let (name, address) = (record.name.clone(), record.address.clone());
            let hint = trust_hint(&record);
            machines.add(record)?;
            eprintln!("added {name} ({address})");
            eprintln!("note: {hint}");
        }
        MachineCmd::List => {
            for r in machines.list()? {
                println!("{}\t{}", r.name, r.address);
            }
        }
        MachineCmd::Ping { machine } => {
            let record = machines.find(&machine)?;
            remote::ping(&record).await?;
            eprintln!("{} is reachable", record.name);
        }
        MachineCmd::Remove { name } => {
            machines.remove(&name)?;
            eprintln!("removed {name}");
        }
    }
    Ok(())
}
