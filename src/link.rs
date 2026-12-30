//! The laptop's service: one connection per host, and for each tab how far its window and its input have got.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    future::pending,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::rand;
use quinn::{ClientConfig, Connection, ConnectionError, Endpoint, TransportConfig, TransportErrorCode};
use tokio::{
    net::{UnixListener, UnixStream},
    process::Command,
    select,
    sync::{Notify, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

use crate::{
    runtime_dir,
    ticket::check_laptop,
    tls::{self, WRONG_KEY, WRONG_PROTOCOL},
    wire::{
        self, Attach, CHUNK, Cover, EXPIRED, Enrollment, FromShell, Id, LinkToTab, Overlay, Size, Start, TabToLink,
        Tabs, ToShell, Welcome,
    },
};

/// Input sent but not yet acknowledged. The rest of a large paste waits here.
const INPUT_IN_FLIGHT: usize = 1 << 20;
/// Between attempts to connect to a host, and to a shell on a host that is connected.
const RETRY: Duration = Duration::from_secs(1);
/// The same when no tab is waiting, only shells to hang up.
const IDLE_RETRY: Duration = Duration::from_secs(60);
/// How long to be offline before saying so. Most reconnects are quicker.
const PATIENCE: Duration = Duration::from_secs(1);
/// Limits each attempt, so that one begun without a network does not delay the one that will succeed.
const ATTEMPT: Duration = Duration::from_secs(3);

struct Link {
    id: u64,
    laptop: String,
    key: tls::Key,
    dir: PathBuf,
    /// Watchers wake when a tab closes, not when one opens.
    tabs: watch::Sender<OpenTabs>,
    hosts: Mutex<HashMap<String, Arc<Host>>>,
}

#[derive(Default)]
struct OpenTabs {
    /// With the name of the host.
    open: BTreeMap<u64, String>,
    next: u64,
}

impl OpenTabs {
    fn any_on(&self, host: &Host) -> bool {
        self.open.values().any(|name| *name == host.name)
    }
}

struct Host {
    name: String,
    /// From the last enrollment.
    gate: Mutex<Option<Enrollment>>,
    state: watch::Sender<State>,
    /// Cuts short the wait for the next attempt.
    new_tab: Notify,
    /// Why it cannot be reached, as last logged.
    trouble: Mutex<String>,
}

impl Host {
    /// Logs a reason once, not on every attempt.
    fn trouble(&self, why: String) {
        let mut last = self.trouble.lock().unwrap();
        if *last != why {
            eprintln!("{}: {why}", self.name);
            *last = why;
        }
    }
}

#[derive(Clone)]
enum State {
    /// gate wants a ticket.
    Expired,
    /// So it does, and the last attempt to get one failed.
    Failed(String),
    /// A tab is getting one.
    Renewing,
    Offline,
    Mismatch,
    /// Disconnected because no tab needs it. The next tab makes this `Offline`.
    Idle,
    Online(Connection),
}

pub fn socket(dir: &Path) -> PathBuf {
    dir.join("link.sock")
}

/// The directory that stands for a tab on the laptop.
pub fn tabs_dir(dir: &Path) -> PathBuf {
    dir.join("tabs")
}

pub async fn run(laptop: Option<String>) -> Result<()> {
    let laptop = laptop.unwrap_or_else(|| rustix::system::uname().nodename().to_string_lossy().into_owned());
    check_laptop(&laptop)?;
    let dir = runtime_dir()?;
    let socket = socket(&dir);
    ensure!(UnixStream::connect(&socket).await.is_err(), "limpet link is already running");
    _ = fs::remove_file(&socket);
    _ = fs::remove_dir_all(tabs_dir(&dir));
    let listener = UnixListener::bind(&socket).with_context(|| format!("listen on {}", socket.display()))?;

    let random = rand::generate(&rand::SystemRandom::new()).ok().context("random number")?;
    let link = Arc::new(Link {
        id: u64::from_ne_bytes(random.expose()),
        laptop,
        key: tls::Key::new(&tls::generate()?)?,
        dir,
        tabs: watch::Sender::default(),
        hosts: Mutex::default(),
    });
    loop {
        let (stream, _) = listener.accept().await?;
        let link = link.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(link, stream).await {
                eprintln!("tab: {e:#}");
            }
        });
    }
}

