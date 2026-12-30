//! The messages between the pieces. Every connection carries length-prefixed frames of one enum per direction.
//!
//! ```text
//! tab  --TabToLink-->  link  --Tabs, then ToShell per stream-->      gate  --ToShell-->    shell
//! tab  <--LinkToTab--  link  <--Welcome, then FromShell per stream--  gate  <--FromShell--  shell
//! ```
//!
//! The first QUIC stream carries only `Tabs` and `Welcome`. Every later stream belongs to one tab. gate reads its
//! first frame, always an `Attach`, to find or start the shell, and from then on copies bytes.

use std::{fmt, io, str::FromStr};

use anyhow::Context;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

/// The TLS application protocol, so link and gate either agree on it or do not connect. It is a hash of this file, which
/// defines all that they exchange. The other pairs always run the same build: gate starts shells, and tab becomes the
/// program that link runs. Only `ToShell::Hangup` crosses builds, when an upgraded gate ends older shells.
pub const PROTOCOL: &[u8] = &fnv1a(include_bytes!("wire.rs")).to_be_bytes();

const fn fnv1a(bytes: &[u8]) -> u64 {
    let (mut hash, mut i) = (0xcbf29ce484222325, 0);
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u64).wrapping_mul(0x100000001b3);
        i += 1;
    }
    hash
}

/// Why gate closed a connection: its key has no live ticket.
pub const EXPIRED: u32 = 1;

/// Largest frame accepted. Senders of bulk data split it into chunks of at most `CHUNK`.
const MAX_FRAME: usize = 1 << 20;
pub const CHUNK: usize = 64 << 10;

/// Frames waiting in a `reader` or `writer`. Small, because output queued here still appears after ctrl-c.
const QUEUE: usize = 4;

/// Names a tab and its shell. Chosen by link.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Id {
    /// Random, one per run of link.
    pub link: u64,
    /// Counts the tabs of that run, across all hosts, and is never reused.
    pub tab: u64,
}

/// The form used in file names.
impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:016x}-{}", self.link, self.tab)
    }
}

