# feet

A terminal and multiplexer whose scrollback is still there tomorrow. The plan is in [ARCHITECTURE.md](ARCHITECTURE.md).

A session has panes side by side and one above the other. It runs in a window of its own or inside the terminal you
already use, you can leave it and come back, and after the power goes the layout, each pane's history and its
directory come back.

**The saved history is not encrypted and can hold secrets.** See [Secrets](#secrets).

## Install

Linux and Rust 1.89 or newer. `./install` builds offline, so the crates have to be in the cargo cache already; run
`cargo fetch --locked` once on a new machine. The window uses
[lazyUI-rs](https://github.com/Gucixdev/lazyUI-rs), pinned to one commit in `Cargo.toml`. Cargo wants it in the cache
even for a build without the window.

```sh
./install              # builds with the window, puts feet in ~/.local/bin; the one that was there stays as feet.old
./install rollback     # undoes the last install
```

`BINDIR` picks another folder. Sessions that are running keep the binary they were started with. The install also writes
`~/.local/share/applications/feet.desktop`, so menus and settings list feet among the terminals.

## Use

```sh
feet                                # the same as feet window
feet -e frost notes.txt             # a window of its own for one program: nothing is saved, both end together
feet window                         # a window: "default", or default-2, ... when that one is shown already
feet window work                    # a window on the session "work"
feet reopen                         # after a login: every window that was open, each on its session
feet attach work                    # the same session inside this terminal; its programs run on after you leave
feet list                           # name, running or saved, directory
feet kill work                      # ends the session and its programs; what was saved stays
feet wipe work                      # removes what is saved for a session
feet run --session work             # one pane inside this terminal, without a server
feet window work --no-persist       # reads and saves nothing
```

`feet -e` is for a desktop or a script that needs a terminal for a program: all that follows `-e` is the command, the
window's application id is `feet`, and its session (`cmd-1`, `cmd-2`, ...) ends when the window closes. A window made
by `feet` or `feet window` is the other kind: closing it leaves the session running, and the next one shows it again.

A session name is 1 to 64 of `A-Z a-z 0-9 . _ -` and does not start with `.` or `-`. `feet --help` lists everything.

Under finedesktop nothing has to be set up: its own session restore (`restore = on`, the default) starts the windows
again, each on its session. It needs `feet` on the `PATH` finedesktop runs with. A window opened as plain `feet window`
starts itself again as `feet window NAME` so that this works. With `restore = off`, or under another compositor, put an
executable file with the line `exec feet reopen` into the autostart folder (for finedesktop
`~/.config/finedesktop/autostart/`). Having both does not double any window, but finedesktop only places the windows it
started itself, so those `feet reopen` opens first may land elsewhere.

### Keys in a window

| keys | what they do |
|---|---|
| Ctrl+Shift+E, Ctrl+Shift+O | split side by side, one above the other |
| Alt+arrows | move the focus |
| Ctrl+Shift+W | close the pane |
| Ctrl+Shift+C, Ctrl+Shift+V | copy, paste |
| Shift+PageUp, Shift+PageDown, the wheel | scroll |
| mouse | focuses, drags borders, selects; the middle button pastes the selection |

### Keys in an attached session

Another terminal cannot tell Ctrl+Shift+letter from Ctrl+letter, so these come after a prefix, Ctrl+B by default.

| after the prefix | what it does |
|---|---|
| `e` or `%` | split side by side |
| `o` or `"` | split one above the other |
| arrows, Tab | move the focus, focus the next pane |
| Ctrl+arrows | move a border |
| `w` or `x` | close the pane |
| `[` | scroll back (`q` leaves) |
| `d` | detach |
| the prefix again | the prefix key itself |

### Search and control

```sh
feet search error                   # lines with "error" in every pane of every saved session, as session:pane:line: text
feet panes -s work                  # number, * on the focused one, size, directory, title
feet split -s work --stacked        # prints the new pane's number
feet focus -s work 2
feet send -s work -p 2 --enter 'make'
feet capture -s work -p 2 --history # the text of a pane
feet capture -s work --ansi         # the screen row by row, with its colours
feet cursor -s work                 # column and row from 0, shown or hidden
feet start job --size 100x30 -- make   # a session nobody shows; attach later or never
feet resize -s job 60x20            # its size, while nobody shows it
```

A script that drove tmux for this needs only these: `start`, `send`, `capture`, `cursor`, `resize`, `kill`. `send`
types bytes as they are, so keys are written as the escape sequences a terminal would send.

There are no tabs.

## Look and config

Green on black and the bitmap font Misc Fixed 6x13 are built in, so no config file is needed. The one optional file is
`$XDG_CONFIG_HOME/feet/config`, lines of `key = value` and `#` comments: `background`, `foreground`, `accent`, `dim`,
`border`, `border_focused`, `selection_fg`, `selection_bg`, `error`, `color0` to `color15`, `font` (a BDF file, by
default `~/.local/share/fonts/Fixed6x13.bdf`), `shell`, `history_rows`, `history_bytes`, `prefix` (like `C-a`). A bad
line is reported with its number and skipped.

## What survives a restart

Saved: which windows were open and how big, the splits, the rows that scrolled off, what was on each screen, colours
and text attributes, each pane's directory and title. Not saved: running programs. feet never runs a saved command
again. A restored pane shows what was saved, a dim `── restored YYYY-MM-DD HH:MM ──` line, and a new shell in the
directory the old one was in (`$HOME` if that directory is gone).

**Where** a window sits on the screen is decided by the compositor, so `feet reopen` can open windows in another
order. finedesktop's session restore puts a window it starts back on its tag.

| event | what you get back |
|---|---|
| the program ends, the window or terminal is closed, reboot | everything |
| feet crashes or is killed | everything that scrolled off; the screen as it was up to 200 ms before |
| power cut | all but about the last second |

Each pane keeps at most 50 000 stored rows and 64 MiB; the oldest go first, up to 5000 at a time. A line that repeats
three or more times in a row is stored once and comes back with `(repeated N times)` under it; a run of blank lines
comes back as one. Lines are rewrapped when the width changes.

## What clearing erases

| what you do | saved history |
|---|---|
| `clear`, or anything that sends `CSI 3 J` | **erased**, from disk too |
| `clear -x`, Ctrl+L | kept; what was only on the screen is gone |
| `reset` | kept; what was on the screen is gone |
| full-screen programs (vim, htop, less) | what they show is never saved |

With `feet run` the terminal around feet gets the program's output unchanged and keeps its own scrollback by its own
rules, so what you can scroll up to there may differ from what feet saved and restores.

## Secrets

The history holds whatever was printed: passwords, tokens and keys included, if they reached the screen. The files
are **not encrypted**. They are in `$XDG_STATE_HOME/feet/` (by default `~/.local/state/feet/`), with directories
0700 and files 0600, so other users cannot read them. Everything running as you can, so can root, and backups or file
system snapshots may keep copies. Clearing and `feet wipe` delete files without overwriting their blocks: they are not
a secure erase. Use `--no-persist` for work that must leave no trace in feet.

If saving fails (a full disk, for one), feet says so, stops saving and goes on running the program. What is on disk
then may be old and may still hold text you cleared afterwards.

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

## Licence

MIT, see [LICENSE](LICENSE).
