//! The screen has consumed [0, start). The tail holds [start, end).
//! Only a disconnected shell may advance start past the window's acknowledgement.

use std::collections::VecDeque;

use anyhow::{Result, ensure};

use crate::{
    vt::Terminal,
    wire::{Overlay, Size},
};

const TAIL: usize = 16 << 20;
const HISTORY: usize = 10_000;

/// ghostty draws a progress report over the terminal, in red for this state. Nothing in the terminal changes except that
/// a sequence cut short is canceled, as is needed for this one to be recognized. Drop an incomplete UTF-8 character first.
pub const SHOW_BAR: &[u8] = b"\x18\x1b\\\x1b]9;4;2\x1b\\";
const HIDE_BAR: &[u8] = b"\x1b]9;4;0\x1b\\";

/// Enter once per cover, after dropping tab's incomplete UTF-8 character.
/// Cancel the parser before switching screens. Switch before homing the cursor.
/// Leave autowrap alone because it also controls primary reflow on resize.
pub const ENTER_COVER: &[u8] = b"\x18\x1b\\\x1b]9;4;0\x1b\\\x1b[?1049h\x1b[?2026l\x1b[?2048l\x1b[?6l\x1b[?69l\x1b[r\
    \x1b[4l\x1b[2l\x1b[?1l\x1b[?66l\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\
    \x1b[?1006l\x1b[?2004l\x1b[=0u\x1b[>4;0m\x1b[?25h\x1b[0m\x1b]8;;\x1b\\\x1b[2J\x1b[H";

pub struct Session {
    screen: Terminal,
    tail: VecDeque<u8>,
    limit: usize,
    start: u64,
    acked: u64,
    attached: bool,
}

pub struct Resume {
    /// Deliver in full before sending any numbered output. A nonempty
    /// restore supersedes any partial UTF-8 still buffered by tab, including
    /// on an uncovered seam. An empty restore leaves that buffer alone.
    pub restore: Vec<u8>,
    /// First byte to request from tail, even when restore was empty.
    pub output: u64,
}

impl Session {
    /// A new session starts detached, ready for its first attach.
    pub fn new(size: Size) -> Result<Self> {
        Self::with_limits(size, TAIL, HISTORY)
    }

    fn with_limits(size: Size, limit: usize, history: usize) -> Result<Self> {
        let screen = Terminal::new(size, history)?;
        Ok(Self { screen, tail: VecDeque::new(), limit, start: 0, acked: 0, attached: false })
    }

