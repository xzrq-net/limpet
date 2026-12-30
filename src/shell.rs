//! One process per tab, on the server: runs the program on a pty and lets the window come and go.

use std::{
    collections::VecDeque,
    env,
    ffi::OsStr,
    future::pending,
    io,
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::symlink, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::ExitStatus,
};

use anyhow::{Context, Result};
use rustix::{
    fs::OFlags,
    process::{ioctl_tiocsctty, setsid},
    pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt},
    stdio::stdin,
    termios::{InputModes, OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize, ttyname},
};
use tokio::{
    io::unix::AsyncFd,
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    select,
    sync::mpsc,
};

use crate::{
    async_fd,
    gate::{cwd_link, remove_shell},
    session::Session,
    wire::{self, Attach, CHUNK, Exit, FromShell, Size, Start, ToShell},
};

/// After the program exits, read at most this much more. What it wrote is in the kernel's buffers, which hold less;
/// anything beyond comes from processes it left behind.
const LAST_OUTPUT: usize = 256 << 10;

/// A connected window.
struct Client {
    from: mpsc::Receiver<ToShell>,
    to: mpsc::Sender<FromShell>,
    /// Goes out before anything else.
    first: VecDeque<FromShell>,
    /// Output sent, input acknowledged, exit reported.
    output: u64,
    input: u64,
    exited: bool,
}

struct Shell {
    pty: AsyncFd<OwnedFd>,
    session: Session,
    client: Option<Client>,
    /// Input the pty has taken, and input it has yet to take.
    written: u64,
    typed: VecDeque<u8>,
    exit: Option<Exit>,
    /// How much more output to read. Finite once the program has exited.
    output_left: usize,
}

pub async fn run(path: PathBuf) -> Result<()> {
    // Outlive whatever happens to gate's session.
    setsid().context("setsid")?;
    let listener = std::os::unix::net::UnixListener::from(stdin().try_clone_to_owned()?);
    listener.set_nonblocking(true)?;
    let mut arrivals = arrivals(UnixListener::from_std(listener)?);

    let (ToShell::Attach(attach), stream) = arrivals.recv().await.context("listener failed")? else {
        return Ok(remove_shell(&path)?);
    };
    // Kept open until the end, because reading the master fails while no slave is.
    let (pty, slave) = open_pty()?;
    let start = attach.start.clone().context("nothing to start")?;
    let mut shell = Shell {
        pty: async_fd(pty)?,
        session: Session::new(attach.size)?,
        client: None,
        written: 0,
        typed: VecDeque::new(),
        exit: None,
        output_left: usize::MAX,
    };
    // As part of the output, so that it is restored like any other title.
    shell.session.feed(format!("\x1b]2;{}\x1b\\", start.title).as_bytes())?;
    // The program may ask for the size before anything else.
    resize(&shell.pty, attach.size)?;
    let mut program = match spawn(&path, start, &slave) {
        Ok(program) => Some(program),
        Err(e) => {
            shell.session.feed(format!("limpet: {e:#}\r\n").as_bytes())?;
            shell.exit = Some(Exit::Lost);
            shell.output_left = 0;
            None
        }
    };
    shell.attach(attach, stream)?;

    let mut buf = vec![0; CHUNK];
    loop {
        let reading =
            if shell.wants_output() { shell.session.read_limit().min(shell.output_left).min(CHUNK) } else { 0 };
        let to = shell.client.as_ref().map(|c| c.to.clone());
        select! {
            arrival = arrivals.recv() => match arrival.context("listener failed")? {
                (ToShell::Attach(attach), stream) => shell.attach(attach, stream)?,
                _ => break,
            },
            frame = received(&mut shell.client) => match frame {
                Some(frame) => shell.receive(frame)?,
                None => shell.detach(),
            },
            slot = slot(&to), if shell.has_news() => match slot {
                Some(slot) => slot.send(shell.news()?),
                None => shell.detach(),
            },
            read = read(&shell.pty, &mut buf[..reading], shell.exit.is_some()), if reading > 0 => match read? {
                0 => shell.output_left = 0,
                n => {
                    shell.session.feed(&buf[..n])?;
                    if shell.exit.is_some() {
                        shell.output_left -= n;
                    }
                }
            },
            n = write(&shell.pty, shell.typed.as_slices().0), if !shell.typed.is_empty() => {
                let n = n?;
                shell.typed.drain(..n);
                shell.written += n as u64;
            }
            status = ended(&mut program), if shell.exit.is_none() => {
                shell.exit = Some(exit(status?));
                shell.output_left = LAST_OUTPUT;
            }
        }
    }
    // Leaving closes the pty, which hangs up what runs on it.
    Ok(remove_shell(&path)?)
}

