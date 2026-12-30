//! One process per ghostty surface: copies bytes between the terminal and link, and draws the cover.
//!
//! SIGHUP keeps its default effect. ghostty waits for this process when it closes a window, so it has to go at once.

use std::{
    env, fs,
    future::pending,
    io,
    os::{
        fd::OwnedFd,
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use rustix::{
    fs::{Mode, OFlags},
    termios::{OptionalActions, QueueSelector, Termios, tcflush, tcgetattr, tcgetwinsize, tcsetattr},
};
use tokio::{
    io::{AsyncReadExt, unix::AsyncFd},
    net::UnixStream,
    process::Command,
    select,
    signal::unix::{Signal, SignalKind, signal},
    sync::mpsc,
    time::{MissedTickBehavior, interval},
};

use crate::{
    async_fd, enroll,
    link::{check_host, socket, tabs_dir},
    runtime_dir,
    session::{ENTER_COVER, SHOW_BAR},
    wire::{self, CHUNK, Cover, Enrollment, Exit, Id, LinkToTab, Size, Start, TabToLink},
};

/// Back to the primary screen as it was when the cover or the program left it.
const LEAVE_ALTERNATE: &[u8] = b"\x1b[?1049l";

pub async fn run(host: &str) -> Result<i32> {
    check_host(host)?;
    let dir = runtime_dir()?;
    let Ok(link) = UnixStream::connect(socket(&dir)).await else {
        bail!("limpet link is not running on this machine (systemctl --user start limpet-link)");
    };
    if let Some(pid) = link.peer_cred()?.pid() {
        become_same_program(&format!("/proc/{pid}/exe"))?;
    }
    let (from_link, to_link) = link.into_split();
    let (mut from_link, to_link) = (wire::reader(from_link), wire::writer(to_link));

    let tty = Tty::open()?;
    // Before asking for the size, because window managers often resize a new window at once.
    let mut resizes = signal(SignalKind::window_change())?;
    let mut resized = false;
    let mut window = Window { tty: &tty, host, cover: None, bar: false, held: Vec::new() };
    // Each report moves the bar, and ghostty removes it after some time without one.
    let mut bar = interval(Duration::from_secs(1));
    bar.set_missed_tick_behavior(MissedTickBehavior::Delay);
    window.tty.write(format!("\x1b]2;{host}\x1b\\").as_bytes()).await?;

    let env = ["TERM", "COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"];
    let env = env.iter().filter_map(|&name| Some((name.into(), env::var(name).ok()?))).collect();
    let start = Start { title: host.into(), env, beside: neighbour(&dir) };
    to_link.send(TabToLink::Open { host: host.into(), size: tty.size()?, start }).await?;
    let Some(LinkToTab::Opened { id }) = from_link.recv().await else {
        bail!("limpet link hung up; if limpet was upgraded, restart it (this closes its tabs)");
    };
    // New windows start in this directory, which tells them which shell to start beside. The scheme takes a path as is.
    let here = tabs_dir(&dir).join(host).join(id.to_string());
    window.tty.write(format!("\x1b]7;kitty-shell-cwd://localhost{}\x1b\\", here.display()).as_bytes()).await?;

    let mut buf = vec![0; CHUNK];
    loop {
        select! {
            input = input(&tty, &to_link, &mut buf) => {
                let (slot, n) = input?;
                if let Some(frame) = window.typed(&buf[..n]) {
                    slot.send(frame);
                }
            }
            _ = resizes.recv() => resized = true,
            // Without waiting for room, because link may be waiting for this tab to take output.
            Ok(slot) = to_link.reserve(), if resized => {
                slot.send(TabToLink::Resize(tty.size()?));
                resized = false;
            }
            _ = bar.tick(), if window.bar => window.tty.write(SHOW_BAR).await?,
            frame = from_link.recv() => match frame.context("limpet link is gone")? {
                LinkToTab::Opened { .. } => bail!("second Opened"),
                LinkToTab::Output(bytes) => window.output(&bytes).await?,
                LinkToTab::Redraw => {
                    window.bar = false;
                    window.held.clear();
                }
                LinkToTab::Redrawn(bytes) => {
                    window.output(&bytes).await?;
                    // Before reading any input, because from here on it is for the program.
                    window.cover = None;
                }
                LinkToTab::Offline => {
                    window.bar = true;
                    window.held.clear();
                }
                LinkToTab::Cover(cover) => window.cover(cover).await?,
                LinkToTab::Enroll { laptop, public_key } => {
                    window.cover(Cover::Connecting).await?;
                    let result = select! {
                        result = enroll(&tty, host, &laptop, &public_key) => result?,
                        // Nothing else is sent to a tab that enrolls.
                        _ = from_link.recv() => bail!("limpet link is gone"),
                    };
                    to_link.send(TabToLink::Enrolled(result)).await?;
                }
                LinkToTab::Exit(Exit::Code(code)) => return Ok(code),
                LinkToTab::Exit(Exit::Signal(signal)) => return Ok(128 + (signal & 0x7f)),
                LinkToTab::Exit(Exit::Lost) => {
                    window.lost(&mut buf).await?;
                    return Ok(1);
                }
            },
        }
    }
}

/// An upgrade leaves link running, because restarting it would close its tabs. New tabs have to speak its version.
fn become_same_program(link: &str) -> Result<()> {
    let identity = |path| fs::metadata(path).map(|file| (file.dev(), file.ino()));
    if identity(link)? != identity("/proc/self/exe")? {
        return Err(std::process::Command::new(link).args(env::args_os().skip(1)).exec()).context("run link's version");
    }
    Ok(())
}

/// The tab this process was started beside, if ghostty started it in the directory of one.
fn neighbour(dir: &Path) -> Option<Id> {
    let here = env::current_dir().ok()?;
    let host_and_id = here.strip_prefix(tabs_dir(dir).canonicalize().ok()?).ok()?;
    host_and_id.file_name()?.to_str()?.parse().ok()
}

/// Reads the terminal once there is room to send what it says.
async fn input<'a>(
    tty: &Tty,
    to_link: &'a mpsc::Sender<TabToLink>,
    buf: &mut [u8],
) -> Result<(mpsc::Permit<'a, TabToLink>, usize)> {
    let slot = match to_link.reserve().await {
        Ok(slot) => slot,
        // link is gone, which run finds out by itself once it has shown everything link sent.
        Err(_) => pending().await,
    };
    Ok((slot, tty.read(buf).await?))
}

struct Window<'a> {
    tty: &'a Tty,
    host: &'a str,
    cover: Option<Cover>,
    /// Shows that the host is out of reach, leaving the terminal as it is.
    bar: bool,
    /// The start of a character whose end has not arrived. ghostty never sees it, so shell can restart the output
    /// from any byte.
    held: Vec<u8>,
}