impl FromStr for Id {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        let (link, tab) = s.split_once('-').context("not a tab id")?;
        Ok(Self { link: u64::from_str_radix(link, 16)?, tab: tab.parse()? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub width_px: u16,
    pub height_px: u16,
}

/// How a shell comes to exist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// The window's title until a program sets one.
    pub title: String,
    /// Terminal-describing variables such as `TERM` and `COLORTERM`.
    pub env: Vec<(String, String)>,
    /// Start in the current directory of this shell, if it exists.
    pub beside: Option<Id>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum TabToLink {
    /// First frame.
    Open {
        host: String,
        size: Size,
        start: Start,
    },
    Input(#[serde(with = "serde_bytes")] Vec<u8>),
    Resize(Size),
    /// Enter was pressed on a cover that offers renewal.
    Renew,
    /// What `limpet enroll` printed, or why ssh failed.
    Enrolled(Result<Enrollment, String>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LinkToTab {
    /// First frame.
    Opened {
        id: Id,
    },
    Output(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Cover the window, or change what the cover says.
    Cover(Cover),
    /// Show the offline bar until the next `Redraw` or `Cover`.
    Offline,
    /// The output that follows redraws the window, up to `Redrawn`. Forget the bar and any partial character.
    Redraw,
    /// The last part of that output. With it the cover is gone, and the keyboard is as the program wants it.
    Redrawn(#[serde(with = "serde_bytes")] Vec<u8>),
    /// Run `ssh HOST limpet enroll` with these arguments and answer with `Enrolled`.
    Enroll {
        laptop: String,
        public_key: String,
    },
    /// Last frame: the shell's program exited.
    Exit(Exit),
}

/// What limpet has drawn on a window, which shell must take down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Overlay {
    Nothing,
    Bar,
    Cover,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cover {
    /// A new tab. What is typed waits for its shell.
    Connecting,
    /// After any other cover.
    Reconnecting,
    /// No live ticket; Enter renews.
    Expired,
    /// Another tab is renewing.
    Renewing,
    /// Renewal failed for this reason; Enter tries again.
    Failed(String),
    /// gate speaks another version of the protocol. link keeps trying.
    Mismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// There is no program to speak of: the shell is gone, for example because the server rebooted, or could not start it
    /// and has said why in its output.
    Lost,
}

/// Printed by `limpet enroll`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    pub gate_key: String,
    pub port: u16,
}

/// link to gate, on connecting and again whenever a tab closes: the tabs open on this laptop, on any host.
///
/// gate hangs up the shells of all others.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tabs {
    pub link: u64,
    pub open: Vec<u64>,
    pub next: u64,
}

impl Tabs {
    /// Whether a tab is known to be gone. One numbered `next` or later is newer than the list, which may be delayed.
    pub fn exclude(&self, id: &Id) -> bool {
        id.link != self.link || (id.tab < self.next && !self.open.contains(&id.tab))
    }
}

/// gate to link, answering each `Tabs`: the other shells have been told. link opens streams after the first of these.
#[derive(Debug, Serialize, Deserialize)]
pub struct Welcome;

#[derive(Debug, Serialize, Deserialize)]
pub enum ToShell {
    /// The tab is gone. Sent by gate, as the only frame of its connection. Keep this variant first, because gate also
    /// sends it to shells started before it was upgraded.
    Hangup,
    /// First frame.
    Attach(Attach),
    Input(#[serde(with = "serde_bytes")] Vec<u8>),
    /// The window has all output before this offset.
    OutputAck(u64),
    Resize(Size),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Attach {
    pub id: Id,
    /// Output bytes the window has.
    pub output: u64,
    pub overlay: Overlay,
    pub size: Size,
    /// Present until shell has answered once. Without it, a missing shell is `Exit::Lost`.
    pub start: Option<Start>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum FromShell {
    /// First frame. The pty has all input before this offset.
    Attached {
        input: u64,
    },
    /// Bytes for the window that are not part of the numbered output. link holds them until `Resumed`, so that a
    /// connection lost in the middle leaves the window as it was.
    Restore(#[serde(with = "serde_bytes")] Vec<u8>),
    /// With the restore bytes, if any, the window has all output before this offset. `Output` continues from here.
    Resumed {
        output: u64,
    },
    Output(#[serde(with = "serde_bytes")] Vec<u8>),
    /// The pty has all input before this offset.
    InputAck(u64),
    /// The program exited and all output has been sent. shell waits for `Hangup` before it goes.
    Exit(Exit),
}

/// Writes one frame. Not cancel-safe.
pub async fn send<T: Serialize>(to: &mut (impl AsyncWrite + Unpin), frame: &T) -> io::Result<()> {
    let mut buf = vec![0; 4];
    buf = postcard::to_extend(frame, buf).map_err(io::Error::other)?;
    let len = buf.len() - 4;
    assert!(len <= MAX_FRAME, "frame of {len} bytes");
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    to.write_all(&buf).await
}

/// Reads one frame, or `None` if the peer closed the connection between frames. Not cancel-safe.
pub async fn recv<T: DeserializeOwned>(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<T>> {
    let mut len = [0; 4];
    if from.read(&mut len[..1]).await? == 0 {
        return Ok(None);
    }
    from.read_exact(&mut len[1..]).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized frame"));
    }
    let mut buf = vec![0; len];
    from.read_exact(&mut buf).await?;
    postcard::from_bytes(&buf).map(Some).map_err(io::Error::other)
}

/// Receives frames in a task, so that a loop can wait for them alongside other things. The channel closes when the
/// connection does, and dropping it drops the connection's reading half.
pub fn reader<T: DeserializeOwned + Send + 'static>(
    mut from: impl AsyncRead + Unpin + Send + 'static,
) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                frame = recv(&mut from) => frame,
                () = tx.closed() => break,
            };
            let Ok(Some(frame)) = frame else { break };
            if tx.send(frame).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Sends frames from a task. Dropping the channel sends what is queued, then ends the connection's writing half.
pub fn writer<T: Serialize + Send + Sync + 'static>(
    mut to: impl AsyncWrite + Unpin + Send + 'static,
) -> mpsc::Sender<T> {
    let (tx, mut rx) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if send(&mut to, &frame).await.is_err() {
                break;
            }
        }
    });
    tx
}
