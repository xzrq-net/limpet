//! End-to-end tests of the real binary: laptop and server are two runtime directories on this machine, `ssh` is a
//! script, and the network is a relay that can be cut.

use std::{
    collections::HashMap,
    env,
    fs::{self, File, Permissions},
    io::{Read, Write},
    net::{SocketAddr, UdpSocket},
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use rustix::{
    process::{Pid, Signal, ioctl_tiocsctty, kill_process, setsid},
    pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt},
    stdio::stdin,
    termios::{Winsize, tcsetwinsize},
};
use tempfile::TempDir;

const LIMPET: &str = env!("CARGO_BIN_EXE_limpet");
const SHOW_BAR: &str = "\x1b]9;4;2\x1b\\";
const HIDE_BAR: &str = "\x1b]9;4;0\x1b\\";
/// For things that should happen soon. Much longer than any takes, unless it never happens.
const PATIENCE: Duration = Duration::from_secs(30);
const PROMPT: &str = "ready> ";

// ---- The network ----

/// Stands at 127.0.0.2, in front of a gate at the same port of 127.0.0.1.
struct Relay {
    port: u16,
    cut: Arc<AtomicBool>,
    /// Milliseconds that a packet takes.
    lag: Arc<AtomicU64>,
}

fn after(lag: &AtomicU64, packet: &[u8], send: impl Fn(&[u8]) + Send + 'static) {
    let lag = lag.load(Relaxed);
    if lag == 0 {
        return send(packet);
    }
    let packet = packet.to_vec();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(lag));
        send(&packet);
    });
}

impl Relay {
    fn start() -> Self {
        let front = Arc::new(UdpSocket::bind("127.0.0.2:0").unwrap());
        let port = front.local_addr().unwrap().port();
        let cut = Arc::new(AtomicBool::new(false));
        let lag = Arc::new(AtomicU64::new(0));
        let relay = Self { port, cut: cut.clone(), lag: lag.clone() };
        thread::spawn(move || {
            let mut laptops: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
            let mut buf = [0; 65536];
            loop {
                let (n, laptop) = front.recv_from(&mut buf).unwrap();
                let back = laptops.entry(laptop).or_insert_with(|| {
                    let back = Arc::new(UdpSocket::bind("127.0.0.3:0").unwrap());
                    back.connect(("127.0.0.1", port)).unwrap();
                    let (from, to, cut, lag) = (back.clone(), front.clone(), cut.clone(), lag.clone());
                    thread::spawn(move || {
                        let mut buf = [0; 65536];
                        loop {
                            // An error only says that no gate is listening right now.
                            if let Ok(n) = from.recv(&mut buf)
                                && !cut.load(Relaxed)
                            {
                                let to = to.clone();
                                after(&lag, &buf[..n], move |packet| _ = to.send_to(packet, laptop));
                            }
                        }
                    });
                    back
                });
                if !cut.load(Relaxed) {
                    let back = back.clone();
                    after(&lag, &buf[..n], move |packet| _ = back.send(packet));
                }
            }
        });
        relay
    }
}

// ---- The two machines ----

struct World {
    dir: TempDir,
    relay: Relay,
    link: Option<Child>,
    other_link: Option<Child>,
    gate: Option<Child>,
}

impl World {
    fn new() -> Self {
        Self::with_tickets_for(10_000)
    }