impl Window<'_> {
    async fn output(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.held.extend(bytes);
        let whole = self.held.len() - partial_character(&self.held);
        self.tty.write(&self.held[..whole]).await?;
        self.held.drain(..whole);
        Ok(())
    }

    fn typed(&self, bytes: &[u8]) -> Option<TabToLink> {
        if let Some(Cover::Expired | Cover::Failed(_)) = self.cover {
            return bytes.contains(&b'\r').then_some(TabToLink::Renew);
        }
        // Under any other cover, keys are not encoded the way the program asked for.
        matches!(self.cover, None | Some(Cover::Connecting)).then(|| TabToLink::Input(bytes.into()))
    }

    async fn cover(&mut self, cover: Cover) -> io::Result<()> {
        if self.cover.is_none() {
            self.held.clear();
            self.tty.write(ENTER_COVER).await?;
        }
        self.bar = false;
        let host = self.host;
        let clear = "\x1b[2J\x1b[H";
        let text = match &cover {
            Cover::Connecting => format!("{clear}Connecting to {host}...\r\n"),
            Cover::Reconnecting => format!("{clear}Reconnecting to {host}...\r\n"),
            Cover::Expired => format!("{clear}The ticket for {host} has expired. Press Enter to renew it.\r\n"),
            Cover::Renewing => format!("{clear}Another tab is renewing the ticket for {host}.\r\n"),
            // What ssh had to say is still there.
            Cover::Failed(why) => format!("\r\nNo ticket for {host}: {why}.\r\nPress Enter to try again.\r\n"),
            Cover::Mismatch => {
                format!("{clear}{host} runs a different version of limpet.\r\nWaiting for it to match.\r\n")
            }
        };
        self.cover = Some(cover);
        self.tty.write(text.as_bytes()).await
    }

    /// Shows what the window last held until a key is pressed.
    async fn lost(&mut self, buf: &mut [u8]) -> io::Result<()> {
        // Covering first makes sure that there is an alternate screen to leave, and turns mouse reports off.
        if self.cover.is_none() {
            self.tty.write(ENTER_COVER).await?;
        }
        self.tty.write(LEAVE_ALTERNATE).await?;
        tcflush(&self.tty.fd, QueueSelector::IFlush)?;
        let text = format!("\r\n\x1b[0;2m-- this shell on {} is gone; press any key to close --\x1b[0m", self.host);
        self.tty.write(text.as_bytes()).await?;
        loop {
            let n = self.tty.read(buf).await?;
            if has_key(&buf[..n]) {
                return Ok(());
            }
        }
    }
}

