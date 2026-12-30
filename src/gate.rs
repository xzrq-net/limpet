//! The server's service: checks tickets, joins each stream to its shell, hangs up shells whose tab is gone.
//!
//! gate remembers nothing about shells. They are its children, but it finds them by the sockets they listen on, so
//! another gate can take over at any time.

use std::{
    fs,
    io::{self, ErrorKind, Write},
    net::SocketAddr,
    os::{fd::OwnedFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use aws_lc_rs::hmac;
use quinn::{Connection, Endpoint, EndpointConfig, RecvStream, SendStream, ServerConfig, TransportConfig};
use tokio::{
    io::copy,
    net::UnixStream,
    process::Command,
    sync::{Semaphore, watch},
    time::{sleep, timeout},
};

use crate::{
    runtime_dir,
    ticket::{Gate, Ticket},
    tls,
    wire::{self, Attach, EXPIRED, Enrollment, Exit, FromShell, Id, Tabs, ToShell, Welcome},
};

/// Handshakes under way before the next peer has to show that it receives at its address, which takes a round trip.
const BUSY: usize = 32;
/// Handshakes under way before others are ignored.
const FULL: usize = 1000;
/// How long one may take.
const HANDSHAKE: Duration = Duration::from_secs(5);
/// For a laptop. One per tab.
const STREAMS: u32 = 10_000;

pub async fn run(listen: SocketAddr, ticket_seconds: u64) -> Result<()> {
    let dir = runtime_dir()?;
    let pkcs8 = private_key(&dir.join("gate.key"))?;
    let key = tls::Key::new(&pkcs8)?;

    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into()?));
    // Memory for all of these is set aside as soon as anyone says hello, so STREAMS has to wait for the ticket.
    transport.max_concurrent_bidi_streams(1u32.into());
    transport.max_concurrent_uni_streams(0u32.into());
    transport.datagram_receive_buffer_size(None);
    let mut server = ServerConfig::with_crypto(Arc::new(tls::server(&key, wire::PROTOCOL)?));
    server.transport_config(Arc::new(transport));

    // A gate that does not know a connection, having timed it out or been restarted, answers with a reset, and link
    // reconnects at once. For link to believe that, reset tokens must come from a key that outlives gate. The default
    // connection ids are no good because a new gate would ignore those of the last one.
    let mut endpoint = EndpointConfig::new(Arc::new(hmac::Key::new(hmac::HMAC_SHA256, &pkcs8)));
    endpoint.cid_generator(|| Box::<quinn_proto::RandomConnectionIdGenerator>::default());

    let socket = std::net::UdpSocket::bind(listen).with_context(|| format!("listen on {listen}"))?;
    let port = socket.local_addr()?.port();
    let endpoint = Endpoint::new(endpoint, Some(server), socket, Arc::new(quinn::TokioRuntime))?;
    Gate { enrollment: Enrollment { gate_key: key.public, port }, ticket_seconds }.publish(&dir)?;
    eprintln!("listening on UDP port {port}");

    let handshakes = Arc::new(Semaphore::new(FULL));
    let arrivals = Arc::new(watch::Sender::new(()));
    while let Some(incoming) = endpoint.accept().await {
        if handshakes.available_permits() <= FULL - BUSY && incoming.may_retry() {
            _ = incoming.retry();
            continue;
        }
        let Ok(handshake) = handshakes.clone().try_acquire_owned() else {
            incoming.ignore();
            continue;
        };
        let (dir, arrivals) = (dir.clone(), arrivals.clone());
        tokio::spawn(async move {
            let connection = timeout(HANDSHAKE, incoming).await;
            drop(handshake);
            // Strangers do not get to write to the log. link says what went wrong.
            if let Ok(Ok(connection)) = connection {
                serve(&dir, connection, &arrivals).await;
            }
        });
    }
    Ok(())
}

/// Created by the first gate since boot and then kept, so tickets and connections survive a restart.
fn private_key(path: &Path) -> Result<Vec<u8>> {
    if path.exists() {
        return fs::read(path).with_context(|| format!("read {}", path.display()));
    }
    let key = tls::generate()?;
    // Never leaves half a key under the final name.
    let new = path.with_extension("new");
    fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?.write_all(&key)?;
    fs::rename(new, path)?;
    Ok(key)
}

/// The laptop at the other end of a connection.
#[derive(Clone)]
struct Laptop {
    dir: PathBuf,
    name: String,
    key: String,
    /// Where the sockets of its shells are.
    shells: PathBuf,
}

impl Laptop {
    /// Check this right before starting or ending shells. What an earlier link sent can arrive when a new one has taken
    /// over, which it did by getting a ticket that replaced the old one.
    fn has_ticket(&self) -> bool {
        self.ticket().is_some()
    }

    fn ticket(&self) -> Option<Duration> {
        Ticket::remaining(&self.dir, &self.name, &self.key)
    }

    /// Returns when the ticket has expired or been replaced. A replacement shows when its owner arrives.
    async fn expiry(&self, mut arrivals: watch::Receiver<()>) {
        while let Some(left) = self.ticket() {
            tokio::select! {
                // Short sleeps, because expiry goes by the wall clock and sleep does not.
                () = sleep(left.min(Duration::from_secs(60))) => {}
                _ = arrivals.changed() => {}
            }
        }
    }
}