impl Shell {
    fn attach(&mut self, attach: Attach, stream: UnixStream) -> Result<()> {
        if attach.output < self.session.acked() {
            // It was held up on an old connection, and the window has moved on.
            return Ok(());
        }
        self.detach();
        // link sends again what the pty has not had.
        self.typed.clear();
        let resume = self.session.attach(attach.output, attach.overlay, attach.size)?;
        resize(&self.pty, attach.size)?;
        let mut first = VecDeque::from([FromShell::Attached { input: self.written }]);
        first.extend(resume.restore.chunks(CHUNK).map(|part| FromShell::Restore(part.into())));
        first.push_back(FromShell::Resumed { output: resume.output });
        let (from, to) = stream.into_split();
        self.client = Some(Client {
            from: wire::reader(from),
            to: wire::writer(to),
            first,
            output: resume.output,
            input: self.written,
            exited: false,
        });
        Ok(())
    }

    fn detach(&mut self) {
        self.client = None;
        self.session.detach();
    }

    fn receive(&mut self, frame: ToShell) -> Result<()> {
        match frame {
            ToShell::Input(bytes) => self.typed.extend(bytes),
            ToShell::OutputAck(output) => self.session.ack(output)?,
            ToShell::Resize(size) => {
                self.session.resize(size)?;
                resize(&self.pty, size)?;
            }
            // These only ever arrive first.
            ToShell::Attach(_) | ToShell::Hangup => self.detach(),
        }
        Ok(())
    }

    /// Whether to read the pty: not while the window is behind, so a slow link slows the program.
    fn wants_output(&self) -> bool {
        self.client.as_ref().is_none_or(|c| c.first.is_empty() && c.output == self.session.end())
    }

    fn finished(&self, client: &Client) -> bool {
        self.output_left == 0 && client.output == self.session.end()
    }

    fn has_news(&self) -> bool {
        self.client.as_ref().is_some_and(|c| {
            !c.first.is_empty()
                || c.input < self.written
                || c.output < self.session.end()
                || (self.finished(c) && !c.exited)
        })
    }

    /// The next frame for the window. Call only when `has_news`.
    fn news(&mut self) -> Result<FromShell> {
        let mut client = self.client.take().context("no client")?;
        let frame = if let Some(frame) = client.first.pop_front() {
            frame
        } else if client.input < self.written {
            client.input = self.written;
            FromShell::InputAck(self.written)
        } else if client.output < self.session.end() {
            let tail = self.session.tail(client.output)?;
            let part = &tail[..tail.len().min(CHUNK)];
            client.output += part.len() as u64;
            FromShell::Output(part.into())
        } else {
            client.exited = true;
            FromShell::Exit(self.exit.context("no exit status")?)
        };
        self.client = Some(client);
        Ok(frame)
    }
}

async fn ended(program: &mut Option<Child>) -> io::Result<ExitStatus> {
    match program {
        Some(program) => program.wait().await,
        None => pending().await,
    }
}

async fn received(client: &mut Option<Client>) -> Option<ToShell> {
    match client {
        Some(client) => client.from.recv().await,
        None => pending().await,
    }
}

async fn slot(to: &Option<mpsc::Sender<FromShell>>) -> Option<mpsc::Permit<'_, FromShell>> {
    to.as_ref()?.reserve().await.ok()
}