    /// Cap the next pty read at this many bytes. Zero means wait for an ack or detach.
    pub fn read_limit(&self) -> usize {
        if self.attached { self.limit - self.tail.len() } else { usize::MAX }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= self.read_limit(), "attached tail full");
        let overflow = (self.tail.len() + bytes.len()).saturating_sub(self.limit);
        if overflow > 0 && self.start == self.acked {
            self.screen.retain_history(true)?;
        }
        let buffered = overflow.min(self.tail.len());
        self.consume(buffered);
        let (skip, keep) = bytes.split_at(overflow - buffered);
        self.screen.write(skip);
        self.start += skip.len() as u64;
        self.tail.extend(keep);
        Ok(())
    }

    fn consume(&mut self, count: usize) {
        let (a, b) = self.tail.as_slices();
        let first = count.min(a.len());
        self.screen.write(&a[..first]);
        self.screen.write(&b[..count - first]);
        self.tail.drain(..count);
        self.start += count as u64;
    }

    /// A contiguous prefix of the remaining output. Empty only at the end.
    pub fn tail(&self, offset: u64) -> Result<&[u8]> {
        ensure!(self.attached, "detached");
        ensure!((self.start..=self.end()).contains(&offset), "offset outside tail");
        let index = (offset - self.start) as usize;
        let (a, b) = self.tail.as_slices();
        Ok(if index < a.len() { &a[index..] } else { &b[index - a.len()..] })
    }

    pub fn end(&self) -> u64 {
        self.start + self.tail.len() as u64
    }

    /// Output that a window is known to have.
    pub fn acked(&self) -> u64 {
        self.acked
    }

    pub fn ack(&mut self, output: u64) -> Result<()> {
        ensure!(self.attached, "detached");
        self.advance(output)
    }

    fn advance(&mut self, output: u64) -> Result<()> {
        ensure!((self.acked..=self.end()).contains(&output), "invalid output acknowledgement");
        if output >= self.start {
            if self.acked < self.start {
                self.screen.retain_history(false)?;
            }
            self.consume((output - self.start) as usize);
        }
        self.acked = output;
        Ok(())
    }

    pub fn detach(&mut self) {
        self.attached = false;
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        self.screen.resize(size)
    }

    pub fn attach(&mut self, output: u64, overlay: Overlay, size: Size) -> Result<Resume> {
        ensure!(!self.attached, "already attached");
        // The final ack may have been lost. Those bytes were drawn at the old size.
        self.advance(output)?;
        self.resize(size)?;
        self.screen.limit_continuation();
        let mut restore = if overlay == Overlay::Bar { HIDE_BAR.to_vec() } else { Vec::new() };
        restore.extend(match overlay {
            _ if output < self.start => self.screen.seam()?,
            Overlay::Nothing => Vec::new(),
            Overlay::Bar => self.screen.continuation()?,
            Overlay::Cover => self.screen.uncover()?,
        });
        // Preparing a seam doesn't acknowledge it. Another attach may need the same history.
        self.attached = true;
        Ok(Resume { restore, output: self.start })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SIZE: Size = Size { cols: 32, rows: 8, width_px: 256, height_px: 128 };

    // link counts bytes passed to tab, even those tab hasn't finished decoding.
    struct Window {
        vt: Terminal,
        output: u64,
        utf8: Vec<u8>,
    }

    impl Window {
        fn new() -> Self {
            let mut vt = Terminal::new(SIZE, 10_000).unwrap();
            vt.retain_history(true).unwrap();
            Self { vt, output: 0, utf8: Vec::new() }
        }

        fn write(&mut self, bytes: &[u8]) {
            self.utf8.extend(bytes);
            let end = match str::from_utf8(&self.utf8) {
                Ok(_) => self.utf8.len(),
                Err(error) => {
                    assert_eq!(error.error_len(), None);
                    error.valid_up_to()
                }
            };
            self.vt.write(&self.utf8[..end]);
            self.utf8.drain(..end);
        }

        fn deliver(&mut self, bytes: &[u8]) {
            self.write(bytes);
            self.output += bytes.len() as u64;
        }

        fn cover(&mut self) {
            self.utf8.clear();
            self.write(ENTER_COVER);
            self.write(b"\x1b]2;offline\x07reconnecting...\r\n\x1b[33mplease wait\x1b[0m\r\n\n\n\n\n\n\n\n\n\n\n");
        }

        fn draw(&mut self, overlay: Overlay) {
            match overlay {
                Overlay::Nothing => {}
                Overlay::Bar => {
                    self.utf8.clear();
                    self.write(&SHOW_BAR.repeat(2));
                }
                Overlay::Cover => self.cover(),
            }
        }

        fn resume(&mut self, resume: Resume) {
            if !resume.restore.is_empty() {
                // A seam also supersedes the unfinished scalar, even without a cover.
                self.utf8.clear();
                self.write(&resume.restore);
            }
            self.output = resume.output;
        }

        fn drain(&mut self, s: &Session) {
            while self.output != s.end() {
                let part = s.tail(self.output).unwrap();
                assert!(!part.is_empty());
                self.deliver(part);
            }
            assert!(s.tail(self.output).unwrap().is_empty());
        }
    }

    fn stream() -> impl Strategy<Value = Vec<u8>> {
        let parts = [
            "line\r\n",
            "abcdef0123456789",
            "abcdefghijklmnopqrstu",
            "你好🦀",
            "e\u{301}o\u{302}",
            "\x1b[1;31mred\x1b[m",
            "\x1b[48;5;24mblue\x1b[K\x1b[m",
            "\x1b[7m",
            "\x1b[0m",
            "\x1b]8;id=a;https://example.org\x1b\\link\x1b]8;;\x1b\\",
            "\x1b[2A\r\x1b[J",
            "\x1b[999;1H\r\n",
            "\x1b[2;6r",
            "\x1b[r",
            "\x1b[4;6H",
            // Keep origin-relative output inside its margins, even across screen switches.
            "\x1b[?6h\x1b[2;4Horigin\x1b[?6l",
            "\x1b[?7l",
            "\x1b[?7h",
            "\x1b[4h",
            "\x1b[4l",
            // Programs initialize the alternate they enter. Stale state there isn't preserved.
            "\x1b[?1049h\x1b[0 q\x1b[<8u\x1b[H\x1b7alt",
            "\x1b[?1049l",
            "\x1b[?1000h\x1b[?1006h",
            "\x1b[?1000l\x1b[?1006l",
            "\x1b[?1004h\x1b[?2004h",
            "\x1b[?1004l\x1b[?2004l",
            "\x1b[?1h\x1b[?25l",
            "\x1b[?1l\x1b[?25h",
            "\x1b[>3u",
            "\x1b[>9u",
            "\x1b[<u",
            "\x1b7",
            "\x1b[5 q",
            "\x1b[4 q",
            "\x1b]2;window 🦀\x07",
            "\x1b[?2026h",
            "\x1b[?2048h",
            "\x1b[?2026l\x1b[?2048l",
            "x\r\n",
            "y\r\n",
            "z\r\n",
            "some more text ",
            "\x1b[38;2;4;15;30m",
            "\x1b[?1049l",
        ];
        prop::collection::vec(prop::sample::select(parts.to_vec()), 1..100).prop_map(|v| {
            let mut alt = false;
            let mut bytes = Vec::new();
            for part in v {
                // An unmatched 1049l is DECRC on primary. A primary cover
                // intentionally replaces that slot. Exercise balanced switches here.
                if part == "\x1b[?1049l" && !alt {
                    continue;
                }
                if part.starts_with("\x1b[?1049") {
                    alt = part.starts_with("\x1b[?1049h");
                }
                bytes.extend(part.as_bytes());
            }
            bytes
        })
    }

    fn overlay() -> impl Strategy<Value = Overlay> {
        prop::sample::select(vec![Overlay::Nothing, Overlay::Bar, Overlay::Cover])
    }

    fn resize() -> impl Strategy<Value = Size> {
        prop_oneof![
            Just(SIZE),
            (20u16..60, 6u16..18).prop_map(|(cols, rows)| Size {
                cols,
                rows,
                width_px: cols * 8,
                height_px: rows * 16
            })
        ]
    }

    #[test]
    fn backpressure_and_offsets() {
        let mut s = Session::with_limits(SIZE, 5, 3).unwrap();
        assert!(s.attach(1, Overlay::Nothing, SIZE).is_err());
        assert_eq!(s.attach(0, Overlay::Nothing, SIZE).unwrap().output, 0);
        assert_eq!(s.read_limit(), 5);
        s.feed(b"abcde").unwrap();
        assert_eq!(s.read_limit(), 0);
        assert!(s.feed(b"f").is_err());
        assert!(s.ack(6).is_err());
        assert_eq!(s.tail(0).unwrap(), b"abcde");
        s.ack(3).unwrap();
        assert_eq!(s.read_limit(), 3);
        assert!(s.ack(2).is_err());
        assert!(s.tail(2).is_err());
        s.feed(b"fgh").unwrap();
        s.detach();
        s.feed(b"ij").unwrap();
        // link delivered two more bytes than its last ack. Exactly at the
        // start of the retained tail there is no seam.
        let resume = s.attach(5, Overlay::Nothing, SIZE).unwrap();
        assert!(resume.restore.is_empty());
        assert_eq!(resume.output, 5);
        assert_eq!(s.read_limit(), 0);
        let mut bytes = Vec::new();
        while bytes.len() < 5 {
            bytes.extend_from_slice(s.tail(5 + bytes.len() as u64).unwrap());
        }
        assert_eq!(bytes, b"fghij");
        s.ack(10).unwrap();
        assert!(s.screen.rows(false).starts_with("abcdefghij"));
    }

    #[test]
    fn retry_retains_history_until_ack_even_on_alternate() {
        let mut s = Session::with_limits(SIZE, 4, 3).unwrap();
        for i in 0..100 {
            s.feed(format!("row{i}\r\n").as_bytes()).unwrap();
        }
        s.feed(b"\x1b[?1049h\x1b[HaltTAIL").unwrap();
        let first = s.attach(0, Overlay::Nothing, SIZE).unwrap();
        let text = str::from_utf8(&first.restore).unwrap();
        assert!(text.contains("output skipped"));
        // 93..99 and one blank row are active. Only the three preceding
        // rows should be sent, even when a page holds many more.
        assert!(!text.contains("row89"));
        assert!(text.contains("row90\r\nrow91\r\nrow92\r\nrow93"));
        assert_eq!(s.tail(first.output).unwrap(), b"TAIL");
        s.detach();
        let retry = s.attach(0, Overlay::Cover, SIZE).unwrap();
        assert_eq!(first.restore, retry.restore);
        assert_eq!(first.output, retry.output);
        s.ack(retry.output).unwrap();
        assert_eq!(s.screen.primary().rows(true), s.screen.primary().rows(false));
        s.detach();
        assert!(s.attach(retry.output, Overlay::Nothing, SIZE).unwrap().restore.is_empty());
    }

    #[test]
    fn every_cut_through_utf8_csi_and_osc() {
        let bytes = "🦀\x1b[1;34m你好\x1b]2;naïve\x1b\\\x1b]8;;https://e.x/\x1b\\link\x1b]8;;\x1b\\!".as_bytes();
        let mut reference = Window::new();
        reference.deliver(bytes);
        for (cut, overlay) in (0..=bytes.len()).flat_map(|cut| [(cut, Overlay::Bar), (cut, Overlay::Cover)]) {
            let mut s = Session::new(SIZE).unwrap();
            let mut w = Window::new();
            s.attach(0, Overlay::Nothing, SIZE).unwrap();
            s.feed(&bytes[..cut]).unwrap();
            w.deliver(&bytes[..cut]);
            s.ack(w.output).unwrap();
            s.detach();
            w.draw(overlay);
            s.feed(&bytes[cut..]).unwrap();
            w.resume(s.attach(w.output, overlay, SIZE).unwrap());
            w.drain(&s);
            w.vt.assert_matches(&reference.vt, true, &[]);
        }
    }

    #[test]
    fn lost_ack_precedes_resize() {
        let mut s = Session::new(SIZE).unwrap();
        let mut w = Window::new();
        let mut reference = Window::new();
        let new = Size { cols: 23, ..SIZE };
        let before = b"abcdefghijklmnopabcdefghijklmnop\x1b[?1049h\x1b[Habcdefghijklmnopqrstuvwxyz";
        s.attach(0, Overlay::Nothing, SIZE).unwrap();
        s.feed(before).unwrap();
        w.deliver(before);
        reference.deliver(before);
        s.detach();
        w.cover();
        w.vt.resize(new).unwrap();
        reference.vt.resize(new).unwrap();
        w.resume(s.attach(w.output, Overlay::Cover, new).unwrap());
        w.vt.assert_matches(&reference.vt, true, &[]);
        w.vt.primary().assert_matches(&reference.vt.primary(), true, &[]);
    }

    #[test]
    fn survives_an_endless_sequence() {
        for overlay in [Overlay::Nothing, Overlay::Bar, Overlay::Cover] {
            let mut s = Session::with_limits(SIZE, 1 << 20, 100).unwrap();
            let mut window = Window::new();
            window.resume(s.attach(0, Overlay::Nothing, SIZE).unwrap());
            s.feed(b"before\r\n\x1b_G").unwrap();
            for _ in 0..70 {
                window.drain(&s);
                s.ack(window.output).unwrap();
                s.feed(&[b'a'; 1 << 20]).unwrap();
            }
            window.drain(&s);
            s.detach();
            window.draw(overlay);
            window.resume(s.attach(window.output, overlay, SIZE).unwrap());
            s.feed(b"\x1b\\\r\nafter").unwrap();
            window.drain(&s);
            s.ack(window.output).unwrap();
            window.vt.assert_matches(&s.screen, false, &[]);
        }
    }

    proptest! {
        #[test]
        fn repeated_disconnects(
            limit in 1usize..65,
            steps in prop::collection::vec((0usize..90, any::<u8>(), overlay(), any::<bool>()), 2..30),
        ) {
            let mut s = Session::with_limits(SIZE, limit, 5).unwrap();
            let mut w = Window::new();
            let mut reference = Window::new();
            let mut drawn = Overlay::Nothing;
            for (n, fraction, overlay, lose) in steps {
                let pending: Vec<_> = (0..n).map(|i| b'a' + (i % 26) as u8).collect();
                s.feed(&pending).unwrap();
                reference.deliver(&pending);
                if drawn == Overlay::Nothing {
                    w.draw(overlay);
                    drawn = overlay;
                }
                let resume = s.attach(w.output, drawn, SIZE).unwrap();
                assert_eq!(resume.output, w.output.max(reference.output.saturating_sub(limit as u64)));
                assert_eq!(!resume.restore.is_empty(), drawn != Overlay::Nothing || resume.output > w.output);
                assert_eq!(s.read_limit() as u64 + s.end() - resume.output, limit as u64);
                if !lose {
                    w.resume(resume);
                    drawn = Overlay::Nothing;
                    w.drain(&s);
                    assert_eq!(w.output, reference.output);
                    w.vt.assert_matches(&reference.vt, false, &[]);
                    let received = s.end() - s.acked;
                    s.ack(s.acked + received * u64::from(fraction) / 255).unwrap();
                }
                s.detach();
            }
            w.resume(s.attach(w.output, drawn, SIZE).unwrap());
            w.drain(&s);
            w.vt.assert_matches(&reference.vt, false, &[]);
        }

        #[test]
        fn within_tail(
            bytes in stream(), cut in any::<prop::sample::Index>(), ack in any::<prop::sample::Index>(),
            overlay in overlay(), size in resize(), losses in 0..3,
        ) {
            let cut = cut.index(bytes.len() + 1);
            let mut s = Session::with_limits(SIZE, bytes.len(), 5).unwrap();
            let mut window = Window::new();
            let mut uninterrupted = Window::new();
            s.attach(0, Overlay::Nothing, SIZE).unwrap();
            s.feed(&bytes[..cut]).unwrap();
            window.deliver(&bytes[..cut]);
            uninterrupted.deliver(&bytes[..cut]);
            s.ack(ack.index(cut + 1) as u64).unwrap();
            s.detach();
            s.feed(&bytes[cut..]).unwrap();
            window.draw(overlay);
            window.vt.resize(size).unwrap();
            uninterrupted.vt.resize_reference(size, overlay == Overlay::Cover);
            for _ in 0..losses {
                s.attach(window.output, overlay, size).unwrap();
                s.detach();
            }
            let resume = s.attach(window.output, overlay, size).unwrap();
            assert_eq!(resume.restore.is_empty(), overlay == Overlay::Nothing);
            assert_eq!(resume.output, cut as u64);
            window.resume(resume);
            assert_eq!(window.utf8, uninterrupted.utf8);
            window.vt.assert_matches(&uninterrupted.vt, true, &[]);
            window.drain(&s);
            uninterrupted.deliver(&bytes[cut..]);
            window.vt.assert_matches(&uninterrupted.vt, true, &[]);
            // If output ends on the alternate, compare the hidden primary too.
            window.vt.assert_hidden_primary(&uninterrupted.vt, true);
        }

        #[test]
        fn overflow(
            prefix in stream(), missed in stream(), cut in any::<prop::sample::Index>(),
            ack in any::<prop::sample::Index>(), overlay in overlay(), size in resize(),
            limit in 1usize..64, losses in 0..3,
        ) {
            let cut = cut.index(prefix.len() + 1);
            let mut s = Session::with_limits(SIZE, limit, 5).unwrap();
            let mut window = Window::new();
            s.attach(0, Overlay::Nothing, SIZE).unwrap();
            for part in prefix[..cut].chunks(limit) {
                s.ack(window.output).unwrap();
                s.feed(part).unwrap();
                window.deliver(part);
                s.ack(window.output - ack.index(part.len() + 1) as u64).unwrap();
            }
            s.detach();
            s.feed(&prefix[cut..]).unwrap();
            s.feed(&missed).unwrap();
            if s.end() <= window.output + limit as u64 {
                s.feed(&[b'.'; 64]).unwrap();
            }
            window.draw(overlay);
            window.vt.resize(size).unwrap();
            let mut before = window.vt.archived_rows();
            for _ in 0..losses {
                s.attach(window.output, overlay, size).unwrap();
                s.detach();
            }
            let resume = s.attach(window.output, overlay, size).unwrap();
            assert_eq!(resume.output, s.end() - limit as u64);
            window.resume(resume);
            window.vt.assert_matches(&s.screen, false, &window.utf8);
            // A blank right-edge reprint consumes DECSC. Only the later
            // DECRC probe is inapplicable, all screen and mode checks stand.
            let saved = !s.screen.wrap_uses_saved_cursor();
            let after = window.vt.archived_rows();
            // ED 22 doesn't archive unused blank rows below the last occupied row.
            while before.last().is_some_and(Vec::is_empty) {
                before.pop();
            }
            assert!(after.starts_with(&before), "{before:?} -> {after:?}");
            window.vt.assert_hidden_primary(&s.screen, false);
            window.drain(&s);
            s.ack(window.output).unwrap();
            window.vt.assert_matches(&s.screen, false, &[]);
            if saved {
                window.vt.write(b"\x1b8");
                s.screen.write(b"\x1b8");
            }
            window.vt.write(b"\x1b[<u!");
            s.screen.write(b"\x1b[<u!");
            window.vt.assert_matches(&s.screen, false, &[]);
        }
    }
}