/// Serves one connection until it ends or its ticket does.
async fn serve(dir: &Path, connection: Connection, arrivals: &watch::Sender<()>) {
    if let Some(key) = tls::peer(&connection)
        && let Some(name) = Ticket::holder(dir, &key)
    {
        eprintln!("{name}: connected from {}", connection.remote_address());
        arrivals.send_replace(());
        connection.set_max_concurrent_bi_streams(STREAMS.into());
        let laptop = Laptop { dir: dir.into(), shells: dir.join("shells").join(&name), name, key };
        tokio::select! {
            () = laptop.expiry(arrivals.subscribe()) => eprintln!("{}: no live ticket any more", laptop.name),
            result = streams(&laptop, &connection) => if let Err(e) = result {
                // This can quote the other side.
                eprintln!("{}: {}", laptop.name, format!("{e:#}").escape_debug());
            },
        }
    }
    connection.close(EXPIRED.into(), b"no live ticket");
}

/// Returns when there is no ticket any more.
async fn streams(laptop: &Laptop, connection: &Connection) -> Result<()> {
    fs::create_dir_all(&laptop.shells)?;
    let (mut to_link, mut from_link) = connection.accept_bi().await?;
    let latest = Arc::new(Mutex::new(None));
    let tabs = async {
        while let Some(tabs) = wire::recv::<Tabs>(&mut from_link).await? {
            if !laptop.has_ticket() {
                return Ok(());
            }
            *latest.lock().unwrap() = Some(tabs.clone());
            hang_up_closed(&laptop.shells, &tabs).await?;
            wire::send(&mut to_link, &Welcome).await?;
        }
        bail!("link closed its first stream")
    };
    let attaches = async {
        loop {
            let (to_link, from_link) = connection.accept_bi().await?;
            let (laptop, latest, ssh) = (laptop.clone(), latest.clone(), ssh_env(connection));
            tokio::spawn(async move {
                if let Err(e) = attach(&laptop, &latest, ssh, to_link, from_link).await {
                    eprintln!("{}: {e:#}", laptop.shells.display());
                }
            });
        }
    };
    tokio::select! {
        result = tabs => result,
        result = attaches => result,
    }
}

async fn hang_up_closed(shells: &Path, tabs: &Tabs) -> Result<()> {
    // All at once, because shells started while this waits are not for this list to judge.
    let entries: Vec<_> = fs::read_dir(shells)?.collect::<Result<_, _>>()?;
    for entry in entries {
        // The other files here are the links to working directories.
        let Some(id) = entry.file_name().to_str().and_then(|name| name.parse::<Id>().ok()) else { continue };
        if tabs.exclude(&id)
            && let Some(mut shell) = connect(&entry.path())?
        {
            // It may be leaving already.
            _ = wire::send(&mut shell, &ToShell::Hangup).await;
        }
    }
    Ok(())
}

/// What sshd would say about this connection. Login scripts, prompts and editors go by these to tell that they are remote.
fn ssh_env(connection: &Connection) -> [(&'static str, String); 2] {
    let laptop = connection.remote_address();
    let (ip, port) = (laptop.ip().to_canonical(), laptop.port());
    let server = connection.local_ip().map_or(ip, |ip| ip.to_canonical());
    [("SSH_CLIENT", format!("{ip} {port} 22")), ("SSH_CONNECTION", format!("{ip} {port} {server} 22"))]
}

/// Joins a stream to the shell it names, starting that if need be, until either side ends.
async fn attach(
    laptop: &Laptop,
    latest: &Mutex<Option<Tabs>>,
    ssh: [(&'static str, String); 2],
    mut to_link: SendStream,
    mut from_link: RecvStream,
) -> Result<()> {
    let Some(ToShell::Attach(attach)) = wire::recv(&mut from_link).await? else { bail!("expected Attach") };
    // A tab closed right after opening may be off the list before its stream gets here.
    if !laptop.has_ticket() || latest.lock().unwrap().as_ref().is_none_or(|tabs| tabs.exclude(&attach.id)) {
        return Ok(());
    }
    let path = laptop.shells.join(attach.id.to_string());
    let Some(mut shell) = find_or_start(&path, &attach, ssh)? else {
        return Ok(wire::send(&mut to_link, &FromShell::Exit(Exit::Lost)).await?);
    };
    wire::send(&mut shell, &ToShell::Attach(attach)).await?;
    let (mut from_shell, mut to_shell) = shell.split();
    // Errors here are the ordinary ways for either side to go away.
    tokio::select! {
        _ = copy(&mut from_link, &mut to_shell) => {}
        _ = copy(&mut from_shell, &mut to_link) => {}
    }
    Ok(())
}

/// Not async, so two attaches cannot both start the shell.
fn find_or_start(path: &Path, attach: &Attach, ssh: [(&str, String); 2]) -> Result<Option<UnixStream>> {
    let found = connect(path)?;
    if found.is_some() || attach.start.is_none() {
        return Ok(found);
    }
    // The socket is listening before the shell exists, so there is nothing to wait for.
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    Command::new(std::env::current_exe()?)
        .arg("shell")
        .arg(path)
        .envs(ssh)
        .stdin(OwnedFd::from(listener))
        .stdout(Stdio::null())
        .spawn()
        .context("start shell")?;
    connect(path)
}

/// Connects to a shell. If it died without cleaning up, does that for it.
fn connect(path: &Path) -> Result<Option<UnixStream>> {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(stream) => {
            stream.set_nonblocking(true)?;
            Ok(Some(UnixStream::from_std(stream)?))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
            remove_shell(path)?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Where a shell keeps a link to the current directory of its program.
pub fn cwd_link(shell: &Path) -> PathBuf {
    shell.with_extension("cwd")
}

pub fn remove_shell(path: &Path) -> io::Result<()> {
    for file in [path, &cwd_link(path)] {
        match fs::remove_file(file) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}
