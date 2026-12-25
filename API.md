# Scripting API

This is the full reference for the ttmux scripting commands. Use it to drive
a running session from a shell script, a Makefile, or a coding agent.

The mental model is one sentence: a command is the same thing a key binding
is. Both make the same change to the running app. Anything a key does, a
command can do, and `ttmux run` reaches the actions that have no command of
their own.

The names and short flags follow tmux, so a tmux script mostly runs
unchanged.

Three ways to reach these commands:

- `ttmux <command>` from a shell, inside or outside a pane.
- <kbd>ctrl+t</kbd> <kbd>:</kbd> inside ttmux. Tab completes a command or a
  flag, and the row above shows its usage.
- `ttmux list-commands --json` for an agent that wants the whole API first.

`ttmux <command> --help` prints one command. `--help`, `list-commands` and
`list-sessions` need no running session. Use `--help`, not `-h`:
`split-window` and `join-pane` read `-h` as `--horizontal`.

## How a command is addressed

Every command goes to one session. The session is the one `$TTMUX_SESSION`
names. Every pane already has it set, so a script inside a pane needs no
target. Outside a pane the default is `main`; set `TTMUX_SESSION=work` to
reach another.

Inside the session, `-t` picks what the command acts on:

| Command takes | What `-t` accepts | With no `-t` |
|---|---|---|
| A pane | a pane id from `list-panes`, such as `%3` or plain `3` | the pane the script runs in, else the focused pane |
| A window | a window number counted from 1, or a window name | the window the script runs in, else the current window |

The pane a script runs in is `$TTMUX_PANE`, which every pane has set, the
way tmux sets `$TMUX_PANE`. So a script that captures or splits "its own"
pane keeps working while you click around in other panes. From a shell
outside ttmux, from a pane of another session, or from the <kbd>:</kbd>
line, there is no such pane and the focused one is used.

`split-window`, `new-window` and `break-pane` print what they made: the new
pane's id, or the new window's number. Capture it instead of guessing:

```
pane=$(ttmux split-window -h)
ttmux send-keys -t "$pane" 'make test' Enter
```

Every short flag has a long spelling. `-t` is `--target`, and `-s` is
`--source`. The value can follow the flag or join it with `=`, so
`--target %2` and `--target=%2` are the same. Flag order does not matter.

## Output and exit codes

A command prints a human table by default. Where `--json` is offered, it
prints machine-readable JSON instead. Errors go to stderr with a `ttmux:`
prefix.

| Exit code | Meaning |
|---|---|
| 0 | the command ran |
| 1 | the command failed, for example no such pane |
| 2 | the arguments are wrong, and nothing ran |
| 3 | no session is listening |

## Panes

### send-keys

```
ttmux send-keys [-t PANE] [-l] KEY...
```

Type into a pane, as if the keys were pressed there.

A word is a key name such as `Enter` or `C-c` when it matches one. Otherwise
ttmux types the word character by character. Both `C-c` and `ctrl+c` work.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-l`, `--literal` | send the words as text, even when one is a key name |

```
ttmux send-keys 'make test' Enter
ttmux send-keys --target %2 C-c
ttmux send-keys -l Enter
```

### capture-pane

```
ttmux capture-pane [-t PANE] [-S [LINE]] [-p]
```

Print what a pane shows, for reading a build or a test run. Trailing blank
lines are dropped.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the caller's pane, else the focused one |
| `-S`, `--start [LINE]` | include scrollback. Bare `-S` or `-S -` is all of it, as in tmux. `-S -50` is the 50 lines above the screen |
| `-p`, `--print` | print to stdout, which this command always does. Accepted so a tmux script runs as written |

```
ttmux capture-pane
ttmux capture-pane -t %2 -S -
ttmux capture-pane -p -S -50
```

### split-window

```
ttmux split-window [-t PANE] [-h] [-v] [-d] [COMMAND]
```

Split a pane in two, and print the new pane's id, such as `%2`. The new
pane takes the focus, unless `-d` is given. A pane too small to split is an
error.

With `COMMAND`, the new pane runs it through your shell with `-c` instead of
starting an interactive shell, as tmux does. The pane closes when the
command exits. Give the flags before `COMMAND`: the words after it are its
own. Put `--` before a command that starts with `-`.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-h`, `--horizontal` | side by side |
| `-v`, `--vertical` | one above the other, the default as in tmux |
| `-d`, `--detached` | leave focus where it is instead of moving to the new one |

