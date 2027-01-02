//! The laptop's service: one connection per host, and for each tab how far its window and its input have got.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    io::AsyncWrite,
    net::{UnixListener, UnixStream},
    process::Command,
    select,
    sync::{Notify, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

use crate::{
    input::Input,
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
/// The most input, and separately the longest redraw, that link holds for a tab before giving up on it. Otherwise one
/// bad server could end the tabs of all hosts by using up memory. A redraw can include an unfinished escape sequence of
/// 65 MB and 32 MB of history.
const HELD: usize = 128 << 20;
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

/// Hosts that are not this server under another name. Their tabs are none of its business.
fn elsewhere(hosts: &HashMap<String, Arc<Host>>, gate_key: &str) -> HashSet<String> {
    // Without a key, it might be.
    let differs = |host: &Host| host.gate.lock().unwrap().as_ref().is_some_and(|gate| gate.gate_key != gate_key);
    hosts.values().filter(|host| differs(host)).map(|host| host.name.clone()).collect()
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
    // Only link opens streams.
    transport.max_concurrent_bidi_streams(0u32.into());
    transport.max_concurrent_uni_streams(0u32.into());
    transport.datagram_receive_buffer_size(None);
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
        let gate_key = host.gate.lock().unwrap().as_ref().context("not enrolled")?.gate_key.clone();
        let (mut to_gate, mut from_gate) = connection.open_bi().await?;
        let mut online = false;
        loop {
            let list = {
                let elsewhere = elsewhere(&link.hosts.lock().unwrap(), &gate_key);
                let tabs = tabs.borrow_and_update();
                let open = tabs.open.iter().filter(|(_, host)| !elsewhere.contains(*host)).map(|(&tab, _)| tab);
                Tabs { link: link.id, open: open.collect(), next: tabs.next }
            };
            wire::send(&mut to_gate, &list).await?;
            wire::recv::<Welcome>(&mut from_gate).await?.context("gate closed its first stream")?;
            if !tabs.borrow().any_on(host) {
                // Another may have come and gone during the round trip.
                if tabs.has_changed()? {
                    continue;
                }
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
            // This can quote gate.
            eprintln!("{}: disconnected: {}", host.name, why.to_string().escape_debug());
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
            eprintln!("{}: disconnected: {}", host.name, format!("{e:#}").escape_debug());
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

/// Sends frames to a shell for as long as this lives. `wire::writer` would go on trying to send what is queued, and a
/// server that ends its side of every stream without reading could leave any number of those behind. Nothing queued
/// here needs to arrive: input stays in `Input` until acknowledged.
struct Upstream {
    frames: mpsc::Sender<ToShell>,
    /// Aborts when dropped.
    _task: JoinSet<()>,
}

impl Upstream {
    fn new(mut to: impl AsyncWrite + Unpin + Send + 'static) -> Self {
        let (frames, mut queue) = mpsc::channel(4);
        let mut task = JoinSet::new();
        task.spawn(async move {
            while let Some(frame) = queue.recv().await {
                if wire::send(&mut to, &frame).await.is_err() {
                    break;
                }
            }
        });
        Self { frames, _task: task }
    }
}

/// The stream to a tab's shell.
struct Shell {
    to: Upstream,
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
    // Without a word, it was one that starts over as the program that link runs.
    let Some(frame) = from_tab.recv().await else { return Ok(()) };
    let TabToLink::Open { host, size, start } = frame else { bail!("expected Open") };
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
            let to_shell = tab.shell.as_ref().map(|s| s.to.frames.clone());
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
            State::Offline => {
                self.input.went_offline();
                if self.start.is_some() {
                    self.cover(Cover::Connecting).await?;
                } else if self.cover.is_some() {
                    self.cover(Cover::Reconnecting).await?;
                } else if !self.bar {
                    self.bar_at.get_or_insert(Instant::now() + PATIENCE);
                }
                Ok(())
            }
        }
    }

    /// The stream ended by itself, so a new one on the same connection may do no better.
    fn disconnected(&mut self) {
        self.shell = None;
        self.input.went_offline();
        self.waiting = true;
        self.retry = Instant::now() + RETRY;
    }

    async fn cover(&mut self, cover: Cover) -> Result<()> {
        (self.bar_at, self.bar) = (None, false);
        if !matches!(cover, Cover::Connecting | Cover::Reconnecting) {
            self.input.drop_offline();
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
            self.input.drop_offline();
            let (laptop, public_key) = (link.laptop.clone(), link.key.public.clone());
            self.to_tab.send(LinkToTab::Enroll { laptop, public_key }).await?;
        }
        Ok(())
    }

    async fn receive(&mut self, link: &Link, frame: TabToLink) -> Result<()> {
        match frame {
            TabToLink::Open { .. } => bail!("second Open"),
            // Under any other cover, keys are not encoded the way the program asked for. The tab sends none then, but may
            // not have seen this cover yet.
            TabToLink::Input(bytes) if matches!(self.cover, None | Some(Cover::Connecting)) => {
                ensure!(self.input.len() + bytes.len() <= HELD, "too much input waiting");
                self.input.typed(&bytes);
            }
            TabToLink::Input(_) => {}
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
            to: Upstream::new(to),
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
        shell.to.frames.send(ToShell::Attach(attach)).await?;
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
                self.input.went_online();
                shell.input = Some(input);
            }
            FromShell::Restore(bytes) => {
                ensure!(shell.restore.len() + bytes.len() <= HELD, "endless redraw");
                shell.restore.extend(bytes);
            }
            FromShell::Resumed { output } => {
                let restore = std::mem::take(&mut shell.restore);
                if !restore.is_empty() {
                    slot.send(LinkToTab::Redraw);
                    let mut parts = restore.chunks(CHUNK).peekable();
                    while let Some(part) = parts.next() {
                        let frame = if parts.peek().is_some() { LinkToTab::Output } else { LinkToTab::Redrawn };
                        self.to_tab.send(frame(part.into())).await?;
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
            FromShell::InputAck(input) => {
                ensure!(shell.input.is_some_and(|sent| input <= sent), "acknowledged input that was not sent");
                self.input.acknowledge(input)?;
            }
            FromShell::Exit(_) => bail!("exit is not output"),
        }
        Ok(())
    }

    fn unsent_input(&self, sent: u64) -> &[u8] {
        self.input.unsent(sent, CHUNK, INPUT_IN_FLIGHT)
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
            ToShell::Input(bytes)
        };
        self.shell = Some(shell);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_which_hosts_are_other_servers() {
        let host = |name: &str, gate_key: Option<&str>| {
            let gate = gate_key.map(|key| Enrollment { gate_key: key.into(), port: 1 });
            let host = Host {
                name: name.into(),
                gate: Mutex::new(gate),
                state: watch::Sender::new(State::Offline),
                new_tab: Notify::new(),
                trouble: Mutex::default(),
            };
            (name.into(), Arc::new(host))
        };
        let hosts = [host("a", Some("1")), host("alias", Some("1")), host("b", Some("2")), host("new", None)].into();
        assert_eq!(elsewhere(&hosts, "1"), HashSet::from(["b".into()]));
    }

    #[tokio::test]
    async fn gives_up_sending_to_a_shell_that_is_gone() {
        let (to, mut unread) = tokio::io::duplex(8);
        let upstream = Upstream::new(to);
        let frames = upstream.frames.clone();
        frames.send(ToShell::Input(vec![0; CHUNK])).await.unwrap();
        tokio::task::yield_now().await;
        drop(upstream);
        timeout(Duration::from_secs(5), frames.closed()).await.expect("still sending");
        let mut rest = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut unread, &mut rest).await.unwrap();
        assert!(rest.len() <= 8);
    }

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
