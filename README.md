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

More about using it, in [docs/use.md](docs/use.md): the `-e` window, session names, how windows come back under
finedesktop, the keys in a window and in an attached session, and `search`, `send`, `capture`, `start` for scripts.

## Look and config

Green on black and the bitmap font Misc Fixed 6x13 are built in, so no config file is needed. The one optional file is
`$XDG_CONFIG_HOME/feet/config`, lines of `key = value` and `#` comments: `background`, `foreground`, `accent`, `dim`,
`border`, `border_focused`, `selection_fg`, `selection_bg`, `error`, `color0` to `color15`, `font` (a BDF file, by
default `~/.local/share/fonts/Fixed6x13.bdf`), `shell`, `history_rows`, `history_bytes`, `prefix` (like `C-a`). A bad
line is reported with its number and skipped.

## Secrets

The history holds whatever was printed: passwords, tokens and keys included, if they reached the screen. The files
are **not encrypted**. They are in `$XDG_STATE_HOME/feet/` (by default `~/.local/state/feet/`), with directories
0700 and files 0600, so other users cannot read them. Everything running as you can, so can root, and backups or file
system snapshots may keep copies. Clearing and `feet wipe` delete files without overwriting their blocks: they are not
a secure erase. Use `--no-persist` for work that must leave no trace in feet.

If saving fails (a full disk, for one), feet says so, stops saving and goes on running the program. What is on disk
then may be old and may still hold text you cleared afterwards.

## More

- [docs/use.md](docs/use.md): keys, `-e`, restore under finedesktop, search and control from a script
- [docs/state.md](docs/state.md): what survives a restart, what clearing erases
- [docs/limits.md](docs/limits.md): what was measured and what was not, and how to run the tests
- [ARCHITECTURE.md](ARCHITECTURE.md): the plan

## Licence

MIT, see [LICENSE](LICENSE).
