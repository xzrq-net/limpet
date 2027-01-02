# limpet

A remote shell that feels like a local one. Open a ghostty window, tab or split
and it is a shell on another machine; close it and the shell is gone. Laptop
sleep, network changes and expired credentials interrupt a shell without ending
it.

## The idea

A session has exactly one window for its whole life. The window that reconnects
already holds its history, so that is never sent again. A reconnect only has to
deliver what the window missed.

## The pieces

    ghostty -- tab -- link ==QUIC== gate -- shell -- pty
               `-- laptop --'       `----- server -----'

| piece | runs as | job |
|---|---|---|
| **tab** | one process per ghostty surface | copy bytes between the terminal and link |
| **link** | laptop user service | hold tickets, stay connected to each host, remember how far each window has got |
| **gate** | server user service | check tickets, join each stream to its shell |
| **shell** | one server process per tab | own the pty and everything needed to resume |

The outer pieces know terminals and nothing about the network. The two services
in the middle know the network and treat terminal output as opaque bytes. All
four are one binary: `limpet HOST`, `limpet link`, `limpet gate`, `limpet shell`,
plus `limpet enroll`, which ssh runs.

shell is a separate process per tab so that a crash in the terminal library
costs one tab, and so that gate can be upgraded under running shells.

## Lifetime

1. A tab lives as long as its connection to link. If link goes away, tab exits.
2. A shell lives as long as its tab. link lists the tabs it has open, on every
   connect before anything else and again whenever one closes, and gate hangs up
   all other shells belonging to that laptop. link stays connected to a host only
   while it has tabs there, and after that until gate has the final list.

Rule 2 covers tabs closed while offline, crashed tabs, and a restarted link,
which has none of the old tabs. A hangup that cannot be delivered waits for the
next connection; there are no timeouts. So a sleeping laptop keeps its shells
indefinitely, and one that never returns leaves them until the server reboots.

Laptops are told apart by host name, recorded in the ticket, so laptops sharing
a server need different names. Tabs are numbered in the order they open, and the
list says how far link had counted. gate spares anything newer, so a list that
arrives late cannot end a shell started since. The list covers every host that may be the
same server, so two ssh aliases do not end each other's shells. Tabs on servers
known to be others are left out.

A laptop has one ticket at a time, in a file by its name. A restarted link has a
new key, so its ticket replaces that of its predecessor, and gate checks the
ticket before it starts or ends a shell. Whatever the old link still had on its
way is refused. When the new link connects, gate closes the connections of the
old one.

A hangup does what closing a local terminal does: the pty closes and the shell
gets SIGHUP. Processes that deliberately detach from that survive.

When the shell's program exits, shell keeps the final output and exit status
until link has them. The tab then exits with that status. If a shell is gone
without having said why, as after a server reboot, the tab says so and waits for
a key, so that the window's contents are not lost with it.

Restarting link ends every tab, so its unit must not be restarted by a
configuration switch. Restarting gate is an ordinary disconnect: its key and
the tickets are files in `$XDG_RUNTIME_DIR`, its port is fixed, and it finds
running shells by their sockets there.

After an upgrade the old link therefore keeps running for a while. A new tab
finds out which program link runs and becomes that, so the two always match.
link and gate compare a hash of the message definitions when they connect; if it
differs, tabs say so and link keeps trying.

The server must have lingering enabled for the user, or logind removes all of
this when the enrolling ssh logs out.

## Tickets

link makes one keypair when it starts. The private key never leaves its memory.

`ssh HOST limpet enroll LAPTOP PUBLIC_KEY` records the key with an expiry 20
hours away and prints gate's public key and UDP port. QUIC runs over TLS with
both raw public keys pinned. TLS proves who holds the key; gate then looks for a
live ticket for it, and closes the connection with an explicit "expired" code if
there is none, or when it runs out. link does not track expiry itself. A
rebooted server has a new key; link treats the mismatch as an expired ticket.

ssh runs in the foreground of a tab, so touch, PIN and host key prompts work
normally. It bypasses connection sharing, so a ticket always reflects a fresh
authentication. Only one tab per host enrolls at a time; the rest wait and
resume with it, or are offered the prompt if that tab closes. The UDP address is
the `hostname` that `ssh -G HOST` reports.

## Trust

gate may face the internet. Until a peer has shown a ticket, gate reads none of
its messages, logs nothing about it and gives it one stream and five seconds.
When many handshakes are under way at once, new peers first have to prove that
they receive at their address. A flood can still keep others from connecting.

A server gets no more power over the laptop than ssh would give it. link serves
all hosts, so it limits what it holds for each tab, and drops what was queued
for a stream once it gives that stream up. What a server can do is imitate a
cover or ssh's prompts, because they appear in a window that it draws on. The
same goes for programs that run there.

A ticket is as good as the ssh login that got it, but separate from then on:
removing the ssh key does not end it, and sshd's rules and logs do not cover it.
Deleting its file in `$XDG_RUNTIME_DIR/limpet/tickets` ends it within a minute.

Someone who controls the network can make tabs ask for a new ticket and thereby
drop what was typed offline. They gain nothing else, since ssh checks the host.

## Output

Output is a byte stream numbered from zero. link acknowledges bytes once it has
passed them to the tab. shell holds:

