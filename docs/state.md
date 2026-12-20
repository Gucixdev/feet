# What is saved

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