// ---- Hosts ----

impl Link {
    fn host(self: &Arc<Self>, name: &str) -> Arc<Host> {
        let mut hosts = self.hosts.lock().unwrap();
        let host = hosts.entry(name.into()).or_insert_with(|| {
            let state = watch::Sender::new(State::Expired);
            let host = Arc::new(Host {
                name: name.into(),
                gate: Mutex::default(),
                state,
                new_tab: Notify::new(),
                trouble: Mutex::default(),
            });
            tokio::spawn(stay_connected(self.clone(), host.clone()));
            host
        });
        host.clone()
    }
}

/// Connects while there are tabs, and after that until gate has heard that they closed.
async fn stay_connected(link: Arc<Link>, host: Arc<Host>) {
    let mut state = host.state.subscribe();
    loop {
        // In the other states it is up to a tab.
        _ = state.wait_for(|s| matches!(s, State::Offline | State::Mismatch)).await;
        match connect(&link, &host).await {
            Ok(connection) => {
                host.trouble.lock().unwrap().clear();
                eprintln!("{}: connected to {}", host.name, connection.remote_address());
                let began = Instant::now();
                let why = stay(&link, &host, &connection).await;
                host.state.send_replace(why);
                // One that lasted is worth replacing at once.
                if began.elapsed() > RETRY {
                    continue;
                }
            }
            Err(why) => {
                host.state.send_replace(why);
            }
        }
        let pause = if link.tabs.borrow().any_on(&host) { RETRY } else { IDLE_RETRY };
        select! {
            () = sleep(pause) => {}
            () = host.new_tab.notified() => {}
        }
    }
}

async fn connect(link: &Link, host: &Host) -> Result<Connection, State> {
    let gate = host.gate.lock().unwrap().clone().ok_or(State::Expired)?;
    let addresses = match timeout(ATTEMPT, resolve(&host.name, gate.port)).await {
        Ok(Ok(addresses)) => addresses,
        Ok(Err(e)) => {
            host.trouble(format!("{e:#}"));
            return Err(State::Offline);
        }
        Err(_) => {
            host.trouble("took too long to find its address".into());
            return Err(State::Offline);
        }
    };
    let crypto = tls::client(&link.key, &gate.gate_key).map_err(|e| State::Failed(format!("{e:#}")))?;
    let mut config = ClientConfig::new(Arc::new(crypto));
    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(3)));
    transport.max_idle_timeout(Some(quinn::VarInt::from_u32(10_000).into()));
    // The first retransmission comes after three times this.
    transport.initial_rtt(Duration::from_millis(100));
    config.transport_config(Arc::new(transport));

    // Try all addresses at once and take the first that gives a definite answer.
    let mut attempts = JoinSet::new();
    for address in addresses {
        attempts.spawn(timeout(ATTEMPT, dial(config.clone(), address)));
    }
    while let Some(attempt) = attempts.join_next().await {
        match attempt {
            Ok(Ok(Ok(connection))) => return Ok(connection),
            Ok(Ok(Err(why))) if !matches!(why, State::Offline) => return Err(why),
            _ => {}
        }
    }
    host.trouble(format!("no answer from limpet gate on UDP port {}", gate.port));
    Err(State::Offline)
}

/// The host's addresses now, going by what ssh would connect to.
async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let ssh = Command::new("ssh").args(["-G", "--", host]).stdin(Stdio::null()).kill_on_drop(true).output();
    let ssh = ssh.await.context("run ssh -G")?;
    let config = String::from_utf8_lossy(&ssh.stdout);
    let name = config.lines().find_map(|line| line.strip_prefix("hostname ")).context("ssh -G gave no hostname")?;
    Ok(tokio::net::lookup_host((name, port)).await.with_context(|| format!("resolve {name}"))?.collect())
}

async fn dial(config: ClientConfig, address: SocketAddr) -> Result<Connection, State> {
    let any: SocketAddr = if address.is_ipv4() { ([0; 4], 0).into() } else { ([0; 8], 0).into() };
    // The connection keeps its endpoint alive.
    let endpoint = Endpoint::client(any).map_err(|_| State::Offline)?;
    // The name is a formality. The key identifies gate.
    let connecting = endpoint.connect_with(config, address, "limpet").map_err(|_| State::Offline)?;
    Ok(connecting.await?)
}

