//! See docs/design.md for the pieces and how they fit.

mod enroll;
mod gate;
mod input;
mod link;
mod session;
mod shell;
mod tab;
mod ticket;
mod tls;
mod vt;
mod wire;

use std::{
    env,
    fs::{self, Permissions},
    io,
    net::SocketAddr,
    os::{fd::OwnedFd, unix::fs::PermissionsExt},
    path::PathBuf,
    process,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::io::unix::AsyncFd;

/// A remote shell that feels like a local one.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true, arg_required_else_help = true)]
struct Args {
    /// Open a shell on this host, named as for ssh.
    host: Option<String>,
    #[command(subcommand)]
    service: Option<Service>,
}

#[derive(Subcommand)]
enum Service {
    /// The laptop's service: keeps connections to hosts.
    Link {
        /// Tells this laptop from others that use the same servers [default: the host name].
        #[arg(long)]
        laptop: Option<String>,
    },
    /// The server's service: accepts connections and starts shells.
    Gate {
        #[arg(long, default_value = "[::]:4404")]
        listen: SocketAddr,
        /// How long a laptop may connect after authenticating with ssh.
        #[arg(long, default_value_t = 20 * 60 * 60)]
        ticket_seconds: u64,
    },
    /// Run by gate for each tab, with the listening socket at PATH as standard input.
    #[command(hide = true)]
    Shell { path: PathBuf },
    /// Run over ssh for a tab: lets KEY connect as LAPTOP for a while.
    #[command(hide = true)]
    Enroll { laptop: String, key: String },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    match args.service {
        Some(Service::Link { laptop }) => link::run(laptop).await,
        Some(Service::Gate { listen, ticket_seconds }) => gate::run(listen, ticket_seconds).await,
        Some(Service::Shell { path }) => shell::run(path).await,
        Some(Service::Enroll { laptop, key }) => enroll::run(&laptop, key),
        None => {
            let status = tab::run(&args.host.context("no host")?).await?;
            process::exit(status)
        }
    }
}

/// Holds everything limpet keeps in files. It lives as long as the user's session, or on a server that lingers, until
/// reboot.
fn runtime_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?).join("limpet");
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    // Fails if it is someone else's, should XDG_RUNTIME_DIR be a place that others can write to.
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).with_context(|| format!("protect {}", dir.display()))?;
    Ok(dir)
}

fn async_fd(fd: OwnedFd) -> io::Result<AsyncFd<OwnedFd>> {
    // SAFETY: OwnedFd is one descriptor that stays open for as long as it exists.
    Ok(unsafe { AsyncFd::register(fd) }?)
}