    fn with_tickets_for(seconds: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["laptop", "server", "home", "bin"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("home/.profile"), format!("PS1='{PROMPT}'\n")).unwrap();
        let ssh = dir.path().join("bin/ssh");
        // Fails when there is a file `refuse`, and hangs when there is a file `hang`.
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = -G ]; then echo "user someone"; echo "hostname 127.0.0.2"; exit; fi
cd {dir}
echo "$*" >> enrollments
if [ -e refuse ]; then echo "Permission denied" >&2; exit 255; fi
if [ -e hang ]; then echo "touch your key" >&2; exec sleep 1000; fi
while [ "$1" != limpet ]; do shift; done
shift
printf "Welcome to the server!"
XDG_RUNTIME_DIR={dir}/server exec {LIMPET} "$@"
"#,
            dir = dir.path().display()
        );
        fs::write(&ssh, script).unwrap();
        fs::set_permissions(&ssh, Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("bin/sh")).unwrap();
        let mut world = Self { dir, relay: Relay::start(), link: None, other_link: None, gate: None };
        world.start_gate(seconds);
        world.start_link();
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn limpet(&self, machine: &str) -> Command {
        let mut command = Command::new(LIMPET);
        let path = format!("{}:{}", self.path("bin").display(), env::var("PATH").unwrap());
        command
            .env("XDG_RUNTIME_DIR", self.path(machine))
            .env("HOME", self.path("home"))
            .env("PATH", path)
            .env("SHELL", self.path("bin/sh"));
        command
    }

    fn start(&self, machine: &str, args: &[&str], ready: &Path) -> Child {
        let log = File::options().create(true).append(true).open(self.path(args[0])).unwrap();
        let child = self.limpet(machine).args(args).stdin(Stdio::null()).stderr(log).spawn().unwrap();
        eventually("service to start", || ready.exists());
        child
    }

    fn start_gate(&mut self, seconds: u64) {
        let ready = self.path("server/limpet/gate.json");
        _ = fs::remove_file(&ready);
        let listen = format!("127.0.0.1:{}", self.relay.port);
        let args = ["gate", "--listen", &listen, "--ticket-seconds", &seconds.to_string()];
        self.gate = Some(self.start("server", &args, &ready));
    }

    fn start_link(&mut self) {
        let ready = self.path("laptop/limpet/link.sock");
        _ = fs::remove_file(&ready);
        self.link = Some(self.start("laptop", &["link", "--laptop", "laptop"], &ready));
    }

    fn stop_gate(&mut self) {
        stop(self.gate.take());
    }

    fn stop_link(&mut self) {
        stop(self.link.take());
    }

    fn log(&self, service: &str) -> String {
        fs::read_to_string(self.path(service)).unwrap()
    }

    /// Cuts the network and waits until link has noticed.
    fn go_offline(&self) {
        let before = self.log("link").matches("disconnected").count();
        self.relay.cut.store(true, Relaxed);
        eventually("link to notice", || self.log("link").matches("disconnected").count() > before);
    }

    fn go_online(&self) {
        self.relay.cut.store(false, Relaxed);
    }

    fn enrollments(&self) -> usize {
        fs::read_to_string(self.path("enrollments")).unwrap_or_default().lines().count()
    }

    /// The sockets of running shells.
    fn shells(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.path("server/limpet/shells/laptop")) else { return vec![] };
        entries.map(|e| e.unwrap().path()).filter(|p| p.extension().is_none()).collect()
    }

    /// Opens a window and waits for its shell.
    fn open(&self, host: &str) -> Window {
        let mut window = self.launch(host, &self.path("home"));
        window.expect(PROMPT);
        window
    }

    fn launch(&self, host: &str, directory: &Path) -> Window {
        self.launch_on("laptop", host, directory)
    }

    fn launch_on(&self, laptop: &str, host: &str, directory: &Path) -> Window {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let pty = openpt(flags).unwrap();
        grantpt(&pty).unwrap();
        unlockpt(&pty).unwrap();
        tcsetwinsize(&pty, Winsize { ws_col: 80, ws_row: 24, ws_xpixel: 800, ws_ypixel: 480 }).unwrap();
        let slave = ioctl_tiocgptpeer(&pty, flags).unwrap();
        let mut command = self.limpet(laptop);
        command.arg(host).current_dir(directory).env("TERM", "xterm-ghostty");
        command.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
        // SAFETY: only system calls.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                setsid()?;
                Ok(ioctl_tiocsctty(stdin())?)
            });
        }
        let tab = command.spawn().unwrap();
        let screen = Arc::new(Screen::default());
        let mut from = File::from(pty.try_clone().unwrap());
        let shared = screen.clone();
        let reader = thread::spawn(move || {
            let mut buf = [0; 65536];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                shared.output.lock().unwrap().extend(&buf[..n]);
                shared.changed.notify_all();
            }
        });
        Window { tab, pty: Some(pty), screen, reader: Some(reader), seen: 0 }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("link: {}\ngate: {}", self.log("link"), self.log("gate"));
        }
        self.stop_link();
        stop(self.other_link.take());
        self.stop_gate();
        for shell in self.shells() {
            // A frame of one byte: ToShell::Hangup.
            _ = UnixStream::connect(shell).and_then(|mut s| s.write_all(&[1, 0, 0, 0, 0]));
        }
    }
}