impl From<ConnectionError> for State {
    fn from(why: ConnectionError) -> Self {
        let alert = |a: rustls::AlertDescription| TransportErrorCode::crypto(a.into());
        match why {
            ConnectionError::ApplicationClosed(close) if close.error_code == EXPIRED.into() => Self::Expired,
            // The server rebooted, and the tickets went with the key.
            ConnectionError::TransportError(e) if e.code == alert(WRONG_KEY) => Self::Expired,
            ConnectionError::ConnectionClosed(close) if close.error_code == alert(WRONG_PROTOCOL) => Self::Mismatch,
            _ => Self::Offline,
        }
    }
}

/// Keeps gate informed of which tabs are open, until the connection ends or none are on this host.
async fn stay(link: &Link, host: &Host, connection: &Connection) -> State {
    let mut tabs = link.tabs.subscribe();
    let inform = async {
        let (mut to_gate, mut from_gate) = connection.open_bi().await?;
        let mut online = false;
        loop {
            let (list, needed) = {
                let tabs = tabs.borrow_and_update();
                let list = Tabs { link: link.id, open: tabs.open.keys().copied().collect(), next: tabs.next };
                (list, tabs.any_on(host))
            };
            wire::send(&mut to_gate, &list).await?;
            wire::recv::<Welcome>(&mut from_gate).await?.context("gate closed its first stream")?;
            if !needed {
                return Ok(());
            }
            if !online {
                online = true;
                host.state.send_replace(State::Online(connection.clone()));
            }
            tabs.changed().await?;
        }
    };
    let result: Result<()> = select! {
        // First, because when the connection ends inform fails too, but does not know why.
        biased;
        why = connection.closed() => {
            eprintln!("{}: disconnected: {why}", host.name);
            return why.into();
        }
        result = inform => result,
    };
    match result {
        Ok(()) => {
            eprintln!("{}: disconnected: no tabs", host.name);
            connection.close(0u32.into(), b"no tabs");
            State::Idle
        }
        Err(e) => {
            eprintln!("{}: disconnected: {e:#}", host.name);
            connection.close(0u32.into(), b"");
            State::Offline
        }
    }
}

// ---- Tabs ----

/// An open tab's place in the list, and its directory.
struct Registration {
    link: Arc<Link>,
    id: Id,
    dir: PathBuf,
}

