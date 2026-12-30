# Require libghostty-vt 1.1

Output with a page full of distinct hyperlinks followed by a line deletion aborts
libghostty-vt 1.0.2, which ends the shell and what runs in it. It has been seen
only when history is retained, which is after more than 16 MB of output while
disconnected. 1.1.0 has the fix.

limpet's nixpkgs moves together with that of the machines it runs on, so this
waits for their next regular upgrade. Then sync `flake.lock`, raise the minimum
in `build.rs`, and correct the README, which mentions the bug.