fn stop(service: Option<Child>) {
    if let Some(mut child) = service {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

// ---- A terminal window ----

#[derive(Default)]
struct Screen {
    output: Mutex<Vec<u8>>,
    changed: Condvar,
}

struct Window {
    tab: Child,
    pty: Option<OwnedFd>,
    screen: Arc<Screen>,
    /// Ends when the terminal has no more output and nothing has it open.
    reader: Option<thread::JoinHandle<()>>,
    /// How much of the output `expect` has gone through.
    seen: usize,
}

impl Window {
    /// Waits for text in the output after what was last expected, and returns what came before it.
    fn expect(&mut self, text: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        let mut output = self.screen.output.lock().unwrap();
        let mut from = self.seen;
        loop {
            if let Some(at) = output[from..].windows(text.len()).position(|w| w == text.as_bytes()) {
                let before = String::from_utf8_lossy(&output[self.seen..from + at]).into_owned();
                self.seen = from + at + text.len();
                return before;
            }
            from = output.len().saturating_sub(text.len()).max(from);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let end = &output[output.len().saturating_sub(500)..];
                panic!("no {text:?} in the window, which ends in {:?}", String::from_utf8_lossy(end));
            }
            output = self.screen.changed.wait_timeout(output, left).unwrap().0;
        }
    }

    fn type_keys(&self, keys: &str) {
        File::from(self.pty.as_ref().unwrap().try_clone().unwrap()).write_all(keys.as_bytes()).unwrap();
    }

    /// Runs a command that prints one word, and returns the word. Commands are echoed, so the end is marked by
    /// something the command line does not contain.
    fn run(&mut self, command: &str) -> String {
        self.type_keys(&format!("echo \"<$((40+2)):$({command})>\"\r"));
        self.expect("<42:");
        self.expect(">")
    }

    fn pid(&mut self) -> Process {
        Process(self.run("echo $$").parse().unwrap())
    }

    fn close(&mut self) {
        self.pty = None;
        self.tab.kill().unwrap();
        self.tab.wait().unwrap();
    }

    /// Waits for the tab to exit and all its output to arrive.
    fn exit(&mut self) -> ExitStatus {
        let mut status = None;
        eventually("tab to exit", || {
            status = self.tab.try_wait().unwrap();
            status.is_some()
        });
        self.reader.take().unwrap().join().unwrap();
        status.unwrap()
    }

    fn all(&self) -> String {
        String::from_utf8_lossy(&self.screen.output.lock().unwrap()).into_owned()
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        _ = self.tab.kill();
        _ = self.tab.wait();
    }
}

struct Process(i32);

impl Process {
    fn parent(&self) -> Pid {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.0)).unwrap();
        let (_, stat) = stat.rsplit_once(") ").unwrap();
        Pid::from_raw(stat.split(' ').nth(1).unwrap().parse().unwrap()).unwrap()
    }

    fn alive(&self) -> bool {
        // A zombie waits for a parent that may not be there in a container.
        fs::read_to_string(format!("/proc/{}/stat", self.0)).is_ok_and(|s| !s.contains(") Z "))
    }

    fn wait_until_gone(&self) {
        eventually("process to end", || !self.alive());
    }

    fn kill(&self) {
        kill_process(Pid::from_raw(self.0).unwrap(), Signal::KILL).unwrap();
    }
}

/// Asserts that `prefix1` to `prefixN` came in order and once each. What is typed meanwhile is echoed between them,
/// not always at the end of a line.
fn assert_counts(output: &str, prefix: &str, n: usize) {
    let number = |s: &str| s.split(|c: char| !c.is_ascii_digit()).next()?.parse::<usize>().ok();
    // The bar can come and go anywhere. The terminal does not show it as text.
    let output = output.replace(SHOW_BAR, "").replace(HIDE_BAR, "").replace("\x18\x1b\\", "");
    let numbers: Vec<usize> = output.split(prefix).skip(1).filter_map(number).collect();
    if let Some(i) = (0..n).find(|&i| numbers.get(i) != Some(&(i + 1))) {
        let at = output.find(&format!("{prefix}{i}\r\n")).unwrap_or(0);
        let around: String = output[at..].chars().take(200).collect();
        panic!("got {} numbers, wrong after {prefix}{i}: {around:?}", numbers.len());
    }
    assert_eq!(numbers.len(), n);
}

// ---- Tests ----

#[test]
fn runs_commands_and_reports_exit_status() {
    let world = World::new();
    let mut window = world.open("box");
    assert!(window.all().starts_with("\x1b]2;box\x1b\\"));
    assert_eq!(window.run("echo $TERM"), "xterm-ghostty");
    assert_eq!(window.run("stty size | tr ' ' x"), "24x80");
    assert_eq!(window.run("[ $SSH_TTY = $(tty) ] && set -- $SSH_CONNECTION && echo $#"), "4");
    assert!(!window.all().contains("Welcome"), "ssh's output stays out of the window");
    window.type_keys("echo last words; exit 7\r");
    assert_eq!(window.exit().code(), Some(7));
    assert!(window.all().contains("\nlast words"));

    // One enrollment serves later tabs, and the exited shell does not linger.
    let mut window = world.open("box");
    window.run("true");
    assert_eq!(world.enrollments(), 1);
    eventually("first shell to go", || world.shells().len() == 1);
    window.type_keys("kill -9 $$\r");
    assert_eq!(window.exit().code(), Some(128 + 9));
}