impl Registration {
    fn new(link: Arc<Link>, host: &str) -> Result<Self> {
        let mut tab = 0;
        link.tabs.send_if_modified(|tabs| {
            tab = tabs.next;
            tabs.next += 1;
            tabs.open.insert(tab, host.into());
            false
        });
        let id = Id { link: link.id, tab };
        let dir = tabs_dir(&link.dir).join(host).join(id.to_string());
        let registration = Self { link, id, dir };
        fs::create_dir_all(&registration.dir)?;
        Ok(registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.link.tabs.send_modify(|tabs| {
            tabs.open.remove(&self.id.tab);
        });
        _ = fs::remove_dir(&self.dir);
    }
}

/// A host is named in a path and on ssh's command line.
pub fn check_host(host: &str) -> Result<()> {
    if host.is_empty() || host.starts_with(['-', '.']) || host.contains(|c: char| c == '/' || c.is_control()) {
        bail!("{host:?} is not usable as a host name");
    }
    Ok(())
}

struct Tab {
    host: Arc<Host>,
    id: Id,
    to_tab: mpsc::Sender<LinkToTab>,
    size: Size,
    /// Until the shell has answered once.
    start: Option<Start>,
    /// Output bytes passed to the tab.
    output: u64,
    input: Input,
    /// Offline, and will show the bar at this time.
    bar_at: Option<Instant>,
    bar: bool,
    cover: Option<Cover>,
    /// This tab will enroll without being asked: only a new one, and only once.
    eager: bool,
    /// This tab is enrolling now.
    enrolling: bool,
    shell: Option<Shell>,
    /// Do not attach before `retry`, if waiting for it.
    waiting: bool,
    retry: Instant,
}

/// Input the pty may not have had.
#[derive(Default)]
struct Input {
    start: u64,
    bytes: VecDeque<u8>,
    /// The end of what any shell stream was given.
    sent: u64,
}

/// The stream to a tab's shell.
struct Shell {
    to: mpsc::Sender<ToShell>,
    from: mpsc::Receiver<FromShell>,
    /// Input sent. None until the shell has said where to start.
    input: Option<u64>,
    /// Output acknowledged and size sent.
    output: u64,
    size: Size,
    /// Redraws the window, once complete.
    restore: Vec<u8>,
}

async fn serve(link: Arc<Link>, stream: UnixStream) -> Result<()> {
    let (from_tab, to_tab) = stream.into_split();
    let (mut from_tab, to_tab) = (wire::reader(from_tab), wire::writer(to_tab));
    let Some(TabToLink::Open { host, size, start }) = from_tab.recv().await else { bail!("expected Open") };
    check_host(&host)?;
    let registration = Registration::new(link.clone(), &host)?;
    let id = registration.id.clone();
    to_tab.send(LinkToTab::Opened { id: id.clone() }).await?;

    let host = link.host(&host);
    host.new_tab.notify_one();
    let mut state = host.state.subscribe();
    let mut tab = Tab {
        host,
        id,
        to_tab: to_tab.clone(),
        size,
        start: Some(start),
        output: 0,
        input: Input::default(),
        bar_at: None,
        bar: false,
        cover: None,
        eager: true,
        enrolling: false,
        shell: None,
        waiting: false,
        retry: Instant::now(),
    };
    let result = async {
        tab.host_changed(&link).await?;
        loop {
            tab.attach().await?;
            let to_shell = tab.shell.as_ref().map(|s| s.to.clone());
            let (waiting, bar_at) = (tab.waiting, tab.bar_at);
            select! {
                // Always read, so that the tab closing is noticed whatever else is stuck.
                frame = from_tab.recv() => match frame {
                    Some(frame) => tab.receive(&link, frame).await?,
                    None => return Ok(()),
                },
                _ = state.changed() => tab.host_changed(&link).await?,
                output = output(&to_tab, &mut tab.shell) => {
                    let (slot, frame) = output?;
                    match frame {
                        Some(FromShell::Exit(exit)) => {
                            slot.send(LinkToTab::Exit(exit));
                            // The shell keeps the status until the tab has it and closes.
                            while from_tab.recv().await.is_some() {}
                            return Ok(());
                        }
                        Some(frame) => tab.output(slot, frame).await?,
                        None => tab.disconnected(),
                    }
                }
                slot = slot(&to_shell), if tab.has_news() => match slot {
                    Some(slot) => slot.send(tab.news()?),
                    None => tab.disconnected(),
                },
                () = sleep_until(tab.retry), if waiting => tab.waiting = false,
                () = sleep_until(bar_at.unwrap_or(tab.retry)), if bar_at.is_some() => {
                    tab.bar_at = None;
                    tab.bar = true;
                    to_tab.send(LinkToTab::Offline).await?;
                }
            }
        }
    }
    .await;
    if tab.enrolling {
        // Offer it to the tabs that waited for this one.
        tab.host.state.send_replace(State::Expired);
    }
    result
}

/// A frame from the shell, once the tab has room for it.
async fn output<'a>(
    to_tab: &'a mpsc::Sender<LinkToTab>,
    shell: &mut Option<Shell>,
) -> Result<(mpsc::Permit<'a, LinkToTab>, Option<FromShell>)> {
    match shell {
        Some(shell) => Ok((to_tab.reserve().await?, shell.from.recv().await)),
        None => pending().await,
    }
}

async fn slot(to: &Option<mpsc::Sender<ToShell>>) -> Option<mpsc::Permit<'_, ToShell>> {
    to.as_ref()?.reserve().await.ok()
}

impl Tab {
    /// Every change means that the old connection, if there was one, is gone.
    async fn host_changed(&mut self, link: &Link) -> Result<()> {
        self.shell = None;
        self.waiting = false;
        let state = self.host.state.borrow().clone();
        match state {
            State::Online(_) => Ok(()),
            State::Idle => {
                self.host.state.send_if_modified(|state| {
                    let idle = matches!(state, State::Idle);
                    if idle {
                        *state = State::Offline;
                    }
                    idle
                });
                Ok(())
            }
            State::Expired | State::Failed(_) if self.eager => self.enroll(link).await,
            State::Expired => self.cover(Cover::Expired).await,
            State::Failed(why) => self.cover(Cover::Failed(why)).await,
            State::Renewing if self.enrolling => Ok(()),
            State::Renewing => {
                self.eager = false;
                self.cover(Cover::Renewing).await
            }
            State::Mismatch => self.cover(Cover::Mismatch).await,
            State::Offline if self.start.is_some() || self.cover.is_some() => self.cover(Cover::Connecting).await,
            State::Offline => {
                if !self.bar {
                    self.bar_at.get_or_insert(Instant::now() + PATIENCE);
                }
                Ok(())
            }
        }
    }