- the **tail**: output not yet acknowledged, up to 16 MB
- the **screen**: a libghostty terminal that has consumed everything before the
  tail, and so shows what the window shows

While connected, shell stops reading the pty when its connection stops accepting
data or the tail is full, so a slow link slows the program as a slow terminal
would.

While disconnected, the program must keep running. shell keeps reading, and when
the tail is full its oldest bytes move into the screen, which now also keeps up
to 10,000 lines or about 50 MB of scrollback, ghostty's default.

On reconnect link says how many bytes the window has:

- **Those bytes are still where the tail starts or later.** shell sends the rest
  of the tail. The window cannot tell anything happened.
- **The tail has moved past them.** shell draws a **seam**: the window's screen
  scrolls up into its history, a dim line says output was skipped, and the
  retained scrollback and the screen are drawn below, followed by the tail.
  Nothing already in the window is erased. Some rows may appear twice.

A seam redraws everything instead of patching what is there because programs
that redraw in place (shell line editors, progress bars, inline TUIs) move the
cursor relative to rows they believe exist. One row of disagreement corrupts
output permanently.

Redrawing can take far more bytes than storing the same rows. A seam therefore
draws at most 32 MB of scrollback, the newest, which keeps it within what link
accepts unless the screen alone is absurdly costly.

ghostty alone answers terminal queries. A program that asks while disconnected
waits for the reconnect; a query lost to a seam is never answered.

## Input

Input is numbered and acknowledged the same way once written to the pty. After a
reconnect link resends what the pty has not had, so everything typed arrives
exactly once and in order, however long the connection was gone. There is no
point at which an outage becomes too long for this, so limpet does not pick one.

Two things are not kept:

- What was typed while offline, if the ticket turns out to have expired or the
  host to run another version. By then much may have changed. What was typed
  before the outage is still delivered. This can cut a paste in two or lose the
  answer to a query, if the outage began in just that moment.
- Mouse and focus reports while offline. Answers to terminal queries are kept,
  because a program may be waiting for one.

Keys pressed at a cover never reach the program, since they are not encoded the
way it asked for. The exception is a new tab, whose program has not asked for
anything yet.

After a second offline, every tab of that host shows a red bar along its top. It
is a progress report (OSC 9;4), which ghostty draws over the terminal. Screen,
cursor and keyboard modes stay as the program left them, so that a paste is
still marked as one. The bar can cut an escape sequence short, so shell starts
by replaying the unfinished part, as it does after a cover.

## The cover

When limpet has something to say it covers the window: tab switches to the
alternate screen and draws there. The cover appears

- in every tab when the ticket has expired: "press Enter to renew"
- in every tab when the host runs a version of limpet with another protocol
- in a new tab while its first connection is being made: "connecting"
- in any other covered tab until its shell answers: "reconnecting"

ghostty saves and restores its own cursor and primary screen around this, even
if the window is resized meanwhile. tab only ever *enters* the cover. The way
back comes from shell, because only it knows what the program was doing:

- program on the primary screen: restore modes, leave the alternate screen
- program on the alternate screen: redraw that screen from shell's copy

ghostty forgets one thing when it restores a cursor: that the last line was
exactly full and the next character belongs on a new one. If the window was also
made narrower under the cover, that character overwrites the last one.

link delivers these bytes only once it has all of them, so a connection lost
midway leaves the cover up. The same holds for a seam. Then any half-received
escape sequence is replayed and output continues. To keep the byte count honest,
tab never writes a partial UTF-8 character: it holds the fragment, and drops it
when it draws a cover or the bar because shell will resend it.

## Same directory

ghostty starts a new window, tab or split in the focused surface's directory,
and ignores directories reported by other hosts. link gives each tab an empty
local directory, `$XDG_RUNTIME_DIR/limpet/tabs/HOST/ID`, and tab reports that as
its own. A tab that finds itself started in one asks for its shell to start in
the current directory of shell ID.

## What passes through

Everything ghostty understands, since output is not interpreted on the way:
mouse, alternate screen, kitty keyboard and graphics, clipboard, hyperlinks,
notifications. The limits:

- Content referring to local resources fails, as over ssh. In particular kitty
  graphics must be sent inline, not as a path or shared memory.
- After a seam, or a cover over a full-screen program, images are missing until
  the program redraws them.
- A cover replaces the cursor position saved by DECSC on the primary screen.

## Not included

Session listing and reattaching, panes, several viewers, predictive echo, port
and agent forwarding, image proxying, and a fallback when UDP is blocked.

Reattaching is the likeliest addition. It would replace lifetime rule 2 and
needs scrollback transfer; shells already have ids and reconnecting is already
an attach.

## How it is tested

The resume logic is a pure state machine (`session.rs`) with a second libghostty
terminal standing in for the window. For any output cut anywhere, a window that
reconnects matches one that was never interrupted. Across a seam, no row the
window had is lost and its screen matches shell's.

A window resized while away applies the new size before the output it missed,
like any terminal resized with output still in flight. Programs lay themselves
out again when the new size reaches them.

What becomes of typed input is a second pure state machine (`input.rs`), tested
against a model that remembers when each key was pressed.

End-to-end tests run the real binary as laptop and server in separate runtime
directories, with a stand-in `ssh` and a UDP relay that can drop or delay
traffic. One of them opens and closes tabs and replaces link at random, and
checks that shells live exactly as long as their tabs.
