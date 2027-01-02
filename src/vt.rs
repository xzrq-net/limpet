//! The shell's passive terminal. No effect callbacks are installed, in particular no pty writer.
//! Repaint assumes a cursor addressable within its origin margins and a fresh alternate on next entry.

use std::{
    io::Write,
    ptr::{null, null_mut},
    slice,
};

use anyhow::{Result, ensure};

use crate::wire::Size;

#[allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code, clippy::all)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/vt.rs"));
}
use ffi::*;

fn check(code: GhosttyResult) -> Result<()> {
    ensure!(code == GHOSTTY_SUCCESS, "libghostty-vt error {code}");
    Ok(())
}

// SAFETY: on success, alloc must return an owned buffer allocated
// by Ghostty's default allocator and its initialized length.
unsafe fn allocated(alloc: impl FnOnce(*mut *mut u8, *mut usize) -> GhosttyResult) -> Result<Vec<u8>> {
    let mut ptr = null_mut();
    let mut len = 0;
    check(alloc(&mut ptr, &mut len))?;
    // Ghostty may use null for an empty slice.
    unsafe {
        let bytes = if len == 0 { Vec::new() } else { slice::from_raw_parts(ptr, len).to_vec() };
        ghostty_free(null(), ptr, len);
        Ok(bytes)
    }
}

pub struct Terminal {
    raw: GhosttyTerminal,
    size: Size,
    history: usize,
    /// The most bytes that drawing history may take.
    history_limit: usize,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: new and snapshot each return an exclusively owned terminal.
        unsafe { ghostty_terminal_free(self.raw) }
    }
}

// Match the default continuation limit of the snapshot decoder
// (the maximum APC payload, including the kitty graphics protocol).
const CONTINUATION_LIMIT: usize = 65 << 20;
/// Memory for history, which is what ghostty gives a window by default.
const HISTORY_BYTES: usize = 50_000_000;
/// Bytes for drawing history, so that a redraw stays well within what link accepts (`HELD`). Drawing can take far more
/// than storing: a hyperlink is stored once but written again wherever it resumes.
const HISTORY_LIMIT: usize = 32 << 20;
const CANCEL: &[u8] = b"\x18\x1b\\";
const PRIMARY: &[u8] = b"\x1b[?1049l";
const NORMAL: &[u8] = b"\x1b[?2026l\x1b[?2048l\x1b[?6l\x1b[?69l\x1b[r\x1b[?7h\x1b[4l\x1b[20l\x1b[>4;0m";
const PEN: &[u8] = b"\x1b[0m\x1b]8;;\x1b\\\x1b[0\"q\x0f\x1b(B";
const ATTRIBUTES: u32 = GHOSTTY_FORMATTER_EXTRA_STYLE
    | GHOSTTY_FORMATTER_EXTRA_HYPERLINK
    | GHOSTTY_FORMATTER_EXTRA_PROTECTION
    | GHOSTTY_FORMATTER_EXTRA_CHARSETS;
const REGION: u32 = GHOSTTY_FORMATTER_EXTRA_SCROLLING_REGION | GHOSTTY_FORMATTER_EXTRA_KEYBOARD;
const CURSOR: u32 = GHOSTTY_FORMATTER_EXTRA_CURSOR;

// Screen switches, DECSC and the destructive DECCOLM are operations, not switches to replay.
// Handle origin and horizontal margins before CUP, blink with DECSCUSR.
const ANSI: &[u16] = &[2, 4, 12, 20];
const DEC: &[u16] = &[
    1, 4, 5, 7, 8, 9, 25, 40, 45, 66, 67, 1000, 1002, 1003, 1004, 1005, 1006, 1007, 1015, 1016, 1035, 1036, 1039, 1045,
    2004, 2027, 2031, 2033, 5522, 2048, 2026,
];