#[test]
fn follows_the_window_size() {
    let world = World::new();
    let mut window = world.open("box");
    window.run("true");
    let size = Winsize { ws_col: 100, ws_row: 30, ws_xpixel: 1000, ws_ypixel: 600 };
    tcsetwinsize(window.pty.as_ref().unwrap(), size).unwrap();
    eventually("shell to be resized", || window.run("stty size | tr ' ' x") == "30x100");
}

#[test]
fn notices_a_resize_while_opening() {
    let world = World::new();
    let link = Pid::from_child(world.link.as_ref().unwrap());
    kill_process(link, Signal::STOP).unwrap();
    let mut window = world.launch("box", &world.path("home"));
    // tab has the terminal and waits for link.
    window.expect("\x1b]2;box");
    let size = Winsize { ws_col: 100, ws_row: 30, ws_xpixel: 1000, ws_ypixel: 600 };
    tcsetwinsize(window.pty.as_ref().unwrap(), size).unwrap();
    kill_process(link, Signal::CONT).unwrap();
    window.expect(PROMPT);
    eventually("shell to be resized", || window.run("stty size | tr ' ' x") == "30x100");
}

#[test]
fn stays_connected_only_while_there_are_tabs() {
    let world = World::new();
    let mut window = world.open("box");
    let shell = window.pid();
    window.close();
    shell.wait_until_gone();
    eventually("link to disconnect", || world.log("link").contains("disconnected: no tabs"));
    world.open("box").run("true");
    assert_eq!(world.enrollments(), 1);
}

#[test]
fn starts_with_a_size_and_a_title() {
    let world = World::new();
    let shell = world.path("bin/sh");
    fs::remove_file(&shell).unwrap();
    fs::write(&shell, "#!/bin/sh\necho size-$(stty size | tr ' ' x)\nexec /bin/sh -l\n").unwrap();
    fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut window = world.open("box");
    window.run("true");
    let output = window.all();
    assert!(output.contains("size-24x80"));
    let title = output.rsplit("\x1b]2;").next().unwrap();
    assert!(title.starts_with("box\x1b\\"), "covers leave the title alone");
}

#[test]
fn says_why_a_shell_cannot_start() {
    let world = World::new();
    fs::remove_file(world.path("bin/sh")).unwrap();
    let mut window = world.launch("box", &world.path("home"));
    window.expect("limpet: start ");
    window.expect("press any key to close");
    window.type_keys("x");
    assert_eq!(window.exit().code(), Some(1));
}

#[test]
fn exits_without_waiting_for_background_processes() {
    let world = World::new();
    let mut window = world.open("box");
    let background = window.run("sleep 1000 >/dev/tty & echo $!");
    let background = Process(background.parse().unwrap());
    window.type_keys("(trap '' HUP; exec yes) & exit 3\r");
    assert_eq!(window.exit().code(), Some(3));
    background.wait_until_gone();
}

#[test]
fn closing_a_tab_ends_its_shell_only() {
    let world = World::new();
    let (mut a, mut b) = (world.open("box"), world.open("box"));
    let (shell_a, shell_b) = (a.pid(), b.pid());
    a.close();
    shell_a.wait_until_gone();
    b.run("true");
    assert!(shell_b.alive());
    eventually("files to go", || world.shells().len() == 1);
}

#[test]
fn tabs_closed_at_once_leave_nothing() {
    let world = World::new();
    let _first = world.open("box");
    for delay in 0..40 {
        let mut window = world.launch("box", &world.path("home"));
        window.expect("kitty-shell-cwd");
        thread::sleep(Duration::from_micros(delay * 100));
        window.close();
    }
    eventually("marker directories to go", || fs::read_dir(world.path("laptop/limpet/tabs/box")).unwrap().count() == 1);
    eventually("shells to go", || world.shells().len() == 1);
}

#[test]
fn hangup_signal_ends_tab() {
    let world = World::new();
    let mut window = world.open("box");
    let shell = window.pid();
    kill_process(Pid::from_child(&window.tab), Signal::HUP).unwrap();
    assert_eq!(window.exit().signal(), Some(Signal::HUP.as_raw()));
    shell.wait_until_gone();
}