/// More than any login prints before the answer.
const ANSWER: u64 = 1 << 20;

/// Runs ssh in the window, as if from a local shell, so that it can ask for whatever it needs.
async fn enroll(tty: &Tty, host: &str, laptop: &str, public_key: &str) -> Result<Result<Enrollment, String>> {
    // Ctrl-c is for ssh. A handler, unlike ignoring the signal, is not inherited.
    let _signals: [Signal; 2] = [signal(SignalKind::interrupt())?, signal(SignalKind::quit())?];
    tty.set(&tty.cooked)?;
    let ssh = Command::new("ssh")
        .args(["-T", "-a", "-x", "-S", "none", "-o", "ClearAllForwardings=yes", "-o", "RemoteCommand=none", "--", host])
        .args(["limpet", "enroll", laptop, public_key])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let output = async {
        let (mut ssh, mut output) = (ssh?, Vec::new());
        let stdout = ssh.stdout.take().expect("is piped");
        // Closes the pipe afterwards, so that a server that never stops is stopped.
        stdout.take(ANSWER).read_to_end(&mut output).await?;
        io::Result::Ok((ssh.wait().await?, String::from_utf8_lossy(&output).into_owned()))
    }
    .await;
    tty.set(&tty.raw)?;
    Ok(match output {
        Err(e) => Err(format!("could not run ssh: {e}")),
        Ok((status, output)) => match enroll::answer(&output) {
            Some(enrollment) => Ok(enrollment),
            None if status.success() => Err("ssh worked but limpet did not answer".into()),
            None => Err(format!("ssh failed ({status})")),
        },
    })
}

/// The terminal, in raw mode for as long as this exists.
struct Tty {
    fd: AsyncFd<OwnedFd>,
    cooked: Termios,
    raw: Termios,
}

impl Tty {
    fn open() -> Result<Self> {
        // Opened anew because O_NONBLOCK on standard input would be shared with whatever else uses that.
        let flags = OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let fd = rustix::fs::open("/dev/tty", flags, Mode::empty()).context("open the terminal")?;
        let cooked = tcgetattr(&fd)?;
        let mut raw = cooked.clone();
        raw.make_raw();
        let tty = Self { fd: async_fd(fd)?, cooked, raw };
        tty.set(&tty.raw)?;
        Ok(tty)
    }

    /// Also discards input typed for the other mode.
    fn set(&self, modes: &Termios) -> io::Result<()> {
        Ok(tcsetattr(&self.fd, OptionalActions::Flush, modes)?)
    }

