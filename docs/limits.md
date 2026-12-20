# Limits and tests

## Limits

- The window is drawn by the CPU into shared memory (`wl_shm`). Two measurements (release build): a full repaint of
  320x83 cells at 1920x1080 took 8 to 9 ms in the median and 10 ms at worst. This is only the drawing: programs in a
  pane use the GPU as in any terminal (tried on 2026-12-05 with a small CUDA program under `feet run` and in a pane of a
  session).
- Tried as a window in a virtual machine under finedesktop with software rendering (2026-12-05): typing with the Polish
  layout, splits, focus, borders, selection, copy and paste, the wheel, closing, logging out, and the machine stopped
  without warning. Not tried on a real desktop with its own graphics driver, nor with a real power cut.
- Character widths come from a table made from Unicode 16.0. Combining characters are kept, but emoji built from
  several code points may take a different width than in the terminal around feet.
- Saving slows down bulk output. One measurement from the first version (`feet run`, release build, btrfs): a million
  short lines took 3.2 s saved and 0.4 s with `--no-persist`, with the output thrown away.

## Tests

```sh
cargo test --offline                      # core: libc only
cargo test --offline --features window    # with the window, against a stand-in compositor
```

They run feet on real pseudo-terminals with their own temporary state, runtime and config directories, and never
connect to the running desktop. They need `/bin/sh`, `seq`, `yes`, `head`, `sleep`, `stty`, `clear` and `xkbcli`; the
test that another user is refused also needs `unshare`, `setpriv`, `python3` and a range in `/etc/subuid`. How long
drawing takes is measured by `cargo test --release --offline --features window --test window_parts -- --ignored
--nocapture`.