impl Terminal {
    pub fn new(size: Size, history: usize) -> Result<Self> {
        ensure!(size.cols > 0 && size.rows > 0, "empty terminal");
        let mut raw = null_mut();
        // SAFETY: valid dimensions, output slot and default allocator.
        unsafe { check(ghostty_terminal_new(null(), &mut raw, size.cols, size.rows))? }
        let mut t = Self { raw, size, history, history_limit: HISTORY_LIMIT };
        t.apply_size(size)?;
        t.set_limit(GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES, CONTINUATION_LIMIT)?;
        t.set_limit(GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, history)?;
        t.retain_history(false)?;
        // Turns images off. The formatter cannot redraw them, and an unfinished one can take hundreds of megabytes.
        let images = 0u64;
        // SAFETY: this option takes a uint64_t copied during the call.
        unsafe {
            check(ghostty_terminal_set(
                raw,
                GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                (&raw const images).cast(),
            ))?
        }
        Ok(t)
    }

    fn set_limit(&mut self, option: GhosttyTerminalOption, value: usize) -> Result<()> {
        // SAFETY: the three limit options used here take a size_t copied during the call.
        unsafe { check(ghostty_terminal_set(self.raw, option, (&raw const value).cast())) }
    }

    pub fn retain_history(&mut self, retain: bool) -> Result<()> {
        // A zero byte limit also discards existing history, even on the inactive primary.
        self.set_limit(GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, if retain { HISTORY_BYTES } else { 0 })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            // SAFETY: vt_write consumes the slice synchronously.
            unsafe { ghostty_terminal_vt_write(self.raw, bytes.as_ptr(), bytes.len()) }
        }
    }

    pub fn resize(&mut self, size: Size) -> Result<()> {
        if self.size == size {
            return Ok(()); // Even a no-op resize ends synchronized output.
        }
        self.apply_size(size)
    }

    fn apply_size(&mut self, size: Size) -> Result<()> {
        ensure!(size.cols > 0 && size.rows > 0, "empty terminal");
        let width = u32::from(size.width_px / size.cols);
        let height = u32::from(size.height_px / size.rows);
        // SAFETY: live terminal, positive cell counts.
        unsafe { check(ghostty_terminal_resize(self.raw, size.cols, size.rows, width, height))? }
        self.size = size;
        Ok(())
    }

    fn snapshot(&self) -> Result<Self> {
        let mut decoder = null_mut();
        let mut raw = null_mut();
        // SAFETY: the encoded buffer outlives the decoder, including on decode failure.
        unsafe {
            let bytes = allocated(|p, n| ghostty_snapshot_encode_alloc(self.raw, null(), p, n))?;
            check(ghostty_snapshot_decoder_new_buf(null(), &mut decoder, bytes.as_ptr(), bytes.len()))?;
            let result = ghostty_snapshot_decoder_decode(decoder, &mut raw);
            ghostty_snapshot_decoder_free(decoder);
            check(result)?;
        }
        let mut copy = Self { raw, ..*self };
        copy.write(CANCEL);
        copy.set_limit(GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES, CONTINUATION_LIMIT)?;
        Ok(copy)
    }

    pub fn continuation(&self) -> Result<Vec<u8>> {
        // SAFETY: live terminal with tracking enabled, default allocator and valid out parameters.
        unsafe { allocated(|p, n| ghostty_terminal_continuation_alloc(self.raw, null(), p, n)) }
    }

    /// Drops an unfinished escape sequence that is too long to replay. What follows is then text here and in the window.
    pub fn limit_continuation(&mut self) {
        if self.continuation().is_err() {
            self.write(CANCEL);
        }
    }

    // SAFETY: callers must match the output type in terminal.h, including any input fields.
    unsafe fn get<T: Default>(&self, field: GhosttyTerminalData) -> Result<T> {
        let mut value = T::default();
        unsafe { check(ghostty_terminal_get(self.raw, field, (&raw mut value).cast()))? }
        Ok(value)
    }

    fn alternate(&self) -> Result<bool> {
        let screen: GhosttyTerminalScreen = unsafe { self.get(GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN)? };
        Ok(screen == GHOSTTY_TERMINAL_SCREEN_ALTERNATE)
    }

    fn scrollback(&self) -> Result<usize> {
        unsafe { self.get(GHOSTTY_TERMINAL_DATA_SCROLLBACK_ROWS) }
    }

    fn mode(&self, ansi: bool, number: u16) -> Result<bool> {
        // ghostty_mode_new is a C inline function.
        let mut config = GhosttyTerminalModeConfig { mode: number | (u16::from(ansi) << 15), value: false };
        unsafe { check(ghostty_terminal_get(self.raw, GHOSTTY_TERMINAL_DATA_MODE, (&raw mut config).cast()))? }
        Ok(config.value)
    }

    fn title(&self) -> Result<&[u8]> {
        // SAFETY: the borrowed title is valid until the next terminal mutation.
        unsafe {
            let title: GhosttyString = self.get(GHOSTTY_TERMINAL_DATA_TITLE)?;
            Ok(if title.len == 0 { &[] } else { slice::from_raw_parts(title.ptr, title.len) })
        }
    }

    fn cursor_shape(&self) -> Result<u8> {
        let mut state = null_mut();
        let mut shape: GhosttyCursorStyle = 0;
        // SAFETY: visual style is a GhosttyCursorStyle. Free the temporary render state on both paths.
        unsafe {
            check(ghostty_render_state_new(null(), &mut state))?;
            let result = check(ghostty_render_state_update(state, self.raw)).and_then(|()| {
                check(ghostty_render_state_get(
                    state,
                    GHOSTTY_RENDER_STATE_DATA_CURSOR_VISUAL_STYLE,
                    (&raw mut shape).cast(),
                ))
            });
            ghostty_render_state_free(state);
            result?;
        }
        let steady = match shape {
            GHOSTTY_CURSOR_STYLE_UNDERLINE => 4,
            GHOSTTY_CURSOR_STYLE_BAR => 6,
            _ => 2,
        };
        Ok(steady - u8::from(self.mode(false, 12)?))
    }

    fn grid(&self, x: u16, y: usize) -> Result<GhosttyGridRef> {
        let point = GhosttyPoint {
            tag: GHOSTTY_POINT_TAG_SCREEN,
            value: GhosttyPointValue { coordinate: GhosttyPointCoordinate { x, y: y.try_into()? } },
        };
        let mut cell = GhosttyGridRef::default();
        // SAFETY: refs are used only during formatting, without mutating the terminal.
        unsafe { check(ghostty_terminal_grid_ref(self.raw, point, &mut cell))? }
        Ok(cell)
    }

    fn format(&self, first: usize, last: usize, extras: u32) -> Result<Vec<u8>> {
        let selection = GhosttySelection {
            start: self.grid(0, first)?,
            end: self.grid(self.size.cols - 1, last)?,
            rectangle: false,
        };
        let mut f = null_mut();
        let vt = GHOSTTY_FORMATTER_FORMAT_VT;
        // Physical rows, including trailing blanks. Join verified wraps in paint.
        let trim = false;
        let unwrap = false;
        // SAFETY: all options have the types in formatter.h. The formatter and selection
        // borrow the same unmodified terminal and are discarded before returning.
        unsafe {
            check(ghostty_formatter_terminal_new(null(), &mut f, self.raw))?;
            let result = (|| {
                check(ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_EMIT, (&raw const vt).cast()))?;
                check(ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_TRIM, (&raw const trim).cast()))?;
                check(ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_UNWRAP, (&raw const unwrap).cast()))?;
                check(ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_SELECTION, (&raw const selection).cast()))?;
                check(ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_EXTRAS, (&raw const extras).cast()))?;
                allocated(|p, n| ghostty_formatter_format_alloc(f, null(), p, n))
            })();
            ghostty_formatter_free(f);
            result
        }
    }

    /// The C formatter has no state-only selection. Format one row twice and subtract
    /// the common prefix. Including modes in both makes CUP relative to the margins
    /// in origin mode, without actually sending the formatter's mode changes.
    fn state(&self, extras: u32) -> Result<Vec<u8>> {
        let row = self.scrollback()?;
        let base = GHOSTTY_FORMATTER_EXTRA_MODES;
        let prefix = self.format(row, row, base)?;
        let mut bytes = self.format(row, row, base | extras)?;
        ensure!(bytes.starts_with(&prefix), "unexpected VT formatter prefix");
        Ok(bytes.split_off(prefix.len()))
    }

    // A wrap flag can outlive the text on either side. Only omit the CRLF if the
    // edge glyph leaves a pending wrap and the next glyph actually consumes it.
    fn join(&self, y: usize, scrolls: bool) -> Result<bool> {
        let edge = self.grid(self.size.cols - 1, y)?;
        let next = self.grid(0, y + 1)?;
        let mut row = 0;
        let mut wraps = false;
        // SAFETY: both refs are live. Both wrap fields are bool outputs.
        unsafe {
            for (r, field) in [(edge, GHOSTTY_ROW_DATA_WRAP), (next, GHOSTTY_ROW_DATA_WRAP_CONTINUATION)] {
                check(ghostty_grid_ref_row(&r, &mut row))?;
                check(ghostty_row_get(row, field, (&raw mut wraps).cast()))?;
                if !wraps {
                    return Ok(false);
                }
            }
        }
        // Scrolling on a print erases the new bottom row in the print's
        // background. CRLF with a reset pen keeps unused cells uncolored.
        if scrolls {
            let mut style = GhosttyStyle::default();
            unsafe { check(ghostty_grid_ref_style(&next, &mut style))? }
            if u32::from(style.bg_color.tag) != GHOSTTY_STYLE_COLOR_NONE {
                return Ok(false);
            }
        }
        let glyph = |r| -> Result<_> {
            let mut cell = 0;
            let mut text = false;
            let mut wide: GhosttyCellWide = 0;
            let mut styled = false;
            // SAFETY: the grid is unchanged. Output types match screen.h.
            unsafe {
                check(ghostty_grid_ref_cell(&r, &mut cell))?;
                check(ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_TEXT, (&raw mut text).cast()))?;
                check(ghostty_cell_get(cell, GHOSTTY_CELL_DATA_WIDE, (&raw mut wide).cast()))?;
                check(ghostty_cell_get(cell, GHOSTTY_CELL_DATA_HAS_STYLING, (&raw mut styled).cast()))?;
            }
            Ok((text, wide, styled))
        };
        let (text, wide, styled) = glyph(edge)?;
        let (continues, next_width, next_styled) = glyph(next)?;
        if !continues || text || self.size.cols < 2 {
            return Ok(text && continues);
        }
        let (previous, width, _) = glyph(self.grid(self.size.cols - 2, y)?)?;
        Ok(match wide {
            // Rewrapping a wide glyph transfers its style to the spacer.
            // A later overwrite can expose that spacer as a visible space.
            GHOSTTY_CELL_WIDE_SPACER_HEAD => {
                next_width == GHOSTTY_CELL_WIDE_WIDE
                    && (previous || width == GHOSTTY_CELL_WIDE_SPACER_TAIL)
                    && styled == next_styled
            }
            GHOSTTY_CELL_WIDE_SPACER_TAIL => width == GHOSTTY_CELL_WIDE_WIDE,
            _ => false,
        })
    }

    /// Where to start drawing: as far back in history as its limits allow.
    fn oldest(&self, active: usize) -> Result<usize> {
        // Limits in libghostty are page-granular. Bound the transfer in physical rows.
        let limit = active.saturating_sub(self.history);
        let (mut first, mut left) = (active, self.history_limit);
        while first > limit {
            let from = first.saturating_sub(100).max(limit);
            let Some(rest) = left.checked_sub(self.format(from, first - 1, 0)?.len()) else { break };
            (first, left) = (from, rest);
        }
        Ok(first)
    }

    fn paint(&self, out: &mut Vec<u8>) -> Result<()> {
        let active = self.scrollback()?;
        let first = self.oldest(active)?;
        let last = active + usize::from(self.size.rows) - 1;
        let rows = self.format(first, last, GHOSTTY_FORMATTER_EXTRA_TABSTOPS)?;
        for (i, line) in rows.split_inclusive(|&b| b == b'\n').enumerate() {
            let y = first + i;
            if y < last
                && let Some(body) = line.strip_suffix(b"\r\n")
                && self.join(y, i + 1 >= self.size.rows as usize)?
            {
                out.extend(body);
            } else {
                out.extend(line);
            }
        }
        Ok(())
    }

    fn cursor(&self) -> Result<(u16, u16, bool)> {
        unsafe {
            Ok((
                self.get(GHOSTTY_TERMINAL_DATA_CURSOR_X)?,
                self.get(GHOSTTY_TERMINAL_DATA_CURSOR_Y)?,
                self.get(GHOSTTY_TERMINAL_DATA_CURSOR_PENDING_WRAP)?,
            ))
        }
    }

    fn margins(&self, out: &mut Vec<u8>) -> Result<()> {
        for number in [69, 6] {
            let suffix = if self.mode(false, number)? { 'h' } else { 'l' };
            write!(out, "\x1b[?{number}{suffix}")?;
        }
        Ok(())
    }

    fn repaint(&self, out: &mut Vec<u8>) -> Result<()> {
        // Restoring a saved pending wrap can print on a cell since erased.
        // Restore DECSC before painting so the screen covers that print.
        let mut copy = self.snapshot()?;
        copy.saved(out)?;
        out.extend(NORMAL);
        out.extend(PEN);
        out.extend(b"\x1b[2J\x1b[H");
        self.paint(out)?;
        out.extend(PEN);
        self.margins(out)?;

        // The formatter reprints the edge glyph for pending wrap. If CUP
        // would clamp to a different row, don't overwrite that row.
        let mut state = self.state(REGION | CURSOR | ATTRIBUTES)?;
        if self.mode(false, 6)? && self.cursor()?.2 {
            copy.write(b"\x1b[?6h");
            copy.write(&state);
            if copy.cursor()? != self.cursor()? {
                state = self.state(REGION | ATTRIBUTES)?;
            }
        }
        out.extend(state);
        self.finish(out)
    }

    fn saved(&mut self, out: &mut Vec<u8>) -> Result<()> {
        // Neither DECSC nor the keyboard stack is in the formatter. Inspect both
        // destructively in a copy. Ghostty's kitty stack has eight slots.
        let mut flags = [0u8; 8];
        for flag in flags.iter_mut().rev() {
            *flag = unsafe { self.get(GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS)? };
            self.write(b"\x1b[<u");
        }
        out.extend(b"\x1b[<8u");
        for flag in flags {
            write!(out, "\x1b[>{flag}u")?;
        }
        self.write(b"\x1b8");
        out.extend(PEN);
        if self.mode(false, 6)? {
            out.extend(b"\x1b[?6h");
        }
        out.extend(self.state(CURSOR | ATTRIBUTES)?);
        out.extend(b"\x1b7");
        Ok(())
    }

    fn finish(&self, out: &mut Vec<u8>) -> Result<()> {
        write!(out, "\x1b[{} q", self.cursor_shape()?)?;
        self.global_state(out)
    }

    fn global_state(&self, out: &mut Vec<u8>) -> Result<()> {
        out.extend(b"\x1b]2;");
        out.extend(self.title()?);
        out.extend(b"\x1b\\");

        // Resets of sibling mouse modes also reset the effective protocol. Send
        // all resets first. Re-enable unsolicited reports and render holds last.
        for enabled in [false, true] {
            let suffix = if enabled { 'h' } else { 'l' };
            for (prefix, modes) in [("", ANSI), ("?", DEC)] {
                for &number in modes {
                    if self.mode(prefix.is_empty(), number)? == enabled {
                        write!(out, "\x1b[{prefix}{number}{suffix}")?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn uncover(&self) -> Result<Vec<u8>> {
        let mut out = CANCEL.to_vec();
        out.extend(NORMAL);
        if self.alternate()? {
            self.repaint(&mut out)?;
        } else {
            // Margins home the cursor. Set them while still on the cover, then
            // let Ghostty restore its own (possibly reflowed) position and keyboard.
            self.margins(&mut out)?;
            out.extend(self.state(REGION)?);
            self.global_state(&mut out)?;
            out.extend(PEN);
            out.extend(PRIMARY);
            // Switching screens closes OSC 8, which DECRC doesn't restore.
            out.extend(self.state(GHOSTTY_FORMATTER_EXTRA_HYPERLINK)?);
        }
        out.extend(self.continuation()?);
        Ok(out)
    }

    pub fn seam(&self) -> Result<Vec<u8>> {
        let mut out = CANCEL.to_vec();
        // The next 1049h clears with the alternate's last background.
        out.extend(PEN);
        out.extend(PRIMARY);
        out.extend(NORMAL);
        out.extend(PEN);
        // ED 22 scrolls existing content into history, including rows below the cursor.
        out.extend(b"\x1b[22J\x1b[H\x1b[2m-- output skipped --\x1b[0m\x1b[22J\x1b[H");
        if self.alternate()? {
            let mut primary = self.snapshot()?;
            primary.write(PRIMARY);
            primary.paint(&mut out)?;
            write!(out, "\x1b[{} q", primary.cursor_shape()?)?;
            primary.saved(&mut out)?;
            out.extend(b"\x1b[?1049h");
            out.extend(NORMAL);
        }
        self.repaint(&mut out)?;
        out.extend(self.continuation()?);
        Ok(out)
    }
}

#[cfg(test)]
impl Terminal {
    pub fn resize_reference(&mut self, size: Size, covered: bool) {
        // Ghostty reflows the primary differently with a saved cursor pin.
        // Model just that save/restore, including its effect on blank rows.
        if covered && self.size != size && !self.alternate().unwrap() {
            let fragment = self.continuation().unwrap();
            self.write(CANCEL);
            self.write(b"\x1b7");
            self.resize(size).unwrap();
            self.write(b"\x1b8");
            self.write(&fragment);
        } else {
            self.resize(size).unwrap();
        }
    }

    pub fn assert_hidden_primary(&self, expected: &Self, history: bool) {
        if self.alternate().unwrap() {
            self.primary().assert_matches(&expected.primary(), history, &[]);
        }
    }

    pub fn wrap_uses_saved_cursor(&self) -> bool {
        // For pending wrap on a blank (e.g. clipped wide glyph), 1.0.2
        // prints a space, saves, erases and restores. This consumes DECSC.
        self.state(CURSOR).unwrap().ends_with(b" \x1b7\x1b[X\x1b8")
    }

    pub fn primary(&self) -> Self {
        let mut t = self.snapshot().unwrap();
        if t.alternate().unwrap() {
            t.write(PRIMARY);
        }
        t
    }

    pub fn archived_rows(&self) -> Vec<Vec<u8>> {
        let copy = self.alternate().unwrap().then(|| self.primary());
        let primary = copy.as_ref().unwrap_or(self);
        (0..primary.scrollback().unwrap() + primary.size.rows as usize)
            .map(|y| primary.format(y, y, 0).unwrap())
            .collect()
    }

    pub fn rows(&self, history: bool) -> String {
        let top = self.scrollback().unwrap();
        let bytes = self.format(if history { 0 } else { top }, top + self.size.rows as usize - 1, 0).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    pub fn assert_matches(&self, expected: &Self, history: bool, held: &[u8]) {
        assert_eq!(self.alternate().unwrap(), expected.alternate().unwrap(), "active screen");
        assert_eq!(visible(&self.rows(history)), visible(&expected.rows(history)), "physical rows");
        assert_eq!(self.cursor().unwrap(), expected.cursor().unwrap(), "cursor x, y, pending wrap");
        let kitty = |t: &Self| unsafe { t.get::<u8>(GHOSTTY_TERMINAL_DATA_KITTY_KEYBOARD_FLAGS).unwrap() };
        assert_eq!(kitty(self), kitty(expected), "kitty keyboard flags");
        let state = |t: &Self| {
            let mut bytes =
                t.state(REGION | GHOSTTY_FORMATTER_EXTRA_STYLE | GHOSTTY_FORMATTER_EXTRA_HYPERLINK).unwrap();
            t.finish(&mut bytes).unwrap();
            String::from_utf8(bytes).unwrap()
        };
        assert_eq!(state(self), state(expected), "pen, margins, title, cursor shape and modes");
        for n in [6, 69] {
            assert_eq!(self.mode(false, n).unwrap(), expected.mode(false, n).unwrap(), "mode {n}");
        }
        let mut continuation = self.continuation().unwrap();
        continuation.extend(held);
        assert_eq!(continuation, expected.continuation().unwrap(), "parser");
    }
}

// Switching screens ends an implicit OSC 8 link. Reopening it allocates a
// fresh internal id. Compare the URL on every cell, ignoring only redundant
// starts of the same implicit link. Explicit ids remain part of the comparison.
#[cfg(test)]
fn visible(rows: &str) -> String {
    let mut link = "";
    let mut out = String::new();
    let mut rest = rows;
    while let Some((text, start)) = rest.split_once("\x1b]8;") {
        out.push_str(text);
        let (target, tail) = start.split_once("\x1b\\").unwrap();
        if link != target || !target.starts_with(';') {
            out.push_str("\x1b]8;");
            out.push_str(target);
            out.push_str("\x1b\\");
        }
        link = target;
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size { cols: 16, rows: 4, width_px: 128, height_px: 64 };

    fn terminal() -> Terminal {
        let mut t = Terminal::new(SIZE, 8).unwrap();
        t.retain_history(true).unwrap();
        t
    }

    #[test]
    fn history_joins_only_live_wraps() {
        let mut t = terminal();
        t.write(b"abcdefghijklmnopqrstuv\r\n1234567890123456abc\r\x1b[K\r\nend\r\n1\r\n2\r\n3");
        let restore = t.seam().unwrap();
        let text = str::from_utf8(&restore).unwrap();
        assert!(text.contains("abcdefghijklmnopqrstuv\r\n1234567890123456\r\n\r\nend"));
        let mut window = terminal();
        window.write(&restore);
        window.assert_matches(&t, false, &[]);
        assert!(window.rows(true).contains("abcdefghijklmnop\r\nqrstuv\r\n1234567890123456\r\n\r\nend"));
    }

    #[test]
    fn pending_wrap_survives_a_seam() {
        for line in ["1234567890123456", "12345678901234界", "123456789012345e\u{301}"] {
            let mut t = terminal();
            t.write(b"\x1b[2;4r\x1b[?6h\x1b[2;1H\x1b[31m");
            t.write(line.as_bytes());
            t.write(b"\x1b[0m\x1b[4h");
            assert!(t.cursor().unwrap().2);
            let mut w = terminal();
            w.write(&t.seam().unwrap());
            w.assert_matches(&t, false, &[]);
            w.write(b"!");
            t.write(b"!");
            w.assert_matches(&t, false, &[]);
        }
    }

    #[test]
    fn stranded_wrap_never_overwrites_the_margin() {
        let mut t = terminal();
        t.write(b"\x1b[?6h1234567890123456\x1b7\x1b[2;4rsecond row\x1b8");
        assert_eq!(t.cursor().unwrap(), (15, 0, true));
        let mut w = terminal();
        w.write(&t.seam().unwrap());
        assert_eq!(w.rows(false), t.rows(false));
    }

    #[test]
    fn overwriting_a_reflowed_wide_glyph_keeps_the_previous_row() {
        let mut t = terminal();
        t.write("\x1b[7m1234567890123界".as_bytes());
        let size = Size { cols: 14, ..SIZE };
        t.resize(size).unwrap();
        let mut w = terminal();
        w.resize(size).unwrap();
        w.write(&t.seam().unwrap());
        for term in [&mut t, &mut w] {
            term.write(b"\x1b[2;1Hx");
        }
        assert_eq!(w.rows(false), t.rows(false));
    }

    #[test]
    fn seam_clears_stale_modes_and_rebuilds_keyboard_stack() {
        let mut t = terminal();
        t.write(b"\x1b[>3u\x1b[>5u\x1b[>9u\x1b[?69h\x1b[3;12s\x1b[2;4r\x1b[?6h\x1b[2;2H\x1b7abc");
        let mut w = terminal();
        w.write(b"\x1b[?25l\x1b[?1003h\x1b[?1006h\x1b[?2004h\x1b[?7l\x1b[4h\x1b[?2026h\x1b[?2048h\x1b[>12u");
        w.write(&t.seam().unwrap());
        w.assert_matches(&t, false, &[]);
        for _ in 0..4 {
            w.write(b"\x1b8\x1b[<u!");
            t.write(b"\x1b8\x1b[<u!");
            w.assert_matches(&t, false, &[]);
        }
    }

    #[test]
    fn primary_cover_uses_ghosttys_saved_cursor_even_after_reflow() {
        let mut t = terminal();
        t.write(b"0123456789");
        let mut reference = terminal();
        reference.write(b"0123456789");
        let size = Size { cols: 10, ..SIZE };
        t.write(crate::session::ENTER_COVER);
        t.resize(size).unwrap();
        reference.resize(size).unwrap();
        t.write(&reference.uncover().unwrap());
        assert_eq!(t.rows(true), reference.rows(true));
        // 1.0.2 clamps the saved pin while the active one reflows.
        assert_eq!(t.cursor().unwrap(), (9, 0, false));
        assert_eq!(reference.cursor().unwrap(), (0, 1, false));
    }

    #[test]
    fn seam_leaves_out_history_too_long_to_draw() {
        let long = || {
            let mut t = Terminal::new(SIZE, 1000).unwrap();
            t.retain_history(true).unwrap();
            t
        };
        let mut t = long();
        for row in 0..900 {
            t.write(format!("\x1b]8;;http://{}/{row}\x1b\\{row:04}\x1b]8;;\x1b\\\r\n", "a".repeat(100)).as_bytes());
        }
        let whole = t.seam().unwrap().len();
        t.history_limit = 30_000;
        let seam = t.seam().unwrap();
        assert!((15_000..32_000).contains(&seam.len()), "{} of {whole} bytes", seam.len());
        let mut w = long();
        w.write(&seam);
        w.assert_matches(&t, false, &[]);
        let (kept, all) = (w.archived_rows(), t.archived_rows());
        let from = kept.iter().position(|row| all.contains(row)).unwrap();
        assert!(all.ends_with(&kept[from..]));

        // The screen itself is always drawn.
        t.history_limit = 0;
        let mut w = long();
        w.write(&t.seam().unwrap());
        w.assert_matches(&t, false, &[]);
    }
}