/// Every connection to the socket along with its first frame, which says what it is for.
fn arrivals(listener: UnixListener) -> mpsc::Receiver<(ToShell, UnixStream)> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                if let Ok(Some(frame)) = wire::recv(&mut stream).await {
                    _ = tx.send((frame, stream)).await;
                }
            });
        }
    });
    rx
}

fn open_pty() -> Result<(OwnedFd, OwnedFd)> {
    let pty = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    grantpt(&pty)?;
    unlockpt(&pty)?;
    let slave = ioctl_tiocgptpeer(&pty, OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    let mut modes = tcgetattr(&slave)?;
    // Makes backspace remove whole characters when the kernel edits the line.
    modes.input_modes |= InputModes::IUTF8;
    tcsetattr(&slave, OptionalActions::Now, &modes)?;
    let flags = rustix::fs::fcntl_getfl(&pty)?;
    rustix::fs::fcntl_setfl(&pty, flags | OFlags::NONBLOCK)?;
    Ok((pty, slave))
}

/// Starts the login shell on the pty.
fn spawn(path: &Path, start: Start, slave: &OwnedFd) -> Result<Child> {
    // systemd takes this from the password database for user services.
    let program = PathBuf::from(env::var_os("SHELL").context("SHELL is not set")?);
    let name = program.file_name().context("SHELL is not a program")?.to_string_lossy();
    let home = env::var_os("HOME").map_or("/".into(), PathBuf::from);
    let beside = start.beside.and_then(|id| cwd_link(&path.with_file_name(id.to_string())).canonicalize().ok());
    let directory = beside.into_iter().chain([home]).find(|d| d.is_dir()).unwrap_or("/".into());

    let mut command = Command::new(&program);
    command.arg0(format!("-{name}")).current_dir(directory);
    // Start with what a login provides, without what systemd told gate about itself.
    command.env_clear();
    for name in [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PATH",
        "LANG",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "SSH_CLIENT",
        "SSH_CONNECTION",
    ] {
        command.envs(env::var_os(name).map(|value| (name, value)));
    }
    command.env("SSH_TTY", OsStr::from_bytes(ttyname(slave, Vec::new())?.to_bytes()));
    command.envs(start.env);
    command.stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave.try_clone()?);
    // SAFETY: both are system calls and nothing else, which is what may run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            setsid()?;
            // Standard input is already the pty.
            Ok(ioctl_tiocsctty(stdin())?)
        });
    }
    let child = command.spawn().with_context(|| format!("start {}", program.display()))?;
    if let Some(pid) = child.id() {
        symlink(format!("/proc/{pid}/cwd"), cwd_link(path))?;
    }
    Ok(child)
}

fn resize(pty: &AsyncFd<OwnedFd>, size: Size) -> Result<()> {
    let Size { cols, rows, width_px, height_px } = size;
    Ok(tcsetwinsize(pty, Winsize { ws_col: cols, ws_row: rows, ws_xpixel: width_px, ws_ypixel: height_px })?)
}

/// Waits for output, or if `drain`, returns zero when there is none.
async fn read(pty: &AsyncFd<OwnedFd>, buf: &mut [u8], drain: bool) -> io::Result<usize> {
    if drain {
        // Reading makes the kernel deliver what has been written, which waiting for readiness might miss.
        return match rustix::io::read(pty, buf) {
            Err(rustix::io::Errno::AGAIN) => Ok(0),
            result => Ok(result?),
        };
    }
    loop {
        if let Ok(result) = pty.readable().await?.try_io(|pty| Ok(rustix::io::read(pty, &mut *buf)?)) {
            return result;
        }
    }
}

async fn write(pty: &AsyncFd<OwnedFd>, bytes: &[u8]) -> io::Result<usize> {
    loop {
        if let Ok(result) = pty.writable().await?.try_io(|pty| Ok(rustix::io::write(pty, bytes)?)) {
            return result;
        }
    }
}

fn exit(status: ExitStatus) -> Exit {
    status.code().map(Exit::Code).unwrap_or_else(|| Exit::Signal(status.signal().unwrap_or(0)))
}
