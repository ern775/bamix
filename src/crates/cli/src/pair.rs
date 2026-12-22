use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use pairing::{Machines, Record, WorkerState, default_machines_file, default_worker_dir};

#[derive(Subcommand)]
pub enum WorkerCmd {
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
    /// Forget a worker.
    Remove { name: String },
}

fn hostname() -> Result<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .context("cannot read the hostname; pass --name")?;
    Ok(name.trim().to_string())
}

pub fn worker(cmd: WorkerCmd, state_dir: Option<PathBuf>, nix_bin: &Path) -> Result<()> {
    let dir = match state_dir {
        Some(d) => d,
        None => default_worker_dir()?,
    };
    match cmd {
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

pub fn machine(cmd: MachineCmd) -> Result<()> {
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
            machines.add(record)?;
            eprintln!("added {name} ({address})");
        }
        MachineCmd::List => {
            for r in machines.list()? {
                println!("{}\t{}", r.name, r.address);
            }
        }
        MachineCmd::Remove { name } => {
            machines.remove(&name)?;
            eprintln!("removed {name}");
        }
    }
    Ok(())
}