```
ttmux split-window -h
ttmux split-window -d -t %1 -v
ttmux split-window -h 'tail -f log/dev.log'
```

### select-pane

```
ttmux select-pane [-t PANE] [-L] [--next] [-l] [--where @NAME=VALUE]
```

Focus a pane, by id or by direction. Give a target or a direction, but not
both. Moving in a direction prefers the pane you came from, so left then
right goes back where you were, as in tmux. `last-pane` is the same as
`select-pane -l`. `--where` focuses the first pane whose
[pane option](#set-option) has that value, looked up when it runs, so a
binding such as `"alt+3" = "command select-pane --where @slot=3"` keeps
up as panes come and go.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-L`, `--left` | focus the pane to the left, and `-R`, `-U`, `-D` for the rest |
| `--next` | focus the next pane in order, or `--prev` for the one before |
| `-l`, `--last` | focus the pane that had focus before this one |
| `--where @NAME=VALUE` | focus the first pane whose @option has that value |

```
ttmux select-pane -t %3
ttmux select-pane -R
ttmux select-pane -l
ttmux select-pane --where @slot=3
```

### resize-pane

```
ttmux resize-pane [-t PANE] [-L] [-Z] [N]
```

Grow a pane, or zoom it to fill the window. `N` is the number of cells, and
the default is 2.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-L`, `--left` | the edge to push, and `-R`, `-U`, `-D` for the rest |
| `-Z`, `--zoom` | toggle zoom instead of resizing |

`-Z` zooms the pane `-t` names, and the focus moves to it. A zoomed pane
nobody is typing into is not what the command asked for.

```
ttmux resize-pane -R 10
ttmux resize-pane -Z
ttmux resize-pane -t %2 -Z
```

### swap-pane

```
ttmux swap-pane [-s PANE] [-t PANE]
```

Exchange the places of two panes.

| Flag | Meaning |
|---|---|
| `-s`, `--source PANE` | the pane to move. Default is the focused one |
| `-t`, `--target PANE` | the pane to swap it with |

```
ttmux swap-pane -s %1 -t %2
```

### join-pane

```
ttmux join-pane [-s PANE] [-t WINDOW] [-h]
```

Move a pane into another window. `move-pane` is another spelling of this
command.

| Flag | Meaning |
|---|---|
| `-s`, `--source PANE` | the pane to move. Default is the focused one |
| `-t`, `--target WINDOW` | the window to move it into, by number or name. Default is the window the script runs in, else the current one |
| `-h`, `--horizontal` | place it side by side rather than below |

```
ttmux join-pane -s %4 -t 1 -h
```

### break-pane

```
ttmux break-pane [-t PANE]
```

Move a pane into a new window of its own, and print that window's number.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |

```
ttmux break-pane
ttmux break-pane -t %2
```

### rename-pane

```
ttmux rename-pane [-t PANE] NAME
```

Name a pane. The name outlives any title the program sets.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |

```
ttmux rename-pane build
ttmux rename-pane -t %2 logs
```

### kill-pane

```
ttmux kill-pane [-t PANE]
```

Close a pane.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |

```
ttmux kill-pane -t %3
```

### respawn-pane

```
ttmux respawn-pane [-t PANE] [-k] [COMMAND]
```

Start a pane's program again in the same tile. The pane keeps its id, its
title and its `@` options. With no COMMAND, the pane runs what it first ran,
in the directory it first started in. A pane whose program still runs is left
alone unless `-k` is given. Set `general.remain-on-exit = true` to keep panes
on screen after their program exits, so that they can be respawned.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-k`, `--kill` | kill the program first if it still runs |

```
ttmux respawn-pane -t %3
ttmux respawn-pane -k -- htop
```

### open-file

```
ttmux open-file [-t PANE] PATH
```

Show a file beside a pane. This is what an option-click on a path in a pane
does. A relative PATH is looked for in the pane's directory, then in each
parent directory up to the root of the repository. The `[open]` table in the
config gives the command and the place for the new pane. The new pane gets the
`@opened-from` option with the id of the first pane. The next file from the
same pane replaces the file in that pane.

On a remote pane, the command goes to the far server. The far server looks for
the file there and uses its own `[open]` table. The far server does not send a
reply, so a file that is not there gives no error.

| Flag | Meaning |
|---|---|
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |

```
ttmux open-file docs/plan.md
ttmux open-file -t %2 src/main.rs
```

### list-panes

```
ttmux list-panes [-a] [--json] [-F FORMAT]
```

One line per pane. The JSON and `-F` forms also give each pane's process id
and working directory, as `pid` and `cwd`, and `dead`, which is true when the
pane's program has exited and `remain-on-exit` kept it.

| Flag | Meaning |
|---|---|
| `-a`, `--all` | every window, not only the current one |
| `--json` | print JSON instead of a table |
| `-F`, `--format FORMAT` | print one line per pane, filling in `#{field}`. See [Formats](#formats) |

```
ttmux list-panes
ttmux list-panes -a --json
ttmux list-panes -F '#{pane_id} #{pane_title}'
```

## Windows

### new-window

```
ttmux new-window [-n NAME] [-d] [COMMAND]
```

Open a window, focus it unless `-d` is given, and print its number. With
`COMMAND`, the window's pane runs it instead of a shell, as `split-window`
does.

| Flag | Meaning |
|---|---|
| `-n`, `--name NAME` | name it as it is created |
| `-d`, `--detached` | leave focus where it is instead of moving to the new one |

```
ttmux new-window -n logs
ttmux new-window -n top htop
ttmux new-window -d -n build make
```

### select-window

```
ttmux select-window [-t WINDOW] [-n]
```

Focus a window.

| Flag | Meaning |
|---|---|
| `-t`, `--target WINDOW` | the window to act on, by number from 1 or by name. Default is the current one |
| `-n`, `--next` | the next window, `-p` the one before, `-l` the last one |

```
ttmux select-window -t 2
ttmux select-window -t logs
ttmux select-window -n
```

### connect

```
ttmux connect HOST
```

Show the windows of the ttmux session on another host, as if they were
local. ttmux runs `ssh HOST ttmux proxy`, which talks to the session socket
that is already there; no port is opened on either host. ssh runs with
`BatchMode`, so the host must let you in without a prompt: run `ssh HOST`
once by hand first if it asks for anything. The remote session is the one
named `main`, and it needs this version of ttmux (`ttmux upgrade` it).

The remote windows appear as tabs next to your own. Keys, splits and closes
go to the remote panes. If the link drops, their names are struck through
and ttmux reconnects on its own. Once a link has worked, ttmux keeps
trying until you `disconnect`, and `ttmux upgrade` connects again. The key is `ctrl+t g`.

Each connect, drop and retry goes in the session log, `main.log` in the
socket directory (`$XDG_RUNTIME_DIR/ttmux-UID` or `$TMPDIR/ttmux-UID`).
For more, turn on `general.debug` in the settings screen or with
`ttmux set-option general.debug true`. It takes effect at once, and the
log then also gets what ssh says and each list of windows the far side
sends.

```
ttmux connect macmini
ttmux connect me@build.local
```

### disconnect

```
ttmux disconnect HOST
```

Stop showing a host's windows. They keep running there.

```
ttmux disconnect macmini
```

### rename-window

```
ttmux rename-window [-t WINDOW] NAME
```

Name a window.

| Flag | Meaning |
|---|---|
| `-t`, `--target WINDOW` | the window to act on, by number from 1 or by name. Default is the current one |

```
ttmux rename-window build
```

### swap-window

```
ttmux swap-window [-s WINDOW] [-t WINDOW]
```

Exchange the places of two windows.

| Flag | Meaning |
|---|---|
| `-s`, `--source WINDOW` | the window to move, by number or name. Default is the current one |
| `-t`, `--target WINDOW` | the window to swap it with |

```
ttmux swap-window -s 1 -t 3
```

### move-window

```
ttmux move-window [-s WINDOW] [-t N]
```

Renumber a window, sliding the others along.

| Flag | Meaning |
|---|---|
| `-s`, `--source WINDOW` | the window to move, by number or name. Default is the current one |
| `-t`, `--target N` | the position it takes |

```
ttmux move-window -s 3 -t 1
```

### select-layout

```
ttmux select-layout NAME
```

Arrange the panes. `NAME` is `even-horizontal`, `even-vertical`,
`main-vertical`, or `main-horizontal`.

This command takes no flags.

```
ttmux select-layout main-vertical
```

### kill-window

```
ttmux kill-window [-t WINDOW]
```

Close a window and every pane in it.

| Flag | Meaning |
|---|---|
| `-t`, `--target WINDOW` | the window to act on, by number from 1 or by name. Default is the current one |

```
ttmux kill-window -t 2
```

### list-windows

```
ttmux list-windows [--json] [-F FORMAT]
```

One line per window.

| Flag | Meaning |
|---|---|
| `--json` | print JSON instead of a table |
| `-F`, `--format FORMAT` | print one line per window, filling in `#{field}`. See [Formats](#formats) |

```
ttmux list-windows --json
ttmux list-windows -F '#{window_index}:#{window_name}'
```

## Session

### list-sessions

```
ttmux list-sessions [--json]
```

One line per session on this machine.

| Flag | Meaning |
|---|---|
| `--json` | print JSON instead of a table |

```
ttmux list-sessions
```

### doctor

```
ttmux doctor
```

Show why panes in this session cannot unlock the keychain or show a
permission prompt. The report gives the macOS audit session of the server, and
the process that macOS holds responsible for its permission checks. If that
process is gone, run `ttmux upgrade` in a live terminal.

This command takes no flags.

```
ttmux doctor
```

### display-message

```
ttmux display-message TEXT
```

Show text in the status bar.

This command takes no flags.

```
ttmux display-message 'tests passed'
```

### show-options

```
ttmux show-options [--json] [KEY]
```

Print the config, or one dotted key of it.

| Flag | Meaning |
|---|---|
| `--json` | print JSON instead of a table |

```
ttmux show-options
ttmux show-options appearance.gap
```

### set-option

```
ttmux set-option [-p] [-t PANE] [-u] KEY [VALUE]
```

Write one dotted key into the config file, which reloads at once. The key
must already exist, so a typo is an error and not a dead setting. A binding
is the exception: `keys.<chord>` takes any chord you invent, dots included.

The value is written back through the config file, so ttmux rewrites the
whole file. Comments you wrote in it are lost, and the keys come back in
alphabetical order. The settings screen keeps both. Keep the file in version
control if the comments matter.

A key that starts with `@` is a pane option instead, as tmux's
`set-option -p` has them. It is a string kept on the pane, not in the
config file, and it goes when the pane closes. `list-panes` shows it under
`options` in its JSON, and as `#{@name}` in a format. `-u` removes one.

| Flag | Meaning |
|---|---|
| `-p`, `--pane` | set an @option on a pane instead, kept until the pane closes |
| `-t`, `--target PANE` | the pane to act on. Default is the focused one |
| `-u`, `--unset` | remove a pane's @option |

Give the flags before the key, so a binding's value can hold flags of its
own.

```
ttmux set-option appearance.border-style divider
ttmux set-option appearance.gap 1
ttmux set-option 'keys.ctrl+t g' toggle-zoom
ttmux set-option -p -t %3 @slot 3
ttmux list-panes -F '#{pane_id} #{@slot}'
```

### list-keys

```
ttmux list-keys [--json]
```

Every key binding and the action it runs.

| Flag | Meaning |
|---|---|
| `--json` | print JSON instead of a table |

```
ttmux list-keys --json
```

### list-commands

```
ttmux list-commands [--json]
```

Every scripting command, its flags and its examples.

| Flag | Meaning |
|---|---|
| `--json` | print JSON instead of a table |

```
ttmux list-commands --json
```

### run

```
ttmux run ACTION...
```

Run any key-binding action by name, such as `toggle-zoom`. This reaches the
actions that have no command of their own. `ttmux list-keys` prints the
names.

It also works the other way: the `command` action runs a scripting command
line, so a key can do anything a script can. Bind
`"ctrl+t g" = "command select-pane --where @slot=3"` and the pane is looked
up each time the key is pressed.

This command takes no flags.

```
ttmux run toggle-zoom
ttmux run 'select-tab 2'
```

## Formats

`-F` on `list-panes` and `list-windows` prints one line per row. Each
`#{field}` is replaced by that field of the row's JSON. A flag prints as `1`
or `0`, and an unknown field prints as nothing, as in tmux.

tmux's names work too, so a tmux format string runs as written:

| Row | JSON field | tmux name |
|---|---|---|
| pane | `id` | `pane_id` |
| pane | `title` | `pane_title` |
| pane | `width`, `height` | `pane_width`, `pane_height` |
| pane | `active` | `pane_active` |
| pane | `window` | `window_index` |
| pane | `window_name`, `window_active` | the same |
| pane | `pid` | `pane_pid` |
| pane | `cwd` | `pane_current_path` |
| pane | `dead` | `pane_dead` |
| pane | `options` | `@name`, one option each |
| window | `index` | `window_index` |
| window | `name` | `window_name` |
| window | `panes` | `window_panes` |
| window | `active` | `window_active` |
| window | `zoomed` | `window_zoomed_flag` |

`-F` and `--json` do not combine. Use `--json` when a field could hold a
tab or a newline.

## Recipes

### Run a build in a second pane and read the result

```
build=$(ttmux split-window -h)
ttmux send-keys -t "$build" 'make check' Enter
sleep 60
ttmux capture-pane -t "$build" -S - > /tmp/build.log
ttmux display-message 'build log is in /tmp/build.log'
```

### Set up a three-pane workspace in one script

```
#!/bin/sh
ttmux new-window -n work
unset TTMUX_PANE  # from here on, act on the new window and not on this pane
ttmux rename-pane editor
server=$(ttmux split-window -h 'npm run dev')
ttmux rename-pane -t "$server" server
logs=$(ttmux split-window -v 'tail -f log/dev.log')
ttmux rename-pane -t "$logs" logs
ttmux select-layout main-vertical
ttmux select-pane -L
```

### Drive a long-running agent pane and watch for output

```
#!/bin/sh
agent=$(ttmux split-window -v)
ttmux rename-pane -t "$agent" agent
ttmux send-keys -t "$agent" 'claude' Enter
ttmux send-keys -t "$agent" 'fix the failing test' Enter
while ! ttmux capture-pane -t "$agent" | grep -q 'Done'; do
  sleep 5
done
ttmux display-message 'the agent finished'
ttmux select-pane -t "$agent"
```

### Move a pane into another window

```
ttmux list-windows
ttmux list-panes -a
ttmux join-pane -s %4 -t 1 -h
ttmux select-window -t 1
ttmux select-layout even-horizontal
```

### Park a pane in its own window, then bring it back

```
scratch=$(ttmux break-pane -t %3)
ttmux rename-window -t "$scratch" scratch
ttmux move-window -s scratch -t 1
ttmux join-pane -s %3 -t 2
ttmux select-pane -t %3
```

### Zoom one pane for a demo, then restore the layout

```
ttmux resize-pane -t %2 -Z
ttmux set-option appearance.gap 1
sleep 300
ttmux run toggle-zoom
ttmux set-option appearance.gap 0
```

## For agents

- `ttmux list-commands --json` prints the whole surface: every command, its
  flags, its tmux aliases, its examples, and the exit codes. Read it once
  instead of guessing.
- Leave `-t` off to act on your own pane. `$TTMUX_PANE` is its id, for when
  you need to say it out loud, as in `select-pane -t "$TTMUX_PANE"`.
- `split-window` prints the id of the pane it made. Keep it, and target that
  pane by id from then on.
- `ttmux <command> --help` prints one command: what it does, its flags, and
  its examples.
- Use `--json` for anything you parse. A table is for people, and its shape
  can change.
- Check the exit code after every command. A failure prints to stderr and
  exits non-zero, so a script that ignores the code keeps going on a broken
  pane.
- Read a pane with `capture-pane` rather than guessing what a program did.
- `$TTMUX_SESSION` names the session you are in. Keep it set when you run
  ttmux from a child process.
