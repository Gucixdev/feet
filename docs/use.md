# Using feet

The longer half of the Use section of the [README](../README.md).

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