    fn size(&self) -> Result<Size> {
        let size = tcgetwinsize(&self.fd)?;
        if size.ws_col == 0 || size.ws_row == 0 {
            return Ok(Size { cols: 80, rows: 24, width_px: 0, height_px: 0 });
        }
        Ok(Size { cols: size.ws_col, rows: size.ws_row, width_px: size.ws_xpixel, height_px: size.ws_ypixel })
    }

    async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Ok(result) = self.fd.readable().await?.try_io(|fd| Ok(rustix::io::read(fd, &mut *buf)?)) {
                return result.and_then(|n| if n == 0 { Err(io::ErrorKind::UnexpectedEof.into()) } else { Ok(n) });
            }
        }
    }

    async fn write(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if let Ok(result) = self.fd.writable().await?.try_io(|fd| Ok(rustix::io::write(fd, bytes)?)) {
                bytes = &bytes[result?..];
            }
        }
        Ok(())
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        _ = tcsetattr(&self.fd, OptionalActions::Now, &self.cooked);
    }
}

/// How many bytes at the end are the start of an unfinished UTF-8 character.
fn partial_character(bytes: &[u8]) -> usize {
    for (i, &byte) in bytes.iter().rev().take(3).enumerate() {
        let length = match byte {
            0x80..=0xbf => continue,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        return if i + 1 < length { i + 1 } else { 0 };
    }
    0
}

/// Whether input has a key press in it, or only what a terminal sends by itself: mouse and focus reports, and answers
/// to queries.
fn has_key(mut input: &[u8]) -> bool {
    loop {
        let report = match input {
            [] => return false,
            // Three bytes of coordinates follow.
            [0x1b, b'[', b'M', ..] => 6,
            [0x1b, b'[', b'I' | b'O', ..] => 3,
            [0x1b, b'[', rest @ ..] => {
                let Some(end) = rest.iter().position(|b| (0x40..=0x7e).contains(b)) else { return true };
                let answer = matches!(rest[0], b'<' | b'?' | b'>') || matches!(rest[end], b'c' | b'n' | b't' | b'y');
                // F3 with modifiers looks like a cursor position report from the first row. Take it for one.
                if !answer && rest[end] != b'R' {
                    return true;
                }
                end + 3
            }
            // A string, up to BEL or ESC \.
            [0x1b, b']' | b'P' | b'_', rest @ ..] => {
                let Some(end) = rest.iter().position(|&b| b == 0x07 || b == b'\\') else { return true };
                end + 3
            }
            _ => return true,
        };
        input = input.get(report..).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_back_partial_characters() {
        for (bytes, held) in [
            (&b""[..], 0),
            (b"abc", 0),
            ("é你🦀".as_bytes(), 0),
            (b"a\xc3", 1),
            (b"a\xe4\xbd", 2),
            (b"a\xf0\x9f\xa6", 3),
            (b"\x80\x80\x80\x80", 0),
            (b"\xff", 0),
        ] {
            assert_eq!(partial_character(bytes), held, "{bytes:?}");
        }
    }

    #[test]
    fn tells_keys_from_reports() {
        for key in ["a", "\r", "\x1b", "\x1b[A", "\x1b[97;5u", "\x1b[200~x\x1b[201~", "\x1bOP", "\x1b[Ia"] {
            assert!(has_key(key.as_bytes()), "{key:?}");
        }
        for report in ["\x1b[I", "\x1b[O", "\x1b[<35;10;5M", "\x1b[<0;1;1m\x1b[<35;1;2M", "\x1b[M !!", "\x1b[?62;22c"] {
            assert!(!has_key(report.as_bytes()), "{report:?}");
        }
        for report in ["\x1b[12;40R", "\x1b[?2026;2$y", "\x1b]11;rgb:00/00/00\x1b\\", "\x1bP>|ghostty 1.3\x1b\\"] {
            assert!(!has_key(report.as_bytes()), "{report:?}");
        }
    }
}