    /// The stream ended by itself, so a new one on the same connection may do no better.
    fn disconnected(&mut self) {
        self.shell = None;
        self.waiting = true;
        self.retry = Instant::now() + RETRY;
    }

    async fn cover(&mut self, cover: Cover) -> Result<()> {
        (self.bar_at, self.bar) = (None, false);
        if cover != Cover::Connecting {
            // Much may have changed by the time that there is a shell again.
            self.input.drop_unsent();
        }
        if self.cover.as_ref() != Some(&cover) {
            self.cover = Some(cover.clone());
            self.to_tab.send(LinkToTab::Cover(cover)).await?;
        }
        Ok(())
    }

    /// Has this tab run ssh, unless another got there first.
    async fn enroll(&mut self, link: &Link) -> Result<()> {
        self.eager = false;
        let first = self.host.state.send_if_modified(|state| {
            let needed = matches!(state, State::Expired | State::Failed(_));
            if needed {
                *state = State::Renewing;
            }
            needed
        });
        if first {
            self.enrolling = true;
            // The tab is busy with ssh and takes nothing else, so leave nothing that could send to it.
            self.shell = None;
            self.cover = Some(Cover::Renewing);
            let (laptop, public_key) = (link.laptop.clone(), link.key.public.clone());
            self.to_tab.send(LinkToTab::Enroll { laptop, public_key }).await?;
        }
        Ok(())
    }

    async fn receive(&mut self, link: &Link, frame: TabToLink) -> Result<()> {
        match frame {
            TabToLink::Open { .. } => bail!("second Open"),
            TabToLink::Input { bytes, key } => {
                let keep = match &self.cover {
                    _ if self.shell.is_some() => true,
                    // The mouse has moved on by the time that there is a shell again.
                    None => key,
                    // A new tab.
                    Some(Cover::Connecting) => self.start.is_some(),
                    // Under a cover, keys are not encoded the way the program asked for.
                    Some(_) => false,
                };
                if keep {
                    self.input.bytes.extend(bytes);
                }
            }
            TabToLink::Resize(size) => self.size = size,
            TabToLink::Renew => self.enroll(link).await?,
            TabToLink::Enrolled(result) => {
                ensure!(self.enrolling, "unexpected Enrolled");
                self.enrolling = false;
                self.host.state.send_replace(match result {
                    Ok(gate) => {
                        *self.host.gate.lock().unwrap() = Some(gate);
                        State::Offline
                    }
                    Err(why) => State::Failed(why),
                });
            }
        }
        Ok(())
    }

    /// Opens a stream to the shell if there is none and there could be.
    async fn attach(&mut self) -> Result<()> {
        let State::Online(connection) = self.host.state.borrow().clone() else { return Ok(()) };
        if self.shell.is_some() || self.waiting {
            return Ok(());
        }
        let Ok((to, from)) = connection.open_bi().await else {
            self.disconnected();
            return Ok(());
        };
        let shell = Shell {
            to: wire::writer(to),
            from: wire::reader(from),
            input: None,
            output: self.output,
            size: self.size,
            restore: Vec::new(),
        };
        let attach = Attach {
            id: self.id.clone(),
            output: self.output,
            overlay: match &self.cover {
                Some(_) => Overlay::Cover,
                None if self.bar => Overlay::Bar,
                None => Overlay::Nothing,
            },
            size: self.size,
            start: self.start.clone(),
        };
        shell.to.send(ToShell::Attach(attach)).await?;
        self.shell = Some(shell);
        // Too late: shell has been told what the window shows.
        self.bar_at = None;
        Ok(())
    }

