# feet

A terminal and multiplexer whose scrollback is still there tomorrow. The plan is in [ARCHITECTURE.md](ARCHITECTURE.md).

So far there is milestone 1: one pane inside the terminal you already use, with saved history. No splits, no detach
and no window of its own yet.

**The saved history is not encrypted and can hold secrets.** See [Secrets](#secrets).

## Build

Linux and Rust 1.89 or newer. The one dependency is `libc`.

```sh
cargo build --release     # target/release/feet
cargo test                # add --offline when libc is already downloaded
```

The tests run feet on real pseudo-terminals, with their own temporary state directories. They need `/bin/sh`,
`seq`, `yes`, `head`, `sleep`, `stty` and `clear`.

## Use

```sh
feet run                            # the session "default", running your $SHELL
feet run --session work             # another session
feet run --session work -- htop     # a command in place of the shell
feet run --no-persist               # reads and saves nothing
feet list                           # name, running or saved, directory
feet wipe work                      # removes what is saved for a session
```

Start a session again and feet prints what was saved, in colour, then a dim `── restored YYYY-MM-DD HH:MM ──` line,
then starts a new shell in the directory the old one was in (`$HOME` if that directory is gone). One feet at a time
can run a session. A session name is 1 to 64 of `A-Z a-z 0-9 . _ -` and does not start with `.` or `-`.

## What survives a restart

Saved: the rows that scrolled off, what was on the screen, colours and text attributes, the current directory and the
title. Not saved: running programs. feet never runs a saved command again.

| event | what you get back |
|---|---|
| the program ends, the terminal is closed, reboot | everything |
| feet crashes or is killed | everything that scrolled off; the screen as it was up to 200 ms before |
| power cut | all but about the last second |

Each session keeps at most 50 000 stored rows and 64 MiB; the oldest go first, up to 5000 at a time. A line that
repeats three or more times in a row is stored once and comes back with `(repeated N times)` under it; a run of blank
lines comes back as one.

## What clearing erases

| what you do | saved history |
|---|---|
| `clear`, or anything that sends `CSI 3 J` | **erased**, from disk too |
| `clear -x`, Ctrl+L | kept; what was only on the screen is gone |
| `reset` | kept; what was on the screen is gone |
| full-screen programs (vim, htop, less) | what they show is never saved |

In this milestone the terminal around feet gets the program's output unchanged and keeps its own scrollback by its
own rules, so what you can scroll up to there may differ from what feet saved and restores.

## Secrets

The history holds whatever was printed: passwords, tokens and keys included, if they reached the screen. The files
are **not encrypted**. They are in `$XDG_STATE_HOME/feet/` (by default `~/.local/state/feet/`), with directories
0700 and files 0600, so other users cannot read them. Everything running as you can, so can root, and backups or file
system snapshots may keep copies. Clearing and `feet wipe` delete files without overwriting their blocks: they are not
a secure erase. Use `--no-persist` for work that must leave no trace in feet.

If saving fails (a full disk, for one), feet says so, stops saving and goes on running the program. What is on disk
then may be old and may still hold text you cleared afterwards.

## Limits of this milestone

- There is no server: closing the terminal ends the program in the pane. What it showed is saved.
- Rows are kept as they were written; nothing is rewrapped after a resize.
- Character widths come from a table made from Unicode 16.0. Combining characters are kept, but emoji built from
  several code points may take a different width than in the terminal around feet.
- Saving slows down bulk output. One measurement (release build, btrfs): a million short lines took 3.2 s saved and
  0.4 s with `--no-persist`, with the output thrown away.

## Licence

MIT, see [LICENSE](LICENSE).