#[test]
fn outage() {
    let world = World::new();
    let (mut window, mut closed) = (world.open("box"), world.open("box"));
    let (shell, closed_shell) = (window.pid(), closed.pid());

    let flag = world.path("continue");
    let count = |from, to| format!("for i in $(seq {from} {to}); do echo line-$i; done");
    let wait = format!("until [ -e {} ]; do sleep 0.01; done", flag.display());
    window.type_keys(&format!("{}; {wait}; {}; echo typed-$((40+1))-$REPLY\r", count(1, 500), count(501, 3000)));
    window.expect("line-500\r\n");
    world.relay.cut.store(true, Relaxed);
    // Typed before anyone can know.
    window.type_keys("echo late-$((40+3))\r");
    fs::write(&flag, "").unwrap();
    world.go_offline();
    closed.close();
    assert!(shell.alive() && closed_shell.alive());

    // Mouse movement is dropped. Keys are not.
    window.type_keys("\x1b[<35;10;5M");
    window.expect(SHOW_BAR);
    window.type_keys("echo away-$((40+4))\r");
    world.go_online();
    window.expect(HIDE_BAR);
    window.expect("late-43");
    window.expect("away-44");
    window.run("true");
    assert_eq!(window.all().matches("\x1b[?1049h").count(), 1, "no cover but the one to connect");
    let output = window.all();
    assert_counts(&output, "line-", 3000);
    assert_eq!(output.matches("typed-41-").count(), 1);
    assert_eq!(output.matches("late-43").count(), 1);
    closed_shell.wait_until_gone();
    assert!(shell.alive());
    assert_eq!(world.enrollments(), 1);
}

#[test]
fn killing_link_ends_tabs_and_later_their_shells() {
    let mut world = World::new();
    let mut window = world.open("box");
    let shell = window.pid();
    world.stop_link();
    assert_eq!(window.exit().code(), Some(1));
    assert!(shell.alive());
    world.start_link();
    let mut window = world.open("box");
    window.run("true");
    shell.wait_until_gone();
    assert_eq!(world.enrollments(), 2, "a new link has a new key");
}

#[test]
fn gate_restart_is_exact() {
    let mut world = World::new();
    let mut window = world.open("box");
    let shell = window.pid();
    window.type_keys("for i in $(seq 1 100000); do echo line-$i; done; echo typed-$((40+1))\r");
    for line in [1000, 20_000] {
        window.expect(&format!("line-{line}\r\n"));
        world.stop_gate();
        // Typed into nowhere, at a moment when link cannot know.
        window.type_keys("echo late-$((40+3))\r");
        let start = Instant::now();
        world.start_gate(10_000);
        window.expect(&format!("line-{}\r\n", line + 10_000));
        assert!(start.elapsed() < Duration::from_secs(8), "gate's reset should beat the idle timeout");
    }
    window.expect("typed-41");
    window.expect("late-43");
    window.expect("late-43");
    window.run("true");
    let output = window.all();
    assert_counts(&output, "line-", 100_000);
    assert_eq!(output.matches("late-43").count(), 2);
    assert!(shell.alive());

    // Without traffic it is the keepalive that finds out, as it is when the laptop wakes up.
    world.stop_gate();
    let start = Instant::now();
    world.start_gate(10_000);
    eventually("link to reconnect", || world.log("link").matches(" connected").count() == 4);
    assert!(start.elapsed() < Duration::from_secs(6), "took {:?}", start.elapsed());
    window.run("true");
}

#[test]
fn one_renewal_revives_all_tabs() {
    let mut world = World::with_tickets_for(5);
    let (mut a, mut b) = (world.open("box"), world.open("box"));
    let shells = (a.pid(), b.pid());
    b.type_keys("printf '\\033[?1049h\\033[5;5Hfull screen'; read x; echo b-$((40+1))-$x\r");
    b.expect("full screen");
    let before = world.enrollments();
    a.expect("Press Enter to renew");
    b.expect("Press Enter to renew");
    assert_eq!(world.log("link").matches("connected to").count(), 1, "no attempt without a ticket");

    // The next ticket lasts.
    world.stop_gate();
    world.start_gate(10_000);
    a.type_keys("\r");
    a.expect("\x1b[?1049l");
    assert_eq!(a.run("echo $$"), shells.0.0.to_string());
    b.expect("full screen");
    b.type_keys("yes\r");
    b.expect("b-41-yes");
    assert_eq!(world.enrollments(), before + 1);
}