    async fn output(&mut self, slot: mpsc::Permit<'_, LinkToTab>, frame: FromShell) -> Result<()> {
        let shell = self.shell.as_mut().context("no shell")?;
        match frame {
            FromShell::Attached { input } => {
                self.start = None;
                self.eager = false;
                self.input.acknowledge(input)?;
                shell.input = Some(input);
            }
            FromShell::Restore(bytes) => shell.restore.extend(bytes),
            FromShell::Resumed { output } => {
                let restore = std::mem::take(&mut shell.restore);
                if !restore.is_empty() {
                    slot.send(LinkToTab::Redraw);
                    for part in restore.chunks(CHUNK) {
                        self.to_tab.send(LinkToTab::Output(part.into())).await?;
                    }
                }
                self.cover = None;
                self.bar = false;
                self.output = output;
            }
            FromShell::Output(bytes) => {
                self.output += bytes.len() as u64;
                slot.send(LinkToTab::Output(bytes));
            }
            FromShell::InputAck(input) => self.input.acknowledge(input)?,
            FromShell::Exit(_) => bail!("exit is not output"),
        }
        Ok(())
    }

    fn unsent_input(&self, sent: u64) -> &[u8] {
        let sent = (sent - self.input.start) as usize;
        let (a, b) = self.input.bytes.as_slices();
        let unsent = if sent < a.len() { &a[sent..] } else { &b[sent - a.len()..] };
        &unsent[..unsent.len().min(CHUNK).min(INPUT_IN_FLIGHT.saturating_sub(sent))]
    }

    fn has_news(&self) -> bool {
        self.shell.as_ref().is_some_and(|s| {
            s.input.is_some_and(|sent| {
                s.output < self.output || s.size != self.size || !self.unsent_input(sent).is_empty()
            })
        })
    }

    /// The next frame for the shell. Call only when `has_news`.
    fn news(&mut self) -> Result<ToShell> {
        let mut shell = self.shell.take().context("no shell")?;
        let sent = shell.input.context("not attached")?;
        let frame = if shell.output < self.output {
            shell.output = self.output;
            ToShell::OutputAck(self.output)
        } else if shell.size != self.size {
            shell.size = self.size;
            ToShell::Resize(self.size)
        } else {
            let bytes = self.unsent_input(sent).to_vec();
            shell.input = Some(sent + bytes.len() as u64);
            self.input.sent = self.input.sent.max(sent + bytes.len() as u64);
            ToShell::Input(bytes)
        };
        self.shell = Some(shell);
        Ok(frame)
    }
}

impl Input {
    fn drop_unsent(&mut self) {
        self.bytes.truncate(self.sent.saturating_sub(self.start) as usize);
    }

    fn acknowledge(&mut self, input: u64) -> Result<()> {
        let count = input.checked_sub(self.start).filter(|&n| n <= self.bytes.len() as u64);
        self.bytes.drain(..count.context("invalid input acknowledgement")? as usize);
        self.start = input;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Connects to a gate with this key that speaks this protocol, having pinned the key of `pinned`.
    async fn refusal(gate: &tls::Key, protocol: &[u8], pinned: &tls::Key) -> Result<Connection, State> {
        let server = quinn::ServerConfig::with_crypto(Arc::new(tls::server(gate, protocol).unwrap()));
        let endpoint = Endpoint::server(server, ([127, 0, 0, 1], 0).into()).unwrap();
        let address = endpoint.local_addr().unwrap();
        tokio::spawn(async move { while endpoint.accept().await.unwrap().await.is_ok() {} });
        let laptop = tls::Key::new(&tls::generate().unwrap()).unwrap();
        let config = ClientConfig::new(Arc::new(tls::client(&laptop, &pinned.public).unwrap()));
        dial(config, address).await
    }

    #[tokio::test]
    async fn tells_refusals_apart() {
        let key = || tls::Key::new(&tls::generate().unwrap()).unwrap();
        let (gate, other) = (key(), key());
        assert!(refusal(&gate, wire::PROTOCOL, &gate).await.is_ok());
        assert!(matches!(refusal(&gate, wire::PROTOCOL, &other).await, Err(State::Expired)));
        assert!(matches!(refusal(&gate, b"limpet/0", &gate).await, Err(State::Mismatch)));
        // After an upgrade and a reboot, a ticket would not help.
        assert!(matches!(refusal(&gate, b"limpet/0", &other).await, Err(State::Mismatch)));
    }
}
