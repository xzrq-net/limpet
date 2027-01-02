---
tier: objective
---
# Redraw images after a seam or a cover

When shell redraws a window (after a seam, or after a cover over a full-screen
program), images are missing until the program draws them again. shell's own
terminal has images turned off (`GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT`
is 0 in `src/vt.rs`), and libghostty's formatter does not output them.

To redraw them, shell has to keep them: raise the limit to a fixed budget per
tab, and after painting the text, send each image and its placements again.
libghostty has calls to go through both (`kitty_graphics.h`).

- libghostty-vt 1.0.2 applies its limit to finished images only. An unfinished
  one grew to 400 MB in a test. Find out whether later versions limit it, or
  cap it in shell. This is why images were turned off.
- Budget times tabs is memory on the server for shells that may stay for days.
- Consider bandwidth: a redraw follows a reconnect, often on a poor network, and
  link gives up on a redraw of more than 128 MB (`HELD` in `src/link.rs`). Up to
  65 MB of that may be an unfinished escape sequence and 32 MB scrollback.
- The window may still have the images. Find out whether ghostty keeps them
  through a cover or a seam, so that placements alone would do.
- Placements by Unicode placeholder are text and come back by themselves, once
  the image is there.

The resume tests in `src/session.rs` compare two libghostty terminals and would
have to compare images as well.