#[test]
fn failed_renewal_can_be_repeated() {
    let world = World::new();
    fs::write(world.path("refuse"), "").unwrap();
    let mut a = world.launch("box", &world.path("home"));
    a.expect("Permission denied");
    a.expect("Press Enter to try again");
    fs::remove_file(world.path("refuse")).unwrap();

    // Ctrl-c ends ssh and not the tab.
    fs::write(world.path("hang"), "").unwrap();
    a.type_keys("\r");
    a.expect("touch your key");
    a.type_keys("\x03");
    a.expect("Press Enter to try again");

    // If the tab that enrolls closes, another is offered the prompt.
    a.type_keys("\r");
    a.expect("touch your key");
    let mut b = world.launch("box", &world.path("home"));
    b.expect("Another tab is renewing");
    a.close();
    b.expect("Press Enter to renew");
    fs::remove_file(world.path("hang")).unwrap();
    b.type_keys("\r");
    b.expect(PROMPT);
    b.run("true");
}

#[test]
fn long_output_while_away_gives_a_seam() {
    let mut world = World::new();
    let mut window = world.open("box");
    window.type_keys("echo before-$((40+1))\r");
    window.expect("before-41");
    let (go, done) = (world.path("go"), world.path("done"));
    let wait = format!("until [ -e {} ]; do sleep 0.01; done", go.display());
    window.type_keys(&format!("echo wait-$((40+1)); {wait}; seq 1 3000000; touch {}\r", done.display()));
    window.expect("wait-41");
    world.stop_gate();
    fs::write(go, "").unwrap();
    eventually("output to be written", || done.exists());
    world.start_gate(10_000);
    window.expect("-- output skipped --");
    window.expect("\r\n2999999\r\n3000000\r\n");
    window.run("true");
}

#[test]
fn typing_into_a_new_tab_waits_for_its_shell() {
    let mut world = World::new();
    let _first = world.open("box");
    world.stop_gate();
    let mut window = world.launch("box", &world.path("home"));
    window.expect("Connecting to box");
    window.type_keys("echo early-$((40+1))\r");
    world.start_gate(10_000);
    window.expect("early-41");
}

#[test]
fn an_expired_ticket_drops_what_was_typed_offline() {
    let world = World::with_tickets_for(4);
    let mut window = world.open("box");
    let shell = window.pid();
    world.go_offline();
    window.expect(SHOW_BAR);
    window.type_keys("echo away-$((40+4))\r");
    thread::sleep(Duration::from_secs(4));
    world.go_online();
    window.expect("Press Enter to renew");
    window.type_keys("\r");
    window.expect("\x1b[?1049l");
    assert_eq!(window.run("echo $$"), shell.0.to_string());
    assert!(!window.all().contains("away-44"));
}

#[test]
fn an_expired_ticket_keeps_what_was_typed_online() {
    let mut world = World::with_tickets_for(4);
    let mut window = world.open("box");
    window.type_keys("stty raw -echo; echo rea''dy; sleep 5; head -c 3000000 | wc -c; stty sane\r");
    window.expect("ready");
    // More than link sends ahead of a program that does not read.
    window.type_keys(&"x".repeat(3_000_000));
    window.expect("Press Enter to renew");
    world.stop_gate();
    world.start_gate(10_000);
    window.type_keys("\r");
    window.expect("3000000");
    window.expect(PROMPT);
    window.run("true");
}

#[test]
fn an_expired_ticket_drops_what_was_typed_into_a_new_tab() {
    let mut world = World::with_tickets_for(4);
    let _first = world.open("box");
    world.go_offline();
    let mut window = world.launch("box", &world.path("home"));
    window.expect("Connecting to box");
    window.type_keys("echo offline-$((40+4))\r");
    thread::sleep(Duration::from_secs(4));
    world.stop_gate();
    world.start_gate(10_000);
    world.go_online();
    // This tab renews the ticket, or the other one's prompt is up.
    window.expect(PROMPT);
    window.run("true");
    assert!(!window.all().contains("offline-44"));
}

#[test]
fn keys_pressed_at_a_cover_do_not_reach_the_shell() {
    let mut world = World::with_tickets_for(3);
    let mut window = world.open("box");
    let shell = window.pid().parent();
    window.expect("Press Enter to renew");
    world.stop_gate();
    world.start_gate(10_000);
    kill_process(shell, Signal::STOP).unwrap();
    window.type_keys("\r");
    window.expect("Reconnecting to box");
    eventually("link to reconnect", || world.log("link").matches("connected to").count() == 2);
    thread::sleep(Duration::from_millis(200));
    window.type_keys("echo covered-$((40+4))\r");
    thread::sleep(Duration::from_millis(200));
    kill_process(shell, Signal::CONT).unwrap();
    window.expect("\x1b[?1049l");
    window.run("true");
    assert!(!window.all().contains("covered-44"));
}

#[test]
fn new_tabs_run_the_version_that_link_runs() {
    let mut world = World::new();
    let old = world.path("bin/old-limpet");
    fs::copy(LIMPET, &old).unwrap();
    world.stop_link();
    let ready = world.path("laptop/limpet/link.sock");
    fs::remove_file(&ready).unwrap();
    let mut link = world.limpet("laptop");
    let link = Command::new(&old)
        .args(["link", "--laptop", "laptop"])
        .envs(link.env("LIMPET", "").get_envs().filter_map(|(name, value)| Some((name, value?))))
        .stderr(File::create(world.path("link")).unwrap())
        .spawn();
    world.link = Some(link.unwrap());
    eventually("link to start", || ready.exists());
    let mut window = world.open("box");
    window.run("true");
    assert_eq!(fs::read_link(format!("/proc/{}/exe", window.tab.id())).unwrap(), old);
}

/// Replaces link, then opens and closes tabs at random, on a network slow enough for these to overtake each other.
/// `SEED` picks other histories than the usual ones.
#[test]
fn shells_live_exactly_as_long_as_their_tabs() {
    let run = |seed: u64| {
        let mut random = seed;
        let mut below = |n: usize| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (random >> 33) as usize % n
        };
        let mut world = World::new();
        let (first, _second) = (world.open("box"), world.open("box"));
        for mut old in [first, world.open("box")] {
            // On its way when link goes and its successor opens a tab: the list without this one, or word of a new one.
            world.relay.lag.store([100, 300, 600][below(3)], Relaxed);
            let late = (below(2) == 0).then(|| world.launch("box", &world.path("home")));
            old.close();
            thread::sleep(Duration::from_millis([5, 30][below(2)]));
            world.stop_link();
            drop(late);
            world.relay.lag.store(0, Relaxed);
            world.start_link();
            let mut window = world.open("box");
            let shell = window.pid();
            thread::sleep(Duration::from_millis(700));
            assert!(shell.alive(), "seed {seed}: a list from an earlier link ended this shell");
            assert_eq!(world.shells().len(), 1, "seed {seed}: an earlier link started a shell");
        }

        let mut windows = Vec::new();
        let mut story = Vec::new();
        for _ in 0..40 {
            let lag = [0, 50, 150, 400][below(4)];
            world.relay.lag.store(lag, Relaxed);
            if windows.is_empty() || below(5) < 2 {
                story.push(format!("open at {lag} ms"));
                windows.push(world.launch("box", &world.path("home")));
            } else {
                story.push(format!("close at {lag} ms"));
                windows.swap_remove(below(windows.len())).close();
                if windows.is_empty() && below(2) == 0 {
                    eventually("all shells to go", || world.shells().is_empty());
                }
            }
            thread::sleep(Duration::from_millis([0, 20, 150, 500][below(4)]));
        }
        for window in &mut windows {
            window.expect(PROMPT);
            window.run("true");
        }
        for mut window in windows {
            window.close();
        }
        println!("seed {seed}: {story:?}");
        eventually("all shells to go", || world.shells().is_empty());
    };
    let first = env::var("SEED").map_or(0, |seed| seed.parse().unwrap());
    thread::scope(|scope| {
        for seed in first..first + 12 {
            scope.spawn(move || run(seed));
        }
    });
}

#[test]
fn a_new_ticket_ends_the_connection_of_the_old_one() {
    let mut world = World::new();
    let mut old = world.open("box");
    let shell = old.pid();
    // Another link by the same name.
    let ready = world.path("other/limpet/link.sock");
    fs::create_dir(world.path("other")).unwrap();
    world.other_link = Some(world.start("other", &["link", "--laptop", "laptop"], &ready));
    let mut new = world.launch_on("other", "box", &world.path("home"));
    new.expect(PROMPT);
    old.expect("Press Enter to renew");
    shell.wait_until_gone();
    new.run("true");
}

#[test]
fn strangers_cost_little_memory() {
    let world = World::new();
    let gate = world.gate.as_ref().unwrap().id();
    let memory = || {
        let status = fs::read_to_string(format!("/proc/{gate}/status")).unwrap();
        let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:")).unwrap();
        line.trim().strip_suffix(" kB").unwrap().parse::<usize>().unwrap() >> 10
    };
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider).with_protocol_versions(&[&rustls::version::TLS13]);
    let tls = tls.unwrap().with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth();
    let tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let config = quinn::ClientConfig::new(Arc::new(tls));
    let (gate, now) = (SocketAddr::from(([127, 0, 0, 1], world.relay.port)), Instant::now());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let before = memory();
    for _ in 0..1000 {
        let mut endpoint = quinn_proto::Endpoint::new(Arc::default(), None, true, None);
        let (_, mut connection) = endpoint.connect(now, config.clone(), gate, "limpet").unwrap();
        // The first packet has only a part of the greeting, so gate has to wait for more.
        let mut packet = Vec::new();
        let size = connection.poll_transmit(now, 1, &mut packet).unwrap().size;
        socket.send_to(&packet[..size], gate).unwrap();
    }
    // Others still get in, and by then gate has seen all of that.
    world.open("box");
    let used = memory().saturating_sub(before);
    assert!(used < 50, "{used} MB");
}

#[test]
fn starts_beside_another_tab() {
    let world = World::new();
    let mut a = world.open("box");
    let output = a.all();
    let (_, marker) = output.split_once("\x1b]7;kitty-shell-cwd://localhost").unwrap();
    let marker = marker.split_once("\x1b\\").unwrap().0;
    fs::create_dir(world.path("home/project")).unwrap();
    a.type_keys("cd project\r");
    let project = a.run("pwd -P");
    assert!(project.ends_with("/home/project"), "{project}");
    let mut b = world.launch("box", Path::new(marker));
    b.expect(PROMPT);
    assert_eq!(b.run("pwd -P"), project);
    a.close();
    eventually("marker to go", || !Path::new(marker).exists());
}

#[test]
fn paste_into_a_busy_program() {
    let world = World::new();
    let mut window = world.open("box");
    let paste: String = (0..40_000).map(|i| format!("pasted line {i:06} {}\n", "x".repeat(60))).collect();
    let file = world.path("pasted");
    let command = format!("yes | head -c 5000000; head -c {} > {}", paste.len(), file.display());
    window.type_keys(&format!("stty -echo; echo ready-$((40+1)); {command}; stty echo; echo done-$((40+1))\r"));
    window.expect("ready-41");
    // The tty turns carriage returns into newlines, as for real keys.
    window.type_keys(&paste.replace('\n', "\r"));
    window.expect("done-41");
    assert!(fs::read_to_string(file).unwrap() == paste);
}

#[test]
fn two_names_for_one_server() {
    let world = World::new();
    let (mut a, mut b) = (world.open("box"), world.open("box.example"));
    let (shell_a, shell_b) = (a.pid(), b.pid());
    let mut c = world.open("box");
    let shell_c = c.pid();
    c.close();
    shell_c.wait_until_gone();
    a.run("true");
    b.run("true");
    assert!(shell_a.alive() && shell_b.alive());
}

#[test]
fn shell_ignores_an_attach_from_the_past() {
    let world = World::new();
    let mut window = world.open("box");
    window.run("true");
    let socket = world.shells().remove(0);
    let name = socket.file_name().unwrap().to_str().unwrap();
    let mut link = u64::from_str_radix(name.split_once('-').unwrap().0, 16).unwrap();
    // ToShell::Attach, with the link number as a varint.
    let mut frame = vec![1];
    while link >= 0x80 {
        frame.push(link as u8 | 0x80);
        link >>= 7;
    }
    frame.push(link as u8);
    // Tab 0, output 0, not covered, 80 by 24 cells and no pixels, no start.
    frame.extend([0, 0, 0, 80, 24, 0, 0, 0]);
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(&(frame.len() as u32).to_le_bytes()).unwrap();
    stream.write_all(&frame).unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0, "no answer");
    window.run("true");
}

#[test]
fn says_when_the_shell_is_lost() {
    let world = World::new();
    let mut window = world.open("box");
    let shell = Process(window.run("echo $PPID").parse().unwrap());
    shell.kill();
    window.expect("this shell on box is gone");
    window.type_keys("\x1b[<35;10;5M");
    window.type_keys("q");
    assert_eq!(window.exit().code(), Some(1));
}

#[test]
fn says_when_link_is_not_running() {
    let mut world = World::new();
    world.stop_link();
    let mut window = world.launch("box", &world.path("home"));
    window.expect("systemctl --user start limpet-link");
    assert_eq!(window.exit().code(), Some(1));
}
